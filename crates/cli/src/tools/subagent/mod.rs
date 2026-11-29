//! Sub-agent spawning system.
//!
//! Provides tools to spawn background sub-agents, query their status,
//! and retrieve results. Sub-agents run with a filtered toolset and
//! inherit the workspace configuration from the main session.
//!
//! v0.8.33's new model-facing surface is `agent_open` / `agent_eval` /
//! `agent_close`. Some older structs and manager helpers remain in this
//! module while the durable runtime is being reused by the new surface.
//!
//! ## Child→parent state回流 (finding F4 / `contextModifier` parity)
//!
//! Claude Code propagates child→parent state via a `contextModifier` closure
//! queued during a concurrent tool batch and applied atomically after the
//! batch. CodeSmith's shared-state handles are **already** `Arc<Mutex<…>>` —
//! `SharedGoalState`, `SharedTeamContext`, `SharedTaskV2Manager`,
//! `SharedWorktreeSessionState` (`crates/agent-runtime/src/engine_config.rs`)
//! — bridged to tools via `HostServices` and `RuntimeToolServices`. A child
//! mutates the very same `Arc` the parent holds, so the mutation is
//! **atomically visible to the parent with no explicit回流 call**. This IS
//! the回流 equivalent of Claude Code's `contextModifier` for shared state;
//! no queue is needed for it. Todo and plan state are the exception: each
//! child gets a fresh `TodoList` / `PlanState` (the registry builder's
//! "per-child fresh todo/plan state"), so a child's checklist never reaches
//! the parent.
//!
//! The by-value, non-`Arc` `ToolContext` fields (`auto_approve`, `trust_mode`,
//! …) do NOT回流 this way — they are cloned per-child and a child cannot
//! tighten the parent's copy. For those, [`SubAgentCompletion::context_patch`]
//! carries an optional [`crate::subagent::ContextPatch`] that the parent turn
//! loop drains and applies **tighten-only** after each completion batch
//! (`host_executor`). A child may tighten (`auto_approve = Some(false)`);
//! an attempt to loosen (`Some(true)`) is rejected and warn-logged.
#![allow(clippy::too_many_arguments)]
#![allow(clippy::type_complexity)]
#![allow(dead_code)]

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, RwLock};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use codesmith_agent_runtime::tools::tool_catalog::AGENT_OPEN_NAME;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::{sync::mpsc, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::app_state::AppMode;
use crate::config::MAX_SUBAGENTS;
use crate::core::engine::{ApprovalDecision, SteerInput};
use crate::core::events::Event;
use crate::hooks::{HookContext, HookEvent, emit_detached};
use crate::llm_client::LlmClientHandle;
use crate::models::{ContentBlock, Message, MessageRequest, SystemPrompt, Tool};
use crate::tools::handle::{HandleValue, VarHandle};
use crate::tools::plan::{PlanState, SharedPlanState};
use crate::tools::registry::{ToolRegistry, ToolRegistryBuilder};
use crate::tools::spec::{
    ApprovalRequirement, ToolCapability, ToolContext, ToolError, ToolResult, ToolSpec,
    optional_bool, optional_u64, required_str,
};
use crate::tools::team::{
    PermissionMode, TeamMember, TeammateInfo, TeammateRuntime, add_member, run_teammate_loop,
    with_team_file,
};
use crate::tools::todo::{SharedTodoList, TodoList};
use codesmith_agent_runtime::agent_memory::{
    AgentMemoryMetadata, AgentMemoryRequest, AgentMemoryScope, AgentMemorySnapshotMode,
    ResolvedAgentMemory,
};
use codesmith_agent_runtime::child_journal::{
    ChildSessionDescriptor, ChildSessionEvent, ChildSessionJournal, ChildSessionJournalFactory,
    ChildSessionMode, ChildSessionStatus,
};
use codesmith_agent_runtime::engine::child_turn::{
    ChildEventSink, ChildToolSurface, ChildTurnSpec, ChildTurnStatus, run_child_turn,
};
use codesmith_agent_runtime::utils::spawn_supervised;

pub mod acp;
pub mod headless;
pub use codesmith_agent_runtime::mailbox::{Mailbox, MailboxMessage};

// === Constants ===

/// Global ownership table for cache-aware resident file sub-agents (#529).
/// Maps file path → agent id. Agents hold a lease on a file while running;
/// the lease is released when the agent reaches a terminal state.
static RESIDENT_LEASES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, String>>,
> = std::sync::OnceLock::new();

/// Release all resident file leases held by `agent_id`. Called when an
/// agent transitions to a terminal state (completed, failed, cancelled).
fn release_resident_leases_for(agent_id: &str) {
    if let Some(lock) = RESIDENT_LEASES.get()
        && let Ok(mut guard) = lock.lock()
    {
        guard.retain(|_, owner| owner != agent_id);
    }
}

/// Who holds the resident lease on `file_path`, if anyone.
fn resident_lease_owner(file_path: &str) -> Option<String> {
    let leases =
        RESIDENT_LEASES.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let guard = leases.lock().unwrap_or_else(|p| p.into_inner());
    guard.get(file_path).cloned()
}

/// Default maximum steps for sub-agent turns. Set to `u32::MAX` to remove the
/// arbitrary fixed cap (#2034). Sub-agents run until they produce a final text
/// response (no tool calls), are cancelled by the parent, or hit a configured
/// explicit budget. Callers that want a hard bound can override `max_steps` on
/// the `SubAgentManager`.
const DEFAULT_MAX_STEPS: u32 = u32::MAX;
// A delegated tool call has no blanket wall-clock cap (round-13 TODO-83
// removed the retired 30s one): each tool bounds its own execution exactly
// as in the main turn — `exec_shell` via `timeout_ms` (120s default, 600s
// cap) — and cancellation through the context's token kills a long call
// (the foreground poll loop watches it and calls `manager.kill`).
/// Default idle watchdog window for a child's model streams — the
/// fallback for `[subagents] api_timeout_secs`. Production runtimes set the
/// field from config explicitly (#1806, #1808); this default exists for
/// tests and stub runtimes.
const DEFAULT_CHILD_STREAM_IDLE_TIMEOUT: Duration =
    Duration::from_secs(crate::config::DEFAULT_SUBAGENT_API_TIMEOUT_SECS);
/// Bound on queued `agent_send_input` messages a child has not yet read.
const CHILD_INPUT_CAPACITY: usize = 64;
const RESULT_POLL_INTERVAL: Duration = Duration::from_millis(250);
const DEFAULT_RESULT_TIMEOUT_MS: u64 = 30_000;
#[allow(dead_code)] // Legacy agent_wait clamp; new agent_eval uses DEFAULT/MAX.
const MIN_WAIT_TIMEOUT_MS: u64 = 10_000;
const MAX_RESULT_TIMEOUT_MS: u64 = 3_600_000;
const COMPLETED_AGENT_RETENTION: Duration = Duration::from_secs(60 * 60);
const SUBAGENT_STATE_SCHEMA_VERSION: u32 = 1;
const SUBAGENT_STATE_FILE: &str = "subagents.v1.json";
const SUBAGENT_RESTART_REASON: &str = "Interrupted by process restart";

const VALID_SUBAGENT_TYPES: &str = "general, explore, plan, review, implementer, verifier, tool_agent, custom, \
     worker, explorer, awaiter, default, implement, builder, verify, validator, tester, tool-agent, executor, fin";
/// Forge-and-craft terms used as friendly names for sub-agents in the UI —
/// a nod to the CodeSmith name. Tools, techniques, and workshop fixtures.
///
/// English and Simplified-Chinese names are interleaved so any newly spawned
/// agent has a roughly even chance of either — the goal is friendly variety,
/// not a strict locale match.
pub const SMITH_NICKNAMES: &[&str] = &[
    "Anvil",
    "铁砧",
    "Forge",
    "锻炉",
    "Hammer",
    "铁锤",
    "Tongs",
    "铁钳",
    "Bellows",
    "风箱",
    "Ember",
    "余烬",
    "Spark",
    "火花",
    "Ingot",
    "铸锭",
    "Crucible",
    "坩埚",
    "Quench",
    "淬火",
    "Temper",
    "回火",
    "Chisel",
    "凿子",
    "File",
    "锉刀",
    "Vise",
    "台钳",
    "Rasp",
    "粗锉",
    "Drawknife",
    "刮刀",
    "Auger",
    "螺旋钻",
    "Gimlet",
    "手锥",
    "Adze",
    "锛子",
    "Drawplate",
    "拉丝板",
    "Swage",
    "型砧",
    "Fuller",
    "压铁",
    "Hardy",
    "砧角凿",
    "Peen",
    "锤头圆端",
    "Sledge",
    "大锤",
    "Mallet",
    "木槌",
    "Punch",
    "冲头",
    "Drift",
    "扩孔锥",
    "Reamer",
    "铰刀",
    "Broach",
    "拉刀",
    "Taper",
    "退拔",
    "Solder",
    "焊料",
    "Flux",
    "助焊剂",
    "Brazing",
    "钎焊",
    "Anneal",
    "退火",
    "Normalize",
    "正火",
    "Carburize",
    "渗碳",
    "Case-Harden",
    "表面硬化",
    "Foundry",
    "铸造厂",
    "Crucible Steel",
    "坩埚钢",
    "Damascus",
    "大马士革钢",
    "Wootz",
    "乌兹钢",
    "Billet",
    "钢坯",
    "Slag",
    "炉渣",
    "Sliver",
    "碎屑",
    "Filings",
    "锉屑",
    "Grindstone",
    "磨石",
    "Whetstone",
    "砺石",
    "Polish",
    "抛光",
    "Burnish",
    "擦亮",
    "Patina",
    "包浆",
    "Mint",
    "铸币",
    "Die",
    "冲模",
    "Stamp",
    "冲压",
    "Engrave",
    "雕刻",
    "Inlay",
    "镶嵌",
    "Filigree",
    "金丝细工",
    "Repoussé",
    "锤揲",
    "Chasing",
    "錾刻",
];

/// Return a deterministic smith name for a given agent ID using a hash of
/// the ID string. The same ID always gets the same name — stable across
/// session restarts for persisted agents.
#[must_use]
pub fn smith_name_for_id(id: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    id.hash(&mut hasher);
    let idx = (hasher.finish() as usize) % SMITH_NICKNAMES.len();
    SMITH_NICKNAMES[idx].to_string()
}

/// Assign a unique smith name for an agent ID, avoiding collisions with
/// names already in `active_names`. If the deterministic name is taken,
/// appends a numeric suffix (e.g. "Anvil (2)").
#[must_use]
pub fn assign_unique_smith_name(
    id: &str,
    active_names: &std::collections::HashSet<String>,
) -> String {
    let base = smith_name_for_id(id);
    if !active_names.contains(&base) {
        return base;
    }
    // Deterministic suffix from the same hash to keep it stable
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    id.hash(&mut hasher);
    let suffix_seed = hasher.finish();
    for i in 2.. {
        let candidate = format!("{base} ({i})");
        if !active_names.contains(&candidate) {
            return candidate;
        }
        // Vary the probe using the seed
        let probe = (suffix_seed.wrapping_add(i as u64)) % 100;
        let candidate2 = format!("{base} ({probe})");
        if !active_names.contains(&candidate2) {
            return candidate2;
        }
    }
    // Fallback (should never reach here)
    format!("{base} ({})", id.get(..4).unwrap_or("?"))
}

/// Removal version for deprecated tool aliases.
const DEPRECATION_REMOVAL_VERSION: &str = "0.8.0";

#[must_use]
pub fn smith_nickname_for_index(index: usize) -> String {
    let base = SMITH_NICKNAMES[index % SMITH_NICKNAMES.len()];
    if index < SMITH_NICKNAMES.len() {
        base.to_string()
    } else {
        format!("{base} {}", index / SMITH_NICKNAMES.len() + 1)
    }
}

// === Deprecation helpers ===

/// Wrap a `ToolResult` with a `_deprecation` block in its metadata.
///
/// Applied exclusively on alias paths (not on canonical tool names) so the
/// model can detect and migrate away from the old name before removal in
/// v`DEPRECATION_REMOVAL_VERSION`.
///
/// The `_deprecation` key is merged into any existing metadata so other
/// metadata (e.g. `status`, `timed_out`) is preserved unchanged.
fn wrap_with_deprecation_notice(
    mut result: ToolResult,
    this_tool: &str,
    use_instead: &str,
) -> ToolResult {
    tracing::warn!(
        "Deprecated tool '{}' invoked — use '{}' instead (removal: v{})",
        this_tool,
        use_instead,
        DEPRECATION_REMOVAL_VERSION,
    );

    let notice = json!({
        "_deprecation": {
            "this_tool": this_tool,
            "use_instead": use_instead,
            "removed_in": DEPRECATION_REMOVAL_VERSION,
            "message": format!(
                "Tool '{}' is deprecated; switch to '{}' before v{}.",
                this_tool, use_instead, DEPRECATION_REMOVAL_VERSION
            )
        }
    });

    result.metadata = Some(match result.metadata.take() {
        Some(Value::Object(mut map)) => {
            if let Value::Object(notice_map) = notice {
                map.extend(notice_map);
            }
            Value::Object(map)
        }
        Some(other) => {
            // Existing metadata was not an object — keep it as-is and add
            // the deprecation notice as a sibling under a wrapper.
            json!({ "_deprecation": notice["_deprecation"].clone(), "_original_metadata": other })
        }
        None => notice,
    });

    result
}

// === Types ===

/// Assignment metadata for sub-agent orchestration.
/// Sub-agent type identity, status, and assignment data types.
///
/// Re-exported from `codesmith_agent_runtime::subagent` so the engine and
/// CLI share the same sub-agent taxonomy.
pub use codesmith_agent_runtime::subagent::{
    CompletionKind, DEFAULT_MAX_SPAWN_DEPTH, ExternalSubagentOutcome, ExternalSubagentProvider,
    ExternalSubagentRequest, SubAgentAssignment, SubAgentCompletion, SubAgentStatus, SubAgentType,
};

/// Snapshot of sub-agent state for tool results.
///
/// Re-exported from `codesmith_agent_runtime::subagent::SubAgentResult`.
pub use codesmith_agent_runtime::subagent::SubAgentResult;

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SubAgentSpawnOptions {
    pub name: Option<String>,
    pub model: Option<String>,
    pub nickname: Option<String>,
    pub fork_context: bool,
    pub agent_memory: Option<ResolvedAgentMemory>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitMode {
    Any,
    All,
}

impl WaitMode {
    fn from_str(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "any" | "first" => Some(Self::Any),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    #[allow(dead_code)] // Legacy wait metadata while registry moves to agent_eval.
    fn as_str(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::All => "all",
        }
    }

    fn condition_met(self, snapshots: &[SubAgentResult]) -> bool {
        match self {
            Self::Any => snapshots
                .iter()
                .any(|snapshot| snapshot.status != SubAgentStatus::Running),
            Self::All => snapshots
                .iter()
                .all(|snapshot| snapshot.status != SubAgentStatus::Running),
        }
    }
}

#[derive(Debug, Clone)]
struct AgentDefinition {
    name: String,
    agent_type: Option<SubAgentType>,
    prompt: Option<String>,
    allowed_tools: Option<Vec<String>>,
    model: Option<String>,
    memory: Option<AgentMemoryRequest>,
}

#[derive(Debug, Clone)]
struct SpawnRequest {
    session_name: Option<String>,
    prompt: String,
    agent_type: SubAgentType,
    assignment: SubAgentAssignment,
    allowed_tools: Option<Vec<String>>,
    model: Option<String>,
    /// Optional working directory for the child. Must canonicalize to a
    /// path inside the parent's workspace. Used to dispatch parallel work
    /// into separate git worktrees: parent runs `git worktree add` first,
    /// then spawns children with the worktree path as `cwd`.
    cwd: Option<PathBuf>,
    /// Optional file path for cache-aware resident mode (#529). When set,
    /// the child's prompt is prefixed with the file contents for prefix-cache
    /// locality. A global ownership table prevents two agents from holding
    /// a resident lease on the same file simultaneously.
    resident_file: Option<String>,
    /// When true, seed the child with the parent's system prompt and message
    /// prefix before appending the child task.
    fork_context: bool,
    /// Optional recursion budget for descendants opened by this child.
    /// `0` means the child may not call `agent_open` recursively.
    max_depth: Option<u32>,
    /// Optional scoped persistent memory for this agent type.
    memory: Option<AgentMemoryRequest>,
    /// Optional team name for in-process teammate lifecycle spawns.
    team_name: Option<String>,
}

#[derive(Debug, Clone)]
struct AssignRequest {
    agent_id: String,
    objective: Option<String>,
    role: Option<String>,
    message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedSubAgent {
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_name: Option<String>,
    #[serde(default)]
    fork_context: bool,
    agent_type: SubAgentType,
    prompt: String,
    assignment: SubAgentAssignment,
    #[serde(default)]
    model: String,
    #[serde(default)]
    nickname: Option<String>,
    status: SubAgentStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent_memory: Option<AgentMemoryMetadata>,
    result: Option<String>,
    steps_taken: u32,
    duration_ms: u64,
    allowed_tools: Vec<String>,
    updated_at_ms: u64,
    /// Stable id of the manager / process boot that spawned this agent
    /// (#405). Lets a fresh manager filter out agents that were
    /// persisted by a prior session. Optional with `#[serde(default)]`
    /// for backward compatibility — older records lack the field and
    /// load with an empty string, which the manager treats as
    /// "from_prior_session" because it can't match any current id.
    #[serde(default)]
    session_boot_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedSubAgentState {
    schema_version: u32,
    agents: Vec<PersistedSubAgent>,
}

impl Default for PersistedSubAgentState {
    fn default() -> Self {
        Self {
            schema_version: SUBAGENT_STATE_SCHEMA_VERSION,
            agents: Vec::new(),
        }
    }
}

/// Parent transcript snapshot available to sub-agents that opt into context
/// forking. The system prompt and leading messages are kept byte-identical to
/// the parent request so DeepSeek's prefix cache can reuse the warmed prefix.
#[derive(Clone, Debug)]
pub struct SubAgentForkContext {
    pub system: Option<SystemPrompt>,
    pub messages: Vec<Message>,
    pub structured_state_block: Option<String>,
    /// The parent's current (in-progress) assistant message text at the
    /// point where the Agent tool was invoked. Used to build "forked messages"
    /// that preserve the exact byte prefix up to the tool call for cache hits.
    pub current_assistant_text: Option<String>,
    /// Tool call IDs and names from the parent's current turn. Used to
    /// construct placeholder tool_results in the forked messages.
    pub current_turn_tool_calls: Option<Vec<ForkedToolCall>>,
}

/// A tool call from the parent's current turn that should be represented
/// as a placeholder in the forked child context, preserving the byte prefix
/// for DeepSeek prompt-cache reuse.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ForkedToolCall {
    pub id: String,
    pub name: String,
}

/// Runtime configuration for spawning sub-agents.
///
/// Carries everything a child needs to (a) build its own tool registry —
/// including the manager so grandchildren can spawn — and (b) cooperate with
/// lifecycle cancellation and depth caps. `child_runtime()` links cancellation
/// tokens, while `background_runtime()` deliberately detaches long-running
/// `agent_open` sessions from the caller's turn token.
#[derive(Clone)]
pub struct SubAgentRuntime {
    pub client: LlmClientHandle,
    pub model: String,
    /// The parent engine's API provider, so children derive `max_tokens` the
    /// same way the main turn does (`effective_max_output_tokens_for_provider`).
    /// `None` (embeds, tests) ⇒ the provider-blind heuristic
    /// (`effective_max_output_tokens`). Propagated to descendants via the
    /// runtime clone; hosts set it from the engine at construction.
    pub api_provider: Option<crate::config::ApiProvider>,
    pub auto_model: bool,
    pub reasoning_effort: Option<String>,
    pub reasoning_effort_auto: bool,
    pub role_models: HashMap<String, String>,
    /// Distilled auto-routing context (resolved tier pair, router-model
    /// override, cost-saving switch) from the parent's `Config`. Lets
    /// children translate tier answers into concrete model IDs without
    /// carrying the full config. Propagates verbatim to descendants via the
    /// runtime clone.
    pub auto_route: crate::config::AutoRouteContext,
    pub context: ToolContext,
    pub allow_shell: bool,
    pub event_tx: Option<mpsc::Sender<Event>>,
    /// Approval-decision router shared with the parent engine: a path-access
    /// question this child hits is emitted on `event_tx` (the parent's UI
    /// answers it) and the decision returns through here, routed by ask id —
    /// the same channel the parent turn's own gate waits on. `None` (embeds,
    /// tests) ⇒ the child cannot ask, and its out-of-workspace calls fail on
    /// their own path check as before.
    pub approval_router: Option<std::sync::Arc<crate::core::engine::ApprovalRouter>>,
    /// The extension runner, carried for the `SessionBeforeFork` veto AND
    /// (5b) as the sub-agent registry's extension-tool source: the spawn
    /// tools of THIS agent's registry emit through it, so every
    /// generation's forks are vetoable, and `SubAgentToolRegistry::new`
    /// resolves the agent-type view of extension tools off it (script /
    /// compiled-in origins only — dylib contributions stay main-turn-only,
    /// §F5d unload safety). Propagated verbatim to descendants. `None`
    /// for embeds/tests.
    pub extension_runner: Option<std::sync::Arc<codesmith_extensions::ExtensionRunner>>,
    /// Manager handle so children can recurse via `agent_spawn`. All agents
    /// at every depth share the same manager.
    pub manager: SharedSubAgentManager,
    /// Depth in the spawn tree. 0 = top-level user turn; 1 = direct child;
    /// etc. Children clone the parent runtime and increment this on spawn.
    pub spawn_depth: u32,
    /// Hard cap on recursion depth. A child whose `spawn_depth + 1` would
    /// exceed this is rejected at the spawn entry. Use `>` (strictly
    /// greater than) so equality is allowed — matches codex's pattern.
    pub max_spawn_depth: u32,
    /// Cooperative cancellation token. Direct `child_runtime()` callers derive
    /// a child token from the parent; model-visible `agent_open` uses
    /// `background_runtime()` to replace that token with a detached one.
    pub cancel_token: CancellationToken,
    /// Structured progress / lifecycle stream. Cloned across children so the
    /// whole spawn tree publishes into one ordered, fan-out-able mailbox.
    /// `None` only when no consumer is wired (legacy entry points / tests).
    pub mailbox: Option<Mailbox>,
    /// Wakeup channel for the engine's parent turn loop (issue #756). Only
    /// the engine's direct children fire on this — propagated to descendants
    /// via clone but gated to `spawn_depth == 1` at the send site so the
    /// parent isn't flooded with grandchild completions it didn't directly
    /// orchestrate. `None` when no consumer is wired (tests / legacy paths).
    pub parent_completion_tx: Option<codesmith_agent_runtime::subagent::SubAgentCompletionSender>,
    /// Snapshot of the request prefix visible to an opt-in forked child.
    pub fork_context: Option<SubAgentForkContext>,
    /// The parent's MCP pool if available.
    pub mcp_pool: Option<std::sync::Arc<codesmith_agent_runtime::mcp::McpPool>>,
    /// Idle watchdog window for the child's model streams: a stream that
    /// produces no event for this long is retried, then fails the child.
    /// Resolved from `[subagents] api_timeout_secs` (clamped to 1..=1800) at
    /// engine construction; `child_runtime()` and `background_runtime()`
    /// preserve the parent's value (#1806, #1808). Zero disables it.
    pub stream_idle_timeout: Duration,
    /// Per-retry widening of that window (the engine's
    /// `stream_idle_retry_increment`, shared with the main turn).
    pub stream_idle_retry_increment: Duration,
    /// The `turn_executor` id children build their turn with — the session's
    /// selection, the same one the main turn uses (one factory makes every
    /// agent). Propagated verbatim to descendants.
    pub turn_executor: String,
    /// Per-agent-type executor overrides (`[subagents.executors]`), resolved
    /// from config at engine construction. A child's `executor_id` is the
    /// override for its type when present, else `turn_executor`. Keys are
    /// agent-type names; values are raw registry ids (unknown ids fail loud
    /// at the child's turn assembly, not here). Propagated to descendants
    /// like `turn_executor`.
    pub executor_overrides: HashMap<String, String>,
    /// The id of the sub-agent whose tools spawn this runtime's children;
    /// `None` when the main turn spawns them. Set when a child's own tool
    /// runtime is built, so a grandchild's turn names its parent.
    pub parent_agent_id: Option<String>,
    /// The scope this runtime's tools dispatch their own extension emissions
    /// at: `Global` while the main turn owns the surface, `AgentType(type)`
    /// on a sub-agent's own surface (`SubAgentToolRegistry::new` sets it).
    /// Today only the `workflow` engine emits through a tool — a child's
    /// call dispatches at the child's agent-type scope so dylib-origin
    /// handlers never run on a child's path (5b), the same rule the child
    /// turn itself follows. Propagated to descendants; each agent's own
    /// surface build overwrites it.
    pub dispatch_scope: codesmith_agent::extension::Scope,
    /// Whether this runtime's children must be a subset of this agent's
    /// effective tool set (`false`, Plan 04 / finding F4 `restrictToSubset`)
    /// or may inherit the full agent surface regardless (`true`, legacy
    /// v0.6.6). Resolved from `[subagents] inherit_full_registry` at engine
    /// construction and propagated to children via `child_runtime()` /
    /// `background_runtime()`.
    pub inherit_full_registry: bool,
    /// Every child of this runtime is read-only regardless of its type: the
    /// registry narrows the child's tools to the read-only names of its own
    /// surface (the `explore` rule, applied to all types). Plan mode sets this
    /// — the mode can neither write nor execute, so its investigators must not
    /// be able to either. Propagated to children so a grandchild cannot regain
    /// a write tool; in practice the narrowing already drops the spawn family,
    /// keeping read-only children leaves.
    pub children_read_only: bool,
    /// The tool-name set that THIS agent's children must be a subset of.
    /// `None` → unrestricted (this agent exposes the full agent surface, so
    /// its children may too); `Some(set)` → a child's requested/effective
    /// tools are intersected with `set` so the child can never call a tool
    /// this agent lacks. Set in `SubAgentToolRegistry::new` from the agent's
    /// own effective `allowed_tools` and propagated to grandchildren through
    /// the spawn-tool runtime clone. This is the CodeSmith analog of Claude
    /// Code's `restrictToSubset(parentContext.toolPermissionContext)`.
    pub child_subset_basis: Option<Vec<String>>,
    /// Session-level capability-manifest disabled tool names
    /// (`capabilities.toml [tools] disabled`, plus the deprecated config
    /// `[tools].overrides` disabled entries — resolved once into
    /// `EngineConfig.disabled_tools` at engine construction). Enforced in
    /// `SubAgentToolRegistry::new`: a disabled name is neither visible nor
    /// executable at any spawn depth, so the sub-agent path cannot
    /// resurrect a tool the user deliberately disabled for the session.
    /// Empty = no manifest restrictions (tests / legacy callers).
    pub capability_disabled_tools: std::collections::HashSet<String>,
    /// Out-of-process sub-agent provider (`[subagents] external_provider`).
    /// `None` runs children in-process. When set, every non-team child of
    /// this runtime is dispatched through it (see [`external_provider_for`]);
    /// propagated verbatim to descendants.
    pub external_provider: Option<Arc<dyn ExternalSubagentProvider>>,
    /// Wall-clock bound for one `workflow` tool run. Resolved from
    /// `[workflow] timeout_secs` (default 600) at engine construction;
    /// propagated to descendants via `child_runtime()` /
    /// `background_runtime()` so the limit holds at every spawn depth.
    pub workflow_timeout: Duration,
    /// Per-run default cap on sub-agents spawned by one `workflow` run
    /// (`[workflow] max_agents`; `None` = the engine's built-in default).
    /// Propagated like `workflow_timeout`.
    pub workflow_max_agents: Option<u32>,
    /// Records workflow-run lifecycle steps into the owning thread's event
    /// stream (the runtime-thread store; the desktop's workflow-run panel
    /// folds them). Set only on runtime-thread engines. Deliberately NOT
    /// propagated to descendants — nested runs record nothing, upstream's
    /// root-only gating (a child run's activity lives in its parent's
    /// tool items).
    pub workflow_recorder: Option<Arc<dyn codesmith_agent_runtime::workflow::WorkflowRunRecorder>>,
    /// Durable child-session journal provider (the runtime thread store
    /// behind the desktop bridge). `None` keeps today's in-memory transcript
    /// handle only. Propagated to descendants so every in-process
    /// generation opens its own child session.
    pub child_journal_factory: Option<Arc<dyn ChildSessionJournalFactory>>,
    /// This spawn's opened child journal, set in `run_subagent` before the
    /// child's tool registry is built so delegated path approvals land on
    /// the child's own record. Not inherited: each generation overwrites it
    /// with its own journal.
    pub child_journal: Option<Arc<dyn ChildSessionJournal>>,
    /// Coordinator mode's ticket store (the Router/Worker board). Set only
    /// on the coordinator session's runtime; propagated to descendants via
    /// `child_runtime()` so the spawn path, the worker's report tool, and
    /// the completion card all reach the same store. Presence of the store
    /// is how the spawn path recognizes coordinator lineage — `None` is
    /// every non-coordinator runtime (tests, embeds, agent-mode sessions).
    pub ticket_store: Option<crate::coordinator::SharedTicketStore>,
}

impl SubAgentRuntime {
    /// Create a top-level runtime configuration for sub-agent execution.
    /// Use this from the engine when constructing the runtime that the
    /// parent's tool registry passes through. Children should derive their
    /// runtime via `Self::child_runtime` instead.
    #[must_use]
    pub fn new(
        client: LlmClientHandle,
        model: String,
        context: ToolContext,
        allow_shell: bool,
        event_tx: Option<mpsc::Sender<Event>>,
        manager: SharedSubAgentManager,
    ) -> Self {
        Self {
            client,
            model,
            api_provider: None,
            auto_model: false,
            reasoning_effort: None,
            reasoning_effort_auto: false,
            role_models: HashMap::new(),
            auto_route: crate::config::AutoRouteContext::default(),
            context,
            allow_shell,
            event_tx,
            approval_router: None,
            extension_runner: None,
            manager,
            spawn_depth: 0,
            max_spawn_depth: DEFAULT_MAX_SPAWN_DEPTH,
            cancel_token: CancellationToken::new(),
            mailbox: None,
            parent_completion_tx: None,
            fork_context: None,
            mcp_pool: None,
            stream_idle_timeout: DEFAULT_CHILD_STREAM_IDLE_TIMEOUT,
            stream_idle_retry_increment: Duration::ZERO,
            turn_executor: codesmith_agent_runtime::engine::BUILTIN_TURN_EXECUTOR_ID.to_string(),
            executor_overrides: HashMap::new(),
            parent_agent_id: None,
            dispatch_scope: codesmith_agent::extension::Scope::Global,
            inherit_full_registry: false,
            children_read_only: false,
            child_subset_basis: None,
            capability_disabled_tools: std::collections::HashSet::new(),
            external_provider: None,
            workflow_timeout: Duration::from_secs(
                codesmith_agent_runtime::workflow::DEFAULT_WORKFLOW_TIMEOUT_SECS,
            ),
            workflow_max_agents: None,
            workflow_recorder: None,
            child_journal_factory: None,
            child_journal: None,
            ticket_store: None,
        }
    }

    /// Attach the durable child-session journal provider. Set by the engine
    /// host from `EngineConfig::child_session_journal`; propagated to every
    /// descendant runtime.
    #[must_use]
    pub fn with_child_journal_factory(
        mut self,
        factory: Option<Arc<dyn ChildSessionJournalFactory>>,
    ) -> Self {
        self.child_journal_factory = factory;
        self
    }

    /// Dispatch this runtime's children through an out-of-process provider
    /// (`[subagents] external_provider`). `None` keeps the in-process default.
    #[must_use]
    pub fn with_external_provider(
        mut self,
        provider: Option<Arc<dyn ExternalSubagentProvider>>,
    ) -> Self {
        self.external_provider = provider;
        self
    }

    /// Attach an MCP pool so the subagent can execute MCP tools.
    #[must_use]
    pub fn with_mcp_pool(
        mut self,
        pool: Option<std::sync::Arc<codesmith_agent_runtime::mcp::McpPool>>,
    ) -> Self {
        self.mcp_pool = pool;
        self
    }

    /// Route this child's out-of-workspace path questions through the parent
    /// engine's approval channel, so the UI that spawned it answers them.
    #[must_use]
    pub fn with_approval_router(
        mut self,
        router: Option<std::sync::Arc<crate::core::engine::ApprovalRouter>>,
    ) -> Self {
        self.approval_router = router;
        self
    }

    /// Carry the extension runner: the spawn tools in this agent's — and
    /// every descendant's — registry emit `SessionBeforeFork` through it
    /// (veto), `SubAgentToolRegistry::new` resolves this child type's
    /// extension-tool view off it (5b; script/compiled-in origins only),
    /// and the child's turn — the shared loop — dispatches its events at
    /// this child's agent-type scope through it (dylib handlers skipped).
    #[must_use]
    pub fn with_extension_runner(
        mut self,
        runner: Option<std::sync::Arc<codesmith_extensions::ExtensionRunner>>,
    ) -> Self {
        self.extension_runner = runner;
        self
    }

    /// Set the children's stream idle watchdog: the window (from
    /// `[subagents] api_timeout_secs`, default
    /// `DEFAULT_CHILD_STREAM_IDLE_TIMEOUT`) and its per-retry widening
    /// (the engine's `stream_idle_retry_increment`) (#1806, #1808).
    #[must_use]
    pub fn with_stream_idle(mut self, timeout: Duration, retry_increment: Duration) -> Self {
        self.stream_idle_timeout = timeout;
        self.stream_idle_retry_increment = retry_increment;
        self
    }

    /// Build children's turns with the session's `turn_executor` selection.
    #[must_use]
    pub fn with_turn_executor(mut self, turn_executor: String) -> Self {
        self.turn_executor = turn_executor;
        self
    }

    /// Set the per-agent-type executor overrides (`[subagents.executors]`);
    /// see the [`Self::executor_overrides`] field for the resolution order.
    #[must_use]
    pub fn with_executor_overrides(mut self, overrides: HashMap<String, String>) -> Self {
        self.executor_overrides = overrides;
        self
    }

    /// Override whether children inherit the full registry (`true`, legacy
    /// v0.6.6) or are restricted to a subset of this agent's effective tools
    /// (`false`, Plan 04 / finding F4). Called by the engine after reading
    /// `[subagents] inherit_full_registry`.
    #[must_use]
    pub fn with_inherit_full_registry(mut self, inherit: bool) -> Self {
        self.inherit_full_registry = inherit;
        self
    }

    /// Attach the coordinator ticket store (Router/Worker mode). Set on the
    /// coordinator session's runtime; its presence marks coordinator
    /// lineage for the spawn path (ticket creation, the worker's
    /// `ticket_report` tool, the mandate guard).
    #[must_use]
    pub fn with_ticket_store(
        mut self,
        store: Option<crate::coordinator::SharedTicketStore>,
    ) -> Self {
        self.ticket_store = store;
        self
    }

    /// Make every child of this runtime read-only whatever its type (Plan
    /// mode's contract). Enforced against each child's own registry, so the
    /// child still gets the read-only tools *it* has rather than a list of
    /// names borrowed from the parent's differently-shaped surface.
    #[must_use]
    pub fn with_children_read_only(mut self, read_only: bool) -> Self {
        self.children_read_only = read_only;
        self
    }

    /// Attach the session-level capability-manifest disabled set
    /// (`EngineConfig.disabled_tools`). Called by the engine host at every
    /// `SubAgentRuntime::new` construction site; `child_runtime()` /
    /// `background_runtime()` propagate it, so every generation re-applies
    /// it when its registry is built.
    #[must_use]
    pub fn with_capability_disabled_tools(
        mut self,
        disabled: std::collections::HashSet<String>,
    ) -> Self {
        self.capability_disabled_tools = disabled;
        self
    }

    /// Attach the wakeup channel so the engine's parent turn loop can resume
    /// when this runtime's direct children finish (issue #756). The channel
    /// is propagated to descendants via clone, but only `spawn_depth == 1`
    /// agents fire on it — see `run_subagent_task`.
    #[must_use]
    pub fn with_parent_completion_tx(
        mut self,
        tx: codesmith_agent_runtime::subagent::SubAgentCompletionSender,
    ) -> Self {
        self.parent_completion_tx = Some(tx);
        self
    }

    /// Attach the current parent request prefix for `fork_context` spawns.
    #[must_use]
    pub fn with_fork_context(mut self, context: SubAgentForkContext) -> Self {
        self.fork_context = Some(context);
        self
    }

    /// Attach a `Mailbox` so this runtime and its derived children publish
    /// structured `MailboxMessage` envelopes alongside the legacy `Event`
    /// stream. Pair with [`Self::with_cancel_token`] when the mailbox close
    /// token should match this runtime's cancellation token.
    #[must_use]
    #[allow(dead_code)] // wired by #128 (in-transcript cards) when it lands.
    pub fn with_mailbox(mut self, mailbox: Mailbox) -> Self {
        self.mailbox = Some(mailbox);
        self
    }

    /// Replace the cancellation token (e.g. when the engine constructs the
    /// runtime alongside a mailbox bound to the same token).
    #[must_use]
    #[allow(dead_code)] // wired by #128 alongside `with_mailbox`.
    pub fn with_cancel_token(mut self, token: CancellationToken) -> Self {
        self.cancel_token = token;
        self
    }

    /// Override the maximum spawn depth (default `DEFAULT_MAX_SPAWN_DEPTH`).
    /// Used by config wiring (`[runtime] max_spawn_depth = N`) and tests.
    #[must_use]
    #[allow(dead_code)]
    pub fn with_max_spawn_depth(mut self, max: u32) -> Self {
        self.max_spawn_depth = max;
        self
    }

    /// Attach raw role/type model overrides. Values are intentionally
    /// validated at spawn time so bad config fails before a partial spawn.
    #[must_use]
    pub fn with_role_models(mut self, role_models: HashMap<String, String>) -> Self {
        self.role_models = role_models;
        self
    }

    /// Attach the distilled auto-routing context (tier pair + router
    /// override + cost-saving switch) from the parent's `Config`.
    #[must_use]
    pub fn with_auto_route(mut self, auto_route: crate::config::AutoRouteContext) -> Self {
        self.auto_route = auto_route;
        self
    }

    /// Attach the parent engine's API provider. Set by the engine host at
    /// every `SubAgentRuntime::new` construction site; children then derive
    /// `max_tokens` through the same provider-aware path the main turn uses.
    /// `None` keeps the provider-blind heuristic.
    #[must_use]
    pub fn with_api_provider(mut self, api_provider: Option<crate::config::ApiProvider>) -> Self {
        self.api_provider = api_provider;
        self
    }

    /// Set the workflow-run recorder (the runtime-thread store's journaling
    /// seam). Not propagated to children.
    #[must_use]
    pub fn with_workflow_recorder(
        mut self,
        recorder: Option<Arc<dyn codesmith_agent_runtime::workflow::WorkflowRunRecorder>>,
    ) -> Self {
        self.workflow_recorder = recorder;
        self
    }

    /// Attach the resolved `[workflow]` limits (run timeout + default
    /// agent cap) from the engine config so the `workflow` tool sees the
    /// same bounds at every spawn depth.
    #[must_use]
    pub fn with_workflow_limits(mut self, timeout: Duration, max_agents: Option<u32>) -> Self {
        self.workflow_timeout = timeout;
        self.workflow_max_agents = max_agents;
        self
    }

    /// Preserve whether the parent session is using per-turn model routing.
    #[must_use]
    pub fn with_auto_model(mut self, auto_model: bool) -> Self {
        self.auto_model = auto_model;
        self
    }

    /// Preserve the parent's thinking configuration. `reasoning_effort_auto`
    /// stays true even when the parent turn itself was sent with a concrete
    /// model-router recommendation, so children can resolve their own tier.
    #[must_use]
    pub fn with_reasoning_effort(
        mut self,
        reasoning_effort: Option<String>,
        reasoning_effort_auto: bool,
    ) -> Self {
        self.reasoning_effort = reasoning_effort;
        self.reasoning_effort_auto = reasoning_effort_auto;
        self
    }

    /// Return a child runtime that is deliberately detached from the parent
    /// turn cancellation token. Background sub-agents should keep running when
    /// the parent turn is cancelled; explicit agent cancellation still
    /// aborts their task handles through the manager.
    #[must_use]
    pub fn background_runtime(&self) -> Self {
        let mut runtime = self.child_runtime();
        let token = CancellationToken::new();
        runtime.cancel_token = token.clone();
        runtime.context.cancel_token = Some(token);
        runtime
    }

    /// Build a child runtime cloning this one, incrementing `spawn_depth`,
    /// and deriving a child cancellation token. Used at spawn entry to
    /// construct the runtime the new sub-agent will see.
    ///
    /// Children inherit the parent's approval state. A non-auto parent can
    /// still delegate read-only investigation, but approval-gated child tools
    /// are blocked by the sub-agent registry instead of being silently run
    /// without a prompt.
    #[must_use]
    pub fn child_runtime(&self) -> Self {
        let mut child_context = self.context.clone();
        child_context.auto_approve = self.context.auto_approve;
        Self {
            client: self.client.clone(),
            model: self.model.clone(),
            api_provider: self.api_provider,
            auto_model: self.auto_model,
            reasoning_effort: self.reasoning_effort.clone(),
            reasoning_effort_auto: self.reasoning_effort_auto,
            role_models: self.role_models.clone(),
            auto_route: self.auto_route.clone(),
            context: child_context,
            allow_shell: self.allow_shell,
            event_tx: self.event_tx.clone(),
            approval_router: self.approval_router.clone(),
            extension_runner: self.extension_runner.clone(),
            manager: self.manager.clone(),
            spawn_depth: self.spawn_depth + 1,
            max_spawn_depth: self.max_spawn_depth,
            cancel_token: self.cancel_token.child_token(),
            mailbox: self.mailbox.clone(),
            parent_completion_tx: self.parent_completion_tx.clone(),
            fork_context: self.fork_context.clone(),
            mcp_pool: self.mcp_pool.clone(),
            stream_idle_timeout: self.stream_idle_timeout,
            stream_idle_retry_increment: self.stream_idle_retry_increment,
            turn_executor: self.turn_executor.clone(),
            executor_overrides: self.executor_overrides.clone(),
            parent_agent_id: self.parent_agent_id.clone(),
            dispatch_scope: self.dispatch_scope.clone(),
            inherit_full_registry: self.inherit_full_registry,
            children_read_only: self.children_read_only,
            // Propagate the parent's subset basis so the child's
            // `build_allowed_tools` (run at spawn entry) can intersect the
            // child's requested tools with the parent's effective set. Each
            // agent then RESETS this field in `SubAgentToolRegistry::new` to
            // its own effective `allowed_tools`, bounding the NEXT generation
            // (grandchildren) — which is already ⊆ the parent's basis because
            // `build_allowed_tools` intersected it.
            child_subset_basis: self.child_subset_basis.clone(),
            capability_disabled_tools: self.capability_disabled_tools.clone(),
            external_provider: self.external_provider.clone(),
            workflow_timeout: self.workflow_timeout,
            workflow_max_agents: self.workflow_max_agents,
            // Nested runs record nothing (upstream's root-only gating).
            workflow_recorder: None,
            // Child sessions are per-agent, so every generation keeps the
            // provider and opens its own identity. The opened journal is not
            // inherited; `run_subagent` replaces it for each spawn.
            child_journal_factory: self.child_journal_factory.clone(),
            child_journal: None,
            ticket_store: self.ticket_store.clone(),
        }
    }

    /// Whether the next spawn would exceed the depth cap.
    #[must_use]
    pub fn would_exceed_depth(&self) -> bool {
        self.spawn_depth + 1 > self.max_spawn_depth
    }
}

/// A running sub-agent instance.
pub struct SubAgent {
    pub id: String,
    pub session_name: String,
    pub fork_context: bool,
    pub agent_type: SubAgentType,
    pub prompt: String,
    pub assignment: SubAgentAssignment,
    pub model: String,
    pub nickname: Option<String>,
    pub status: SubAgentStatus,
    pub result: Option<String>,
    pub steps_taken: u32,
    pub started_at: Instant,
    /// `None` = full registry inheritance, with approval-gated tools still
    /// blocked unless the parent runtime is auto-approved.
    /// `Some(list)` = explicit narrow allowlist (Custom agents, legacy).
    pub allowed_tools: Option<Vec<String>>,
    /// Stable id of the manager that spawned this agent (#405). Compared
    /// against the manager's `current_session_boot_id` to classify the
    /// agent as in-session vs prior-session at list time.
    pub session_boot_id: String,
    /// Team name this agent belongs to. `None` for non-team agents.
    pub team_name: Option<String>,
    /// Scoped Agent Memory metadata for this session, if enabled.
    pub agent_memory: Option<AgentMemoryMetadata>,
    /// `agent_send_input` / `agent_assign` messages for the running child,
    /// read at its next step boundary (the turn loop's steer seam).
    input_tx: Option<mpsc::Sender<SteerInput>>,
    task_handle: Option<JoinHandle<()>>,
    /// The run's cancellation token (the detached background token for a
    /// background child). `cancel` fires this and lets the child turn reach
    /// its own terminal checkpoint, so the child-session journal is closed
    /// before the task ends.
    cancel_token: CancellationToken,
}

impl SubAgent {
    /// Create a new sub-agent. The `id` is generated by the caller so that
    /// deterministic smith-naming can hash the ID before construction.
    #[allow(clippy::too_many_arguments)]
    fn new(
        id: String,
        agent_type: SubAgentType,
        prompt: String,
        assignment: SubAgentAssignment,
        model: String,
        nickname: Option<String>,
        allowed_tools: Option<Vec<String>>,
        input_tx: mpsc::Sender<SteerInput>,
        session_boot_id: String,
    ) -> Self {
        let session_name = id.clone();

        Self {
            id,
            session_name,
            fork_context: false,
            agent_type,
            prompt,
            assignment,
            model,
            nickname,
            status: SubAgentStatus::Running,
            agent_memory: None,
            result: None,
            steps_taken: 0,
            started_at: Instant::now(),
            allowed_tools,
            session_boot_id,
            team_name: None,
            input_tx: Some(input_tx),
            task_handle: None,
            cancel_token: CancellationToken::new(),
        }
    }

    /// Get a snapshot of the current state.
    #[must_use]
    pub fn snapshot(&self) -> SubAgentResult {
        SubAgentResult {
            name: self.session_name.clone(),
            agent_id: self.id.clone(),
            context_mode: if self.fork_context { "forked" } else { "fresh" }.to_string(),
            fork_context: self.fork_context,
            agent_type: self.agent_type.clone(),
            assignment: self.assignment.clone(),
            model: self.model.clone(),
            nickname: self.nickname.clone(),
            status: self.status.clone(),
            agent_memory: self.agent_memory.clone(),
            result: self.result.clone(),
            steps_taken: self.steps_taken,
            duration_ms: u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX),
            // Snapshots from the agent itself don't know the manager's
            // current boot id, so default to false. The manager fills
            // this in when it produces a snapshot via its own
            // `snapshot_for_listing` helper (#405).
            from_prior_session: false,
        }
    }
}

/// Manager for active sub-agents.
pub struct SubAgentManager {
    agents: HashMap<String, SubAgent>,
    #[allow(dead_code)] // Stored for future workspace-scoped operations
    workspace: PathBuf,
    state_path: Option<PathBuf>,
    max_steps: u32,
    max_agents: usize,
    /// Stable id assigned at manager construction (#405). Stamped on
    /// every agent the manager spawns; agents loaded from the
    /// persisted state file carry whatever id the prior session
    /// stamped (or empty for pre-#405 records). The manager classifies
    /// agents whose `session_boot_id` doesn't match this value as
    /// "from prior session" so `agent_list` can hide them by default.
    current_session_boot_id: String,
}

// `EngineHost` (which holds a `SharedSubAgentManager`) derives `Debug`; the
// manager owns runtime handles that are not `Debug`, so format a summary
// instead of draining the full agent map. Mirrors `ShellManager`'s impl.
impl std::fmt::Debug for SubAgentManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubAgentManager")
            .field("agent_count", &self.agents.len())
            .field("workspace", &self.workspace)
            .field("max_agents", &self.max_agents)
            .finish()
    }
}

