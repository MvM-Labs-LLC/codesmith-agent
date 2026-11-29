//! Persistent background task manager for DeepSeek agent work.
//!
//! Tasks are durable across restarts and execute with a bounded worker pool.
//! Execution stays DeepSeek-only and now links every task to runtime
//! thread/turn records for unified timelines.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
#[cfg(test)]
use std::time::Duration as StdDuration;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify, mpsc};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::config::{Config, DEFAULT_TEXT_MODEL, MAX_SUBAGENTS};
use crate::runtime_threads::{
    CreateThreadRequest, RuntimeThreadManager, RuntimeThreadManagerConfig, RuntimeTurnStatus,
    SharedRuntimeThreadManager, StartTurnRequest, UpdateThreadRequest,
};
use codesmith_agent_runtime::utils::spawn_supervised;

const DEFAULT_WORKERS: usize = 2;
const MAX_WORKERS: usize = 8;
const ARTIFACT_THRESHOLD: usize = 1200;
/// Upper bound on a turn making no observable progress before the executor
/// gives up and frees its bounded worker slot. Generous on purpose: gate
/// commands may run up to ten minutes between events.
const TURN_STALL_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Grace period after a successfully delivered interrupt for the runtime to
/// emit a terminal `turn.completed` before the executor abandons the turn.
const CANCEL_GRACE_TIMEOUT: Duration = Duration::from_secs(60);
/// Longest a running task's record may trail its streamed text on disk.
const STREAM_PERSIST_INTERVAL: Duration = Duration::from_millis(250);

pub use codesmith_agent_runtime::host_services::TaskManagerHost;
pub use codesmith_agent_runtime::tools::task_types::{
    CURRENT_TASK_SCHEMA_VERSION, NewTaskRequest, TIMELINE_SUMMARY_LIMIT, TaskArtifactRef,
    TaskAttemptRecord, TaskChecklistState, TaskCounts, TaskGateRecord, TaskGithubEvent, TaskRecord,
    TaskStatus, TaskSummary, TaskTimelineEntry, TaskToolCallSummary, TaskToolStatus,
    summarize_text,
};

/// Task manager startup options.
#[derive(Debug, Clone)]
pub struct TaskManagerConfig {
    pub data_dir: PathBuf,
    pub worker_count: usize,
    pub default_workspace: PathBuf,
    pub default_model: String,
    pub default_mode: String,
    pub allow_shell: bool,
    pub trust_mode: bool,
    #[allow(dead_code)]
    pub max_subagents: usize,
}

impl TaskManagerConfig {
    #[must_use]
    pub fn from_runtime(
        config: &Config,
        workspace: PathBuf,
        default_model: Option<String>,
        worker_count: Option<usize>,
    ) -> Self {
        Self {
            data_dir: default_tasks_dir(),
            worker_count: worker_count.unwrap_or(DEFAULT_WORKERS),
            default_workspace: workspace,
            default_model: default_model.unwrap_or_else(|| {
                config
                    .default_text_model
                    .clone()
                    .unwrap_or_else(|| DEFAULT_TEXT_MODEL.to_string())
            }),
            default_mode: "agent".to_string(),
            allow_shell: config.allow_shell(),
            trust_mode: false,
            max_subagents: config.max_subagents().clamp(1, MAX_SUBAGENTS),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExecutionTask {
    id: String,
    prompt: String,
    model: String,
    workspace: PathBuf,
    mode_label: String,
    allow_shell: bool,
    trust_mode: bool,
    auto_approve: bool,
}

/// Event stream produced by an executor while a task runs.
#[derive(Debug, Clone)]
pub enum TaskExecutionEvent {
    ThreadLinked {
        thread_id: String,
        turn_id: String,
    },
    Status {
        message: String,
    },
    MessageDelta {
        content: String,
    },
    ToolStarted {
        id: String,
        name: String,
        input: Value,
    },
    ToolProgress {
        id: String,
        output: String,
    },
    ToolCompleted {
        id: String,
        name: String,
        success: bool,
        output: String,
        metadata: Option<Value>,
    },
    Error {
        message: String,
    },
    RuntimeEvent {
        seq: u64,
        event: String,
        summary: String,
    },
}

/// Final executor result.
#[derive(Debug, Clone)]
pub struct TaskExecutionResult {
    pub status: TaskStatus,
    pub result_text: Option<String>,
    pub error: Option<String>,
}

/// Abstraction for task execution.
#[async_trait]
pub trait TaskExecutor: Send + Sync {
    async fn execute(
        &self,
        task: ExecutionTask,
        events: mpsc::UnboundedSender<TaskExecutionEvent>,
        cancel: CancellationToken,
    ) -> TaskExecutionResult;
}

/// Engine-backed executor (DeepSeek-only).
pub struct EngineTaskExecutor {
    runtime_threads: SharedRuntimeThreadManager,
}

impl EngineTaskExecutor {
    #[must_use]
    pub fn new(runtime_threads: SharedRuntimeThreadManager) -> Self {
        Self { runtime_threads }
    }
}

#[async_trait]
impl TaskExecutor for EngineTaskExecutor {
    async fn execute(
        &self,
        task: ExecutionTask,
        events: mpsc::UnboundedSender<TaskExecutionEvent>,
        cancel: CancellationToken,
    ) -> TaskExecutionResult {
        let thread = match self
            .runtime_threads
            .create_thread(CreateThreadRequest {
                model: Some(task.model.clone()),
                workspace: Some(task.workspace.clone()),
                mode: Some(task.mode_label.clone()),
                allow_shell: Some(task.allow_shell),
                trust_mode: Some(task.trust_mode),
                auto_approve: Some(task.auto_approve),
                archived: false,
                system_prompt: None,
                task_id: Some(task.id.clone()),
            })
            .await
        {
            Ok(thread) => thread,
            Err(err) => {
                return TaskExecutionResult {
                    status: TaskStatus::Failed,
                    result_text: None,
                    error: Some(format!("Failed to create runtime thread: {err}")),
                };
            }
        };

        let turn = match self
            .runtime_threads
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: task.prompt.clone(),
                    input_summary: Some(summarize_text(&task.prompt, TIMELINE_SUMMARY_LIMIT)),
                    model: Some(task.model.clone()),
                    mode: Some(task.mode_label.clone()),
                    allow_shell: Some(task.allow_shell),
                    trust_mode: Some(task.trust_mode),
                    auto_approve: Some(task.auto_approve),
                    attachments: Vec::new(),
                },
            )
            .await
        {
            Ok(turn) => turn,
            Err(err) => {
                // Best-effort cleanup: the thread record exists but no task
                // references it — archive it instead of leaving a dangling
                // runtime thread behind.
                let _ = self
                    .runtime_threads
                    .update_thread(
                        &thread.id,
                        UpdateThreadRequest {
                            archived: Some(true),
                            ..UpdateThreadRequest::default()
                        },
                    )
                    .await;
                return TaskExecutionResult {
                    status: TaskStatus::Failed,
                    result_text: None,
                    error: Some(format!("Failed to start task: {err}")),
                };
            }
        };

        let _ = events.send(TaskExecutionEvent::ThreadLinked {
            thread_id: thread.id.clone(),
            turn_id: turn.id.clone(),
        });
        let _ = events.send(TaskExecutionEvent::Status {
            message: format!("Task {} started", task.id),
        });

        let mut final_text = String::new();
        let mut seen_seq = 0u64;
        // Latches only once `interrupt_turn` is actually delivered — a
        // failed interrupt is retried on the next poll instead of being
        // fire-and-forget.
        let mut interrupt_delivered = false;
        let mut cancel_announced = false;
        let mut cancel_grace_deadline: Option<std::time::Instant> = None;
        let mut last_progress_at = std::time::Instant::now();
        let mut terminal_status: Option<RuntimeTurnStatus> = None;
        let mut terminal_error: Option<String> = None;
        // `item.completed` names the runtime item, not the wire tool-use id
        // `item.started` announced: remember the pair so a completion finds
        // the call it belongs to.
        let mut tool_ids: HashMap<String, String> = HashMap::new();

        loop {
            if cancel.is_cancelled() && !interrupt_delivered {
                if !cancel_announced {
                    cancel_announced = true;
                    let _ = events.send(TaskExecutionEvent::Status {
                        message: "Cancellation requested".to_string(),
                    });
                }
                match self
                    .runtime_threads
                    .interrupt_turn(&thread.id, &turn.id)
                    .await
                {
                    Ok(_) => {
                        interrupt_delivered = true;
                        cancel_grace_deadline =
                            Some(std::time::Instant::now() + CANCEL_GRACE_TIMEOUT);
                    }
                    Err(err) => {
                        tracing::warn!(
                            "Failed to interrupt turn {} on thread {}: {err}; retrying",
                            turn.id,
                            thread.id
                        );
                    }
                }
            }

            // `events_since` reads the whole journal file: blocking work.
            let polled = {
                let runtime_threads = self.runtime_threads.clone();
                let thread_id = thread.id.clone();
                tokio::task::spawn_blocking(move || {
                    runtime_threads.events_since(&thread_id, Some(seen_seq))
                })
                .await
            };
            let batch = match polled
                .unwrap_or_else(|err| Err(anyhow!("journal poll task failed: {err}")))
            {
                Ok(batch) => batch,
                Err(err) => {
                    // The turn may still be running with nobody polling it —
                    // interrupt it and archive the thread before bailing.
                    let _ = self
                        .runtime_threads
                        .interrupt_turn(&thread.id, &turn.id)
                        .await;
                    let _ = self
                        .runtime_threads
                        .update_thread(
                            &thread.id,
                            UpdateThreadRequest {
                                archived: Some(true),
                                ..UpdateThreadRequest::default()
                            },
                        )
                        .await;
                    return TaskExecutionResult {
                        status: TaskStatus::Failed,
                        result_text: if final_text.trim().is_empty() {
                            None
                        } else {
                            Some(final_text)
                        },
                        error: Some(format!("Failed to read runtime events: {err}")),
                    };
                }
            };

            let made_progress = !batch.is_empty();
            for event in batch {
                seen_seq = seen_seq.max(event.seq);
                let _ = events.send(TaskExecutionEvent::RuntimeEvent {
                    seq: event.seq,
                    event: event.event.clone(),
                    summary: summarize_text(&event.payload.to_string(), TIMELINE_SUMMARY_LIMIT),
                });

                match event.event.as_str() {
                    "item.delta" => {
                        let kind = event
                            .payload
                            .get("kind")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if kind == "agent_message" {
                            if let Some(content) =
                                event.payload.get("delta").and_then(Value::as_str)
                            {
                                final_text.push_str(content);
                                let _ = events.send(TaskExecutionEvent::MessageDelta {
                                    content: content.to_string(),
                                });
                            }
                        } else if kind == "tool_call" {
                            let output = event
                                .payload
                                .get("delta")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let _ = events.send(TaskExecutionEvent::ToolProgress {
                                id: event.item_id.clone().unwrap_or_default(),
                                output,
                            });
                        }
                    }
                    "item.started" => {
                        if let Some(tool) = event.payload.get("tool") {
                            let id = tool
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let name = tool
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let input = tool.get("input").cloned().unwrap_or_else(|| json!({}));
                            if let Some(item_id) = event.item_id.as_deref() {
                                tool_ids.insert(item_id.to_string(), id.clone());
                            }
                            let _ =
                                events.send(TaskExecutionEvent::ToolStarted { id, name, input });
                        }
                    }
                    "item.completed" | "item.failed" => {
                        if let Some(item) = event.payload.get("item") {
                            let kind = item.get("kind").and_then(Value::as_str).unwrap_or_default();
                            if kind == "tool_call"
                                || kind == "file_change"
                                || kind == "command_execution"
                            {
                                let id = completed_tool_id(
                                    &mut tool_ids,
                                    event.item_id.as_deref(),
                                    item.get("id").and_then(Value::as_str),
                                );
                                let name = item
                                    .get("summary")
                                    .and_then(Value::as_str)
                                    .unwrap_or("tool")
                                    .split(':')
                                    .next()
                                    .unwrap_or("tool")
                                    .trim()
                                    .to_string();
                                let output = item
                                    .get("detail")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string();
                                let metadata = item.get("metadata").cloned();
                                let _ = events.send(TaskExecutionEvent::ToolCompleted {
                                    id,
                                    name,
                                    success: event.event == "item.completed",
                                    output,
                                    metadata,
                                });
                            } else if kind == "status" {
                                let message = item
                                    .get("detail")
                                    .and_then(Value::as_str)
                                    .or_else(|| item.get("summary").and_then(Value::as_str))
                                    .unwrap_or_default()
                                    .to_string();
                                let _ = events.send(TaskExecutionEvent::Status { message });
                            } else if kind == "error" {
                                let message = item
                                    .get("detail")
                                    .and_then(Value::as_str)
                                    .or_else(|| item.get("summary").and_then(Value::as_str))
                                    .unwrap_or_default()
                                    .to_string();
                                let _ = events.send(TaskExecutionEvent::Error { message });
                            }
                        }
                    }
                    "turn.completed" => {
                        if let Some(turn_payload) = event.payload.get("turn") {
                            let status = turn_payload
                                .get("status")
                                .and_then(Value::as_str)
                                .unwrap_or("failed");
                            terminal_status = Some(match status {
                                "completed" => RuntimeTurnStatus::Completed,
                                "interrupted" => RuntimeTurnStatus::Interrupted,
                                "canceled" => RuntimeTurnStatus::Canceled,
                                _ => RuntimeTurnStatus::Failed,
                            });
                            terminal_error = turn_payload
                                .get("error")
                                .and_then(Value::as_str)
                                .map(ToString::to_string);
                        } else {
                            terminal_status = Some(RuntimeTurnStatus::Completed);
                        }
                    }
                    _ => {}
                }
            }

            if terminal_status.is_some() {
                break;
            }

            if made_progress {
                last_progress_at = std::time::Instant::now();
            }

            let cancel_expired =
                cancel_grace_deadline.is_some_and(|deadline| std::time::Instant::now() > deadline);
            if cancel_expired || last_progress_at.elapsed() > TURN_STALL_TIMEOUT {
                // The runtime wedged or ignored the delivered interrupt:
                // bail out (best-effort interrupt + archive) so one of the
                // bounded worker slots is not pinned forever.
                let reason = if cancel_expired {
                    "Task did not terminate after cancellation".to_string()
                } else {
                    format!(
                        "Task runtime stalled: no events for over {} seconds",
                        TURN_STALL_TIMEOUT.as_secs()
                    )
                };
                tracing::error!(
                    "Releasing worker for task {} on turn {}: {reason}",
                    task.id,
                    turn.id
                );
                let _ = events.send(TaskExecutionEvent::Status {
                    message: format!("{reason}; worker released"),
                });
                let _ = self
                    .runtime_threads
                    .interrupt_turn(&thread.id, &turn.id)
                    .await;
                let _ = self
                    .runtime_threads
                    .update_thread(
                        &thread.id,
                        UpdateThreadRequest {
                            archived: Some(true),
                            ..UpdateThreadRequest::default()
                        },
                    )
                    .await;
                return TaskExecutionResult {
                    status: TaskStatus::Failed,
                    result_text: if final_text.trim().is_empty() {
                        None
                    } else {
                        Some(final_text)
                    },
                    error: Some(reason),
                };
            }

            sleep(Duration::from_millis(40)).await;
        }

        match terminal_status.unwrap_or(RuntimeTurnStatus::Failed) {
            RuntimeTurnStatus::Completed => TaskExecutionResult {
                status: TaskStatus::Completed,
                result_text: if final_text.trim().is_empty() {
                    None
                } else {
                    Some(final_text)
                },
                error: None,
            },
            RuntimeTurnStatus::Interrupted | RuntimeTurnStatus::Canceled => TaskExecutionResult {
                status: TaskStatus::Canceled,
                result_text: if final_text.trim().is_empty() {
                    None
                } else {
                    Some(final_text)
                },
                error: None,
            },
            RuntimeTurnStatus::Queued
            | RuntimeTurnStatus::InProgress
            | RuntimeTurnStatus::Failed => TaskExecutionResult {
                status: TaskStatus::Failed,
                result_text: if final_text.trim().is_empty() {
                    None
                } else {
                    Some(final_text)
                },
                error: terminal_error.or_else(|| Some("Task ended unexpectedly".to_string())),
            },
        }
    }
}

/// Thread-safe task manager.
pub type SharedTaskManager = Arc<TaskManager>;

pub struct TaskManager {
    cfg: TaskManagerConfig,
    default_workspace: Mutex<PathBuf>,
    executor: Arc<dyn TaskExecutor>,
    tasks_dir: PathBuf,
    artifacts_dir: PathBuf,
    queue_path: PathBuf,
    state: Mutex<ManagerState>,
    notify: Notify,
    cancel_token: CancellationToken,
}

struct ManagerState {
    tasks: HashMap<String, TaskRecord>,
    queue: VecDeque<String>,
    running_cancel: HashMap<String, CancellationToken>,
    /// When a running task's record was last written for streamed text
    /// alone (see `apply_execution_events`).
    stream_persisted_at: HashMap<String, std::time::Instant>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct QueueFile {
    queue: Vec<String>,
}

impl TaskManager {
    /// Start the manager with the default DeepSeek executor.
    pub async fn start(cfg: TaskManagerConfig, api_config: Config) -> Result<SharedTaskManager> {
        let runtime_threads = Arc::new(RuntimeThreadManager::open(
            api_config.clone(),
            cfg.default_workspace.clone(),
            RuntimeThreadManagerConfig::from_task_data_dir(cfg.data_dir.clone()),
        )?);
        Self::start_with_runtime_manager(cfg, api_config, runtime_threads).await
    }

