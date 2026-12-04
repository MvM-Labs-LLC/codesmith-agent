//! The file-backed `tracing` subscriber.
//!
//! Every `tracing::warn!` / `error!` in the workspace is a no-op until a
//! subscriber is installed: the TUI-era one left with the ratatui frontend
//! (`d15341fe`) and no frontend since had one. [`init`] is the single install
//! site — `main_root::real_main` calls it once, right after argv parses and
//! before any subcommand, config load or subsystem starts — so every
//! `codesmith` entry (REPL, `exec`, `serve`, app-server, ACP, team, tasks)
//! logs, and nothing logs twice.
//!
//! # What it does
//!
//! - **Path.** `<CODESMITH_HOME>/logs/codesmith.log` — `~/.codesmith/logs/`
//!   unless `CODESMITH_HOME` is set. The directory and the file appear with
//!   the first event, so a run that logs nothing (`--version`, `--help`,
//!   `completion`) touches no disk. The file is created owner-only (mode
//!   0600 on Unix), like every file CodeSmith writes under its home.
//! - **Rotation.** When the active file reaches [`ROTATE_AT_BYTES`] it is
//!   renamed to `codesmith-<local timestamp>.log`, and only the
//!   [`KEEP_ARCHIVES`] newest such files survive: about 40 MiB at most.
//! - **Level.** See [`level_source`].
//! - **Line.** `<pid> <RFC 3339 UTC time> <LEVEL> <target>: <message> <fields>`.
//! - **Threads.** The subscriber hands each formatted line to one dedicated
//!   writer thread over an unbounded channel; no file I/O ever runs on the
//!   thread an event fires from (the blocking-call convention).
//! - **Several processes.** A REPL, an `exec`, headless sub-agent children and
//!   team panes all append to the same file: each line carries the pid, and
//!   every append re-opens the active path, so a process follows a rotation
//!   another one performed.
//!
//! # What it does not do
//!
//! - It never writes to the console: the verbose console lines remain
//!   [`super::warn`] / [`super::info`], gated by `--verbose` and
//!   `CODESMITH_LOG_LEVEL` exactly as before.
//! - Nothing changes once installed: the level is fixed when the process
//!   starts (`/debug on` in a session turns on console lines only), and the
//!   rotation size and the keep count are constants, not settings. The one
//!   switch is `CODESMITH_FILE_LOG` ([`enabled`]).
//! - No span hierarchy, thread ids or ANSI colour, and nothing from the `log`
//!   crate (no `LogTracer` bridge): only `tracing` events are recorded.
//! - It is installed before the workspace `.env` is read — that file is read
//!   only once the workspace is trusted — so a `.env` that sets
//!   `CODESMITH_HOME`, `CODESMITH_LOG_LEVEL` or `RUST_LOG` moves or re-levels
//!   the log of child processes only.
//! - The queue to the writer thread is unbounded: a disk that stalls grows it
//!   instead of dropping events, and nothing bounds it.
//! - Two processes rotating inside the same microsecond can leave one
//!   near-empty rotated file behind; it counts against the keep count.
//! - A normal return from `real_main` flushes the writer thread; a
//!   `std::process::exit` (the signal handler, the desktop hand-off) or an
//!   abort does not, so events queued in the last microseconds before one
//!   are lost.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tracing::{Event, Subscriber};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::writer::MakeWriter;
use tracing_subscriber::fmt::{
    FmtContext,
    format::{Format, FormatEvent, FormatFields, Full, Writer},
};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::registry::LookupSpan;

/// The active log file, under `<CODESMITH_HOME>/logs/`.
const ACTIVE_LOG: &str = "codesmith.log";
/// The active file is rotated once it reaches this size.
const ROTATE_AT_BYTES: u64 = 10 * 1024 * 1024;
/// How many rotated files are kept beside the active one.
const KEEP_ARCHIVES: usize = 3;
/// The level when no source names one.
const DEFAULT_DIRECTIVES: &str = "info";
/// How long a shutting-down process waits for the writer thread to drain.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

