//! Tool registry for managing and executing tools.
//!
//! The registry provides:
//! - Dynamic tool registration
//! - Tool lookup by name
//! - Conversion to API Tool format
//! - Filtering by capability
//!
//! This is the terminal-agnostic core: the `ToolRegistry` struct, its portable
//! execution/catalogue methods, and the fail-closed construction chokepoint
//! (`build_tool`). Host-coupled concerns (the builder, plugin/override loading,
//! the MCP adapter) live in the CLI's shim module.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use serde_json::Value;

use crate::hooks::HookHost;
use crate::models::Tool;
use crate::tool_dispatch::{ToolDispatcher, ToolMetadata};

use super::framework_adapter::ToolSpecAdapter;
use super::schema_sanitize;
use super::spec::{
    ApprovalRequirement, ToolCapability, ToolContext, ToolError, ToolResult, ToolSpec,
};

// === Types ===

pub struct ToolRegistry {
    tools: HashMap<String, Arc<dyn ToolSpec>>,
    context: ToolContext,
    /// Memoised serialised tool catalog. Rebuilt lazily on first
    /// `to_api_tools` call after a mutation; pinned across reads so the
    /// description and schema bytes stay byte-stable for DeepSeek's KV
    /// prefix cache. Invalidated on `register` / `remove` / `clear`.
    api_cache: OnceLock<Vec<Tool>>,
}

impl Clone for ToolRegistry {
    fn clone(&self) -> Self {
        let api_cache = OnceLock::new();
        if let Some(cached) = self.api_cache.get() {
            let _ = api_cache.set(cached.clone());
        }
        Self {
            tools: self.tools.clone(),
            context: self.context.clone(),
            api_cache,
        }
    }
}

impl ToolRegistry {
    /// Create a new empty registry with the given context.
    #[must_use]
    pub fn new(context: ToolContext) -> Self {
        Self {
            tools: HashMap::new(),
            context,
            api_cache: OnceLock::new(),
        }
    }

    /// Register a tool in the registry.
    ///
    /// Every registration flows through `build_tool`, the single
    /// fail-closed chokepoint: a tool whose name or schema cannot be
    /// resolved to a well-formed API definition is substituted with a
    /// `FailClosedTool` stub so a single malformed plugin/MCP tool can
    /// never 400 the whole request or panic mid-turn. Mirrors Claude
    /// Code's `buildTool` contract.
    pub fn register(&mut self, tool: Arc<dyn ToolSpec>) {
        let tool = build_tool(tool);
        let name = tool.name().to_string();
        if self.tools.insert(name.clone(), tool).is_some() {
            tracing::warn!("Overwriting existing tool: {}", name);
        }
        self.invalidate_api_cache();
    }

    /// Register multiple tools at once.
    pub fn register_all(&mut self, tools: Vec<Arc<dyn ToolSpec>>) {
        for tool in tools {
            self.register(tool);
        }
    }