    /// Start the manager with an injected runtime thread manager.
    pub async fn start_with_runtime_manager(
        cfg: TaskManagerConfig,
        _api_config: Config,
        runtime_threads: SharedRuntimeThreadManager,
    ) -> Result<SharedTaskManager> {
        let executor: Arc<dyn TaskExecutor> =
            Arc::new(EngineTaskExecutor::new(runtime_threads.clone()));
        let manager = Self::start_with_executor(cfg, executor).await?;
        runtime_threads.attach_task_manager(manager.clone());
        Ok(manager)
    }

    /// Start the manager with a custom executor (used for tests).
    pub async fn start_with_executor(
        cfg: TaskManagerConfig,
        executor: Arc<dyn TaskExecutor>,
    ) -> Result<SharedTaskManager> {
        let workers = cfg.worker_count.clamp(1, MAX_WORKERS);
        let tasks_dir = cfg.data_dir.join("tasks");
        let artifacts_dir = cfg.data_dir.join("artifacts");
        let queue_path = cfg.data_dir.join("queue.json");
        fs::create_dir_all(&tasks_dir)
            .with_context(|| format!("Failed to create tasks dir {}", tasks_dir.display()))?;
        fs::create_dir_all(&artifacts_dir).with_context(|| {
            format!(
                "Failed to create task artifacts dir {}",
                artifacts_dir.display()
            )
        })?;

        let (tasks, queue, recovered) = load_state(&tasks_dir, &queue_path)?;

        let cancel_token = CancellationToken::new();
        let default_workspace = cfg.default_workspace.clone();
        let manager = Arc::new(Self {
            cfg,
            default_workspace: Mutex::new(default_workspace),
            executor,
            tasks_dir,
            artifacts_dir,
            queue_path,
            state: Mutex::new(ManagerState {
                tasks,
                queue,
                running_cancel: HashMap::new(),
                stream_persisted_at: HashMap::new(),
            }),
            notify: Notify::new(),
            cancel_token: cancel_token.clone(),
        });

        {
            let state = manager.state.lock().await;
            // Recovery rebuilt the queue and re-queued the records that
            // were running; only those are rewritten. The full rewrite of
            // every record that used to run here cost two fsyncs per task
            // ever created, at every startup.
            manager.persist_queue_locked(&state.queue)?;
            for id in &recovered {
                if let Some(task) = state.tasks.get(id) {
                    manager.persist_task_locked(task)?;
                }
            }
        }

        for _ in 0..workers {
            let manager_clone = Arc::clone(&manager);
            spawn_supervised(
                "task-manager-worker",
                std::panic::Location::caller(),
                async move {
                    manager_clone.worker_loop().await;
                },
            );
        }

        Ok(manager)
    }

    #[allow(dead_code)] // Public API for external callers (runtime API)
    pub fn shutdown(&self) {
        self.cancel_token.cancel();
        // Propagate to per-task tokens: `run_task`'s select! only races
        // `event_rx.recv()` against `exec_fut`, so a worker mid-execution
        // never observes the manager token — without cancelling the
        // running tasks too, in-flight work keeps running to completion
        // after shutdown.
        if let Ok(state) = self.state.try_lock() {
            for token in state.running_cancel.values() {
                token.cancel();
            }
        }
    }

    #[allow(dead_code)] // Public API for external callers
    pub fn is_shutdown(&self) -> bool {
        self.cancel_token.is_cancelled()
    }

    pub async fn default_workspace(&self) -> PathBuf {
        self.default_workspace.lock().await.clone()
    }