impl SubAgentManager {
    /// Create a new manager for sub-agents.
    #[must_use]
    pub fn new(workspace: PathBuf, max_agents: usize) -> Self {
        Self {
            agents: HashMap::new(),
            workspace,
            state_path: None,
            max_steps: DEFAULT_MAX_STEPS,
            max_agents,
            // Fresh boot id per manager. Used by #405 to classify
            // re-loaded persisted agents as "prior session".
            current_session_boot_id: format!("boot_{}", &Uuid::new_v4().to_string()[..12]),
        }
    }

    /// Return the boot id this manager stamps on agents it spawns.
    /// Exposed for tests; internal callers use the field directly.
    #[cfg(test)]
    pub fn session_boot_id(&self) -> &str {
        &self.current_session_boot_id
    }

    #[cfg(test)]
    pub(crate) fn insert_test_live_agent(
        &mut self,
        id: String,
        assignment: SubAgentAssignment,
    ) -> String {
        let (input_tx, _input_rx) = mpsc::channel(CHILD_INPUT_CAPACITY);
        let mut agent = SubAgent::new(
            id,
            SubAgentType::Explore,
            assignment.objective.clone(),
            assignment,
            "deepseek-v4-flash".to_string(),
            Some("Blue".to_string()),
            Some(vec!["read_file".to_string()]),
            input_tx,
            self.current_session_boot_id.clone(),
        );
        let handle = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        agent.task_handle = Some(handle);
        let agent_id = agent.id.clone();
        self.agents.insert(agent_id.clone(), agent);
        agent_id
    }

    #[cfg(test)]
    pub(crate) fn abort_test_agent(&mut self, agent_id: &str) {
        if let Some(handle) = self
            .agents
            .get_mut(agent_id)
            .and_then(|agent| agent.task_handle.take())
        {
            handle.abort();
        }
    }

    /// Classify an agent by its `session_boot_id`: `true` when the
    /// agent was either (a) loaded from disk with no id, or (b) carries
    /// a different id than the manager's current boot. Filters
    /// `agent_list` output by default (#405).
    fn is_from_prior_session(&self, agent: &SubAgent) -> bool {
        agent.session_boot_id.is_empty() || agent.session_boot_id != self.current_session_boot_id
    }

    #[must_use]
    fn with_state_path(mut self, path: PathBuf) -> Self {
        self.state_path = Some(path);
        self
    }

    fn persist_state(&self) -> Result<()> {
        let Some(path) = self.state_path.as_ref() else {
            return Ok(());
        };
        let now_ms = epoch_millis_now();
        let mut agents = Vec::with_capacity(self.agents.len());
        for agent in self.agents.values() {
            agents.push(PersistedSubAgent {
                id: agent.id.clone(),
                session_name: Some(agent.session_name.clone()),
                fork_context: agent.fork_context,
                agent_type: agent.agent_type.clone(),
                prompt: agent.prompt.clone(),
                assignment: agent.assignment.clone(),
                model: agent.model.clone(),
                nickname: agent.nickname.clone(),
                status: agent.status.clone(),
                agent_memory: agent.agent_memory.clone(),
                result: agent.result.clone(),
                steps_taken: agent.steps_taken,
                duration_ms: u64::try_from(agent.started_at.elapsed().as_millis())
                    .unwrap_or(u64::MAX),
                // Backward-compat: Vec on disk. None → empty vec; Some(list) → list.
                // Reload converts empty vec back to None (full inheritance).
                allowed_tools: agent.allowed_tools.clone().unwrap_or_default(),
                updated_at_ms: now_ms,
                session_boot_id: agent.session_boot_id.clone(),
            });
        }
        agents.sort_by(|a, b| a.id.cmp(&b.id));

        let payload = PersistedSubAgentState {
            schema_version: SUBAGENT_STATE_SCHEMA_VERSION,
            agents,
        };
        write_json_atomic(path, &payload)
    }

    /// Known limitation (the blocking-call convention): this runs inline
    /// under the manager lock — a small atomic JSON write per state
    /// change. Moving it off the runtime means a dedicated persister
    /// (the callers hold the lock and are synchronous).
    fn persist_state_best_effort(&self) {
        if let Err(err) = self.persist_state() {
            // Must not be `eprintln!` — raw stderr inside the alt-screen
            // leaks into the buffer and produces the scroll-demon
            // regression (#1085). Routed through tracing so the
            // file-backed subscriber in `runtime_log` captures it.
            tracing::warn!(target: "subagent", ?err, "failed to persist sub-agent state");
        }
    }

    fn load_state(&mut self) -> Result<()> {
        let Some(path) = self.state_path.as_ref() else {
            return Ok(());
        };
        if !path.exists() {
            return Ok(());
        }

        let raw = fs::read_to_string(path)?;
        let state = serde_json::from_str::<PersistedSubAgentState>(&raw)?;
        if state.schema_version != SUBAGENT_STATE_SCHEMA_VERSION {
            return Err(anyhow!(
                "Unsupported sub-agent state schema {}",
                state.schema_version
            ));
        }

        self.agents.clear();
        for persisted in state.agents {
            let mut status = persisted.status;
            if matches!(status, SubAgentStatus::Running) {
                status = SubAgentStatus::Interrupted(SUBAGENT_RESTART_REASON.to_string());
            }

            let started_at = instant_from_duration(Duration::from_millis(persisted.duration_ms));
            // Empty vec on disk → None (full inheritance, v0.6.6 default).
            // Non-empty vec → Some(list) (preserves narrow scope from older sessions).
            let allowed_tools = if persisted.allowed_tools.is_empty() {
                None
            } else {
                Some(persisted.allowed_tools)
            };
            let agent = SubAgent {
                id: persisted.id.clone(),
                session_name: persisted
                    .session_name
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| persisted.id.clone()),
                fork_context: persisted.fork_context,
                agent_type: persisted.agent_type,
                prompt: persisted.prompt,
                assignment: persisted.assignment,
                model: if persisted.model.is_empty() {
                    "unknown".to_string()
                } else {
                    persisted.model
                },
                nickname: persisted.nickname,
                status,
                agent_memory: persisted.agent_memory,
                result: persisted.result,
                steps_taken: persisted.steps_taken,
                started_at,
                allowed_tools,
                // Empty string when loading pre-#405 records; the
                // manager treats that the same as a non-matching id —
                // i.e. agent classified as prior-session.
                session_boot_id: persisted.session_boot_id,
                team_name: None,
                input_tx: None,
                task_handle: None,
                cancel_token: CancellationToken::new(),
            };
            self.agents.insert(persisted.id, agent);
        }

        Ok(())
    }

    fn is_live_running(agent: &SubAgent) -> bool {
        if agent.status != SubAgentStatus::Running {
            return false;
        }
        let Some(handle) = agent.task_handle.as_ref() else {
            return false;
        };
        !handle.is_finished()
    }

    /// Count running agents.
    pub fn running_count(&self) -> usize {
        self.agents
            .values()
            .filter(|agent| Self::is_live_running(agent))
            .count()
    }

    /// Snapshot sub-agents that are actually running in this process.
    pub fn live_running_snapshots(&self) -> Vec<SubAgentResult> {
        self.agents
            .values()
            .filter(|agent| Self::is_live_running(agent))
            .map(|agent| self.snapshot_for_listing(agent))
            .collect()
    }

    /// Spawn a new background sub-agent.
    pub fn spawn_background(
        &mut self,
        manager_handle: SharedSubAgentManager,
        runtime: SubAgentRuntime,
        agent_type: SubAgentType,
        prompt: String,
        allowed_tools: Option<Vec<String>>,
    ) -> Result<SubAgentResult> {
        self.spawn_background_with_assignment(
            manager_handle,
            runtime,
            agent_type,
            prompt.clone(),
            SubAgentAssignment::new(prompt, None),
            allowed_tools,
        )
    }

    /// Spawn a new background sub-agent with explicit assignment metadata.
    pub fn spawn_background_with_assignment(
        &mut self,
        manager_handle: SharedSubAgentManager,
        runtime: SubAgentRuntime,
        agent_type: SubAgentType,
        prompt: String,
        assignment: SubAgentAssignment,
        allowed_tools: Option<Vec<String>>,
    ) -> Result<SubAgentResult> {
        self.spawn_background_with_assignment_options(
            manager_handle,
            runtime,
            agent_type,
            prompt,
            assignment,
            allowed_tools,
            SubAgentSpawnOptions::default(),
        )
    }

    /// Spawn a new background sub-agent with explicit assignment and display
    /// metadata.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_background_with_assignment_options(
        &mut self,
        manager_handle: SharedSubAgentManager,
        mut runtime: SubAgentRuntime,
        agent_type: SubAgentType,
        prompt: String,
        assignment: SubAgentAssignment,
        allowed_tools: Option<Vec<String>>,
        options: SubAgentSpawnOptions,
    ) -> Result<SubAgentResult> {
        self.cleanup(COMPLETED_AGENT_RETENTION);

        if self.running_count() >= self.max_agents {
            return Err(anyhow!(
                "Sub-agent limit reached (max {}, running {}). Cancel, close, or wait for an existing agent to finish. Consider issuing multiple tool calls in one turn (the dispatcher runs them in parallel) for parallel one-shot work.",
                self.max_agents,
                self.running_count()
            ));
        }

        // A forked parent context cannot cross a process boundary; reject at
        // spawn so the caller sees it immediately instead of a failed agent.
        if options.fork_context
            && let Some(provider) = external_provider_for(&runtime, &agent_type)
        {
            return Err(anyhow!(
                "fork_context is not supported by the external sub-agent provider '{}': a forked \
                 parent context cannot cross the process boundary. Spawn without fork_context, or \
                 unset [subagents] external_provider to run children in-process.",
                provider.name()
            ));
        }

        if let Some(model) = options.model.as_deref() {
            runtime.model = model.to_string();
        }
        if let Some(agent_memory) = options.agent_memory.clone() {
            runtime.context.agent_memory_dir = Some(agent_memory.dir.clone());
            runtime.context.agent_memory_agent_type = Some(agent_memory.agent_type.clone());
            runtime.context.agent_memory_scope = Some(agent_memory.scope.as_str().to_string());
        }
        let effective_model = runtime.model.clone();
        let agent_id = format!("agent_{}", &Uuid::new_v4().to_string()[..8]);
        let active_names: std::collections::HashSet<String> = self
            .agents
            .values()
            .filter_map(|a| a.nickname.clone())
            .collect();
        let nickname = options
            .nickname
            .or_else(|| Some(assign_unique_smith_name(&agent_id, &active_names)));
        let tools = build_allowed_tools(
            &agent_type,
            allowed_tools,
            runtime.allow_shell,
            runtime.child_subset_basis.as_deref(),
            runtime.inherit_full_registry,
        )?;
        let (input_tx, input_rx) = mpsc::channel(CHILD_INPUT_CAPACITY);
        let mut agent = SubAgent::new(
            agent_id.clone(),
            agent_type.clone(),
            prompt.clone(),
            assignment.clone(),
            effective_model,
            nickname,
            tools.clone(),
            input_tx,
            self.current_session_boot_id.clone(),
        );
        if let Some(memory) = options.agent_memory.as_ref() {
            agent.agent_memory = Some(AgentMemoryMetadata::from(memory));
        }
        if let Some(name) = options
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            if self
                .agents
                .values()
                .any(|existing| existing.session_name == name)
            {
                return Err(anyhow!("Sub-agent session name '{name}' is already in use"));
            }
            agent.session_name = name.to_string();
        }
        agent.fork_context = options.fork_context;
        // The run's detached cancel token; `cancel` fires it so the child
        // turn can close its journal before the task ends.
        agent.cancel_token = runtime.cancel_token.clone();
        let agent_id = agent.id.clone();
        let started_at = agent.started_at;
        let max_steps = self.max_steps;

        // Router/Worker ticket: a DIRECT background child of a coordinator
        // session gets a ticket keyed by its agent id (creation is the
        // spawn's, never the model's — no ticket_create tool). Grandchildren
        // (spawn_depth > 1) and non-coordinator lineage get none.
        if runtime.spawn_depth == 1
            && let Some(store) = runtime.ticket_store.clone()
        {
            let mut store = store.lock().unwrap_or_else(|p| p.into_inner());
            store.create(
                &agent_id,
                agent.session_name.as_str(),
                if assignment.objective.trim().is_empty() {
                    prompt.as_str()
                } else {
                    assignment.objective.as_str()
                },
            );
        }

        if let Some(event_tx) = runtime.event_tx.clone() {
            let _ = event_tx.try_send(Event::AgentSpawned {
                id: agent_id.clone(),
                prompt: prompt.clone(),
            });
        }

        // subagent_spawn hooks (observer-only). Detached so a hook process
        // never runs while the caller holds the manager write lock. The
        // summary is the prompt's first line — bounded, never the full
        // prompt (the payload builder truncates as a second guard).
        if let Some(host) = runtime.context.runtime.hook_executor.clone() {
            let summary = prompt.lines().next().unwrap_or("").to_string();
            let context = HookContext::new()
                .with_agent_id(&agent_id)
                .with_summary(&summary)
                .with_model(&runtime.model)
                .with_workspace(runtime.context.workspace.clone());
            emit_detached(host, HookEvent::SubagentSpawn, context);
        }

        let task = SubAgentTask {
            manager_handle,
            runtime,
            agent_id: agent_id.clone(),
            agent_type,
            journal_mode: codesmith_agent_runtime::child_journal::ChildSessionMode::Continuable,
            prompt,
            assignment,
            allowed_tools: tools,
            fork_context: options.fork_context,
            agent_memory: options.agent_memory,
            started_at,
            max_steps,
            input_rx,
        };
        let handle = spawn_supervised(
            "subagent-task",
            std::panic::Location::caller(),
            run_subagent_task(task),
        );
        agent.task_handle = Some(handle);
        self.agents.insert(agent_id.clone(), agent);
        self.persist_state_best_effort();

        Ok(self
            .agents
            .get(&agent_id)
            .expect("agent should exist after spawn")
            .snapshot())
    }

    /// Get the current snapshot for an agent.
    pub fn get_result(&self, agent_id: &str) -> Result<SubAgentResult> {
        let agent = self
            .agents
            .get(agent_id)
            .ok_or_else(|| anyhow!("Agent {agent_id} not found"))?;
        // Same tag as the listings: `agent_eval` / `agent_result` used to
        // hand a restored agent back as a current-session one.
        Ok(self.snapshot_for_listing(agent))
    }

    /// Resolve either a durable agent id or a model-facing session name.
    /// `pub(crate)`: the coordinator ticket tools resolve board ids through
    /// the same path (ticket id == agent id, board rows may carry names).
    pub(crate) fn resolve_agent_ref(&self, agent_ref: &str) -> Result<String> {
        let agent_ref = agent_ref.trim();
        if self.agents.contains_key(agent_ref) {
            return Ok(agent_ref.to_string());
        }

        let matches = self
            .agents
            .values()
            .filter(|agent| agent.session_name == agent_ref)
            .map(|agent| agent.id.clone())
            .collect::<Vec<_>>();

        match matches.as_slice() {
            [id] => Ok(id.clone()),
            [] => Err(anyhow!("Agent session {agent_ref} not found")),
            _ => Err(anyhow!(
                "Agent session name '{agent_ref}' is ambiguous; use an agent_id"
            )),
        }
    }

    /// Cancel a running sub-agent.
    pub fn cancel(&mut self, agent_id: &str) -> Result<SubAgentResult> {
        let (snapshot, changed) = {
            let agent = self
                .agents
                .get_mut(agent_id)
                .ok_or_else(|| anyhow!("Agent {agent_id} not found"))?;

            let mut changed = false;
            if agent.status == SubAgentStatus::Running {
                agent.status = SubAgentStatus::Cancelled;
                release_resident_leases_for(&agent.id);
                // Graceful stop: fire the run's own token and let the child
                // turn reach its checkpoint, so its journal is closed with a
                // terminal status before the task ends. (A tool that ignores
                // cancellation keeps the task alive; the record then says
                // cancelled and a restart recovers it as interrupted.)
                agent.cancel_token.cancel();
                changed = true;
            }
            (agent.snapshot(), changed)
        };

        if changed {
            self.persist_state_best_effort();
        }
        Ok(snapshot)
    }

    /// Resume a non-running sub-agent by restarting it with the original assignment.
    #[allow(dead_code)] // Legacy agent_resume path; retained until registry migration.
    pub fn resume(
        &mut self,
        manager_handle: SharedSubAgentManager,
        runtime: SubAgentRuntime,
        agent_id: &str,
    ) -> Result<SubAgentResult> {
        let status = self
            .agents
            .get(agent_id)
            .ok_or_else(|| anyhow!("Agent {agent_id} not found"))?
            .status
            .clone();

        if status == SubAgentStatus::Running {
            let agent = self
                .agents
                .get(agent_id)
                .ok_or_else(|| anyhow!("Agent {agent_id} not found"))?;
            return Ok(agent.snapshot());
        }

        if self.running_count() >= self.max_agents {
            return Err(anyhow!(
                "Sub-agent limit reached (max {}, running {}). Close or wait for an existing agent before resuming. Consider issuing multiple tool calls in one turn (the dispatcher runs them in parallel) for parallel one-shot work.",
                self.max_agents,
                self.running_count()
            ));
        }

        let snapshot = {
            let agent = self
                .agents
                .get_mut(agent_id)
                .ok_or_else(|| anyhow!("Agent {agent_id} not found"))?;

            let (input_tx, input_rx) = mpsc::channel(CHILD_INPUT_CAPACITY);
            let restarted_at = Instant::now();
            let mut restart_runtime = runtime.clone();
            let agent_memory = agent.agent_memory.clone().map(|metadata| {
                let prompt = codesmith_agent_runtime::agent_memory::compose_agent_memory_prompt(
                    &metadata.agent_type,
                    metadata.scope,
                    &metadata.dir,
                );
                ResolvedAgentMemory {
                    agent_type: metadata.agent_type,
                    scope: metadata.scope,
                    dir: metadata.dir,
                    prompt,
                }
            });
            if let Some(memory) = agent_memory.as_ref() {
                restart_runtime.context.agent_memory_dir = Some(memory.dir.clone());
                restart_runtime.context.agent_memory_agent_type = Some(memory.agent_type.clone());
                restart_runtime.context.agent_memory_scope =
                    Some(memory.scope.as_str().to_string());
            }
            if !agent.model.trim().is_empty() && agent.model != "unknown" {
                restart_runtime.model.clone_from(&agent.model);
            }
            let restart_cancel = restart_runtime.cancel_token.clone();
            let task = SubAgentTask {
                manager_handle,
                runtime: restart_runtime,
                agent_id: agent.id.clone(),
                agent_type: agent.agent_type.clone(),
                journal_mode: codesmith_agent_runtime::child_journal::ChildSessionMode::Continuable,
                prompt: agent.prompt.clone(),
                assignment: agent.assignment.clone(),
                allowed_tools: agent.allowed_tools.clone(),
                fork_context: false,
                agent_memory,
                started_at: restarted_at,
                max_steps: self.max_steps,
                input_rx,
            };
            let handle = spawn_supervised(
                "subagent-task-resume",
                std::panic::Location::caller(),
                run_subagent_task(task),
            );

            agent.status = SubAgentStatus::Running;
            agent.result = None;
            agent.steps_taken = 0;
            agent.started_at = restarted_at;
            agent.input_tx = Some(input_tx);
            agent.task_handle = Some(handle);
            agent.cancel_token = restart_cancel;

            if let Some(event_tx) = runtime.event_tx {
                let _ = event_tx.try_send(Event::AgentSpawned {
                    id: agent.id.clone(),
                    prompt: format!("(resumed) {}", agent.prompt),
                });
            }

            agent.snapshot()
        };
        self.persist_state_best_effort();

        Ok(snapshot)
    }

    /// Send input to a running sub-agent. It is delivered, in order with
    /// any other queued input, at the child's next step boundary.
    pub fn send_input(&mut self, agent_id: &str, text: String) -> Result<()> {
        let agent = self
            .agents
            .get_mut(agent_id)
            .ok_or_else(|| anyhow!("Agent {agent_id} not found"))?;

        if agent.status != SubAgentStatus::Running {
            return Err(anyhow!("Agent {agent_id} is not running"));
        }

        let tx = agent
            .input_tx
            .as_ref()
            .ok_or_else(|| anyhow!("Agent {agent_id} cannot accept input"))?;

        tx.try_send(SteerInput::from(text))
            .map_err(|err| child_input_error(agent_id, &err))?;

        Ok(())
    }

    /// Update assignment metadata and optionally send immediate guidance.
    pub fn assign(
        &mut self,
        agent_id: &str,
        objective: Option<String>,
        role: Option<String>,
        message: Option<String>,
    ) -> Result<SubAgentResult> {
        if objective.is_none() && role.is_none() && message.is_none() {
            return Err(anyhow!(
                "Provide at least one of objective, role, or message"
            ));
        }

        if message.is_some() {
            let status = self
                .agents
                .get(agent_id)
                .ok_or_else(|| anyhow!("Agent {agent_id} not found"))?
                .status
                .clone();
            if status != SubAgentStatus::Running {
                return Err(anyhow!(
                    "Agent {agent_id} is not running; cannot deliver assignment message"
                ));
            }
        }

        let mut changed = false;
        let (input_tx, payload) = {
            let agent = self
                .agents
                .get_mut(agent_id)
                .ok_or_else(|| anyhow!("Agent {agent_id} not found"))?;

            let mut assignment_lines = Vec::new();
            if let Some(objective) = objective {
                let objective = objective.trim();
                if objective.is_empty() {
                    return Err(anyhow!("objective cannot be empty"));
                }
                if agent.assignment.objective != objective {
                    agent.assignment.objective = objective.to_string();
                    changed = true;
                }
                assignment_lines.push(format!("- objective: {}", agent.assignment.objective));
            }

            if let Some(role) = role {
                let normalized = normalize_role_alias(&role)
                    .ok_or_else(|| {
                        anyhow!(
                            "Invalid role alias '{role}'. Use: worker, explorer, awaiter, default"
                        )
                    })?
                    .to_string();
                if agent.assignment.role.as_deref() != Some(normalized.as_str()) {
                    agent.assignment.role = Some(normalized.clone());
                    changed = true;
                }
                assignment_lines.push(format!("- role: {normalized}"));
            }

            let mut payload_parts = Vec::new();
            if !assignment_lines.is_empty() && agent.status == SubAgentStatus::Running {
                payload_parts.push(format!(
                    "Assignment updated:\n{}",
                    assignment_lines.join("\n")
                ));
            }
            if let Some(message) = message {
                let message = message.trim();
                if message.is_empty() {
                    return Err(anyhow!("message cannot be empty"));
                }
                payload_parts.push(format!("Coordinator note:\n{message}"));
            }

            let payload = if payload_parts.is_empty() {
                None
            } else {
                Some(payload_parts.join("\n\n"))
            };

            (agent.input_tx.clone(), payload)
        };

        if let Some(payload) = payload {
            let tx = input_tx
                .ok_or_else(|| anyhow!("Agent {agent_id} cannot accept assignment input"))?;
            tx.try_send(SteerInput::from(payload))
                .map_err(|err| child_input_error(agent_id, &err))?;
        }

        if changed {
            self.persist_state_best_effort();
        }

        self.get_result(agent_id)
    }

    /// List all agents and their status.
    #[must_use]
    /// Snapshot a single agent and tag it with the manager's
    /// classification. The bare `SubAgent::snapshot` defaults
    /// `from_prior_session` to `false`; only the manager knows the
    /// matching boot id, so listing goes through here.
    fn snapshot_for_listing(&self, agent: &SubAgent) -> SubAgentResult {
        let mut snap = agent.snapshot();
        snap.from_prior_session = self.is_from_prior_session(agent);
        snap
    }

    /// List all agents currently held by the manager, regardless of
    /// session origin. Use [`Self::list_filtered`] in user-facing tool
    /// paths so prior-session agents stay hidden by default (#405).
    pub fn list(&self) -> Vec<SubAgentResult> {
        self.agents
            .values()
            .map(|agent| self.snapshot_for_listing(agent))
            .collect()
    }

    /// List agents respecting the session-boundary filter (#405).
    ///
    /// `include_archived = false` (the default for `agent_list`) drops
    /// any prior-session agent that is no longer running. Prior-session
    /// agents that are still `Running` (e.g. interrupted by a process
    /// restart) stay visible — they may matter for ongoing recovery.
    ///
    /// `include_archived = true` returns everything, with the
    /// `from_prior_session` flag on each `SubAgentResult` so the model
    /// can tell active and archived apart at a glance.
    pub fn list_filtered(&self, include_archived: bool) -> Vec<SubAgentResult> {
        self.agents
            .values()
            .filter(|agent| {
                if include_archived {
                    return true;
                }
                if agent.status == SubAgentStatus::Running {
                    return true;
                }
                !self.is_from_prior_session(agent)
            })
            .map(|agent| self.snapshot_for_listing(agent))
            .collect()
    }

    /// Drop finished agents older than `max_age` without touching the state
    /// file. Foreground completion uses this: its records are memory-only
    /// (see [`Self::record_finished_result`]), so an eviction there has
    /// nothing to persist, and the tool path must not block the runtime on
    /// synchronous file I/O.
    fn cleanup_in_memory(&mut self, max_age: Duration) {
        self.agents.retain(|_, agent| {
            if agent.status == SubAgentStatus::Running {
                true
            } else {
                agent.started_at.elapsed() < max_age
            }
        });
    }

    /// Clean up completed agents older than the given duration.
    pub fn cleanup(&mut self, max_age: Duration) {
        let before = self.agents.len();
        self.cleanup_in_memory(max_age);
        if self.agents.len() != before {
            self.persist_state_best_effort();
        }
    }

    /// Record a foreground (`agent_run`, synchronous) child once its turn
    /// finished. Background children register when they spawn; the
    /// synchronous path never did, so `agent_eval` could not resolve the id
    /// the inline result and its recovery pointer advertise.
    ///
    /// Memory-only by design: the transcript handle lives in this process's
    /// handle store, so a persisted record could not restore the same
    /// recovery path after a restart. Background children keep their
    /// existing persisted lifecycle.
    fn record_finished_result(&mut self, result: &SubAgentResult) {
        self.cleanup_in_memory(COMPLETED_AGENT_RETENTION);
        let (input_tx, _input_rx) = mpsc::channel(CHILD_INPUT_CAPACITY);
        let mut agent = SubAgent::new(
            result.agent_id.clone(),
            result.agent_type.clone(),
            result.assignment.objective.clone(),
            result.assignment.clone(),
            result.model.clone(),
            result.nickname.clone(),
            None,
            input_tx,
            self.current_session_boot_id.clone(),
        );
        agent.session_name = result.name.clone();
        agent.fork_context = result.fork_context;
        // The record is created after the turn, so anchor `started_at` to
        // the run's real start: `snapshot()` derives `duration_ms` from
        // `elapsed()` and cleanup ages records from it.
        agent.started_at = instant_from_duration(Duration::from_millis(result.duration_ms));
        agent.status = result.status.clone();
        agent.result = result.result.clone();
        agent.steps_taken = result.steps_taken;
        agent.agent_memory = result.agent_memory.clone();
        self.agents.insert(result.agent_id.clone(), agent);
    }

    fn update_from_result(&mut self, agent_id: &str, result: SubAgentResult) {
        let mut changed = false;
        if let Some(agent) = self.agents.get_mut(agent_id) {
            agent.status = result.status;
            if agent.status != SubAgentStatus::Running {
                release_resident_leases_for(agent_id);
            }
            agent.assignment = result.assignment;
            agent.result = result.result;
            agent.steps_taken = result.steps_taken;
            agent.task_handle = None;
            changed = true;
        }
        if changed {
            self.persist_state_best_effort();
        }
    }

    fn update_failed(&mut self, agent_id: &str, error: String) {
        let mut changed = false;
        if let Some(agent) = self.agents.get_mut(agent_id) {
            agent.status = SubAgentStatus::Failed(error);
            release_resident_leases_for(agent_id);
            agent.task_handle = None;
            changed = true;
        }
        if changed {
            self.persist_state_best_effort();
        }
    }
}