    /// Get a tool by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Arc<dyn ToolSpec>> {
        self.tools.get(name).cloned()
    }

    /// Check if a tool exists.
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    /// Get all registered tool names.
    #[must_use]
    pub fn names(&self) -> Vec<&str> {
        self.tools.keys().map(std::string::String::as_str).collect()
    }

    /// Get the number of registered tools.
    #[must_use]
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.tools.len()
    }

    /// Check if the registry is empty.
    #[must_use]
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// Get all registered tools.
    #[must_use]
    pub fn all(&self) -> Vec<Arc<dyn ToolSpec>> {
        self.tools.values().cloned().collect()
    }

    /// Execute a tool by name with the given input.
    pub async fn execute(&self, name: &str, input: Value) -> Result<String, ToolError> {
        let tool = self
            .get(name)
            .ok_or_else(|| ToolError::not_available(format!("tool '{name}' is not registered")))?;

        let result = tool.execute(input, &self.context).await?;
        Ok(result.content)
    }

    /// Execute a tool by name, returning the full `ToolResult`.
    pub async fn execute_full(&self, name: &str, input: Value) -> Result<ToolResult, ToolError> {
        let tool = self
            .get(name)
            .ok_or_else(|| ToolError::not_available(format!("tool '{name}' is not registered")))?;

        tool.execute(input, &self.context).await
    }

    /// Execute a tool with an optional context override.
    ///
    /// This is used for retrying tools with elevated sandbox policies.
    /// After execution, large results are routed through the workshop (#548).
    pub async fn execute_full_with_context(
        &self,
        name: &str,
        input: Value,
        context_override: Option<&ToolContext>,
    ) -> Result<ToolResult, ToolError> {
        let tool = self
            .get(name)
            .ok_or_else(|| ToolError::not_available(format!("tool '{name}' is not registered")))?;

        let ctx = context_override.unwrap_or(&self.context);
        let result = tool.execute(input.clone(), ctx).await?;

        // Large-output routing (#548): if the result exceeds the threshold and
        // the caller did not request `raw=true`, synthesise via the workshop.
        let raw_bypass = input.get("raw").and_then(|v| v.as_bool()).unwrap_or(false);

        if let Some(router) = ctx.large_output_router.as_ref() {
            use crate::tools::large_output_router::{LargeOutputRouter, RouteDecision};
            match router.route(name, &result, raw_bypass) {
                RouteDecision::PassThrough => {}
                RouteDecision::Synthesise {
                    estimated_tokens,
                    threshold,
                } => {
                    // Live synthesis through the configured utility model
                    // (`[utility_model]`). The registry never builds a client
                    // itself — the engine injects the resolved handle — and
                    // every failure mode (no handle, timeout, transport
                    // error, empty answer) falls back to the truncation
                    // preview so tool execution is never blocked.
                    let synthesis = match ctx.utility_llm.as_ref() {
                        Some(utility) => {
                            LargeOutputRouter::synthesise_via_utility_llm(
                                utility,
                                name,
                                &result.content,
                                estimated_tokens,
                            )
                            .await
                        }
                        None => None,
                    }
                    .unwrap_or_else(|| truncated_preview(&result.content));

                    let wrapped = LargeOutputRouter::wrap_synthesis(
                        name,
                        &synthesis,
                        estimated_tokens,
                        threshold,
                    );
                    // The synthesis replaces the text, not the call's record:
                    // exit code and status are read after a replay, and the
                    // canonical value feeds the sub-agent summaries.
                    let ToolResult {
                        success,
                        canonical,
                        metadata,
                        ..
                    } = result;
                    let routed = ToolResult {
                        content: wrapped,
                        success,
                        canonical,
                        metadata,
                    };
                    tracing::debug!(
                        tool = name,
                        estimated_tokens,
                        threshold,
                        synthesised = ctx.utility_llm.is_some(),
                        "large-output routed through workshop"
                    );
                    return Ok(routed);
                }
            }
        }

        Ok(result)
    }

    /// Get the current tool context.
    #[must_use]
    pub fn context(&self) -> &ToolContext {
        &self.context
    }

    /// Build a framework-core [`codesmith_agent::tools::ToolSet`] by wrapping
    /// every registered `ToolSpec` in a [`ToolSpecAdapter`] that captures this
    /// registry's `ToolContext`.
    ///
    /// The framework `ToolSet` is the minimal registry the framework-core
    /// `AgentExecutor` drives (ROADMAP §E). Each adapter shares one
    /// `Arc<ToolContext>` cloned from this registry, so all tools see the same
    /// context. Wire defs are rebuilt by `ToolSet::to_api_tools` from the
    /// forwarded `name` / `description` / `input_schema` — the same
    /// `codesmith_agent::models::Tool` type this registry's `to_api_tools`
    /// produces (re-exported via `crate::models`).
    ///
    /// Approval / parallelism / defer-loading metadata on `ToolSpec` has no
    /// counterpart in the framework `Tool` and is intentionally not bridged
    /// here; the host keeps this registry's `ToolDispatcher` surface for those
    /// concerns.
    #[must_use]
    pub fn to_framework_tool_set(&self) -> codesmith_agent::tools::ToolSet {
        let context = Arc::new(self.context.clone());
        let mut set = codesmith_agent::tools::ToolSet::new();
        for spec in self.tools.values() {
            set.register(Arc::new(ToolSpecAdapter::new(
                spec.clone(),
                context.clone(),
            )));
        }
        set
    }

    /// Convert all tools to API Tool format for sending to the model.
    ///
    /// Output is sorted by tool name for **prefix-cache stability** (#263).
    /// Rust's `HashMap` uses a randomly-seeded hasher per process, so a raw
    /// `self.tools.values()` iteration emits tools in a different order on
    /// every `deepseek` launch, invalidating DeepSeek's KV prefix cache for
    /// every cross-session resume. Sorting here matches the way Claude Code
    /// stabilises its tool array (`assembleToolPool` in their reference).
    ///
    /// The serialised catalog is memoised on first call and pinned across
    /// reads so each tool's `description()` and `input_schema()` are sampled
    /// exactly once per registration. MCP adapters whose upstream description
    /// drifts on reconnect would otherwise rewrite the catalog mid-session
    /// and bust the prefix cache. The cache is invalidated on `register`,
    /// `remove`, and `clear`.
    #[must_use]
    pub fn to_api_tools(&self) -> Vec<Tool> {
        self.api_cache
            .get_or_init(|| self.build_api_tools())
            .clone()
    }

    fn build_api_tools(&self) -> Vec<Tool> {
        let mut tools: Vec<&Arc<dyn ToolSpec>> = self.tools.values().collect();
        tools.sort_by(|a, b| a.name().cmp(b.name()));
        tools
            .into_iter()
            .map(|tool| {
                let mut schema = tool.input_schema();
                schema_sanitize::sanitize(&mut schema);
                Tool {
                    tool_type: None,
                    name: tool.name().to_string(),
                    description: tool.description().to_string(),
                    input_schema: schema,
                    output_schema: Some(tool.output_schema()),
                    allowed_callers: Some(vec!["direct".to_string()]),
                    defer_loading: Some(tool.defer_loading()),
                    input_examples: None,
                    strict: None,
                    cache_control: None,
                }
            })
            .collect()
    }

    fn invalidate_api_cache(&mut self) {
        self.api_cache = OnceLock::new();
    }

    /// Convert tools to API Tool format with optional cache control on the last tool.
    #[must_use]
    pub fn to_api_tools_with_cache(&self, enable_cache: bool) -> Vec<Tool> {
        let mut tools = self.to_api_tools();
        if enable_cache && let Some(last) = tools.last_mut() {
            last.cache_control = Some(crate::models::CacheControl {
                cache_type: "ephemeral".to_string(),
            });
        }
        tools
    }

    /// Filter tools by capability.
    #[must_use]
    #[allow(dead_code)]
    pub fn filter_by_capability(&self, capability: ToolCapability) -> Vec<Arc<dyn ToolSpec>> {
        self.tools
            .values()
            .filter(|t| t.capabilities().contains(&capability))
            .cloned()
            .collect()
    }

    /// Get read-only tools.
    #[must_use]
    #[allow(dead_code)]
    pub fn read_only_tools(&self) -> Vec<Arc<dyn ToolSpec>> {
        self.tools
            .values()
            .filter(|t| t.is_read_only())
            .cloned()
            .collect()
    }

    /// Get tools that require approval.
    #[must_use]
    #[allow(dead_code)]
    pub fn approval_required_tools(&self) -> Vec<Arc<dyn ToolSpec>> {
        self.tools
            .values()
            .filter(|t| t.approval_requirement() == ApprovalRequirement::Required)
            .cloned()
            .collect()
    }

    /// Get tools that suggest approval.
    #[must_use]
    #[allow(dead_code)]
    pub fn approval_suggested_tools(&self) -> Vec<Arc<dyn ToolSpec>> {
        self.tools
            .values()
            .filter(|t| {
                matches!(
                    t.approval_requirement(),
                    ApprovalRequirement::Suggest | ApprovalRequirement::Required
                )
            })
            .cloned()
            .collect()
    }

    /// Update the context (e.g., when workspace changes).
    #[allow(dead_code)]
    pub fn set_context(&mut self, context: ToolContext) {
        self.context = context;
    }

    /// Get a mutable reference to the current context.
    #[must_use]
    #[allow(dead_code)]
    pub fn context_mut(&mut self) -> &mut ToolContext {
        &mut self.context
    }

    /// Remove a tool by name.
    #[must_use]
    #[allow(dead_code)]
    pub fn remove(&mut self, name: &str) -> Option<Arc<dyn ToolSpec>> {
        let removed = self.tools.remove(name);
        if removed.is_some() {
            self.invalidate_api_cache();
        }
        removed
    }

    /// Resolve a non-canonical tool name to a registered canonical name.
    ///
    /// Runs a deterministic ladder against the registered tool names:
    /// 1. Lowercase exact match.
    /// 2. Hyphens/spaces → underscores (read-file → read_file).
    /// 3. CamelCase → snake_case (ReadFile → read_file).
    /// 4. Strip trailing `_tool` / `-tool` suffix (twice).
    /// 5. Fuzzy match via simple prefix/suffix similarity.
    ///
    /// Returns `None` when no resolution is found (let the caller surface
    /// "Unknown tool").
    #[must_use]
    pub fn resolve(&self, requested: &str) -> Option<&str> {
        let names: Vec<&str> = self.tools.keys().map(String::as_str).collect();
        let lower = requested.to_lowercase();

        // 1. lowercase exact
        if let Some(n) = names.iter().find(|n| n.to_lowercase() == lower) {
            return Some(n);
        }
        // 2. hyphen/space → underscore
        let snaked = lower.replace(['-', ' '], "_");
        if let Some(n) = names.iter().find(|n| **n == snaked) {
            return Some(n);
        }
        // 3. CamelCase → snake_case
        let cc = to_snake_case(requested);
        if let Some(n) = names.iter().find(|n| **n == cc) {
            return Some(n);
        }
        // 4. strip _tool/-tool/tool suffix, twice
        let mut stripped = cc.clone();
        for _ in 0..2 {
            for suf in ["_tool", "-tool", "tool"] {
                if let Some(s) = stripped.strip_suffix(suf) {
                    stripped = s.to_string();
                    break;
                }
            }
        }
        if !stripped.is_empty()
            && let Some(n) = names.iter().find(|n| **n == stripped)
        {
            return Some(n);
        }
        // 5. fuzzy: simple prefix match (at least 3 chars)
        if lower.len() >= 3 {
            for n in &names {
                if n.len() >= 3 && (n.starts_with(&lower) || lower.starts_with(n)) {
                    return Some(n);
                }
            }
        }
        None
    }

    /// Clear all tools from the registry.
    #[allow(dead_code)]
    pub fn clear(&mut self) {
        self.tools.clear();
        self.invalidate_api_cache();
    }

    /// Remove a tool from the registry by name. Returns `true` if the tool
    /// was present and removed, `false` if no tool with that name existed.
    pub fn remove_tool(&mut self, name: &str) -> bool {
        let existed = self.tools.remove(name).is_some();
        if existed {
            self.invalidate_api_cache();
        }
        existed
    }
}