    /// Enqueue a new task.
    pub async fn add_task(&self, req: NewTaskRequest) -> Result<TaskRecord> {
        let prompt = req.prompt.trim().to_string();
        if prompt.is_empty() {
            bail!("Task prompt cannot be empty");
        }

        let task = TaskRecord {
            schema_version: CURRENT_TASK_SCHEMA_VERSION,
            id: format!("task_{}", &Uuid::new_v4().to_string()[..8]),
            prompt,
            model: req.model.unwrap_or_else(|| self.cfg.default_model.clone()),
            workspace: match req.workspace {
                Some(workspace) => workspace,
                None => self.default_workspace().await,
            },
            mode: req.mode.unwrap_or_else(|| self.cfg.default_mode.clone()),
            allow_shell: req.allow_shell.unwrap_or(self.cfg.allow_shell),
            trust_mode: req.trust_mode.unwrap_or(self.cfg.trust_mode),
            // Auto-approval must be opted into explicitly
            // (GHSA-72w5-pf8h-xfp4).
            auto_approve: req.auto_approve.unwrap_or(false),
            status: TaskStatus::Queued,
            created_at: Utc::now(),
            started_at: None,
            ended_at: None,
            duration_ms: None,
            result_summary: None,
            result_detail_path: None,
            error: None,
            thread_id: None,
            turn_id: None,
            runtime_event_count: 0,
            checklist: TaskChecklistState::default(),
            gates: Vec::new(),
            attempts: Vec::new(),
            artifacts: Vec::new(),
            github_events: Vec::new(),
            tool_calls: Vec::new(),
            timeline: vec![TaskTimelineEntry {
                timestamp: Utc::now(),
                kind: "queued".to_string(),
                summary: "Task queued".to_string(),
                detail_path: None,
            }],
        };

        {
            let mut state = self.state.lock().await;
            state.queue.push_back(task.id.clone());
            state.tasks.insert(task.id.clone(), task.clone());
            // The record first, then the queue: a crash between the two
            // leaves an orphan record, never a queued id without one. A
            // failed write undoes the insert, so `Err` means "not queued".
            if let Err(err) = self
                .persist_task_locked(&task)
                .and_then(|()| self.persist_queue_locked(&state.queue))
            {
                state.queue.retain(|queued_id| queued_id != &task.id);
                state.tasks.remove(&task.id);
                return Err(err);
            }
        }
        self.notify.notify_one();
        Ok(task)
    }

    /// List tasks, newest first.
    pub async fn list_tasks(&self, limit: Option<usize>) -> Vec<TaskSummary> {
        let state = self.state.lock().await;
        let mut items = state
            .tasks
            .values()
            .map(TaskSummary::from)
            .collect::<Vec<_>>();
        items.sort_by_key(|i| std::cmp::Reverse(i.created_at));
        if let Some(limit) = limit {
            items.truncate(limit);
        }
        items
    }

    /// Retrieve a task by full id or prefix.
    pub async fn get_task(&self, id_or_prefix: &str) -> Result<TaskRecord> {
        let state = self.state.lock().await;
        let id = resolve_task_id(&state.tasks, id_or_prefix)?;
        state
            .tasks
            .get(&id)
            .cloned()
            .ok_or_else(|| anyhow!("Task not found: {id_or_prefix}"))
    }

    /// Cancel a queued or running task by id/prefix.
    pub async fn cancel_task(&self, id_or_prefix: &str) -> Result<TaskRecord> {
        let mut state = self.state.lock().await;
        let id = resolve_task_id(&state.tasks, id_or_prefix)?;
        let now = Utc::now();

        let mut cancel_running = false;
        {
            let task = state
                .tasks
                .get_mut(&id)
                .ok_or_else(|| anyhow!("Task not found: {id}"))?;
            match task.status {
                TaskStatus::Queued => {
                    task.status = TaskStatus::Canceled;
                    task.ended_at = Some(now);
                    task.duration_ms = Some(0);
                    task.timeline.push(TaskTimelineEntry {
                        timestamp: now,
                        kind: "canceled".to_string(),
                        summary: "Task canceled before execution".to_string(),
                        detail_path: None,
                    });
                    state.queue.retain(|queued_id| queued_id != &id);
                }
                TaskStatus::Running => {
                    cancel_running = true;
                    task.timeline.push(TaskTimelineEntry {
                        timestamp: now,
                        kind: "cancel_requested".to_string(),
                        summary: "Cancellation requested".to_string(),
                        detail_path: None,
                    });
                }
                _ => {}
            }
        }

        if cancel_running && let Some(token) = state.running_cancel.get(&id) {
            token.cancel();
        }

        // Only this task and the queue changed. The cancel has already
        // taken effect in memory (a running task's token is cancelled),
        // so a failed write is logged, not reported as "not canceled".
        if let Err(err) = self.persist_queue_locked(&state.queue).and_then(|()| {
            state
                .tasks
                .get(&id)
                .ok_or_else(|| anyhow!("Task not found: {id}"))
                .and_then(|task| self.persist_task_locked(task))
        }) {
            tracing::warn!("Task {id} canceled but not persisted: {err}");
        }
        state
            .tasks
            .get(&id)
            .cloned()
            .ok_or_else(|| anyhow!("Task not found: {id}"))
    }

    /// Return aggregate status counters.
    pub async fn counts(&self) -> TaskCounts {
        let state = self.state.lock().await;
        let mut counts = TaskCounts::default();
        for task in state.tasks.values() {
            match task.status {
                TaskStatus::Queued => counts.queued += 1,
                TaskStatus::Running => counts.running += 1,
                TaskStatus::Completed => counts.completed += 1,
                TaskStatus::Failed => counts.failed += 1,
                TaskStatus::Canceled => counts.canceled += 1,
            }
        }
        counts
    }

    /// Root directory for durable task state.
    #[must_use]
    pub fn data_dir(&self) -> PathBuf {
        self.cfg.data_dir.clone()
    }

    /// Resolve a task artifact reference to an absolute path, confined to
    /// the task data root. References come from model-supplied task
    /// metadata (`patch_path`, `TaskArtifactRef.path`), so absolute inputs
    /// and `..`/prefix escapes are rejected rather than resolved — mirrors
    /// `codesmith_session::artifacts::session_artifact_absolute_path`.
    pub fn artifact_absolute_path(&self, path: &Path) -> Result<PathBuf> {
        use std::path::Component;
        if path.is_absolute()
            || path.components().any(|component| {
                matches!(
                    component,
                    Component::ParentDir | Component::Prefix(_) | Component::RootDir
                )
            })
        {
            anyhow::bail!(
                "task artifact reference escapes the task data root: {}",
                path.display()
            );
        }
        Ok(self.cfg.data_dir.join(path))
    }

    /// Write a durable task artifact and return the persisted path reference.
    pub fn write_task_artifact(
        &self,
        task_id: &str,
        label: &str,
        content: &str,
    ) -> Result<PathBuf> {
        self.write_artifact(task_id, label, content)
    }

    /// Apply model-visible tool metadata to a task and persist it.
    pub async fn record_tool_metadata(
        &self,
        id_or_prefix: &str,
        metadata: &Value,
    ) -> Result<TaskRecord> {
        let mut state = self.state.lock().await;
        let id = resolve_task_id(&state.tasks, id_or_prefix)?;
        let updated = {
            let task = state
                .tasks
                .get_mut(&id)
                .ok_or_else(|| anyhow!("Task not found: {id}"))?;
            self.apply_task_update_metadata(task, Some(metadata))?;
            task.clone()
        };
        self.persist_task_locked(&updated)?;
        Ok(updated)
    }

    async fn worker_loop(self: Arc<Self>) {
        'drain: loop {
            if self.cancel_token.is_cancelled() {
                tracing::debug!("Worker exiting due to shutdown");
                break;
            }
            let next = {
                let mut state = self.state.lock().await;
                match state.queue.pop_front() {
                    None => None,
                    Some(task_id) => {
                        if let Some(task) = state.tasks.get_mut(&task_id) {
                            if task.status != TaskStatus::Queued {
                                let _ = self.persist_queue_locked(&state.queue);
                                // A stale/duplicate id was skipped — keep
                                // draining instead of parking on
                                // `notified()`: runnable entries may still
                                // be queued behind it, and the next
                                // `add_task` notify is not guaranteed.
                                continue 'drain;
                            }
                            let now = Utc::now();
                            task.status = TaskStatus::Running;
                            task.started_at = Some(now);
                            task.ended_at = None;
                            task.duration_ms = None;
                            task.error = None;
                            task.timeline.push(TaskTimelineEntry {
                                timestamp: now,
                                kind: "running".to_string(),
                                summary: "Task started".to_string(),
                                detail_path: None,
                            });

                            let request = {
                                ExecutionTask {
                                    id: task.id.clone(),
                                    prompt: task.prompt.clone(),
                                    model: task.model.clone(),
                                    workspace: task.workspace.clone(),
                                    mode_label: task.mode.clone(),
                                    allow_shell: task.allow_shell,
                                    trust_mode: task.trust_mode,
                                    auto_approve: task.auto_approve,
                                }
                            };
                            let cancel = CancellationToken::new();
                            state.running_cancel.insert(task_id.clone(), cancel.clone());

                            // The queue lost its head and this task changed.
                            if let Err(err) =
                                self.persist_queue_locked(&state.queue).and_then(|()| {
                                    state
                                        .tasks
                                        .get(&task_id)
                                        .ok_or_else(|| anyhow!("Task not found: {task_id}"))
                                        .and_then(|task| self.persist_task_locked(task))
                                })
                            {
                                tracing::error!("Failed to persist task start: {err}");
                            }
                            Some((task_id, request, cancel))
                        } else {
                            let _ = self.persist_queue_locked(&state.queue);
                            None
                        }
                    }
                }
            };

            let Some((task_id, request, cancel)) = next else {
                tokio::select! {
                    _ = self.cancel_token.cancelled() => {
                        tracing::debug!("Worker exiting during wait");
                        break;
                    }
                    _ = self.notify.notified() => {}
                }
                continue;
            };

            self.run_task(task_id, request, cancel).await;
        }
    }

    async fn run_task(&self, task_id: String, request: ExecutionTask, cancel: CancellationToken) {
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let exec_fut = self
            .executor
            .execute(request.clone(), event_tx, cancel.clone());
        tokio::pin!(exec_fut);

        let result = loop {
            tokio::select! {
                maybe_event = event_rx.recv() => {
                    if let Some(event) = maybe_event {
                        // Everything the executor has queued so far: one
                        // record write for the batch, not one per event.
                        let mut batch = vec![event];
                        while let Ok(event) = event_rx.try_recv() {
                            batch.push(event);
                        }
                        if let Err(err) = self.apply_execution_events(&task_id, batch).await {
                            tracing::error!("Failed to apply task events for {task_id}: {err}");
                        }
                    }
                }
                exec_result = &mut exec_fut => {
                    break exec_result;
                }
            }
        };

        let mut trailing = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            trailing.push(event);
        }
        if !trailing.is_empty()
            && let Err(err) = self.apply_execution_events(&task_id, trailing).await
        {
            tracing::error!("Failed to apply trailing task events for {task_id}: {err}");
        }

        if let Err(err) = self
            .finish_task(&task_id, result, cancel, &request.mode_label)
            .await
        {
            tracing::error!("Failed to finalize task {task_id}: {err}");
        }
    }

