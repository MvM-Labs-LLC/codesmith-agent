//! Live-session registry — the heartbeat `codesmith dashboard` reads.
//!
//! A saved session records what a session *said*; nothing on disk said
//! whether the process driving it was still up, how full its context window
//! was, or which sub-agents it was running. The crash checkpoint
//! (`sessions/checkpoints/latest.json`) is one global file that exists only
//! while a REPL turn is in flight, so two concurrent REPLs overwrite each
//! other and an idle-but-open session leaves no trace at all.
//!
//! Each host that drives a session (the interactive REPL, `exec`, the ACP
//! adapter) holds one [`LiveSession`]. A [`LiveSession::publish`] from its
//! event loop folds the host's facts into the in-memory record and wakes the
//! one writer task, which rewrites `sessions/live/<id>.json` — right away on
//! a change, and at least every [`HEARTBEAT`]. The dashboard is a separate
//! process that reads the directory; a record whose last write is more than
//! [`STALE_AFTER`] old belongs to a host that crashed or was killed, and is
//! ignored.
//!
//! Presentation only: a live record never enters a model request, and the
//! transcript stays the session's record.
//!
//! Known limitations:
//! - `serve --http` runtime threads and `app-server` threads keep their own
//!   stores and do not publish here, so they are not on the dashboard.
//! - The in-process sub-agent record carries no parent id and no depth: every
//!   running child nests under the root session, a grandchild beside its own
//!   parent. A child's context occupancy is not tracked, so its row shows
//!   none.
//! - A session resumed in two processes at once shares one record file; the
//!   last writer wins.
//! - A host that dies without running its writer task to the end (a crash, a
//!   `process::exit`) leaves its record behind. It is ignored once stale, not
//!   deleted.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::models::{Message, SystemPrompt};
use crate::tools::subagent::{SubAgentResult, SubAgentStatus};

/// How often a live session rewrites its record when nothing changed.
pub(crate) const HEARTBEAT: Duration = Duration::from_secs(5);
/// A record not written for this long has no living writer (three missed
/// beats, so a host that stalls briefly keeps its row).
pub(crate) const STALE_AFTER: Duration = Duration::from_secs(15);
/// The most assignment text a child row keeps: an objective can run to pages.
const OBJECTIVE_CHARS: usize = 120;

/// One running session as the dashboard shows it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct LiveRecord {
    /// `None` until the session has a durable id (a fresh REPL before its
    /// first prompt).
    pub session_id: Option<String>,
    pub workspace: PathBuf,
    /// The first user message's prompt.
    pub title: Option<String>,
    pub model: String,
    /// When this host started driving the session.
    pub started_at: DateTime<Utc>,
    /// `Some` while a turn is in flight.
    pub turn_started_at: Option<DateTime<Utc>>,
    /// Context occupancy `(used, max)`, in tokens.
    pub context: Option<(i64, u32)>,
    /// The sub-agents running right now.
    pub children: Vec<LiveChild>,
    /// The heartbeat: restamped by every write.
    pub updated_at: DateTime<Utc>,
}

/// One running sub-agent, nested under its session's row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct LiveChild {
    pub agent_id: String,
    pub agent_type: String,
    /// The opening line of the child's assignment.
    pub objective: String,
    pub model: Option<String>,
    /// First seen running: the sub-agent record carries no start time.
    pub started_at: DateTime<Utc>,
}

/// What a host knows about its session at one moment. The record's title and
/// context estimate are derived from the transcript here, so every host's row
/// carries the same numbers the REPL status line shows.
pub(crate) struct LiveSnapshot<'a> {
    pub session_id: Option<&'a str>,
    pub workspace: &'a Path,
    /// The transcript as the engine last reported it.
    pub messages: &'a [Message],
    pub system_prompt: Option<&'a SystemPrompt>,
    pub model: String,
    pub turn_started_at: Option<DateTime<Utc>>,
    /// The context window of `model`: no store keeps one per session, so the
    /// host resolves it from its config.
    pub context_window: Option<u32>,
    /// The last turn's reported prompt tokens — the context estimate's
    /// fallback, where the host has them.
    pub last_prompt_tokens: Option<u32>,
    /// The sub-agent record as the host holds it; the running ones are kept.
    pub agents: &'a [SubAgentResult],
}