/// Installed by [`init`]; dropping it flushes the writer thread.
pub(crate) struct FileLogGuard {
    events: Sender<Message>,
    writer: Option<JoinHandle<()>>,
}

/// Install the file subscriber for this process and return the guard that
/// flushes it.
///
/// `Ok(None)` when there is nothing to install: a unit-test process (the lib
/// test binary never installs a global subscriber or writes under any home —
/// subprocess tests scope `CODESMITH_HOME` instead), or `CODESMITH_FILE_LOG`
/// turned off.
///
/// Fails loud on a `CODESMITH_LOG_LEVEL` / `RUST_LOG` value that is not a
/// filter, on an unreadable `CODESMITH_FILE_LOG`, and when no home resolves.
/// It touches no disk: the directory and the file appear with the first event.
pub(crate) fn init(verbose: bool) -> Result<Option<FileLogGuard>> {
    if cfg!(test) {
        return Ok(None);
    }
    if !enabled(codesmith_config::codesmith_env("FILE_LOG").as_deref())? {
        return Ok(None);
    }
    let filter = level_filter(
        verbose,
        codesmith_config::codesmith_env("LOG_LEVEL").as_deref(),
        std::env::var("RUST_LOG").ok().as_deref(),
    )?;
    let dir = codesmith_config::codesmith_home()
        .context("could not resolve the directory for the file log")?
        .join("logs");
    let guard = start_writer(dir)?;
    tracing::subscriber::set_global_default(subscriber(EventSender(guard.events.clone()), filter))
        .context("could not install the file log subscriber")?;
    Ok(Some(guard))
}

/// Read `CODESMITH_FILE_LOG`, the switch that turns the file log off. Same
/// spellings as every boolean `CODESMITH_*` variable (`CODESMITH_TELEMETRY`):
/// the off family disables it, the on family is the default, and a value
/// outside both fails loud.
fn enabled(raw: Option<&str>) -> Result<bool> {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(true);
    };
    match raw.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" | "enabled" => Ok(true),
        "0" | "false" | "no" | "off" | "disabled" => Ok(false),
        _ => bail!(
            "CODESMITH_FILE_LOG='{raw}' is not a boolean (set it to off to turn the file log off)"
        ),
    }
}

/// Which source sets the file log's level, and its directives. First match
/// wins:
///
/// 1. `--verbose` → `debug`: an explicit flag outranks the environment, the
///    order every runtime option in this CLI follows.
/// 2. `CODESMITH_LOG_LEVEL`.
/// 3. `RUST_LOG` — the standard variable, honoured only when the product's own
///    is silent, so a `RUST_LOG` exported for other tools does not re-level or
///    flood this log (`CODESMITH_LOG_LEVEL=info` pins the default).
/// 4. `info`.
///
/// Both variables take `RUST_LOG`-style directives: a level, or
/// `target=level` pairs such as `warn,codesmith_cli::llm_client=trace`. A
/// blank value counts as unset.
fn level_source(
    verbose: bool,
    log_level: Option<&str>,
    rust_log: Option<&str>,
) -> (&'static str, String) {
    if verbose {
        return ("--verbose", "debug".to_string());
    }
    match (non_blank(log_level), non_blank(rust_log)) {
        (Some(value), _) => ("CODESMITH_LOG_LEVEL", value.to_string()),
        (None, Some(value)) => ("RUST_LOG", value.to_string()),
        (None, None) => ("default", DEFAULT_DIRECTIVES.to_string()),
    }
}