    /// Apply a drained batch of executor events and write the record once.
    /// Deltas arrive many times a second and add no timeline entry of their
    /// own; a batch that carried nothing but streamed text is written at
    /// most every [`STREAM_PERSIST_INTERVAL`], so the record on disk may
    /// trail the stream by that much — the next other event and
    /// `finish_task` write it. Every other batch is written at once.
    async fn apply_execution_events(
        &self,
        task_id: &str,
        events: Vec<TaskExecutionEvent>,
    ) -> Result<()> {
        let mut streamed_only = true;
        {
            let mut state = self.state.lock().await;
            let ManagerState {
                tasks,
                stream_persisted_at,
                ..
            } = &mut *state;
            let Some(task) = tasks.get_mut(task_id) else {
                return Ok(());
            };
            for event in events {
                streamed_only &= self.apply_execution_event(task, event)?;
            }
            let now = std::time::Instant::now();
            let due = !streamed_only
                || stream_persisted_at
                    .get(task_id)
                    .is_none_or(|last| now.duration_since(*last) >= STREAM_PERSIST_INTERVAL);
            if due {
                stream_persisted_at.insert(task_id.to_string(), now);
                self.persist_task_locked(task)?;
            }
        }
        Ok(())
    }

    /// Apply one event to a task record. Returns whether it was streamed
    /// text only (a delta), which may be persisted lazily.
    fn apply_execution_event(
        &self,
        task: &mut TaskRecord,
        event: TaskExecutionEvent,
    ) -> Result<bool> {
        let streamed = match &event {
            TaskExecutionEvent::MessageDelta { .. } | TaskExecutionEvent::ToolProgress { .. } => {
                true
            }
            TaskExecutionEvent::RuntimeEvent { event, .. } => event == "item.delta",
            _ => false,
        };

        match event {
            TaskExecutionEvent::ThreadLinked { thread_id, turn_id } => {
                task.thread_id = Some(thread_id.clone());
                task.turn_id = Some(turn_id.clone());
                task.timeline.push(TaskTimelineEntry {
                    timestamp: Utc::now(),
                    kind: "runtime_link".to_string(),
                    summary: format!("Linked runtime thread {thread_id} turn {turn_id}"),
                    detail_path: None,
                });
            }
            TaskExecutionEvent::Status { message } => {
                task.timeline.push(TaskTimelineEntry {
                    timestamp: Utc::now(),
                    kind: "status".to_string(),
                    summary: summarize_text(&message, TIMELINE_SUMMARY_LIMIT),
                    detail_path: None,
                });
            }
            TaskExecutionEvent::MessageDelta { content } => {
                if !content.trim().is_empty() {
                    append_streamed(&mut task.timeline, "message", "", &content);
                }
            }
            TaskExecutionEvent::ToolStarted { id, name, input } => {
                let input_summary = summarize_json(&input);
                task.tool_calls.push(TaskToolCallSummary {
                    id: id.clone(),
                    name: name.clone(),
                    status: TaskToolStatus::Running,
                    started_at: Utc::now(),
                    ended_at: None,
                    duration_ms: None,
                    input_summary: input_summary.clone(),
                    output_summary: None,
                    detail_path: None,
                    patch_ref: None,
                });
                let summary = input_summary
                    .map(|s| format!("{name} started ({s})"))
                    .unwrap_or_else(|| format!("{name} started"));
                task.timeline.push(TaskTimelineEntry {
                    timestamp: Utc::now(),
                    kind: "tool_started".to_string(),
                    summary,
                    detail_path: None,
                });
            }
            TaskExecutionEvent::ToolProgress { id, output } => {
                append_streamed(
                    &mut task.timeline,
                    "tool_progress",
                    &format!("{id}: "),
                    &output,
                );
            }
            TaskExecutionEvent::ToolCompleted {
                id,
                name,
                success,
                output,
                metadata,
            } => {
                let now = Utc::now();
                let detail_path = self.artifact_if_large(&task.id, &name, &output)?;
                let output_summary = summarize_text(&output, TIMELINE_SUMMARY_LIMIT);
                let patch_ref = if name == "apply_patch" {
                    detail_path.clone()
                } else {
                    None
                };

                if let Some(call) = task.tool_calls.iter_mut().find(|call| call.id == id) {
                    call.status = if success {
                        TaskToolStatus::Success
                    } else {
                        TaskToolStatus::Failed
                    };
                    call.ended_at = Some(now);
                    call.duration_ms = Some(duration_ms(call.started_at, now));
                    call.output_summary = Some(output_summary.clone());
                    call.detail_path = detail_path.clone();
                    call.patch_ref = patch_ref.clone();

                    if call.duration_ms.is_none()
                        && let Some(duration) = metadata
                            .as_ref()
                            .and_then(|m| m.get("duration_ms"))
                            .and_then(Value::as_u64)
                    {
                        call.duration_ms = Some(duration);
                    }
                }

                let status = if success { "success" } else { "failed" };
                task.timeline.push(TaskTimelineEntry {
                    timestamp: now,
                    kind: "tool_completed".to_string(),
                    summary: format!("{name} {status}: {output_summary}"),
                    detail_path: detail_path.clone(),
                });
                if let Some(patch_ref) = patch_ref {
                    task.timeline.push(TaskTimelineEntry {
                        timestamp: now,
                        kind: "patch_ref".to_string(),
                        summary: format!("Patch artifact: {}", patch_ref.display()),
                        detail_path: Some(patch_ref),
                    });
                }

                self.apply_task_update_metadata(task, metadata.as_ref())?;
            }
            TaskExecutionEvent::Error { message } => {
                task.timeline.push(TaskTimelineEntry {
                    timestamp: Utc::now(),
                    kind: "error".to_string(),
                    summary: summarize_text(&message, TIMELINE_SUMMARY_LIMIT),
                    detail_path: None,
                });
            }
            TaskExecutionEvent::RuntimeEvent {
                seq,
                event,
                summary,
            } => {
                task.runtime_event_count = task.runtime_event_count.saturating_add(1);
                // A delta is already captured as message / tool-progress
                // text. One line per delta grew the record without bound,
                // and every line meant a rewrite of the whole record.
                if event != "item.delta" {
                    task.timeline.push(TaskTimelineEntry {
                        timestamp: Utc::now(),
                        kind: "runtime_event".to_string(),
                        summary: format!("#{seq} {event}: {summary}"),
                        detail_path: None,
                    });
                }
            }
        }

        Ok(streamed)
    }

    async fn finish_task(
        &self,
        task_id: &str,
        mut result: TaskExecutionResult,
        cancel: CancellationToken,
        mode_label: &str,
    ) -> Result<()> {
        let mut state = self.state.lock().await;
        state.running_cancel.remove(task_id);
        state.stream_persisted_at.remove(task_id);
        let Some(task) = state.tasks.get_mut(task_id) else {
            return Ok(());
        };

        let now = Utc::now();
        if cancel.is_cancelled() && result.status == TaskStatus::Completed {
            // A cancel landing in the window between the executor
            // returning Completed and this lock being acquired must not
            // discard a fully-completed task's output: the work succeeded.
            // Mark it canceled (the user asked) but keep the result — only
            // an executor that itself observed cancellation (returned
            // Canceled) carries no result.
            result.status = TaskStatus::Canceled;
            result.error = None;
        }

        task.status = result.status;
        task.mode = mode_label.to_string();
        task.ended_at = Some(now);
        task.duration_ms = task.started_at.map(|start| duration_ms(start, now));
        task.error = result.error.clone();
        task.timeline.push(TaskTimelineEntry {
            timestamp: now,
            kind: "finished".to_string(),
            summary: match result.status {
                TaskStatus::Completed => "Task completed".to_string(),
                TaskStatus::Failed => format!(
                    "Task failed: {}",
                    result
                        .error
                        .as_deref()
                        .map(|e| summarize_text(e, TIMELINE_SUMMARY_LIMIT))
                        .unwrap_or_else(|| "unknown error".to_string())
                ),
                TaskStatus::Canceled => "Task canceled".to_string(),
                TaskStatus::Queued | TaskStatus::Running => {
                    format!("Task ended in unexpected state: {mode_label}")
                }
            },
            detail_path: None,
        });

        if let Some(text) = result.result_text {
            let detail_path = self.artifact_if_large(task_id, "result", &text)?;
            task.result_summary = Some(summarize_text(&text, TIMELINE_SUMMARY_LIMIT));
            task.result_detail_path = detail_path.clone();
            if let Some(detail_path) = detail_path {
                task.timeline.push(TaskTimelineEntry {
                    timestamp: now,
                    kind: "result_ref".to_string(),
                    summary: format!("Result artifact: {}", detail_path.display()),
                    detail_path: Some(detail_path),
                });
            }
        } else if result.status == TaskStatus::Completed {
            task.result_summary = Some("(no textual output)".to_string());
        }

        // The queue did not change here: the id left it at pick-up.
        self.persist_task_locked(task)?;
        Ok(())
    }

    fn artifact_if_large(
        &self,
        task_id: &str,
        label: &str,
        content: &str,
    ) -> Result<Option<PathBuf>> {
        if content.len() < ARTIFACT_THRESHOLD {
            return Ok(None);
        }
        self.write_artifact(task_id, label, content).map(Some)
    }

    fn write_artifact(&self, task_id: &str, label: &str, content: &str) -> Result<PathBuf> {
        // Defense in depth: `task_id` is joined into a path (task ids are
        // generated `task_<hex>`, but the tool input path accepts raw ids).
        codesmith_agent_runtime::utils::require_safe_path_component(task_id)?;
        let artifact_dir = self.artifacts_dir.join(task_id);
        fs::create_dir_all(&artifact_dir)
            .with_context(|| format!("Failed to create artifact dir {}", artifact_dir.display()))?;
        let stamp = Utc::now().format("%Y%m%dT%H%M%S%.3fZ");
        // The millisecond stamp plus label is not unique: two same-label
        // artifacts inside one millisecond (concurrent gates, repeated
        // same-name tool calls, finalize re-writes) produced identical
        // filenames and silently overwrote earlier evidence. A uuid
        // fragment guarantees the second write lands beside the first.
        let unique = &uuid::Uuid::new_v4().simple().to_string()[..6];
        let filename = format!("{stamp}_{}-{unique}.txt", sanitize_filename(label));
        let absolute = artifact_dir.join(filename);
        fs::write(&absolute, content)
            .with_context(|| format!("Failed to write artifact {}", absolute.display()))?;
        let relative = absolute
            .strip_prefix(&self.cfg.data_dir)
            .map(PathBuf::from)
            .unwrap_or(absolute);
        Ok(relative)
    }