/// Thread-safe wrapper for `SubAgentManager`.
pub type SharedSubAgentManager = Arc<RwLock<SubAgentManager>>;

/// Model-facing session projection returned by the v0.8.33 sub-agent API.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubAgentSessionProjection {
    pub name: String,
    pub agent_id: String,
    pub status: String,
    pub terminal: bool,
    pub context_mode: String,
    pub fork_context: bool,
    pub prefix_cache: SubAgentPrefixCacheProjection,
    pub transcript_handle: VarHandle,
    pub snapshot: SubAgentResult,
    #[serde(default, skip_serializing_if = "is_false")]
    pub timed_out: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubAgentPrefixCacheProjection {
    pub mode: String,
    pub parent_prefix: String,
    pub deepseek_prefix_cache_reuse: String,
}

fn subagent_prefix_cache_projection(snapshot: &SubAgentResult) -> SubAgentPrefixCacheProjection {
    if snapshot.fork_context {
        SubAgentPrefixCacheProjection {
            mode: "forked".to_string(),
            parent_prefix: "preserved_byte_identical_when_available".to_string(),
            deepseek_prefix_cache_reuse: "optimized_for_existing_parent_prefill".to_string(),
        }
    } else {
        SubAgentPrefixCacheProjection {
            mode: "fresh".to_string(),
            parent_prefix: "not_inherited".to_string(),
            deepseek_prefix_cache_reuse: "independent_child_prefill".to_string(),
        }
    }
}

async fn subagent_session_projection(
    snapshot: SubAgentResult,
    timed_out: bool,
    context: &ToolContext,
) -> SubAgentSessionProjection {
    let transcript_session_id = format!("agent:{}", snapshot.agent_id);
    let transcript_payload = json!({
        "kind": "subagent_session_snapshot",
        "agent_id": snapshot.agent_id.clone(),
        "name": snapshot.name.clone(),
        "status": subagent_status_name(&snapshot.status),
        "context_mode": snapshot.context_mode.clone(),
        "fork_context": snapshot.fork_context,
        "result": snapshot.result.clone(),
        "steps_taken": snapshot.steps_taken,
        "duration_ms": snapshot.duration_ms,
            "assignment": snapshot.assignment.clone(),
            "agent_memory": snapshot.agent_memory.clone(),
            "snapshot": snapshot.clone(),
    });
    let transcript_handle = {
        let mut store = context.runtime.handle_store.lock().await;
        let full_transcript_lookup = VarHandle {
            kind: "var_handle".to_string(),
            session_id: transcript_session_id.clone(),
            name: "full_transcript".to_string(),
            type_name: String::new(),
            length: 0,
            repr_preview: String::new(),
            sha256: String::new(),
        };
        if snapshot.status != SubAgentStatus::Running
            && let Some(record) = store.get(&full_transcript_lookup)
        {
            record.handle.clone()
        } else {
            store.insert_json(transcript_session_id, "transcript", transcript_payload)
        }
    };

    SubAgentSessionProjection {
        name: snapshot.name.clone(),
        agent_id: snapshot.agent_id.clone(),
        status: subagent_status_name(&snapshot.status).to_string(),
        terminal: snapshot.status != SubAgentStatus::Running,
        context_mode: snapshot.context_mode.clone(),
        fork_context: snapshot.fork_context,
        prefix_cache: subagent_prefix_cache_projection(&snapshot),
        transcript_handle,
        snapshot,
        timed_out,
    }
}

fn default_state_path(workspace: &Path) -> PathBuf {
    workspace
        .join(".codesmith")
        .join("state")
        .join(SUBAGENT_STATE_FILE)
}

/// A child's input queue refused a message: the child already ended (its
/// receiver is gone) or has `CHILD_INPUT_CAPACITY` unread inputs queued.
fn child_input_error<T>(agent_id: &str, err: &mpsc::error::TrySendError<T>) -> anyhow::Error {
    match err {
        mpsc::error::TrySendError::Full(_) => anyhow!(
            "Agent {agent_id} has {CHILD_INPUT_CAPACITY} unread inputs queued; wait for it to \
             read them before sending more"
        ),
        mpsc::error::TrySendError::Closed(_) => {
            anyhow!("Failed to send input to agent {agent_id}")
        }
    }
}

fn epoch_millis_now() -> u64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
        Err(_) => 0,
    }
}

fn instant_from_duration(duration: Duration) -> Instant {
    Instant::now()
        .checked_sub(duration)
        .unwrap_or_else(Instant::now)
}

pub(crate) fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let payload = serde_json::to_string_pretty(value)?;
    let tmp_path = path.with_extension("tmp");
    fs::write(&tmp_path, payload)?;
    fs::rename(tmp_path, path)?;
    Ok(())
}

/// Create a shared sub-agent manager with a configurable limit.
#[must_use]
pub fn new_shared_subagent_manager(workspace: PathBuf, max_agents: usize) -> SharedSubAgentManager {
    let max_agents = max_agents.clamp(1, MAX_SUBAGENTS);
    let state_path = default_state_path(&workspace);
    let mut manager = SubAgentManager::new(workspace, max_agents).with_state_path(state_path);
    if let Err(err) = manager.load_state() {
        // Routed through tracing instead of stderr — see comment in
        // `persist_state_best_effort` above.
        tracing::warn!(target: "subagent", ?err, "failed to load sub-agent state");
    }
    Arc::new(RwLock::new(manager))
}

// === Tool Implementations ===

/// Open a named background sub-agent session.
#[allow(dead_code)] // Registered by the adjacent v0.8.33 registry surface update.
pub struct AgentOpenTool {
    manager: SharedSubAgentManager,
    runtime: SubAgentRuntime,
    /// `SessionBeforeFork` emit (fork veto); forwarded to the spawn tool
    /// this delegates to. Rides the sub-agent runtime into child
    /// registries, so every generation's spawns are vetoable.
    extension_runner: Option<std::sync::Arc<codesmith_extensions::ExtensionRunner>>,
}

impl AgentOpenTool {
    #[allow(dead_code)] // Registered by the adjacent v0.8.33 registry surface update.
    #[must_use]
    pub fn new(manager: SharedSubAgentManager, runtime: SubAgentRuntime) -> Self {
        Self {
            manager,
            runtime,
            extension_runner: None,
        }
    }

    /// Attach the extension runner (fork-veto emit).
    #[must_use]
    pub fn with_extension_runner(
        mut self,
        runner: std::sync::Arc<codesmith_extensions::ExtensionRunner>,
    ) -> Self {
        self.extension_runner = Some(runner);
        self
    }
}

#[async_trait]
impl ToolSpec for AgentOpenTool {
    fn name(&self) -> &'static str {
        AGENT_OPEN_NAME
    }

    fn description(&self) -> &'static str {
        concat!(
            "Open a named child sub-agent session for focused background work. Returns the session name, status, agent_id, context_mode, prefix_cache metadata, and a handle_read-compatible transcript_handle. ",
            "Children are independent, so several agent_open calls issued in ONE message open concurrently (up to the sub-agent cap) — that is the fast path for parallel investigation: one child per target, all at once, rather than one per turn. ",
            "Use agent_eval to fetch or wait on the session, and agent_close to cancel/close it.\n\n",
            "Context control is explicit: omit fork_context or set it false for a fresh child with an independent prefill; set fork_context=true for perspective fanout over the current parent context. ",
            "Forked children preserve the parent system prompt and leading message prefix byte-identically where the runtime has that prefix, so DeepSeek can reuse its prefix cache before the child-specific task is appended.\n\n",
            "Sub-agent results are self-reports. Re-verify claimed side effects such as file edits, commands, network writes, tests, or git operations before reporting them as facts.\n\n",
            "Examples: `{\"name\": \"explore-auth\", \"prompt\": \"Map how authentication middleware is wired in this repo. Read-only: report file paths and a summary, no edits.\", \"agent_type\": \"Explore\"}` (isolated read-only sweep — the noisy transcript stays out of your context); ",
            "`{\"name\": \"review-plan\", \"prompt\": \"Review the plan above and list risks we missed.\", \"fork_context\": true}` (child sees the parent prefix). The prompt must be self-contained — the child does not see your conversation unless fork_context=true."
        )
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Stable model-facing session name. Defaults to the generated agent_id when omitted."
                },
                "session_name": {
                    "type": "string",
                    "description": "Alias for name"
                },
                "prompt": {
                    "type": "string",
                    "description": "Initial task description for the child session"
                },
                "message": {
                    "type": "string",
                    "description": "Alias for prompt"
                },
                "objective": {
                    "type": "string",
                    "description": "Alias for prompt"
                },
                "items": {
                    "type": "array",
                    "description": "Structured input items (text, mention, skill, local_image, image)",
                    "items": { "type": "object" }
                },
                "type": {
                    "type": "string",
                    "description": "Sub-agent type: general, explore, plan, review, implementer, verifier, custom"
                },
                "agent_type": {
                    "type": "string",
                    "description": "Alias for type"
                },
                "role": {
                    "type": "string",
                    "description": "Role alias: worker, explorer, awaiter, default"
                },
                "agent_role": {
                    "type": "string",
                    "description": "Alias for role"
                },
                "allowed_tools": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Explicit tool allowlist (required for custom type)"
                },
                "model": {
                    "type": "string",
                    "description": "Optional model id for this child — one the current provider serves"
                },
                "cwd": {
                    "type": "string",
                    "description": "Optional working directory for the child; must be inside the parent workspace"
                },
                "resident_file": {
                    "type": "string",
                    "description": "Optional file path for cache-aware resident mode; must be inside the workspace or a trusted root"
                },
                "fork_context": {
                    "type": "boolean",
                    "description": "false (default): fresh child with independent context/prefill. true: forked child that preserves the parent's byte-identical system/message prefix where available, then appends this task for DeepSeek prefix-cache reuse."
                },
                "max_depth": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 3,
                    "description": "Recursive child-agent budget for this session. 0 blocks agent_open from the child; 1-3 allow that many descendant levels."
                },
                "memory": {
                    "description": "Optional scoped persistent Agent Memory. Use a string scope ('user', 'project', 'local') or an object like {\"scope\": \"project\", \"snapshot\": \"initialize\"}.",
                    "oneOf": [
                        { "type": "string", "enum": ["user", "project", "local"] },
                        {
                            "type": "object",
                            "properties": {
                                "scope": { "type": "string", "enum": ["user", "project", "local"] },
                                "snapshot": { "type": "string", "enum": ["none", "initialize", "prompt-update"] }
                            }
                        }
                    ]
                }
            }
        })
    }

    /// Fan-out is the point of this family: several spawn calls in one
    /// assistant message run at once instead of queueing behind one another.
    /// A child is independent by construction — its own session, its own tool
    /// context — so it needs no target paths; and it inherits the parent's
    /// approval posture, so a non-auto parent's child still runs
    /// `permission_mode: "ask"` for its own reads and writes. Opening or
    /// closing a child is session management, not a workspace write.
    fn supports_parallel(&self) -> bool {
        true
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![
            ToolCapability::ExecutesCode,
            // Session management, not a workspace write: the child's own
            // registry is what plan mode narrows.
            ToolCapability::AllowedInPlanMode,
        ]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let mut spawn_tool = AgentSpawnTool::new(self.manager.clone(), self.runtime.clone());
        if let Some(runner) = self.extension_runner.clone() {
            spawn_tool = spawn_tool.with_extension_runner(runner);
        }
        let mut result = spawn_tool.execute(input, context).await?;
        // Program caller of a sibling tool: take the canonical value instead
        // of re-parsing the rendered content.
        let canonical = result.canonical.take().ok_or_else(|| {
            ToolError::execution_failed("agent_open projection failed: no canonical value")
        })?;
        // `canonical` is an `Arc<Value>`; `from_value` needs the owned
        // tree, so unwrap the Arc (cloning only if another holder exists).
        let snapshot: SubAgentResult = serde_json::from_value(Arc::unwrap_or_clone(canonical))
            .map_err(|e| {
                ToolError::execution_failed(format!("agent_open projection failed: {e}"))
            })?;
        let projection = subagent_session_projection(snapshot, false, context).await;
        let mut tool_result = ToolResult::json(&projection)
            .map_err(|e| ToolError::execution_failed(e.to_string()))?;
        tool_result.metadata = Some(json!({
            "status": projection.status,
            "terminal": projection.terminal,
            "context_mode": projection.context_mode,
            "prefix_cache": projection.prefix_cache,
        }));
        Ok(tool_result)
    }
}

/// Open a fast, non-thinking Flash V4 execution agent.
///
/// This is deliberately a thin wrapper over the durable `agent_open` runtime:
/// cost accounting, mailbox updates, transcript handles, cancellation, and
/// `agent_eval`/`agent_close` all stay on the same path.
pub struct ToolAgentTool {
    manager: SharedSubAgentManager,
    runtime: SubAgentRuntime,
}

impl ToolAgentTool {
    #[must_use]
    pub fn new(manager: SharedSubAgentManager, runtime: SubAgentRuntime) -> Self {
        Self { manager, runtime }
    }
}

#[async_trait]
impl ToolSpec for ToolAgentTool {
    fn name(&self) -> &'static str {
        "tool_agent"
    }

    fn description(&self) -> &'static str {
        concat!(
            "Open an experimental fast-lane execution agent (Fin): the active provider's light tier with thinking forced off. ",
            "Use it for simple tool-bound work such as OCR, file/search lookups, fetches, or command probes where the parent model should keep planning and synthesis context clean. ",
            "Returns the same session projection as agent_open; use agent_eval to fetch/wait and agent_close to close it. ",
            "Do not use this for nuanced implementation, architecture, release decisions, or tasks that need careful reasoning."
        )
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Stable model-facing session name. Defaults to the generated agent_id when omitted."
                },
                "session_name": {
                    "type": "string",
                    "description": "Alias for name"
                },
                "prompt": {
                    "type": "string",
                    "description": "Initial tool-bound task for the fast execution agent"
                },
                "message": {
                    "type": "string",
                    "description": "Alias for prompt"
                },
                "objective": {
                    "type": "string",
                    "description": "Alias for prompt"
                },
                "items": {
                    "type": "array",
                    "description": "Structured input items (text, mention, skill, local_image, image)",
                    "items": { "type": "object" }
                },
                "allowed_tools": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional explicit tool allowlist for this executor"
                },
                "cwd": {
                    "type": "string",
                    "description": "Optional working directory for the child; must be inside the parent workspace"
                },
                "fork_context": {
                    "type": "boolean",
                    "description": "Defaults to false. Set true only when the executor needs the parent prefix."
                },
                "max_depth": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 3,
                    "description": "Recursive child-agent budget. Defaults to 0 for tool_agent."
                }
            },
            "required": ["prompt"]
        })
    }

    /// Fan-out is the point of this family: several spawn calls in one
    /// assistant message run at once instead of queueing behind one another.
    /// A child is independent by construction — its own session, its own tool
    /// context — so it needs no target paths; and it inherits the parent's
    /// approval posture, so a non-auto parent's child still runs
    /// `permission_mode: "ask"` for its own reads and writes. Opening or
    /// closing a child is session management, not a workspace write.
    fn supports_parallel(&self) -> bool {
        true
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![
            ToolCapability::ExecutesCode,
            // Session management, not a workspace write: the child's own
            // registry is what plan mode narrows.
            ToolCapability::AllowedInPlanMode,
        ]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let mut forwarded = input;
        let object = forwarded.as_object_mut().ok_or_else(|| {
            ToolError::invalid_input("tool_agent input must be an object".to_string())
        })?;
        object.insert("type".to_string(), Value::String("tool-agent".to_string()));
        object.remove("model");
        object.remove("agent_type");
        object.remove("agent_name");
        object.remove("role");
        object.remove("agent_role");
        object
            .entry("fork_context".to_string())
            .or_insert(Value::Bool(false));
        object.entry("max_depth".to_string()).or_insert(json!(0));

        AgentOpenTool::new(self.manager.clone(), self.runtime.clone())
            .execute(forwarded, context)
            .await
    }
}

/// Tool to spawn a background sub-agent.
pub struct AgentSpawnTool {
    manager: SharedSubAgentManager,
    runtime: SubAgentRuntime,
    name: &'static str,
    /// `SessionBeforeFork` emit (fork veto) — see [`AgentOpenTool`].
    extension_runner: Option<std::sync::Arc<codesmith_extensions::ExtensionRunner>>,
}

impl AgentSpawnTool {
    /// Create a new spawn tool.
    #[must_use]
    pub fn new(manager: SharedSubAgentManager, runtime: SubAgentRuntime) -> Self {
        Self::with_name(manager, runtime, "agent_spawn")
    }

    /// Create a new spawn tool with a custom tool name alias.
    #[must_use]
    pub fn with_name(
        manager: SharedSubAgentManager,
        runtime: SubAgentRuntime,
        name: &'static str,
    ) -> Self {
        Self {
            manager,
            runtime,
            name,
            extension_runner: None,
        }
    }

    /// Attach the extension runner (`SessionBeforeFork` emit).
    #[must_use]
    pub fn with_extension_runner(
        mut self,
        runner: std::sync::Arc<codesmith_extensions::ExtensionRunner>,
    ) -> Self {
        self.extension_runner = Some(runner);
        self
    }
}

#[async_trait]
impl ToolSpec for AgentSpawnTool {
    fn name(&self) -> &'static str {
        self.name
    }

    fn description(&self) -> &'static str {
        concat!(
            "Spawn a background sub-agent for a focused task. Returns an agent_id immediately; follow with agent_result to retrieve the final result. Default cap of 10 concurrent sub-agents (configurable via `[subagents].max_concurrent`); each is a full sub-agent loop, so cancel or wait if you hit the cap. For parallel one-shot LLM queries, just emit multiple tool calls in one turn — the dispatcher runs them in parallel.\n\n",
            "## Trust model: subagent results are self-reports, not verified facts\n\n",
            "`agent_result` returns the child's narrative summary of what happened. For operations with external side effects, the child's summary may be wrong. Re-verify before reporting success to the user:\n\n",
            "| Side effect | Re-verify with |\n|---|---|\n| URL claimed posted/written | `fetch_url` and check the response |\n| File claimed created | `read_file` or `list_dir` |\n| File claimed edited | `read_file` and check the change is present |\n| HTTP POST/PUT response | inspect status code and body |\n| Git operation | `git_status` / `git_diff` |\n| Test claimed passing | `run_tests` |\n| Process claimed started | `exec_shell` (e.g. `pgrep`, `lsof -i`) |\n\n",
            "If the child returns a verifiable handle (URL, file path, exit code, commit SHA), check it. If it doesn't, ask the child to return one or verify yourself before proceeding."
        )
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "prompt": {
                    "type": "string",
                    "description": "Task description for the sub-agent"
                },
                "message": {
                    "type": "string",
                    "description": "Alias for prompt"
                },
                "objective": {
                    "type": "string",
                    "description": "Alias for prompt"
                },
                "items": {
                    "type": "array",
                    "description": "Structured input items (text, mention, skill, local_image, image)",
                    "items": {
                        "type": "object"
                    }
                },
                "type": {
                    "type": "string",
                    "description": "Sub-agent type or custom agent definition name. Built-ins: general, explore, plan, review, implementer, verifier, custom. Custom definitions are loaded from .codesmith/agents, .claude/agents, ~/.codesmith/agents, or ~/.claude/agents."
                },
                "agent_type": {
                    "type": "string",
                    "description": "Alias for type"
                },
                "agent_name": {
                    "type": "string",
                    "description": "Alias for type; may name a custom agent definition"
                },
                "role": {
                    "type": "string",
                    "description": "Role alias: worker, explorer, awaiter, default"
                },
                "agent_role": {
                    "type": "string",
                    "description": "Alias for role"
                },
                "allowed_tools": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Explicit tool allowlist (required for custom type). Default behavior is full registry inheritance from the parent; approval-gated tools still require an auto-approved parent."
                },
                "model": {
                    "type": "string",
                    "description": "Optional model id for this child — one the current provider serves. Explicit model wins over role/type defaults; omit to inherit."
                },
                "cwd": {
                    "type": "string",
                    "description": "Optional working directory for the child. Must be inside the parent's workspace (use a relative path or an absolute path under the workspace root). Used for the parallel-worktree pattern: parent runs `git worktree add .worktrees/feature-x ...` then spawns the child with `cwd: \".worktrees/feature-x\"`."
                },
                "resident_file": {
                    "type": "string",
                    "description": "Optional file path for cache-aware resident mode; must be inside the workspace or a trusted root. When set, the child's system prefix is augmented with the full contents of this file so DeepSeek's prefix cache stays warm across follow-up send_input calls. A resident lease does not block: a second spawn on the same file still runs."
                },
                "fork_context": {
                    "type": "boolean",
                    "description": "When true, inherit the parent's system prompt and conversation prefix before appending this task. This preserves DeepSeek prefix-cache reuse and gives the child full parent context. Defaults to false for independent exploration."
                },
                "memory": {
                    "description": "Optional scoped persistent Agent Memory. Use a string scope ('user', 'project', 'local') or an object like {\"scope\": \"project\", \"snapshot\": \"initialize\"}.",
                    "oneOf": [
                        { "type": "string", "enum": ["user", "project", "local"] },
                        {
                            "type": "object",
                            "properties": {
                                "scope": { "type": "string", "enum": ["user", "project", "local"] },
                                "snapshot": { "type": "string", "enum": ["none", "initialize", "prompt-update"] }
                            }
                        }
                    ]
                }
            }
        })
    }

    /// Fan-out is the point of this family: several spawn calls in one
    /// assistant message run at once instead of queueing behind one another.
    /// A child is independent by construction — its own session, its own tool
    /// context — so it needs no target paths; and it inherits the parent's
    /// approval posture, so a non-auto parent's child still runs
    /// `permission_mode: "ask"` for its own reads and writes. Opening or
    /// closing a child is session management, not a workspace write.
    fn supports_parallel(&self) -> bool {
        true
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![
            ToolCapability::ExecutesCode,
            // Session management, not a workspace write: the child's own
            // registry is what plan mode narrows.
            ToolCapability::AllowedInPlanMode,
        ]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let mut spawn_request = parse_off_thread(
            input,
            &self.runtime.context.cwd,
            self.runtime.api_provider,
            parse_spawn_request_with_workspace,
        )
        .await?;

        // Coordinator lineage fixes the default worker type: a DIRECT spawn
        // from coordinator mode without an explicit type (or a plain
        // `general`) becomes a `CoordinatorWorker`, so
        // `WORKER_EXCLUDED_TOOLS` and the worker intro actually apply instead
        // of silently never matching. Explicit role picks (explore /
        // implementer / verifier / ...) are the coordinator's to make and
        // stay untouched.
        //
        // `spawn_depth == 0` is the same boundary ticket creation uses: a
        // worker's own child is a grandchild — it gets no ticket and no
        // `ticket_report` tool, so labelling it `CoordinatorWorker` would
        // instruct it to call a tool its surface does not carry.
        if context.mode == AppMode::Coordinator
            && self.runtime.spawn_depth == 0
            && matches!(spawn_request.agent_type, SubAgentType::General)
        {
            spawn_request.agent_type = SubAgentType::CoordinatorWorker;
        }

        // Depth cap: reject before locking the manager so we don't introduce
        // unnecessary contention. Mirrors codex's pattern (allow-equal at the
        // boundary; reject when `next > max`).
        if self.runtime.would_exceed_depth() {
            return Err(ToolError::execution_failed(format!(
                "Sub-agent depth limit reached (current depth {}, max {}). \
                 Increase via [runtime] max_spawn_depth in config.toml.",
                self.runtime.spawn_depth, self.runtime.max_spawn_depth
            )));
        }

        // `SessionBeforeFork` — serial (veto) seam before the child forks
        // session state (same idiom as `SessionBeforeCompact`): `Cancel`
        // aborts the spawn with a model-visible error; everything else
        // proceeds. The runner rides the sub-agent runtime, so this fires
        // at every generation — grandchildren forks are vetoable too.
        if let Some(runner) = fork_veto_runner(self.extension_runner.as_ref(), &self.runtime) {
            let out = emit_fork_veto(
                runner,
                self.runtime.spawn_depth,
                spawn_request.agent_type.as_str(),
            )
            .await;
            if matches!(
                out.outcome,
                codesmith_agent::extension::HandlerOutcome::Cancel { .. }
            ) {
                return Err(ToolError::execution_failed(
                    "sub-agent fork vetoed by an extension (session-before-fork)",
                ));
            }
        }

        // Validate cwd if supplied: must canonicalize inside the parent
        // workspace, or inside a directory the user trusted with
        // `/trust add <path>` — that is how a second repository becomes
        // explorable (the child's workspace root becomes that directory, so
        // its own path checks are bounded there). Catches accidents like
        // `cwd: "/etc"`.
        let validated_cwd = if let Some(requested_cwd) = spawn_request.cwd.as_ref() {
            let parent_workspace = &self.runtime.context.workspace;
            let resolved = if requested_cwd.is_absolute() {
                requested_cwd.clone()
            } else {
                parent_workspace.join(requested_cwd)
            };
            let canonical = resolved.canonicalize().map_err(|e| {
                ToolError::invalid_input(format!(
                    "Invalid cwd '{}': {e} (path may not exist yet — create the worktree first)",
                    requested_cwd.display()
                ))
            })?;
            let workspace_canonical = parent_workspace
                .canonicalize()
                .unwrap_or_else(|_| parent_workspace.clone());
            // Only the canonical path goes to the trust check: as text,
            // `<trusted>/../../.ssh` starts with the trusted root.
            if !canonical.starts_with(&workspace_canonical)
                && !context.is_trusted_external_path(&canonical)
            {
                return Err(ToolError::invalid_input(format!(
                    "cwd must be inside the parent workspace or a trusted external path: {} is \
                     not under {}. Run `/trust add {}` to allow it.",
                    canonical.display(),
                    workspace_canonical.display(),
                    canonical.display()
                )));
            }
            Some(canonical)
        } else {
            None
        };

        // Derive the child's runtime as a durable background job: it keeps
        // its own cancellation token, inherits the parent approval state, and
        // optionally overrides cwd if the caller passed one (used for the
        // parallel-worktree pattern).
        let mut child_runtime = self.runtime.background_runtime();
        if let Some(max_depth) = spawn_request.max_depth {
            child_runtime.max_spawn_depth = child_runtime.spawn_depth.saturating_add(max_depth);
        }
        if let Some(cwd) = validated_cwd.as_ref() {
            child_runtime.context.workspace = cwd.clone();
            child_runtime.context.cwd = child_runtime.context.workspace.clone();
        }
        let resolved_agent_memory = if let Some(memory_request) = spawn_request.memory.clone() {
            Some(resolve_agent_memory_for_spawn(
                &child_runtime.context.workspace,
                spawn_request.agent_type.as_str(),
                memory_request,
            )?)
        } else {
            None
        };
        if let Some(memory) = resolved_agent_memory.as_ref() {
            child_runtime.context.agent_memory_dir = Some(memory.dir.clone());
            child_runtime.context.agent_memory_agent_type = Some(memory.agent_type.clone());
            child_runtime.context.agent_memory_scope = Some(memory.scope.as_str().to_string());
        }
        let configured_model = match spawn_request.model.clone() {
            Some(model) => Some(model),
            None => configured_model_for_role_or_type(
                &self.runtime,
                spawn_request.assignment.role.as_deref(),
                &spawn_request.agent_type,
            )?,
        };

        // Cache-aware resident mode (#529): prepend file contents to the prompt
        // so the child's prefix is byte-stable for DeepSeek prefix caching.
        let (effective_prompt, resident_conflict) =
            if let Some(ref file_path) = spawn_request.resident_file {
                // Model-supplied, so it goes through the workspace and
                // trusted-root boundary every other read goes through, off
                // the async worker; a file that cannot be read fails the
                // spawn instead of sending the child a prompt without it.
                let abs_path = context.resolve_path(file_path)?;
                let file_contents = tokio::fs::read_to_string(&abs_path).await.map_err(|e| {
                    ToolError::invalid_input(format!("Invalid resident_file '{file_path}': {e}"))
                })?;
                let prefixed = format!(
                    "<!-- resident_file: {file_path} -->\n```\n{file_contents}\n```\n\n{}",
                    spawn_request.prompt
                );
                // Check ownership (best-effort, non-blocking). The lease
                // itself is taken only by a spawn that succeeds — see below.
                let conflict = resident_lease_owner(file_path).map(|owner| {
                    format!("Warning: agent {owner} already holds a resident lease on {file_path}")
                });
                (prefixed, conflict)
            } else {
                (spawn_request.prompt.clone(), None)
            };

        let route = resolve_subagent_assignment_route(
            &self.runtime,
            configured_model,
            &effective_prompt,
            &spawn_request.agent_type,
        )
        .await;
        child_runtime.model = route.model.clone();
        child_runtime.reasoning_effort = route.reasoning_effort.clone();
        child_runtime.reasoning_effort_auto = false;
        let effective_model = route.model;

        if matches!(spawn_request.agent_type, SubAgentType::Team)
            || spawn_request.team_name.is_some()
        {
            let result = spawn_team_teammate(
                Arc::clone(&self.manager),
                child_runtime,
                spawn_request,
                Some(effective_model.clone()),
                effective_prompt,
                validated_cwd,
            )
            .await?;
            return ToolResult::json(&result)
                .map_err(|e| ToolError::execution_failed(e.to_string()));
        }

        let mut manager = self.manager.write().await;

        let result = manager
            .spawn_background_with_assignment_options(
                Arc::clone(&self.manager),
                child_runtime,
                spawn_request.agent_type,
                effective_prompt,
                spawn_request.assignment,
                spawn_request.allowed_tools,
                SubAgentSpawnOptions {
                    name: spawn_request.session_name.clone(),
                    model: Some(effective_model),
                    nickname: None,
                    fork_context: spawn_request.fork_context,
                    agent_memory: resolved_agent_memory,
                },
            )
            .map_err(|e| ToolError::execution_failed(format!("Failed to spawn sub-agent: {e}")))?;
        // Lock ordering (registry ↔ sub-agent manager): the registration
        // below takes the background-task registry lock, while cancel/poll
        // take the manager lock from inside the registry lock — nesting
        // manager → registry against registry → manager would deadlock, so
        // the manager write guard must be dropped first.
        drop(manager);

        if let Some(bg_registry) = self
            .runtime
            .context
            .runtime
            .background_task_registry
            .as_ref()
        {
            let description = if result.assignment.objective.trim().is_empty() {
                result
                    .result
                    .clone()
                    .unwrap_or_else(|| "background agent".to_string())
            } else {
                result.assignment.objective.clone()
            };
            bg_registry
                .register_agent_task(
                    result.agent_id.clone(),
                    result.agent_type.clone(),
                    result.model.clone(),
                    description,
                )
                .await;
        }

        // The lease is taken here and only here, under the agent id that
        // `release_resident_leases_for` matches at terminal-state transitions.
        // A placeholder written before the spawn was never released when the
        // spawn failed or took the team path, and reported a conflict for
        // the rest of the process.
        if let Some(ref file_path) = spawn_request.resident_file
            && resident_conflict.is_none()
        {
            RESIDENT_LEASES
                .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .entry(file_path.clone())
                .or_insert_with(|| result.agent_id.clone());
        }

        let mut tool_result = if self.name == "spawn_agent" {
            let mut payload = json!({
                "agent_id": result.agent_id.clone(),
                "nickname": result.nickname.clone(),
                "model": result.model.clone()
            });
            if let Some(ref warning) = resident_conflict {
                payload["resident_conflict"] = json!(warning);
            }
            ToolResult::json(&payload).map_err(|e| ToolError::execution_failed(e.to_string()))?
        } else {
            ToolResult::json(&result).map_err(|e| ToolError::execution_failed(e.to_string()))?
        };
        if result.status == SubAgentStatus::Running {
            if self.name == "spawn_agent" {
                tool_result.metadata = Some(json!({
                    "status": "Running",
                    "snapshot": result
                }));
            } else {
                tool_result.metadata = Some(json!({ "status": "Running" }));
            }
        }
        if let Some(agent_memory) = result.agent_memory.as_ref() {
            let existing = tool_result.metadata.take().unwrap_or_else(|| json!({}));
            tool_result.metadata = Some(match existing {
                Value::Object(mut map) => {
                    map.insert("agent_memory".to_string(), json!(agent_memory));
                    Value::Object(map)
                }
                other => json!({
                    "agent_memory": agent_memory,
                    "metadata": other
                }),
            });
        }
        // Annotate alias invocations with a deprecation notice so the model
        // can migrate to the canonical name before removal in v0.8.0.
        if self.name == "spawn_agent" {
            tool_result = wrap_with_deprecation_notice(tool_result, "spawn_agent", "agent_spawn");
        }
        Ok(tool_result)
    }
}