fn non_blank(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn level_filter(
    verbose: bool,
    log_level: Option<&str>,
    rust_log: Option<&str>,
) -> Result<EnvFilter> {
    let (source, directives) = level_source(verbose, log_level, rust_log);
    EnvFilter::try_new(&directives).with_context(|| {
        format!(
            "{source}='{directives}' is not a log filter: expected a level (off, error, warn, \
             info, debug, trace) or RUST_LOG-style target=level directives"
        )
    })
}

/// Start the writer thread for `dir`. The guard's sender is what the
/// subscriber hands its lines to.
fn start_writer(dir: PathBuf) -> Result<FileLogGuard> {
    let (events, inbox) = channel();
    let writer = std::thread::Builder::new()
        .name("file-log".to_string())
        .spawn(move || write_loop(dir, inbox))
        .context("could not start the file log writer thread")?;
    Ok(FileLogGuard {
        events,
        writer: Some(writer),
    })
}

impl Drop for FileLogGuard {
    /// Drain the channel before the process goes on to exit: the `error!`
    /// that ends a failed run is often the last event, and the line the user
    /// needs most.
    fn drop(&mut self) {
        let (acked, ack) = channel();
        let drained = self.events.send(Message::Flush(acked)).is_ok()
            && ack.recv_timeout(FLUSH_TIMEOUT).is_ok();
        if drained && let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

/// What the subscriber sends the writer thread.
enum Message {
    /// One formatted event, ending in a newline.
    Line(Vec<u8>),
    /// Acknowledge once every earlier line is on disk, then exit.
    Flush(Sender<()>),
}

/// The only place the file is touched: appends each line in arrival order.
/// A write failure is said once on stderr — the thread has no caller to
/// return it to — and later lines keep trying: a failure that clears (a
/// full disk, a permission fix) resumes logging without a restart.
fn write_loop(dir: PathBuf, inbox: Receiver<Message>) {
    let active = dir.join(ACTIVE_LOG);
    let mut reported = false;
    while let Ok(message) = inbox.recv() {
        match message {
            Message::Line(line) => {
                if let Err(err) = append(&dir, &active, &line, ROTATE_AT_BYTES)
                    && !reported
                {
                    reported = true;
                    eprintln!(
                        "warning: tracing events are not reaching {}: {err:#}",
                        active.display()
                    );
                }
            }
            Message::Flush(acked) => {
                let _ = acked.send(());
                return;
            }
        }
    }
}

/// Append one line to `active`, rotating it first once it has grown to
/// `rotate_at` bytes.
///
/// The file is opened for every line rather than held: with the path, not a
/// handle, as the source of truth, a rotation performed by another process is
/// picked up by the next line instead of leaving this one writing into the
/// rotated file.
fn append(dir: &Path, active: &Path, line: &[u8], rotate_at: u64) -> io::Result<()> {
    if file_len(active).is_some_and(|len| len >= rotate_at) {
        rotate(dir, active, rotate_at);
    }
    open_append(dir, active)?.write_all(line)
}

fn file_len(path: &Path) -> Option<u64> {
    fs::metadata(path).ok().map(|metadata| metadata.len())
}

fn open_append(dir: &Path, active: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    // Owner-only at creation, like every file CodeSmith writes under its
    // home: the lines carry error text — paths, URLs.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    match options.open(active) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(dir)?;
            options.open(active)
        }
        opened => opened,
    }
}

/// Rename the oversized active file to a name no other rotation can have
/// taken, then drop the oldest rotated files. Best-effort: a rename that
/// fails (another process rotated first) costs the rotated copy, never the
/// line about to be appended.
fn rotate(dir: &Path, active: &Path, rotate_at: u64) {
    // Measured again right before the rename: another process may have
    // rotated between the caller's measurement and here, leaving a small new
    // file (or none) at the path — neither must be rotated.
    if file_len(active).is_none_or(|len| len < rotate_at) {
        return;
    }
    let stamp = chrono::Local::now().format("%Y%m%dT%H%M%S%6f");
    if fs::rename(active, dir.join(format!("codesmith-{stamp}.log"))).is_ok() {
        prune(dir);
    }
}

/// Delete all but the [`KEEP_ARCHIVES`] newest rotated files. Only files this
/// module names are touched; whatever else shares the directory stays.
fn prune(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut rotated: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| is_rotated(path))
        .collect();
    // The stamp leads the name, so lexical order is chronological.
    rotated.sort();
    let excess = rotated.len().saturating_sub(KEEP_ARCHIVES);
    for stale in &rotated[..excess] {
        let _ = fs::remove_file(stale);
    }
}