/// Convert CamelCase to snake_case.
fn to_snake_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for (i, ch) in s.chars().enumerate() {
        if ch.is_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

// === Fail-closed tool construction ===

/// Maximum length for a tool name. Mirrors the API tool-name ceiling so a
/// single over-long plugin name can never reject the whole request.
pub const MAX_TOOL_NAME_LEN: usize = 64;

/// Validate a tool at the registration chokepoint and substitute a
/// fail-closed stub if it is malformed.
///
/// This is CodeSmith's analogue of Claude Code's `buildTool`. A tool whose
/// name or input schema cannot be resolved to a well-formed API definition
/// is replaced by a [`FailClosedTool`] so the model still sees a stable,
/// API-legal tool slot but any execution attempt returns a safe error.
/// Without this, a single bad plugin/MCP tool definition would either
/// panic mid-turn or trigger a 400 that disables *every* tool for the rest
/// of the session.
///
/// Validation is intentionally minimal and semantics-preserving: deep
/// schema normalisation still happens in `build_api_tools` via
/// `schema_sanitize::sanitize`. Here we only reject shapes the API cannot
/// accept at all — a non-object root schema or a name that breaks the
/// `^[a-zA-Z0-9_-]{1,64}$` contract every chat-completions backend
/// enforces for `tools[].name`.
fn build_tool(tool: Arc<dyn ToolSpec>) -> Arc<dyn ToolSpec> {
    let name = tool.name();
    if !is_valid_tool_name(name) {
        tracing::warn!(
            tool = %name,
            reason = "invalid tool name",
            "tool failed construction; substituting fail-closed stub",
        );
        return Arc::new(FailClosedTool::new(name, "invalid tool name"));
    }
    let schema = tool.input_schema();
    if !is_valid_input_schema(&schema) {
        tracing::warn!(
            tool = %name,
            reason = "non-object input schema",
            "tool failed construction; substituting fail-closed stub",
        );
        return Arc::new(FailClosedTool::new(name, "invalid input schema"));
    }
    tool
}

/// A tool name must be a non-empty ASCII identifier of letters, digits,
/// `_`, or `-`, no longer than [`MAX_TOOL_NAME_LEN`]. This matches the
/// contract every chat-completions backend enforces for `tools[].name`.
pub fn is_valid_tool_name(name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_TOOL_NAME_LEN {
        return false;
    }
    name.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Coerce an arbitrary string into a valid tool name so a fail-closed stub
/// can still be keyed under something the API accepts. Invalid characters
/// collapse to `_`; an all-invalid or empty name falls back to
/// `fail_closed_tool`.
pub fn sanitize_tool_name(name: impl Into<String>) -> String {
    let mut s: String = name
        .into()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.len() > MAX_TOOL_NAME_LEN {
        s.truncate(MAX_TOOL_NAME_LEN);
    }
    if s.is_empty() {
        s.push_str("fail_closed_tool");
    }
    s
}

/// A tool's `input_schema` must be a JSON object — the API serialises it as
/// `{"type": "object", ...}`. A non-object root (`null`, array, string…)
/// would either be silently dropped or 400 the request.
fn is_valid_input_schema(schema: &Value) -> bool {
    schema.is_object()
}

/// Fail-closed placeholder substituted when a tool fails construction.
///
/// Keeps the (sanitised) tool name visible so the model-facing catalog
/// stays stable, advertises a permissive object schema, and refuses every
/// execution with a `NotAvailable` error describing the original failure.
/// Capabilities are conservatively `RequiresApproval` + `Network` so the
/// stub can never auto-execute in any mode — this generalises the stance
/// `McpToolAdapter::capabilities` already takes for unknown MCP tools.
pub(crate) struct FailClosedTool {
    name: String,
    reason: String,
}

impl FailClosedTool {
    pub(crate) fn new(name: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            name: sanitize_tool_name(name),
            reason: reason.into(),
        }
    }
}

/// Fallback synthesis for the large-output router (#548): a head-truncated
/// preview. Used when no utility model is configured or the synthesis call
/// fails. The full raw text is stored, but no tool reads that store — the
/// model's way back to it is the call's `raw=true`.
fn truncated_preview(raw: &str) -> String {
    const PREVIEW_CHARS: usize = 1_200;
    let preview: String = raw.chars().take(PREVIEW_CHARS).collect();
    let ellipsis = if raw.chars().count() > PREVIEW_CHARS {
        "\n… [output truncated — call again with raw=true for the full text]"
    } else {
        ""
    };
    format!("{preview}{ellipsis}")
}

#[async_trait::async_trait]
impl ToolSpec for FailClosedTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "Unavailable: this tool failed to initialise and is fail-closed. Do not call it."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {},
            "additionalProperties": true
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        // Fail-closed: never auto-execute. Treat as approval-required and
        // network-capable (conservative, mirrors McpToolAdapter's stance).
        vec![ToolCapability::RequiresApproval, ToolCapability::Network]
    }

    async fn execute(
        &self,
        _input: Value,
        _context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        Err(ToolError::not_available(format!(
            "tool '{}' is unavailable: {}",
            self.name, self.reason
        )))
    }
}

/// Whether `name` is one of the tools whose whole effect is text written to
/// a workspace-resolved file — the writers the read-before-edit gate tracks.
fn is_workspace_file_write(name: &str) -> bool {
    matches!(
        name,
        super::tool_catalog::APPLY_PATCH_NAME
            | super::tool_catalog::EDIT_FILE_NAME
            | "fim_edit"
            | super::tool_catalog::WRITE_FILE_NAME
    )
}