/// One host's row in the dashboard.
///
/// Dropping it stops the heartbeat and the writer task removes the record on
/// its way out. A host whose process exits right after drops it must
/// [`Self::close`] instead: the runtime can go down before a dropped handle's
/// task gets that far.
pub(crate) struct LiveSession {
    record: Arc<Mutex<LiveRecord>>,
    dirty: Arc<Notify>,
    cancel: CancellationToken,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl LiveSession {
    /// Start the heartbeat for `snapshot` in the default sessions directory.
    /// `None` when that directory cannot be resolved: the dashboard is
    /// presentation, so the host runs on without a row.
    pub(crate) fn start(snapshot: LiveSnapshot<'_>) -> Option<Self> {
        let sessions_dir = codesmith_session::store::default_sessions_dir().ok()?;
        Some(Self::start_in(sessions_dir, snapshot))
    }

    /// [`Self::start`] against an explicit sessions directory.
    pub(crate) fn start_in(sessions_dir: PathBuf, snapshot: LiveSnapshot<'_>) -> Self {
        let now = Utc::now();
        let record = Arc::new(Mutex::new(refreshed(
            snapshot,
            &LiveRecord {
                started_at: now,
                ..Default::default()
            },
            now,
        )));
        let dirty = Arc::new(Notify::new());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(write_loop(
            sessions_dir,
            uuid::Uuid::new_v4().to_string(),
            Arc::clone(&record),
            Arc::clone(&dirty),
            cancel.clone(),
        ));
        Self {
            record,
            dirty,
            cancel,
            task: Some(task),
        }
    }

    /// Fold `snapshot` into the record. Synchronous: the writer task does the
    /// file work, and skips it when nothing changed.
    pub(crate) fn publish(&self, snapshot: LiveSnapshot<'_>) {
        let now = Utc::now();
        let mut record = lock(&self.record);
        let next = refreshed(snapshot, &record, now);
        if next == *record {
            return;
        }
        *record = next;
        drop(record);
        self.dirty.notify_one();
    }

    /// Stop the heartbeat and take the row down, returning once the record
    /// file is gone.
    pub(crate) async fn close(mut self) {
        self.cancel.cancel();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// `previous` with the snapshot's facts folded in. `started_at` and each
/// still-running child's first-seen time are the record's own and carry over.
fn refreshed(snapshot: LiveSnapshot<'_>, previous: &LiveRecord, now: DateTime<Utc>) -> LiveRecord {
    let mut record = previous.clone();
    record.session_id = snapshot.session_id.map(str::to_string);
    record.workspace = snapshot.workspace.to_path_buf();
    record.title = (!snapshot.messages.is_empty())
        .then(|| codesmith_session::store::derive_title(snapshot.messages));
    record.model = snapshot.model;
    record.turn_started_at = snapshot.turn_started_at;
    record.context = crate::interactive::status::context_usage(
        snapshot.messages,
        snapshot.system_prompt,
        snapshot.last_prompt_tokens,
        snapshot.context_window,
    )
    .map(|(used, max, _)| (used, max));
    sync_children(&mut record.children, snapshot.agents, now);
    record
}

/// Replace `children` with the agents that are running in `agents`, keeping
/// each one's first-seen time.
fn sync_children(children: &mut Vec<LiveChild>, agents: &[SubAgentResult], now: DateTime<Utc>) {
    let mut next = Vec::with_capacity(children.len());
    for agent in agents
        .iter()
        .filter(|agent| agent.status == SubAgentStatus::Running)
    {
        next.push(LiveChild {
            agent_id: agent.agent_id.clone(),
            agent_type: agent.agent_type.as_str().to_string(),
            objective: agent
                .assignment
                .objective
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(OBJECTIVE_CHARS)
                .collect(),
            model: agent.model.clone(),
            started_at: children
                .iter()
                .find(|child| child.agent_id == agent.agent_id)
                .map_or(now, |child| child.started_at),
        });
    }
    *children = next;
}

/// The one writer for a record: an immediate first write, then a rewrite on
/// every change and on the heartbeat, then removal once cancelled.
async fn write_loop(
    sessions_dir: PathBuf,
    provisional_id: String,
    record: Arc<Mutex<LiveRecord>>,
    dirty: Arc<Notify>,
    cancel: CancellationToken,
) {
    let mut written: Option<PathBuf> = None;
    let mut ticker = tokio::time::interval(HEARTBEAT);
    loop {
        tokio::select! {
            _ = ticker.tick() => {}
            _ = dirty.notified() => {}
            _ = cancel.cancelled() => break,
        }
        // The guard stays inside the block: nothing holds the record across
        // the file work below.
        let write = {
            let mut stamped = lock(&record);
            stamped.updated_at = Utc::now();
            let path = record_path(&sessions_dir, file_id(&stamped, &provisional_id));
            serde_json::to_vec(&*stamped)
                .ok()
                .map(|bytes| (path, bytes))
        };
        let Some((path, bytes)) = write else {
            continue;
        };
        if write_record(&path, &bytes).await.is_ok() {
            // The session id arrived with the first prompt, or moved with
            // `/fork`: the row changes files, so the old one goes.
            if let Some(previous) = written.take()
                && previous != path
            {
                let _ = tokio::fs::remove_file(previous).await;
            }
            written = Some(path);
        }
    }
    let path = record_path(&sessions_dir, file_id(&lock(&record), &provisional_id));
    let _ = tokio::fs::remove_file(&path).await;
    if let Some(previous) = written
        && previous != path
    {
        let _ = tokio::fs::remove_file(previous).await;
    }
}

/// The file a record lives under: the session id once it has one, else the
/// provisional id minted at start (a fresh REPL has no session id until its
/// first prompt is persisted).
fn file_id<'a>(record: &'a LiveRecord, provisional_id: &'a str) -> &'a str {
    record.session_id.as_deref().unwrap_or(provisional_id)
}

fn record_path(sessions_dir: &Path, file_id: &str) -> PathBuf {
    sessions_dir.join("live").join(format!("{file_id}.json"))
}

/// Atomic replace, so a reader never sees a partial record. No fsync: a
/// heartbeat lost to a crash is rewritten within [`HEARTBEAT`].
async fn write_record(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    tokio::fs::create_dir_all(dir).await?;
    // The record carries a prompt and a path, like a saved session: same
    // mode. The pid keeps two writers off one temp file.
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        std::process::id(),
        path.file_name().unwrap_or_default().to_string_lossy()
    ));
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(&tmp).await?;
    let result = AsyncWriteExt::write_all(&mut file, bytes).await;
    drop(file);
    if let Err(err) = result {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(err);
    }
    tokio::fs::rename(&tmp, path).await
}

/// Every session with a living heartbeat, oldest first: a new session joins
/// at the bottom instead of shuffling the table.
pub(crate) async fn list_live(sessions_dir: &Path, now: DateTime<Utc>) -> Vec<LiveRecord> {
    let Ok(mut entries) = tokio::fs::read_dir(sessions_dir.join("live")).await else {
        return Vec::new();
    };
    let cutoff = now - STALE_AFTER;
    let mut records = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        // A file that cannot be read or parsed (removed between the
        // directory listing and now, a leftover from another format) is
        // skipped, not fatal.
        let Ok(bytes) = tokio::fs::read(&path).await else {
            continue;
        };
        let Ok(record) = serde_json::from_slice::<LiveRecord>(&bytes) else {
            continue;
        };
        if record.updated_at < cutoff {
            continue;
        }
        records.push(record);
    }
    records.sort_by_key(|record| record.started_at);
    records
}

