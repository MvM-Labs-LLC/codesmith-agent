//! The shipped `codesmith` binary installs the file `tracing` subscriber.
//!
//! The unit tests next to the subscriber (`crates/cli/src/logging/file_log.rs`)
//! cover its writer; only the real binary can show that `real_main` installs
//! it before the first subcommand logs. `preset show` under an unknown
//! `--preset` warns through `tracing` and still succeeds — an offline way to
//! make the binary log.

use std::path::Path;
use std::process::{Command, Output, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_codesmith");
const WARN_COMMAND: [&str; 4] = ["--preset", "no-such-tier", "preset", "show"];
/// The message of the one event `WARN_COMMAND` raises.
const WARN_LINE: &str = "preset not found; falling back to the default tier";

/// `codesmith --preset <unknown> preset show` under a scratch
/// `CODESMITH_HOME`, output captured, with the three log variables a
/// developer's shell may export removed: each test sets the ones it is about.
fn warn_under(home: &Path) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.args(WARN_COMMAND)
        .env("CODESMITH_HOME", home)
        .env_remove("CODESMITH_FILE_LOG")
        .env_remove("CODESMITH_LOG_LEVEL")
        .env_remove("RUST_LOG")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn log_under(home: &Path) -> Option<String> {
    std::fs::read_to_string(home.join("logs/codesmith.log")).ok()
}

#[test]
fn a_tracing_warn_reaches_the_log_under_the_home() {
    let home = tempfile::tempdir().expect("scratch CODESMITH_HOME");
    let child = warn_under(home.path()).spawn().expect("spawn codesmith");
    let pid = child.id();
    let output = child.wait_with_output().expect("codesmith exits");
    assert!(output.status.success(), "stderr: {}", stderr_of(&output));

    let log = log_under(home.path()).expect("the binary installs the file subscriber");
    let line = log
        .lines()
        .find(|line| line.contains(WARN_LINE))
        .unwrap_or_else(|| panic!("the warn event is on record: {log}"));
    assert!(
        line.starts_with(&format!("{pid} ")),
        "the line names the process that logged it: {line}"
    );
    assert!(line.contains(" WARN codesmith_cli::presets: "), "{line}");
}

#[test]
fn the_off_switch_leaves_no_log_behind() {
    let home = tempfile::tempdir().expect("scratch CODESMITH_HOME");
    let output = warn_under(home.path())
        .env("CODESMITH_FILE_LOG", "off")
        .output()
        .expect("codesmith exits");
    assert!(output.status.success(), "stderr: {}", stderr_of(&output));
    assert!(
        !home.path().join("logs").exists(),
        "nothing is written under an off file log"
    );
}

#[test]
fn a_broken_level_fails_the_run_naming_the_variable() {
    let home = tempfile::tempdir().expect("scratch CODESMITH_HOME");
    let output = warn_under(home.path())
        .env("CODESMITH_LOG_LEVEL", "warn,x=debgu")
        .output()
        .expect("codesmith exits");
    assert!(!output.status.success(), "a bad filter is misconfiguration");
    let stderr = stderr_of(&output);
    assert!(
        stderr.contains("CODESMITH_LOG_LEVEL='warn,x=debgu' is not a log filter"),
        "{stderr}"
    );
}

#[test]
fn rust_log_shapes_the_file_log_only_while_log_level_is_unset() {
    // Alone it is honoured: at `error` the warn is filtered, and a run whose
    // every event is filtered creates nothing.
    let home = tempfile::tempdir().expect("scratch CODESMITH_HOME");
    let output = warn_under(home.path())
        .env("RUST_LOG", "error")
        .output()
        .expect("codesmith exits");
    assert!(output.status.success(), "stderr: {}", stderr_of(&output));
    assert_eq!(log_under(home.path()), None, "the warn is filtered out");

    // The product's own variable outranks it.
    let home = tempfile::tempdir().expect("scratch CODESMITH_HOME");
    let output = warn_under(home.path())
        .env("RUST_LOG", "error")
        .env("CODESMITH_LOG_LEVEL", "info")
        .output()
        .expect("codesmith exits");
    assert!(output.status.success(), "stderr: {}", stderr_of(&output));
    let log = log_under(home.path()).expect("CODESMITH_LOG_LEVEL wins");
    assert!(log.contains(WARN_LINE), "{log}");
}
