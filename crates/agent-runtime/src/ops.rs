//! Operations submitted by the UI to the core engine.
//!
//! These operations flow from the host UI to the engine via a channel,
//! allowing the UI to remain responsive while the engine processes requests.

use crate::compaction::CompactionConfig;
use crate::mode::{AppMode, ApprovalMode};
use crate::models::{Message, SystemPrompt};
use std::path::PathBuf;

/// Compaction mode for manual /compact commands.
#[derive(Debug, Clone, PartialEq)]
pub enum CompactMode {
    /// Full compaction (default behavior).
    Full,
    /// Partial compaction preserving prefix cache (From direction).
    From { pivot_index: usize },
    /// Partial compaction sacrificing prefix cache (UpTo direction).
    UpTo { pivot_index: usize },
    /// Session-memory-based compaction (KoD/MEMORY.md summary).
    Memory,
}

/// The posture a turn runs under: the `Op::SendMessage` fields a host
/// switch moves between turns — everything but the message, the model
/// route and the presentation settings. A real `Op::SendMessage` carries
/// the same fields flat; [`Op::ChangeMode`] carries this record so the
/// engine can adopt a switch with no turn (see `engine::idle_wake`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnPosture {
    pub mode: AppMode,
    /// Whether the turn may run the shell tool at all.
    pub allow_shell: bool,
    /// Trust / YOLO opt-in: the sandbox bypass.
    pub trust_mode: bool,
    /// Approval bypass. `true` makes the engine's effective approval mode
    /// `Auto` whatever `approval_mode` says.
    pub auto_approve: bool,
    pub approval_mode: ApprovalMode,
    /// Tool restriction (a custom command's frontmatter, a mode's
    /// `tools.include`). `None` means the turn may use the normal tool set.
    pub allowed_tools: Option<Vec<String>>,
    /// Tool denylist, applied after `allowed_tools`. Empty means no
    /// exclusion.
    pub blocked_tools: Vec<String>,
}

/// Operations that can be submitted to the engine.
#[derive(Debug, Clone)]
pub enum Op {
    /// Send a message to the AI
    SendMessage {
        content: String,
        /// Image attachments promoted to native `Image` content blocks
        /// (product-polish §1). The host only fills this when the active
        /// provider+model supports vision; otherwise the placeholder text
        /// references stay the fallback and this is empty.
        image_paths: Vec<PathBuf>,
        mode: AppMode,
        model: String,
        goal_objective: Option<String>,
        /// Reasoning-effort tier: `"off" | "low" | "medium" | "high" | "max"`.
        /// `None` lets the provider apply its default.
        reasoning_effort: Option<String>,
        /// True when the user selected auto thinking, even though the UI sends
        /// a concrete per-turn value to the model API.
        reasoning_effort_auto: bool,
        /// True when the user selected auto model routing.
        auto_model: bool,
        allow_shell: bool,
        trust_mode: bool,
        auto_approve: bool,
        approval_mode: ApprovalMode,
        translation_enabled: bool,
        show_thinking: bool,
        /// Whether the assistant answers in "simple" (caveman) conversation
        /// style this turn. Refreshes the system prompt when it changes.
        is_simple: bool,
        /// Tool restriction from custom slash command frontmatter or the
        /// active mode's `tools.include`. `None` means the current turn
        /// may use the normal tool set.
        allowed_tools: Option<Vec<String>>,
        /// Tool denylist from the active mode's `tools.exclude`. Applied
        /// after `allowed_tools`, so a mode can combine an allowlist with
        /// a few removals. Empty means no exclusion.
        blocked_tools: Vec<String>,
    },

    /// Cancel the current request
    #[allow(dead_code)]
    CancelRequest,

    /// Spawn a sub-agent
    #[allow(dead_code)]
    SpawnSubAgent { prompt: String },

    /// Record the host's current [`TurnPosture`] without sending a turn. A
    /// turn the engine synthesizes while idle (idle wake, goal round) and
    /// `Op::EditLastTurn` then run under it instead of the last real
    /// `Op::SendMessage`'s. Starts no turn: an idle op loop only records
    /// it, and a turn that is already running keeps its own posture (ops
    /// are claimed at the loop top, between turns).
    ChangeMode { posture: TurnPosture },

    /// Update the model being used
    #[allow(dead_code)]
    SetModel { model: String },

    /// Update auto-compaction settings
    SetCompaction { config: CompactionConfig },

    /// Sync engine session state (used for resume/load)
    SyncSession {
        session_id: Option<String>,
        messages: Vec<Message>,
        system_prompt: Option<SystemPrompt>,
        system_prompt_override: bool,
        model: String,
        workspace: PathBuf,
    },

    /// Run context compaction immediately (default full mode).
    CompactContext,

    /// Run context compaction with a specific mode.
    CompactContextWithMode { mode: CompactMode },

    /// Run agent-driven context purging.
    PurgeContext,

    /// Edit the last user message: remove the last user+assistant exchange
    /// from the session, then re-send with the new content.
    #[allow(dead_code)]
    EditLastTurn { new_message: String },

    /// Shutdown the engine
    Shutdown,

    // === Background Task Operations ===
    /// Stop every tracked background task (registered sub-agent and dream
    /// tasks), reporting the count on the status channel. Backs the REPL's
    /// Ctrl+X Ctrl+K, which Claude Code documents as "stop all running
    /// background subagents". Shell jobs are not registry tasks — they live
    /// in the shell manager (`/jobs` lists them directly).
    CancelAllBackgroundTasks,

    /// Background the currently foreground shell task.
    BackgroundCurrentShell,

    /// Trigger a memory consolidation (dream) task.
    #[allow(dead_code)]
    StartDreamTask { memory_path: Option<PathBuf> },

    /// Team inbox dispatch received from the inbox poller.
    TeamInboxDispatch {
        dispatch: crate::team::InboxDispatch,
    },
}