/// Create and start an in-process teammate runtime for AgentTeams.
async fn spawn_team_teammate(
    manager: SharedSubAgentManager,
    runtime: SubAgentRuntime,
    spawn_request: SpawnRequest,
    effective_model: Option<String>,
    effective_prompt: String,
    validated_cwd: Option<PathBuf>,
) -> Result<SubAgentResult, ToolError> {
    let kind = crate::tools::team::backend::detect::detect_backend_kind();
    match kind {
        crate::tools::team::backend::BackendKind::InProcess => {
            spawn_team_teammate_in_process(
                manager,
                runtime,
                spawn_request,
                effective_model,
                effective_prompt,
                validated_cwd,
            )
            .await
        }
        crate::tools::team::backend::BackendKind::Tmux
        | crate::tools::team::backend::BackendKind::Iter => {
            spawn_team_teammate_in_pane(
                kind,
                runtime,
                spawn_request,
                effective_model,
                effective_prompt,
                validated_cwd,
            )
            .await
        }
    }
}

/// In-process teammate spawn — the original path: register the teammate in
/// the leader's `TeamContext` + on-disk team file, construct a
/// `TeammateRuntime`, and drive `run_teammate_loop` in a supervised task.
async fn spawn_team_teammate_in_process(
    manager: SharedSubAgentManager,
    runtime: SubAgentRuntime,
    spawn_request: SpawnRequest,
    effective_model: Option<String>,
    effective_prompt: String,
    validated_cwd: Option<PathBuf>,
) -> Result<SubAgentResult, ToolError> {
    let shared_team_context = runtime
        .context
        .runtime
        .team_context
        .clone()
        .ok_or_else(|| ToolError::not_available("AgentTeams runtime is not attached"))?;

    let cancel_token = CancellationToken::new();
    let agent_id = format!("team_agent_{}", &Uuid::new_v4().to_string()[..8]);
    let agent_name = spawn_request
        .session_name
        .clone()
        .unwrap_or_else(|| agent_id.clone());
    let agent_type = spawn_request.agent_type.clone();
    let cwd = validated_cwd.unwrap_or_else(|| runtime.context.cwd.clone());
    let now = chrono::Utc::now().timestamp_millis();

    let (team_name, task_v2_manager, permission_registry) = {
        let mut slot = shared_team_context.lock().await;
        let ctx = slot.as_mut().ok_or_else(|| {
            ToolError::invalid_input("No active team. Call team_create before spawning teammates.")
        })?;
        if let Some(requested) = spawn_request.team_name.as_ref()
            && requested != &ctx.team_name
        {
            return Err(ToolError::invalid_input(format!(
                "Active team is '{}', not '{}'",
                ctx.team_name, requested
            )));
        }
        if ctx
            .teammates
            .values()
            .any(|existing| existing.name == agent_name)
            || ctx.teammate_cancel_tokens.contains_key(&agent_name)
        {
            return Err(ToolError::invalid_input(format!(
                "Teammate '{agent_name}' already exists"
            )));
        }

        // One locked read-modify-write: an unguarded read→add→write could
        // erase a concurrent roster change from another agent process.
        with_team_file(&ctx.team_name, |team_file| {
            add_member(
                team_file,
                TeamMember {
                    agent_id: agent_id.clone(),
                    name: agent_name.clone(),
                    agent_type: Some(agent_type.as_str().to_string()),
                    model: effective_model.clone(),
                    prompt: Some(effective_prompt.clone()),
                    color: None,
                    joined_at: now,
                    cwd: cwd.to_string_lossy().to_string(),
                    worktree_path: None,
                    session_id: None,
                    is_active: true,
                },
            )
        })
        .map_err(|e| ToolError::execution_failed(format!("Failed to update team config: {e:#}")))?;

        ctx.teammates.insert(
            agent_id.clone(),
            TeammateInfo {
                name: agent_name.clone(),
                agent_type: agent_type.as_str().to_string(),
                color: None,
                cwd: cwd.clone(),
                spawned_at: now,
            },
        );
        ctx.teammate_cancel_tokens
            .insert(agent_name.clone(), cancel_token.clone());

        let permission_registry = runtime
            .context
            .runtime
            .permission_request_registry
            .clone()
            .unwrap_or_else(crate::tools::team::new_shared_permission_registry);

        (
            ctx.team_name.clone(),
            ctx.task_v2_manager.clone(),
            permission_registry,
        )
    };

    let mut teammate_context = runtime.context.clone();
    teammate_context.cwd = cwd.clone();
    teammate_context.runtime.team_sender = Some(agent_name.clone());
    let mut teammate_runtime = runtime
        .child_runtime()
        .with_cancel_token(cancel_token.clone());
    teammate_runtime.context = teammate_context.clone();
    if let Some(model) = effective_model.as_ref() {
        teammate_runtime.model = model.clone();
    }

    let rt = TeammateRuntime {
        agent_id: agent_id.clone(),
        agent_name: agent_name.clone(),
        team_name: team_name.clone(),
        color: None,
        cancel_token: cancel_token.clone(),
        task_v2_manager,
        initial_prompt: effective_prompt.clone(),
        permission_mode: if runtime.context.auto_approve {
            "auto".to_string()
        } else {
            "ask".to_string()
        },
        permission_registry,
        subagent_manager: manager.clone(),
        subagent_runtime: teammate_runtime,
        tool_context: teammate_context,
        agent_type: agent_type.clone(),
        model: effective_model.clone(),
        allowed_tools: spawn_request.allowed_tools.clone(),
    };

    let cleanup_team_context = shared_team_context.clone();
    let cleanup_agent_id = agent_id.clone();
    let cleanup_agent_name = agent_name.clone();
    let cleanup_team_name = team_name.clone();
    spawn_supervised(
        "team-teammate-loop",
        std::panic::Location::caller(),
        async move {
            let _result = run_teammate_loop(rt).await;
            let mut slot = cleanup_team_context.lock().await;
            if let Some(ctx) = slot.as_mut() {
                ctx.teammates.remove(&cleanup_agent_id);
                ctx.teammate_cancel_tokens.remove(&cleanup_agent_name);
            }
            // One locked read-modify-write: an unguarded
            // read→set_inactive→write could erase a concurrent roster
            // change from another agent process.
            if let Err(err) = with_team_file(&cleanup_team_name, |team_file| {
                crate::tools::team::set_member_inactive(team_file, &cleanup_agent_name)
            }) {
                crate::logging::warn(format!(
                    "failed to mark teammate '{cleanup_agent_name}' inactive after exit: {err:#}"
                ));
            }
        },
    );

    Ok(SubAgentResult {
        name: agent_name,
        agent_id,
        context_mode: "team".to_string(),
        fork_context: false,
        agent_type,
        assignment: spawn_request.assignment,
        model: effective_model.unwrap_or_else(|| runtime.model.clone()),
        nickname: None,
        status: SubAgentStatus::Running,
        agent_memory: None,
        result: Some(format!("Teammate spawned in team '{team_name}'")),
        steps_taken: 0,
        duration_ms: 0,
        from_prior_session: false,
    })
}

/// Pane-backed teammate spawn (tmux / iTerm2). Registers the teammate
/// leader-side (on-disk team file + in-memory `TeamContext` entry) so the
/// leader can list / message it, then launches `codesmith team-teammate …`
/// in a new pane/tab via the detected [`TeammateBackend`].
///
/// Unlike the in-process path, there is no leader-side cancellation token or
/// cleanup task: the pane process owns its own lifecycle and marks itself
/// inactive in the team file when it exits. The leader's in-memory entry is
/// best-effort and reconciled on next team-file read.
async fn spawn_team_teammate_in_pane(
    kind: crate::tools::team::backend::BackendKind,
    runtime: SubAgentRuntime,
    spawn_request: SpawnRequest,
    effective_model: Option<String>,
    effective_prompt: String,
    validated_cwd: Option<PathBuf>,
) -> Result<SubAgentResult, ToolError> {
    use crate::tools::team::backend::{
        TeammateBackend, TeammateSpawnSpec, iterm::ITermBackend, tmux::TmuxBackend,
    };

    let shared_team_context = runtime
        .context
        .runtime
        .team_context
        .clone()
        .ok_or_else(|| ToolError::not_available("AgentTeams runtime is not attached"))?;

    let agent_id = format!("team_agent_{}", &Uuid::new_v4().to_string()[..8]);
    let agent_name = spawn_request
        .session_name
        .clone()
        .unwrap_or_else(|| agent_id.clone());
    let agent_type = spawn_request.agent_type.clone();
    let cwd = validated_cwd.unwrap_or_else(|| runtime.context.cwd.clone());
    let now = chrono::Utc::now().timestamp_millis();

    // Leader-side registration: validate the active team, write the member to
    // the on-disk team file, and insert an in-memory entry so `team_list` /
    // `send_message` see the teammate before the pane comes up.
    let team_name = {
        let mut slot = shared_team_context.lock().await;
        let ctx = slot.as_mut().ok_or_else(|| {
            ToolError::invalid_input("No active team. Call team_create before spawning teammates.")
        })?;
        if let Some(requested) = spawn_request.team_name.as_ref()
            && requested != &ctx.team_name
        {
            return Err(ToolError::invalid_input(format!(
                "Active team is '{}', not '{}'",
                ctx.team_name, requested
            )));
        }
        if ctx
            .teammates
            .values()
            .any(|existing| existing.name == agent_name)
        {
            return Err(ToolError::invalid_input(format!(
                "Teammate '{agent_name}' already exists"
            )));
        }

        // One locked read-modify-write: an unguarded read→add→write could
        // erase a concurrent roster change from another agent process.
        with_team_file(&ctx.team_name, |team_file| {
            add_member(
                team_file,
                TeamMember {
                    agent_id: agent_id.clone(),
                    name: agent_name.clone(),
                    agent_type: Some(agent_type.as_str().to_string()),
                    model: effective_model.clone(),
                    prompt: Some(effective_prompt.clone()),
                    color: None,
                    joined_at: now,
                    cwd: cwd.to_string_lossy().to_string(),
                    worktree_path: None,
                    session_id: None,
                    is_active: true,
                },
            )
        })
        .map_err(|e| ToolError::execution_failed(format!("Failed to update team config: {e:#}")))?;

        ctx.teammates.insert(
            agent_id.clone(),
            TeammateInfo {
                name: agent_name.clone(),
                agent_type: agent_type.as_str().to_string(),
                color: None,
                cwd: cwd.clone(),
                spawned_at: now,
            },
        );
        ctx.team_name.clone()
    };

    let mut spec = TeammateSpawnSpec::new(agent_id.clone(), agent_name.clone(), team_name.clone());
    spec.agent_type = agent_type.as_str().to_string();
    spec.prompt = effective_prompt.clone();
    spec.model = effective_model.clone();
    spec.cwd = cwd.clone();
    spec.allowed_tools = spawn_request.allowed_tools.clone();
    spec.permission_mode = if runtime.context.auto_approve {
        PermissionMode::Auto
    } else {
        PermissionMode::Ask
    };
    // Auto-approving the teammate is not trusting it with the sandbox
    // bypass: only a lead that is itself trusted passes that on.
    spec.trust_mode = runtime.context.trust_mode;
    // A pane does not inherit this process's environment: hand the
    // teammate the provider variables through the env file.
    spec.env = crate::tools::team::backend::provider_env_vars();

    let backend: Box<dyn TeammateBackend> = match kind {
        crate::tools::team::backend::BackendKind::Tmux => Box::new(TmuxBackend::new()),
        crate::tools::team::backend::BackendKind::Iter => Box::new(ITermBackend::new()),
        crate::tools::team::backend::BackendKind::InProcess => {
            // Unreachable: caller only routes pane backends here.
            return Err(ToolError::execution_failed(
                "in-process backend routed to pane spawn path",
            ));
        }
    };

    let spawned = match backend.spawn(&spec).await {
        Ok(s) => s,
        Err(e) => {
            // Roll back the leader-side registration so a failed spawn does
            // not leave a phantom teammate in the team file / context.
            let _ = with_team_file(&team_name, |team_file| {
                crate::tools::team::remove_member_by_name(team_file, &agent_name);
                Ok(())
            });
            let mut slot = shared_team_context.lock().await;
            if let Some(ctx) = slot.as_mut() {
                ctx.teammates.remove(&agent_id);
            }
            return Err(e.into_tool_error());
        }
    };

    Ok(SubAgentResult {
        name: agent_name,
        agent_id,
        context_mode: format!("team:{}", spawned.backend.as_str()),
        fork_context: false,
        agent_type,
        assignment: spawn_request.assignment,
        model: effective_model.unwrap_or_else(|| runtime.model.clone()),
        nickname: None,
        status: SubAgentStatus::Running,
        agent_memory: None,
        result: Some(format!(
            "Teammate spawned in team '{team_name}' via {} backend",
            spawned.backend.as_str()
        )),
        steps_taken: 0,
        duration_ms: 0,
        from_prior_session: false,
    })
}

// === Sync foreground sub-agent (agent_run) ===

/// Request parameters for the `agent_run` tool.
#[derive(Debug, Clone)]
struct AgentRunRequest {
    prompt: String,
    agent_type: SubAgentType,
    assignment: SubAgentAssignment,
    allowed_tools: Option<Vec<String>>,
    model: Option<String>,
    cwd: Option<PathBuf>,
    fork_context: bool,
    run_in_background: bool,
    max_depth: Option<u32>,
    /// Optional scoped persistent memory for this agent type.
    memory: Option<AgentMemoryRequest>,
}

fn parse_run_request_with_workspace(
    input: &Value,
    workspace: &Path,
    api_provider: Option<crate::config::ApiProvider>,
) -> Result<AgentRunRequest, ToolError> {
    let prompt = parse_text_or_items(
        input,
        &["prompt", "message", "objective", "description"],
        "items",
        "prompt",
    )?;

    let (agent_type, definition, type_input, role_input) = parse_agent_reference(input, workspace)?;

    if let Some(role) = role_input
        && normalize_role_alias(role).is_none()
    {
        return Err(ToolError::invalid_input(format!(
            "Invalid role alias '{role}'. Use: worker, explorer, awaiter, default"
        )));
    }

    let role = role_input
        .and_then(normalize_role_alias)
        .or_else(|| type_input.and_then(normalize_role_alias))
        .map(str::to_string)
        .or_else(|| {
            definition
                .as_ref()
                .map(|definition| definition.name.clone())
        });

    let prompt = merge_definition_prompt(prompt, definition.as_ref());
    let allowed_tools = merge_allowed_tools(input, definition.as_ref());

    let cwd = parse_optional_cwd(input)?;
    let model = parse_optional_subagent_model(input, "model", api_provider)?.or_else(|| {
        definition
            .as_ref()
            .and_then(|definition| definition.model.clone())
    });
    let fork_context =
        parse_optional_bool(input, &["fork_context", "forkContext", "inherit_context"])
            .unwrap_or(false);
    let run_in_background = parse_optional_bool(
        input,
        &["run_in_background", "runInBackground", "background"],
    )
    .unwrap_or(false);
    let max_depth = parse_optional_max_depth(input)?;

    let memory = parse_memory_with_definition(input, definition.as_ref())?;

    Ok(AgentRunRequest {
        prompt: prompt.clone(),
        agent_type,
        assignment: SubAgentAssignment::new(prompt, role),
        allowed_tools,
        model,
        cwd,
        fork_context,
        run_in_background,
        max_depth,
        memory,
    })
}

fn parse_run_request(input: &Value) -> Result<AgentRunRequest, ToolError> {
    parse_run_request_with_workspace(input, Path::new("."), None)
}

/// Parse a spawn or run request off the async worker: a custom-agent
/// definition lookup probes and reads files from disk.
async fn parse_off_thread<T: Send + 'static>(
    input: Value,
    cwd: &Path,
    api_provider: Option<crate::config::ApiProvider>,
    parse: fn(&Value, &Path, Option<crate::config::ApiProvider>) -> Result<T, ToolError>,
) -> Result<T, ToolError> {
    let cwd = cwd.to_path_buf();
    tokio::task::spawn_blocking(move || parse(&input, &cwd, api_provider))
        .await
        .map_err(|e| ToolError::execution_failed(format!("request parse failed: {e}")))?
}

/// Dispatch the `SessionBeforeFork` veto (serial seam). Depth 0 (the main
/// turn) uses the Global emit: the main executor keeps every dylib
/// `Library` alive through the turn (`drop_pending` fires only at the
/// op-loop top), so dylib fork vetoes keep working there. Depth ≥ 1
/// executes inside a child that may be a detached background session
/// outliving a reload's two-phase `Library` drop — dispatch at the
/// child's agent-type scope instead, whose origin filter skips dylib
/// handlers (§F5d; the same rule as the child turn's own scoped
/// dispatch). Global script/compiled-in handlers receive
/// the scoped dispatch either way, so mod fork vetoes hold at every
/// depth.
async fn emit_fork_veto(
    runner: &codesmith_extensions::ExtensionRunner,
    spawn_depth: u32,
    child_agent_type: &str,
) -> codesmith_extensions::EmitOutcome {
    if spawn_depth == 0 {
        runner
            .emit(codesmith_agent::extension::ExtensionEvent::SessionBeforeFork)
            .await
    } else {
        runner
            .emit_scoped(
                codesmith_agent::extension::Scope::AgentType(child_agent_type.to_string()),
                codesmith_agent::extension::ExtensionEvent::SessionBeforeFork,
            )
            .await
    }
}

/// The runner a fork veto is emitted through: the one the registry builder
/// attached to the tool, else the one riding the runtime — so a spawn tool
/// built without a builder (`tool_agent`, a teammate prompt) is vetoed on
/// every path, as the seam documents.
fn fork_veto_runner<'a>(
    attached: Option<&'a Arc<codesmith_extensions::ExtensionRunner>>,
    runtime: &'a SubAgentRuntime,
) -> Option<&'a Arc<codesmith_extensions::ExtensionRunner>> {
    attached.or(runtime.extension_runner.as_ref())
}

/// Run a sub-agent synchronously (foreground) or asynchronously (background).
///
/// Sync mode: the parent turn blocks until the child finishes and returns
/// the result inline as a `ToolResult`. This is the Claude Code `Agent` tool
/// pattern — tight feedback loop for the model.
///
/// Background mode: delegates to `AgentSpawnTool` and returns an agent_id
/// immediately, same as `agent_spawn`.
pub struct SubagentRunTool {
    manager: SharedSubAgentManager,
    runtime: SubAgentRuntime,
    /// `SessionBeforeFork` emit (fork veto) — see [`AgentOpenTool`].
    extension_runner: Option<std::sync::Arc<codesmith_extensions::ExtensionRunner>>,
}

impl SubagentRunTool {
    #[must_use]
    pub fn new(manager: SharedSubAgentManager, runtime: SubAgentRuntime) -> Self {
        Self {
            manager,
            runtime,
            extension_runner: None,
        }
    }

    /// Attach the extension runner (`SessionBeforeFork` emit).
    #[must_use]
    pub fn with_extension_runner(
        mut self,
        runner: std::sync::Arc<codesmith_extensions::ExtensionRunner>,
    ) -> Self {
        self.extension_runner = Some(runner);
        self
    }

    /// Validate cwd: must canonicalize inside the parent workspace, or inside a
    /// directory the user trusted with `/trust add <path>` (same rule as
    /// `agent_open`'s own check).
    fn validate_cwd(
        requested_cwd: &PathBuf,
        parent_workspace: &Path,
        context: &ToolContext,
    ) -> Result<PathBuf, ToolError> {
        let resolved = if requested_cwd.is_absolute() {
            requested_cwd.clone()
        } else {
            parent_workspace.join(requested_cwd)
        };
        let canonical = resolved.canonicalize().map_err(|e| {
            ToolError::invalid_input(format!(
                "Invalid cwd '{}': {e} (path may not exist yet — create the worktree first)",
                requested_cwd.display()
            ))
        })?;
        let workspace_canonical = parent_workspace
            .canonicalize()
            .unwrap_or_else(|_| parent_workspace.to_path_buf());
        // Only the canonical path goes to the trust check: as text,
        // `<trusted>/../../.ssh` starts with the trusted root.
        if !canonical.starts_with(&workspace_canonical)
            && !context.is_trusted_external_path(&canonical)
        {
            return Err(ToolError::invalid_input(format!(
                "cwd must be inside the parent workspace or a trusted external path: {} is not \
                 under {}. Run `/trust add {}` to allow it.",
                canonical.display(),
                workspace_canonical.display(),
                canonical.display()
            )));
        }
        Ok(canonical)
    }

    /// Run a sub-agent synchronously to completion, blocking the parent turn
    /// until the child finishes, is cancelled, or hits an error. Returns the
    /// final result inline as a `ToolResult`.
    async fn execute_sync(
        &self,
        request: AgentRunRequest,
        context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let validated_cwd = if let Some(ref requested_cwd) = request.cwd {
            Some(Self::validate_cwd(
                requested_cwd,
                &self.runtime.context.workspace,
                context,
            )?)
        } else {
            None
        };

        // Build child runtime with linked cancellation (parent cancel → child cancel)
        let mut child_runtime = self.runtime.child_runtime();
        if let Some(max_depth) = request.max_depth {
            child_runtime.max_spawn_depth = child_runtime.spawn_depth.saturating_add(max_depth);
        }
        if let Some(cwd) = validated_cwd {
            child_runtime.context.workspace = cwd;
            child_runtime.context.cwd = child_runtime.context.workspace.clone();
        }
        let resolved_agent_memory = if let Some(memory_request) = request.memory.clone() {
            Some(resolve_agent_memory_for_spawn(
                &child_runtime.context.workspace,
                request.agent_type.as_str(),
                memory_request,
            )?)
        } else {
            None
        };
        if let Some(memory) = resolved_agent_memory.as_ref() {
            child_runtime.context.agent_memory_dir = Some(memory.dir.clone());
            child_runtime.context.agent_memory_agent_type = Some(memory.agent_type.clone());
            child_runtime.context.agent_memory_scope = Some(memory.scope.as_str().to_string());
        }

        // Fork guard: no forks inside forks
        if request.fork_context && self.runtime.spawn_depth > 0 {
            return Err(ToolError::execution_failed(
                "Cannot fork inside a forked agent. Set fork_context=false or use run_in_background=true.",
            ));
        }

        // Resolve model
        let configured_model = match request.model.clone() {
            Some(model) => Some(model),
            None => configured_model_for_role_or_type(
                &self.runtime,
                request.assignment.role.as_deref(),
                &request.agent_type,
            )?,
        };
        let route = resolve_subagent_assignment_route(
            &self.runtime,
            configured_model,
            &request.prompt,
            &request.agent_type,
        )
        .await;
        child_runtime.model = route.model.clone();
        child_runtime.reasoning_effort = route.reasoning_effort.clone();
        child_runtime.reasoning_effort_auto = false;

        // Empty input channel — sync agents don't accept follow-up inputs
        let (_input_tx, input_rx) = mpsc::channel(CHILD_INPUT_CAPACITY);

        let agent_id = format!("agent_run_{}", &Uuid::new_v4().to_string()[..8]);
        let started_at = Instant::now();

        // Run the child's turn directly, blocking until completion
        let result = run_subagent(
            &child_runtime,
            agent_id.clone(),
            request.agent_type.clone(),
            ChildSessionMode::OneShot,
            request.prompt.clone(),
            request.assignment.clone(),
            request.allowed_tools.clone(),
            request.fork_context,
            resolved_agent_memory,
            started_at,
            DEFAULT_MAX_STEPS,
            input_rx,
        )
        .await
        .map_err(|e| ToolError::execution_failed(format!("Sub-agent failed: {e}")))?;

        // The inline result advertises `agent_eval` as the recovery path, so
        // the manager must be able to resolve this foreground child — it does
        // not register at spawn the way background children do.
        {
            let mut manager = self.manager.write().await;
            manager.record_finished_result(&result);
        }

        let InlineReport {
            text,
            report_available,
            report_source,
            transcript_handle,
        } = inline_subagent_report(&result, &self.runtime).await;
        let metadata =
            inline_report_metadata(&result, report_available, report_source, &transcript_handle);
        let truncated = truncate_inline_report(text, &result.agent_id);

        let mut tool_result = ToolResult::success(truncated);
        tool_result.metadata = Some(metadata);
        Ok(tool_result)
    }

    /// Background execution — delegates to existing AgentSpawnTool.
    async fn execute_background(
        &self,
        request: AgentRunRequest,
        context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let spawn_input = json!({
            "prompt": request.prompt,
            "type": request.agent_type.as_str(),
            "fork_context": request.fork_context,
            "allowed_tools": request.allowed_tools,
            "model": request.model,
            "cwd": request.cwd.map(|p| p.display().to_string()),
            "max_depth": request.max_depth,
            // Only a real role alias: for a custom-agent definition the
            // assignment role is the definition's name, which the spawn
            // tool's own parser rejects ("Invalid role alias") — it reads
            // the definition itself from `type`.
            "role": request
                .assignment
                .role
                .filter(|role| normalize_role_alias(role).is_some()),
            "memory": request.memory,
        });
        let mut spawn_tool = AgentSpawnTool::new(self.manager.clone(), self.runtime.clone());
        if let Some(runner) = self.extension_runner.clone() {
            spawn_tool = spawn_tool.with_extension_runner(runner);
        }
        spawn_tool.execute(spawn_input, context).await
    }
}

/// One foreground `agent_run` report plus the provenance its tool-result
/// metadata advertises.
struct InlineReport {
    text: String,
    /// The child's own final assistant text was recorded.
    report_available: bool,
    /// `child_final_text` | `recovered_last_assistant_text` |
    /// `recovered_last_tool_result` | `none`.
    report_source: &'static str,
    /// Compact `handle_read` reference for the stored child transcript.
    transcript_handle: Option<String>,
}

fn subagent_status_line(result: &SubAgentResult) -> String {
    format!(
        "Sub-agent finished (status: {}, steps: {}, duration: {}ms)",
        subagent_status_name(&result.status),
        result.steps_taken,
        result.duration_ms,
    )
}

/// A child transcript recovered from the handle store.
struct StoredChildTranscript {
    messages: Vec<Message>,
    /// Where the child's own messages start (the forked prefix ends here).
    messages_start: usize,
}

/// Outcome of looking up the transcript `insert_subagent_full_transcript_handle`
/// parked under `agent:<id>/full_transcript`. The caller must distinguish a
/// missing transcript from an unreadable one: only the former lets it claim
/// the child "ended without a text answer".
enum TranscriptRead {
    Missing,
    Unreadable,
    Loaded(StoredChildTranscript),
}