    fn apply_task_update_metadata(
        &self,
        task: &mut TaskRecord,
        metadata: Option<&Value>,
    ) -> Result<()> {
        let Some(updates) = metadata.and_then(|m| m.get("task_updates")) else {
            return Ok(());
        };
        let now = Utc::now();

        if let Some(value) = updates.get("checklist") {
            let mut checklist: TaskChecklistState = serde_json::from_value(value.clone())
                .context("Failed to parse checklist task update")?;
            checklist.updated_at = checklist.updated_at.or(Some(now));
            task.checklist = checklist;
            task.timeline.push(TaskTimelineEntry {
                timestamp: now,
                kind: "checklist".to_string(),
                summary: format!(
                    "Checklist updated: {} item(s), {}% complete",
                    task.checklist.items.len(),
                    task.checklist.completion_pct
                ),
                detail_path: None,
            });
        }

        if let Some(value) = updates.get("gate") {
            let gate: TaskGateRecord = serde_json::from_value(value.clone())
                .context("Failed to parse gate task update")?;
            let summary = format!("Gate {} {}: {}", gate.gate, gate.status, gate.summary);
            task.gates.retain(|existing| existing.id != gate.id);
            task.gates.push(gate.clone());
            task.timeline.push(TaskTimelineEntry {
                timestamp: now,
                kind: "gate".to_string(),
                summary: summarize_text(&summary, TIMELINE_SUMMARY_LIMIT),
                detail_path: gate.log_path,
            });
        }

        if let Some(value) = updates.get("attempt") {
            let attempt: TaskAttemptRecord = serde_json::from_value(value.clone())
                .context("Failed to parse attempt task update")?;
            task.attempts.retain(|existing| existing.id != attempt.id);
            task.attempts.push(attempt.clone());
            task.timeline.push(TaskTimelineEntry {
                timestamp: now,
                kind: "pr_attempt".to_string(),
                summary: format!(
                    "Attempt {}/{} recorded for {}",
                    attempt.attempt_index, attempt.attempt_count, attempt.attempt_group_id
                ),
                detail_path: attempt.patch_path,
            });
        }

        if let Some(value) = updates.get("artifacts")
            && let Some(items) = value.as_array()
        {
            for item in items {
                let artifact: TaskArtifactRef = serde_json::from_value(item.clone())
                    .context("Failed to parse artifact task update")?;
                task.timeline.push(TaskTimelineEntry {
                    timestamp: now,
                    kind: "artifact".to_string(),
                    summary: format!("{}: {}", artifact.label, artifact.summary),
                    detail_path: Some(artifact.path.clone()),
                });
                task.artifacts.push(artifact);
            }
        }

        if let Some(value) = updates.get("github_event") {
            let event: TaskGithubEvent = serde_json::from_value(value.clone())
                .context("Failed to parse GitHub task update")?;
            task.timeline.push(TaskTimelineEntry {
                timestamp: now,
                kind: "github".to_string(),
                summary: format!(
                    "{} {}#{}: {}",
                    event.action, event.target, event.number, event.summary
                ),
                detail_path: None,
            });
            task.github_events.push(event);
        }

        Ok(())
    }

    fn persist_queue_locked(&self, queue: &VecDeque<String>) -> Result<()> {
        write_json_atomic(
            &self.queue_path,
            &QueueFile {
                queue: queue.iter().cloned().collect(),
            },
        )
    }

    fn persist_task_locked(&self, task: &TaskRecord) -> Result<()> {
        let path = self.tasks_dir.join(format!("{}.json", task.id));
        write_json_atomic(&path, task)
    }
}

/// What [`load_state`] reads back: the records, the queue, and the
/// ids of the records recovery re-queued.
type LoadedState = (HashMap<String, TaskRecord>, VecDeque<String>, Vec<String>);

/// Load the records and the queue, re-queuing the records that were
/// running when the process went away. The third element names those,
/// so startup rewrites only what recovery changed.
fn load_state(tasks_dir: &Path, queue_path: &Path) -> Result<LoadedState> {
    let mut tasks = HashMap::new();
    let mut recovered = Vec::new();
    if tasks_dir.exists() {
        for entry in fs::read_dir(tasks_dir)
            .with_context(|| format!("Failed to read tasks dir {}", tasks_dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let content = fs::read_to_string(&path)
                .with_context(|| format!("Failed to read task file {}", path.display()))?;
            let mut task: TaskRecord = serde_json::from_str(&content)
                .with_context(|| format!("Failed to parse task file {}", path.display()))?;
            if task.schema_version > CURRENT_TASK_SCHEMA_VERSION {
                bail!(
                    "Task schema v{} is newer than supported v{}",
                    task.schema_version,
                    CURRENT_TASK_SCHEMA_VERSION
                );
            }
            if task.status == TaskStatus::Running {
                recovered.push(task.id.clone());
                task.status = TaskStatus::Queued;
                task.started_at = None;
                task.ended_at = None;
                task.duration_ms = None;
                task.timeline.push(TaskTimelineEntry {
                    timestamp: Utc::now(),
                    kind: "recovered".to_string(),
                    summary: "Recovered from restart and re-queued".to_string(),
                    detail_path: None,
                });
            }
            tasks.insert(task.id.clone(), task);
        }
    }

    let mut queue = if queue_path.exists() {
        let content = fs::read_to_string(queue_path)
            .with_context(|| format!("Failed to read queue file {}", queue_path.display()))?;
        let parsed: QueueFile = serde_json::from_str(&content)
            .with_context(|| format!("Failed to parse queue file {}", queue_path.display()))?;
        VecDeque::from(parsed.queue)
    } else {
        VecDeque::new()
    };

    queue.retain(|id| {
        tasks
            .get(id)
            .is_some_and(|task| task.status == TaskStatus::Queued)
    });

    let known = queue.iter().cloned().collect::<HashSet<_>>();
    let mut missing = tasks
        .values()
        .filter(|task| task.status == TaskStatus::Queued && !known.contains(&task.id))
        .map(|task| task.id.clone())
        .collect::<Vec<_>>();
    missing.sort();
    for id in missing {
        queue.push_back(id);
    }

    Ok((tasks, queue, recovered))
}

/// Append a piece of streamed text to the timeline. Consecutive pieces of
/// one stream share an entry — the previous one while it is the newest
/// entry of the same kind and still under the summary limit — so a long
/// stream costs a handful of entries instead of one per delta. Control
/// characters are dropped the way `summarize_text` drops them.
fn append_streamed(timeline: &mut Vec<TaskTimelineEntry>, kind: &str, prefix: &str, piece: &str) {
    let room = |entry: &TaskTimelineEntry| {
        TIMELINE_SUMMARY_LIMIT.saturating_sub(entry.summary.chars().count())
    };
    if let Some(last) = timeline.last_mut()
        && last.kind == kind
        && last.summary.starts_with(prefix)
        && room(last) > 0
    {
        let taken: String = kept_chars(piece).take(room(last)).collect();
        last.summary.push_str(&taken);
        return;
    }
    let budget = TIMELINE_SUMMARY_LIMIT.saturating_sub(prefix.chars().count());
    let head: String = kept_chars(piece).take(budget).collect();
    if head.is_empty() {
        return;
    }
    timeline.push(TaskTimelineEntry {
        timestamp: Utc::now(),
        kind: kind.to_string(),
        summary: format!("{prefix}{head}"),
        detail_path: None,
    });
}

fn kept_chars(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars()
        .filter(|&c| !c.is_control() || c == '\n' || c == '\t')
}

/// The id a completion reports its tool call under. `item.completed`
/// carries the runtime item id; the start announced the wire tool-use id,
/// which is what the task record keys the call by.
fn completed_tool_id(
    tool_ids: &mut HashMap<String, String>,
    item_id: Option<&str>,
    payload_id: Option<&str>,
) -> String {
    item_id
        .and_then(|item_id| tool_ids.remove(item_id))
        .or_else(|| payload_id.map(ToOwned::to_owned))
        .unwrap_or_default()
}

fn resolve_task_id(tasks: &HashMap<String, TaskRecord>, id_or_prefix: &str) -> Result<String> {
    if tasks.contains_key(id_or_prefix) {
        return Ok(id_or_prefix.to_string());
    }
    let matches = tasks
        .keys()
        .filter(|id| id.starts_with(id_or_prefix))
        .cloned()
        .collect::<Vec<_>>();
    match matches.len() {
        0 => bail!("Task not found: {id_or_prefix}"),
        1 => Ok(matches[0].clone()),
        _ => bail!(
            "Ambiguous task prefix '{}': matches {} tasks",
            id_or_prefix,
            matches.len()
        ),
    }
}

fn summarize_json(value: &Value) -> Option<String> {
    let text = serde_json::to_string(value).ok()?;
    Some(summarize_text(&text, TIMELINE_SUMMARY_LIMIT))
}

fn sanitize_filename(input: &str) -> String {
    let mut out = String::new();
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "artifact".to_string()
    } else {
        out
    }
}

fn duration_ms(start: DateTime<Utc>, end: DateTime<Utc>) -> u64 {
    let millis = (end - start).num_milliseconds();
    if millis.is_negative() {
        0
    } else {
        u64::try_from(millis).unwrap_or(u64::MAX)
    }
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directory {}", parent.display()))?;
    }
    let payload = serde_json::to_string_pretty(value)?;
    codesmith_agent_runtime::utils::write_atomic(path, payload.as_bytes())
        .with_context(|| format!("Failed to write {}", path.display()))
}

/// Default task manager data location (`~/.codesmith/tasks`).
#[must_use]
pub fn default_tasks_dir() -> PathBuf {
    if let Some(path) = codesmith_config::codesmith_env("TASKS_DIR") {
        return PathBuf::from(path);
    }
    // `codesmith_home()` is already `~/.codesmith` (or `$CODESMITH_HOME`).
    codesmith_config::codesmith_home()
        .map(|home| home.join("tasks"))
        .unwrap_or_else(|_| PathBuf::from(".codesmith").join("tasks"))
}

/// The state directories v0.10–v0.12 wrote one level too deep: the three
/// location helpers appended `.codesmith` to a `codesmith_home()` that
/// already ended in it, so snapshots, tasks and pasted images landed under
/// `<home>/.codesmith/` until `e5585a29` fixed the helpers. Each name is
/// the segment its helper joins today — `snapshot_dir_for`,
/// [`default_tasks_dir`], `crate::media::clipboard_images_dir` — and
/// `legacy_subdirs_are_the_location_helpers_segments` pins that.
const LEGACY_NESTED_SUBDIRS: [&str; 3] = ["snapshots", "tasks", "clipboard-images"];