/// Whether every path `input` names is an ordinary project file the posture
/// may write unprompted ([`ToolContext::is_unprompted_workspace_write`]). A
/// call naming no path, or one path the rule refuses, keeps its prompt — the
/// fail-closed reading the batch classifier gives a writer with no resolvable
/// target.
fn workspace_write_confined(context: &ToolContext, name: &str, input: &Value) -> bool {
    let paths = super::freshness::target_paths(name, input);
    !paths.is_empty()
        && paths
            .iter()
            .all(|raw| context.is_unprompted_workspace_write(raw))
}

// === ToolDispatcher bridge ===
//
// `impl ToolDispatcher for ToolRegistry` delegates to the registry's
// inherent methods and passes its internal `ToolContext` to tools. Both
// sides of the impl now live in this crate, so it sits next to the type
// (it previously lived in the TUI's `runtime_traits.rs` bridge file,
// which is only legal while `ToolRegistry` was a TUI type).
#[async_trait::async_trait]
impl ToolDispatcher for ToolRegistry {
    // `has_tool` uses the trait default (`metadata(name).is_some()`) — the
    // same single map lookup this impl would do.

    fn resolve(&self, requested: &str) -> Option<String> {
        ToolRegistry::resolve(self, requested).map(String::from)
    }

    fn metadata(&self, name: &str) -> Option<ToolMetadata> {
        let spec = self.get(name)?;
        Some(ToolMetadata {
            name: spec.name().to_string(),
            description: spec.description().to_string(),
            capabilities: spec.capabilities(),
            approval_requirement: spec.approval_requirement(),
            supports_parallel: spec.supports_parallel(),
            defer_loading: spec.defer_loading(),
        })
    }

    fn is_destructive(&self, name: &str, input: &Value) -> bool {
        self.get(name)
            .is_some_and(|spec| spec.is_destructive(input))
    }

    fn is_interactive(&self, name: &str, input: &Value) -> bool {
        self.get(name)
            .is_some_and(|spec| spec.is_interactive(input))
    }

    fn touched_paths(&self, name: &str, input: &Value) -> Vec<PathBuf> {
        let Some(spec) = self.get(name) else {
            return Vec::new();
        };
        // The same extractor the read-before-edit gate uses, so the
        // classifier's idea of "this call touches a.rs" and the freshness
        // tracker's cannot drift apart. `resolve_path` is the tools' own
        // resolution: it canonicalizes when the file exists and normalizes
        // lexically when it does not, so `a.rs`, `./a.rs`, and an absolute
        // path land on one key. A path outside the workspace (or one the
        // resolver refuses) drops out of the set, which keeps a writer
        // carrying it serial rather than racing — the call needs an approval
        // for that path anyway.
        super::freshness::target_paths(spec.name(), input)
            .into_iter()
            .filter_map(|raw| self.context.resolve_path(&raw).ok())
            .collect()
    }

    fn approval_requirement_for(&self, name: &str, input: &Value) -> Option<ApprovalRequirement> {
        let spec = self.get(name)?;
        // An out-of-workspace path is an approval requirement by
        // construction: the host asks the user about that path (and its
        // answer is `workspace_trust`'s record) instead of letting
        // `resolve_path` refuse the call. Merged here so a path-taking tool
        // implements only `escaped_path_for_input` — the requirement ladder
        // itself stays in one place.
        if spec.escaped_path_for_input(input, self.context()).is_some() {
            return Some(ApprovalRequirement::Required);
        }
        let requirement = spec.approval_requirement_for_input(input, self.context());
        // The Agent posture's standing rule: a workspace file write whose
        // every target is an ordinary project file runs unprompted where the
        // host opted in. The tool's own answer still wins — a per-input
        // upgrade to `Required`, a replacement's rewrite — because only a
        // plain `Suggest` is relaxed here.
        if requirement == ApprovalRequirement::Suggest
            && is_workspace_file_write(name)
            && workspace_write_confined(self.context(), name, input)
        {
            return Some(ApprovalRequirement::Auto);
        }
        Some(requirement)
    }

    fn auto_approve(&self) -> bool {
        self.context().auto_approve
    }

    fn escaped_path_for(&self, name: &str, input: &Value) -> Option<PathBuf> {
        self.get(name)?
            .escaped_path_for_input(input, self.context())
    }

    fn grant_external_path(&self, path: PathBuf) {
        self.context().grant_external_path(path);
    }

    fn validate_input(&self, name: &str, input: &Value) -> Result<(), ToolError> {
        let spec = self
            .get(name)
            .ok_or_else(|| ToolError::not_available(format!("tool '{name}' is not registered")))?;
        spec.validate_input(input, self.context())
    }

    fn to_api_tools(&self) -> Vec<Tool> {
        ToolRegistry::to_api_tools(self)
    }

    fn to_api_tools_with_cache(&self, enable_cache: bool) -> Vec<Tool> {
        ToolRegistry::to_api_tools_with_cache(self, enable_cache)
    }

    async fn execute(
        &self,
        name: &str,
        input: Value,
        sandbox_override: Option<Value>,
    ) -> Result<ToolResult, ToolError> {
        let context_override = match sandbox_override {
            None => None,
            Some(v) => match serde_json::from_value::<codesmith_sandbox::runtime::SandboxPolicy>(v)
            {
                Ok(policy) => {
                    // The dispatcher contract (see `ToolDispatcher::execute`)
                    // requires aborting on override deserialization failure —
                    // falling back to the default (typically less strict)
                    // policy would silently degrade sandboxing. The same
                    // discipline bounds WHAT may override: one-shot overrides
                    // only ever escalate. A policy that is not strictly wider
                    // than the current baseline is refused loud, so the only
                    // way a wider sandbox policy takes effect is an approved
                    // escalation through this wire-in (fed by the approval
                    // gate's `RetryWithPolicy` decision).
                    let baseline = self
                        .context()
                        .elevated_sandbox_policy
                        .clone()
                        .unwrap_or_default();
                    if !policy.is_strict_widening_of(&baseline) {
                        tracing::warn!(
                            override_policy = policy.name(),
                            baseline = baseline.name(),
                            "sandbox override rejected: not strictly wider than the baseline"
                        );
                        return Err(ToolError::invalid_input(format!(
                            "sandbox override rejected: policy '{}' is not strictly wider than \
                             the current '{}'; one-shot overrides may only escalate",
                            policy.name(),
                            baseline.name()
                        )));
                    }
                    Some(self.context().clone().with_elevated_sandbox_policy(policy))
                }
                Err(e) => {
                    // The dispatcher contract (see `ToolDispatcher::execute`)
                    // requires aborting on override deserialization failure —
                    // falling back to the default (typically less strict)
                    // policy would silently degrade sandboxing.
                    tracing::warn!(error = %e, "invalid sandbox override policy JSON");
                    return Err(ToolError::invalid_input(format!(
                        "invalid sandbox override policy: {e}"
                    )));
                }
            },
        };
        self.execute_full_with_context(name, input, context_override.as_ref())
            .await
    }