async fn load_child_transcript(runtime: &SubAgentRuntime, agent_id: &str) -> TranscriptRead {
    let lookup = VarHandle {
        kind: "var_handle".to_string(),
        session_id: format!("agent:{agent_id}"),
        name: "full_transcript".to_string(),
        type_name: String::new(),
        length: 0,
        repr_preview: String::new(),
        sha256: String::new(),
    };
    let record = {
        let store = runtime.context.runtime.handle_store.lock().await;
        store.get(&lookup)
    };
    let Some(record) = record else {
        return TranscriptRead::Missing;
    };
    let HandleValue::Json(payload) = record.value else {
        return TranscriptRead::Unreadable;
    };
    let Some(messages) = payload.get("messages") else {
        return TranscriptRead::Unreadable;
    };
    let Ok(messages) = serde_json::from_value::<Vec<Message>>(messages.clone()) else {
        return TranscriptRead::Unreadable;
    };
    let messages_start = payload
        .get("messages_start")
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(0)
        .min(messages.len());
    TranscriptRead::Loaded(StoredChildTranscript {
        messages,
        messages_start,
    })
}

struct RecoveredChildText {
    text: String,
    source: &'static str,
}

/// The last text the child itself produced: its last non-empty assistant
/// text, else its last tool result. Messages before `messages_start` are the
/// forked parent prefix and are ignored.
fn recover_child_text(transcript: &StoredChildTranscript) -> Option<RecoveredChildText> {
    let child_messages = &transcript.messages[transcript.messages_start..];
    for message in child_messages
        .iter()
        .rev()
        .filter(|m| m.role == "assistant")
    {
        for block in message.content.iter().rev() {
            if let ContentBlock::Text { text, .. } = block
                && !text.trim().is_empty()
            {
                return Some(RecoveredChildText {
                    text: text.clone(),
                    source: "recovered_last_assistant_text",
                });
            }
        }
    }
    for message in child_messages.iter().rev() {
        for block in message.content.iter().rev() {
            if let ContentBlock::ToolResult {
                content,
                content_blocks,
                ..
            } = block
            {
                let text = tool_result_block_text(content, content_blocks);
                if !text.trim().is_empty() {
                    return Some(RecoveredChildText {
                        text,
                        source: "recovered_last_tool_result",
                    });
                }
            }
        }
    }
    None
}

/// Tool results sometimes carry their payload in `content_blocks` with
/// `content` only a short fallback (see the transcript rebuild in
/// `session.rs`); recover whichever holds the text.
fn tool_result_block_text(content: &str, content_blocks: &Option<Vec<Value>>) -> String {
    if !content.trim().is_empty() {
        return content.to_string();
    }
    content_blocks
        .iter()
        .flatten()
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

fn transcript_handle_for(agent_id: &str) -> String {
    format!("agent:{agent_id}/full_transcript")
}

async fn inline_subagent_report(
    result: &SubAgentResult,
    runtime: &SubAgentRuntime,
) -> InlineReport {
    // The normal path already has the report: name the transcript handle
    // without deserializing the child transcript just to confirm it exists.
    if let Some(text) = result.result.clone() {
        return InlineReport {
            text,
            report_available: true,
            report_source: "child_final_text",
            transcript_handle: Some(transcript_handle_for(&result.agent_id)),
        };
    }

    let transcript = load_child_transcript(runtime, &result.agent_id).await;
    let transcript_handle = match &transcript {
        TranscriptRead::Loaded(_) => Some(transcript_handle_for(&result.agent_id)),
        TranscriptRead::Missing | TranscriptRead::Unreadable => None,
    };

    let agent_id = result.agent_id.as_str();
    let pointer = transcript_handle.as_deref().map_or_else(
        || format!("agent_eval with id '{agent_id}'"),
        |handle| format!("agent_eval with id '{agent_id}' (or handle_read with handle '{handle}')"),
    );
    let status_line = subagent_status_line(result);

    if let TranscriptRead::Loaded(stored) = &transcript
        && let Some(recovered) = recover_child_text(stored)
    {
        let reason = if recovered.source == "recovered_last_assistant_text" {
            "No final answer was recorded; recovered the child's last assistant text from its transcript."
        } else {
            "No final report text was captured; recovered the child's last tool result from its transcript."
        };
        return InlineReport {
            text: format!(
                "{status_line}\nagent_id: {agent_id}\n{reason} Full transcript: {pointer}.\n\n{}",
                recovered.text,
            ),
            report_available: false,
            report_source: recovered.source,
            transcript_handle,
        };
    }

    let missing_reason = if matches!(transcript, TranscriptRead::Unreadable) {
        "The child's stored transcript could not be read."
    } else {
        "No final report text was captured: the child ended without a text answer."
    };
    let transcript_note = if transcript_handle.is_some() {
        " The transcript keeps every message the child produced."
    } else {
        ""
    };
    InlineReport {
        text: format!(
            "{status_line}\nagent_id: {agent_id}\n\
             {missing_reason} Recover its work with {pointer}.{transcript_note}"
        ),
        report_available: false,
        report_source: "none",
        transcript_handle,
    }
}

/// A short line the tool-result context compactor lifts into its
/// "Summary:" slot (`tool_result_metadata_summary`). It keeps the id and
/// handle visible when the body is compacted for the parent context.
fn inline_report_summary(
    result: &SubAgentResult,
    report_available: bool,
    transcript_handle: &Option<String>,
) -> String {
    let pointer = transcript_handle.as_deref().map_or_else(
        || format!("agent_eval id '{}'", result.agent_id),
        |handle| {
            format!(
                "agent_eval id '{}' or handle_read '{}'",
                result.agent_id, handle
            )
        },
    );
    if report_available {
        format!(
            "Sub-agent {} final report follows ({} steps); full transcript: {pointer}.",
            result.agent_type.as_str(),
            result.steps_taken,
        )
    } else {
        format!(
            "No final report text from sub-agent {} ({} steps); recover via {pointer}.",
            result.agent_type.as_str(),
            result.steps_taken,
        )
    }
}

/// Tool-result metadata for a foreground child. Kept separate from
/// `execute_sync` so the provenance fields can be asserted without a model.
fn inline_report_metadata(
    result: &SubAgentResult,
    report_available: bool,
    report_source: &'static str,
    transcript_handle: &Option<String>,
) -> Value {
    json!({
        "agent_id": result.agent_id,
        "agent_type": result.agent_type.as_str(),
        "status": subagent_status_name(&result.status),
        "context_mode": result.context_mode,
        "fork_context": result.fork_context,
        "model": result.model,
        "steps_taken": result.steps_taken,
        "duration_ms": result.duration_ms,
        "terminal": true,
        "report_available": report_available,
        "report_source": report_source,
        "transcript_handle": transcript_handle,
        // Lifted into the compacted context whenever the body exceeds the
        // tool-result limit: keeps the id/handle after compaction.
        "summary": inline_report_summary(result, report_available, transcript_handle),
    })
}

/// Bound the inline report so one child cannot flood the parent context.
/// The truncation notice names the agent id, which is the recovery pointer
/// the model needs after the body is cut.
fn truncate_inline_report(text: String, agent_id: &str) -> String {
    const MAX_RESULT_CHARS: usize = 50_000;
    let total_chars = text.chars().count();
    if total_chars <= MAX_RESULT_CHARS {
        return text;
    }
    // The index of the first char past the limit is a UTF-8 boundary by
    // construction, so the slice cannot split a multi-byte character.
    let cut = text
        .char_indices()
        .nth(MAX_RESULT_CHARS)
        .map_or(text.len(), |(index, _)| index);
    format!(
        "{}\n\n[Result truncated: {} chars → {} chars. Use agent_eval with id '{}' for full transcript.]",
        &text[..cut],
        total_chars,
        MAX_RESULT_CHARS,
        agent_id,
    )
}

#[async_trait]
impl ToolSpec for SubagentRunTool {
    fn name(&self) -> &'static str {
        "agent_run"
    }

    fn description(&self) -> &'static str {
        concat!(
            "Run a sub-agent and wait for its result inline (foreground), or spawn it in the background. ",
            "Foreground mode (run_in_background=false, default): the parent turn blocks until the child finishes, and the final result is returned directly in the tool output. ",
            "Use this for tight feedback loops — simple exploration, verification, quick lookups, or focused one-shot tasks where you need the answer now. ",
            "Foreground calls issued in ONE message run concurrently, so three independent lookups in one turn cost about one lookup's wall-clock — batch them instead of asking one per turn.\n\n",
            "Background mode (run_in_background=true): equivalent to agent_spawn — returns an agent_id immediately; follow up with agent_eval to retrieve results later.\n\n",
            "Context control: fork_context=false (default) gives the child an independent fresh context; ",
            "fork_context=true inherits the parent's system prompt and conversation prefix for DeepSeek prefix-cache reuse. ",
            "Fork is blocked inside a forked agent (spawn_depth > 0).\n\n",
            "Sub-agent results are self-reports. Re-verify claimed side effects (file edits, commands, network writes, tests, git operations) before reporting them as facts."
        )
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "prompt": {
                    "type": "string",
                    "description": "Task for the sub-agent"
                },
                "description": {
                    "type": "string",
                    "description": "Short 3-5 word task summary (alias for prompt context)"
                },
                "message": {
                    "type": "string",
                    "description": "Alias for prompt"
                },
                "objective": {
                    "type": "string",
                    "description": "Alias for prompt"
                },
                "items": {
                    "type": "array",
                    "description": "Structured input items (text, mention, skill, local_image, image)",
                    "items": { "type": "object" }
                },
                "subagent_type": {
                    "type": "string",
                    "description": "Sub-agent type: general, explore, plan, review, implementer, verifier, custom"
                },
                "type": {
                    "type": "string",
                    "description": "Alias for subagent_type"
                },
                "agent_type": {
                    "type": "string",
                    "description": "Alias for subagent_type"
                },
                "role": {
                    "type": "string",
                    "description": "Role alias: worker, explorer, awaiter, default"
                },
                "model": {
                    "type": "string",
                    "description": "Optional model id override — one the current provider serves"
                },
                "fork_context": {
                    "type": "boolean",
                    "default": false,
                    "description": "Inherit parent context for cache optimization. Blocked inside a forked agent."
                },
                "run_in_background": {
                    "type": "boolean",
                    "default": false,
                    "description": "true = background spawn (returns agent_id), false = foreground (returns result inline)"
                },
                "allowed_tools": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Explicit tool allowlist (required for custom type)"
                },
                "max_depth": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 3,
                    "description": "Recursive child-agent budget"
                },
                "cwd": {
                    "type": "string",
                    "description": "Optional working directory inside parent workspace"
                },
                "memory": {
                    "description": "Optional scoped persistent Agent Memory. Use a string scope ('user', 'project', 'local') or an object like {\"scope\": \"project\", \"snapshot\": \"initialize\"}.",
                    "oneOf": [
                        { "type": "string", "enum": ["user", "project", "local"] },
                        {
                            "type": "object",
                            "properties": {
                                "scope": { "type": "string", "enum": ["user", "project", "local"] },
                                "snapshot": { "type": "string", "enum": ["none", "initialize", "prompt-update"] }
                            }
                        }
                    ]
                }
            },
            "required": ["prompt"]
        })
    }

    /// Fan-out is the point of this family: several spawn calls in one
    /// assistant message run at once instead of queueing behind one another.
    /// A child is independent by construction — its own session, its own tool
    /// context — so it needs no target paths; and it inherits the parent's
    /// approval posture, so a non-auto parent's child still runs
    /// `permission_mode: "ask"` for its own reads and writes. Opening or
    /// closing a child is session management, not a workspace write.
    fn supports_parallel(&self) -> bool {
        true
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![
            ToolCapability::ExecutesCode,
            // Session management, not a workspace write: the child's own
            // registry is what plan mode narrows.
            ToolCapability::AllowedInPlanMode,
        ]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let request = parse_off_thread(
            input,
            &self.runtime.context.cwd,
            self.runtime.api_provider,
            parse_run_request_with_workspace,
        )
        .await?;

        if self.runtime.would_exceed_depth() {
            return Err(ToolError::execution_failed(format!(
                "Sub-agent depth limit reached (current depth {}, max {}). \
                 Increase via [runtime] max_spawn_depth in config.toml.",
                self.runtime.spawn_depth, self.runtime.max_spawn_depth
            )));
        }

        // A background run delegates to `AgentSpawnTool`, which emits the
        // `SessionBeforeFork` veto itself: dispatch it before this emit, or
        // one fork runs the handler twice (a handler that budgets forks
        // counted two).
        if request.run_in_background {
            return self.execute_background(request, context).await;
        }

        // `SessionBeforeFork` — serial (veto) seam before the child forks
        // session state (same idiom as `SessionBeforeCompact`): `Cancel`
        // aborts the spawn with a model-visible error; everything else
        // proceeds. The runner rides the sub-agent runtime, so this fires
        // at every generation — grandchildren forks are vetoable too.
        if let Some(runner) = fork_veto_runner(self.extension_runner.as_ref(), &self.runtime) {
            let out = emit_fork_veto(
                runner,
                self.runtime.spawn_depth,
                request.agent_type.as_str(),
            )
            .await;
            if matches!(
                out.outcome,
                codesmith_agent::extension::HandlerOutcome::Cancel { .. }
            ) {
                return Err(ToolError::execution_failed(
                    "sub-agent fork vetoed by an extension (session-before-fork)",
                ));
            }
        }

        self.execute_sync(request, context).await
    }
}

/// Evaluate/fetch a child session boundary for the v0.8.33 sub-agent API.
#[allow(dead_code)] // Registered by the adjacent v0.8.33 registry surface update.
pub struct AgentEvalTool {
    manager: SharedSubAgentManager,
    /// Coordinator ticket store, when the tool sits on a coordinator
    /// surface: a delivered follow-up message is recorded as the target
    /// ticket's input (and resolves an open attention question). `None` on
    /// worker registries and tests.
    ticket_store: Option<crate::coordinator::SharedTicketStore>,
}

impl AgentEvalTool {
    #[allow(dead_code)] // Registered by the adjacent v0.8.33 registry surface update.
    #[must_use]
    pub fn new(manager: SharedSubAgentManager) -> Self {
        Self {
            manager,
            ticket_store: None,
        }
    }

    /// Record delivered follow-ups against coordinator tickets.
    #[must_use]
    pub fn with_ticket_store(
        mut self,
        store: Option<crate::coordinator::SharedTicketStore>,
    ) -> Self {
        self.ticket_store = store;
        self
    }
}

#[async_trait]
impl ToolSpec for AgentEvalTool {
    fn name(&self) -> &'static str {
        "agent_eval"
    }

    fn description(&self) -> &'static str {
        "Fetch or wait on a child sub-agent session. Optionally deliver a message/items to a running session, then return the latest session projection. With block=true (default), waits for the session to reach a terminal boundary; block=false is a non-blocking status fetch. Terminal projections expose a handle_read-compatible transcript_handle for the full child transcript."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Session name returned by agent_open"
                },
                "agent_id": {
                    "type": "string",
                    "description": "Generated agent id returned by agent_open"
                },
                "id": {
                    "type": "string",
                    "description": "Alias for agent_id"
                },
                "message": {
                    "type": "string",
                    "description": "Optional message to deliver before evaluating the session"
                },
                "input": {
                    "type": "string",
                    "description": "Alias for message"
                },
                "items": {
                    "type": "array",
                    "description": "Structured input items (text, mention, skill, local_image, image)",
                    "items": { "type": "object" }
                },
                "interrupt": {
                    "type": "boolean",
                    "description": "Accepted for compatibility; every input is delivered in order at the agent's next step"
                },
                "block": {
                    "type": "boolean",
                    "description": "Wait for a terminal boundary before returning (default true)"
                },
                "timeout_ms": {
                    "type": "integer",
                    "description": "Max wait time in milliseconds (default: 30000, clamped to 1000-3600000)"
                }
            }
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly]
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let agent_ref = input
            .get("name")
            .or_else(|| input.get("agent_id"))
            .or_else(|| input.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| ToolError::missing_field("name"))?;
        let message = parse_optional_text_or_items(&input, &["message", "input"], "items")?;
        // Validated for compatibility; every input is delivered in order.
        optional_bool(&input, "interrupt", false)?;
        let block = optional_bool(&input, "block", true)?;
        let timeout_ms = optional_u64(&input, "timeout_ms", DEFAULT_RESULT_TIMEOUT_MS)?
            .clamp(1000, MAX_RESULT_TIMEOUT_MS);

        let agent_id = {
            let manager = self.manager.read().await;
            manager
                .resolve_agent_ref(agent_ref)
                .map_err(|e| ToolError::execution_failed(e.to_string()))?
        };

        // Track whether a supplied follow-up message actually reached the
        // child. A completed/failed/cancelled session cannot accept input, but
        // that must NOT abort the whole call: the parent still needs the
        // session projection (and its `transcript_handle`) to retrieve the
        // child's full output. Hard-failing here was #1738 — "agent_eval on a
        // completed session returns 'not running', no way to recover the full
        // child output".
        let mut message_delivery: Option<Value> = None;
        if let Some(message) = message {
            let terminal = {
                let manager = self.manager.read().await;
                manager
                    .get_result(&agent_id)
                    .map(|snap| snap.status != SubAgentStatus::Running)
                    .unwrap_or(false)
            };
            if terminal {
                message_delivery = Some(json!({
                    "delivered": false,
                    "reason": "session already terminated; follow-up not delivered",
                    "recover_full_output": "read the returned transcript_handle with handle_read"
                }));
            } else {
                let mut manager = self.manager.write().await;
                manager
                    .send_input(&agent_id, message.clone())
                    .map_err(|e| ToolError::execution_failed(e.to_string()))?;
                message_delivery = Some(json!({ "delivered": true }));
                // Router/Worker: a follow-up routed to a ticketed worker is
                // the ticket's input (and delivers the attention answer).
                if let Some(store) = &self.ticket_store {
                    let mut store = store.lock().unwrap_or_else(|p| p.into_inner());
                    store.add_input(&agent_id, &message);
                }
            }
        }

        let (snapshot, timed_out) = if block {
            wait_for_result(&self.manager, &agent_id, Duration::from_millis(timeout_ms)).await?
        } else {
            let manager = self.manager.read().await;
            (
                manager
                    .get_result(&agent_id)
                    .map_err(|e| ToolError::execution_failed(e.to_string()))?,
                false,
            )
        };

        let projection = subagent_session_projection(snapshot, timed_out, context).await;
        let mut result = ToolResult::json(&projection)
            .map_err(|e| ToolError::execution_failed(e.to_string()))?;
        result.metadata = Some(json!({
            "status": if timed_out { "TimedOut".to_string() } else { projection.status.clone() },
            "timed_out": timed_out,
            "terminal": projection.terminal,
            "context_mode": projection.context_mode,
            "timeout_ms": timeout_ms,
            "message_delivery": message_delivery
        }));
        Ok(result)
    }
}

/// Tool to fetch a sub-agent's result.
#[allow(dead_code)] // Legacy surface superseded by agent_eval.
pub struct AgentResultTool {
    manager: SharedSubAgentManager,
}

impl AgentResultTool {
    /// Create a new result tool.
    #[allow(dead_code)] // Legacy surface superseded by agent_eval.
    #[must_use]
    pub fn new(manager: SharedSubAgentManager) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl ToolSpec for AgentResultTool {
    fn name(&self) -> &'static str {
        "agent_result"
    }

    fn description(&self) -> &'static str {
        "Get the latest status or final result for a sub-agent. Set `block: true` to wait until the \
         agent reaches a terminal state (respects `timeout_ms`)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "agent_id": {
                    "type": "string",
                    "description": "ID returned by agent_spawn"
                },
                "id": {
                    "type": "string",
                    "description": "Alias for agent_id"
                },
                "block": {
                    "type": "boolean",
                    "description": "Wait for completion (default: false)"
                },
                "timeout_ms": {
                    "type": "integer",
                    "description": "Max wait time in milliseconds (default: 30000, clamped to 1000-3600000)"
                }
            }
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly]
    }

    async fn execute(&self, input: Value, _context: &ToolContext) -> Result<ToolResult, ToolError> {
        let agent_id = input
            .get("agent_id")
            .or_else(|| input.get("id"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::missing_field("agent_id"))?;
        let block = optional_bool(&input, "block", false)?;
        let timeout_ms = optional_u64(&input, "timeout_ms", DEFAULT_RESULT_TIMEOUT_MS)?
            .clamp(1000, MAX_RESULT_TIMEOUT_MS);

        let (result, timed_out) = if block {
            wait_for_result(&self.manager, agent_id, Duration::from_millis(timeout_ms)).await?
        } else {
            let manager = self.manager.read().await;
            (
                manager
                    .get_result(agent_id)
                    .map_err(|e| ToolError::execution_failed(e.to_string()))?,
                false,
            )
        };

        let mut tool_result =
            ToolResult::json(&result).map_err(|e| ToolError::execution_failed(e.to_string()))?;
        if timed_out {
            tool_result.metadata = Some(json!({
                "status": "TimedOut",
                "timed_out": true,
                "timeout_ms": timeout_ms
            }));
        } else if result.status == SubAgentStatus::Running {
            tool_result.metadata = Some(json!({ "status": "Running" }));
        }
        Ok(tool_result)
    }
}

/// Tool to cancel a sub-agent.
#[allow(dead_code)] // Legacy surface superseded by agent_close.
pub struct AgentCancelTool {
    manager: SharedSubAgentManager,
}

impl AgentCancelTool {
    /// Create a new cancel tool.
    #[allow(dead_code)] // Legacy surface superseded by agent_close.
    #[must_use]
    pub fn new(manager: SharedSubAgentManager) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl ToolSpec for AgentCancelTool {
    fn name(&self) -> &'static str {
        "agent_cancel"
    }

    fn description(&self) -> &'static str {
        "Cancel a running sub-agent. Returns the final snapshot with the cancelled status."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "agent_id": {
                    "type": "string",
                    "description": "ID returned by agent_spawn"
                }
            },
            "required": ["agent_id"]
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![
            ToolCapability::ExecutesCode,
            ToolCapability::RequiresApproval,
            // Session management, not a workspace write: the child's own
            // registry is what plan mode narrows.
            ToolCapability::AllowedInPlanMode,
        ]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Required
    }

    async fn execute(&self, input: Value, _context: &ToolContext) -> Result<ToolResult, ToolError> {
        let agent_id = required_str(&input, "agent_id")?;
        let mut manager = self.manager.write().await;
        let result = manager
            .cancel(agent_id)
            .map_err(|e| ToolError::execution_failed(format!("Failed to cancel sub-agent: {e}")))?;

        ToolResult::json(&result).map_err(|e| ToolError::execution_failed(e.to_string()))
    }
}

/// Tool to list all sub-agents.
#[allow(dead_code)] // Legacy surface superseded by named agent_open/eval/close sessions.
pub struct AgentListTool {
    manager: SharedSubAgentManager,
}

/// Tool to close a running sub-agent (alias for cancel).
pub struct AgentCloseTool {
    manager: SharedSubAgentManager,
    /// Coordinator ticket store, when the tool sits on a coordinator
    /// surface: closing a ticketed worker ends its ticket (stopped). A
    /// cancelled worker never reaches the completion epilogue, so this is
    /// the auto-end path for cancellations.
    ticket_store: Option<crate::coordinator::SharedTicketStore>,
}

impl AgentCloseTool {
    /// Create a new close tool.
    #[must_use]
    pub fn new(manager: SharedSubAgentManager) -> Self {
        Self {
            manager,
            ticket_store: None,
        }
    }

    /// End tickets for closed coordinator workers.
    #[must_use]
    pub fn with_ticket_store(
        mut self,
        store: Option<crate::coordinator::SharedTicketStore>,
    ) -> Self {
        self.ticket_store = store;
        self
    }
}

#[async_trait]
impl ToolSpec for AgentCloseTool {
    fn name(&self) -> &'static str {
        "agent_close"
    }

    fn description(&self) -> &'static str {
        "Close a child sub-agent session by cancelling it if still running. Returns the final session projection with transcript_handle metadata."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "description": "Agent id returned by agent_open"
                },
                "name": {
                    "type": "string",
                    "description": "Session name returned by agent_open"
                },
                "agent_id": {
                    "type": "string",
                    "description": "Alias for id"
                }
            }
        })
    }

    /// Fan-out is the point of this family: several spawn calls in one
    /// assistant message run at once instead of queueing behind one another.
    /// A child is independent by construction — its own session, its own tool
    /// context — so it needs no target paths; and it inherits the parent's
    /// approval posture, so a non-auto parent's child still runs
    /// `permission_mode: "ask"` for its own reads and writes. Opening or
    /// closing a child is session management, not a workspace write.
    fn supports_parallel(&self) -> bool {
        true
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![
            ToolCapability::ExecutesCode,
            // Session management, not a workspace write: the child's own
            // registry is what plan mode narrows.
            ToolCapability::AllowedInPlanMode,
        ]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let agent_id = input
            .get("name")
            .or_else(|| input.get("id"))
            .or_else(|| input.get("agent_id"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::missing_field("id"))?;
        let agent_id = {
            let manager = self.manager.read().await;
            manager
                .resolve_agent_ref(agent_id)
                .map_err(|e| ToolError::execution_failed(e.to_string()))?
        };
        let mut manager = self.manager.write().await;
        let result = manager
            .cancel(&agent_id)
            .map_err(|e| ToolError::execution_failed(format!("Failed to close sub-agent: {e}")))?;
        // Router/Worker: a cancelled worker's mandate is withdrawn (the
        // completion epilogue never runs for cancellations).
        if let Some(store) = &self.ticket_store {
            let mut store = store.lock().unwrap_or_else(|p| p.into_inner());
            store.end(
                &agent_id,
                crate::coordinator::tickets::TicketOutcome::Stopped,
                "cancel",
            );
        }
        let projection = subagent_session_projection(result, false, context).await;
        ToolResult::json(&projection).map_err(|e| ToolError::execution_failed(e.to_string()))
    }
}

/// Tool to resume an existing sub-agent.
#[allow(dead_code)] // Legacy surface superseded by agent_open/eval.
pub struct AgentResumeTool {
    manager: SharedSubAgentManager,
    runtime: SubAgentRuntime,
}

impl AgentResumeTool {
    /// Create a new resume tool.
    #[allow(dead_code)] // Legacy surface superseded by agent_open/eval.
    #[must_use]
    pub fn new(manager: SharedSubAgentManager, runtime: SubAgentRuntime) -> Self {
        Self { manager, runtime }
    }
}

#[async_trait]
impl ToolSpec for AgentResumeTool {
    fn name(&self) -> &'static str {
        "resume_agent"
    }

    fn description(&self) -> &'static str {
        "Resume a previously closed or completed sub-agent by restarting its assignment."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "description": "Agent id to resume"
                },
                "agent_id": {
                    "type": "string",
                    "description": "Alias for id"
                }
            }
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![
            ToolCapability::ExecutesCode,
            ToolCapability::RequiresApproval,
            // Session management, not a workspace write: the child's own
            // registry is what plan mode narrows.
            ToolCapability::AllowedInPlanMode,
        ]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Required
    }

    async fn execute(&self, input: Value, _context: &ToolContext) -> Result<ToolResult, ToolError> {
        let agent_id = input
            .get("id")
            .or_else(|| input.get("agent_id"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::missing_field("id"))?;
        let mut manager = self.manager.write().await;
        let result = manager
            .resume(Arc::clone(&self.manager), self.runtime.clone(), agent_id)
            .map_err(|e| ToolError::execution_failed(format!("Failed to resume sub-agent: {e}")))?;
        ToolResult::json(&result).map_err(|e| ToolError::execution_failed(e.to_string()))
    }
}

impl AgentListTool {
    /// Create a new list tool.
    #[allow(dead_code)] // Legacy surface superseded by named agent_open/eval/close sessions.
    #[must_use]
    pub fn new(manager: SharedSubAgentManager) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl ToolSpec for AgentListTool {
    fn name(&self) -> &'static str {
        "agent_list"
    }

    fn description(&self) -> &'static str {
        "List sub-agents from the current session with their status, type, assignment, steps, \
         and duration. Pass `include_archived=true` to also see agents that were spawned in a \
         prior session (e.g. before the CLI restarted) and persisted on disk; those carry \
         `from_prior_session: true` in the result. Default is the current-session view because \
         prior-session agents almost never matter for the live turn."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "include_archived": {
                    "type": "boolean",
                    "description": "When true, include agents from prior sessions in the listing. Default false."
                }
            }
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly]
    }

    async fn execute(&self, input: Value, _context: &ToolContext) -> Result<ToolResult, ToolError> {
        let include_archived = input
            .get("include_archived")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut manager = self.manager.write().await;
        manager.cleanup(COMPLETED_AGENT_RETENTION);
        let results = manager.list_filtered(include_archived);
        ToolResult::json(&results).map_err(|e| ToolError::execution_failed(e.to_string()))
    }
}

/// Tool to send input to a running sub-agent.
#[allow(dead_code)] // Legacy surface superseded by agent_eval.
pub struct AgentSendInputTool {
    manager: SharedSubAgentManager,
    name: &'static str,
}

impl AgentSendInputTool {
    /// Create a new send-input tool.
    #[allow(dead_code)] // Legacy surface superseded by agent_eval.
    #[must_use]
    pub fn new(manager: SharedSubAgentManager, name: &'static str) -> Self {
        Self { manager, name }
    }
}

#[async_trait]
impl ToolSpec for AgentSendInputTool {
    fn name(&self) -> &'static str {
        self.name
    }

    fn description(&self) -> &'static str {
        "Send input to a running sub-agent. Returns the agent's current snapshot after delivery."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "agent_id": {
                    "type": "string",
                    "description": "ID returned by agent_spawn"
                },
                "id": {
                    "type": "string",
                    "description": "Alias for agent_id"
                },
                "message": {
                    "type": "string",
                    "description": "Message to deliver to the agent"
                },
                "input": {
                    "type": "string",
                    "description": "Alias for message"
                },
                "items": {
                    "type": "array",
                    "description": "Structured input items (text, mention, skill, local_image, image)",
                    "items": {
                        "type": "object"
                    }
                },
                "interrupt": {
                    "type": "boolean",
                    "description": "Accepted for compatibility; every input is delivered in order at the agent's next step"
                }
            }
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![]
    }

    async fn execute(&self, input: Value, _context: &ToolContext) -> Result<ToolResult, ToolError> {
        let agent_id = input
            .get("agent_id")
            .or_else(|| input.get("id"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::missing_field("agent_id"))?;
        let message = parse_text_or_items(&input, &["message", "input"], "items", "message")?;
        // Validated for compatibility; every input is delivered in order.
        optional_bool(&input, "interrupt", false)?;

        let mut manager = self.manager.write().await;
        manager
            .send_input(agent_id, message)
            .map_err(|e| ToolError::execution_failed(e.to_string()))?;
        let snapshot = manager
            .get_result(agent_id)
            .map_err(|e| ToolError::execution_failed(e.to_string()))?;

        let tool_result =
            ToolResult::json(&snapshot).map_err(|e| ToolError::execution_failed(e.to_string()))?;
        // Annotate the alias name "send_input" with a deprecation notice;
        // the canonical name "agent_send_input" passes through unchanged.
        if self.name == "send_input" {
            Ok(wrap_with_deprecation_notice(
                tool_result,
                "send_input",
                "agent_send_input",
            ))
        } else {
            Ok(tool_result)
        }
    }
}

/// Tool to update assignment metadata for a sub-agent.
#[allow(dead_code)] // Legacy surface superseded by agent_eval/open metadata.
pub struct AgentAssignTool {
    manager: SharedSubAgentManager,
    name: &'static str,
}

impl AgentAssignTool {
    /// Create a new assignment tool.
    #[allow(dead_code)] // Legacy surface superseded by agent_eval/open metadata.
    #[must_use]
    pub fn new(manager: SharedSubAgentManager, name: &'static str) -> Self {
        Self { manager, name }
    }
}

#[async_trait]
impl ToolSpec for AgentAssignTool {
    fn name(&self) -> &'static str {
        self.name
    }

    fn description(&self) -> &'static str {
        "Update a sub-agent's assignment (objective, role) and optionally deliver an immediate \
         coordinator note. The update reaches the agent at its next step. Returns the agent's \
         current snapshot."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "agent_id": {
                    "type": "string",
                    "description": "Agent id returned by agent_spawn"
                },
                "id": {
                    "type": "string",
                    "description": "Alias for agent_id"
                },
                "objective": {
                    "type": "string",
                    "description": "Updated assignment objective"
                },
                "role": {
                    "type": "string",
                    "description": "Updated role alias: worker, explorer, awaiter, default"
                },
                "agent_role": {
                    "type": "string",
                    "description": "Alias for role"
                },
                "message": {
                    "type": "string",
                    "description": "Optional coordinator note to send to the agent"
                },
                "input": {
                    "type": "string",
                    "description": "Alias for message"
                },
                "items": {
                    "type": "array",
                    "description": "Structured input items (text, mention, skill, local_image, image)",
                    "items": {
                        "type": "object"
                    }
                },
                "interrupt": {
                    "type": "boolean",
                    "description": "Accepted for compatibility; the update is delivered in order at the agent's next step"
                }
            }
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![]
    }

    async fn execute(&self, input: Value, _context: &ToolContext) -> Result<ToolResult, ToolError> {
        let request = parse_assign_request(&input)?;
        let mut manager = self.manager.write().await;
        let result = manager
            .assign(
                &request.agent_id,
                request.objective,
                request.role,
                request.message,
            )
            .map_err(|e| ToolError::execution_failed(format!("Failed to assign sub-agent: {e}")))?;

        ToolResult::json(&result).map_err(|e| ToolError::execution_failed(e.to_string()))
    }
}

/// Tool to wait for sub-agents to complete.
#[allow(dead_code)] // Legacy surface superseded by agent_eval.
pub struct AgentWaitTool {
    manager: SharedSubAgentManager,
    name: &'static str,
}