/// Move the state v0.10–v0.12 left under `<home>/.codesmith/` up to
/// `<home>/`, where the location helpers read it since `e5585a29`.
///
/// Called once per process start, before anything opens those directories:
/// a reader that starts first sees an empty store, and a writer that starts
/// first turns every legacy entry into a name conflict. Blocking filesystem
/// work, so the body runs under `spawn_blocking`. Nothing here can fail
/// startup.
///
/// Per entry: a name the new location lacks is moved (a directory whole);
/// a name both hold as directories is merged one level down; anything else
/// keeps the new entry and leaves the legacy one in place. Nothing is
/// deleted but a directory left empty, and nothing is overwritten. A later
/// start finds no legacy directory and does nothing.
///
/// Known limitations:
/// - `CODESMITH_TASKS_DIR` is not consulted: legacy tasks move to
///   `<home>/tasks`, the default location;
/// - only [`LEGACY_NESTED_SUBDIRS`] move — anything else under
///   `<home>/.codesmith/` stays, and keeps the directory;
/// - two processes making their first start at the same moment are not
///   serialized: a move that loses the race fails, is warned, and leaves
///   its entry in place;
/// - a legacy directory on another filesystem (`rename` fails) stays whole.
pub(crate) async fn migrate_legacy_nested_home() {
    let Ok(home) = codesmith_config::codesmith_home() else {
        // An unresolvable home fails loud wherever state is first needed.
        return;
    };
    if let Err(err) = tokio::task::spawn_blocking(move || migrate_nested_home(&home)).await {
        tracing::warn!(
            %err,
            "legacy nested-home migration did not finish; its data stays where it is"
        );
    }
}

/// Blocking body of [`migrate_legacy_nested_home`], over an explicit CodeSmith
/// home.
fn migrate_nested_home(home: &Path) {
    let legacy = home.join(codesmith_config::CODESMITH_APP_DIR);
    // `$HOME/.codesmith` is the default home, never a legacy nesting: with
    // `CODESMITH_HOME=$HOME` it is `<home>/.codesmith` as well, and its
    // directories are live state.
    if dirs::home_dir()
        .is_some_and(|user_home| legacy == user_home.join(codesmith_config::CODESMITH_APP_DIR))
    {
        return;
    }
    match std::fs::symlink_metadata(&legacy) {
        Ok(meta) if meta.is_dir() => {}
        // Absent on every start after the migration; a symlink is not ours to
        // walk into.
        Ok(_) => return,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
        Err(err) => {
            tracing::warn!(
                %err,
                legacy = %legacy.display(),
                "legacy nested-home migration could not read the legacy directory; its data stays where it is"
            );
            return;
        }
    }
    for sub in LEGACY_NESTED_SUBDIRS {
        merge_tree(&legacy.join(sub), &home.join(sub));
    }
    // Succeeds only while nothing is left: unknown entries keep the directory.
    let _ = std::fs::remove_dir(&legacy);
}

/// Move every entry of `from` that `to` lacks; where both hold a directory of
/// the same name, merge one level down; anything else keeps the new entry and
/// leaves the legacy one in place. A `from` left empty is removed.
fn merge_tree(from: &Path, to: &Path) {
    let entries = match std::fs::read_dir(from) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
        Err(err) => {
            tracing::warn!(
                %err,
                dir = %from.display(),
                "legacy entry left in place: its directory could not be read"
            );
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                tracing::warn!(
                    %err,
                    dir = %from.display(),
                    "legacy entry left in place: it could not be read"
                );
                continue;
            }
        };
        let name = entry.file_name();
        let (old, new) = (from.join(&name), to.join(&name));
        // `read_dir` reports a symlink itself: one moves as a single entry and
        // is never walked into.
        let old_is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
        let target = std::fs::symlink_metadata(&new);
        if matches!(&target, Ok(meta) if meta.is_dir()) && old_is_dir {
            merge_tree(&old, &new);
        } else if matches!(&target, Err(err) if err.kind() == std::io::ErrorKind::NotFound) {
            if let Err(err) = std::fs::create_dir_all(to).and_then(|()| std::fs::rename(&old, &new))
            {
                tracing::warn!(
                    %err,
                    legacy = %old.display(),
                    target = %new.display(),
                    "legacy entry could not be moved and stays where it is"
                );
            }
        } else if target.is_ok() {
            tracing::info!(
                legacy = %old.display(),
                kept = %new.display(),
                "both locations hold this entry: the newer one stays in use, the legacy copy is left in place"
            );
        } else {
            tracing::warn!(
                error = %target.unwrap_err(),
                target = %new.display(),
                "legacy entry left in place: the new location could not be inspected"
            );
        }
    }
    let _ = std::fs::remove_dir(from);
}

/// Wait for a task to reach a terminal status (tests and API helpers).
#[cfg(test)]
pub async fn wait_for_terminal_state(
    manager: &TaskManager,
    task_id: &str,
    timeout: StdDuration,
) -> Result<TaskRecord> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let task = manager.get_task(task_id).await?;
        if task.status.is_terminal() {
            return Ok(task);
        }
        if std::time::Instant::now() >= deadline {
            bail!("Timed out waiting for task {task_id}");
        }
        sleep(StdDuration::from_millis(50)).await;
    }
}

/// Tool-facing durable task surface. Delegates to the inherent `TaskManager`
/// methods via fully-qualified `TaskManager::<method>` so the calls resolve to
/// the inherent impl rather than recursing through the trait method of the
/// same name. `SharedTaskManager` carries no outer mutex, so no extra locking
/// is needed: async methods forward to the inherent async methods (which lock
/// the interior `tokio::Mutex`), and the lock-free sync helpers forward
/// verbatim.
#[async_trait]
impl TaskManagerHost for TaskManager {
    async fn add_task(&self, req: NewTaskRequest) -> Result<TaskRecord> {
        TaskManager::add_task(self, req).await
    }
    async fn list_tasks(&self, limit: Option<usize>) -> Vec<TaskSummary> {
        TaskManager::list_tasks(self, limit).await
    }
    async fn get_task(&self, id_or_prefix: &str) -> Result<TaskRecord> {
        TaskManager::get_task(self, id_or_prefix).await
    }
    async fn cancel_task(&self, id_or_prefix: &str) -> Result<TaskRecord> {
        TaskManager::cancel_task(self, id_or_prefix).await
    }
    async fn record_tool_metadata(
        &self,
        id_or_prefix: &str,
        metadata: &Value,
    ) -> Result<TaskRecord> {
        TaskManager::record_tool_metadata(self, id_or_prefix, metadata).await
    }
    fn artifact_absolute_path(&self, path: &Path) -> Result<PathBuf> {
        TaskManager::artifact_absolute_path(self, path)
    }
    fn write_task_artifact(&self, task_id: &str, label: &str, content: &str) -> Result<PathBuf> {
        TaskManager::write_task_artifact(self, task_id, label, content)
    }
}