fn is_rotated(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("codesmith-") && name.ends_with(".log"))
}

/// Hands each formatted event to the writer thread. The thread an event
/// fires on allocates one buffer and sends; it never waits on the disk.
#[derive(Clone)]
struct EventSender(Sender<Message>);

impl<'a> MakeWriter<'a> for EventSender {
    type Writer = EventWriter;

    fn make_writer(&'a self) -> Self::Writer {
        EventWriter(self.0.clone())
    }
}

struct EventWriter(Sender<Message>);

impl Write for EventWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .send(Message::Line(buf.to_vec()))
            .map(|_| buf.len())
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the file log writer is gone"))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The default line with the process id in front: several `codesmith`
/// processes append to the one file, and the pid is what tells them apart.
#[derive(Default)]
struct WithPid(Format<Full>);

impl<S, N> FormatEvent<S, N> for WithPid
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        // The trait call is spelled out: `io::Write` is in scope here too.
        fmt::Write::write_fmt(&mut writer, format_args!("{} ", std::process::id()))?;
        self.0.format_event(ctx, writer, event)
    }
}

/// The stack [`init`] installs: an [`EnvFilter`] over the default formatter,
/// writing through the writer thread.
fn subscriber(events: EventSender, filter: EnvFilter) -> impl Subscriber + Send + Sync + 'static {
    tracing_subscriber::registry().with(filter).with(
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .event_format(WithPid::default())
            .with_writer(events),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run the real subscriber stack against `dir` for the duration of `emit`,
    /// flush, and return everything that reached the active file.
    fn logged(dir: &Path, filter: &str, emit: impl FnOnce()) -> String {
        let guard = start_writer(dir.to_path_buf()).expect("start the writer thread");
        let stack = subscriber(EventSender(guard.events.clone()), EnvFilter::new(filter));
        tracing::subscriber::with_default(stack, emit);
        drop(guard);
        std::fs::read_to_string(dir.join(ACTIVE_LOG)).unwrap_or_default()
    }

    /// File names in `dir`, oldest rotated first and the active file last.
    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("the log directory exists")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn contents(dir: &Path, name: &str) -> String {
        std::fs::read_to_string(dir.join(name)).expect("read a log file")
    }

    #[test]
    fn enabled_reads_the_boolean_spellings_and_fails_loud_otherwise() {
        assert!(enabled(None).expect("unset is on"));
        assert!(enabled(Some("  ")).expect("blank is unset"));
        assert!(enabled(Some("on")).expect("on"));
        assert!(enabled(Some("TRUE")).expect("case-insensitive"));
        for off in ["off", "0", "false", "no", "disabled"] {
            assert!(!enabled(Some(off)).expect("the off family"));
        }
        let err = enabled(Some("maybe")).expect_err("anything else is misconfiguration");
        assert!(
            err.to_string().contains("CODESMITH_FILE_LOG='maybe'"),
            "{err}"
        );
    }

    #[test]
    fn level_source_prefers_the_flag_then_the_product_variable_then_rust_log() {
        // The explicit flag outranks both variables, and always parses.
        assert_eq!(
            level_source(true, Some("warn,x=debgu"), Some("off")),
            ("--verbose", "debug".to_string())
        );
        assert_eq!(
            level_source(false, Some(" debug "), Some("trace")),
            ("CODESMITH_LOG_LEVEL", "debug".to_string())
        );
        assert_eq!(
            level_source(false, None, Some("rustls=warn,info")),
            ("RUST_LOG", "rustls=warn,info".to_string())
        );
        // A blank export counts as unset all the way down to the default.
        assert_eq!(
            level_source(false, Some(""), Some(" ")),
            ("default", "info".to_string())
        );
    }

    #[test]
    fn level_filter_rejects_a_broken_directive_naming_its_variable() {
        let err =
            level_filter(false, Some("warn,x=debgu"), None).expect_err("x=debgu is not a level");
        assert!(
            err.to_string()
                .contains("CODESMITH_LOG_LEVEL='warn,x=debgu' is not a log filter"),
            "{err:#}"
        );
        let err =
            level_filter(false, None, Some("hyper=debgu")).expect_err("hyper=debgu is not a level");
        assert!(
            err.to_string().contains("RUST_LOG='hyper=debgu'"),
            "{err:#}"
        );
        // The two constant sources never fail.
        level_filter(true, None, None).expect("--verbose is a level");
        level_filter(false, None, None).expect("the default is a level");
    }

    #[test]
    fn subscriber_writes_pid_prefixed_lines_and_honours_the_filter() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("logs");
        assert!(!dir.exists(), "nothing is created before the first event");

        let log = logged(&dir, "info", || {
            tracing::debug!(target: "quiet", "filtered out at info");
            tracing::warn!(target: "hooks", hook = "lint", exit_code = 2, "hook failed");
        });

        assert_eq!(
            log.lines().count(),
            1,
            "one line per enabled event: {log:?}"
        );
        let line = log.trim_end();
        assert!(
            line.starts_with(&format!("{} ", std::process::id())),
            "the pid leads the line: {line}"
        );
        assert!(line.contains(" WARN hooks: hook failed"), "{line}");
        assert!(line.ends_with("hook=\"lint\" exit_code=2"), "{line}");
    }

    #[test]
    fn append_rotates_at_the_cap_and_keeps_the_newest_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("logs");
        // `line-NN\n` is 8 bytes; at a 40-byte cap each file holds 5 lines.
        let lines: Vec<String> = (0..45).map(|n| format!("line-{n:02}\n")).collect();
        for line in &lines {
            append(&dir, &dir.join(ACTIVE_LOG), line.as_bytes(), 40).expect("append");
        }

        let files = files(&dir);
        assert_eq!(files.len(), KEEP_ARCHIVES + 1, "{files:?}");
        assert_eq!(files.last().map(String::as_str), Some(ACTIVE_LOG));
        assert!(
            files[..KEEP_ARCHIVES]
                .iter()
                .all(|name| name.starts_with("codesmith-") && name.ends_with(".log")),
            "{files:?}"
        );
        // Oldest to newest: nothing lost, nothing duplicated, in order. The
        // 25 lines older than the keep count are gone.
        let kept: String = files.iter().map(|name| contents(&dir, name)).collect();
        assert_eq!(kept, lines[25..].concat());
    }

    #[cfg(unix)]
    #[test]
    fn append_creates_the_log_owner_only() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("logs");
        append(&dir, &dir.join(ACTIVE_LOG), b"line\n", 40).expect("append");

        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(dir.join(ACTIVE_LOG))
            .expect("the file exists")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "owner-only, like every file under the home"
        );
    }

    #[test]
    fn append_leaves_everything_else_in_the_directory_alone() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("logs");
        std::fs::create_dir_all(dir.join("subdir")).expect("an unrelated subdirectory");
        let untouched = ["tui-2026-05-18-1.log", "notes.log", ".codesmith.log.swp"];
        for name in untouched {
            std::fs::write(dir.join(name), "not ours").expect("seed an unrelated file");
        }
        for n in 0..30 {
            let line = format!("line-{n:02}\n");
            append(&dir, &dir.join(ACTIVE_LOG), line.as_bytes(), 40).expect("append");
        }

        for name in untouched {
            assert_eq!(
                contents(&dir, name),
                "not ours",
                "{name} survives the pruning"
            );
        }
        assert!(dir.join("subdir").is_dir());
    }
}