impl AgentWaitTool {
    /// Create a new wait tool.
    #[allow(dead_code)] // Legacy surface superseded by agent_eval.
    #[must_use]
    pub fn new(manager: SharedSubAgentManager, name: &'static str) -> Self {
        Self { manager, name }
    }
}

#[async_trait]
impl ToolSpec for AgentWaitTool {
    fn name(&self) -> &'static str {
        self.name
    }

    fn description(&self) -> &'static str {
        "Wait for one or more sub-agents to reach a terminal status. Use `wait_mode: \"all\"` to block \
         until every listed agent finishes, or `wait_mode: \"any\"` (default) to return as soon as \
         one finishes. When no ids are given, waits on all currently running sub-agents."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Agent IDs to wait on. When omitted, waits on all currently running sub-agents."
                },
                "agent_ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Alias for ids"
                },
                "agent_id": {
                    "type": "string",
                    "description": "Single agent ID"
                },
                "id": {
                    "type": "string",
                    "description": "Alias for agent_id"
                },
                "wait_mode": {
                    "type": "string",
                    "description": "Wait behavior: any (default) or all"
                },
                "timeout_ms": {
                    "type": "integer",
                    "description": "Max wait time in milliseconds (default: 30000, clamped to 10000-3600000)"
                }
            }
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly]
    }

    async fn execute(&self, input: Value, _context: &ToolContext) -> Result<ToolResult, ToolError> {
        let timeout_ms = optional_u64(&input, "timeout_ms", DEFAULT_RESULT_TIMEOUT_MS)?
            .clamp(MIN_WAIT_TIMEOUT_MS, MAX_RESULT_TIMEOUT_MS);
        let mut ids = parse_wait_ids(&input);
        if ids.is_empty() {
            let manager = self.manager.read().await;
            ids = manager
                .list()
                .into_iter()
                .filter(|snapshot| snapshot.status == SubAgentStatus::Running)
                .map(|snapshot| snapshot.agent_id)
                .collect();
        }
        let wait_mode = parse_wait_mode(&input)?;

        if ids.is_empty() {
            let empty: Vec<SubAgentResult> = Vec::new();
            let mut result =
                ToolResult::json(&empty).map_err(|e| ToolError::execution_failed(e.to_string()))?;
            result.metadata = Some(json!({
                "wait_mode": wait_mode.as_str(),
                "timed_out": false,
                "status": "Completed",
                "timeout_ms": timeout_ms,
                "waited_ids": [],
                "completed_ids": [],
                "running_ids": [],
                "status_by_id": {}
            }));
            return Ok(result);
        }

        let waited_ids = ids.clone();

        let (snapshots, timed_out) = wait_for_agents(
            &self.manager,
            &ids,
            wait_mode,
            Duration::from_millis(timeout_ms),
        )
        .await?;

        let all_done = snapshots
            .iter()
            .all(|snapshot| snapshot.status != SubAgentStatus::Running);
        let completed_ids = snapshots
            .iter()
            .filter(|snapshot| snapshot.status != SubAgentStatus::Running)
            .map(|snapshot| snapshot.agent_id.clone())
            .collect::<Vec<_>>();
        let running_ids = snapshots
            .iter()
            .filter(|snapshot| snapshot.status == SubAgentStatus::Running)
            .map(|snapshot| snapshot.agent_id.clone())
            .collect::<Vec<_>>();
        let status_by_id = snapshots
            .iter()
            .map(|snapshot| {
                (
                    snapshot.agent_id.clone(),
                    subagent_status_name(&snapshot.status).to_string(),
                )
            })
            .collect::<HashMap<_, _>>();

        let mut result =
            ToolResult::json(&snapshots).map_err(|e| ToolError::execution_failed(e.to_string()))?;
        result.metadata = Some(json!({
            "wait_mode": wait_mode.as_str(),
            "timed_out": timed_out,
            "status": if timed_out { "TimedOut" } else if all_done { "Completed" } else { "Partial" },
            "timeout_ms": timeout_ms,
            "waited_ids": waited_ids,
            "completed_ids": completed_ids,
            "running_ids": running_ids,
            "status_by_id": status_by_id
        }));
        Ok(result)
    }
}

/// Compatibility delegate tool. It routes through `agent_spawn`, but defaults
/// to `fork_context=true` because delegation is usually continuation work.
#[allow(dead_code)] // Legacy alias superseded by agent_open(fork_context=true).
pub struct DelegateToAgentTool {
    manager: SharedSubAgentManager,
    runtime: SubAgentRuntime,
    /// `SessionBeforeFork` emit (fork veto) — see [`AgentOpenTool`].
    extension_runner: Option<std::sync::Arc<codesmith_extensions::ExtensionRunner>>,
}

impl DelegateToAgentTool {
    /// Create a new delegation tool.
    #[allow(dead_code)] // Legacy alias superseded by agent_open(fork_context=true).
    #[must_use]
    pub fn new(manager: SharedSubAgentManager, runtime: SubAgentRuntime) -> Self {
        Self {
            manager,
            runtime,
            extension_runner: None,
        }
    }

    /// Attach the extension runner (`SessionBeforeFork` emit).
    #[must_use]
    pub fn with_extension_runner(
        mut self,
        runner: std::sync::Arc<codesmith_extensions::ExtensionRunner>,
    ) -> Self {
        self.extension_runner = Some(runner);
        self
    }
}

#[async_trait]
impl ToolSpec for DelegateToAgentTool {
    fn name(&self) -> &'static str {
        "delegate_to_agent"
    }

    fn description(&self) -> &'static str {
        "Delegate a task to a specialized sub-agent. Compatibility wrapper around agent_spawn; \
         defaults fork_context=true so the child inherits the parent transcript. Use `type` \
         (or `agent_name`, `agent_type`) to pick the agent flavor."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "agent_name": {
                    "type": "string",
                    "description": "Name/type alias for the agent (general, explore, plan, review, implementer, verifier, worker, explorer, awaiter, builder, validator, tester)"
                },
                "type": {
                    "type": "string",
                    "description": "Alias for agent_name"
                },
                "agent_type": {
                    "type": "string",
                    "description": "Alias for agent_name"
                },
                "role": {
                    "type": "string",
                    "description": "Role alias: worker, explorer, awaiter, default"
                },
                "agent_role": {
                    "type": "string",
                    "description": "Alias for role"
                },
                "objective": {
                    "type": "string",
                    "description": "The goal or task description for the agent"
                },
                "prompt": {
                    "type": "string",
                    "description": "Alias for objective"
                },
                "message": {
                    "type": "string",
                    "description": "Alias for objective"
                },
                "items": {
                    "type": "array",
                    "description": "Structured input items (text, mention, skill, local_image, image)",
                    "items": {
                        "type": "object"
                    }
                },
                "allowed_tools": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Explicit tool allowlist (required for custom type)"
                },
                "fork_context": {
                    "type": "boolean",
                    "description": "When true, inherit the parent's system prompt and conversation prefix before appending this task. delegate_to_agent defaults this to true."
                }
            }
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![
            ToolCapability::ExecutesCode,
            ToolCapability::RequiresApproval,
            // Session management, not a workspace write: the child's own
            // registry is what plan mode narrows.
            ToolCapability::AllowedInPlanMode,
        ]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Required
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let mut spawn_tool = AgentSpawnTool::new(self.manager.clone(), self.runtime.clone());
        if let Some(runner) = self.extension_runner.clone() {
            spawn_tool = spawn_tool.with_extension_runner(runner);
        }
        let input = with_default_fork_context(input, true);
        let result = spawn_tool.execute(input, context).await?;
        Ok(wrap_with_deprecation_notice(
            result,
            "delegate_to_agent",
            "agent_spawn",
        ))
    }
}

// === Sub-agent Execution ===

/// Build the system prompt for a sub-agent.
///
/// Starts with the per-type prompt (`SubAgentType::system_prompt`) and
/// appends a one-line role overlay when `assignment.role` is set. The
/// full role library — TOML overlays from `~/.codesmith/roles/`, the
/// `/roles` slash command, model overrides per role — lands in 0.6.7.
/// For 0.6.6 we just don't drop the role on the floor: the model sees
/// "You are operating in the role of `{name}`." as a final line so its
/// behavior reflects the user's choice.
fn build_subagent_system_prompt(
    agent_type: &SubAgentType,
    assignment: &SubAgentAssignment,
    agent_memory: Option<&ResolvedAgentMemory>,
) -> String {
    let base = agent_type.system_prompt();
    let with_role = match assignment.role.as_deref() {
        Some(role) if !role.trim().is_empty() => {
            format!(
                "{base}\n\nYou are operating in the role of `{}`.",
                role.trim()
            )
        }
        _ => base,
    };
    match agent_memory {
        Some(memory) => format!("{with_role}\n\n{}", memory.prompt),
        None => with_role,
    }
}

fn subagent_request_system_prompt(
    subagent_system_prompt: &str,
    fork_context: Option<&SubAgentForkContext>,
) -> SystemPrompt {
    fork_context
        .and_then(|context| context.system.clone())
        .unwrap_or_else(|| SystemPrompt::Text(subagent_system_prompt.to_string()))
}

fn build_initial_subagent_messages(
    prompt: &str,
    assignment: &SubAgentAssignment,
    agent_type: &SubAgentType,
    fork_context: Option<&SubAgentForkContext>,
    agent_memory: Option<&ResolvedAgentMemory>,
) -> Vec<Message> {
    // When fork context carries a current-assistant-turn snapshot, use the
    // enhanced forked-messages builder that clones the parent's partial
    // assistant message and injects placeholder tool_results for maximum
    // prefix-cache reuse (Claude Code forkSubagent pattern).
    if let Some(context) = fork_context
        && (context.current_assistant_text.is_some() || context.current_turn_tool_calls.is_some())
    {
        return build_forked_messages(context, prompt, assignment, agent_type, agent_memory);
    }

    let mut messages = fork_context
        .map(|context| context.messages.clone())
        .unwrap_or_default();

    if let Some(context) = fork_context {
        if let Some(state) = context
            .structured_state_block
            .as_deref()
            .map(str::trim)
            .filter(|state| !state.is_empty())
        {
            messages.push(system_text_message(format!(
                "<codesmith:fork_state>\n{state}\n</codesmith:fork_state>"
            )));
        }

        messages.push(system_text_message(format!(
            "<codesmith:subagent_context>\n{}\n</codesmith:subagent_context>",
            build_subagent_system_prompt(agent_type, assignment, agent_memory)
        )));
    }

    messages.push(Message {
        role: "user".to_string(),
        content: vec![ContentBlock::Text {
            text: build_assignment_prompt(prompt, assignment, agent_type),
            cache_control: None,
        }],
    });

    messages
}

/// Build forked messages that maximize prefix cache reuse.
///
/// Not reached in production: both constructors of `SubAgentForkContext`
/// leave `current_assistant_text` and `current_turn_tool_calls` unset, so
/// the gate at the call site never opens and a forked child gets the plain
/// message copy. Only its own unit test exercises it.
///
/// Strategy (matching Claude Code's forkSubagent.ts):
/// 1. Clone all parent messages (including fork_state and subagent_context)
/// 2. If the parent has a partial assistant message with tool calls, construct
///    placeholder tool_results for all sibling tool calls
/// 3. Append the child directive as a user message
fn build_forked_messages(
    fork_context: &SubAgentForkContext,
    prompt: &str,
    assignment: &SubAgentAssignment,
    agent_type: &SubAgentType,
    agent_memory: Option<&ResolvedAgentMemory>,
) -> Vec<Message> {
    let mut messages = fork_context.messages.clone();

    // 1. Inject fork_state and subagent_context (same as existing logic)
    if let Some(state) = fork_context
        .structured_state_block
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        messages.push(system_text_message(format!(
            "<codesmith:fork_state>\n{state}\n</codesmith:fork_state>"
        )));
    }
    messages.push(system_text_message(format!(
        "<codesmith:subagent_context>\n{}\n</codesmith:subagent_context>",
        build_subagent_system_prompt(agent_type, assignment, agent_memory)
    )));

    // 2. Clone parent assistant turn and inject placeholder tool_results
    //    This preserves the byte prefix up to the point where the Agent
    //    tool was invoked, maximizing DeepSeek prefix cache hits.
    if let Some(ref assistant_text) = fork_context.current_assistant_text {
        let mut content = vec![ContentBlock::Text {
            text: assistant_text.clone(),
            cache_control: None,
        }];
        if let Some(ref tool_calls) = fork_context.current_turn_tool_calls {
            for tc in tool_calls {
                content.push(ContentBlock::ToolResult {
                    tool_use_id: tc.id.clone(),
                    content: format!(
                        "[Result of {} from parent context — available if needed]",
                        tc.name
                    ),
                    is_error: Some(false),
                    content_blocks: None,
                });
            }
        }
        messages.push(Message {
            role: "assistant".to_string(),
            content,
        });
    }

    // 3. Child directive as user message
    messages.push(Message {
        role: "user".to_string(),
        content: vec![ContentBlock::Text {
            text: build_assignment_prompt(prompt, assignment, agent_type),
            cache_control: None,
        }],
    });

    messages
}

fn system_text_message(text: String) -> Message {
    Message {
        role: "system".to_string(),
        content: vec![ContentBlock::Text {
            text,
            cache_control: None,
        }],
    }
}

struct SubAgentTask {
    manager_handle: SharedSubAgentManager,
    runtime: SubAgentRuntime,
    agent_id: String,
    agent_type: SubAgentType,
    /// Child-session audience: a background child is continuable; a
    /// foreground one-shot is read-only.
    journal_mode: codesmith_agent_runtime::child_journal::ChildSessionMode,
    prompt: String,
    assignment: SubAgentAssignment,
    /// `None` = full registry inheritance. `Some(list)` = explicit narrow.
    /// Approval-gated tools still require an auto-approved parent runtime.
    allowed_tools: Option<Vec<String>>,
    fork_context: bool,
    agent_memory: Option<ResolvedAgentMemory>,
    started_at: Instant,
    max_steps: u32,
    input_rx: mpsc::Receiver<SteerInput>,
}

#[allow(clippy::too_many_lines)]
async fn run_subagent_task(task: SubAgentTask) {
    let provider = external_provider_for(&task.runtime, &task.agent_type);
    // Only the in-process path parks a transcript handle; an out-of-process
    // child has none, so its completion sentinel must not advertise one.
    let transcript_stored = provider.is_none();
    let result = match provider {
        Some(provider) => {
            // Close the input channel up front: an out-of-process child
            // cannot take follow-up input, so `agent_send_input` fails
            // loudly instead of queueing messages nobody reads.
            drop(task.input_rx);
            run_external_subagent(
                &task.runtime,
                provider,
                task.agent_id.clone(),
                task.agent_type,
                task.prompt,
                task.assignment,
                task.agent_memory,
                task.started_at,
            )
            .await
        }
        // In-process: the turn rides the shared loop, which holds the
        // child's turn lease for the run (`run_child_turn`).
        None => {
            run_subagent(
                &task.runtime,
                task.agent_id.clone(),
                task.agent_type,
                task.journal_mode,
                task.prompt,
                task.assignment,
                task.allowed_tools,
                task.fork_context,
                task.agent_memory,
                task.started_at,
                task.max_steps,
                task.input_rx,
            )
            .await
        }
    };

    // Emit BOTH a human-friendly summary (rendered in the parent's
    // sidebar / cell) AND a structured sentinel the model can recognize
    // on its next turn. Format: human summary on the first line,
    // sentinel on the second. The sentinel uses an opaque tag
    // (`codesmith:subagent.done`) to avoid collision with normal user
    // text.
    let (summary, sentinel) = match &result {
        Ok(res) => (
            summarize_subagent_result(res),
            subagent_done_sentinel(&task.agent_id, res, transcript_stored),
        ),
        Err(err) => (
            format!("Failed: {err}"),
            subagent_failed_sentinel(&task.agent_id, &err.to_string()),
        ),
    };

    // Router/Worker (coordinator lineage): the settled worker's completion
    // carries a ticket card — derived stage, last report (capped), open
    // attention, and the no-report flag — and terminal failures auto-end
    // the ticket (stopped). `ready` deliberately does NOT auto-end: the
    // stage is awaiting-review until the coordinator synthesizes for the
    // user and calls ticket_close.
    let terminal_status_name = match &result {
        Ok(res) => subagent_status_name(&res.status).to_string(),
        Err(_) => "failed".to_string(),
    };
    let payload = {
        // Every ticket-store mutation persists the state file: on the
        // blocking pool, like the ticket tools (`TicketStore::offload`).
        let card = match task.runtime.ticket_store.as_ref() {
            Some(store) => {
                let (agent_id, status_name) = (task.agent_id.clone(), terminal_status_name.clone());
                let failed = result.is_err();
                crate::coordinator::tickets::TicketStore::offload(store, move |store| {
                    if failed {
                        // Failed runs end the mandate (retry = a new ticket).
                        store.end(
                            &agent_id,
                            crate::coordinator::tickets::TicketOutcome::Failed,
                            "worker",
                        );
                    }
                    store.card_for(&agent_id, &status_name)
                })
                .await
                .unwrap_or(None)
            }
            None => None,
        };
        match card {
            Some(card) => format!("{summary}\n{card}\n{sentinel}"),
            None => format!("{summary}\n{sentinel}"),
        }
    };

    if let Some(mb) = task.runtime.mailbox.as_ref() {
        let envelope = match &result {
            Ok(_) => MailboxMessage::Completed {
                agent_id: task.agent_id.clone(),
                summary: summary.clone(),
            },
            Err(err) => MailboxMessage::Failed {
                agent_id: task.agent_id.clone(),
                error: err.to_string(),
            },
        };
        let _ = mb.send(envelope);
    }

    let agent_id = task.agent_id.clone();

    // Wake the engine's parent turn loop if this is one of its direct
    // children (issue #756). Issue #1961 also requires emit to happen
    // before marking the manager terminal state so the parent can observe the
    // completion while its "running children" gate is still open. If we
    // update first, the parent can finalize before the completion arrives.
    emit_parent_completion(&task.runtime, &agent_id, &payload);

    let mut manager = task.manager_handle.write().await;
    match &result {
        Ok(res) => manager.update_from_result(&agent_id, res.clone()),
        Err(err) => manager.update_failed(&agent_id, err.to_string()),
    }

    if let Some(event_tx) = task.runtime.event_tx {
        let _ = event_tx.try_send(Event::AgentComplete {
            id: agent_id.clone(),
            result: payload,
        });
    }

    // subagent_complete hooks (observer-only), fired after the manager has
    // recorded the terminal state. A cancelled run arrives here too:
    // `cancel` only fires the run's token, and a turn that ends as
    // Cancelled is still a terminal state.
    if let Some(host) = task.runtime.context.runtime.hook_executor.clone() {
        let context = HookContext::new()
            .with_agent_id(&agent_id)
            .with_summary(&summary)
            .with_model(&task.runtime.model)
            .with_workspace(task.runtime.context.workspace.clone());
        emit_detached(host, HookEvent::SubagentComplete, context);
    }
}

/// Notify the engine's parent turn loop that a direct child finished
/// (issue #756). Returns `true` if a send was attempted, `false` if the
/// notification was skipped because this isn't a direct child or no channel
/// is wired. Skips silently when the channel sender has no receiver — the
/// engine outlives the runtime, so a dropped receiver means we're shutting
/// down anyway.
pub(crate) fn emit_parent_completion(
    runtime: &SubAgentRuntime,
    agent_id: &str,
    payload: &str,
) -> bool {
    if runtime.spawn_depth != 1 {
        return false;
    }
    let Some(tx) = runtime.parent_completion_tx.as_ref() else {
        return false;
    };
    tx.send(SubAgentCompletion {
        agent_id: agent_id.to_string(),
        kind: CompletionKind::Subagent,
        payload: payload.to_string(),
        // No by-value context回流 today — shared `Arc<Mutex<…>>` state
        // already回流s atomically. A future child that wants to tighten a
        // by-value `ToolContext` field populates this (finding F4 / plan 04
        // §4.2); the parent applies it tighten-only.
        context_patch: None,
    });
    true
}

/// Build a `<codesmith:subagent.done>` JSON sentinel for a successful child.
/// Intended to surface in the parent's transcript so the model recognizes
/// child completion and can decide whether to read the full result via
/// `agent_eval`.
///
/// Keep this payload deliberately lean. The human summary is emitted on the
/// line immediately before the sentinel; duplicating it here bloats the next
/// parent request's cache-miss tail. Wall-clock duration is useful UI
/// telemetry, but it is volatile and not useful for model coordination.
fn subagent_done_sentinel(agent_id: &str, res: &SubAgentResult, transcript_stored: bool) -> String {
    let mut payload = json!({
        "agent_id": agent_id,
        "agent_type": res.agent_type.as_str(),
        "status": subagent_status_name(&res.status),
        "summary_location": "previous_line",
        "details": "agent_eval",
        // Bounded completion tails truncate the summary line; the id stays
        // intact so the report stays reachable.
        "report_available": res.result.is_some(),
    });
    if transcript_stored {
        // Bounded completion tails truncate the summary line; the handle
        // stays intact so the report stays reachable.
        payload["transcript_handle"] = json!(transcript_handle_for(agent_id));
    }
    format!("<codesmith:subagent.done>{payload}</codesmith:subagent.done>")
}

/// Build a `<codesmith:subagent.done>` sentinel for a failed child.
fn subagent_failed_sentinel(agent_id: &str, _err: &str) -> String {
    let payload = json!({
        "agent_id": agent_id,
        "status": "failed",
        "error_location": "previous_line",
        "details": "agent_eval",
    });
    format!("<codesmith:subagent.done>{payload}</codesmith:subagent.done>")
}

async fn insert_subagent_full_transcript_handle(
    runtime: &SubAgentRuntime,
    agent_id: &str,
    agent_type: &SubAgentType,
    assignment: &SubAgentAssignment,
    status: &SubAgentStatus,
    result: Option<&String>,
    messages: &[Message],
    // Index where the child's own messages start; a later reader recovers
    // text from here so the forked parent prefix is never mistaken for the
    // child's report.
    messages_start: usize,
    steps_taken: u32,
    duration_ms: u64,
    fork_context: bool,
) -> VarHandle {
    let payload = json!({
        "kind": "subagent_full_transcript",
        "agent_id": agent_id,
        "agent_type": agent_type.as_str(),
        "status": subagent_status_name(status),
        "context_mode": if fork_context { "forked" } else { "fresh" },
        "fork_context": fork_context,
        "result": result,
        "steps_taken": steps_taken,
        "duration_ms": duration_ms,
        "assignment": assignment,
        "messages_start": messages_start,
        "messages": messages,
    });
    let mut store = runtime.context.runtime.handle_store.lock().await;
    store.insert_json(format!("agent:{agent_id}"), "full_transcript", payload)
}

/// The provider a child of this runtime is dispatched through, if any.
/// `Team` and `CoordinatorWorker` children always run in-process: they share
/// in-process state (team mailbox, task list) that cannot cross a process
/// boundary.
fn external_provider_for(
    runtime: &SubAgentRuntime,
    agent_type: &SubAgentType,
) -> Option<Arc<dyn ExternalSubagentProvider>> {
    if matches!(
        agent_type,
        SubAgentType::Team | SubAgentType::CoordinatorWorker
    ) {
        return None;
    }
    runtime.external_provider.clone()
}

/// Run one child through an [`ExternalSubagentProvider`] and shape its
/// outcome like an in-process result. The request carries the same system
/// prompt and rendered objective the in-process path would install, the
/// child's depth and cap so the recursion budget is enforced across the hop,
/// and the parent's approval posture as a ceiling.
#[allow(clippy::too_many_arguments)]
async fn run_external_subagent(
    runtime: &SubAgentRuntime,
    provider: Arc<dyn ExternalSubagentProvider>,
    agent_id: String,
    agent_type: SubAgentType,
    prompt: String,
    assignment: SubAgentAssignment,
    agent_memory: Option<ResolvedAgentMemory>,
    started_at: Instant,
) -> Result<SubAgentResult> {
    let request = ExternalSubagentRequest {
        agent_id: agent_id.clone(),
        agent_type: agent_type.clone(),
        assignment: assignment.clone(),
        system_prompt: build_subagent_system_prompt(
            &agent_type,
            &assignment,
            agent_memory.as_ref(),
        ),
        prompt: build_assignment_prompt(&prompt, &assignment, &agent_type),
        model: Some(runtime.model.clone()).filter(|model| !model.trim().is_empty()),
        workspace: runtime.context.workspace.clone(),
        spawn_depth: runtime.spawn_depth,
        max_spawn_depth: runtime.max_spawn_depth,
        auto_approve: runtime.context.auto_approve,
    };
    tracing::debug!(
        target: "subagent",
        agent_id = %agent_id,
        provider = provider.name(),
        depth = runtime.spawn_depth,
        "dispatching sub-agent to external provider"
    );
    // Flatten the provider's error chain into the message: the manager records
    // `Display` of the failure, which would otherwise drop the root cause.
    let outcome = provider.run(request).await.map_err(|err| {
        anyhow!(
            "external sub-agent provider '{}' failed for {agent_id}: {err:#}",
            provider.name()
        )
    })?;
    let duration_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(SubAgentResult {
        name: agent_id.clone(),
        agent_id,
        context_mode: "fresh".to_string(),
        fork_context: false,
        agent_type,
        assignment,
        model: outcome.model.unwrap_or_else(|| runtime.model.clone()),
        nickname: None,
        status: outcome.status,
        agent_memory: agent_memory.as_ref().map(AgentMemoryMetadata::from),
        result: Some(outcome.output),
        steps_taken: outcome.steps_taken,
        duration_ms,
        from_prior_session: false,
    })
}

/// Why a read-only child cannot have `refused`. Plan mode makes every
/// type read-only: there the `explore` text ("spawn a write-capable type
/// instead") sent the caller to reproduce the error.
fn read_only_refusal_message(agent_type: &SubAgentType, refused: &[String]) -> String {
    if matches!(agent_type, SubAgentType::Explore) {
        return format!(
            "Sub-agent type 'explore' is read-only and cannot use: {}. Drop them from \
             allowed_tools, or spawn a write-capable type instead (general, implementer, custom).",
            refused.join(", ")
        );
    }
    format!(
        "Children are read-only in this session (plan mode): sub-agent type '{}' cannot use: {}. \
         Drop them from allowed_tools.",
        agent_type.as_str(),
        refused.join(", ")
    )
}

/// Close a child session that failed before its turn could start (an
/// unavailable or refused tool). The spawn still gets a durable identity and
/// a terminal status, so a catalog reader never sees a dangling child.
async fn close_child_journal_with_failure(
    journal: &Option<Arc<dyn ChildSessionJournal>>,
    message: &str,
) {
    if let Some(journal) = journal {
        journal.record(ChildSessionEvent::Started).await;
        journal
            .record(ChildSessionEvent::Finished {
                status: ChildSessionStatus::Failed(message.to_string()),
                final_text: None,
                usage: Default::default(),
            })
            .await;
    }
}

/// Run one in-process child: assemble its opening transcript, its narrowed
/// tool surface and its route, then hand the turn to the shared loop
/// (`run_child_turn` — the configured `turn_executor`, streaming, the
/// child's agent-type dispatch scope). Spawn-time refusals (unavailable or
/// refused tools) fail before any model call; the turn's outcome is shaped
/// into the manager's [`SubAgentResult`] and the full transcript handle.
#[allow(clippy::too_many_arguments)]
async fn run_subagent(
    runtime: &SubAgentRuntime,
    agent_id: String,
    agent_type: SubAgentType,
    journal_mode: ChildSessionMode,
    prompt: String,
    assignment: SubAgentAssignment,
    allowed_tools: Option<Vec<String>>,
    fork_context: bool,
    agent_memory: Option<ResolvedAgentMemory>,
    started_at: Instant,
    max_steps: u32,
    input_rx: mpsc::Receiver<SteerInput>,
) -> Result<SubAgentResult> {
    let system_prompt =
        build_subagent_system_prompt(&agent_type, &assignment, agent_memory.as_ref());
    let fork_context_enabled = fork_context;
    let fork_context = fork_context_enabled
        .then_some(runtime.fork_context.as_ref())
        .flatten();
    let request_system = subagent_request_system_prompt(&system_prompt, fork_context);
    let messages = build_initial_subagent_messages(
        &prompt,
        &assignment,
        &agent_type,
        fork_context,
        agent_memory.as_ref(),
    );
    // Child-session identity: the immediate parent is the spawning agent for
    // a grandchild, else the runtime thread the session belongs to. The
    // journal starts empty; its first `Started` event materializes the child
    // thread and turn.
    let journal = runtime.child_journal_factory.as_ref().and_then(|factory| {
        let parent_id = runtime
            .parent_agent_id
            .clone()
            .or_else(|| runtime.context.runtime.active_thread_id.clone())?;
        factory.open(ChildSessionDescriptor {
            agent_id: agent_id.clone(),
            parent_id,
            agent_type: agent_type.as_str().to_string(),
            depth: runtime.spawn_depth,
            name: {
                let objective = assignment.objective.trim();
                if objective.is_empty() {
                    prompt.lines().next().unwrap_or(&agent_id).to_string()
                } else {
                    objective.to_string()
                }
            },
            mode: journal_mode,
            model: runtime.model.clone(),
            workspace: runtime.context.workspace.clone(),
            assignment: build_assignment_prompt(&prompt, &assignment, &agent_type),
        })
    });
    let mut runtime_for_tools = runtime.clone().with_fork_context(SubAgentForkContext {
        system: Some(request_system.clone()),
        messages: messages.clone(),
        structured_state_block: None,
        current_assistant_text: None,
        current_turn_tool_calls: None,
    });
    // This child's own spawn tools make its children: their turns name it
    // as their parent. The opened journal rides the same runtime so a
    // delegated path approval is recorded on this child's own session.
    runtime_for_tools.parent_agent_id = Some(agent_id.clone());
    runtime_for_tools.child_journal = journal.clone();
    let tool_registry = SubAgentToolRegistry::new(
        runtime_for_tools,
        agent_type.clone(),
        allowed_tools.clone(),
        Arc::new(Mutex::new(TodoList::new())),
        Arc::new(Mutex::new(PlanState::default())),
    );
    let unavailable_tools = tool_registry.unavailable_allowed_tools();
    if !unavailable_tools.is_empty() {
        // Attribute disabled names so the fix points at the disable
        // sources — capabilities.toml, or the deprecated config.toml
        // `[tools].overrides` entries unioned into the same set — not the
        // spawn request.
        let described: Vec<String> = unavailable_tools
            .iter()
            .map(|name| {
                if tool_registry.is_capability_disabled(name) {
                    format!(
                        "{name} (disabled by capabilities.toml or config.toml [tools].overrides)"
                    )
                } else {
                    name.clone()
                }
            })
            .collect();
        let message = format!(
            "Sub-agent requested unavailable tools: {}",
            described.join(", ")
        );
        close_child_journal_with_failure(&journal, &message).await;
        return Err(anyhow!(message));
    }
    let refused = tool_registry.refused_non_read_only_tools();
    if !refused.is_empty() {
        let message = read_only_refusal_message(&agent_type, refused);
        close_child_journal_with_failure(&journal, &message).await;
        return Err(anyhow!(message));
    }

    let outcome = run_child_turn(ChildTurnSpec {
        agent_id: agent_id.clone(),
        agent_type: agent_type.clone(),
        depth: runtime.spawn_depth,
        parent: runtime.parent_agent_id.clone(),
        executor_id: configured_executor_for_type(runtime, &agent_type),
        client: runtime.client.clone(),
        model: runtime.model.clone(),
        reasoning_effort: runtime.reasoning_effort.clone(),
        max_tokens: runtime.api_provider.map_or_else(
            || codesmith_agent_runtime::engine::effective_max_output_tokens(&runtime.model),
            |provider| {
                codesmith_agent_runtime::engine::effective_max_output_tokens_for_provider(
                    provider,
                    &runtime.model,
                )
            },
        ),
        max_steps,
        system: request_system,
        messages,
        tools: tool_registry.into_surface(&agent_id),
        input: input_rx,
        cancel: runtime.cancel_token.clone(),
        events: ChildEventSink {
            event_tx: runtime.event_tx.clone(),
            mailbox: runtime.mailbox.clone(),
        },
        stream_idle_timeout: (!runtime.stream_idle_timeout.is_zero())
            .then_some(runtime.stream_idle_timeout),
        stream_idle_retry_increment: runtime.stream_idle_retry_increment,
        extension_runner: runtime.extension_runner.clone(),
        subagents: Arc::new(crate::core::engine::SubAgentManagerHost(
            runtime.manager.clone(),
        )),
        journal,
    })
    .await;

    let status = match outcome.status {
        ChildTurnStatus::Completed => {
            release_resident_leases_for(&agent_id);
            SubAgentStatus::Completed
        }
        ChildTurnStatus::Cancelled => SubAgentStatus::Cancelled,
        ChildTurnStatus::Failed(message) => return Err(anyhow!(message)),
    };
    let duration_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    insert_subagent_full_transcript_handle(
        runtime,
        &agent_id,
        &agent_type,
        &assignment,
        &status,
        outcome.final_text.as_ref(),
        &outcome.messages,
        outcome.child_messages_start,
        outcome.steps,
        duration_ms,
        fork_context_enabled,
    )
    .await;

    Ok(SubAgentResult {
        name: agent_id.clone(),
        agent_id,
        context_mode: if fork_context_enabled {
            "forked"
        } else {
            "fresh"
        }
        .to_string(),
        fork_context: fork_context_enabled,
        agent_type,
        assignment,
        model: runtime.model.clone(),
        nickname: None,
        status,
        agent_memory: agent_memory.as_ref().map(AgentMemoryMetadata::from),
        result: outcome.final_text,
        steps_taken: outcome.steps,
        duration_ms,
        from_prior_session: false,
    })
}