/// Trait-erase a concrete [`SharedTaskManager`] into the portable
/// [`TaskManagerHost`] surface used by `RuntimeToolServices`.
/// `SharedTaskManager` is `Arc<TaskManager>`, so this is an unsized coercion —
/// no bridge needed.
#[must_use]
pub fn wrap_task_manager(tm: SharedTaskManager) -> Arc<dyn TaskManagerHost> {
    tm
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tokio::time::Duration;

    struct MockExecutor;

    #[async_trait]
    impl TaskExecutor for MockExecutor {
        async fn execute(
            &self,
            task: ExecutionTask,
            events: mpsc::UnboundedSender<TaskExecutionEvent>,
            cancel: CancellationToken,
        ) -> TaskExecutionResult {
            let _ = events.send(TaskExecutionEvent::Status {
                message: format!("running {}", task.id),
            });
            let _ = events.send(TaskExecutionEvent::ThreadLinked {
                thread_id: "thr_test".to_string(),
                turn_id: "turn_test".to_string(),
            });
            let _ = events.send(TaskExecutionEvent::ToolStarted {
                id: "tool_1".to_string(),
                name: "read_file".to_string(),
                input: serde_json::json!({ "path": "README.md" }),
            });
            sleep(Duration::from_millis(50)).await;
            if cancel.is_cancelled() {
                return TaskExecutionResult {
                    status: TaskStatus::Canceled,
                    result_text: None,
                    error: None,
                };
            }
            let _ = events.send(TaskExecutionEvent::ToolCompleted {
                id: "tool_1".to_string(),
                name: "read_file".to_string(),
                success: true,
                output: "read ok".to_string(),
                metadata: Some(serde_json::json!({
                    "duration_ms": 10,
                    "task_updates": {
                        "checklist": {
                            "items": [
                                { "id": 1, "content": "read fixture", "status": "in_progress" }
                            ],
                            "completion_pct": 0,
                            "in_progress_id": 1,
                            "updated_at": null
                        }
                    }
                })),
            });
            TaskExecutionResult {
                status: TaskStatus::Completed,
                result_text: Some("done".to_string()),
                error: None,
            }
        }
    }

    fn test_config(root: PathBuf) -> TaskManagerConfig {
        TaskManagerConfig {
            data_dir: root,
            worker_count: 1,
            default_workspace: PathBuf::from("."),
            default_model: "deepseek-v4-flash".to_string(),
            default_mode: "agent".to_string(),
            allow_shell: false,
            trust_mode: false,
            max_subagents: 2,
        }
    }

    #[tokio::test]
    async fn artifact_absolute_path_confines_references_to_data_dir() -> Result<()> {
        let root = std::env::temp_dir().join(format!("deepseek-task-test-{}", Uuid::new_v4()));
        let manager =
            TaskManager::start_with_executor(test_config(root.clone()), Arc::new(MockExecutor))
                .await?;

        // Legitimate relative references (the shape write_artifact emits)
        // resolve under the data root.
        let resolved = manager.artifact_absolute_path(Path::new("tasks/t1/attempt.patch"))?;
        assert!(resolved.starts_with(&root));

        // Model-supplied traversal and absolute references are rejected —
        // they come from task metadata and must not become arbitrary file
        // handles.
        assert!(
            manager
                .artifact_absolute_path(Path::new("../../home/user/.ssh/id_rsa"))
                .is_err()
        );
        assert!(
            manager
                .artifact_absolute_path(Path::new("/etc/passwd"))
                .is_err()
        );

        std::fs::remove_dir_all(&root).ok();
        Ok(())
    }

    #[tokio::test]
    async fn persists_and_recovers_task_records() -> Result<()> {
        let root = std::env::temp_dir().join(format!("deepseek-task-test-{}", Uuid::new_v4()));
        let manager =
            TaskManager::start_with_executor(test_config(root.clone()), Arc::new(MockExecutor))
                .await?;

        let task = manager
            .add_task(NewTaskRequest::from_prompt("test persistence"))
            .await?;
        let finished = wait_for_terminal_state(&manager, &task.id, Duration::from_secs(10)).await?;
        assert_eq!(finished.status, TaskStatus::Completed);
        assert_eq!(finished.thread_id.as_deref(), Some("thr_test"));
        assert_eq!(finished.turn_id.as_deref(), Some("turn_test"));
        assert_eq!(finished.checklist.items.len(), 1);
        assert_eq!(finished.checklist.in_progress_id, Some(1));

        drop(manager);

        let recovered =
            TaskManager::start_with_executor(test_config(root.clone()), Arc::new(MockExecutor))
                .await?;
        let loaded = recovered.get_task(&task.id).await?;
        assert_eq!(loaded.status, TaskStatus::Completed);
        assert!(!loaded.timeline.is_empty());
        assert_eq!(loaded.checklist.items[0].content, "read fixture");
        Ok(())
    }

    #[tokio::test]
    async fn record_tool_metadata_updates_explicit_task() -> Result<()> {
        let root = std::env::temp_dir().join(format!("deepseek-task-test-{}", Uuid::new_v4()));
        let manager =
            TaskManager::start_with_executor(test_config(root), Arc::new(MockExecutor)).await?;

        let task = manager
            .add_task(NewTaskRequest::from_prompt("test metadata"))
            .await?;
        let finished = wait_for_terminal_state(&manager, &task.id, Duration::from_secs(10)).await?;
        let updated = manager
            .record_tool_metadata(
                &finished.id,
                &serde_json::json!({
                    "task_updates": {
                        "gate": {
                            "id": "gate_test",
                            "gate": "test",
                            "command": "cargo test -p codesmith-cli --lib",
                            "cwd": ".",
                            "exit_code": 0,
                            "status": "passed",
                            "classification": "passed",
                            "duration_ms": 1,
                            "summary": "ok",
                            "log_path": null,
                            "recorded_at": Utc::now()
                        }
                    }
                }),
            )
            .await?;

        assert_eq!(updated.gates.len(), 1);
        assert_eq!(updated.gates[0].classification, "passed");
        Ok(())
    }

    #[tokio::test]
    async fn cancel_running_task_marks_canceled() -> Result<()> {
        let root = std::env::temp_dir().join(format!("deepseek-task-test-{}", Uuid::new_v4()));
        let manager =
            TaskManager::start_with_executor(test_config(root), Arc::new(MockExecutor)).await?;

        let task = manager
            .add_task(NewTaskRequest::from_prompt("test cancellation"))
            .await?;

        // The name promises a RUNNING task. A bare sleep could let the
        // cancel land while the task was still queued — the "canceled
        // before execution" arm — so wait for the worker's own transition.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while manager.get_task(&task.id).await?.status == TaskStatus::Queued {
            assert!(
                std::time::Instant::now() < deadline,
                "the worker never picked the task up"
            );
            sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            manager.get_task(&task.id).await?.status,
            TaskStatus::Running,
            "the cancel must land on a running task"
        );
        let cancel_requested = manager.cancel_task(&task.id).await?;
        let kinds: Vec<&str> = cancel_requested
            .timeline
            .iter()
            .map(|entry| entry.kind.as_str())
            .collect();
        assert!(
            kinds.contains(&"cancel_requested"),
            "the running arm records the request, not a plain canceled marker: {kinds:?}"
        );
        let finished = wait_for_terminal_state(&manager, &task.id, Duration::from_secs(10)).await?;
        assert_eq!(finished.status, TaskStatus::Canceled);
        Ok(())
    }

    // GHSA-72w5-pf8h-xfp4 — regression: omitted optional fields must not
    // silently elevate the spawned task's privileges.
    #[tokio::test]
    async fn add_task_without_optional_fields_does_not_grant_shell_or_auto_approve() -> Result<()> {
        let root = std::env::temp_dir().join(format!("deepseek-task-test-{}", Uuid::new_v4()));
        let manager =
            TaskManager::start_with_executor(test_config(root.clone()), Arc::new(MockExecutor))
                .await?;

        let req = NewTaskRequest {
            prompt: "fix TODOs and write a README".to_string(),
            model: None,
            workspace: None,
            mode: None,
            allow_shell: None,
            trust_mode: None,
            auto_approve: None,
        };
        let task = manager.add_task(req).await?;

        assert!(
            !task.allow_shell,
            "model-omitted allow_shell must default to false (no silent shell grant)"
        );
        assert!(
            !task.auto_approve,
            "model-omitted auto_approve must default to false (no silent auto-approval)"
        );
        assert!(
            !task.trust_mode,
            "model-omitted trust_mode must default to false"
        );
        Ok(())
    }

    #[tokio::test]
    async fn rejects_newer_task_schema_on_recovery() -> Result<()> {
        let root = std::env::temp_dir().join(format!("deepseek-task-test-{}", Uuid::new_v4()));
        let manager =
            TaskManager::start_with_executor(test_config(root.clone()), Arc::new(MockExecutor))
                .await?;

        let task = manager
            .add_task(NewTaskRequest::from_prompt("test schema gate"))
            .await?;
        let _ = wait_for_terminal_state(&manager, &task.id, Duration::from_secs(10)).await?;
        drop(manager);

        let task_path = root.join("tasks").join(format!("{}.json", task.id));
        let mut value: serde_json::Value = serde_json::from_str(&fs::read_to_string(&task_path)?)?;
        value["schema_version"] = serde_json::json!(999);
        fs::write(&task_path, serde_json::to_string_pretty(&value)?)?;

        match TaskManager::start_with_executor(test_config(root), Arc::new(MockExecutor)).await {
            Ok(_) => panic!("manager should reject newer task schema"),
            Err(err) => assert!(err.to_string().contains("newer than supported")),
        }
        Ok(())
    }

    #[test]
    fn default_tasks_dir_sits_directly_under_codesmith_home() {
        // `codesmith_home()` is already `~/.codesmith`: appending
        // `.codesmith` again nested durable tasks at
        // `~/.codesmith/.codesmith/tasks`, away from the documented
        // `~/.codesmith/tasks`.
        let temp_home = tempfile::tempdir().unwrap();
        let _guard = codesmith_agent_runtime::test_support::lock_test_env();
        let _tasks_dir =
            codesmith_agent_runtime::test_support::EnvVarGuard::set("CODESMITH_TASKS_DIR", "");
        let _home = codesmith_agent_runtime::test_support::EnvVarGuard::set(
            "CODESMITH_HOME",
            temp_home.path(),
        );

        assert_eq!(default_tasks_dir(), temp_home.path().join("tasks"));
    }

    fn write_fixture(path: &Path, contents: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    fn read_fixture(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()))
    }

    /// Every file under `root`, as a sorted list of `/`-separated relative
    /// paths.
    fn files_under(root: &Path) -> Vec<String> {
        fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    walk(&path, root, out);
                } else {
                    out.push(
                        path.strip_prefix(root)
                            .unwrap()
                            .to_string_lossy()
                            .replace(std::path::MAIN_SEPARATOR, "/"),
                    );
                }
            }
        }
        let mut files = Vec::new();
        if root.exists() {
            walk(root, root, &mut files);
        }
        files.sort();
        files
    }

    /// The CodeSmith home a `HermeticEnv` scoped `CODESMITH_HOME` to — the
    /// guard itself exposes no path.
    fn scoped_home() -> PathBuf {
        PathBuf::from(
            std::env::var_os("CODESMITH_HOME").expect("HermeticEnv sets CODESMITH_HOME"),
        )
    }

    /// v0.10–v0.12 wrote these three one level too deep. Each moves whole,
    /// keeping its layout, and the legacy directory left empty goes.
    #[test]
    fn legacy_nested_home_moves_snapshots_tasks_and_clipboard_images() {
        let home = tempfile::tempdir().unwrap();
        let legacy = home.path().join(".codesmith");
        write_fixture(
            &legacy.join("snapshots/aaaa/bbbb/.git/HEAD"),
            "ref: refs/heads/main",
        );
        write_fixture(
            &legacy.join("tasks/tasks/task-1.json"),
            "{\"id\":\"task-1\"}",
        );
        write_fixture(&legacy.join("tasks/queue.json"), "[]");
        write_fixture(&legacy.join("clipboard-images/paste-1.png"), "png-bytes");
        migrate_nested_home(home.path());
        for (moved, contents) in [
            ("snapshots/aaaa/bbbb/.git/HEAD", "ref: refs/heads/main"),
            ("tasks/tasks/task-1.json", "{\"id\":\"task-1\"}"),
            ("tasks/queue.json", "[]"),
            ("clipboard-images/paste-1.png", "png-bytes"),
        ] {
            assert_eq!(read_fixture(&home.path().join(moved)), contents, "{moved}");
        }
        assert!(!legacy.exists(), "a legacy directory left empty is removed");
    }

    #[test]
    fn a_second_start_changes_nothing() {
        let home = tempfile::tempdir().unwrap();
        write_fixture(&home.path().join(".codesmith/tasks/queue.json"), "[]");
        migrate_nested_home(home.path());
        // State the product wrote since.
        write_fixture(&home.path().join("tasks/tasks/new.json"), "{}");
        let before = files_under(home.path());
        migrate_nested_home(home.path());
        assert_eq!(files_under(home.path()), before);
    }

    /// A run of the fixed release may already have written at the new
    /// location before the migration: the newer entry stays in use, its
    /// legacy copy stays where it is, and what only the legacy location held
    /// still moves.
    #[test]
    fn a_newer_entry_wins_and_its_legacy_copy_stays() {
        let home = tempfile::tempdir().unwrap();
        let legacy = home.path().join(".codesmith");
        write_fixture(&home.path().join("tasks/queue.json"), "new queue");
        write_fixture(&home.path().join("snapshots/aaaa/bbbb/keep"), "new");
        write_fixture(&legacy.join("tasks/queue.json"), "legacy queue");
        write_fixture(&legacy.join("tasks/tasks/task-2.json"), "{}");
        write_fixture(&legacy.join("snapshots/aaaa/bbbb/keep"), "legacy");
        write_fixture(&legacy.join("snapshots/aaaa/bbbb/moved"), "legacy only");
        // Not one of the three: never touched, and it keeps the directory.
        write_fixture(&legacy.join("notes.txt"), "not ours to move");
        migrate_nested_home(home.path());
        assert_eq!(
            read_fixture(&home.path().join("tasks/queue.json")),
            "new queue"
        );
        assert_eq!(
            read_fixture(&legacy.join("tasks/queue.json")),
            "legacy queue"
        );
        assert_eq!(
            read_fixture(&home.path().join("snapshots/aaaa/bbbb/keep")),
            "new"
        );
        assert_eq!(
            read_fixture(&legacy.join("snapshots/aaaa/bbbb/keep")),
            "legacy"
        );
        assert_eq!(
            read_fixture(&home.path().join("tasks/tasks/task-2.json")),
            "{}"
        );
        assert_eq!(
            read_fixture(&home.path().join("snapshots/aaaa/bbbb/moved")),
            "legacy only"
        );
        assert_eq!(
            files_under(&legacy),
            ["notes.txt", "snapshots/aaaa/bbbb/keep", "tasks/queue.json"].map(String::from)
        );
    }

    /// What cannot move is left where it is, with its data intact.
    #[test]
    fn an_entry_that_cannot_move_stays_in_place() {
        let home = tempfile::tempdir().unwrap();
        // A file where the new `tasks` directory belongs.
        write_fixture(&home.path().join("tasks"), "in the way");
        write_fixture(
            &home.path().join(".codesmith/tasks/tasks/task-3.json"),
            "{}",
        );
        migrate_nested_home(home.path());
        assert_eq!(
            read_fixture(&home.path().join(".codesmith/tasks/tasks/task-3.json")),
            "{}"
        );
        assert_eq!(read_fixture(&home.path().join("tasks")), "in the way");
    }

    /// The entry point resolves the home the way the location helpers do.
    #[tokio::test]
    async fn the_migration_runs_against_the_codesmith_home() {
        let _env = codesmith_agent_runtime::test_support::HermeticEnv::new();
        let home = scoped_home();
        write_fixture(
            &home.join(".codesmith/clipboard-images/paste-2.png"),
            "png-bytes",
        );
        migrate_legacy_nested_home().await;
        assert_eq!(
            read_fixture(&home.join("clipboard-images/paste-2.png")),
            "png-bytes"
        );
        assert!(!home.join(".codesmith").exists());
    }

    /// The list is only right while each name is the segment its helper joins
    /// today: a helper that moves leaves its legacy data behind.
    #[test]
    fn legacy_subdirs_are_the_location_helpers_segments() {
        let _env = codesmith_agent_runtime::test_support::HermeticEnv::new();
        let home = scoped_home();
        let _tasks_dir =
            codesmith_agent_runtime::test_support::EnvVarGuard::set("CODESMITH_TASKS_DIR", "");
        // A fourth directory stops this — and the test — from compiling.
        let [snapshots, tasks, clipboard_images] = LEGACY_NESTED_SUBDIRS;
        let workspace = home.join("ws");
        let snapshots_dir = home.join(snapshots);
        assert_eq!(
            codesmith_agent_runtime::snapshot::paths::snapshot_dir_for(&workspace)
                .ancestors()
                .nth(2),
            Some(snapshots_dir.as_path())
        );
        assert_eq!(default_tasks_dir(), home.join(tasks));
        assert_eq!(
            crate::media::clipboard_images_dir(&workspace),
            home.join(clipboard_images)
        );
    }

    /// `CODESMITH_HOME=$HOME` makes `<home>/.codesmith` the default home
    /// itself: its directories are live state, never a legacy nesting.
    #[cfg(unix)]
    #[test]
    fn the_default_home_is_never_a_legacy_nesting() {
        let _guard = codesmith_agent_runtime::test_support::lock_test_env();
        let user_home = tempfile::tempdir().unwrap();
        let _home =
            codesmith_agent_runtime::test_support::EnvVarGuard::set("HOME", user_home.path());
        let _smith_home = codesmith_agent_runtime::test_support::EnvVarGuard::set(
            "CODESMITH_HOME",
            user_home.path(),
        );
        write_fixture(&user_home.path().join(".codesmith/tasks/queue.json"), "[]");
        migrate_nested_home(user_home.path());
        assert_eq!(
            read_fixture(&user_home.path().join(".codesmith/tasks/queue.json")),
            "[]"
        );
        assert!(
            !user_home.path().join("tasks").exists(),
            "the default home's directories are not legacy data"
        );
    }

    #[test]
    fn a_tool_completion_resolves_to_the_wire_tool_use_id() {
        // `item.started` announces the wire id; `item.completed` only
        // names the runtime item.
        let mut tool_ids = HashMap::new();
        tool_ids.insert("item_deadbeef".to_string(), "toolu_1".to_string());
        assert_eq!(
            completed_tool_id(&mut tool_ids, Some("item_deadbeef"), Some("item_deadbeef")),
            "toolu_1"
        );
        // No pair remembered (a restart lost it): the payload id is the
        // best available.
        assert_eq!(
            completed_tool_id(&mut tool_ids, Some("item_other"), Some("item_other")),
            "item_other"
        );
        assert_eq!(completed_tool_id(&mut tool_ids, None, None), "");
    }

    #[tokio::test]
    async fn tool_call_summary_closes_on_the_completed_item() -> Result<()> {
        let root = std::env::temp_dir().join(format!("deepseek-task-test-{}", Uuid::new_v4()));
        let manager =
            TaskManager::start_with_executor(test_config(root.clone()), Arc::new(MockExecutor))
                .await?;
        let task = manager
            .add_task(NewTaskRequest::from_prompt("test tool call ids"))
            .await?;
        wait_for_terminal_state(&manager, &task.id, Duration::from_secs(10)).await?;

        // The two journal payload shapes: the start names `toolu_1`, the
        // completion only `item_deadbeef`.
        let mut tool_ids = HashMap::new();
        tool_ids.insert("item_deadbeef".to_string(), "toolu_1".to_string());
        let completed =
            completed_tool_id(&mut tool_ids, Some("item_deadbeef"), Some("item_deadbeef"));
        manager
            .apply_execution_events(
                &task.id,
                vec![TaskExecutionEvent::ToolStarted {
                    id: "toolu_1".to_string(),
                    name: "read_file".to_string(),
                    input: json!({"path": "README.md"}),
                }],
            )
            .await?;
        manager
            .apply_execution_events(
                &task.id,
                vec![TaskExecutionEvent::ToolCompleted {
                    id: completed,
                    name: "read_file".to_string(),
                    success: true,
                    output: "read ok".to_string(),
                    metadata: None,
                }],
            )
            .await?;
        let record = manager.get_task(&task.id).await?;
        let call = record.tool_calls.last().expect("a tool call");
        assert_eq!(call.id, "toolu_1");
        assert_eq!(call.status, TaskToolStatus::Success);
        assert!(call.ended_at.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn streamed_deltas_do_not_grow_the_timeline_per_event() -> Result<()> {
        let root = std::env::temp_dir().join(format!("deepseek-task-test-{}", Uuid::new_v4()));
        let manager =
            TaskManager::start_with_executor(test_config(root.clone()), Arc::new(MockExecutor))
                .await?;
        let task = manager
            .add_task(NewTaskRequest::from_prompt("test streaming"))
            .await?;
        wait_for_terminal_state(&manager, &task.id, Duration::from_secs(10)).await?;
        let before = manager.get_task(&task.id).await?;
        let events_before = before.runtime_event_count;

        // Two hundred streamed pieces, each a journal delta and a message
        // delta: 400 events, about 1_400 characters of text.
        let mut events = Vec::new();
        for i in 0..200 {
            events.push(TaskExecutionEvent::RuntimeEvent {
                seq: i,
                event: "item.delta".to_string(),
                summary: format!(r#"{{"kind":"agent_message","delta":"{i}"}}"#),
            });
            events.push(TaskExecutionEvent::MessageDelta {
                content: format!("word{i} "),
            });
        }
        manager.apply_execution_events(&task.id, events).await?;

        let after = manager.get_task(&task.id).await?;
        assert_eq!(after.runtime_event_count, events_before + 200);
        let grew = after.timeline.len() - before.timeline.len();
        // 1_400 characters at 240 per entry: about six message entries.
        assert!(grew <= 8, "{grew} timeline entries for 400 delta events");
        let streamed: String = after.timeline[before.timeline.len()..]
            .iter()
            .map(|entry| entry.summary.as_str())
            .collect();
        assert!(streamed.contains("word0 "), "{streamed}");
        assert!(streamed.contains("word199"), "{streamed}");
        Ok(())
    }

    #[tokio::test]
    async fn adding_a_task_writes_only_its_own_record() -> Result<()> {
        let root = std::env::temp_dir().join(format!("deepseek-task-test-{}", Uuid::new_v4()));
        let manager =
            TaskManager::start_with_executor(test_config(root.clone()), Arc::new(MockExecutor))
                .await?;
        let first = manager
            .add_task(NewTaskRequest::from_prompt("first"))
            .await?;
        let finished =
            wait_for_terminal_state(&manager, &first.id, Duration::from_secs(10)).await?;

        // A record the manager cannot write any more: a directory where the
        // file was. Rewriting every record used to fail the whole add.
        let foreign = root.join("tasks").join(format!("{}.json", finished.id));
        fs::remove_file(&foreign)?;
        fs::create_dir(&foreign)?;

        let second = manager
            .add_task(NewTaskRequest::from_prompt("second"))
            .await?;
        assert!(
            root.join("tasks")
                .join(format!("{}.json", second.id))
                .is_file(),
            "the new record was written"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_record_write_rolls_the_new_task_back() -> Result<()> {
        let root = std::env::temp_dir().join(format!("deepseek-task-test-{}", Uuid::new_v4()));
        let manager =
            TaskManager::start_with_executor(test_config(root.clone()), Arc::new(MockExecutor))
                .await?;
        let tasks_dir = root.join("tasks");
        let original = fs::metadata(&tasks_dir)?.permissions();
        let mut locked = original.clone();
        locked.set_readonly(true);
        fs::set_permissions(&tasks_dir, locked)?;

        let outcome = manager
            .add_task(NewTaskRequest::from_prompt("cannot land"))
            .await;
        fs::set_permissions(&tasks_dir, original)?;

        assert!(outcome.is_err(), "the record could not be written");
        assert!(
            manager.list_tasks(None).await.is_empty(),
            "nothing stays queued in memory"
        );
        Ok(())
    }

    #[tokio::test]
    async fn startup_rewrites_only_the_records_it_changed() -> Result<()> {
        let root = std::env::temp_dir().join(format!("deepseek-task-test-{}", Uuid::new_v4()));
        let manager =
            TaskManager::start_with_executor(test_config(root.clone()), Arc::new(MockExecutor))
                .await?;
        let settled = manager
            .add_task(NewTaskRequest::from_prompt("settled"))
            .await?;
        let settled =
            wait_for_terminal_state(&manager, &settled.id, Duration::from_secs(10)).await?;
        let interrupted = manager
            .add_task(NewTaskRequest::from_prompt("interrupted"))
            .await?;
        let interrupted =
            wait_for_terminal_state(&manager, &interrupted.id, Duration::from_secs(10)).await?;
        drop(manager);

        // Both records go back on disk compact (not the manager's pretty
        // form); one of them as it would look had the process died mid-run.
        let path_of = |record: &TaskRecord| root.join("tasks").join(format!("{}.json", record.id));
        let mut as_running = interrupted.clone();
        as_running.status = TaskStatus::Running;
        fs::write(path_of(&settled), serde_json::to_string(&settled)?)?;
        fs::write(path_of(&interrupted), serde_json::to_string(&as_running)?)?;
        let settled_bytes = fs::read(path_of(&settled))?;

        let _restarted =
            TaskManager::start_with_executor(test_config(root.clone()), Arc::new(MockExecutor))
                .await?;
        assert_eq!(
            fs::read(path_of(&settled))?,
            settled_bytes,
            "a record recovery did not change is not rewritten"
        );
        let recovered: TaskRecord =
            serde_json::from_str(&fs::read_to_string(path_of(&interrupted))?)?;
        assert_eq!(recovered.status, TaskStatus::Queued);
        Ok(())
    }
}