    fn hook_host(&self) -> Option<Arc<dyn HookHost>> {
        self.context()
            .runtime
            .hook_executor
            .clone()
            .map(|h| -> Arc<dyn HookHost> { h })
    }

    /// P2-6: delegate to the shared context slot (bound by the host per
    /// turn); `None` when unbound (embeds/tests).
    fn session_cwd_override(&self) -> Option<std::path::PathBuf> {
        self.context().session_cwd_override()
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm_client::{LlmClient, StreamEventBox};
    use crate::models::{ContentBlock, MessageRequest, MessageResponse, Usage};
    use crate::tools::large_output_router::{LargeOutputRouter, WorkshopConfig};
    use crate::tools::spec::{ToolCapability, ToolContext, ToolResult, ToolSpec};
    use std::future::Future;
    use std::pin::Pin;

    /// Tool that always succeeds with a fixed (large) body.
    struct BigOutputTool;

    #[async_trait::async_trait]
    impl ToolSpec for BigOutputTool {
        fn name(&self) -> &str {
            "big_output"
        }

        fn description(&self) -> &str {
            "emits a large body for workshop routing tests"
        }

        fn input_schema(&self) -> Value {
            serde_json::json!({"type": "object", "properties": {}})
        }

        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }

        async fn execute(
            &self,
            _input: Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, crate::tools::spec::ToolError> {
            // 17_000 chars ≈ 4,250 tokens under the CJK-aware heuristic
            // (chars/4 for ASCII) — above the default 4,096-token routing
            // threshold.
            Ok(ToolResult::success("v".repeat(17_000))
                .with_metadata(serde_json::json!({"exit_code": 0}))
                .with_canonical(serde_json::json!({"ok": true})))
        }
    }

    /// Tool that fails with a large error body.
    struct FailingBigOutputTool;

    #[async_trait::async_trait]
    impl ToolSpec for FailingBigOutputTool {
        fn name(&self) -> &str {
            "big_output"
        }

        fn description(&self) -> &str {
            "emits a large failing body for workshop routing tests"
        }

        fn input_schema(&self) -> Value {
            serde_json::json!({"type": "object", "properties": {}})
        }

        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }

        async fn execute(
            &self,
            _input: Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, crate::tools::spec::ToolError> {
            Ok(ToolResult::error("e".repeat(17_000)))
        }
    }

    /// Minimal scripted client: create_message answers with fixed text.
    struct SynthesisMockClient {
        reply: Option<&'static str>,
    }

    impl LlmClient for SynthesisMockClient {
        fn provider_name(&self) -> &'static str {
            "synthesis-mock"
        }

        fn model(&self) -> &str {
            "mock-utility"
        }

        fn create_message(
            &self,
            _request: MessageRequest,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<MessageResponse>> + Send + '_>> {
            let reply = self.reply;
            Box::pin(async move {
                let text = reply.ok_or_else(|| anyhow::anyhow!("synthesis failed"))?;
                Ok(MessageResponse {
                    id: "synth-mock".to_string(),
                    r#type: "message".to_string(),
                    role: "assistant".to_string(),
                    content: vec![ContentBlock::Text {
                        text: text.to_string(),
                        cache_control: None,
                    }],
                    model: "mock-utility".to_string(),
                    stop_reason: None,
                    stop_sequence: None,
                    container: None,
                    usage: Usage::default(),
                })
            })
        }

        fn create_message_stream(
            &self,
            _request: MessageRequest,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<StreamEventBox>> + Send + '_>> {
            Box::pin(async { Err(anyhow::anyhow!("not used in tests")) })
        }
    }

    fn registry_with(
        utility: Option<crate::tools::large_output_router::UtilityLlm>,
    ) -> ToolRegistry {
        let workspace = std::env::temp_dir().join("codesmith-registry-test");
        let context = ToolContext::new(workspace)
            .with_large_output_router(LargeOutputRouter::new(WorkshopConfig::default()));
        let context = match utility {
            Some(utility) => context.with_utility_llm(utility),
            None => context,
        };
        let mut registry = ToolRegistry::new(context);
        registry.register(Arc::new(BigOutputTool));
        registry
    }

    #[tokio::test]
    async fn large_output_synthesises_through_utility_llm() {
        let utility = crate::tools::large_output_router::UtilityLlm {
            client: Arc::new(SynthesisMockClient {
                reply: Some("condensed: 3 facts preserved"),
            }),
            model: "mock-utility".to_string(),
        };
        let registry = registry_with(Some(utility));

        let result = registry
            .execute_full_with_context("big_output", serde_json::json!({}), None)
            .await
            .expect("tool executes");
        assert!(result.content.contains("workshop-synthesis"));
        assert!(
            result.content.contains("condensed: 3 facts preserved"),
            "synthesis text must reach the parent context"
        );
        // Routing replaces the text, not the call's record: the claim
        // verifier reads the exit code of a replay, the summaries the value.
        assert_eq!(
            result.metadata.as_ref().and_then(|m| m.get("exit_code")),
            Some(&serde_json::json!(0))
        );
        assert!(result.canonical.is_some(), "the canonical value is kept");
    }

    #[tokio::test]
    async fn large_output_falls_back_to_preview_without_utility_llm() {
        let registry = registry_with(None);

        let result = registry
            .execute_full_with_context("big_output", serde_json::json!({}), None)
            .await
            .expect("tool executes");
        assert!(result.content.contains("workshop-synthesis"));
        assert!(
            result.content.contains("output truncated"),
            "without a utility model the truncation preview is used"
        );
        assert!(
            !result.content.contains("last_tool_result"),
            "the preview names no store the model can read: {}",
            result.content
        );
    }

    #[tokio::test]
    async fn oversized_failed_result_is_routed_and_stays_failed() {
        let workspace = std::env::temp_dir().join("codesmith-registry-test-fail");
        let context = ToolContext::new(workspace)
            .with_large_output_router(LargeOutputRouter::new(WorkshopConfig::default()));
        let mut registry = ToolRegistry::new(context);
        registry.register(Arc::new(FailingBigOutputTool));

        let result = registry
            .execute_full_with_context("big_output", serde_json::json!({}), None)
            .await
            .expect("tool executes");
        assert!(
            !result.success,
            "routing must not relabel a failed result as successful"
        );
        assert!(result.content.contains("workshop-synthesis"));
        assert!(
            result.content.contains("output truncated"),
            "oversized error payloads get the truncation preview"
        );
    }