async fn wait_for_result(
    manager: &SharedSubAgentManager,
    agent_id: &str,
    timeout: Duration,
) -> Result<(SubAgentResult, bool), ToolError> {
    let deadline = Instant::now() + timeout;

    loop {
        let snapshot = {
            let manager = manager.read().await;
            manager
                .get_result(agent_id)
                .map_err(|e| ToolError::execution_failed(e.to_string()))?
        };

        if snapshot.status != SubAgentStatus::Running {
            return Ok((snapshot, false));
        }
        if Instant::now() >= deadline {
            return Ok((snapshot, true));
        }

        tokio::time::sleep(RESULT_POLL_INTERVAL).await;
    }
}

#[allow(dead_code)] // Legacy agent_wait helper; agent_eval uses wait_for_result.
async fn wait_for_agents(
    manager: &SharedSubAgentManager,
    ids: &[String],
    wait_mode: WaitMode,
    timeout: Duration,
) -> Result<(Vec<SubAgentResult>, bool), ToolError> {
    let deadline = Instant::now() + timeout;

    loop {
        let snapshots = {
            let manager = manager.read().await;
            ids.iter()
                .map(|id| {
                    manager
                        .get_result(id)
                        .map_err(|e| ToolError::execution_failed(e.to_string()))
                })
                .collect::<Result<Vec<_>, _>>()?
        };

        if wait_mode.condition_met(&snapshots) {
            return Ok((snapshots, false));
        }
        if Instant::now() >= deadline {
            return Ok((snapshots, true));
        }

        tokio::time::sleep(RESULT_POLL_INTERVAL).await;
    }
}

fn parse_wait_mode(input: &Value) -> Result<WaitMode, ToolError> {
    let raw_mode = input
        .get("wait_mode")
        .and_then(|v| v.as_str())
        .unwrap_or("any");
    WaitMode::from_str(raw_mode).ok_or_else(|| {
        ToolError::invalid_input(format!("Invalid wait_mode '{raw_mode}'. Use: any or all"))
    })
}

fn parse_wait_ids(input: &Value) -> Vec<String> {
    let mut ids = Vec::new();
    for key in ["ids", "agent_ids"] {
        if let Some(list) = input.get(key).and_then(|v| v.as_array()) {
            for value in list {
                if let Some(id) = value.as_str() {
                    let id = id.trim();
                    if !id.is_empty() && !ids.iter().any(|existing| existing == id) {
                        ids.push(id.to_string());
                    }
                }
            }
        }
    }

    for key in ["agent_id", "id"] {
        if let Some(id) = input.get(key).and_then(|v| v.as_str()) {
            let id = id.trim();
            if !id.is_empty() && !ids.iter().any(|existing| existing == id) {
                ids.push(id.to_string());
            }
        }
    }

    ids
}

fn optional_input_str<'a>(input: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .filter_map(|key| input.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .find(|value| !value.is_empty())
}

fn parse_text_or_items(
    input: &Value,
    text_keys: &[&str],
    items_key: &str,
    required_field: &str,
) -> Result<String, ToolError> {
    let text = optional_input_str(input, text_keys).map(str::to_string);
    let items = parse_items_text(input, items_key)?;
    match (text, items) {
        (Some(_), Some(_)) => Err(ToolError::invalid_input(format!(
            "Provide either {required_field} text or {items_key}, but not both"
        ))),
        (Some(text), None) => Ok(text),
        (None, Some(items)) => Ok(items),
        (None, None) => Err(ToolError::missing_field(required_field)),
    }
}

fn parse_optional_text_or_items(
    input: &Value,
    text_keys: &[&str],
    items_key: &str,
) -> Result<Option<String>, ToolError> {
    let text = optional_input_str(input, text_keys).map(str::to_string);
    let items = parse_items_text(input, items_key)?;
    match (text, items) {
        (Some(_), Some(_)) => Err(ToolError::invalid_input(format!(
            "Provide either {} text or {}, but not both",
            text_keys[0], items_key
        ))),
        (Some(text), None) => Ok(Some(text)),
        (None, Some(items)) => Ok(Some(items)),
        (None, None) => Ok(None),
    }
}

fn parse_items_text(input: &Value, key: &str) -> Result<Option<String>, ToolError> {
    let Some(items) = input.get(key) else {
        return Ok(None);
    };
    let array = items
        .as_array()
        .ok_or_else(|| ToolError::invalid_input(format!("'{key}' must be an array")))?;
    if array.is_empty() {
        return Err(ToolError::invalid_input(format!("'{key}' cannot be empty")));
    }

    let mut lines = Vec::new();
    for item in array {
        let object = item
            .as_object()
            .ok_or_else(|| ToolError::invalid_input("each item must be an object"))?;
        let item_type = object
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("text")
            .trim();
        let rendered = match item_type {
            "text" => object
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
                .ok_or_else(|| ToolError::invalid_input("text item requires non-empty text"))?,
            "mention" => {
                let name = object
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .ok_or_else(|| ToolError::invalid_input("mention item requires name"))?;
                let path = object
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .ok_or_else(|| ToolError::invalid_input("mention item requires path"))?;
                format!("[mention:${name}]({path})")
            }
            "skill" => {
                let name = object
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .ok_or_else(|| ToolError::invalid_input("skill item requires name"))?;
                let path = object
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .ok_or_else(|| ToolError::invalid_input("skill item requires path"))?;
                format!("[skill:${name}]({path})")
            }
            "local_image" => {
                let path = object
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .ok_or_else(|| ToolError::invalid_input("local_image item requires path"))?;
                format!("[local_image:{path}]")
            }
            "image" => {
                let url = object
                    .get("image_url")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .ok_or_else(|| ToolError::invalid_input("image item requires image_url"))?;
                format!("[image:{url}]")
            }
            _ => object
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| "[input]".to_string()),
        };
        lines.push(rendered);
    }

    Ok(Some(lines.join("\n")))
}

fn parse_definition_document(
    path: &Path,
    fallback_name: &str,
) -> Result<AgentDefinition, ToolError> {
    let raw = fs::read_to_string(path).map_err(|err| {
        ToolError::execution_failed(format!(
            "failed to read agent definition {}: {err}",
            path.display()
        ))
    })?;
    if path.extension().and_then(|ext| ext.to_str()) == Some("json") {
        let value: Value = serde_json::from_str(&raw).map_err(|err| {
            ToolError::invalid_input(format!(
                "invalid agent definition JSON {}: {err}",
                path.display()
            ))
        })?;
        return parse_definition_map(
            value.as_object().ok_or_else(|| {
                ToolError::invalid_input(format!(
                    "agent definition {} must be a JSON object",
                    path.display()
                ))
            })?,
            fallback_name,
            None,
        );
    }

    let trimmed = raw.trim_start();
    if let Some(rest) = trimmed.strip_prefix("---") {
        let rest = rest.strip_prefix('\n').unwrap_or(rest);
        if let Some((frontmatter, body)) = rest.split_once("\n---") {
            return parse_definition_frontmatter(
                frontmatter,
                fallback_name,
                Some(body.trim_start()),
            );
        }
    }

    Ok(AgentDefinition {
        name: fallback_name.to_string(),
        agent_type: Some(SubAgentType::Custom),
        prompt: Some(raw),
        allowed_tools: None,
        model: None,
        memory: None,
    })
}

fn parse_definition_frontmatter(
    frontmatter: &str,
    fallback_name: &str,
    body: Option<&str>,
) -> Result<AgentDefinition, ToolError> {
    let mut map = Map::new();
    for line in frontmatter.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        map.insert(
            key.trim().to_string(),
            parse_frontmatter_value(value.trim()),
        );
    }
    parse_definition_map(&map, fallback_name, body)
}

fn parse_frontmatter_value(raw: &str) -> Value {
    let raw = raw.trim();
    if raw.eq_ignore_ascii_case("true") {
        return Value::Bool(true);
    }
    if raw.eq_ignore_ascii_case("false") {
        return Value::Bool(false);
    }
    if raw.starts_with('[') && raw.ends_with(']') {
        let inner = raw.trim_start_matches('[').trim_end_matches(']');
        return Value::Array(
            inner
                .split(',')
                .map(|item| Value::String(unquote_frontmatter_scalar(item.trim())))
                .filter(|value| value.as_str().is_some_and(|text| !text.is_empty()))
                .collect(),
        );
    }
    Value::String(unquote_frontmatter_scalar(raw))
}

fn unquote_frontmatter_scalar(raw: &str) -> String {
    raw.trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
        .to_string()
}

fn parse_definition_map(
    map: &Map<String, Value>,
    fallback_name: &str,
    body: Option<&str>,
) -> Result<AgentDefinition, ToolError> {
    let name = map
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(fallback_name)
        .to_string();
    let agent_type = map
        .get("type")
        .or_else(|| map.get("agent_type"))
        .and_then(Value::as_str)
        .map(|kind| {
            SubAgentType::from_str(kind).ok_or_else(|| {
                ToolError::invalid_input(format!(
                    "Invalid sub-agent type '{kind}' in custom agent definition. Use: {VALID_SUBAGENT_TYPES}"
                ))
            })
        })
        .transpose()?;
    // A `.md` definition's body is its prompt; `description` is the
    // one-line summary a listing shows, read only when there is no body.
    let prompt = map
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| body.filter(|body| !body.is_empty()).map(str::to_string))
        .or_else(|| {
            map.get("description")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    let allowed_tools = match map.get("allowed_tools").or_else(|| map.get("tools")) {
        None => None,
        Some(Value::Array(items)) => Some(parse_tool_array(items)),
        // The `.claude/agents` frontmatter writes a comma-separated string.
        // Anything else (a YAML block list parses to an empty string here)
        // names no tool and must not silently widen the child's surface.
        Some(value) => {
            let items: Vec<String> = value
                .as_str()
                .map(|list| {
                    list.split(',')
                        .map(unquote_frontmatter_scalar)
                        .filter(|item| !item.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            if items.is_empty() {
                return Err(ToolError::invalid_input(format!(
                    "agent definition '{name}' lists no usable tools: write `tools: Read, Grep`"
                )));
            }
            Some(items)
        }
    };
    let model = map
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_string);
    let memory = parse_agent_memory_request(map.get("memory"))?;
    Ok(AgentDefinition {
        name,
        agent_type,
        prompt,
        allowed_tools,
        model,
        memory,
    })
}

fn agent_definition_candidates(workspace: &Path, name: &str) -> Vec<PathBuf> {
    let mut roots = vec![
        workspace.join(".codesmith").join("agents"),
        workspace.join(".claude").join("agents"),
    ];
    let home = codesmith_config::codesmith_home();
    if let Ok(home) = home {
        roots.push(home.join("agents"));
    }
    if let Some(home_dir) = dirs::home_dir() {
        roots.push(home_dir.join(".claude").join("agents"));
    }

    let safe_name = codesmith_agent_runtime::agent_memory::paths::sanitize_agent_type_segment(name)
        .unwrap_or_else(|_| name.trim().to_string());
    let mut candidates = Vec::new();
    for root in roots {
        for stem in [name.trim(), safe_name.as_str()] {
            // A separator in the raw stem walks out of the definition roots
            // (`../../notes/x`), and an absolute one replaces the root.
            if stem.is_empty() || stem.contains(['/', '\\']) {
                continue;
            }
            candidates.push(root.join(format!("{stem}.json")));
            candidates.push(root.join(format!("{stem}.md")));
        }
    }
    candidates
}

fn load_agent_definition(workspace: &Path, name: &str) -> Result<AgentDefinition, ToolError> {
    for path in agent_definition_candidates(workspace, name) {
        if path.is_file() {
            let fallback_name = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or(name);
            return parse_definition_document(&path, fallback_name);
        }
    }
    Err(ToolError::invalid_input(format!(
        "Invalid sub-agent type or custom agent definition '{name}'. Use: {VALID_SUBAGENT_TYPES}, or create .codesmith/agents/{name}.md or {name}.json"
    )))
}

fn parse_agent_reference<'a>(
    input: &'a Value,
    workspace: &Path,
) -> Result<
    (
        SubAgentType,
        Option<AgentDefinition>,
        Option<&'a str>,
        Option<&'a str>,
    ),
    ToolError,
> {
    let type_input = optional_input_str(
        input,
        &["type", "agent_type", "subagent_type", "agent_name"],
    );
    let role_input = optional_input_str(input, &["role", "agent_role"]);

    let parsed_type = match type_input {
        Some(kind) => match SubAgentType::from_str(kind) {
            Some(agent_type) => Some(agent_type),
            None => {
                let definition = load_agent_definition(workspace, kind)?;
                return Ok((
                    definition
                        .agent_type
                        .clone()
                        .unwrap_or(SubAgentType::Custom),
                    Some(definition),
                    type_input,
                    role_input,
                ));
            }
        },
        None => None,
    };

    let parsed_role_type = role_input
        .map(|role| {
            SubAgentType::from_str(role).ok_or_else(|| {
                ToolError::invalid_input(format!(
                    "Invalid role alias '{role}'. Use: worker, explorer, awaiter, default"
                ))
            })
        })
        .transpose()?;

    if let (Some(type_kind), Some(role_kind)) = (&parsed_type, &parsed_role_type)
        && type_kind != role_kind
    {
        return Err(ToolError::invalid_input(
            "Conflicting type/agent_type and role/agent_role values".to_string(),
        ));
    }

    Ok((
        parsed_type
            .or(parsed_role_type)
            .unwrap_or(SubAgentType::General),
        None,
        type_input,
        role_input,
    ))
}

fn merge_definition_prompt(mut prompt: String, definition: Option<&AgentDefinition>) -> String {
    if let Some(definition) = definition
        && let Some(definition_prompt) = definition.prompt.as_deref().map(str::trim)
        && !definition_prompt.is_empty()
    {
        prompt = format!("{definition_prompt}\n\n{prompt}");
    }
    prompt
}

fn merge_allowed_tools(input: &Value, definition: Option<&AgentDefinition>) -> Option<Vec<String>> {
    input
        .get("allowed_tools")
        .and_then(|v| v.as_array())
        .map(|items| parse_tool_array(items))
        .or_else(|| definition.and_then(|definition| definition.allowed_tools.clone()))
}

fn parse_tool_array(items: &[Value]) -> Vec<String> {
    let mut tools = Vec::new();
    for item in items {
        if let Some(tool) = item.as_str() {
            let trimmed = tool.trim();
            if !trimmed.is_empty() && !tools.iter().any(|existing| existing == trimmed) {
                tools.push(trimmed.to_string());
            }
        }
    }
    tools
}

fn parse_memory_with_definition(
    input: &Value,
    definition: Option<&AgentDefinition>,
) -> Result<Option<AgentMemoryRequest>, ToolError> {
    match parse_agent_memory_request(input.get("memory"))? {
        Some(memory) => Ok(Some(memory)),
        None => Ok(definition.and_then(|definition| definition.memory.clone())),
    }
}

fn parse_spawn_request_with_workspace(
    input: &Value,
    workspace: &Path,
    api_provider: Option<crate::config::ApiProvider>,
) -> Result<SpawnRequest, ToolError> {
    let prompt = parse_text_or_items(
        input,
        &["prompt", "message", "objective"],
        "items",
        "prompt",
    )?;
    let session_name = optional_input_str(input, &["name", "session_name"])
        .map(validate_session_name)
        .transpose()?;

    let (agent_type, definition, type_input, role_input) = parse_agent_reference(input, workspace)?;

    if let Some(role) = role_input
        && normalize_role_alias(role).is_none()
    {
        return Err(ToolError::invalid_input(format!(
            "Invalid role alias '{role}'. Use: worker, explorer, awaiter, default"
        )));
    }

    let role = role_input
        .and_then(normalize_role_alias)
        .or_else(|| type_input.and_then(normalize_role_alias))
        .map(str::to_string)
        .or_else(|| {
            definition
                .as_ref()
                .map(|definition| definition.name.clone())
        });

    let prompt = merge_definition_prompt(prompt, definition.as_ref());
    let allowed_tools = merge_allowed_tools(input, definition.as_ref());

    let cwd = parse_optional_cwd(input)?;
    let model = parse_optional_subagent_model(input, "model", api_provider)?.or_else(|| {
        definition
            .as_ref()
            .and_then(|definition| definition.model.clone())
    });
    let resident_file = input
        .get("resident_file")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .filter(|s| !s.trim().is_empty());
    let fork_context =
        parse_optional_bool(input, &["fork_context", "forkContext", "inherit_context"])
            .unwrap_or(false);
    let max_depth = parse_optional_max_depth(input)?;
    let memory = parse_memory_with_definition(input, definition.as_ref())?;
    let team_name = optional_input_str(input, &["team_name", "team"])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    Ok(SpawnRequest {
        session_name,
        prompt: prompt.clone(),
        agent_type,
        assignment: SubAgentAssignment::new(prompt, role),
        allowed_tools,
        model,
        cwd,
        resident_file,
        fork_context,
        max_depth,
        memory,
        team_name,
    })
}

fn parse_spawn_request(input: &Value) -> Result<SpawnRequest, ToolError> {
    parse_spawn_request_with_workspace(input, Path::new("."), None)
}

fn parse_optional_max_depth(input: &Value) -> Result<Option<u32>, ToolError> {
    input
        .get("max_depth")
        .or_else(|| input.get("maxDepth"))
        .or_else(|| input.get("max_spawn_depth"))
        .and_then(Value::as_u64)
        .map(|depth| {
            u32::try_from(depth)
                .map_err(|_| ToolError::invalid_input("max_depth must be between 0 and 3"))
                .and_then(|depth| {
                    if depth <= 3 {
                        Ok(depth)
                    } else {
                        Err(ToolError::invalid_input(
                            "max_depth must be between 0 and 3",
                        ))
                    }
                })
        })
        .transpose()
}

fn parse_agent_memory_request(
    value: Option<&Value>,
) -> Result<Option<AgentMemoryRequest>, ToolError> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() || value.as_bool() == Some(false) {
        return Ok(None);
    }
    if value.as_bool() == Some(true) {
        return Ok(Some(AgentMemoryRequest::default()));
    }
    if let Some(scope) = value.as_str() {
        return Ok(Some(AgentMemoryRequest {
            scope: scope
                .parse::<AgentMemoryScope>()
                .map_err(ToolError::invalid_input)?,
            snapshot: AgentMemorySnapshotMode::None,
        }));
    }
    let Some(object) = value.as_object() else {
        return Err(ToolError::invalid_input(
            "memory must be a scope string, boolean, or object",
        ));
    };
    let scope = object
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or("project")
        .parse::<AgentMemoryScope>()
        .map_err(ToolError::invalid_input)?;
    let snapshot = object
        .get("snapshot")
        .and_then(Value::as_str)
        .unwrap_or("none")
        .parse::<AgentMemorySnapshotMode>()
        .map_err(ToolError::invalid_input)?;
    Ok(Some(AgentMemoryRequest { scope, snapshot }))
}

fn resolve_agent_memory_for_spawn(
    workspace: &Path,
    agent_type: &str,
    request: AgentMemoryRequest,
) -> Result<ResolvedAgentMemory, ToolError> {
    let dir = codesmith_agent_runtime::agent_memory::resolve_agent_memory_dir(
        workspace,
        agent_type,
        request.scope,
    )
    .map_err(ToolError::invalid_input)?;
    codesmith_agent_runtime::agent_memory::ensure_agent_memory_dir(&dir).map_err(|err| {
        ToolError::execution_failed(format!(
            "failed to initialize agent memory dir {}: {err}",
            dir.display()
        ))
    })?;
    let prompt = codesmith_agent_runtime::agent_memory::compose_agent_memory_prompt(
        agent_type,
        request.scope,
        &dir,
    );
    match request.snapshot {
        AgentMemorySnapshotMode::None => {}
        AgentMemorySnapshotMode::Initialize => {
            codesmith_agent_runtime::agent_memory::initialize_or_update_snapshot(
                workspace,
                agent_type,
                request.scope,
                &dir,
                &prompt,
            )
            .map_err(|err| {
                ToolError::execution_failed(format!(
                    "failed to initialize agent memory snapshot: {err}"
                ))
            })?;
        }
        AgentMemorySnapshotMode::PromptUpdate => {
            let status = codesmith_agent_runtime::agent_memory::load_snapshot_status(
                workspace,
                agent_type,
                request.scope,
                &dir,
                &prompt,
            )
            .map_err(|err| {
                ToolError::execution_failed(format!(
                    "failed to load agent memory snapshot status: {err}"
                ))
            })?;
            if status.snapshot.is_none() || status.prompt_changed {
                codesmith_agent_runtime::agent_memory::initialize_or_update_snapshot(
                    workspace,
                    agent_type,
                    request.scope,
                    &dir,
                    &prompt,
                )
                .map_err(|err| {
                    ToolError::execution_failed(format!(
                        "failed to update agent memory snapshot: {err}"
                    ))
                })?;
            }
        }
    }
    Ok(ResolvedAgentMemory {
        agent_type: agent_type.to_string(),
        scope: request.scope,
        dir,
        prompt,
    })
}

fn validate_session_name(name: &str) -> Result<String, ToolError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(ToolError::invalid_input("name cannot be blank"));
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(ToolError::invalid_input(
            "name must not contain whitespace; use letters, numbers, '-', '_', or '.'",
        ));
    }
    if !trimmed
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return Err(ToolError::invalid_input(
            "name may only contain ASCII letters, numbers, '-', '_', or '.'",
        ));
    }
    Ok(trimmed.to_string())
}

fn parse_optional_bool(input: &Value, names: &[&str]) -> Option<bool> {
    names
        .iter()
        .find_map(|name| input.get(*name))
        .and_then(Value::as_bool)
}

fn with_default_fork_context(mut input: Value, default: bool) -> Value {
    let Some(object) = input.as_object_mut() else {
        return input;
    };
    if !object.contains_key("fork_context")
        && !object.contains_key("forkContext")
        && !object.contains_key("inherit_context")
    {
        object.insert("fork_context".to_string(), Value::Bool(default));
    }
    input
}

/// Validate a model id requested for a child — `agent_open`'s `model`
/// input, or `[subagents.<role>] model`. Blank is always refused.
///
/// `api_provider` is the session's provider (`SubAgentRuntime::api_provider`).
/// On the DeepSeek provider the id goes through the DeepSeek normalizer:
/// the `deepseek-v4pro` aliases fold, and anything DeepSeek does not serve
/// is refused. Every other provider takes the id as its endpoint names it,
/// the way the main turn does; so does a host that stated no provider.
pub(crate) fn normalize_requested_subagent_model(
    value: &str,
    field: &str,
    api_provider: Option<crate::config::ApiProvider>,
) -> Result<String, ToolError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(ToolError::invalid_input(format!("{field} cannot be blank")));
    }
    if api_provider == Some(crate::config::ApiProvider::Deepseek) {
        return crate::config::normalize_model_name(trimmed).ok_or_else(|| {
            ToolError::invalid_input(format!(
                "Invalid {field} '{trimmed}': the DeepSeek provider serves DeepSeek ids only \
                 (deepseek-v4-pro, deepseek-v4-flash, or a deepseek-prefixed id)"
            ))
        });
    }
    Ok(trimmed.to_string())
}

pub(crate) fn configured_model_for_role_or_type(
    runtime: &SubAgentRuntime,
    role: Option<&str>,
    agent_type: &SubAgentType,
) -> Result<Option<String>, ToolError> {
    let mut keys = Vec::new();
    if let Some(role) = role.map(str::trim).filter(|role| !role.is_empty()) {
        keys.push(role.to_ascii_lowercase());
    }
    keys.push(agent_type.as_str().to_string());
    keys.push("default".to_string());

    for key in keys {
        if let Some(model) = runtime.role_models.get(&key) {
            return normalize_requested_subagent_model(
                model,
                &format!("subagents.{key}.model"),
                runtime.api_provider,
            )
            .map(Some);
        }
    }
    Ok(None)
}

/// The executor id a child of `agent_type` builds its turn with: the
/// `[subagents.executors]` override for its type when present, else the
/// session's selection. Keys are agent-type names (`SubAgentType::as_str`);
/// role names are not consulted — the executor is typed to the loop shape,
/// and a spawn's `role` input has already resolved into the agent type by
/// the time the turn spec is built.
pub(crate) fn configured_executor_for_type(
    runtime: &SubAgentRuntime,
    agent_type: &SubAgentType,
) -> String {
    runtime
        .executor_overrides
        .get(agent_type.as_str())
        .cloned()
        .unwrap_or_else(|| runtime.turn_executor.clone())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SubAgentResolvedRoute {
    pub(crate) model: String,
    pub(crate) reasoning_effort: Option<String>,
}

pub(crate) async fn resolve_subagent_assignment_route(
    runtime: &SubAgentRuntime,
    configured_model: Option<String>,
    prompt: &str,
    agent_type: &SubAgentType,
) -> SubAgentResolvedRoute {
    if matches!(agent_type, SubAgentType::ToolAgent) {
        return tool_agent_route(runtime);
    }

    let explicit_model = configured_model.is_some();
    let mut route = fallback_subagent_assignment_route(runtime, configured_model, prompt);

    let router_ran = should_use_subagent_router(runtime);
    let router_outcome = if router_ran {
        subagent_model_router(runtime, prompt).await
    } else {
        Ok(None)
    };
    // The only place sub-agent routing quality can be diagnosed — a
    // misconfigured router_model, the 4s timeout, or malformed JSON all
    // used to degrade to the heuristic with zero trace. The skipped case
    // is logged separately so a fixed-model session doesn't read as a
    // router call that came back empty.
    if router_ran {
        match &router_outcome {
            Err(e) => tracing::warn!(
                target: "codesmith_subagent_router",
                "sub-agent model router failed; falling back to heuristic: {e}"
            ),
            Ok(None) => tracing::debug!(
                target: "codesmith_subagent_router",
                "sub-agent model router returned no recommendation; using heuristic"
            ),
            Ok(Some(_)) => {}
        }
    } else {
        tracing::debug!(
            target: "codesmith_subagent_router",
            "sub-agent model router skipped (model mode fixed); using heuristic"
        );
    }
    if let Ok(Some(recommendation)) = router_outcome {
        if runtime.auto_model && !explicit_model {
            route.model = runtime
                .auto_route
                .tier_models
                .as_ref()
                .map(|pair| pair.get(recommendation.tier).to_string())
                .unwrap_or_else(|| runtime.model.clone());
        }
        if runtime.reasoning_effort_auto {
            route.reasoning_effort = recommendation
                .reasoning_effort
                .map(|effort| effort.as_setting().to_string())
                .or(route.reasoning_effort);
        }
    }

    route
}

fn tool_agent_route(runtime: &SubAgentRuntime) -> SubAgentResolvedRoute {
    // Quick interactive tool work runs on the light tier of the active
    // provider (historically hardcoded to deepseek-v4-flash, which errored
    // on non-DeepSeek providers). Providers without a light model resolve
    // it to their heavy default or the main model via the tier pair; with
    // no pair configured (embedders/tests) it is the main model directly.
    SubAgentResolvedRoute {
        model: runtime
            .auto_route
            .tier_models
            .as_ref()
            .map(|pair| pair.get(crate::config::ModelTier::Light).to_string())
            .unwrap_or_else(|| runtime.model.clone()),
        reasoning_effort: Some("off".to_string()),
    }
}

fn should_use_subagent_router(runtime: &SubAgentRuntime) -> bool {
    runtime.auto_model
}

fn fallback_subagent_assignment_route(
    runtime: &SubAgentRuntime,
    configured_model: Option<String>,
    prompt: &str,
) -> SubAgentResolvedRoute {
    let model = if let Some(model) = configured_model {
        model
    } else if runtime.auto_model {
        let tier = crate::interactive::commands::auto_route::auto_model_heuristic_tier(
            prompt,
            runtime.auto_route.cost_saving,
        );
        runtime
            .auto_route
            .tier_models
            .as_ref()
            .map(|pair| pair.get(tier).to_string())
            .unwrap_or_else(|| runtime.model.clone())
    } else {
        runtime.model.clone()
    };

    let reasoning_effort = if runtime.reasoning_effort_auto {
        let effort = match crate::auto_reasoning::select(false, prompt) {
            crate::app_state::ReasoningEffort::Low | crate::app_state::ReasoningEffort::Medium => {
                crate::app_state::ReasoningEffort::High
            }
            other => other,
        };
        Some(effort.as_setting().to_string())
    } else {
        runtime.reasoning_effort.clone()
    };

    SubAgentResolvedRoute {
        model,
        reasoning_effort,
    }
}

async fn subagent_model_router(
    runtime: &SubAgentRuntime,
    prompt: &str,
) -> Result<Option<crate::interactive::commands::auto_route::AutoRouteRecommendation>> {
    if cfg!(test) {
        return Ok(None);
    }

    // The classifier brain. Quality-first default: the heavy tier on the
    // runtime's main client decides the least sufficient worker — a
    // misrouted child wastes the whole assignment. `[auto] cost_saving`
    // restores the cheap `[utility_model]` brain. (Both paths previously
    // pinned to deepseek-v4-flash, which errored — and silently fell back
    // to the heuristic — on non-DeepSeek providers.)
    let (client, model) = if let Some(router_model) = runtime.auto_route.router_model.clone() {
        (runtime.client.clone(), router_model)
    } else if runtime.auto_route.cost_saving {
        // Mirror the main-turn brain (auto_route_model_recommendation):
        // cheap `[utility_model]` when present, else the main client's own
        // model — falling to the heavy tier here would invert the
        // cost-saving opt-in for every sub-agent spawn.
        match runtime.context.utility_llm.as_ref() {
            Some(utility) => (utility.client.clone(), utility.model.clone()),
            None => (runtime.client.clone(), runtime.client.model().to_string()),
        }
    } else {
        (
            runtime.client.clone(),
            runtime
                .auto_route
                .tier_models
                .as_ref()
                .map(|pair| pair.get(crate::config::ModelTier::Heavy).to_string())
                .unwrap_or_else(|| runtime.client.model().to_string()),
        )
    };

    let request = MessageRequest {
        model,
        messages: vec![Message {
            role: "user".to_string(),
            content: vec![ContentBlock::Text {
                text: subagent_router_prompt(runtime, prompt),
                cache_control: None,
            }],
        }],
        max_tokens: 96,
        system: Some(SystemPrompt::Text(subagent_router_system_prompt(runtime))),
        tools: None,
        tool_choice: None,
        metadata: None,
        thinking: None,
        reasoning_effort: Some("off".to_string()),
        stream: Some(false),
        temperature: Some(0.0),
        top_p: None,
    };

    let response =
        tokio::time::timeout(Duration::from_secs(4), client.create_message(request)).await??;
    Ok(
        crate::interactive::commands::auto_route::parse_auto_route_recommendation(
            &message_response_text(&response.content),
        ),
    )
}

const SUBAGENT_ROUTER_SYSTEM_PROMPT: &str = "\
You are the codesmith sub-agent routing manager. Return only compact JSON: \
{\"tier\":\"light|heavy\",\"thinking\":\"off|high|max\"}. \
Treat each child assignment like a customer request entering a team queue: decide the least \
sufficient worker tier and thinking budget for that assignment. Do not treat being a sub-agent as \
important by itself. Use the light tier for trivial, read-only, status, lookup, or single-step work. \
Use the heavy tier for coding, debugging, release work, multi-file changes, security, architecture, \
high-risk decisions, ambiguous requests, or work likely to need tool-call judgment. Use thinking \
off for trivial no-tool work, high for ordinary reasoning, and max only for hard, risky, \
multi-step, uncertain, or tool-heavy work.";

/// The router's system prompt. Under `[auto] cost_saving` the main-turn
/// addendum is appended — the base prompt's bias is quality-first ("heavy
/// for ambiguous"), which silently defeated the cost opt-in on the
/// sub-agent path while the main turn routed the same ambiguity to light.
fn subagent_router_system_prompt(runtime: &SubAgentRuntime) -> String {
    let mut system = SUBAGENT_ROUTER_SYSTEM_PROMPT.to_string();
    if runtime.auto_route.cost_saving {
        system.push_str(
            crate::interactive::commands::auto_route::AUTO_MODEL_ROUTER_COST_SAVING_ADDENDUM,
        );
    }
    system
}

fn subagent_router_prompt(runtime: &SubAgentRuntime, prompt: &str) -> String {
    format!(
        "Parent selected model mode: {}\nParent selected thinking mode: {}\n\nSub-agent assignment:\n{}\n\nReturn JSON only.",
        if runtime.auto_model { "auto" } else { "fixed" },
        if runtime.reasoning_effort_auto {
            "auto"
        } else {
            runtime
                .reasoning_effort
                .as_deref()
                .unwrap_or("provider-default")
        },
        truncate_subagent_router_prompt(prompt, 4_000)
    )
}

fn truncate_subagent_router_prompt(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out = text.chars().take(max_chars).collect::<String>();
    out.push_str("\n[truncated]");
    out
}

fn message_response_text(blocks: &[ContentBlock]) -> String {
    let mut out = String::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text, .. } => {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
            ContentBlock::Thinking { thinking } => {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(thinking);
            }
            _ => {}
        }
    }
    out
}

fn parse_optional_subagent_model(
    input: &Value,
    key: &str,
    api_provider: Option<crate::config::ApiProvider>,
) -> Result<Option<String>, ToolError> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            normalize_requested_subagent_model(value, key, api_provider).map(Some)
        }
        Some(_) => Err(ToolError::invalid_input(format!("{key} must be a string"))),
    }
}

/// Extract an optional `cwd: String` from spawn input and convert to a
/// `PathBuf`. Empty / absent → `None`. Workspace-boundary check happens
/// at spawn time (the parent's workspace is known there, not here).
fn parse_optional_cwd(input: &Value) -> Result<Option<PathBuf>, ToolError> {
    let raw = input.get("cwd").and_then(|v| v.as_str()).map(str::trim);
    match raw {
        None | Some("") => Ok(None),
        Some(s) => Ok(Some(PathBuf::from(s))),
    }
}