fn lock(record: &Mutex<LiveRecord>) -> MutexGuard<'_, LiveRecord> {
    record.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{ContentBlock, Message};
    use crate::tools::subagent::{SubAgentAssignment, SubAgentType};

    fn snapshot<'a>(
        session_id: Option<&'a str>,
        working: bool,
        agents: &'a [SubAgentResult],
    ) -> LiveSnapshot<'a> {
        LiveSnapshot {
            session_id,
            workspace: Path::new("/tmp/workspace"),
            messages: &[],
            system_prompt: None,
            model: "test-model".to_string(),
            turn_started_at: working.then(Utc::now),
            context_window: None,
            last_prompt_tokens: None,
            agents,
        }
    }

    fn agent(id: &str, status: SubAgentStatus) -> SubAgentResult {
        SubAgentResult {
            name: id.to_string(),
            agent_id: id.to_string(),
            context_mode: "fresh".to_string(),
            fork_context: false,
            agent_type: SubAgentType::General,
            assignment: SubAgentAssignment::new(format!("do {id}"), None),
            model: Some("child-model".to_string()),
            nickname: None,
            status,
            agent_memory: None,
            result: None,
            steps_taken: 0,
            duration_ms: 0,
            from_prior_session: false,
        }
    }

    fn live_dir(dir: &Path) -> PathBuf {
        dir.join("live")
    }

    /// The record files in a live directory; none before the writer has
    /// created it.
    fn json_files(dir: &Path) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .map(|entry| {
                entry
                    .expect("directory entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .filter(|name| name.ends_with(".json"))
            .collect();
        names.sort();
        names
    }

    fn read(path: &Path) -> LiveRecord {
        serde_json::from_slice(&std::fs::read(path).expect("read the record"))
            .expect("parse the record")
    }

    /// The writer task does the file work: poll for an effect under a
    /// deadline, so a lost wake-up fails instead of hanging.
    async fn until(mut condition: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(
                std::time::Instant::now() < deadline,
                "the writer did not get there"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn publish_rewrites_the_record_right_away_and_close_removes_it() {
        let dir = tempfile::tempdir().expect("scratch sessions dir");
        let live = LiveSession::start_in(
            dir.path().to_path_buf(),
            snapshot(Some("sess-1"), false, &[]),
        );
        let path = live_dir(dir.path()).join("sess-1.json");
        until(|| path.exists()).await;
        assert!(read(&path).turn_started_at.is_none());

        live.publish(snapshot(Some("sess-1"), true, &[]));
        until(|| read(&path).turn_started_at.is_some()).await;

        live.close().await;
        assert!(!path.exists(), "close takes the row down");
    }

    #[tokio::test]
    async fn the_record_follows_its_session_id_once_it_has_one() {
        let dir = tempfile::tempdir().expect("scratch sessions dir");
        let live = LiveSession::start_in(dir.path().to_path_buf(), snapshot(None, false, &[]));
        until(|| json_files(&live_dir(dir.path())).len() == 1).await;

        live.publish(snapshot(Some("sess-2"), false, &[]));
        // The provisional file goes and the named one takes its place: still
        // one row, now under the id `codesmith resume` takes.
        until(|| json_files(&live_dir(dir.path())) == ["sess-2.json"]).await;

        live.close().await;
        assert!(json_files(&live_dir(dir.path())).is_empty());
    }

    #[tokio::test]
    async fn running_children_keep_their_start_and_finished_ones_leave() {
        let dir = tempfile::tempdir().expect("scratch sessions dir");
        let live = LiveSession::start_in(
            dir.path().to_path_buf(),
            snapshot(
                Some("sess-3"),
                true,
                &[agent("a1", SubAgentStatus::Running)],
            ),
        );
        let path = live_dir(dir.path()).join("sess-3.json");
        until(|| path.exists() && read(&path).children.len() == 1).await;
        let first_seen = read(&path).children[0].started_at;
        assert_eq!(read(&path).children[0].objective, "do a1");

        live.publish(snapshot(
            Some("sess-3"),
            true,
            &[
                agent("a1", SubAgentStatus::Running),
                agent("a2", SubAgentStatus::Running),
            ],
        ));
        until(|| read(&path).children.len() == 2).await;
        let children = read(&path).children;
        assert_eq!(
            children
                .iter()
                .map(|child| child.agent_id.as_str())
                .collect::<Vec<_>>(),
            ["a1", "a2"]
        );
        assert_eq!(children[0].started_at, first_seen, "a1 keeps its start");

        live.publish(snapshot(
            Some("sess-3"),
            true,
            &[
                agent("a1", SubAgentStatus::Completed),
                agent("a2", SubAgentStatus::Running),
            ],
        ));
        until(|| read(&path).children.len() == 1).await;
        assert_eq!(read(&path).children[0].agent_id, "a2");
        live.close().await;
    }

    #[tokio::test]
    async fn title_and_context_come_from_the_transcript() {
        let dir = tempfile::tempdir().expect("scratch sessions dir");
        let live = LiveSession::start_in(
            dir.path().to_path_buf(),
            snapshot(Some("sess-4"), false, &[]),
        );
        let path = live_dir(dir.path()).join("sess-4.json");
        until(|| path.exists()).await;
        let empty = read(&path);
        assert_eq!(empty.title, None, "no transcript, no task");
        assert_eq!(empty.context, None, "no transcript, no occupancy");

        let messages = vec![Message {
            role: "user".to_string(),
            content: vec![ContentBlock::Text {
                text: "fix the dashboard".to_string(),
                cache_control: None,
            }],
        }];
        let mut with_transcript = snapshot(Some("sess-4"), false, &[]);
        with_transcript.messages = &messages;
        with_transcript.context_window = Some(128_000);
        live.publish(with_transcript);
        until(|| read(&path).title.as_deref() == Some("fix the dashboard")).await;
        let (used, max) = read(&path)
            .context
            .expect("occupancy once there is a transcript");
        assert_eq!(max, 128_000);
        assert!(used > 0, "the transcript takes some window: {used}");
        live.close().await;
    }

    #[tokio::test]
    async fn list_live_skips_stale_and_unreadable_records_oldest_first() {
        let dir = tempfile::tempdir().expect("scratch sessions dir");
        let live = live_dir(dir.path());
        std::fs::create_dir_all(&live).expect("create the live directory");
        let now = Utc::now();
        let write = |name: &str, started_ago: u64, updated_ago: u64| {
            let record = LiveRecord {
                session_id: Some(name.to_string()),
                started_at: now - Duration::from_secs(started_ago),
                updated_at: now - Duration::from_secs(updated_ago),
                ..Default::default()
            };
            std::fs::write(
                live.join(format!("{name}.json")),
                serde_json::to_vec(&record).expect("serialize the record"),
            )
            .expect("write the record");
        };
        write("older-fresh", 600, 1);
        write("newer-fresh", 5, 0);
        write("stale", 1, 60);
        std::fs::write(live.join("corrupt.json"), b"not json").expect("write junk");
        std::fs::write(live.join(".leftover.tmp"), b"{}").expect("write junk");

        let listed = list_live(dir.path(), now).await;
        assert_eq!(
            listed
                .iter()
                .filter_map(|record| record.session_id.as_deref())
                .collect::<Vec<_>>(),
            ["older-fresh", "newer-fresh"],
            "stale, corrupt, and non-record files are not rows"
        );
    }

    #[tokio::test]
    async fn list_live_is_empty_before_any_session_published() {
        let dir = tempfile::tempdir().expect("scratch sessions dir");
        assert!(list_live(dir.path(), Utc::now()).await.is_empty());
    }
}