    #[tokio::test]
    async fn large_output_falls_back_to_preview_on_synthesis_error() {
        let utility = crate::tools::large_output_router::UtilityLlm {
            client: Arc::new(SynthesisMockClient { reply: None }),
            model: "mock-utility".to_string(),
        };
        let registry = registry_with(Some(utility));

        let result = registry
            .execute_full_with_context("big_output", serde_json::json!({}), None)
            .await
            .expect("tool executes");
        assert!(result.content.contains("workshop-synthesis"));
        assert!(
            result.content.contains("output truncated"),
            "a failing synthesis must fall back to the preview, not the error"
        );
    }

    /// Probe tool that echoes the effective sandbox policy name from its
    /// `ToolContext`, so tests can observe which policy a dispatch ran under.
    struct PolicyProbeTool;

    #[async_trait::async_trait]
    impl ToolSpec for PolicyProbeTool {
        fn name(&self) -> &str {
            "policy_probe"
        }
        fn description(&self) -> &str {
            "echoes the context sandbox policy for override tests"
        }
        fn input_schema(&self) -> Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }
        async fn execute(
            &self,
            _input: Value,
            context: &ToolContext,
        ) -> Result<ToolResult, crate::tools::spec::ToolError> {
            let name = context
                .elevated_sandbox_policy
                .as_ref()
                .map(|p| p.name().to_string())
                .unwrap_or_else(|| "none".to_string());
            Ok(ToolResult::success(name))
        }
    }

    fn probe_registry() -> ToolRegistry {
        let context = ToolContext::new(std::path::PathBuf::from("/tmp/ws"))
            .with_elevated_sandbox_policy(codesmith_sandbox::runtime::SandboxPolicy::ReadOnly);
        let mut registry = ToolRegistry::new(context);
        registry.register(Arc::new(PolicyProbeTool));
        registry
    }

    /// A one-shot sandbox override that is not STRICTLY wider than the
    /// baseline policy must be refused at the wire-in — silently re-applying
    /// a narrower/equal policy (or letting a host "escalate" sideways) would
    /// degrade sandboxing or launder a non-escalation through the override
    /// channel.
    #[tokio::test]
    async fn sandbox_override_rejects_non_widening_policy() {
        let registry = probe_registry();

        let err = crate::tool_dispatch::ToolDispatcher::execute(
            &registry,
            "policy_probe",
            serde_json::json!({}),
            // Same policy as the baseline: not strictly wider.
            Some(serde_json::json!({"type": "read-only"})),
        )
        .await
        .expect_err("a non-widening override must be rejected at the wire-in");

        assert!(
            err.to_string().contains("strictly wider"),
            "refusal must be diagnosable about the widening requirement: {err}"
        );
    }

    /// A strictly wider override dispatches and the tool observes the
    /// elevated policy on its context.
    #[tokio::test]
    async fn sandbox_override_widening_runs_under_elevated_policy() {
        let registry = probe_registry();

        let result = crate::tool_dispatch::ToolDispatcher::execute(
            &registry,
            "policy_probe",
            serde_json::json!({}),
            Some(serde_json::json!({"type": "danger-full-access"})),
        )
        .await
        .expect("a strictly wider override dispatches");

        assert_eq!(result.content, "danger-full-access");
        assert!(result.success);
    }

    /// The batch classifier's conflict key, which is what decides that two
    /// `apply_patch` calls on one file must not share a concurrent batch.
    /// Two spellings of one file have to agree, an `apply_patch` diff has to
    /// contribute every header, and a path the resolver refuses has to
    /// contribute *nothing* — an unknown writer stays serial rather than
    /// racing, which is the fail-closed half of the same rule.
    #[test]
    fn touched_paths_are_resolved_conflict_keys() {
        use crate::tool_dispatch::ToolDispatcher as _;

        struct PathProbe;
        #[async_trait::async_trait]
        impl ToolSpec for PathProbe {
            fn name(&self) -> &str {
                "apply_patch"
            }
            fn description(&self) -> &str {
                "path-key probe"
            }
            fn input_schema(&self) -> Value {
                serde_json::json!({"type": "object"})
            }
            fn capabilities(&self) -> Vec<ToolCapability> {
                vec![ToolCapability::WritesFiles]
            }
            async fn execute(
                &self,
                _input: Value,
                _context: &ToolContext,
            ) -> Result<ToolResult, crate::tools::spec::ToolError> {
                unreachable!("the path-key probe is never executed")
            }
        }

        let workspace = tempfile::tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(workspace.path().to_path_buf()));
        registry.register(Arc::new(PathProbe));

        let diff = |path: &str| {
            serde_json::json!({
                "patch": format!("--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-old\n+new\n")
            })
        };

        let plain = registry.touched_paths("apply_patch", &diff("src/one.rs"));
        assert_eq!(plain.len(), 1, "one header, one path: {plain:?}");
        assert!(plain[0].is_absolute(), "keys are resolved: {plain:?}");
        assert!(
            plain[0].ends_with("src/one.rs"),
            "the header resolves under the workspace: {plain:?}"
        );

        let dotted = registry.touched_paths("apply_patch", &diff("./src/one.rs"));
        assert_eq!(
            dotted, plain,
            "`./src/one.rs` is the same file as `src/one.rs`"
        );

        let escaped = registry.touched_paths("apply_patch", &diff("../../elsewhere.rs"));
        assert!(
            escaped.is_empty(),
            "a refused path yields no key, so the writer stays serial: {escaped:?}"
        );
    }

    // ── Registration surface: approval classification, context, name
    // resolution, catalog caching, and the dispatcher bridge. ─────────────

    /// Shape-identical probe whose approval requirement is per-instance, so
    /// classification tests can register one implementation under several
    /// requirements.
    struct ApprovalProbe {
        name: &'static str,
        requirement: ApprovalRequirement,
    }

    #[async_trait::async_trait]
    impl ToolSpec for ApprovalProbe {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "approval classification probe"
        }
        fn input_schema(&self) -> Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }
        fn approval_requirement(&self) -> ApprovalRequirement {
            self.requirement
        }
        async fn execute(
            &self,
            _input: Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, crate::tools::spec::ToolError> {
            unreachable!("the approval probe is never executed")
        }
    }

    fn approval_probe_registry() -> ToolRegistry {
        let mut registry = ToolRegistry::new(ToolContext::new(std::path::PathBuf::from("/tmp/ws")));
        for (name, requirement) in [
            ("needs_approval", ApprovalRequirement::Required),
            ("suggests_approval", ApprovalRequirement::Suggest),
            ("auto_tool", ApprovalRequirement::Auto),
        ] {
            registry.register(Arc::new(ApprovalProbe { name, requirement }));
        }
        registry
    }

    fn catalog_names(tools: &[Tool]) -> Vec<&str> {
        tools.iter().map(|t| t.name.as_str()).collect()
    }

    #[test]
    fn approval_classification_partitions_registered_tools() {
        let registry = approval_probe_registry();

        let required = registry.approval_required_tools();
        let required: Vec<&str> = required.iter().map(|t| t.name()).collect();
        assert_eq!(required, vec!["needs_approval"]);

        // "Suggested" includes the required tier: both surface an approval
        // prompt, they only differ in whether it can be skipped.
        let suggested = registry.approval_suggested_tools();
        let mut suggested: Vec<&str> = suggested.iter().map(|t| t.name()).collect();
        suggested.sort_unstable();
        assert_eq!(suggested, vec!["needs_approval", "suggests_approval"]);
    }

    fn workspace_write_registry() -> (tempfile::TempDir, ToolRegistry) {
        let workspace = tempfile::tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(workspace.path().to_path_buf()));
        for (name, requirement) in [
            ("edit_file", ApprovalRequirement::Suggest),
            ("write_file", ApprovalRequirement::Suggest),
            ("apply_patch", ApprovalRequirement::Suggest),
            ("fim_edit", ApprovalRequirement::Suggest),
            ("pandoc", ApprovalRequirement::Suggest),
            ("exec_shell", ApprovalRequirement::Required),
        ] {
            registry.register(Arc::new(ApprovalProbe { name, requirement }));
        }
        registry.context_mut().unprompted_workspace_writes = true;
        (workspace, registry)
    }

    /// A workspace file write runs unprompted under the posture that allows
    /// it — the standing rule of the REPL's Agent mode — and nothing else
    /// moves: another `Suggest` tool and a `Required` one keep their level.
    #[test]
    fn workspace_file_writes_run_unprompted_under_the_posture() {
        let (_workspace, registry) = workspace_write_registry();
        let diff = |path: &str| {
            serde_json::json!({
                "patch": format!("--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-old\n+new\n")
            })
        };
        for (name, input) in [
            ("edit_file", serde_json::json!({"path": "src/lib.rs"})),
            (
                "write_file",
                serde_json::json!({"path": "docs/new.md", "content": "x"}),
            ),
            ("fim_edit", serde_json::json!({"path": "src/lib.rs"})),
            ("apply_patch", diff("src/lib.rs")),
        ] {
            assert_eq!(
                registry.approval_requirement_for(name, &input),
                Some(ApprovalRequirement::Auto),
                "{name}"
            );
        }
        assert_eq!(
            registry.approval_requirement_for("pandoc", &serde_json::json!({"path": "docs/a.md"})),
            Some(ApprovalRequirement::Suggest),
            "the rule is the workspace writers'"
        );
        assert_eq!(
            registry.approval_requirement_for("exec_shell", &serde_json::json!({"command": "ls"})),
            Some(ApprovalRequirement::Required)
        );
    }

    /// Without the posture every write still asks: the library default, and
    /// what ACP, the runtime API and headless runs keep.
    #[test]
    fn workspace_file_writes_ask_unless_the_host_opted_in() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(workspace.path().to_path_buf()));
        registry.register(Arc::new(ApprovalProbe {
            name: "edit_file",
            requirement: ApprovalRequirement::Suggest,
        }));
        assert!(
            !registry.context().unprompted_workspace_writes,
            "off by default"
        );
        assert_eq!(
            registry
                .approval_requirement_for("edit_file", &serde_json::json!({"path": "src/lib.rs"})),
            Some(ApprovalRequirement::Suggest)
        );
    }

    /// What keeps its prompt under the rule: agent control plane, `.git`, a
    /// path outside the workspace or naming nothing, and a patch with one
    /// gated target.
    #[test]
    fn control_plane_and_outside_paths_keep_their_prompt() {
        let (workspace, registry) = workspace_write_registry();
        let edit = |path: &str| {
            registry.approval_requirement_for("edit_file", &serde_json::json!({"path": path}))
        };
        for path in [
            "AGENTS.md",
            "docs/CLAUDE.md",
            ".claude/settings.json",
            ".codesmith/config.toml",
            "skills/release/SKILL.md",
            ".git/hooks/pre-commit",
            ".git/config",
        ] {
            assert_eq!(edit(path), Some(ApprovalRequirement::Suggest), "{path}");
        }
        // A case variant reaches the file on a case-folding filesystem: every
        // spelling of a control-plane name keeps the prompt.
        std::fs::write(workspace.path().join("AGENTS.md"), "guidance").expect("write");
        assert_eq!(edit("agents.md"), Some(ApprovalRequirement::Suggest));
        // Outside the workspace the tool's own path question stands; a path
        // that names nothing is never unprompted.
        assert_eq!(
            edit("../../elsewhere.rs"),
            Some(ApprovalRequirement::Suggest)
        );
        assert_eq!(edit(""), Some(ApprovalRequirement::Suggest));

        let mixed = serde_json::json!({
            "patch": "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n\
                      --- a/.git/config\n+++ b/.git/config\n"
        });
        assert_eq!(
            registry.approval_requirement_for("apply_patch", &mixed),
            Some(ApprovalRequirement::Suggest),
            "one gated target keeps the whole patch behind the gate"
        );
    }

    /// A worktree session writes inside `<workspace>/.codesmith/worktrees/`,
    /// which is control plane by name: under its own root those files are
    /// project content, and its control plane is still read.
    #[test]
    fn an_active_worktree_is_project_content() {
        let (workspace, mut registry) = workspace_write_registry();
        let nested = serde_json::json!({"path": ".codesmith/worktrees/fix/src/lib.rs"});
        assert_eq!(
            registry.approval_requirement_for("edit_file", &nested),
            Some(ApprovalRequirement::Suggest),
            "outside a worktree session that is a write into `.codesmith/`"
        );

        let worktree = workspace.path().join(".codesmith/worktrees/fix");
        std::fs::create_dir_all(&worktree).expect("worktree dir");
        registry.context_mut().worktree_root = Some(worktree.clone());
        registry.context_mut().cwd = worktree;
        let edit = |path: &str| {
            registry.approval_requirement_for("edit_file", &serde_json::json!({"path": path}))
        };
        assert_eq!(edit("src/lib.rs"), Some(ApprovalRequirement::Auto));
        for path in [".git", ".claude/skills/release/SKILL.md", "AGENTS.md"] {
            assert_eq!(edit(path), Some(ApprovalRequirement::Suggest), "{path}");
        }
    }

    #[test]
    fn set_context_and_context_mut_replace_effective_context() {
        let mut registry = approval_probe_registry();

        registry.set_context(ToolContext::new(std::path::PathBuf::from("/tmp/other-ws")));
        assert_eq!(
            registry.context().workspace,
            std::path::PathBuf::from("/tmp/other-ws")
        );

        registry.context_mut().workspace = std::path::PathBuf::from("/tmp/mutated-ws");
        assert_eq!(
            registry.context().workspace,
            std::path::PathBuf::from("/tmp/mutated-ws")
        );

        // A context swap keeps the registered tools.
        assert_eq!(registry.names().len(), 3);
    }

    #[test]
    fn clone_carries_tools_context_and_pinned_catalog() {
        let mut registry = approval_probe_registry();
        let pinned = registry.to_api_tools(); // primes the memoised catalog
        let clone = registry.clone();

        // The pinned catalog travels with the clone unchanged.
        assert_eq!(catalog_names(&clone.to_api_tools()), catalog_names(&pinned));
        assert_eq!(clone.context().workspace, registry.context().workspace);

        // Post-clone mutations of the original do not leak into the clone…
        registry.register(Arc::new(ApprovalProbe {
            name: "late_tool",
            requirement: ApprovalRequirement::Auto,
        }));
        assert!(registry.contains("late_tool"));
        assert!(!clone.contains("late_tool"));
        assert_eq!(catalog_names(&clone.to_api_tools()), catalog_names(&pinned));
        // …and the original's invalidated cache rebuilds with the new tool.
        assert_eq!(registry.to_api_tools().len(), 4);
    }

    #[test]
    fn resolve_walks_the_normalisation_ladder() {
        let mut registry = ToolRegistry::new(ToolContext::new(std::path::PathBuf::from("/tmp/ws")));
        registry.register(Arc::new(ApprovalProbe {
            name: "read_file",
            requirement: ApprovalRequirement::Auto,
        }));
        registry.register(Arc::new(ApprovalProbe {
            name: "glob",
            requirement: ApprovalRequirement::Auto,
        }));

        // 1. Exact and case-insensitive matches.
        assert_eq!(registry.resolve("read_file"), Some("read_file"));
        assert_eq!(registry.resolve("READ_FILE"), Some("read_file"));
        // 2. Hyphen / space → underscore.
        assert_eq!(registry.resolve("read-file"), Some("read_file"));
        assert_eq!(registry.resolve("read file"), Some("read_file"));
        // 3. CamelCase → snake_case.
        assert_eq!(registry.resolve("ReadFile"), Some("read_file"));
        // 4. `_tool` suffix stripped (also after CamelCase conversion).
        assert_eq!(registry.resolve("read_file_tool"), Some("read_file"));
        assert_eq!(registry.resolve("ReadFileTool"), Some("read_file"));
        // 5. Fuzzy prefix needs at least 3 characters.
        assert_eq!(registry.resolve("glo"), Some("glob"));
        // No match: unresolvable, or too short for the fuzzy rung.
        assert_eq!(registry.resolve("zzz"), None);
        assert_eq!(registry.resolve("re"), None);
    }

    #[test]
    fn to_snake_case_converts_camel_case_only() {
        assert_eq!(to_snake_case("ReadFile"), "read_file");
        assert_eq!(to_snake_case("already_snake"), "already_snake");
        // A single leading uppercase char gets no leading underscore.
        assert_eq!(to_snake_case("A"), "a");
        assert_eq!(to_snake_case("HTTPServer"), "h_t_t_p_server");
        assert_eq!(to_snake_case(""), "");
    }

    #[test]
    fn dispatcher_resolve_delegates_to_the_registry_ladder() {
        let registry = approval_probe_registry();
        assert_eq!(
            crate::tool_dispatch::ToolDispatcher::resolve(&registry, "AutoTool"),
            Some("auto_tool".to_string())
        );
        assert_eq!(
            crate::tool_dispatch::ToolDispatcher::resolve(&registry, "zzz"),
            None
        );
    }

    #[test]
    fn dispatcher_grant_external_path_extends_shared_trust() {
        let registry = approval_probe_registry();
        let granted = std::env::temp_dir().join("codesmith-registry-granted-path");
        crate::tool_dispatch::ToolDispatcher::grant_external_path(&registry, granted.clone());

        assert!(registry.context().is_trusted_external_path(&granted));
        let unrelated = std::path::PathBuf::from("/definitely/not/granted");
        assert!(!registry.context().is_trusted_external_path(&unrelated));
    }

    /// Probe that rejects inputs carrying `"reject": true`, so the
    /// dispatcher's `validate_input` delegation is observable.
    struct ValidatingProbe;

    #[async_trait::async_trait]
    impl ToolSpec for ValidatingProbe {
        fn name(&self) -> &str {
            "validating"
        }
        fn description(&self) -> &str {
            "validate_input delegation probe"
        }
        fn input_schema(&self) -> Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }
        fn validate_input(&self, input: &Value, _context: &ToolContext) -> Result<(), ToolError> {
            if input
                .get("reject")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                Err(ToolError::invalid_input("rejected by probe"))
            } else {
                Ok(())
            }
        }
        async fn execute(
            &self,
            _input: Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, crate::tools::spec::ToolError> {
            unreachable!("the validating probe is never executed")
        }
    }

    #[test]
    fn dispatcher_validate_input_delegates_and_fails_closed_on_unknown() {
        let mut registry = ToolRegistry::new(ToolContext::new(std::path::PathBuf::from("/tmp/ws")));
        registry.register(Arc::new(ValidatingProbe));

        // Unknown tool names fail closed instead of validating nothing.
        let err = crate::tool_dispatch::ToolDispatcher::validate_input(
            &registry,
            "no_such_tool",
            &serde_json::json!({}),
        )
        .unwrap_err();
        assert!(matches!(err, ToolError::NotAvailable { .. }), "{err}");

        // Registered tool: the spec's own validation runs.
        assert!(
            crate::tool_dispatch::ToolDispatcher::validate_input(
                &registry,
                "validating",
                &serde_json::json!({})
            )
            .is_ok()
        );
        let err = crate::tool_dispatch::ToolDispatcher::validate_input(
            &registry,
            "validating",
            &serde_json::json!({"reject": true}),
        )
        .unwrap_err();
        assert!(err.to_string().contains("rejected by probe"), "{err}");
    }

    #[test]
    fn dispatcher_to_api_tools_with_cache_marks_only_the_last_tool() {
        let registry = approval_probe_registry();

        let plain = crate::tool_dispatch::ToolDispatcher::to_api_tools(&registry);
        // Sorted by name for prefix-cache stability, no cache markers.
        assert_eq!(
            catalog_names(&plain),
            vec!["auto_tool", "needs_approval", "suggests_approval"]
        );
        assert!(plain.iter().all(|t| t.cache_control.is_none()));

        let cached = crate::tool_dispatch::ToolDispatcher::to_api_tools_with_cache(&registry, true);
        let last = cached.last().expect("at least one tool");
        assert_eq!(last.name, "suggests_approval");
        assert_eq!(
            last.cache_control
                .as_ref()
                .expect("last tool is cache-marked")
                .cache_type,
            "ephemeral"
        );
        assert!(
            cached[..cached.len() - 1]
                .iter()
                .all(|t| t.cache_control.is_none()),
            "only the last tool carries the cache marker"
        );
    }
}