fn parse_assign_request(input: &Value) -> Result<AssignRequest, ToolError> {
    let agent_id = input
        .get("agent_id")
        .or_else(|| input.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| ToolError::missing_field("agent_id"))?
        .to_string();
    let objective = optional_input_str(input, &["objective"]).map(str::to_string);
    let role = optional_input_str(input, &["role", "agent_role"])
        .map(|role| {
            normalize_role_alias(role).ok_or_else(|| {
                ToolError::invalid_input(format!(
                    "Invalid role alias '{role}'. Use: worker, explorer, awaiter, default"
                ))
            })
        })
        .transpose()?
        .map(str::to_string);
    let message = parse_optional_text_or_items(input, &["message", "input"], "items")?;
    // Validated for compatibility; every input is delivered in order.
    optional_bool(input, "interrupt", true)?;

    if objective.is_none() && role.is_none() && message.is_none() {
        return Err(ToolError::invalid_input(
            "Provide at least one of objective, role/agent_role, message/input, or items"
                .to_string(),
        ));
    }

    Ok(AssignRequest {
        agent_id,
        objective,
        role,
        message,
    })
}

fn normalize_role_alias(input: &str) -> Option<&'static str> {
    match input.to_ascii_lowercase().as_str() {
        "default" => Some("default"),
        "worker" | "general" => Some("worker"),
        "explorer" | "explore" => Some("explorer"),
        "awaiter" | "plan" | "planner" => Some("awaiter"),
        "tool-agent" | "tool_agent" | "toolagent" | "executor" | "execution" | "fin" => {
            Some("tool_agent")
        }
        _ => None,
    }
}

fn build_assignment_prompt(
    prompt: &str,
    assignment: &SubAgentAssignment,
    agent_type: &SubAgentType,
) -> String {
    let role = assignment.role.as_deref().unwrap_or("default");
    format!(
        "Assignment metadata:\n- objective: {}\n- role: {}\n- resolved_type: {}\n\nTask:\n{}",
        assignment.objective,
        role,
        agent_type.as_str(),
        prompt
    )
}

// === Tool Registry Helpers ===

/// Per-sub-agent tool registry.
///
/// Two modes:
/// - **Full inheritance** (`allowed_tools = None`): the child sees the same
///   tool surface as the parent's Agent mode — every tool family including
///   `with_subagent_tools` (so it can recurse). Approval-gated tools are
///   callable only when the parent runtime is auto-approved or, for explicit
///   write-capable roles (`implementer`, `custom`), when the tool's approval
///   requirement is `Suggest`.
/// - **Explicit narrow** (`allowed_tools = Some(list)`): legacy / Custom
///   path. The registry still builds the full surface, but only the listed
///   tool names are visible to the model and callable.
///
/// [`into_surface`](Self::into_surface) hands the result to the shared turn
/// loop: every tool behind the [`DelegationPolicy`] gate, plus the
/// model-visible catalog.
struct SubAgentToolRegistry {
    /// `None` → full inheritance (no allowlist filter applied). `Some(list)` →
    /// only the listed tools are visible to the model and callable.
    allowed_tools: Option<Vec<String>>,
    auto_approve: bool,
    /// The role/type of the sub-agent that this registry belongs to. Used to
    /// decide whether `Suggest`-level tools (write/edit/patch) may run inside
    /// the child without the parent runtime being auto-approved (#1828, #1833).
    agent_type: SubAgentType,
    registry: ToolRegistry,
    /// Mirror of the runtime's capability-manifest disabled names — kept
    /// only to attribute them in the unavailable-tools spawn error (the
    /// enforcement itself is the registry removal in `new`).
    capability_disabled: std::collections::HashSet<String>,
    /// Names an `explore` spawn requested that read-only enforcement refuses.
    /// Non-empty fails the spawn (`refused_non_read_only_tools`).
    refused_non_read_only: Vec<String>,
    /// Where a path-access question goes, when a host is wired (see
    /// [`PathAsk`]). `None` ⇒ the child cannot ask and out-of-workspace calls
    /// keep failing on their own path check.
    path_ask: Option<PathAsk>,
    /// The worker's own ticket, when this registry belongs to a direct
    /// coordinator child: `(store, agent_id)`. Drives the mandate guard —
    /// a closed ticket's worker has every tool call refused.
    ticket: Option<(crate::coordinator::SharedTicketStore, String)>,
}

/// The child's end of the parent's path-access channel: the parent's event
/// channel (where the question surfaces), the shared router (where the answer
/// is routed back by ask id), the child's cancel token, and the context whose
/// live trust list an approval is written into — the same list the parent
/// holds, so one grant covers both.
#[derive(Clone)]
struct PathAsk {
    event_tx: Option<mpsc::Sender<Event>>,
    router: std::sync::Arc<crate::core::engine::ApprovalRouter>,
    cancel_token: CancellationToken,
    context: ToolContext,
    /// The child's own journal, so the question and decision stay on the
    /// child session record (the parent's transcript still just gets the
    /// ordinary approval prompt).
    journal: Option<Arc<dyn codesmith_agent_runtime::child_journal::ChildSessionJournal>>,
}

/// How long a child waits for the user to answer a path-access question.
/// Mirrors the runtime host's approval timeout: the REPL only pumps events
/// while a turn is running, so a child that asks while the session sits idle
/// would otherwise wait forever.
const PATH_ASK_TIMEOUT: Duration = Duration::from_secs(300);

/// Whether `name` is in the read-only set read off the child registry.
fn is_read_only_name(read_only: &[String], name: &str) -> bool {
    read_only.iter().any(|allowed| allowed == name)
}

impl SubAgentToolRegistry {
    /// §F5b/§F5d — build the sub-agent's OWN `ToolRegistry` fresh from the
    /// built-in agent surface ("the full agent surface — same as the
    /// parent's Agent mode"). The sub-agent does **not** clone the parent's
    /// `ToolRegistry` `Arc`s. Since 5b it mounts this agent type's
    /// **extension-tool view** off `runtime.extension_runner`
    /// ([`register_extension_tools_scoped`]): global + `AgentType(as_str)`
    /// registrations, minus restrictions, minus dylib-origin tools.
    ///
    /// §4b invariant (5b restatement): a sub-agent still never holds a
    /// dylib `Arc`. That exclusion is now per-ORIGIN, not per-surface —
    /// dylib registrations are filtered here
    /// ([`ExtensionRunner::mountable_tools_for_subagents`]) and skipped by
    /// the child turn's scoped dispatch, because a detached background
    /// child can outlive a reload's two-phase `Library` drop (§F5d T4's
    /// safety argument covers the main-turn executor only). Script /
    /// compiled-in contributions hold statically linked code or retained
    /// ASTs and mount freely. The tools mounted here emit at the same
    /// scope (`SubAgentRuntime::dispatch_scope`), so a tool's own
    /// lifecycle events (the `workflow` family) obey the rule too. The
    /// regression tests `subagent_ext_tool_origin_tiering` and
    /// `workflow_events_from_a_child_dispatch_at_its_scope` lock this.
    fn new(
        mut runtime: SubAgentRuntime,
        agent_type: SubAgentType,
        explicit_allowed_tools: Option<Vec<String>>,
        todo_list: SharedTodoList,
        plan_state: SharedPlanState,
    ) -> Self {
        // Build the full agent surface — same as the parent's Agent mode.
        // Children inherit shell, file, patch, search, web, git, diagnostics,
        // review, RLM, sub-agent management (so grandchildren can spawn),
        // plus per-child fresh todo/plan state.
        let context = runtime.context.clone();
        let mut explicit_allowed_tools = explicit_allowed_tools;
        // The caller's own request, before the memory/mailbox names appended
        // below: only a *requested* non-read-only tool is a loud refusal.
        let requested_tools = explicit_allowed_tools.clone();
        if context.agent_memory_dir.is_some()
            && let Some(list) = explicit_allowed_tools.as_mut()
        {
            for tool in [
                "agent_memory_read",
                "agent_memory_write",
                "agent_memory_edit",
            ] {
                if !list.iter().any(|name| name == tool) {
                    list.push(tool.to_string());
                }
            }
        }
        if context.runtime.team_sender.is_some()
            && let Some(list) = explicit_allowed_tools.as_mut()
            && !list.iter().any(|name| name == "send_message")
        {
            list.push("send_message".to_string());
        }
        // restrictToSubset (Plan 04 / finding F4): propagate THIS agent's
        // effective tool set as the subset basis for its grandchildren. The
        // `runtime` clone handed to the builder below (and thus to the
        // spawn-tool family) carries this value, so a grandchild's
        // `build_allowed_tools` intersects its request with THIS set. `None`
        // (full inheritance / unrestricted parent) → `None` basis, so
        // grandchildren may inherit full; `Some(set)` → grandchildren are
        // bounded to `set`. The escape hatch disables subset enforcement
        // entirely (legacy v0.6.6 full inheritance). The parent's basis that
        // constrained THIS child was already consumed by `build_allowed_tools`
        // at spawn entry, so overwriting it here is safe.
        runtime.child_subset_basis = if runtime.inherit_full_registry {
            None
        } else {
            explicit_allowed_tools.clone()
        };
        // This agent's own tools emit at its agent-type scope (5b): the
        // runtime clone handed to the builder carries it, so a `workflow`
        // run issued by this child never reaches dylib-origin handlers —
        // the same scoped dispatch its own turn uses.
        runtime.dispatch_scope =
            codesmith_agent::extension::Scope::AgentType(agent_type.as_str().to_string());
        let mut registry = ToolRegistryBuilder::new().with_full_agent_surface(
            Some(runtime.client.clone()),
            runtime.model.clone(),
            runtime.manager.clone(),
            runtime.clone(),
            runtime.allow_shell,
            todo_list,
            plan_state,
            // The child's own spawn-family tools emit `SessionBeforeFork`
            // through it, so grandchildren forks stay vetoable. (This
            // builder slot is the veto carrier; the ext-tool mount happens
            // after `build()` below — 5b.)
            runtime.extension_runner.clone(),
        );
        if matches!(agent_type, SubAgentType::Team)
            && let Some(team_context) = context.runtime.team_context.clone()
        {
            registry = registry.with_send_message_tool(team_context);
        }

        if let Some(pool) = runtime.mcp_pool.as_ref() {
            registry = registry.with_mcp_tools(std::sync::Arc::clone(pool));
        }

        let capability_disabled = runtime.capability_disabled_tools.clone();
        // The context outlives the registry build below (which consumes a
        // clone) as the grant target for an approved path.
        let ask_context = context.clone();
        let mut registry = registry.build(context);
        // 5b — mount this agent type's extension-tool view (global ∪
        // scoped overlay, minus restrictions, minus dylib-origin tools).
        // BEFORE the capability-manifest removal and read-only narrowing
        // below, so those origin-agnostic filters govern ext tools too.
        if let Some(runner) = runtime.extension_runner.as_ref() {
            codesmith_agent_runtime::tools::extension::register_extension_tools_scoped(
                &mut registry,
                runner,
                &codesmith_agent::extension::Scope::AgentType(agent_type.as_str().to_string()),
            );
            // Mod replacements (general-agent pattern d) — the sub-agent-safe view
            // (dylib-origin excluded), applied after the ext-tool mount so a
            // replacement may also wrap an extension tool, and before the
            // capability removal / read-only narrowing so those filters
            // govern the wrapped entry through its incumbent metadata.
            // Parent and child thereby see the same implementation for a
            // replaced tool.
            codesmith_agent_runtime::tools::replacement::apply_extension_tool_replacements_for_subagents(
                &mut registry,
                runner,
            );
        }
        // Capability manifest (composition layer, slice 2b): the same
        // session-level selection the main turn applies in
        // `build_turn_dispatcher`. Registry-level removal keeps it
        // origin-agnostic — builtins, MCP adapters, and the extension
        // tools mounted just above all live in this map — and makes a
        // disabled tool neither visible
        // (`tools_for_model`) nor executable (`execute`).
        for name in &capability_disabled {
            if registry.remove_tool(name) {
                tracing::info!(
                    target: "codesmith_capabilities",
                    "tool '{name}' disabled by capability manifest (sub-agent registry)"
                );
            } else {
                tracing::debug!(
                    target: "codesmith_capabilities",
                    "capability manifest disables '{name}' but no such sub-agent tool"
                );
            }
        }

        // The `explore` type is the read-only investigator the prompts point
        // at for parallel sweeps — "fast exploration - read-only tools for
        // codebase search" (`agent_runtime::subagent`, `docs/SUBAGENTS.md`).
        // A runtime marked `children_read_only` (Plan mode) extends the same
        // rule to every type. Either way the set is read off the child's own
        // registry capabilities instead of trusting the caller: a new read-only
        // tool joins automatically, a new write tool cannot. The narrowing also
        // drops `agent_open` (`ExecutesCode`), so a read-only child stays a
        // leaf — nothing downstream can re-expand its surface.
        let mut refused_non_read_only: Vec<String> = Vec::new();
        if matches!(agent_type, SubAgentType::Explore) || runtime.children_read_only {
            let read_only: Vec<String> = registry
                .names()
                .into_iter()
                .filter(|name| {
                    registry
                        .get(name)
                        .is_some_and(|tool| tool.capabilities().contains(&ToolCapability::ReadOnly))
                })
                .map(str::to_string)
                .collect();
            // A *requested* tool that exists but is not read-only is a caller
            // error: recorded here, reported at spawn entry so the spawn fails
            // instead of quietly dropping it. A name that does not exist at all
            // stays out of this list — `unavailable_allowed_tools` already
            // reports it, and a typo should keep saying "unavailable".
            if let Some(requested) = requested_tools.as_ref() {
                refused_non_read_only = requested
                    .iter()
                    .filter(|name| registry.contains(name) && !is_read_only_name(&read_only, name))
                    .cloned()
                    .collect();
            }
            // Names this constructor appended for its own features
            // (agent-memory writes, send_message) are dropped in silence —
            // an explore child is not a memory writer, and there is no caller
            // to correct.
            explicit_allowed_tools = Some(match explicit_allowed_tools.take() {
                Some(list) => list
                    .into_iter()
                    .filter(|name| {
                        // Unregistered names survive so the spawn reports them
                        // as unavailable rather than as refused write tools.
                        !registry.contains(name) || is_read_only_name(&read_only, name)
                    })
                    .collect(),
                // `None` meant "no filter = full surface"; for explore that
                // becomes the read-only surface.
                None => read_only.clone(),
            });
        }

        // Router/Worker (coordinator lineage): a direct coordinator child
        // carries its ticket on the registry — `ticket_report` registers on
        // its surface, and the delegation policy refuses tool calls once
        // the ticket is closed (the mandate guard). `run_subagent` set
        // `runtime.parent_agent_id` to THIS child's id just before this
        // call; spawn_depth 1 means the coordinator's main turn spawned it.
        // Grandchildren and non-coordinator children carry `None`.
        let ticket = match (&runtime.ticket_store, runtime.parent_agent_id.clone()) {
            (Some(store), Some(own_id)) if runtime.spawn_depth == 1 => {
                let store = Arc::clone(store);
                registry.register(Arc::new(crate::coordinator::tools::TicketReportTool::new(
                    Arc::clone(&store),
                    own_id.clone(),
                    runtime.parent_completion_tx.clone(),
                )));
                Some((store, own_id))
            }
            _ => None,
        };

        Self {
            allowed_tools: explicit_allowed_tools,
            auto_approve: runtime.context.auto_approve,
            agent_type,
            registry,
            capability_disabled,
            refused_non_read_only,
            path_ask: runtime.approval_router.as_ref().map(|router| PathAsk {
                event_tx: runtime.event_tx.clone(),
                router: std::sync::Arc::clone(router),
                cancel_token: runtime.cancel_token.clone(),
                context: ask_context,
                journal: runtime.child_journal.clone(),
            }),
            ticket,
        }
    }

    /// Whether `name` is disabled by the session capability manifest (used
    /// to attribute spawn failures — the config, not the spawn request, is
    /// what needs fixing).
    fn is_capability_disabled(&self, name: &str) -> bool {
        self.capability_disabled.contains(name)
    }

    /// Names this spawn asked for that the `explore` type cannot have — or
    /// that any type cannot have under a read-only runtime (plan mode). Empty
    /// for every other case. Reported at spawn entry so an unenforceable
    /// request fails loudly instead of running with a narrowed toolset.
    fn refused_non_read_only_tools(&self) -> &[String] {
        &self.refused_non_read_only
    }

    /// The tools a spawn type never gets — left out of its catalog, and
    /// refused at dispatch when the model calls one anyway (a forked child
    /// sees the parent's calls and can imitate them).
    fn excluded_spawn_tools(agent_type: &SubAgentType) -> &'static [&'static str] {
        match agent_type {
            // Review and tool-executor agents should not spawn or manage
            // sub-agents recursively (#1489, fast-lane executor).
            SubAgentType::Review => &[
                "agent_spawn",
                "agent_open",
                "agent_run",
                "agent_eval",
                "agent_close",
            ],
            SubAgentType::ToolAgent => &[
                "agent_spawn",
                "agent_open",
                "agent_run",
                "agent_eval",
                "agent_close",
                "tool_agent",
                "rlm_open",
                "rlm_eval",
                "rlm_configure",
                "rlm_close",
            ],
            SubAgentType::CoordinatorWorker => WORKER_EXCLUDED_TOOLS,
            _ => &[],
        }
    }

    fn tools_for_model(&self, agent_type: &SubAgentType) -> Vec<Tool> {
        let disallowed = Self::excluded_spawn_tools(agent_type);
        let api_tools = self.registry.to_api_tools();
        let filtered = match &self.allowed_tools {
            None => api_tools,
            Some(list) => api_tools
                .into_iter()
                .filter(|tool| list.contains(&tool.name))
                .collect::<Vec<_>>(),
        };
        if disallowed.is_empty() {
            filtered
        } else {
            filtered
                .into_iter()
                .filter(|tool| !disallowed.contains(&tool.name.as_str()))
                .collect()
        }
    }

    fn unavailable_allowed_tools(&self) -> Vec<String> {
        match &self.allowed_tools {
            None => Vec::new(),
            Some(list) => list
                .iter()
                .filter(|name| !self.registry.contains(name))
                .cloned()
                .collect(),
        }
    }

    /// The child's tool surface for the shared turn loop: every registered
    /// tool behind one [`DelegationPolicy`] gate (so a hidden, refused or
    /// out-of-workspace call fails, or asks, exactly as it always has), and
    /// the model-visible catalog ([`Self::tools_for_model`]).
    fn into_surface(self, agent_id: &str) -> ChildToolSurface {
        let catalog = self.tools_for_model(&self.agent_type);
        let policy = Arc::new(DelegationPolicy {
            agent_id: agent_id.to_string(),
            agent_type: self.agent_type,
            allowed_tools: self.allowed_tools,
            auto_approve: self.auto_approve,
            path_ask: self.path_ask,
            asks: std::sync::atomic::AtomicU64::new(0),
            ticket: self.ticket,
        });
        let mut delegated = ToolRegistry::new(self.registry.context().clone());
        for inner in self.registry.all() {
            delegated.register(Arc::new(DelegatedTool {
                inner,
                policy: Arc::clone(&policy),
            }));
        }
        ChildToolSurface {
            tool_set: Arc::new(delegated.to_framework_tool_set()),
            dispatcher: Arc::new(delegated),
            catalog,
        }
    }
}

/// The trust envelope a parent hands its child (general agent: delegation narrows the
/// envelope, never the loop). The shared turn loop never asks the user on a
/// child's behalf — every [`DelegatedTool`] reports `Auto` — so this gate
/// decides instead, before the call runs: the child's allowlist, the
/// approval delegation by role, the terminal-takeover refusal, and the
/// out-of-workspace path question routed to the parent's UI.
struct DelegationPolicy {
    agent_id: String,
    /// Decides whether `Suggest`-level tools (write/edit/patch) may run
    /// without the parent being auto-approved (#1828, #1833).
    agent_type: SubAgentType,
    /// `None` = every registered tool; `Some(list)` = only the listed ones.
    allowed_tools: Option<Vec<String>>,
    auto_approve: bool,
    path_ask: Option<PathAsk>,
    /// Distinguishes one ask from the next, so a repeated call for the same
    /// path is a fresh question with a fresh id.
    asks: std::sync::atomic::AtomicU64,
    /// The coordinator mandate guard: when this worker's ticket is closed,
    /// every tool call is refused ("ended ticket; new work needs a new
    /// ticket"). `None` for non-coordinator children.
    ticket: Option<(crate::coordinator::SharedTicketStore, String)>,
}

impl DelegationPolicy {
    /// Whether this role is allowed to use `Suggest`-level tools (write_file,
    /// edit_file, apply_patch, ...) without the parent runtime being
    /// auto-approved. Read-only stances (`explore`, `plan`, `review`,
    /// `verifier`) stay blocked so they can't quietly mutate the workspace
    /// while a non-auto parent is delegating bounded investigation.
    /// `Required`-level tools (shell, etc.) still need parent auto-approve
    /// regardless of role (#1828, #1833).
    fn role_can_delegate_writes(agent_type: &SubAgentType) -> bool {
        matches!(agent_type, SubAgentType::Implementer | SubAgentType::Custom)
    }

    /// Whether a given tool name is permitted under this child's filter.
    /// `None` filter = everything permitted.
    fn is_tool_allowed(&self, name: &str) -> bool {
        // One list for the catalog and the gate: an excluded tool the
        // model calls anyway (a forked child saw it in the parent's
        // transcript) must not run.
        if SubAgentToolRegistry::excluded_spawn_tools(&self.agent_type).contains(&name) {
            return false;
        }
        match &self.allowed_tools {
            None => true,
            Some(list) => list.iter().any(|t| t == name),
        }
    }

    /// Admit one call of `spec` with `input`, or refuse it with the reason
    /// the child's model reads. An out-of-workspace path is the user's
    /// decision, not a dead end: a child has no prompt of its own, so the
    /// question goes to the parent's UI and the answer decides.
    async fn admit(
        &self,
        spec: &dyn ToolSpec,
        input: &Value,
        context: &ToolContext,
    ) -> Result<(), ToolError> {
        let name = spec.name();
        // Mandate guard (Router/Worker): a closed ticket withdraws the
        // worker's authorization — the check runs before the allowlist so
        // it governs every tool, `ticket_report` included.
        if let Some((store, ticket_id)) = &self.ticket
            && let Some(ended) = store
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_ended(ticket_id)
            && ended
        {
            return Err(ToolError::permission_denied(
                "Ticket ended; new work needs a new ticket. The coordinator closed this \
                 ticket's mandate — finish your reply and stop; do not retry tool calls.",
            ));
        }
        if !self.is_tool_allowed(name) {
            return Err(ToolError::permission_denied(format!(
                "Tool {name} not allowed for this sub-agent"
            )));
        }
        if !self.auto_approve {
            match spec.approval_requirement() {
                ApprovalRequirement::Auto => {}
                ApprovalRequirement::Suggest => {
                    // Write/edit/patch tools land here. Explicit
                    // write-capable roles (`implementer`, `custom`) may run them
                    // without parent auto-approve so that delegated work
                    // can actually land file changes; read-only roles still
                    // bounce so exploration/review/planning/verifier children
                    // can't mutate the workspace behind the parent's back.
                    if !Self::role_can_delegate_writes(&self.agent_type) {
                        return Err(ToolError::permission_denied(format!(
                            "Tool {name} requires approval and is not delegated to {role} sub-agents; rerun the parent with auto approval or pick a write-capable role",
                            role = self.agent_type.as_str()
                        )));
                    }
                }
                ApprovalRequirement::Required => {
                    return Err(ToolError::permission_denied(format!(
                        "Tool {name} requires approval and cannot run inside this sub-agent unless the parent session is auto-approved"
                    )));
                }
            }
        }
        reject_subagent_terminal_takeover(name, input)
            .map_err(|err| ToolError::permission_denied(err.to_string()))?;
        if let Some(path) = spec.escaped_path_for_input(input, context) {
            self.ask_path_access(name, &path).await?;
        }
        Ok(())
    }

    /// Ask the host for access to `path`, in the parent's prompt (the child
    /// itself has no UI). Approval grants the path in the shared live trust
    /// list, so the call that follows — and the parent turn asking for the
    /// same directory — both resolve it. Refusal returns an error the child's
    /// model can act on.
    async fn ask_path_access(&self, name: &str, path: &Path) -> Result<(), ToolError> {
        let Some(ask) = &self.path_ask else {
            // No host channel (embeds, tests): leave the refusal to the tool's
            // own path check, which names `/trust add` for the user.
            return Ok(());
        };
        let id = format!(
            "sub:{}:{}",
            self.agent_id,
            self.asks.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        if let Some(journal) = ask.journal.as_ref() {
            journal
                .record(ChildSessionEvent::ApprovalRequested {
                    id: id.clone(),
                    tool_name: name.to_string(),
                    path: path.to_path_buf(),
                })
                .await;
        }
        if let Some(tx) = &ask.event_tx {
            let _ = tx
                .send(Event::PathAccessRequired {
                    id: id.clone(),
                    tool_name: name.to_string(),
                    path: path.to_path_buf(),
                })
                .await;
        }
        let decision = match ask
            .router
            .wait_with_timeout(&id, Some(&ask.cancel_token), PATH_ASK_TIMEOUT)
            .await
        {
            Ok(Some(ApprovalDecision::Approved { .. }))
            | Ok(Some(ApprovalDecision::RetryWithPolicy { .. })) => {
                ask.context.grant_external_path(path.to_path_buf());
                Ok(())
            }
            Ok(Some(ApprovalDecision::Denied { .. })) => {
                Err(ToolError::permission_denied(format!(
                    "The user declined access to '{}' (outside the workspace, not trusted). \
                 Do not retry this call or ask for that path again.",
                    path.display()
                )))
            }
            // Nobody was there to answer (the parent's UI only prompts while a
            // turn is running). The path stays untrusted — say so rather than
            // letting the model treat silence as consent.
            Ok(None) => Err(ToolError::permission_denied(format!(
                "Timed out waiting for the user to allow access to '{}' (outside the workspace, \
                 not trusted). The path stays untrusted.",
                path.display()
            ))),
            Err(err) => Err(ToolError::permission_denied(format!(
                "Path access for '{}' was not decided ({err:?}); the path stays untrusted.",
                path.display()
            ))),
        };
        if let Some(journal) = ask.journal.as_ref() {
            journal
                .record(ChildSessionEvent::ApprovalDecided {
                    id,
                    allowed: decision.is_ok(),
                })
                .await;
        }
        decision
    }
}

/// One tool on a child's surface: the inner spec, gated by the child's
/// [`DelegationPolicy`]. Metadata is the inner spec's, except that the
/// loop is told every call is approval-free and names no escaped path —
/// the child never prompts through the loop; `execute` admits (or refuses,
/// or asks about the path) itself, then runs the inner spec under its own
/// bounds (the same self-managed execution limits — e.g. `exec_shell`'s
/// `timeout_ms` — the main turn's tools have; no blanket delegated-call
/// cap). Cancellation through the context's token stops a long call.
struct DelegatedTool {
    inner: Arc<dyn ToolSpec>,
    policy: Arc<DelegationPolicy>,
}

#[async_trait]
impl ToolSpec for DelegatedTool {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn input_schema(&self) -> Value {
        self.inner.input_schema()
    }

    fn output_schema(&self) -> Value {
        self.inner.output_schema()
    }

    fn validate_input(&self, input: &Value, context: &ToolContext) -> Result<(), ToolError> {
        self.inner.validate_input(input, context)
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        self.inner.capabilities()
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    fn approval_requirement_for_input(
        &self,
        _input: &Value,
        _context: &ToolContext,
    ) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    fn escaped_path_for_input(&self, _input: &Value, _context: &ToolContext) -> Option<PathBuf> {
        None
    }

    fn is_sandboxable(&self) -> bool {
        self.inner.is_sandboxable()
    }

    fn is_read_only(&self) -> bool {
        self.inner.is_read_only()
    }

    fn is_destructive(&self, input: &Value) -> bool {
        self.inner.is_destructive(input)
    }

    fn is_interactive(&self, input: &Value) -> bool {
        self.inner.is_interactive(input)
    }

    fn supports_parallel(&self) -> bool {
        self.inner.supports_parallel()
    }

    fn defer_loading(&self) -> bool {
        self.inner.defer_loading()
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        self.policy
            .admit(self.inner.as_ref(), &input, context)
            .await?;
        self.inner.execute(input, context).await
    }
}

fn reject_subagent_terminal_takeover(name: &str, input: &Value) -> Result<()> {
    let wants_interactive_shell = name == "exec_shell"
        && input
            .get("interactive")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    if wants_interactive_shell {
        return Err(anyhow!(
            "Sub-agents run in the background and cannot use exec_shell with interactive=true \
             because that would take over the parent terminal. Use non-interactive \
             exec_shell, background=true, tty=true, or task_shell_start instead."
        ));
    }
    Ok(())
}

/// Resolve the effective allowed-tools list for a child.
///
/// **Plan 04 / finding F4 (`restrictToSubset`).** A child's tool surface is a
/// *subset* of its parent's effective tools — children can never escalate
/// beyond what the parent exposes. Two inputs drive this:
/// - `parent_basis: Option<&[String]>` — the parent's effective tool-name set
///   (`None` = the parent exposes the full agent surface, so no constraint).
///   Threaded via `SubAgentRuntime::child_subset_basis`.
/// - `inherit_full_registry: bool` — the `[subagents] inherit_full_registry`
///   escape hatch. `true` restores the legacy v0.6.6 full-inheritance default
///   (no subset enforcement).
///
/// Returning `Ok(None)` means the child sees the same tool surface as the
/// parent's Agent mode — every family including `with_subagent_tools` so it
/// can recurse. The narrowing path (`Ok(Some(list))`) is used by:
/// - `Custom` agent types (which require an explicit list).
/// - Callers that pass `explicit_tools` (advanced / legacy use).
/// - A narrowed parent: when `parent_basis = Some(set)` and the child has no
///   explicit list, the child inherits `set` (it cannot re-expand to full).
///
/// `allow_shell = false` no longer narrows the tool LIST — the child's
/// registry simply doesn't register shell tools, which has the same
/// effect without papering over the parent's choice with a deny-list.
fn build_allowed_tools(
    agent_type: &SubAgentType,
    explicit_tools: Option<Vec<String>>,
    _allow_shell: bool,
    parent_basis: Option<&[String]>,
    inherit_full_registry: bool,
) -> Result<Option<Vec<String>>> {
    if let Some(tools) = explicit_tools {
        let mut deduped = Vec::new();
        for tool in tools {
            let name = tool.trim();
            if !name.is_empty() && !deduped.iter().any(|existing: &String| existing == name) {
                deduped.push(name.to_string());
            }
        }
        if matches!(agent_type, SubAgentType::Custom) && deduped.is_empty() {
            return Err(anyhow!(
                "Custom sub-agent requires a non-empty allowed_tools list"
            ));
        }
        // restrictToSubset: intersect the child's explicit request with the
        // parent's effective set so the child cannot call a tool the parent
        // lacks. Skipped under the legacy full-inheritance escape hatch.
        let effective = if inherit_full_registry {
            deduped
        } else {
            intersect_tool_names(deduped, parent_basis)
        };
        return Ok(Some(effective));
    }

    if matches!(agent_type, SubAgentType::Custom) {
        return Err(anyhow!(
            "Custom sub-agent requires a non-empty allowed_tools list"
        ));
    }

    // Default: full registry inheritance from the parent — UNLESS the parent
    // exposes a narrowed effective set (`child_subset_basis`), in which case
    // the child inherits THAT subset (restrictToSubset). The child still sees
    // the sub-agent management family whenever the parent's basis includes it,
    // so recursion is preserved wherever the parent can recurse. The escape
    // hatch restores unrestricted full inheritance.
    if !inherit_full_registry && let Some(basis) = parent_basis {
        return Ok(Some(basis.to_vec()));
    }
    Ok(None)
}

/// Intersect a child's requested tool names with the parent's effective set
/// (`child_subset_basis`). `None` basis = unrestricted parent → keep all
/// requested tools. `Some(set)` → keep only tools present in `set`, dropping
/// any the parent does not expose (no escalation).
fn intersect_tool_names(tools: Vec<String>, basis: Option<&[String]>) -> Vec<String> {
    match basis {
        None => tools,
        Some(set) => tools
            .into_iter()
            .filter(|name| set.iter().any(|b| b == name))
            .collect(),
    }
}

fn summarize_subagent_result(result: &SubAgentResult) -> String {
    match (&result.status, result.result.as_ref()) {
        (SubAgentStatus::Completed, Some(text)) => truncate_preview(text),
        (SubAgentStatus::Completed, None) => {
            "Completed (no final report text; transcript retained)".to_string()
        }
        (SubAgentStatus::Interrupted(error), _) => format!("Interrupted: {error}"),
        (SubAgentStatus::Cancelled, _) => "Cancelled".to_string(),
        (SubAgentStatus::Failed(error), _) => format!("Failed: {error}"),
        (SubAgentStatus::Running, _) => "Running".to_string(),
    }
}

fn subagent_status_name(status: &SubAgentStatus) -> &'static str {
    match status {
        SubAgentStatus::Running => "running",
        SubAgentStatus::Completed => "completed",
        SubAgentStatus::Interrupted(_) => "interrupted",
        SubAgentStatus::Failed(_) => "failed",
        SubAgentStatus::Cancelled => "cancelled",
    }
}

fn truncate_preview(text: &str) -> String {
    const MAX_LEN: usize = 240;
    if text.len() <= MAX_LEN {
        text.to_string()
    } else {
        format!("{}...", text.chars().take(MAX_LEN).collect::<String>())
    }
}

/// Tools excluded from worker sub-agents spawned by the coordinator.
/// Workers get full tool access except team management and
/// coordinator-specific tools.
pub const WORKER_EXCLUDED_TOOLS: &[&str] = &["team_create", "team_delete", "send_message"];

// === Tests ===

#[cfg(test)]
pub(crate) mod tests;
