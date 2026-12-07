//! Configuration loading and defaults for codesmith.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
#[cfg(test)]
use serde_json::json;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use crate::hooks::HooksConfig;
use crate::sandbox::{
    SandboxBackendKind, SandboxFilesystemConfig, SandboxKind, SandboxNetworkConfig,
    SandboxRuntimeConfig,
};
use codesmith_agent_runtime::features::{Features, FeaturesToml, is_known_feature_key};

/// Hard cap on concurrent sub-agents. Re-exported from
/// `codesmith_agent_runtime::config_types::MAX_SUBAGENTS` so the runtime,
/// `codesmith-tool-impls`, and the CLI share one value. Distinct from
/// `DEFAULT_MAX_SUBAGENTS` (= 10), which is the value used when the user
/// leaves `[subagents] max_concurrent` unset.
pub use codesmith_agent_runtime::config_types::MAX_SUBAGENTS;
/// Minimum accepted `[subagents] api_timeout_secs`. Anything lower (including
/// `0`, which would otherwise produce an immediate timeout footgun) clamps
/// up to this value before the runtime sees it.
pub const MIN_SUBAGENT_API_TIMEOUT_SECS: u64 = 1;
/// Maximum accepted `[subagents] api_timeout_secs` (30 minutes). The cap
/// keeps a misconfigured per-step timeout from masking real model/network
/// hangs forever.
pub const MAX_SUBAGENT_API_TIMEOUT_SECS: u64 = 1800;
/// Minimum accepted `stream_idle_timeout_secs`. Anything lower (except the
/// explicit `0` opt-out) clamps up to this — a hair-trigger watchdog would
/// abort healthy slow-thinking streams.
pub const MIN_STREAM_IDLE_TIMEOUT_SECS: u64 = 10;
/// Maximum accepted `stream_idle_timeout_secs` (1 hour). The cap keeps a
/// misconfigured watchdog from masking real stalls for an unbounded wait.
pub const MAX_STREAM_IDLE_TIMEOUT_SECS: u64 = 3600;
/// Maximum accepted `stream_idle_retry_increment_secs` (10 minutes). The
/// increment only widens an already-bounded watchdog; the cap keeps a typo
/// from turning retries into near-permanent waits.
pub const MAX_STREAM_IDLE_RETRY_INCREMENT_SECS: u64 = 600;
/// Default text model used as a fallback when a caller does not supply one.
///
/// Re-exported from `codesmith_agent_runtime::compaction::DEFAULT_TEXT_MODEL`
/// so the runtime and CLI share the same value.
pub use codesmith_agent_runtime::compaction::DEFAULT_TEXT_MODEL;
pub const DEFAULT_DEEPSEEK_BASE_URL: &str = "https://api.deepseek.com/beta";
pub const DEFAULT_DEEPSEEK_FLASH_MODEL: &str = "deepseek-v4-flash";
pub const DEFAULT_NVIDIA_NIM_MODEL: &str = "deepseek-ai/deepseek-v4-pro";
pub const DEFAULT_NVIDIA_NIM_FLASH_MODEL: &str = "deepseek-ai/deepseek-v4-flash";
pub const DEFAULT_NVIDIA_NIM_BASE_URL: &str = "https://integrate.api.nvidia.com/v1";
pub const DEFAULT_OPENAI_MODEL: &str = "gpt-5";
pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub const DEFAULT_ATLASCLOUD_MODEL: &str = "deepseek-ai/deepseek-v4-flash";
pub const DEFAULT_ATLASCLOUD_BASE_URL: &str = "https://api.atlascloud.ai/v1";
pub const DEFAULT_WANJIE_ARK_MODEL: &str = "deepseek-reasoner";
pub const DEFAULT_VOLCENGINE_MODEL: &str = "DeepSeek-V4-Pro";
pub const DEFAULT_VOLCENGINE_BASE_URL: &str = "https://ark.cn-beijing.volces.com/api/coding/v3";
pub const DEFAULT_WANJIE_ARK_BASE_URL: &str = "https://maas-openapi.wanjiedata.com/api/v1";
pub const DEFAULT_OPENROUTER_MODEL: &str = "deepseek/deepseek-v4-pro";
pub const DEFAULT_OPENROUTER_FLASH_MODEL: &str = "deepseek/deepseek-v4-flash";
pub const OPENROUTER_ARCEE_TRINITY_LARGE_THINKING_MODEL: &str = "arcee-ai/trinity-large-thinking";
pub const OPENROUTER_GEMMA_4_31B_MODEL: &str = "google/gemma-4-31b-it";
pub const OPENROUTER_GEMMA_4_26B_A4B_MODEL: &str = "google/gemma-4-26b-a4b-it";
pub const OPENROUTER_GLM_5_1_MODEL: &str = "z-ai/glm-5.1";
pub const OPENROUTER_KIMI_K2_6_MODEL: &str = "moonshotai/kimi-k2.6";
pub const OPENROUTER_NEMOTRON_3_NANO_OMNI_MODEL: &str =
    "nvidia/nemotron-3-nano-omni-30b-a3b-reasoning:free";
pub const OPENROUTER_QWEN_3_7_MAX_MODEL: &str = "qwen/qwen3.7-max";
pub const OPENROUTER_QWEN_3_6_35B_A3B_MODEL: &str = "qwen/qwen3.6-35b-a3b";
pub const OPENROUTER_QWEN_3_6_27B_MODEL: &str = "qwen/qwen3.6-27b";
pub const OPENROUTER_TENCENT_HY3_PREVIEW_MODEL: &str = "tencent/hy3-preview";
pub const OPENROUTER_XIAOMI_MIMO_V2_5_PRO_MODEL: &str = "xiaomi/mimo-v2.5-pro";
pub const OPENROUTER_XIAOMI_MIMO_V2_5_MODEL: &str = "xiaomi/mimo-v2.5";
pub const DEFAULT_OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
pub const DEFAULT_XIAOMI_MIMO_MODEL: &str = "mimo-v2.5-pro";
pub const DEFAULT_XIAOMI_MIMO_BASE_URL: &str = "https://api.xiaomimimo.com/v1";
pub const DEFAULT_NOVITA_MODEL: &str = "deepseek/deepseek-v4-pro";
pub const DEFAULT_NOVITA_FLASH_MODEL: &str = "deepseek/deepseek-v4-flash";
pub const DEFAULT_NOVITA_BASE_URL: &str = "https://api.novita.ai/v1";
pub const DEFAULT_FIREWORKS_MODEL: &str = "accounts/fireworks/models/deepseek-v4-pro";
pub const DEFAULT_FIREWORKS_BASE_URL: &str = "https://api.fireworks.ai/inference/v1";
pub const DEFAULT_SILICONFLOW_MODEL: &str = "deepseek-ai/DeepSeek-V4-Pro";
pub const DEFAULT_SILICONFLOW_FLASH_MODEL: &str = "deepseek-ai/DeepSeek-V4-Flash";
pub const DEFAULT_SILICONFLOW_BASE_URL: &str = "https://api.siliconflow.com/v1";
pub const DEFAULT_MOONSHOT_MODEL: &str = "kimi-k2.6";
pub const DEFAULT_MOONSHOT_BASE_URL: &str = "https://api.moonshot.ai/v1";
pub const DEFAULT_KIMI_CODE_MODEL: &str = "kimi-for-coding";
pub const DEFAULT_KIMI_CODE_BASE_URL: &str = "https://api.kimi.com/coding/v1";
pub const DEFAULT_SGLANG_MODEL: &str = "deepseek-ai/DeepSeek-V4-Pro";
pub const DEFAULT_SGLANG_FLASH_MODEL: &str = "deepseek-ai/DeepSeek-V4-Flash";
pub const DEFAULT_SGLANG_BASE_URL: &str = "http://localhost:30000/v1";
pub const DEFAULT_VLLM_MODEL: &str = "deepseek-ai/DeepSeek-V4-Pro";
pub const DEFAULT_VLLM_FLASH_MODEL: &str = "deepseek-ai/DeepSeek-V4-Flash";
pub const DEFAULT_VLLM_BASE_URL: &str = "http://localhost:8000/v1";
pub const DEFAULT_OLLAMA_MODEL: &str = "deepseek-coder:1.3b";
pub const DEFAULT_OLLAMA_BASE_URL: &str = "http://localhost:11434/v1";
pub const DEFAULT_ANTHROPIC_MODEL: &str = "claude-sonnet-4-5";
pub const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com/v1";
/// What a hand-edited `api_key` carries when the real key lives in the
/// credential store: never a bearer, so every reader skips it. (The legacy
/// `deepseek-cn` alias this comment used to describe lives in
/// `codesmith_agent_runtime::config_types`.)
const API_KEYRING_SENTINEL: &str = "__KEYRING__";

// Provider-capability cluster (`ApiProvider`, `ProviderCapability`,
// `ModelAliasDeprecation`, `RequestPayloadMode`, `provider_capability`,
// and the `DEEPSEEK_ALIAS_*` constants) moved to
// `codesmith_agent_runtime::config_types`; re-exported here so the
// historical `crate::config::{...}` paths keep resolving.
pub use codesmith_agent_runtime::config_types::{
    ApiProvider, effective_context_window as resolve_effective_context_window, provider_capability,
};
// Only the test module below consumes these re-exports today; the cfg gate
// keeps the non-test bin pass from flagging them as unused imports.
#[cfg(test)]
pub use codesmith_agent_runtime::config_types::{ProviderCapability, RequestPayloadMode};

/// Canonicalize compact DeepSeek model aliases to stable IDs.
///
/// Already-valid model IDs pass through unchanged. Only the compact
/// `v4pro`/`v4flash` spellings are rewritten to their hyphenated forms.
#[must_use]
pub fn canonical_model_name(model: &str) -> Option<&'static str> {
    match model.trim().to_ascii_lowercase().as_str() {
        "deepseek-v4pro" => Some("deepseek-v4-pro"),
        "deepseek-v4flash" => Some("deepseek-v4-flash"),
        _ => None,
    }
}

/// Normalize a configured/runtime model name.
///
/// Trims whitespace, preserves caller-provided case for already-valid model
/// IDs, and only canonicalizes compact aliases like `deepseek-v4pro`.
/// Non-DeepSeek or malformed names return `None`; DeepSeek's `/v1/models`
/// endpoint is the authority on valid model IDs.
#[must_use]
pub fn normalize_model_name(model: &str) -> Option<String> {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(canonical) = canonical_model_name(trimmed) {
        return Some(canonical.to_string());
    }

    let normalized = trimmed.to_ascii_lowercase();
    if !normalized.starts_with("deepseek") && !normalized.contains("/deepseek") {
        return None;
    }

    if trimmed
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | ':' | '/'))
    {
        return Some(trimmed.to_string());
    }

    None
}

fn canonical_openrouter_recent_model_id(model: &str) -> Option<&'static str> {
    let normalized = model.trim().to_ascii_lowercase();
    let normalized = normalized.replace(['_', ' '], "-");
    match normalized.as_str() {
        OPENROUTER_ARCEE_TRINITY_LARGE_THINKING_MODEL
        | "trinity"
        | "trinity-large-thinking"
        | "arcee-trinity"
        | "arcee-trinity-large-thinking" => Some(OPENROUTER_ARCEE_TRINITY_LARGE_THINKING_MODEL),
        OPENROUTER_GEMMA_4_31B_MODEL | "gemma-4-31b" | "gemma-4-31b-it" => {
            Some(OPENROUTER_GEMMA_4_31B_MODEL)
        }
        OPENROUTER_GEMMA_4_26B_A4B_MODEL | "gemma-4-26b-a4b" | "gemma-4-26b-a4b-it" => {
            Some(OPENROUTER_GEMMA_4_26B_A4B_MODEL)
        }
        OPENROUTER_GLM_5_1_MODEL | "glm-5.1" | "glm-5-1" | "zai-glm-5.1" | "zai-glm-5-1" => {
            Some(OPENROUTER_GLM_5_1_MODEL)
        }
        OPENROUTER_KIMI_K2_6_MODEL | "kimi-k2.6" | "kimi-k2-6" | "moonshot-kimi-k2.6" => {
            Some(OPENROUTER_KIMI_K2_6_MODEL)
        }
        OPENROUTER_NEMOTRON_3_NANO_OMNI_MODEL
        | "nemotron-3-nano-omni"
        | "nemotron-3-nano-omni-reasoning" => Some(OPENROUTER_NEMOTRON_3_NANO_OMNI_MODEL),
        OPENROUTER_QWEN_3_7_MAX_MODEL
        | "qwen3.7"
        | "qwen-3.7"
        | "qwen3-7"
        | "qwen3.7-max"
        | "qwen-3.7-max"
        | "qwen3-7-max" => Some(OPENROUTER_QWEN_3_7_MAX_MODEL),
        OPENROUTER_QWEN_3_6_35B_A3B_MODEL
        | "qwen3.6-35b-a3b"
        | "qwen-3.6-35b-a3b"
        | "qwen3-6-35b-a3b" => Some(OPENROUTER_QWEN_3_6_35B_A3B_MODEL),
        OPENROUTER_QWEN_3_6_27B_MODEL | "qwen3.6-27b" | "qwen-3.6-27b" | "qwen3-6-27b" => {
            Some(OPENROUTER_QWEN_3_6_27B_MODEL)
        }
        OPENROUTER_TENCENT_HY3_PREVIEW_MODEL | "hy3-preview" | "tencent-hy3-preview" => {
            Some(OPENROUTER_TENCENT_HY3_PREVIEW_MODEL)
        }
        OPENROUTER_XIAOMI_MIMO_V2_5_PRO_MODEL
        | "mimo-v2.5-pro"
        | "mimo-v2-5-pro"
        | "xiaomi-mimo-v2.5-pro"
        | "xiaomi-mimo-v2-5-pro" => Some(OPENROUTER_XIAOMI_MIMO_V2_5_PRO_MODEL),
        OPENROUTER_XIAOMI_MIMO_V2_5_MODEL
        | "mimo-v2.5"
        | "mimo-v2-5"
        | "xiaomi-mimo-v2.5"
        | "xiaomi-mimo-v2-5" => Some(OPENROUTER_XIAOMI_MIMO_V2_5_MODEL),
        _ => None,
    }
}

// === Types ===

/// Structured `[sandbox]` table. Every field is optional so legacy flat keys
/// and per-mode defaults can fill the gaps.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq, schemars::JsonSchema)]
pub struct SandboxConfigToml {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub fail_if_unavailable: Option<bool>,
    #[serde(default)]
    pub enabled_platforms: Option<Vec<String>>,
    #[serde(default)]
    pub excluded_commands: Option<Vec<String>>,
    #[serde(default)]
    pub auto_allow_bash_if_sandboxed: Option<bool>,
    /// Shell command prefixes that never prompt for approval. Matched by the
    /// same arity dictionary the approval prompt uses
    /// (`command_safety::classify_command`), so `"git status"` covers
    /// `git status -s` and not `git push`. Read at startup; `/permissions`
    /// shows what is in force and `/permissions allow` persists a grant.
    #[serde(default)]
    pub auto_allow: Option<Vec<String>>,
    #[serde(default)]
    pub prefer_bwrap: Option<bool>,
    /// Container-family backend controls (docker / gvisor / firecracker).
    #[serde(default)]
    pub docker: Option<SandboxDockerToml>,
    #[serde(default)]
    pub filesystem: Option<SandboxFilesystemConfigToml>,
    #[serde(default)]
    pub network: Option<SandboxNetworkConfigToml>,
}

/// On-disk schema for `[sandbox.docker]` — shared by every container-family
/// backend id. The image must exist locally (`bash` required); it is never
/// pulled implicitly.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq, schemars::JsonSchema)]
pub struct SandboxDockerToml {
    #[serde(default)]
    pub image: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq, schemars::JsonSchema)]
pub struct SandboxFilesystemConfigToml {
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub writable_roots: Option<Vec<String>>,
    #[serde(default)]
    pub allow_read: Option<Vec<String>>,
    #[serde(default)]
    pub deny_read: Option<Vec<String>>,
    #[serde(default)]
    pub allow_write: Option<Vec<String>>,
    #[serde(default)]
    pub deny_write: Option<Vec<String>>,
    #[serde(default)]
    pub exclude_tmpdir: Option<bool>,
    #[serde(default)]
    pub exclude_slash_tmp: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq, schemars::JsonSchema)]
pub struct SandboxNetworkConfigToml {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub allow_managed_domains_only: Option<bool>,
    #[serde(default)]
    pub allow: Option<Vec<String>>,
    #[serde(default)]
    pub deny: Option<Vec<String>>,
}

/// Raw retry configuration loaded from config files.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema)]
pub struct RetryConfig {
    pub enabled: Option<bool>,
    pub max_retries: Option<u32>,
    pub initial_delay: Option<f64>,
    pub max_delay: Option<f64>,
    pub exponential_base: Option<f64>,
    /// Wall-clock cap on one call's whole retry process (seconds). `0` or
    /// unset means no cap; a negative or NaN value is rejected at load.
    pub total_timeout: Option<f64>,
}

fn default_snapshot_max_age_days() -> u64 {
    codesmith_agent_runtime::snapshot::DEFAULT_MAX_AGE.as_secs() / (24 * 60 * 60)
}

fn default_snapshot_max_workspace_gb() -> u64 {
    codesmith_agent_runtime::snapshot::DEFAULT_MAX_WORKSPACE_BYTES_FOR_SNAPSHOT
        / (1024 * 1024 * 1024)
}

/// On-disk `[desktop]` table: desktop-UI launch controls for the `all`
/// preset. Absent fields default through [`crate::desktop::resolve_desktop_launch`].
#[derive(Debug, Clone, Default, Deserialize, serde::Serialize, schemars::JsonSchema)]
pub struct DesktopConfig {
    /// Explicitly opt out of the desktop UI (`enabled = false`).
    pub enabled: Option<bool>,
    /// Explicit path to the desktop app bundle/binary.
    pub app_path: Option<String>,
    /// Explicit path to the `codesmith` binary the desktop app spawns
    /// (defaults to this binary's own path).
    pub codesmith_path: Option<String>,
}

/// Workspace side-git snapshot configuration (#137).
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema)]
pub struct SnapshotsConfig {
    /// Snapshot the workspace before and after each interactive agent
    /// turn. `None` inherits the active preset's baseline (default `true`).
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Prune side-git snapshots older than this many days at session boot.
    #[serde(default = "default_snapshot_max_age_days")]
    pub max_age_days: u64,
    /// Maximum non-excluded workspace size (in GB) before the snapshot
    /// feature self-disables on first use. Set to `0` to disable the cap
    /// and snapshot regardless of size (the v0.8.31 behavior). The walk
    /// honors `.gitignore` and the snapshot module's built-in excludes
    /// (`node_modules/`, `target/`, ...) so the measured size reflects
    /// what would actually land in a snapshot commit.
    #[serde(default = "default_snapshot_max_workspace_gb")]
    pub max_workspace_gb: u64,
}

impl Default for SnapshotsConfig {
    fn default() -> Self {
        Self {
            enabled: None,
            max_age_days: default_snapshot_max_age_days(),
            max_workspace_gb: default_snapshot_max_workspace_gb(),
        }
    }
}

impl SnapshotsConfig {
    /// Effective master switch: explicit value, else the built-in default
    /// (the active preset fills its baseline in before this resolves).
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }
}

fn default_parse_gate_enabled() -> bool {
    true
}

/// File-editing configuration (P0-1 parse gate).
#[derive(Debug, Clone, Default, Deserialize, serde::Serialize, schemars::JsonSchema)]
pub struct EditConfig {
    /// Pre-write parse gate for file-editing tools: writes that would break
    /// a previously-parsing `.rs`/`.toml`/`.json` file are rejected before
    /// touching disk (regression-only — already-broken files stay editable).
    /// `false` restores write-through behavior. `None` inherits the active
    /// preset's baseline (default `true`).
    #[serde(default)]
    pub parse_gate: Option<bool>,
}

impl EditConfig {
    /// Effective parse gate: explicit value, else the built-in default.
    #[must_use]
    pub fn parse_gate_enabled(&self) -> bool {
        self.parse_gate.unwrap_or_else(default_parse_gate_enabled)
    }
}

/// User-level memory configuration (#489).
///
/// Default is **on** (mirrors Claude Code's `isAutoMemoryEnabled`): when this
/// table is absent, the memory file is read/written and `# foo` quick-adds in
/// the composer append to it. The effective enablement is resolved by
/// [`Config::memory_enabled`], which applies a five-level priority cascade
/// (disable env > bare/simple > remote-without-storage > explicit setting >
/// default on). Set `enabled = false` (or `CODESMITH_DISABLE_AUTO_MEMORY=1`) to
/// opt out.
#[derive(Debug, Clone, Default, Deserialize, serde::Serialize, schemars::JsonSchema)]
pub struct MemoryConfig {
    /// When `true`, load the user memory file at `Config::memory_path()`
    /// into the system prompt as a `<user_memory>` block, and intercept
    /// `# foo` typed in the composer to append to that file. When `None`,
    /// the cascade default (`true`) applies.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// When `true`, evolve memory from a single file to a directory-based
    /// Knowledge On Demand system with frontmatter-parsed `.md` files,
    /// an entrypoint (`MEMORY.md`), and async prefetch per turn.
    /// Requires `enabled = true` and the `knowledge_on_demand` feature flag.
    #[serde(default)]
    pub kod_enabled: Option<bool>,
    /// Override path for the memory directory. When unset, defaults to
    /// the parent of `Config::memory_path()` with `/memory/` appended.
    #[serde(default)]
    pub directory: Option<String>,
    /// Paths to exclude from the four-tier CLAUDE.md memory merge (Plan 03 /
    /// finding F1). Each entry is `~`/env-expanded and canonicalized before
    /// matching, so a symlinked or realpath-variant of an excluded file is
    /// dropped too. Resolved into the `CODESMITH_MEMORY_EXCLUDES` env var at
    /// engine startup so every load site (per-turn prompt reloader, session
    /// init, …) honours it without threading `EngineConfig`.
    #[serde(default)]
    pub excludes: Option<Vec<String>>,
}

impl SnapshotsConfig {
    #[must_use]
    pub fn max_age(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.max_age_days.saturating_mul(24 * 60 * 60))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchProviderSource {
    Default,
    Config,
    EnvOverride,
}

impl SearchProviderSource {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Config => "config",
            Self::EnvOverride => "env override",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchProviderResolution {
    pub provider: SearchProvider,
    pub source: SearchProviderSource,
}

/// Web search provider configuration (`[search]` table in config.toml).
#[derive(Debug, Clone, Deserialize, serde::Serialize, Default, schemars::JsonSchema)]
pub struct SearchConfig {
    /// Search provider: `bing` | `duckduckgo` | `tavily` | `bocha` | `metaso` | `baidu` | `volcengine` | `provider_native`. Default: `duckduckgo`.
    #[serde(default)]
    pub provider: Option<SearchProvider>,
    /// API key for Tavily, Bocha, Metaso, Baidu, or Volcengine. Not required for Bing or DuckDuckGo.
    /// Metaso also falls back to `METASO_API_KEY` env var (no built-in default key exists).
    /// Baidu also falls back to `BAIDU_SEARCH_API_KEY` env var.
    /// Volcengine also falls back to `VOLCENGINE_API_KEY` / `VOLCENGINE_ARK_API_KEY` / `ARK_API_KEY` env vars.
    #[serde(default)]
    pub api_key: Option<String>,
}

/// OTLP/HTTP telemetry export (`[telemetry_otlp]` table in config.toml,
/// P1-2). Opt-in: absent table means no exporter and zero network. Records
/// are OTLP/HTTP-JSON logs (`<url>/v1/logs`) carrying a stable anonymous
/// install id — never session content, never on model requests.
#[derive(Debug, Clone, Deserialize, serde::Serialize, Default, schemars::JsonSchema)]
pub struct TelemetryOtlpConfig {
    /// Collector base URL (e.g. `https://collector.example.com:4318`).
    /// Empty or absent disables the exporter entirely.
    #[serde(default)]
    pub url: Option<String>,
    /// Events channel switch (capacity decisions and kin). Default `true`
    /// when the table is present with a `url`.
    #[serde(default)]
    pub events: Option<bool>,
    /// Session-log channel switch (byte-capped per-turn summaries).
    /// Default `false`.
    #[serde(default)]
    pub session_log: Option<bool>,
}

impl TelemetryOtlpConfig {
    /// The resolved exporter inputs, or `None` when the exporter must not
    /// exist (no table, or an empty `url`) — that `None` is the
    /// zero-network-while-off contract.
    #[must_use]
    pub fn exporter_settings(&self) -> Option<(&str, bool, bool)> {
        let url = self.url.as_deref()?.trim();
        if url.is_empty() {
            return None;
        }
        Some((
            url,
            self.events.unwrap_or(true),
            self.session_log.unwrap_or(false),
        ))
    }
}

/// Re-export of the resolved retry policy (canonical home: `codesmith_agent::retry`).
pub use codesmith_agent::retry::RetryPolicy;
pub use codesmith_agent_runtime::config_types::{
    DEFAULT_MAX_SUBAGENTS, DEFAULT_SUBAGENT_API_TIMEOUT_SECS, SearchProvider, ToolOverride,
    ToolsConfig, UtilityModelConfig, VisionModelConfig,
};

/// Capacity-controller config loaded from config files/environment.
#[derive(Debug, Clone, Default, Deserialize, serde::Serialize, schemars::JsonSchema)]
pub struct CapacityConfig {
    pub enabled: Option<bool>,
    pub low_risk_max: Option<f64>,
    pub medium_risk_max: Option<f64>,
    pub severe_min_slack: Option<f64>,
    pub severe_violation_ratio: Option<f64>,
    pub refresh_cooldown_turns: Option<u64>,
    pub replan_cooldown_turns: Option<u64>,
    pub max_replay_per_turn: Option<usize>,
    pub min_turns_before_guardrail: Option<u64>,
    pub profile_window: Option<usize>,
    pub deepseek_v3_2_chat_prior: Option<f64>,
    pub deepseek_v3_2_reasoner_prior: Option<f64>,
    pub deepseek_v4_pro_prior: Option<f64>,
    pub deepseek_v4_flash_prior: Option<f64>,
    pub fallback_default_prior: Option<f64>,
}

// `RetryPolicy` and its `delay_for_attempt` impl now live in `codesmith_agent::retry`.

/// Context management configuration (append-only layered context with Flash seams).
#[derive(Debug, Clone, Deserialize, serde::Serialize, Default, schemars::JsonSchema)]
pub struct ContextConfig {
    /// Master enable for layered context management. Default: false while
    /// v0.7.5 audits V4 prefix-cache behavior.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Include a deterministic project context pack in the stable prompt
    /// prefix. Default: true; set `[context] project_pack = false` to disable.
    #[serde(default)]
    pub project_pack: Option<bool>,
    /// Verbatim window: last N turns never summarized. Default: 16.
    #[serde(default)]
    pub verbatim_window_turns: Option<usize>,
    /// Soft seam thresholds based on the active request input estimate.
    #[serde(default)]
    pub l1_threshold: Option<usize>,
    #[serde(default)]
    pub l2_threshold: Option<usize>,
    #[serde(default)]
    pub l3_threshold: Option<usize>,
    /// Hard cycle boundary. Default: 768000.
    #[serde(default)]
    pub cycle_threshold: Option<usize>,
    /// Model used for seam/briefing work. Default: "deepseek-v4-flash".
    #[serde(default)]
    pub seam_model: Option<String>,
    /// Path to a HuggingFace `tokenizer.json` (e.g. DeepSeek's) used for
    /// exact token counts across compaction, capacity, and truncation
    /// budgets. When unset (or on load failure) the chars/3 heuristic
    /// estimate is used. Download e.g.:
    /// `huggingface-cli download deepseek-ai/DeepSeek-V3 tokenizer.json
    /// --local-dir ~/.codesmith/tokenizers`
    #[serde(default)]
    pub tokenizer_path: Option<std::path::PathBuf>,
}

/// Sub-agent model overrides. Keys in `models` can be role names (`worker`,
/// `explorer`, `awaiter`) or type names (`general`, `explore`, `plan`,
/// `review`, `custom`). Per-call explicit model choices still win.
#[derive(Debug, Clone, Deserialize, serde::Serialize, Default, schemars::JsonSchema)]
pub struct SubagentsConfig {
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub worker_model: Option<String>,
    #[serde(default)]
    pub explorer_model: Option<String>,
    #[serde(default)]
    pub awaiter_model: Option<String>,
    #[serde(default)]
    pub review_model: Option<String>,
    #[serde(default)]
    pub custom_model: Option<String>,
    #[serde(default)]
    pub models: Option<HashMap<String, String>>,
    /// Per-agent-type turn-executor overrides (`[subagents.executors]`).
    /// Keys are agent-type names (`general`, `explore`, `plan`, `review`,
    /// …); values are `turn_executor` registry ids (`builtin`, `rhai`, a
    /// host-registered or dylib-contributed id). A type without an entry
    /// runs the session's `turn_executor`. Unknown ids fail loud at the
    /// child's turn assembly (a dylib-contributed id exists only there),
    /// never at config load.
    #[serde(default)]
    pub executors: Option<HashMap<String, String>>,
    /// Maximum concurrent sub-agents. Overrides the top-level max_subagents
    /// setting. Clamped to [1, MAX_SUBAGENTS].
    #[serde(default)]
    pub max_concurrent: Option<usize>,
    /// Per-step DeepSeek API timeout for sub-agent requests, in seconds. The
    /// timeout wraps `client.create_message` so a stuck single step cannot
    /// pin the parent's parent-completion wakeup channel indefinitely.
    /// Defaults to `DEFAULT_SUBAGENT_API_TIMEOUT_SECS` (120) and is clamped
    /// to `MIN_SUBAGENT_API_TIMEOUT_SECS..=MAX_SUBAGENT_API_TIMEOUT_SECS`
    /// (1..=1800). Zero or unset uses the legacy 120s default (#1806, #1808).
    #[serde(default)]
    pub api_timeout_secs: Option<u64>,
    /// Whether sub-agents inherit the FULL parent tool registry regardless of
    /// the parent's effective tool set (legacy v0.6.6 behavior). Default
    /// `false` (Plan 04 / finding F4 `restrictToSubset`): a child's tool
    /// surface is a subset of its parent's effective tools — children can
    /// never escalate beyond what the parent exposes. Set `true` to restore
    /// unrestricted full inheritance for flows that relied on the old default.
    #[serde(default)]
    pub inherit_full_registry: Option<bool>,
    /// Out-of-process sub-agent provider. Unset (default) runs children
    /// in-process; `"headless"` runs each non-team child as a
    /// `codesmith exec --json` subprocess of this binary (see
    /// `tools::subagent::headless`); `"acp"` delegates each run to an
    /// Agent-Client-Protocol stdio agent configured under
    /// `[subagents.acp]` (see `tools::subagent::acp`). Unknown names are
    /// rejected at config load.
    #[serde(default)]
    pub external_provider: Option<String>,
    /// `[subagents.acp]` — process + protocol knobs for
    /// `external_provider = "acp"`.
    #[serde(default)]
    pub acp: Option<AcpSubagentConfig>,
}

/// `[subagents.acp]` — how to spawn and bound the ACP child agent.
#[derive(Debug, Clone, Deserialize, serde::Serialize, Default, schemars::JsonSchema)]
pub struct AcpSubagentConfig {
    /// Executable to spawn (required for the `acp` provider).
    #[serde(default)]
    pub command: String,
    /// Static arguments for `command`.
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment variables layered over the parent's environment.
    #[serde(default)]
    pub env: std::collections::HashMap<String, String>,
    /// Child-run timeout in seconds. Unset uses 1800 (30 min, matching the
    /// headless provider); values below 1 clamp to 1.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

/// `[runtime]` table — engine-wide limits shared by every engine root
/// (REPL, `exec`, automation threads). The sub-agent depth-gate error
/// ("Increase via [runtime] max_spawn_depth in config.toml") points here.
#[derive(Debug, Clone, Deserialize, serde::Serialize, Default, schemars::JsonSchema)]
pub struct RuntimeConfig {
    /// Maximum sub-agent spawn depth across the whole spawn tree
    /// (`spawn_depth + 1 > max_spawn_depth` rejects). Unset falls back to
    /// [`crate::tools::subagent::DEFAULT_MAX_SPAWN_DEPTH`] (3); `0`
    /// disables sub-agent spawning entirely. A headless child inherits the
    /// *remaining* budget through `CODESMITH_SUBAGENT_DEPTH` /
    /// `CODESMITH_MAX_SPAWN_DEPTH`, which takes precedence over this value
    /// inside the child.
    #[serde(default)]
    pub max_spawn_depth: Option<u32>,
}

/// `[workflow]` table — bounds for the model-writable `workflow` tool.
///
/// Unknown keys inside the table fail at load (`deny_unknown_fields`,
/// the fail-loud serde posture; see `crates/config/src/presets.rs` for the
/// precedent) and out-of-range values fail `validate` at startup — never a
/// silent clamp.
#[derive(Debug, Clone, Deserialize, serde::Serialize, Default, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkflowConfig {
    /// Wall-clock bound for one workflow run, in seconds. Default
    /// [`codesmith_agent_runtime::workflow::DEFAULT_WORKFLOW_TIMEOUT_SECS`]
    /// (600); values of 0 or above
    /// [`codesmith_agent_runtime::workflow::MAX_WORKFLOW_TIMEOUT_SECS`]
    /// (1800) are rejected at load.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Per-run cap on sub-agents a workflow may spawn (concurrent +
    /// total). Unset → the engine default (`DEFAULT_MAX_SUBAGENTS` = 10);
    /// values of 0 or above `MAX_SUBAGENTS` (20) are rejected at load.
    #[serde(default)]
    pub max_agents: Option<u32>,
}

/// `[auto]` table — knobs for the `--model auto` / `/model auto` router.
///
/// `cost_saving` (#1207): the full cheap-routing opt-in. When `true`, the
/// router classifier runs on the configured `[utility_model]` (cheap brain)
/// and ambiguous requests resolve to the light tier. Default `false`: the
/// classifier runs on the heavy tier — the strongest available brain decides
/// who does the work — and ambiguous requests resolve to heavy.
#[derive(Debug, Clone, Deserialize, serde::Serialize, Default, schemars::JsonSchema)]
pub struct AutoConfig {
    #[serde(default)]
    pub cost_saving: Option<bool>,
    /// Explicit heavy-tier model for auto routing. Wins over the provider's
    /// default heavy model; the only way to pin the heavy tier on
    /// pass-through providers (custom gateways, OpenAI-compatible endpoints)
    /// whose catalogue the router cannot infer.
    #[serde(default)]
    pub heavy_model: Option<String>,
    /// Explicit light-tier model for auto routing. Wins over the provider's
    /// default light model (see `Config::resolve_model_tier`).
    #[serde(default)]
    pub light_model: Option<String>,
    /// Explicit model for the routing classifier itself. Default: the heavy
    /// tier. `[auto] cost_saving = true` moves the classifier to the
    /// `[utility_model]` cheap brain instead.
    #[serde(default)]
    pub router_model: Option<String>,
}

/// Capability tier for `--model auto` routing — see
/// `codesmith_agent_runtime::config_types::ModelTier`. Tier-level routing
/// keeps classifier output provider-agnostic: the tier resolves to a
/// concrete model ID for the active provider via
/// `Config::resolve_model_tier`.
pub use codesmith_agent_runtime::config_types::{AutoRouteContext, ModelTier, TierModels};

/// Provider tier pair. Providers without a distinct light model resolve
/// `Light` to their heavy default — routing up a tier is always safe,
/// routing to an ID the provider does not serve is not. Pass-through
/// providers (unknown catalogues) never reach this table; the caller falls
/// back to the effective main model instead.
fn tier_default_model_for_provider(provider: ApiProvider, tier: ModelTier) -> &'static str {
    // No Volcengine arm: it is a pass-through provider
    // (`provider_passes_model_through`), so `resolve_model_tier` falls
    // through to the effective main model before ever consulting this
    // table — keeping an arm here would contradict the table's own doc
    // (pass-through providers never reach it).
    let light = match provider {
        ApiProvider::Deepseek => DEFAULT_DEEPSEEK_FLASH_MODEL,
        ApiProvider::NvidiaNim => DEFAULT_NVIDIA_NIM_FLASH_MODEL,
        ApiProvider::Openrouter => DEFAULT_OPENROUTER_FLASH_MODEL,
        ApiProvider::Novita => DEFAULT_NOVITA_FLASH_MODEL,
        ApiProvider::Siliconflow => DEFAULT_SILICONFLOW_FLASH_MODEL,
        ApiProvider::Sglang => DEFAULT_SGLANG_FLASH_MODEL,
        ApiProvider::Vllm => DEFAULT_VLLM_FLASH_MODEL,
        ApiProvider::Openai
        | ApiProvider::Volcengine
        | ApiProvider::Atlascloud
        | ApiProvider::WanjieArk
        | ApiProvider::XiaomiMimo
        | ApiProvider::Moonshot
        | ApiProvider::Ollama
        | ApiProvider::Anthropic
        | ApiProvider::Fireworks => return heavy_model_for_provider(provider),
    };
    match tier {
        ModelTier::Heavy => heavy_model_for_provider(provider),
        ModelTier::Light => light,
    }
}

fn heavy_model_for_provider(provider: ApiProvider) -> &'static str {
    // Single source of the provider→default-model mapping lives in
    // `codesmith-config` next to `ProviderKind`; `ApiProvider::as_str`
    // values all round-trip through `ProviderKind::parse`.
    match codesmith_config::ProviderKind::parse(provider.as_str()) {
        Some(kind) => codesmith_config::heavy_model_for_provider(kind),
        None => DEFAULT_TEXT_MODEL,
    }
}

/// Resolved CLI configuration, including defaults and environment overrides.
#[derive(Debug, Clone, Default, Deserialize, serde::Serialize, schemars::JsonSchema)]
pub struct Config {
    /// Keys in the loaded config file that no config model reads — typos
    /// and stale keys (round-9 TODO-60). Filled by [`Config::load`]; never
    /// read from the file itself. Reported, not yet refused (new
    /// enforcement starts as a warning).
    #[serde(skip)]
    pub unknown_keys: Vec<String>,
    pub provider: Option<String>,
    /// Active custom provider id (ROADMAP §D2). When set, this overrides
    /// `provider` and selects the matching `[[providers.custom]]` entry by id.
    /// The host maps this to `ProviderId::Custom(id)` for `resolve_llm_client`.
    pub custom_provider: Option<String>,
    /// Selected main-turn executor id (kernel composition,
    /// `engine::executor_composition`). Kept as a raw string because the id
    /// space is open: the always-present `builtin`, any factory a host
    /// registers on the process-shared turn-executor registry, or a
    /// dylib-tier id an extension contributes at load (adopted at turn
    /// assembly). An unknown id fails loud at the first turn's assembly —
    /// not at config-validate time, which runs before extension ids exist.
    pub turn_executor: Option<String>,
    /// `[rhai_loop]` — settings for the script-driven executor
    /// (`turn_executor = "rhai"`).
    pub rhai_loop: Option<RhaiLoopToml>,
    /// `[compaction]` — compaction behavior (strategy selection).
    #[serde(default)]
    pub compaction: Option<CompactionToml>,
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    /// Optional extra HTTP headers sent to model API requests.
    pub http_headers: Option<HashMap<String, String>>,
    pub default_text_model: Option<String>,
    pub auth_mode: Option<String>,
    /// DeepSeek reasoning-effort tier: `"off" | "low" | "medium" | "high" | "max"`.
    /// Defaults to `"max"` at runtime if unset.
    pub reasoning_effort: Option<String>,
    pub tools_file: Option<String>,
    /// Native tool catalog controls. `tools_file` is the legacy external
    /// schema path; this table controls built-in tool loading policy.
    #[serde(default)]
    pub tools: Option<ToolsConfig>,
    pub skills_dir: Option<String>,
    pub mcp_config_path: Option<String>,
    pub notes_path: Option<String>,
    pub memory_path: Option<String>,
    /// When true, set `tool_choice: "required"` and opt compatible function
    /// schemas into DeepSeek beta strict mode. Schemas with root alternatives
    /// stay non-strict to avoid changing optional/one-of tool semantics.
    pub strict_tool_mode: Option<bool>,
    /// Additional system-prompt sources concatenated in declared order
    /// (#454). Paths are expanded via `expand_path` so `~` and env
    /// vars work. Project config overrides user config (replace, not
    /// merge) — that's the typical "this repo needs X plus everything
    /// I already have" pattern, where users put `~/global.md` in the
    /// project's array if they want both. Each file is loaded, capped
    /// at 100 KiB, and skipped (with a warning) on read errors so a
    /// missing optional file doesn't fail the launch.
    pub instructions: Option<Vec<String>>,
    /// Full system prompt override. Replaces the built-in assembled prompt but
    /// still preserves explicit append sections after it.
    pub system_prompt: Option<String>,
    /// Path to a file containing the full system prompt override.
    pub system_prompt_file: Option<String>,
    /// Additional system-prompt append sources rendered after the selected base.
    pub append_system_prompt: Option<Vec<String>>,
    /// Personality overlay for the system prompt: `"calm"` (default) or
    /// `"playful"`. Case-insensitive; invalid values fail `validate` at
    /// startup so typos surface immediately instead of silently falling
    /// back to calm. Presentation-only — voice and tone, never behavior.
    pub personality: Option<String>,
    pub allow_shell: Option<bool>,
    pub approval_policy: Option<String>,
    pub sandbox_mode: Option<String>,
    pub yolo: Option<bool>,
    /// Active configuration preset tier (`simple` | `full` | `experiment`,
    /// plus user/project preset files; `all` is an alias of `full`, and
    /// `middle` — the tier's name until 2026-12-07 — still resolves to it).
    /// Preset values are *baselines* applied fill-if-unset after profile and
    /// project merging: explicit keys elsewhere in this file always win,
    /// and any explicit value that differs from the selected tier turns
    /// the effective preset into `diy` (a derived state — see
    /// [`Config::effective_preset`]). Overridden by `--preset` on the CLI.
    pub preset: Option<String>,
    /// Deprecated pre-rename alias of [`Self::preset`]; still accepted so
    /// existing configs keep working (canonicalized with a warning).
    pub mode: Option<String>,
    /// Derived at startup by the preset layer: `true` when an explicit
    /// config value deviates from the selected tier, which reports the
    /// effective preset as `diy`. Never serialized.
    #[serde(skip)]
    pub preset_deviated: bool,
    /// Enable local-only telemetry: capacity-decision analytics events are
    /// written to `~/.codesmith/telemetry/events.jsonl`. Off by default; the
    /// sink is constructed pre-trust (events queue in-memory) and only
    /// attaches (writes to disk) once the workspace trust boundary passes.
    #[serde(default)]
    pub telemetry: Option<bool>,
    /// OTLP/HTTP telemetry export (`[telemetry_otlp]`). Opt-in and
    /// default-off: absent table (or empty `url`) means the exporter is
    /// never constructed — zero network. See `docs/CONFIGURATION.md`.
    #[serde(default)]
    pub telemetry_otlp: Option<TelemetryOtlpConfig>,
    /// Script Mods (§F script mod layer) controls: `enabled` gates the whole
    /// script-mod layer (discovery, `manage_mods` tool, watcher), `watch`
    /// gates only the hot-reload file watcher. Both default to `true`.
    /// Documented in `config.example.toml` + `docs/MODS.md`.
    #[serde(default)]
    pub mods: Option<ModsConfig>,
    /// Built-in slash-command controls (`[commands] disabled`): canonical
    /// names or aliases of builtin commands to hide — dispatch, `/help`,
    /// and Tab completion all skip them, while user commands and mod
    /// commands of the same name still work. Validated against the builtin
    /// table at REPL start (an unknown name fails loud). Documented in
    /// `config.example.toml` + `docs/CLI.md`.
    #[serde(default)]
    pub commands: Option<CommandsConfig>,
    /// Bounds for scheduled automation runs (`[automations] max_steps`).
    /// Defaults to [`AUTOMATION_DEFAULT_MAX_STEPS`] — see
    /// [`AutomationsConfig`].
    #[serde(default)]
    pub automations: Option<AutomationsConfig>,
    /// External sandbox backend: `"none"`, `"docker"`, `"gvisor"`,
    /// `"firecracker"` (alias `"kata-fc"`), `"gondolin"` or `"opensandbox"`.
    /// When set, exec_shell routes commands through the backend's HTTP API
    /// instead of spawning a local process.
    pub sandbox_backend: Option<String>,
    /// Base URL for the external sandbox backend (default: `"http://localhost:8080"`).
    pub sandbox_url: Option<String>,
    /// Optional API key for the external sandbox backend (sent as Bearer token).
    pub sandbox_api_key: Option<String>,
    /// Optional structured sandbox controls. Legacy top-level sandbox fields are
    /// still accepted and are merged into the runtime view for compatibility.
    #[serde(default)]
    pub sandbox: Option<SandboxConfigToml>,
    /// When true and `/usr/bin/bwrap` is present on Linux, route exec_shell
    /// through bubblewrap instead of relying solely on Landlock (#2184).
    /// Defaults to false. Requires the `bubblewrap` package to be installed
    /// separately — we do NOT vendor bwrap.
    pub prefer_bwrap: Option<bool>,
    pub managed_config_path: Option<String>,
    pub requirements_path: Option<String>,
    pub max_subagents: Option<usize>,
    pub retry: Option<RetryConfig>,
    /// Idle watchdog for streaming responses, in seconds: the maximum
    /// silence between two consecutive stream events before the stream is
    /// declared silently stalled and aborted into the transparent-retry path
    /// (P0-1). Default 120; `0` disables the watchdog; clamped to
    /// `[MIN_STREAM_IDLE_TIMEOUT_SECS, MAX_STREAM_IDLE_TIMEOUT_SECS]`
    /// (10..=3600) otherwise.
    pub stream_idle_timeout_secs: Option<u64>,
    /// Per-retry widening of the stream idle watchdog window, in seconds:
    /// each transparent retry's idle deadline grows by this amount times the
    /// retries already spent, so a provider silence gap longer than the base
    /// window doesn't kill every retry in the same silent stretch (P0-1
    /// adaptive retry). Default 30; `0` keeps the window fixed; clamped to
    /// `[0, MAX_STREAM_IDLE_RETRY_INCREMENT_SECS]` (600) otherwise.
    pub stream_idle_retry_increment_secs: Option<u64>,
    pub capacity: Option<CapacityConfig>,
    pub features: Option<FeaturesToml>,

    /// Lifecycle hooks configuration
    #[serde(default)]
    pub hooks: Option<HooksConfig>,

    /// Provider-specific credentials and defaults shared with the `codesmith` facade.
    #[serde(default)]
    pub providers: Option<ProvidersConfig>,

    /// Per-domain network policy (#135). When absent, network tools fall back
    /// to a permissive default, matching the old lenient behavior.
    #[serde(default)]
    pub network: Option<NetworkPolicyToml>,
    /// Post-turn claim checks (P3-8). When absent, the result claim
    /// verifier runs with its defaults (on).
    #[serde(default)]
    pub verification: Option<VerificationToml>,
    /// `codesmith doctor` LLM fallback layer (P3-8). When absent, the
    /// advisory analysis runs with its default (on, when findings exist
    /// and a client resolves).
    #[serde(default)]
    pub doctor: Option<DoctorToml>,

    /// Community skill installer settings (#140). When absent, installer
    /// commands fall back to the bundled defaults
    /// ([`codesmith_agent_runtime::skills::install::DEFAULT_REGISTRY_URL`] +
    /// [`codesmith_agent_runtime::skills::install::DEFAULT_MAX_SIZE_BYTES`]).
    #[serde(default)]
    pub skills: Option<SkillsConfig>,

    /// Workspace side-git snapshots (#137). Defaults to enabled with 7-day
    /// retention when the table is absent.
    #[serde(default)]
    pub snapshots: Option<SnapshotsConfig>,

    /// `[desktop]` — desktop-UI launch controls. When the resolved preset is
    /// `all` and the REPL would start, the CLI launches the desktop app
    /// instead (see `crate::desktop`).
    #[serde(default)]
    pub desktop: Option<DesktopConfig>,

    /// File-editing behavior (P0-1 parse gate). Defaults to enabled when
    /// the table is absent.
    #[serde(default)]
    pub edit: Option<EditConfig>,

    /// Web search provider configuration. When absent, defaults to DuckDuckGo.
    /// `provider` is one of `bing`, `duckduckgo`, `tavily`, `bocha`, `metaso`,
    /// `baidu`, `volcengine`, `provider_native` (see `SearchConfig`); every
    /// one but Bing and DuckDuckGo requires an `api_key`.
    #[serde(default)]
    pub search: Option<SearchConfig>,

    /// Persistent code index configuration (`[index]` table). When absent,
    /// the index is enabled with the built-in `tree-sitter` symbol backend;
    /// every capability is individually switchable. See docs/INDEX.md.
    #[serde(default)]
    pub index: Option<codesmith_index::IndexConfig>,

    /// User-level memory file (#489). On by default: the cascade in
    /// `Config::memory_enabled` turns it off for bare/simple sessions and
    /// for sessions without a persistent memory directory, and
    /// `[memory] enabled = false` / `CODESMITH_MEMORY=off` disable it
    /// explicitly.
    #[serde(default)]
    pub memory: Option<MemoryConfig>,

    /// Tunables for `--model auto` (#1207). When absent, the auto router
    /// keeps its existing balanced behaviour.
    #[serde(default)]
    pub auto: Option<AutoConfig>,

    /// Post-edit LSP diagnostics injection (#136). When absent, the engine
    /// applies the defaults documented in [`LspConfigToml`].
    #[serde(default)]
    pub lsp: Option<LspConfigToml>,

    /// Append-only layered context management with Flash seam manager (#159).
    #[serde(default)]
    pub context: ContextConfig,

    /// Sub-agent model overrides.
    #[serde(default)]
    pub subagents: Option<SubagentsConfig>,

    /// Engine recursion limits (`[runtime]` table). When absent, the
    /// documented defaults apply.
    #[serde(default)]
    pub runtime: Option<RuntimeConfig>,

    /// Bounds for the model-writable `workflow` tool (`[workflow]`
    /// table). When absent, the documented defaults apply.
    #[serde(default)]
    pub workflow: Option<WorkflowConfig>,

    /// Runtime API server tuning (`codesmith serve --http`). Currently only
    /// hosts the CORS allow-list extension (whalescale#255 / #561). When the
    /// table is absent, the daemon ships with localhost:3000 / localhost:1420
    /// / tauri://localhost as the only allowed dev origins.
    #[serde(default)]
    pub runtime_api: Option<RuntimeApiConfig>,

    /// Workshop / large-tool-output routing (#548). When absent, the global
    /// default threshold of 4 096 tokens applies and routing is active.
    #[serde(default)]
    pub workshop: Option<codesmith_agent_runtime::tools::large_output_router::WorkshopConfig>,

    /// Vision model configuration for the `image_analyze` tool.
    #[serde(default)]
    pub vision_model: Option<VisionModelConfig>,

    /// Utility model configuration — a cheap/fast secondary LLM for background
    /// assists (workshop large-output synthesis, auto-route classification,
    /// Flash seams). When absent, all assists use the main model.
    #[serde(default)]
    pub utility_model: Option<UtilityModelConfig>,

    /// Coordinator mode (Router/Worker) tunables (`[coordinator]` table).
    /// When absent, the ticket board is always available in coordinator
    /// mode and trigger polling stays off.
    #[serde(default)]
    pub coordinator: Option<CoordinatorConfig>,
}

/// `[coordinator]` table — coordinator-mode (Router/Worker) tunables.
#[derive(Debug, Clone, Deserialize, serde::Serialize, Default, schemars::JsonSchema)]
pub struct CoordinatorConfig {
    /// `[coordinator.trigger]` — inbound trigger polling (experimental
    /// GitHub notification source).
    #[serde(default)]
    pub trigger: Option<CoordinatorTriggerConfig>,
}

/// `[coordinator.trigger]` — the minimal trigger source: poll GitHub
/// notifications on an interval, admit them through a deterministic
/// fast-path filter (reason + repo + dedup), and deliver admitted
/// candidates to the coordinator session as user-role trigger cards.
///
/// Default `enabled = false`: enabling it authorizes the coordinator to act
/// on triggers (there is no observe-only tier — the volume does not warrant
/// one yet; see `crates/cli/src/coordinator/triggers.rs`).
#[derive(Debug, Clone, Deserialize, serde::Serialize, Default, schemars::JsonSchema)]
pub struct CoordinatorTriggerConfig {
    /// Enable polling. Default false.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Poll interval in minutes, clamped to 1..=1440. Default 15.
    #[serde(default)]
    pub interval_minutes: Option<u64>,
    /// Notification reasons the fast path admits. Default
    /// `["mention", "review_requested"]`.
    #[serde(default)]
    pub reasons: Option<Vec<String>>,
    /// Optional `owner/name` repository allow-list (lowercased). Empty or
    /// absent = every repository.
    #[serde(default)]
    pub repos: Option<Vec<String>>,
}

impl CoordinatorTriggerConfig {
    /// Resolve into runtime settings, applying documented defaults.
    #[must_use]
    pub fn to_trigger_settings(&self) -> crate::coordinator::triggers::TriggerSettings {
        let defaults = crate::coordinator::triggers::TriggerSettings::default();
        crate::coordinator::triggers::TriggerSettings {
            interval_minutes: self.interval_minutes.unwrap_or(defaults.interval_minutes),
            reasons: self.reasons.clone().unwrap_or(defaults.reasons),
            repos: self.repos.clone().unwrap_or_default(),
        }
        .normalized()
    }
}

/// `[runtime_api]` table — knobs for the local HTTP/SSE daemon.
#[derive(Debug, Clone, Deserialize, serde::Serialize, Default, schemars::JsonSchema)]
pub struct RuntimeApiConfig {
    /// Additional CORS origins to allow on top of the built-in defaults
    /// (`http://localhost:{3000,1420}`, `http://127.0.0.1:{3000,1420}`,
    /// `tauri://localhost`). Useful when developing a UI against a non-default
    /// dev server port (e.g. Vite's default `:5173`).
    ///
    /// Resolution order (highest priority first): `--cors-origin` CLI flag,
    /// `CODESMITH_CORS_ORIGINS` env var (comma-separated), this field. Whalescale#255 / #561.
    #[serde(default)]
    pub cors_origins: Option<Vec<String>>,
}

/// `[skills]` table — knobs for the community-skill installer.
#[derive(Debug, Clone, Deserialize, serde::Serialize, Default, schemars::JsonSchema)]
pub struct SkillsConfig {
    /// Curated registry index. `/skill install <name>` looks up the spec here.
    /// Defaults to [`codesmith_agent_runtime::skills::install::DEFAULT_REGISTRY_URL`].
    #[serde(default)]
    pub registry_url: Option<String>,
    /// Per-skill maximum *uncompressed* size in bytes. Tarballs that exceed
    /// this limit are rejected during validation. Defaults to 5 MiB.
    #[serde(default)]
    pub max_install_size_bytes: Option<u64>,
}

impl SkillsConfig {
    /// Resolve the registry URL with the bundled default.
    #[must_use]
    pub fn registry_url(&self) -> String {
        self.registry_url.clone().unwrap_or_else(|| {
            codesmith_agent_runtime::skills::install::DEFAULT_REGISTRY_URL.to_string()
        })
    }

    /// Resolve the max install size with the bundled default.
    #[must_use]
    pub fn max_install_size_bytes(&self) -> u64 {
        self.max_install_size_bytes
            .unwrap_or(codesmith_agent_runtime::skills::install::DEFAULT_MAX_SIZE_BYTES)
    }
}

/// `[verification]` table — post-turn claim checks (P3-8). See
/// `config.example.toml` for documentation.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema)]
pub struct VerificationToml {
    /// When `true` (the default), a completed turn whose final assistant
    /// message claims "tests pass / build succeeds" triggers an engine-side
    /// re-run of the verification-class command the model executed that
    /// turn; the verdict is injected before the next request and surfaced
    /// as a toast. `false` restores the pre-P3-8 behavior.
    pub result_claims: Option<bool>,
}

/// `[doctor]` table — the `codesmith doctor` LLM fallback layer (P3-8
/// step 2). See `config.example.toml` for documentation.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema)]
pub struct DoctorToml {
    /// When `true` (opt-in; the default is `false`), doctor's post-check
    /// advisory analysis runs when the deterministic checks collected
    /// warnings/errors and an LLM client resolves (utility model when
    /// configured, else the main client). `false` (or unset) keeps doctor
    /// fully deterministic.
    pub llm_fallback: Option<bool>,
}

/// `[network]` table — mirrors `codesmith_config::NetworkPolicyToml` so the live
/// CLI runtime can construct a [`codesmith_agent_runtime::network_policy::NetworkPolicy`]
/// without reaching into the workspace config crate. See `config.example.toml`
/// for documentation.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema)]
pub struct NetworkPolicyToml {
    /// Decision for hosts that are not in `allow` or `deny`. One of
    /// `"allow" | "deny" | "prompt"`. Defaults to `"prompt"`.
    #[serde(default = "default_network_decision")]
    pub default: String,
    /// Hosts that are always allowed. Subdomain rules: a leading dot
    /// (`.example.com`) matches subdomains but not the apex.
    #[serde(default)]
    pub allow: Vec<String>,
    /// Hosts that are always denied. Deny entries win over allow entries.
    #[serde(default)]
    pub deny: Vec<String>,
    /// Hostnames whose DNS may resolve to fake-IP/private proxy ranges in an
    /// explicitly trusted proxy setup. Literal IP URLs remain blocked.
    #[serde(default)]
    pub proxy: Vec<String>,
    /// Whether to record one audit-log line per outbound network call.
    /// `None` inherits the active preset's baseline (default `true`).
    #[serde(default)]
    pub audit: Option<bool>,
}

fn default_network_decision() -> String {
    "prompt".to_string()
}

impl Default for NetworkPolicyToml {
    fn default() -> Self {
        Self {
            default: default_network_decision(),
            allow: Vec::new(),
            deny: Vec::new(),
            proxy: Vec::new(),
            audit: None,
        }
    }
}

impl NetworkPolicyToml {
    /// Effective audit switch: explicit value, else the built-in default.
    #[must_use]
    pub fn audit_enabled(&self) -> bool {
        self.audit.unwrap_or(true)
    }

    /// Build a runtime [`codesmith_agent_runtime::network_policy::NetworkPolicy`] from the
    /// on-disk schema.
    #[must_use]
    pub fn into_runtime(self) -> codesmith_agent_runtime::network_policy::NetworkPolicy {
        let audit = self.audit_enabled();
        codesmith_agent_runtime::network_policy::NetworkPolicy {
            default: codesmith_agent_runtime::network_policy::Decision::parse(&self.default).into(),
            allow: self.allow,
            deny: self.deny,
            proxy: self.proxy,
            audit,
        }
    }
}

impl Config {
    /// Build the runtime network-policy decider (P1-5).
    ///
    /// When the `[network]` table is present, the user's policy is honored
    /// as before. When it is **absent**, this now returns a prompt-default
    /// decider (`NetworkPolicyToml::default()`, i.e. `default = "prompt"`)
    /// instead of the old `None` (= silently allow every host): a network
    /// tool's first call to an unapproved host raises the standard inline
    /// approval prompt (with approve-for-session dedup) rather than passing
    /// unobserved. YOLO / auto-approve sessions never see the prompt — the
    /// approval gate auto-approves under `ApprovalMode::Auto` — so the
    /// out-of-box flow there is unchanged.
    #[must_use]
    pub fn network_policy_decider(
        &self,
    ) -> codesmith_agent_runtime::network_policy::NetworkPolicyDecider {
        let toml_cfg = self.network.clone().unwrap_or_default();
        codesmith_agent_runtime::network_policy::NetworkPolicyDecider::with_default_audit(
            toml_cfg.into_runtime(),
        )
    }

    /// Script-mod layer enabled? (default `true`).
    #[must_use]
    pub fn mods_enabled(&self) -> bool {
        self.mods.as_ref().and_then(|m| m.enabled).unwrap_or(true)
    }

    /// Opt-in builtin mods to load (`[mods] builtin`), by id. Empty when
    /// unset — only the always-on default tier loads.
    #[must_use]
    pub fn builtin_mods_selected(&self) -> Vec<String> {
        self.mods
            .as_ref()
            .and_then(|m| m.builtin.clone())
            .unwrap_or_default()
    }

    /// The selected compaction strategy (`[compaction] strategy`).
    /// Defaults to `"builtin"` — the compiled algorithm.
    #[must_use]
    pub fn compaction_strategy(&self) -> String {
        self.compaction
            .as_ref()
            .and_then(|c| c.strategy.clone())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                codesmith_agent_runtime::compaction::strategy::BUILTIN_COMPACTION_STRATEGY
                    .to_string()
            })
    }

    /// The configured `[compaction] summary_model`, trimmed and
    /// non-empty. `None` — the session model writes the summary.
    #[must_use]
    pub fn compaction_summary_model(&self) -> Option<String> {
        self.compaction
            .as_ref()
            .and_then(|c| c.summary_model.clone())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    /// Step cap per turn for scheduled automation runs. `None` when unset —
    /// callers apply [`AUTOMATION_DEFAULT_MAX_STEPS`].
    #[must_use]
    pub fn automation_max_steps(&self) -> Option<u32> {
        self.automations.as_ref().and_then(|a| a.max_steps)
    }

    /// Ceiling in bytes on the run records kept per automation: the
    /// `[automations] max_run_record_bytes` value, else
    /// [`AUTOMATION_DEFAULT_MAX_RUN_RECORD_BYTES`].
    #[must_use]
    pub fn automation_max_run_record_bytes(&self) -> u64 {
        self.automations
            .as_ref()
            .and_then(|automations| automations.max_run_record_bytes)
            .unwrap_or(AUTOMATION_DEFAULT_MAX_RUN_RECORD_BYTES)
    }
}

/// `[mods]` table (§F script mod layer).
#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize, schemars::JsonSchema)]
pub struct ModsConfig {
    pub enabled: Option<bool>,
    /// Opt-in builtin mods to load, by id (the behavior-changing builtin
    /// tier — replacement/loop/strategy ports; see docs/MODS.md). An id
    /// matching no opt-in builtin fails the startup audit loudly.
    #[serde(default)]
    pub builtin: Option<Vec<String>>,
}

/// `[compaction]` table — compaction behavior. Documented in
/// `config.example.toml` + docs/CONFIGURATION.md.
#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize, schemars::JsonSchema)]
pub struct CompactionToml {
    /// Which strategy drives auto-compaction decisions: `"builtin"` (the
    /// default — the compiled algorithm) or the name a mod registered via
    /// `register_compaction_strategy` (opt-in builtin strategies ship in
    /// the binary; select the mod in `[mods] builtin` too). An unknown
    /// name is a loud per-attempt error that falls back to builtin — the
    /// strategy set is session state (mods), so unlike `turn_executor`
    /// this cannot be validated at config-load time.
    pub strategy: Option<String>,
    /// Optional model id for the compaction summary LLM call — a cheaper
    /// model may write the summary while the session model drives the
    /// conversation (dsh's `summarizationModel`). Unset — the session
    /// model summarizes.
    pub summary_model: Option<String>,
}

/// The `[rhai_loop]` config table (script-driven executor settings).
#[derive(Debug, Clone, Serialize, Deserialize, Default, schemars::JsonSchema)]
pub struct RhaiLoopToml {
    /// Pin the loop-hosting mod by id (default: the first mod that
    /// declared `register_loop`).
    pub r#mod: Option<String>,
    /// Wall-clock budget for one turn's script execution, in seconds
    /// (default 3600).
    pub timeout_secs: Option<u64>,
}

/// `[commands]` table — built-in slash-command controls.
#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize, schemars::JsonSchema)]
pub struct CommandsConfig {
    /// Builtin command names (or aliases) to disable.
    pub disabled: Option<Vec<String>>,
}

/// Default step cap per turn for scheduled (unattended) automation runs.
/// Deliberately far below the interactive engine default (`u32::MAX`):
/// nobody is watching a scheduled run to interrupt a runaway loop, so the
/// bound is what protects unattended spend.
pub const AUTOMATION_DEFAULT_MAX_STEPS: u32 = 100;

/// Default ceiling on the run records kept per automation, in bytes (see
/// [`AutomationsConfig::max_run_record_bytes`]).
pub const AUTOMATION_DEFAULT_MAX_RUN_RECORD_BYTES: u64 = 10 * 1024 * 1024 * 1024;

/// `[automations]` table — bounds for scheduled automation runs.
/// Documented in `config.example.toml` + `docs/CLI.md`.
#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize, schemars::JsonSchema)]
pub struct AutomationsConfig {
    /// Step cap per turn for scheduled (unattended) runs. Defaults to
    /// [`AUTOMATION_DEFAULT_MAX_STEPS`].
    pub max_steps: Option<u32>,
    /// Ceiling in bytes on the run records kept per automation (the summed
    /// size of its run-record files). After a record is written past the
    /// ceiling, the automation's oldest finished records are deleted until
    /// it fits. Defaults to [`AUTOMATION_DEFAULT_MAX_RUN_RECORD_BYTES`];
    /// `0` keeps every record.
    pub max_run_record_bytes: Option<u64>,
}

/// `[lsp]` table — mirrors [`crate::lsp::LspConfig`]. Documented in
/// `config.example.toml`. When omitted, defaults from `LspConfig::default()`
/// apply (enabled, 5 s poll, 20 diagnostics/file, errors only, no overrides).
#[derive(Debug, Clone, Deserialize, serde::Serialize, Default, schemars::JsonSchema)]
pub struct LspConfigToml {
    /// Master switch. Defaults to `true`.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// How long to wait for the LSP server to publish diagnostics after a
    /// `didOpen`/`didChange`. Defaults to 5000 ms.
    #[serde(default)]
    pub poll_after_edit_ms: Option<u64>,
    /// Cap on diagnostics surfaced per file. Defaults to 20.
    #[serde(default)]
    pub max_diagnostics_per_file: Option<usize>,
    /// Whether to surface warnings in addition to errors. Defaults to `false`.
    #[serde(default)]
    pub include_warnings: Option<bool>,
    /// Optional override for the `Language -> [cmd, ...args]` table. Keys
    /// are language slugs (`"rust"`, `"go"`, etc.).
    #[serde(default)]
    pub servers: Option<HashMap<String, Vec<String>>>,
}

impl LspConfigToml {
    /// Build a runtime [`crate::lsp::LspConfig`] from the on-disk schema,
    /// falling back to defaults for any unset fields.
    #[must_use]
    pub fn into_runtime(self) -> crate::lsp::LspConfig {
        let defaults = crate::lsp::LspConfig::default();
        crate::lsp::LspConfig {
            enabled: self.enabled.unwrap_or(defaults.enabled),
            poll_after_edit_ms: self
                .poll_after_edit_ms
                .unwrap_or(defaults.poll_after_edit_ms),
            max_diagnostics_per_file: self
                .max_diagnostics_per_file
                .unwrap_or(defaults.max_diagnostics_per_file),
            include_warnings: self.include_warnings.unwrap_or(defaults.include_warnings),
            servers: self.servers.unwrap_or_default(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, serde::Serialize, schemars::JsonSchema)]
pub struct ProviderConfig {
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub auth_mode: Option<String>,
    pub http_headers: Option<HashMap<String, String>>,
    /// Capability override (product-polish §1): does this provider's resolved
    /// model accept inline image content blocks? `None` defers to the static
    /// `provider_capability` model-name matrix. Set `true` for gateways
    /// fronting a vision model the matrix cannot see, `false` to force the
    /// text-reference fallback on a vision-capable model.
    pub vision: Option<bool>,
    /// Display-only model name. The REPL prints this string verbatim (banner,
    /// status line, `/status`, `/model`, …) so a gateway alias can be labelled
    /// with what actually serves it. Presentation only: the request payload,
    /// session metadata and logs keep the real `model` id.
    pub display_model: Option<String>,
    /// Context-window override in tokens for gateway deployments whose backend
    /// window the static `context_window_for_model` table cannot see. Drives
    /// the status-line 🧭 denominator, `/context` / `/tokens`, and the
    /// auto-compaction threshold. `None` defers to that table.
    pub context_window: Option<u32>,
}

/// Runtime view of a single `[[providers.custom]]` entry (ROADMAP §D2).
///
/// Mirrors [`codesmith_config::CustomProviderToml`] but lives in the CLI's own
/// runtime `Config` schema. Each entry is self-contained (own base_url/model/
/// credentials); the top-level `Config.custom_provider` selector picks one by
/// `id`. Selection + resolution is handled by [`Config::custom_provider_entry`]
/// and `resolve_llm_client`; the builtin accessor path (`api_provider` /
/// `provider_config_for`) is bypassed for custom providers.
#[derive(Debug, Clone, Default, Deserialize, serde::Serialize, schemars::JsonSchema)]
pub struct CustomProviderConfig {
    pub id: String,
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    #[allow(dead_code)]
    pub auth_mode: Option<String>,
    pub http_headers: Option<HashMap<String, String>>,
    /// Capability override (product-polish §1); see [`ProviderConfig::vision`].
    /// Custom gateways have no static matrix entry, so the effective default
    /// is `false` (text-reference fallback) unless this is set.
    pub vision: Option<bool>,
    /// Display-only model name; see [`ProviderConfig::display_model`].
    pub display_model: Option<String>,
    /// Context-window override in tokens; see [`ProviderConfig::context_window`].
    pub context_window: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize, serde::Serialize, schemars::JsonSchema)]
pub struct ProvidersConfig {
    #[serde(default)]
    pub deepseek: ProviderConfig,
    // §B3 slice 52 — `DeepseekCN` folded onto `Deepseek`; this field is now a
    // deprecated read-only legacy sink. `[providers.deepseek_cn]` tables from
    // hand-edited configs are still deserialized (no silent drop) and surfaced
    // via `Config::legacy_deepseek_cn_api_key()` as a fallback for the active
    // `Deepseek` provider's api_key. No code path writes this field.
    #[serde(default)]
    pub deepseek_cn: ProviderConfig,
    #[serde(default)]
    pub nvidia_nim: ProviderConfig,
    #[serde(default)]
    pub openai: ProviderConfig,
    #[serde(default)]
    pub atlascloud: ProviderConfig,
    #[serde(default)]
    pub wanjie_ark: ProviderConfig,
    #[serde(default)]
    pub volcengine: ProviderConfig,
    #[serde(default)]
    pub openrouter: ProviderConfig,
    #[serde(default)]
    pub xiaomi_mimo: ProviderConfig,
    #[serde(default)]
    pub novita: ProviderConfig,
    #[serde(default)]
    pub fireworks: ProviderConfig,
    #[serde(default)]
    pub siliconflow: ProviderConfig,
    #[serde(default)]
    pub moonshot: ProviderConfig,
    #[serde(default)]
    pub sglang: ProviderConfig,
    #[serde(default)]
    pub vllm: ProviderConfig,
    #[serde(default)]
    pub ollama: ProviderConfig,
    #[serde(default)]
    pub anthropic: ProviderConfig,
    /// Open set of `[[providers.custom]]` entries (ROADMAP §D2). The active
    /// entry is selected by the top-level `Config.custom_provider` id.
    #[serde(default)]
    pub custom: Vec<CustomProviderConfig>,
}

#[derive(Debug, Clone, Deserialize, serde::Serialize, Default, schemars::JsonSchema)]
struct ConfigFile {
    #[serde(flatten)]
    base: Config,
    profiles: Option<HashMap<String, Config>>,
}

#[derive(Debug, Clone, Deserialize, serde::Serialize, Default)]
struct RequirementsFile {
    #[serde(default)]
    allowed_approval_policies: Vec<String>,
    #[serde(default)]
    allowed_sandbox_modes: Vec<String>,
}

// === Config Loading ===

impl Config {
    #[must_use]
    pub fn search_provider_resolution(&self) -> SearchProviderResolution {
        if let Ok(raw) = app_env("SEARCH_PROVIDER")
            && let Some(provider) = SearchProvider::parse(&raw)
        {
            return SearchProviderResolution {
                provider,
                source: SearchProviderSource::EnvOverride,
            };
        }

        if let Some(provider) = self.search.as_ref().and_then(|search| search.provider) {
            return SearchProviderResolution {
                provider,
                source: SearchProviderSource::Config,
            };
        }

        SearchProviderResolution {
            provider: SearchProvider::default(),
            source: SearchProviderSource::Default,
        }
    }

    #[must_use]
    pub fn search_provider(&self) -> SearchProvider {
        self.search_provider_resolution().provider
    }

    /// Build the session-wide web service from `[search]`, adding the active
    /// provider's connection details for `provider_native`.
    ///
    /// `provider_native` fails loud here rather than at the first search:
    /// that backend speaks the Anthropic Messages API, and quietly falling
    /// back to a scrape would hide a misconfigured provider.
    pub fn web_service(
        &self,
    ) -> Result<std::sync::Arc<dyn codesmith_agent_runtime::web_service::WebService>> {
        let provider = self.search_provider();
        let search_key = self
            .search
            .as_ref()
            .and_then(|search| search.api_key.clone());
        let mut service =
            codesmith_tool_impls::web_service::HttpWebService::new(provider, search_key);
        if provider == SearchProvider::ProviderNative {
            service = service.with_native_search(self.provider_native_search_config()?);
        }
        Ok(std::sync::Arc::new(service))
    }

    fn provider_native_search_config(
        &self,
    ) -> Result<codesmith_tool_impls::web_service::NativeSearchConfig> {
        let provider = self.api_provider();
        anyhow::ensure!(
            self.custom_provider().is_none() && provider == ApiProvider::Anthropic,
            "`[search] provider = \"provider_native\"` requires the Anthropic API; the active \
             provider is `{}`. Set `provider = \"anthropic\"` (with `[providers.anthropic]` \
             base_url and api_key), or choose another `[search] provider`.",
            provider.as_str()
        );
        let base_url = self.provider_base_url();
        anyhow::ensure!(
            !base_url.trim().is_empty(),
            "`[search] provider = \"provider_native\"` needs `[providers.anthropic] base_url`."
        );
        let api_key = self.provider_api_key()?;
        anyhow::ensure!(
            !api_key.trim().is_empty(),
            "`[search] provider = \"provider_native\"` needs `[providers.anthropic] api_key` \
             (or ANTHROPIC_API_KEY / CLAUDE_API_KEY)."
        );
        Ok(codesmith_tool_impls::web_service::NativeSearchConfig {
            base_url,
            api_key,
            model: self.default_model(),
        })
    }

    /// Effective `[index]` configuration: config table over built-in
    /// defaults, with env overrides applied at resolution time
    /// (`CODESMITH_INDEX_ENABLED` and
    /// `CODESMITH_INDEX_SYMBOLS_BACKEND`).
    #[must_use]
    pub fn index_config(&self) -> codesmith_index::IndexConfig {
        let mut cfg = self.index.clone().unwrap_or_default();
        if let Ok(raw) = app_env("INDEX_ENABLED")
            && let Ok(value) = index_parse_bool(&raw)
        {
            cfg.enabled = Some(value);
        }
        if let Ok(raw) = app_env("INDEX_SYMBOLS_BACKEND") {
            let trimmed = raw.trim().to_string();
            if !trimmed.is_empty() {
                cfg.symbols.backend = Some(trimmed);
            }
        }
        cfg
    }

    /// Whether the session registers the code-index navigation tools
    /// (`symbol_search`, `find_references`): master switch AND the symbol
    /// capability must both be on. Session-constant so the tool catalog
    /// stays stable for the KV prefix cache.
    #[must_use]
    pub fn index_tools_enabled(&self) -> bool {
        let cfg = self.index_config();
        cfg.is_enabled() && cfg.symbols.is_enabled()
    }

    /// Return `true` if the `[auto] cost_saving = true` opt-in is set
    /// (#1207). When true, routing is fully cheap-first: the classifier runs
    /// on the `[utility_model]` cheap brain and ambiguous requests resolve
    /// to the light tier. Default: `false` — the heavy tier classifies and
    /// ambiguous requests resolve to heavy (quality-first).
    #[must_use]
    pub fn auto_cost_saving(&self) -> bool {
        self.auto
            .as_ref()
            .and_then(|a| a.cost_saving)
            .unwrap_or(false)
    }

    /// Canonicalize an explicit `[auto]` model override for the active
    /// provider — same rule as [`Self::resolve_model_tier`]'s explicit
    /// override arm: custom / pass-through providers keep the verbatim
    /// value, everything else gets slug normalization (the raw alias 400s
    /// on providers that serve slugs — deepseek-ai/..., deepseek/...).
    #[must_use]
    fn canonicalize_auto_override(&self, model: &str) -> String {
        if self.custom_provider().is_none()
            && !provider_passes_model_through(self.api_provider())
            && !self.active_provider_preserves_custom_base_url_model()
            && let Some(normalized) = normalize_model_for_provider(self.api_provider(), model)
        {
            return normalized;
        }
        model.to_string()
    }

    /// Resolve a routing tier to the concrete model ID for this
    /// configuration.
    ///
    /// Priority: an explicit `[auto] heavy_model` / `light_model` override →
    /// the active provider's tier pair → the effective main model. The last
    /// arm covers pass-through providers and custom gateways whose catalogue
    /// the router cannot infer: routing to the user's own configured model
    /// beats routing to an ID their endpoint may not serve.
    #[must_use]
    pub fn resolve_model_tier(&self, tier: ModelTier) -> String {
        let explicit = self.auto.as_ref().and_then(|a| match tier {
            ModelTier::Heavy => a.heavy_model.as_deref(),
            ModelTier::Light => a.light_model.as_deref(),
        });
        if let Some(model) = explicit.map(str::trim).filter(|m| !m.is_empty()) {
            return self.canonicalize_auto_override(model);
        }
        if self.custom_provider().is_none()
            && !provider_passes_model_through(self.api_provider())
            && !self.active_provider_preserves_custom_base_url_model()
        {
            return tier_default_model_for_provider(self.api_provider(), tier).to_string();
        }
        self.default_model()
    }

    /// Explicit `[auto] router_model` override for the routing classifier
    /// itself. `None` → the classifier picks its brain by mode: heavy tier by
    /// default, `[utility_model]` under `[auto] cost_saving = true`. The
    /// value goes through the same provider canonicalization as the
    /// heavy/light overrides — this method feeds both the main-turn router
    /// and `AutoRouteContext::router_model` (sub-agents).
    #[must_use]
    pub fn auto_router_model_override(&self) -> Option<String> {
        self.auto
            .as_ref()
            .and_then(|a| a.router_model.as_deref())
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(|model| self.canonicalize_auto_override(model))
    }

    /// Distilled auto-routing context for runtimes that route tiers without
    /// carrying the full `Config` (sub-agents).
    #[must_use]
    pub fn auto_route_context(&self) -> AutoRouteContext {
        AutoRouteContext {
            tier_models: Some(TierModels {
                heavy: self.resolve_model_tier(ModelTier::Heavy),
                light: self.resolve_model_tier(ModelTier::Light),
            }),
            router_model: self.auto_router_model_override(),
            cost_saving: self.auto_cost_saving(),
        }
    }

    /// Whether declared-deferred tools are withheld from the request and
    /// discoverable through `tool_search` (`[tools].progressive_disclosure`).
    /// The key is preset-governed, so an unset value reads as off here only
    /// after the preset layer had its chance to baseline it.
    #[must_use]
    pub fn tools_progressive_disclosure(&self) -> bool {
        self.tools
            .as_ref()
            .and_then(|tools| tools.progressive_disclosure)
            .unwrap_or(false)
    }

    #[must_use]
    pub fn tools_always_load(&self) -> std::collections::HashSet<String> {
        self.tools
            .as_ref()
            .map(|tools| {
                tools
                    .always_load
                    .iter()
                    .map(|name| name.trim())
                    .filter(|name| !name.is_empty())
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Load configuration from disk and merge with environment overrides.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// # use crate::config::Config;
    /// let config = Config::load(None, None)?;
    /// # Ok::<(), anyhow::Error>(())
    /// ```
    pub fn load(path: Option<PathBuf>, profile: Option<&str>) -> Result<Self> {
        let path = resolve_load_config_path(path);
        let mut unknown_keys = Vec::new();
        let mut config = if let Some(path) = path.as_ref() {
            if path.exists() {
                let contents = fs::read_to_string(path)
                    .with_context(|| format!("Failed to read config file: {}", path.display()))?;
                let parsed: ConfigFile = toml::from_str(&contents)
                    .with_context(|| format!("Failed to parse config file: {}", path.display()))?;
                unknown_keys = unknown_config_keys(&contents);
                if !unknown_keys.is_empty() {
                    tracing::warn!(
                        target: "codesmith::config",
                        path = %path.display(),
                        keys = ?unknown_keys,
                        "config file has keys no config model reads"
                    );
                }
                apply_profile(parsed, profile)?
            } else {
                Config::default()
            }
        } else {
            Config::default()
        };
        config.unknown_keys = unknown_keys;

        apply_env_overrides(&mut config)?;
        apply_managed_overrides(&mut config)?;
        apply_requirements(&mut config)?;
        normalize_model_config(&mut config);
        config.validate()?;
        config.warn_on_misplaced_root_base_url();
        Ok(config)
    }

    /// Surface a one-line warning when the user has set the legacy root
    /// `base_url` field but their active provider is not DeepSeek (the only
    /// provider that actually reads that field, plus an NvidiaNim back-compat
    /// sniff). Common confusion: users add `base_url = "..."` at the top of
    /// `~/.codesmith/config.toml` for ollama / vllm / openai-compat servers
    /// and wonder why it's silently ignored (#1308).
    fn warn_on_misplaced_root_base_url(&self) {
        let Some(root_base) = self.base_url.as_deref().map(str::trim) else {
            return;
        };
        if root_base.is_empty() {
            return;
        }
        // A custom provider (§D2) legitimately reuses the root base_url field
        // as its endpoint fallback — never warn for that path.
        if self.custom_provider().is_some() {
            return;
        }
        let provider = self.api_provider();
        if matches!(provider, ApiProvider::Deepseek) {
            return;
        }
        if matches!(provider, ApiProvider::NvidiaNim)
            && root_base.contains("integrate.api.nvidia.com")
        {
            return;
        }
        // Only warn if the per-provider table doesn't have an explicit
        // `base_url`, because if it does, the per-provider one wins and the
        // root field is just dead config — no behavior surprise.
        let has_provider_base = self
            .provider_config_for(provider)
            .and_then(|p| p.base_url.as_deref().map(str::trim))
            .is_some_and(|s| !s.is_empty());
        if has_provider_base {
            return;
        }
        let table = match provider {
            ApiProvider::Openai => "providers.openai",
            ApiProvider::Atlascloud => "providers.atlascloud",
            ApiProvider::WanjieArk => "providers.wanjie_ark",
            ApiProvider::Openrouter => "providers.openrouter",
            ApiProvider::XiaomiMimo => "providers.xiaomi_mimo",
            ApiProvider::Novita => "providers.novita",
            ApiProvider::Fireworks => "providers.fireworks",
            ApiProvider::Siliconflow => "providers.siliconflow",
            ApiProvider::Moonshot => "providers.moonshot",
            ApiProvider::Sglang => "providers.sglang",
            ApiProvider::Vllm => "providers.vllm",
            ApiProvider::Ollama => "providers.ollama",
            ApiProvider::Volcengine => "providers.volcengine",
            ApiProvider::NvidiaNim => "providers.nvidia_nim",
            ApiProvider::Anthropic => "providers.anthropic",
            ApiProvider::Deepseek => return,
        };
        tracing::warn!(
            "Top-level `base_url = \"{root_base}\"` is ignored for the {provider:?} provider. \
             Move it under `[{table}]` (e.g. `[{table}]\\nbase_url = \"...\"`) \
             or set the corresponding `*_BASE_URL` env var. (#1308)"
        );
    }

    /// Validate that critical config fields are present.
    pub fn validate(&self) -> Result<()> {
        // A misspelled platform (`mac`, `darwin`) matched nothing, the
        // sandbox was silently disabled for the current platform, and every
        // command ran unconfined.
        if let Some(platforms) = self
            .sandbox
            .as_ref()
            .and_then(|sandbox| sandbox.enabled_platforms.as_ref())
        {
            for platform in platforms {
                if !SANDBOX_PLATFORMS
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(platform.trim()))
                {
                    anyhow::bail!(
                        "[sandbox] enabled_platforms: unknown platform {platform:?}; \
                         use macos, linux or windows"
                    );
                }
            }
        }
        // Kernel composition — turn-executor selection is NOT validated
        // here: an id contributed by a dylib extension resolves only at
        // turn assembly (its contribution queues at load, the engine
        // adopts it generation-stamped), so a pre-load check would reject
        // a valid id. The gate is the engine's per-turn resolution — it
        // fails loud at the first turn's assembly, naming the registered
        // ids and the remedy. Hosts that register factories before the
        // engine (the host tier) may still call
        // `codesmith_agent_runtime::engine::validate_turn_executor_id`
        // themselves.
        // §D2 — custom provider escape hatch. When `custom_provider` is set,
        // it overrides the builtin `provider` field: validate the id and its
        // matching `[[providers.custom]]` entry, then skip the builtin-specific
        // checks below (provider enum + DeepSeek-namespace default_text_model).
        if let Some(id) = self.custom_provider() {
            if ApiProvider::parse(id).is_some() {
                anyhow::bail!(
                    "custom_provider '{id}' collides with a builtin provider name; \
                     use `provider = \"{id}\"` instead"
                );
            }
            if self.custom_provider_entry().is_none() {
                anyhow::bail!(
                    "custom_provider '{id}' has no matching [[providers.custom]] entry \
                     with id = \"{id}\"; declare one in config.toml"
                );
            }
        } else if let Some(provider) = self.provider.as_deref()
            && ApiProvider::parse(provider).is_none()
        {
            anyhow::bail!(
                "Invalid provider '{provider}': expected deepseek, deepseek-cn, nvidia-nim, openai, atlascloud, wanjie-ark, volcengine, openrouter, xiaomi-mimo, novita, fireworks, siliconflow, moonshot, sglang, vllm, ollama, or anthropic."
            );
        }
        if let Some(ref key) = self.api_key
            && key.trim().is_empty()
        {
            anyhow::bail!("api_key cannot be empty string");
        }
        // `with_retry` arms the budget only for a finite value above zero,
        // so a negative or NaN `[retry] total_timeout` would silently read
        // as "no cap".
        if let Some(total_timeout) = self.retry.as_ref().and_then(|retry| retry.total_timeout)
            && (total_timeout.is_nan() || total_timeout < 0.0)
        {
            anyhow::bail!(
                "[retry] total_timeout: must be a non-negative number of seconds \
                 (0 = no cap), got {total_timeout}"
            );
        }
        if let Some(name) = self.subagent_external_provider()
            && !crate::tools::subagent::headless::is_known_external_provider(name)
        {
            anyhow::bail!(
                "Unknown [subagents] external_provider '{name}'; supported: {} (unset = in-process sub-agents)",
                crate::tools::subagent::headless::KNOWN_EXTERNAL_PROVIDERS.join(", ")
            );
        }
        if self.subagent_external_provider() == Some(crate::tools::subagent::acp::ACP_PROVIDER_NAME)
            && self
                .subagents
                .as_ref()
                .and_then(|subagents| subagents.acp.as_ref())
                .map(|acp| acp.command.trim().is_empty())
                .unwrap_or(true)
        {
            anyhow::bail!(
                "[subagents] external_provider = \"acp\" requires [subagents.acp] command = \"<executable>\""
            );
        }
        if let Some(features) = &self.features {
            for key in features.entries.keys() {
                if !is_known_feature_key(key) {
                    anyhow::bail!("Unknown feature flag: {key}");
                }
            }
        }
        // Sandbox backend: validated at load, not degraded at engine build —
        // a misconfigured external backend must fail startup, never quietly
        // fall back to local (unconfined) execution.
        crate::sandbox::backend::create_backend(self)?;
        for (key, value) in [("preset", &self.preset), ("mode", &self.mode)] {
            if let Some(value) = value.as_deref()
                && value.trim().eq_ignore_ascii_case("diy")
            {
                anyhow::bail!(
                    "Invalid {key} '{value}': 'diy' is a derived state shown when your \
                     explicit config deviates from a tier; pick simple | full | \
                     experiment (or a custom preset name)"
                );
            }
        }
        // The default_text_model check is DeepSeek-namespace-specific (it
        // consults `api_provider()`, which falls back to Deepseek for a custom
        // provider). Skip it when a custom provider is active — the custom
        // entry's `model` is validated only at build time.
        if self.custom_provider().is_none()
            && let Some(model) = self.default_text_model.as_deref()
            && !model.trim().eq_ignore_ascii_case("auto")
            && !provider_passes_model_through(self.api_provider())
            && !self.active_provider_preserves_custom_base_url_model()
            && normalize_model_name(model).is_none()
        {
            anyhow::bail!(
                "Invalid default_text_model '{model}': expected auto or a model ID your \
                 provider serves (DeepSeek endpoints: deepseek-v4-pro, deepseek-v4-flash, \
                 or a deepseek-prefixed id)."
            );
        }
        // The [auto] tier overrides follow the same rule as default_text_model:
        // free-form only on pass-through providers / custom gateways.
        if let Some(auto) = self.auto.as_ref() {
            let skips_model_checks = self.custom_provider().is_some()
                || provider_passes_model_through(self.api_provider())
                || self.active_provider_preserves_custom_base_url_model();
            for (field, model) in [
                ("heavy_model", auto.heavy_model.as_deref()),
                ("light_model", auto.light_model.as_deref()),
                ("router_model", auto.router_model.as_deref()),
            ] {
                if let Some(model) = model
                    && !skips_model_checks
                    && normalize_model_name(model).is_none()
                {
                    anyhow::bail!(
                        "Invalid auto.{field} '{model}': expected a model ID your provider \
                         serves (DeepSeek endpoints: deepseek-v4-pro, deepseek-v4-flash, or a \
                         deepseek-prefixed id)."
                    );
                }
            }
        }
        if let Some(policy) = self.approval_policy.as_deref() {
            let normalized = policy.trim().to_ascii_lowercase();
            if !matches!(
                normalized.as_str(),
                "on-request" | "untrusted" | "never" | "auto" | "suggest"
            ) {
                anyhow::bail!(
                    "Invalid approval_policy '{policy}': expected on-request, untrusted, never, auto, or suggest."
                );
            }
        }
        if let Some(personality) = self.personality.as_deref()
            && crate::prompts::Personality::parse(personality).is_err()
        {
            anyhow::bail!("Invalid personality '{personality}': expected calm or playful.");
        }
        if let Some(mode) = self.sandbox_mode.as_deref() {
            let normalized = mode.trim().to_ascii_lowercase();
            if !matches!(
                normalized.as_str(),
                "read-only" | "workspace-write" | "danger-full-access" | "external-sandbox"
            ) {
                anyhow::bail!(
                    "Invalid sandbox_mode '{mode}': expected read-only, workspace-write, danger-full-access, or external-sandbox."
                );
            }
        }
        if let Some(capacity) = &self.capacity {
            if let Some(v) = capacity.low_risk_max
                && !(0.0..=1.0).contains(&v)
            {
                anyhow::bail!(
                    "Invalid capacity.low_risk_max '{v}': expected a value in [0.0, 1.0]."
                );
            }
            if let Some(v) = capacity.medium_risk_max
                && !(0.0..=1.0).contains(&v)
            {
                anyhow::bail!(
                    "Invalid capacity.medium_risk_max '{v}': expected a value in [0.0, 1.0]."
                );
            }
            if let (Some(low), Some(medium)) = (capacity.low_risk_max, capacity.medium_risk_max)
                && low > medium
            {
                anyhow::bail!(
                    "Invalid capacity thresholds: low_risk_max ({low}) must be <= medium_risk_max ({medium})."
                );
            }
            if let Some(v) = capacity.severe_violation_ratio
                && !(0.0..=1.0).contains(&v)
            {
                anyhow::bail!(
                    "Invalid capacity.severe_violation_ratio '{v}': expected a value in [0.0, 1.0]."
                );
            }
        }
        // Workflow bounds fail loud at startup, never silently clamp: a
        // typo'd timeout would otherwise wedge every workflow run at an
        // unintended bound (or kill legitimate long runs).
        if let Some(workflow) = &self.workflow {
            let max_timeout = codesmith_agent_runtime::workflow::MAX_WORKFLOW_TIMEOUT_SECS;
            if let Some(timeout) = workflow.timeout_secs
                && (timeout == 0 || timeout > max_timeout)
            {
                anyhow::bail!(
                    "Invalid workflow.timeout_secs '{timeout}': expected 1..={max_timeout}."
                );
            }
            if let Some(max_agents) = workflow.max_agents
                && (max_agents == 0 || max_agents as usize > MAX_SUBAGENTS)
            {
                anyhow::bail!(
                    "Invalid workflow.max_agents '{max_agents}': expected 1..={MAX_SUBAGENTS}."
                );
            }
        }
        Ok(())
    }

    /// Fold an explicit model choice into the right slot: the legacy root
    /// `default_text_model` for DeepSeek (a DeepSeek-only slot — the
    /// validator rejects non-DeepSeek IDs there), the provider-scoped slot
    /// for every other provider so the verbatim-passthrough path honors it
    /// rather than falling back to a DeepSeek/provider default (issue
    /// #1714). Used by the `CODESMITH_MODEL` env handoff and the top-level
    /// `--model` flag.
    pub(crate) fn set_explicit_model_override(&mut self, value: String) {
        // A selected `[[providers.custom]]` entry is the slot: folded into
        // the fallback table's slot instead, the override was accepted and
        // dropped — `default_model()` reads the entry first, so the session
        // kept requesting the entry's own model.
        if let Some(id) = self.custom_provider() {
            let id = id.to_string();
            let entry = self
                .providers
                .as_mut()
                .and_then(|providers| providers.custom.iter_mut().find(|entry| entry.id == id));
            if let Some(entry) = entry {
                entry.model = Some(value);
                return;
            }
        }
        let provider = self.api_provider();
        if matches!(provider, ApiProvider::Deepseek) {
            self.default_text_model = Some(value);
            return;
        }
        let providers = self.providers.get_or_insert_with(ProvidersConfig::default);
        let entry = match provider {
            ApiProvider::Deepseek => {
                unreachable!("DeepSeek providers are handled in the if branch above (issue #1714)")
            }
            ApiProvider::NvidiaNim => &mut providers.nvidia_nim,
            ApiProvider::Openai => &mut providers.openai,
            ApiProvider::Atlascloud => &mut providers.atlascloud,
            ApiProvider::WanjieArk => &mut providers.wanjie_ark,
            ApiProvider::Openrouter => &mut providers.openrouter,
            ApiProvider::XiaomiMimo => &mut providers.xiaomi_mimo,
            ApiProvider::Novita => &mut providers.novita,
            ApiProvider::Fireworks => &mut providers.fireworks,
            ApiProvider::Siliconflow => &mut providers.siliconflow,
            ApiProvider::Moonshot => &mut providers.moonshot,
            ApiProvider::Sglang => &mut providers.sglang,
            ApiProvider::Vllm => &mut providers.vllm,
            ApiProvider::Ollama => &mut providers.ollama,
            ApiProvider::Volcengine => &mut providers.volcengine,
            ApiProvider::Anthropic => &mut providers.anthropic,
        };
        entry.model = Some(value);
    }

    /// Fail fast when the generic `openai` provider points at a custom
    /// gateway without any explicit model. Third-party gateways do not serve
    /// the provider default, and their 403 (`model_access_denied`) gives the
    /// user nothing actionable. `exec_model` carries `codesmith exec --model`,
    /// which reaches this binary as a passthrough arg (the top-level
    /// `--model` is folded in by `load_config_from_cli_with_exec_model` and
    /// via the facade's `CODESMITH_MODEL` handoff), so it must satisfy this
    /// check separately. Env sources (`OPENAI_MODEL`, `CODESMITH_MODEL`) are
    /// already folded into the provider slot by `apply_env_overrides` before
    /// this runs.
    pub fn require_explicit_model_on_custom_gateway(&self, exec_model: Option<&str>) -> Result<()> {
        if self.custom_provider().is_some()
            || self.api_provider() != ApiProvider::Openai
            || !self.active_provider_preserves_custom_base_url_model()
        {
            return Ok(());
        }
        let has_explicit_model = exec_model.is_some_and(|model| !model.trim().is_empty())
            || self
                .provider_config()
                .and_then(|config| config.model.as_deref())
                .is_some_and(|model| !model.trim().is_empty())
            || self
                .default_text_model
                .as_deref()
                .is_some_and(|model| !model.trim().is_empty());
        if has_explicit_model {
            return Ok(());
        }
        anyhow::bail!(
            "provider 'openai' with a custom base_url requires an explicit model: \
             set OPENAI_MODEL, pass --model, or set model under [providers.openai] in config.toml"
        );
    }

    #[must_use]
    pub fn api_provider(&self) -> ApiProvider {
        self.provider
            .as_deref()
            .and_then(ApiProvider::parse)
            .unwrap_or_else(|| {
                self.base_url
                    .as_deref()
                    .filter(|base| base.contains("integrate.api.nvidia.com"))
                    .map(|_| ApiProvider::NvidiaNim)
                    .unwrap_or(ApiProvider::Deepseek)
            })
    }

    /// The active custom provider id (ROADMAP §D2), if `custom_provider` is set.
    /// When `Some`, the host resolves the LLM client via `ProviderId::Custom(id)`
    /// instead of the builtin `provider`/`api_provider` path.
    #[must_use]
    pub fn custom_provider(&self) -> Option<&str> {
        self.custom_provider
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// The `[rhai_loop]` settings resolved into engine form (read by the
    /// `rhai` turn executor; defaults when the table is absent).
    pub fn rhai_loop_settings(
        &self,
    ) -> codesmith_agent_runtime::engine::rhai_executor::RhaiLoopSettings {
        match &self.rhai_loop {
            None => codesmith_agent_runtime::engine::rhai_executor::RhaiLoopSettings::default(),
            Some(t) => codesmith_agent_runtime::engine::rhai_executor::RhaiLoopSettings {
                mod_id: t.r#mod.clone(),
                timeout_secs: t.timeout_secs.unwrap_or(3600),
            },
        }
    }

    /// Selected main-turn executor id (kernel composition,
    /// `engine::executor_composition`); defaults to the builtin production
    /// loop. An unknown id fails loud at the first turn's assembly, not in
    /// `validate` — which deliberately lets it through (the registry is
    /// process-shared and may grow after the config loads).
    pub fn turn_executor_id(&self) -> String {
        self.turn_executor
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(codesmith_agent_runtime::engine::BUILTIN_TURN_EXECUTOR_ID)
            .to_string()
    }

    /// The `[[providers.custom]]` entry matching [`custom_provider`](Self::custom_provider),
    /// if any. Resolution is by exact `id` match; a duplicate id resolves to
    /// the first declared entry — deterministic, and unlike the registry's
    /// last-wins build, which keeps the last one.
    #[must_use]
    pub fn custom_provider_entry(&self) -> Option<&CustomProviderConfig> {
        let id = self.custom_provider()?;
        self.providers
            .as_ref()
            .and_then(|providers| providers.custom.iter().find(|entry| entry.id == id))
    }

    pub(crate) fn provider_config_for(&self, provider: ApiProvider) -> Option<&ProviderConfig> {
        let providers = self.providers.as_ref()?;
        Some(match provider {
            ApiProvider::Deepseek => &providers.deepseek,
            ApiProvider::NvidiaNim => &providers.nvidia_nim,
            ApiProvider::Openai => &providers.openai,
            ApiProvider::Atlascloud => &providers.atlascloud,
            ApiProvider::WanjieArk => &providers.wanjie_ark,
            ApiProvider::Openrouter => &providers.openrouter,
            ApiProvider::XiaomiMimo => &providers.xiaomi_mimo,
            ApiProvider::Novita => &providers.novita,
            ApiProvider::Fireworks => &providers.fireworks,
            ApiProvider::Siliconflow => &providers.siliconflow,
            ApiProvider::Moonshot => &providers.moonshot,
            ApiProvider::Sglang => &providers.sglang,
            ApiProvider::Vllm => &providers.vllm,
            ApiProvider::Ollama => &providers.ollama,
            ApiProvider::Volcengine => &providers.volcengine,
            ApiProvider::Anthropic => &providers.anthropic,
        })
    }

    pub(crate) fn provider_config(&self) -> Option<&ProviderConfig> {
        self.provider_config_for(self.api_provider())
    }

    /// Whether the active provider accepts inline image content blocks for
    /// its default model (product-polish §1). See [`Self::vision_supported_for_model`].
    #[must_use]
    #[allow(dead_code)]
    pub fn vision_supported(&self) -> bool {
        self.vision_supported_for_model(&self.default_model())
    }

    /// Whether the active provider accepts inline image content blocks
    /// (product-polish §1) for the given model id. Resolution order: the
    /// `[[providers.custom]]` entry's `vision` override (custom gateways
    /// default to `false` — no static matrix entry exists), then the
    /// `[providers.<id>] vision` override, then the static
    /// `provider_capability` model-name matrix. When `false`, attached images
    /// degrade to the existing text-reference mode (`image_analyze` /
    /// `read_file` OCR chain).
    #[must_use]
    pub fn vision_supported_for_model(&self, model: &str) -> bool {
        if let Some(entry) = self.custom_provider_entry() {
            return entry.vision.unwrap_or(false);
        }
        if let Some(vision) = self.provider_config().and_then(|config| config.vision) {
            return vision;
        }
        provider_capability(self.api_provider(), model).vision_supported
    }

    /// Display-only model label for the active provider, if configured.
    /// Resolution order: the `[[providers.custom]]` entry's `display_model`,
    /// then `[providers.<id>] display_model`. Like the window override it
    /// belongs to the provider, so it keeps applying after a `/model` switch to
    /// another id on the same provider. `None` means "show the model id" (see
    /// `ReplState::model_display_label`). Presentation only — the request
    /// payload and session metadata keep the real `model` id.
    #[must_use]
    pub fn model_display_name(&self) -> Option<&str> {
        let configured = if let Some(entry) = self.custom_provider_entry() {
            entry.display_model.as_deref()
        } else {
            self.provider_config()
                .and_then(|config| config.display_model.as_deref())
        };
        configured.filter(|name| !name.trim().is_empty())
    }

    /// The configured `context_window` override only — the
    /// `[[providers.custom]]` entry's value, else `[providers.<id>]`'s. `None`
    /// when the user declared none, even if the static table knows the model:
    /// callers that already resolve a richer capability (the doctor report's
    /// provider matrix, which maps deprecated DeepSeek aliases to V4's window)
    /// use this to substitute only an explicit declaration.
    #[must_use]
    pub fn context_window_override(&self) -> Option<u32> {
        if let Some(entry) = self.custom_provider_entry() {
            entry.context_window
        } else {
            self.provider_config()
                .and_then(|config| config.context_window)
        }
    }

    /// Effective context window (tokens) for the active provider and `model`.
    ///
    /// Resolution order: [`Self::context_window_override`], the provider's
    /// capability window, then the static `context_window_for_model` table,
    /// then the 128K legacy floor. This is the same
    /// `config_types::effective_context_window` resolver the engine resolves
    /// once at construction and feeds to the preflight, capacity observation
    /// and compaction limits — so the status line, `/context`, the compaction
    /// threshold and the engine's budget always name the same window. A
    /// custom entry that sets no override still falls through to the provider
    /// capability / static table (its backend may be a model the table
    /// knows). The override belongs to the provider, not to one model id, so
    /// it keeps applying after a `/model` switch to another id on the same
    /// provider — it states what the endpoint's backend really accepts.
    /// The 128K floor makes this total: it always returns `Some`, and the
    /// `Option` stays for call-site compatibility.
    #[must_use]
    pub fn effective_context_window(&self, model: &str) -> Option<u32> {
        Some(resolve_effective_context_window(
            self.api_provider(),
            model,
            self.context_window_override(),
        ))
    }

    /// Auto-compaction trigger for `model`, honouring
    /// [`Self::effective_context_window`] and the active provider's request
    /// output cap — the two inputs of the preflight input budget the trigger
    /// is bounded by. The window→threshold formula stays in the agent crate;
    /// this only picks the window and the cap.
    #[must_use]
    pub fn compaction_threshold(&self, model: &str) -> usize {
        let Some(window) = self.effective_context_window(model) else {
            return crate::models::compaction_threshold_for_model(model);
        };
        let provider = self.api_provider();
        crate::models::compaction_threshold_for_window(
            window,
            model,
            codesmith_agent_runtime::engine::effective_max_output_tokens_for_window(
                provider, model, window,
            ),
        )
    }

    /// §B3 slice 52 — read-side fallback for hand-edited `[providers.deepseek_cn]`
    /// configs. Returns the legacy table's `api_key` (unvalidated) so callers
    /// apply the same non-empty / non-sentinel check as `provider_config_for`.
    /// Only the `api_key` field is surfaced; base_url/model defaults already
    /// match `Deepseek` (the redundant `DEFAULT_DEEPSEEKCN_BASE_URL` was deleted).
    #[must_use]
    pub(crate) fn legacy_deepseek_cn_api_key(&self) -> Option<&str> {
        self.providers.as_ref()?.deepseek_cn.api_key.as_deref()
    }

    #[must_use]
    pub fn http_headers(&self) -> HashMap<String, String> {
        let mut headers = self.http_headers.clone().unwrap_or_default();
        // §D2 — custom provider: merge the entry's headers on top of root.
        if self.custom_provider().is_some()
            && let Some(entry) = self.custom_provider_entry()
            && let Some(provider_headers) = entry.http_headers.as_ref()
        {
            headers.extend(provider_headers.clone());
        } else if self.custom_provider().is_none()
            && let Some(provider_headers) = self
                .provider_config()
                .and_then(|provider| provider.http_headers.as_ref())
        {
            // Builtin routes only: the fallback table (`[providers.deepseek]`
            // or whichever `api_provider()` falls back to) is scoped to that
            // provider, and its headers — an `Authorization` entry included
            // — must not travel to a custom gateway.
            headers.extend(provider_headers.clone());
        }
        headers.retain(|name, value| !name.trim().is_empty() && !value.trim().is_empty());
        headers
    }

    #[must_use]
    pub fn default_model(&self) -> String {
        // §D2 — custom provider: the entry's `model` passes through verbatim
        // (no DeepSeek-namespace normalization); fall back to the root model
        // fields, then a generic default. Custom endpoints are OpenAI-compat
        // and accept arbitrary model ids.
        if let Some(entry) = self.custom_provider_entry() {
            if let Some(model) = entry
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return model.to_string();
            }
            if let Some(model) = self
                .default_text_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return model.to_string();
            }
            return "deepseek-v4-pro".to_string();
        }
        let provider = self.api_provider();
        if let Some(model) = self
            .provider_config()
            .and_then(|provider| provider.model.as_deref())
        {
            if provider_passes_model_through(provider)
                || self.active_provider_preserves_custom_base_url_model()
            {
                return model.trim().to_string();
            }
            if let Some(normalized) = normalize_model_for_provider(provider, model) {
                return normalized;
            }
            // An explicit provider-scoped model that is not a recognized
            // DeepSeek alias is a deliberate custom choice for a non-DeepSeek
            // provider (e.g. `MiniMax-M2.7` on an OpenAI-compatible endpoint).
            // It must pass through verbatim rather than fall back to a
            // DeepSeek/provider default (issue #1714).
            if !matches!(provider, ApiProvider::Deepseek) {
                let trimmed = model.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
        }
        let moonshot_config = (provider == ApiProvider::Moonshot)
            .then(|| self.provider_config())
            .flatten();
        let moonshot_uses_kimi_code = moonshot_config.is_some_and(|config| {
            provider_config_uses_kimi_oauth(config)
                || config
                    .base_url
                    .as_deref()
                    .is_some_and(moonshot_base_url_uses_kimi_code)
        });
        if moonshot_uses_kimi_code {
            return DEFAULT_KIMI_CODE_MODEL.to_string();
        }
        if let Some(model) = self.default_text_model.as_deref()
            && (provider_passes_model_through(provider)
                || self.active_provider_preserves_custom_base_url_model())
        {
            return model.trim().to_string();
        }
        if let Some(model) = self.default_text_model.as_deref()
            && model.trim().eq_ignore_ascii_case("auto")
        {
            return "auto".to_string();
        }
        if let Some(model) = self.default_text_model.as_deref()
            && let Some(normalized) = normalize_model_name(model)
        {
            return model_for_provider(provider, normalized);
        }

        match provider {
            ApiProvider::Deepseek => DEFAULT_TEXT_MODEL,
            ApiProvider::NvidiaNim => DEFAULT_NVIDIA_NIM_MODEL,
            ApiProvider::Openai => DEFAULT_OPENAI_MODEL,
            ApiProvider::Atlascloud => DEFAULT_ATLASCLOUD_MODEL,
            ApiProvider::WanjieArk => DEFAULT_WANJIE_ARK_MODEL,
            ApiProvider::Openrouter => DEFAULT_OPENROUTER_MODEL,
            ApiProvider::XiaomiMimo => DEFAULT_XIAOMI_MIMO_MODEL,
            ApiProvider::Novita => DEFAULT_NOVITA_MODEL,
            ApiProvider::Fireworks => DEFAULT_FIREWORKS_MODEL,
            ApiProvider::Siliconflow => DEFAULT_SILICONFLOW_MODEL,
            ApiProvider::Moonshot => DEFAULT_MOONSHOT_MODEL,
            ApiProvider::Sglang => DEFAULT_SGLANG_MODEL,
            ApiProvider::Vllm => DEFAULT_VLLM_MODEL,
            ApiProvider::Ollama => DEFAULT_OLLAMA_MODEL,
            ApiProvider::Volcengine => DEFAULT_VOLCENGINE_MODEL,
            ApiProvider::Anthropic => DEFAULT_ANTHROPIC_MODEL,
        }
        .to_string()
    }

    /// Return the configured API base URL (normalized).
    #[must_use]
    pub fn provider_base_url(&self) -> String {
        // §D2 — custom provider: the entry's base_url wins; fall back to the
        // root `base_url` (custom endpoints legitimately reuse it). Unlike
        // builtins there is no provider-specific default URL — a custom
        // endpoint with no base_url configured returns empty and the registry
        // build reports the failure.
        if let Some(entry) = self.custom_provider_entry() {
            if let Some(base) = entry
                .base_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return base.to_string();
            }
            if let Some(base) = self
                .base_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return base.to_string();
            }
            return String::new();
        }
        let provider = self.api_provider();
        let provider_base = self
            .provider_config_for(provider)
            .and_then(|provider| provider.base_url.clone());
        // Root `base_url` is the legacy DeepSeek field; only NvidiaNim has a
        // back-compat sniff (integrate.api.nvidia.com). OpenRouter / Novita
        // were added in v0.6.7 and require explicit `[providers.<name>]`
        // entries or the corresponding `*_BASE_URL` env var.
        let root_base = match provider {
            ApiProvider::Deepseek => self.base_url.clone(),
            ApiProvider::NvidiaNim => self
                .base_url
                .as_ref()
                .filter(|base| base.contains("integrate.api.nvidia.com"))
                .cloned(),
            ApiProvider::Openai
            | ApiProvider::Atlascloud
            | ApiProvider::WanjieArk
            | ApiProvider::Openrouter
            | ApiProvider::XiaomiMimo
            | ApiProvider::Novita
            | ApiProvider::Fireworks
            | ApiProvider::Siliconflow
            | ApiProvider::Moonshot
            | ApiProvider::Sglang
            | ApiProvider::Vllm
            | ApiProvider::Ollama
            | ApiProvider::Volcengine
            | ApiProvider::Anthropic => None,
        };
        let base = provider_base.or(root_base).unwrap_or_else(|| {
            match provider {
                ApiProvider::Deepseek => DEFAULT_DEEPSEEK_BASE_URL,
                ApiProvider::NvidiaNim => DEFAULT_NVIDIA_NIM_BASE_URL,
                ApiProvider::Openai => DEFAULT_OPENAI_BASE_URL,
                ApiProvider::Atlascloud => DEFAULT_ATLASCLOUD_BASE_URL,
                ApiProvider::WanjieArk => DEFAULT_WANJIE_ARK_BASE_URL,
                ApiProvider::Openrouter => DEFAULT_OPENROUTER_BASE_URL,
                ApiProvider::XiaomiMimo => DEFAULT_XIAOMI_MIMO_BASE_URL,
                ApiProvider::Novita => DEFAULT_NOVITA_BASE_URL,
                ApiProvider::Fireworks => DEFAULT_FIREWORKS_BASE_URL,
                ApiProvider::Siliconflow => DEFAULT_SILICONFLOW_BASE_URL,
                ApiProvider::Moonshot => {
                    if self
                        .provider_config()
                        .is_some_and(provider_config_uses_kimi_oauth)
                    {
                        DEFAULT_KIMI_CODE_BASE_URL
                    } else {
                        DEFAULT_MOONSHOT_BASE_URL
                    }
                }
                ApiProvider::Sglang => DEFAULT_SGLANG_BASE_URL,
                ApiProvider::Vllm => DEFAULT_VLLM_BASE_URL,
                ApiProvider::Ollama => DEFAULT_OLLAMA_BASE_URL,
                ApiProvider::Volcengine => DEFAULT_VOLCENGINE_BASE_URL,
                ApiProvider::Anthropic => DEFAULT_ANTHROPIC_BASE_URL,
            }
            .to_string()
        });
        normalize_base_url(&base)
    }

    fn active_provider_preserves_custom_base_url_model(&self) -> bool {
        let provider = self.api_provider();
        provider_preserves_custom_base_url_model(provider, &self.provider_base_url())
    }

    pub(crate) fn model_ids_pass_through(&self) -> bool {
        let provider = self.api_provider();
        provider_passes_model_through(provider)
            || self.active_provider_preserves_custom_base_url_model()
    }

    /// Read the API key without touching credential stores.
    ///
    /// Precedence: **explicit in-memory override → provider/root config
    /// → environment**. Prompt-free callers (doctor/status, `auth`) use this;
    /// runtime client construction uses
    /// [`provider_api_key_from_secrets`](Self::provider_api_key_from_secrets).
    ///
    /// The in-memory `self.api_key` override is only honored when the user
    /// explicitly set the field (not the legacy `API_KEYRING_SENTINEL`
    /// placeholder, not empty whitespace).
    pub fn provider_api_key(&self) -> Result<String> {
        self.resolve_provider_api_key(None)
    }

    /// Read the API key for a real request path, falling back to the
    /// configured credential store before failing.
    ///
    /// Same precedence as [`provider_api_key`](Self::provider_api_key), then
    /// the secret store: a builtin reads its canonical provider slot (the
    /// lowercase slug `codesmith auth set` writes), the active
    /// `[[providers.custom]]` entry reads its own id (the slot the desktop
    /// Models page writes). This is the additive layer that makes a
    /// store-only key live at engine construction; doctor/status keep the
    /// prompt-free accessor. A store read error is logged and treated as
    /// "not configured" (matching `Secrets::resolve`) so an unavailable
    /// backend leaves the caller's missing-key error actionable.
    pub fn provider_api_key_from_secrets(
        &self,
        secrets: &codesmith_secrets::Secrets,
    ) -> Result<String> {
        self.resolve_provider_api_key(Some(secrets))
    }

    fn resolve_provider_api_key(
        &self,
        secrets: Option<&codesmith_secrets::Secrets>,
    ) -> Result<String> {
        // §D2 — custom provider: resolve from the entry's api_key, then the
        // root `api_key` (custom endpoints legitimately reuse it). There is no
        // per-id env slot for an arbitrary custom id, so env lookup is skipped
        // (a localhost endpoint still returns an empty key, matching builtins).
        if let Some(id) = self.custom_provider() {
            if let Some(entry) = self.custom_provider_entry()
                && let Some(configured) = entry.api_key.as_ref()
                && !configured.trim().is_empty()
                && configured != API_KEYRING_SENTINEL
            {
                return Ok(configured.clone());
            }
            if let Some(configured) = self.api_key.as_ref()
                && !configured.trim().is_empty()
                && configured != API_KEYRING_SENTINEL
            {
                return Ok(configured.clone());
            }
            // The credential store's custom-route slot is the entry id itself
            // (`[[providers.custom]] id`), the reference the desktop Models
            // page derives from the route name.
            if let Some(value) = stored_provider_key(secrets, id) {
                return Ok(value);
            }
            if base_url_uses_local_host(&self.provider_base_url()) {
                return Ok(String::new());
            }
            anyhow::bail!(
                "custom provider '{id}' API key not found. Set api_key in its \
                 [[providers.custom]] block (id = \"{id}\") or the root api_key in \
                 ~/.codesmith/config.toml."
            );
        }
        let provider = self.api_provider();
        let slot = match provider {
            ApiProvider::Deepseek => "deepseek",
            ApiProvider::NvidiaNim => "nvidia-nim",
            ApiProvider::Openai => "openai",
            ApiProvider::Atlascloud => "atlascloud",
            ApiProvider::WanjieArk => "wanjie-ark",
            ApiProvider::Openrouter => "openrouter",
            ApiProvider::XiaomiMimo => "xiaomi-mimo",
            ApiProvider::Novita => "novita",
            ApiProvider::Fireworks => "fireworks",
            ApiProvider::Siliconflow => "siliconflow",
            ApiProvider::Moonshot => "moonshot",
            ApiProvider::Sglang => "sglang",
            ApiProvider::Vllm => "vllm",
            ApiProvider::Ollama => "ollama",
            ApiProvider::Volcengine => "volcengine",
            ApiProvider::Anthropic => "anthropic",
        };

        // 0. DeepSeek compatibility slot. The legacy top-level `api_key`
        // belongs to DeepSeek only; provider-specific keys below must win for
        // NIM/OpenRouter/etc. so a stale DeepSeek key is not sent elsewhere.
        if matches!(provider, ApiProvider::Deepseek)
            && let Some(configured) = self.api_key.as_ref()
            && !configured.trim().is_empty()
            && configured != API_KEYRING_SENTINEL
        {
            return Ok(configured.clone());
        }

        if provider == ApiProvider::Moonshot
            && self
                .provider_config_for(provider)
                .is_some_and(provider_config_uses_kimi_oauth)
        {
            return kimi_cli_oauth_access_token();
        }

        // 1. Config file (provider-scoped slot). This intentionally wins
        // over ambient env so `codesmith auth set` fixes stale shell exports.
        if let Some(configured) = self
            .provider_config_for(provider)
            .and_then(|provider| provider.api_key.clone())
            && !configured.trim().is_empty()
        {
            return Ok(configured);
        }

        // 1b. The legacy `[providers.deepseek_cn]` table a config from
        // before the alias was folded onto `deepseek` still carries — the
        // same fallback `has_api_key_for` applies, so a key the probes
        // report is one this resolver returns (it did not: onboarding
        // skipped the key prompt, the first request failed).
        if matches!(provider, ApiProvider::Deepseek)
            && let Some(configured) = self.legacy_deepseek_cn_api_key()
            && !configured.trim().is_empty()
            && configured != API_KEYRING_SENTINEL
        {
            return Ok(configured.to_string());
        }

        // 2. Environment variables.
        if let Some(value) = codesmith_secrets::env_for(slot)
            && !value.trim().is_empty()
        {
            return Ok(value);
        }

        // 3. Credential store — only when a facade was injected (runtime
        // client construction). Prompt-free callers stop at step 2.
        if let Some(value) = stored_provider_key(secrets, slot) {
            return Ok(value);
        }

        if base_url_uses_local_host(&self.provider_base_url()) {
            return Ok(String::new());
        }

        match provider {
            ApiProvider::Deepseek => anyhow::bail!(
                "DeepSeek API key not found.\n\
                 \n\
                 1. Get a key:  https://platform.deepseek.com/api_keys\n\
                 2. Save it (works in every folder, no OS prompts):\n\
                        codesmith auth set --provider deepseek\n\
                 \n\
                 Alternatives:\n\
                   • export DEEPSEEK_API_KEY=<your-key>      (current shell only;\n\
                     also note: zsh users — exports in ~/.zshrc only reach interactive\n\
                     shells, prefer ~/.zshenv for everything)\n\
                   • api_key = \"<your-key>\"  in ~/.codesmith/config.toml"
            ),
            ApiProvider::NvidiaNim => anyhow::bail!(
                "NVIDIA NIM API key not found. Run 'codesmith auth set --provider nvidia-nim', \
                 set NVIDIA_API_KEY/NVIDIA_NIM_API_KEY, or save api_key in ~/.codesmith/config.toml \
                 with provider = \"nvidia-nim\"."
            ),
            ApiProvider::Openai => anyhow::bail!(
                "OpenAI-compatible API key not found. Run 'codesmith auth set --provider openai', \
                 set OPENAI_API_KEY, or add [providers.openai] api_key in ~/.codesmith/config.toml."
            ),
            ApiProvider::Atlascloud => anyhow::bail!(
                "AtlasCloud API key not found. Run 'codesmith auth set --provider atlascloud', \
                 set ATLASCLOUD_API_KEY, or add [providers.atlascloud] api_key in ~/.codesmith/config.toml."
            ),
            ApiProvider::WanjieArk => anyhow::bail!(
                "Wanjie Ark API key not found. Run 'codesmith auth set --provider wanjie-ark', \
                 set WANJIE_ARK_API_KEY/WANJIE_API_KEY/WANJIE_MAAS_API_KEY, or add \
                 [providers.wanjie_ark] api_key in ~/.codesmith/config.toml."
            ),
            ApiProvider::Openrouter => anyhow::bail!(
                "OpenRouter API key not found. Run 'codesmith auth set --provider openrouter', \
                 set OPENROUTER_API_KEY, or add [providers.openrouter] api_key in ~/.codesmith/config.toml."
            ),
            ApiProvider::XiaomiMimo => anyhow::bail!(
                "Xiaomi MiMo API key not found. Run 'codesmith auth set --provider xiaomi-mimo', \
                 set XIAOMI_MIMO_API_KEY/XIAOMI_API_KEY/MIMO_API_KEY, or add [providers.xiaomi_mimo] api_key in ~/.codesmith/config.toml."
            ),
            ApiProvider::Novita => anyhow::bail!(
                "Novita API key not found. Run 'codesmith auth set --provider novita', \
                 set NOVITA_API_KEY, or add [providers.novita] api_key in ~/.codesmith/config.toml."
            ),
            ApiProvider::Fireworks => anyhow::bail!(
                "Fireworks AI API key not found. Run 'codesmith auth set --provider fireworks', \
                 set FIREWORKS_API_KEY, or add [providers.fireworks] api_key in ~/.codesmith/config.toml."
            ),
            ApiProvider::Siliconflow => anyhow::bail!(
                "SiliconFlow API key not found. Run 'codesmith auth set --provider siliconflow', \
                 set SILICONFLOW_API_KEY, or add [providers.siliconflow] api_key in ~/.codesmith/config.toml."
            ),
            ApiProvider::Moonshot => anyhow::bail!(
                "Moonshot/Kimi API key not found. Run 'codesmith auth set --provider moonshot', \
                 set MOONSHOT_API_KEY/KIMI_API_KEY, or add [providers.moonshot] api_key. \
                 For a Kimi Code plan key, set [providers.moonshot] base_url = \
                 \"https://api.kimi.com/coding/v1\" and model = \"kimi-for-coding\"."
            ),
            ApiProvider::Anthropic => anyhow::bail!(
                "Anthropic API key not found. Run 'codesmith auth set --provider anthropic', \
                 set ANTHROPIC_API_KEY, or add [providers.anthropic] api_key in ~/.codesmith/config.toml."
            ),
            // Self-hosted deployments commonly run without auth on localhost.
            // Return an empty key and let the client omit the Authorization header.
            ApiProvider::Sglang
            | ApiProvider::Vllm
            | ApiProvider::Ollama
            | ApiProvider::Volcengine => Ok(String::new()),
        }
    }

    /// Resolve the skills directory path.
    #[must_use]
    pub fn skills_dir(&self) -> PathBuf {
        self.skills_dir
            .as_deref()
            .map(expand_path)
            .or_else(default_skills_dir)
            .unwrap_or_else(|| PathBuf::from("./skills"))
    }

    /// Resolve the MCP config path.
    #[must_use]
    pub fn mcp_config_path(&self) -> PathBuf {
        self.mcp_config_path
            .as_deref()
            .map(expand_path)
            .or_else(default_mcp_config_path)
            .unwrap_or_else(|| PathBuf::from("./mcp.json"))
    }

    /// Resolve the notes file path.
    #[must_use]
    pub fn notes_path(&self) -> PathBuf {
        self.notes_path
            .as_deref()
            .map(expand_path)
            .or_else(default_notes_path)
            .unwrap_or_else(|| PathBuf::from("./notes.txt"))
    }

    /// Resolve the memory file path.
    #[must_use]
    pub fn memory_path(&self) -> PathBuf {
        self.memory_path
            .as_deref()
            .map(expand_path)
            .or_else(default_memory_path)
            .unwrap_or_else(|| PathBuf::from("./memory.md"))
    }

    /// Resolve the configured `instructions = [...]` array (#454)
    /// to absolute paths, in declared order. Empty when unset or
    /// when every entry is empty after trimming. Each entry runs
    /// through `expand_path` so `~` and env vars are honoured.
    #[must_use]
    pub fn instructions_paths(&self) -> Vec<PathBuf> {
        self.instructions
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(expand_path)
            .collect()
    }

    /// Resolve append-system-prompt paths from config. Inline append content is
    /// represented by `system_prompt` / CLI sources, so config append entries are
    /// path-only for predictable TOML semantics.
    #[must_use]
    pub fn append_system_prompt_paths(&self) -> Vec<PathBuf> {
        self.append_system_prompt
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(expand_path)
            .collect()
    }

    /// Resolve the configured personality overlay. Defaults to
    /// [`crate::prompts::Personality::Calm`] when unset or empty; invalid
    /// values are rejected by [`Config::validate`] before this resolver
    /// runs, so parse failures here degrade to calm with a warning.
    #[must_use]
    pub fn personality(&self) -> crate::prompts::Personality {
        let Some(raw) = self
            .personality
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return crate::prompts::Personality::Calm;
        };
        match crate::prompts::Personality::parse(raw) {
            Ok(personality) => personality,
            Err(err) => {
                tracing::warn!(target: "config", "{err}; falling back to calm");
                crate::prompts::Personality::Calm
            }
        }
    }

    /// Resolve the configured full system-prompt override from inline config or
    /// `system_prompt_file`. Inline config wins over the file path.
    #[must_use]
    pub fn system_prompt_override_text(&self) -> Option<String> {
        if let Some(inline) = self
            .system_prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(inline.to_string());
        }
        let path = self
            .system_prompt_file
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(expand_path)?;
        match std::fs::read_to_string(&path) {
            Ok(content) if !content.trim().is_empty() => Some(content),
            Ok(_) => None,
            Err(err) => {
                tracing::warn!(
                    target: "prompt_runtime",
                    ?err,
                    ?path,
                    "skipping unreadable system_prompt_file"
                );
                None
            }
        }
    }

    /// Whether the user-memory feature is enabled, using a Claude Code-style
    /// priority cascade (highest precedence first):
    ///
    /// 1. `CODESMITH_DISABLE_AUTO_MEMORY` env — truthy closes memory, a
    ///    defined-but-falsy value (e.g. `0`/`false`) explicitly opens it.
    /// 2. bare/simple mode (`--bare` / `CODESMITH_SIMPLE` truthy) — closes memory.
    /// 3. remote mode (`CODESMITH_REMOTE` truthy) without
    ///    a `CODESMITH_REMOTE_MEMORY_DIR` — closes memory (no persistent store).
    /// 4. `[memory] enabled` in `config.toml` or `CODESMITH_MEMORY` env — the
    ///    explicit user setting.
    /// 5. default **on**.
    ///
    /// Env vars are read at call time so runtime overrides (e.g. `--bare`)
    /// take effect without reloading config.
    #[must_use]
    pub fn memory_enabled(&self) -> bool {
        self.memory_decision().enabled()
    }

    /// The step of that cascade that decides — one derivation for the switch
    /// and for the readout that names it.
    #[must_use]
    pub fn memory_decision(&self) -> MemoryDecider {
        // 1. Explicit disable env (truthy -> off; defined-falsy -> on).
        if let Ok(value) = app_env("DISABLE_AUTO_MEMORY") {
            return MemoryDecider::DisableEnv {
                disabled: parse_env_bool(&value),
            };
        }
        // 2. bare/simple mode -> off.
        if env_flag_truthy_any(&["CODESMITH_SIMPLE"]) {
            return MemoryDecider::Simple;
        }
        // 3. remote mode without a persistent memory dir -> off.
        if env_flag_truthy_any(&["CODESMITH_REMOTE"])
            && app_env("REMOTE_MEMORY_DIR")
                .map(|v| v.trim().is_empty())
                .unwrap_or(true)
        {
            return MemoryDecider::RemoteWithoutDir;
        }
        // 4. Explicit user setting (config.toml or CODESMITH_MEMORY, the latter
        //    folded into `memory.enabled` by `apply_env_overrides`).
        if let Some(enabled) = self.memory.as_ref().and_then(|m| m.enabled) {
            return MemoryDecider::Setting(enabled);
        }
        // 5. default on.
        MemoryDecider::Default
    }

    /// Whether Knowledge On Demand is enabled. Requires both `memory.enabled = true`
    /// and `memory.kod_enabled = true` in config, plus the `knowledge_on_demand`
    /// feature flag must be active.
    #[must_use]
    pub fn kod_enabled(&self) -> bool {
        self.memory_enabled()
            && self
                .memory
                .as_ref()
                .and_then(|m| m.kod_enabled)
                .unwrap_or(false)
    }

    /// Override path for the memory directory (from `[memory] directory` config).
    #[must_use]
    pub fn memory_dir_override(&self) -> Option<&str> {
        self.memory
            .as_ref()
            .and_then(|m| m.directory.as_deref())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
    }

    /// Paths excluded from the four-tier CLAUDE.md memory merge (Plan 03 /
    /// finding F1), resolved from `[memory] excludes` in config.toml. Empty
    /// by default. The engine publishes this into the
    /// `CODESMITH_MEMORY_EXCLUDES` env var at startup so all project-context
    /// load sites honour it.
    #[must_use]
    pub fn memory_excludes(&self) -> Vec<String> {
        self.memory
            .as_ref()
            .and_then(|m| m.excludes.as_deref())
            .map(|ex| {
                ex.iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Resolve the memory directory path. When KoD is enabled, this is the
    /// directory containing frontmatter-parsed `.md` memory files.
    #[must_use]
    pub fn memory_dir(&self) -> PathBuf {
        codesmith_agent_runtime::knowledge::paths::resolve_memory_dir(
            &self.memory_path(),
            self.memory_dir_override(),
        )
    }

    /// Return the configured vision model config. A table without its own
    /// `api_key` inherits the active provider's resolved key when it targets
    /// the same endpoint — the root `api_key` is DeepSeek's legacy slot, and
    /// with any other main provider every image request went out with an
    /// empty bearer.
    #[must_use]
    pub fn vision_model_config(&self) -> Option<VisionModelConfig> {
        let mut config = self.vision_model.clone()?;
        if config.api_key.is_none() {
            let same_endpoint = config
                .base_url
                .as_deref()
                .map(str::trim)
                .filter(|base| !base.is_empty())
                .is_none_or(|base| normalize_base_url(base) == self.provider_base_url());
            config.api_key = self.api_key.clone().or_else(|| {
                same_endpoint
                    .then(|| self.provider_api_key().ok())
                    .flatten()
            });
        }
        Some(config)
    }

    #[must_use]
    pub fn project_context_pack_enabled(&self) -> bool {
        self.context.project_pack.unwrap_or(true)
    }

    /// Return whether shell execution is allowed. Defaults to `false`: shell
    /// access must be opted into explicitly (GHSA-72w5-pf8h-xfp4).
    #[must_use]
    pub fn allow_shell(&self) -> bool {
        self.allow_shell.unwrap_or(false)
    }

    /// Return whether local telemetry collection is enabled. Defaults to
    /// `false`: telemetry is opt-in. When enabled, the TelemetrySink writes
    /// capacity analytics events to a local jsonl file post-trust.
    #[must_use]
    pub fn telemetry_enabled(&self) -> bool {
        self.telemetry.unwrap_or(false)
    }

    /// Build the effective runtime sandbox controls.
    #[must_use]
    pub fn sandbox_runtime_config(&self) -> SandboxRuntimeConfig {
        let mut runtime = SandboxRuntimeConfig::default();
        if let Some(backend) = self.sandbox_backend.as_deref() {
            // Map the configured id through the closed kind set; an unknown
            // id is rejected loudly by the backend factory at engine build
            // (Config::validate calls the same factory), never silently
            // degraded to local execution.
            if let Some(kind) = SandboxKind::parse(backend)
                && kind != SandboxKind::None
            {
                runtime.backend = SandboxBackendKind::External(kind);
            }
        }
        runtime.prefer_bwrap = self.prefer_bwrap.unwrap_or(false);

        if let Some(sandbox) = self.sandbox.as_ref() {
            if let Some(enabled) = sandbox.enabled {
                runtime.enabled = enabled;
            }
            if let Some(fail_if_unavailable) = sandbox.fail_if_unavailable {
                runtime.fail_if_unavailable = fail_if_unavailable;
            }
            if let Some(platforms) = sandbox.enabled_platforms.clone() {
                runtime.enabled_platforms = platforms;
            }
            if let Some(excluded) = sandbox.excluded_commands.clone() {
                runtime.excluded_commands = excluded;
            }
            if let Some(auto_allow) = sandbox.auto_allow_bash_if_sandboxed {
                runtime.auto_allow_bash_if_sandboxed = auto_allow;
            }
            if let Some(prefer_bwrap) = sandbox.prefer_bwrap {
                runtime.prefer_bwrap = prefer_bwrap;
            }
            if let Some(fs) = sandbox.filesystem.as_ref() {
                runtime.filesystem = SandboxFilesystemConfig {
                    mode: fs.mode.clone(),
                    writable_roots: fs
                        .writable_roots
                        .clone()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|value| expand_path(&value))
                        .collect(),
                    allow_read: fs
                        .allow_read
                        .clone()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|value| expand_path(&value))
                        .collect(),
                    deny_read: fs
                        .deny_read
                        .clone()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|value| expand_path(&value))
                        .collect(),
                    allow_write: fs
                        .allow_write
                        .clone()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|value| expand_path(&value))
                        .collect(),
                    deny_write: fs
                        .deny_write
                        .clone()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|value| expand_path(&value))
                        .collect(),
                    exclude_tmpdir: fs.exclude_tmpdir,
                    exclude_slash_tmp: fs.exclude_slash_tmp,
                };
            }
            if let Some(network) = sandbox.network.as_ref() {
                let mut allow = network.allow.clone().unwrap_or_default();
                if network.allow_managed_domains_only.unwrap_or(false) {
                    for domain in crate::sandbox::runtime::managed_domains() {
                        if !allow.iter().any(|existing| existing == &domain) {
                            allow.push(domain);
                        }
                    }
                }
                runtime.network = SandboxNetworkConfig {
                    enabled: network.enabled,
                    allow_managed_domains_only: network.allow_managed_domains_only.unwrap_or(false),
                    allow,
                    deny: network.deny.clone().unwrap_or_default(),
                };
            }
        }

        runtime
    }

    /// Return the maximum number of concurrent sub-agents.
    /// Checks `[subagents] max_concurrent` first, then top-level `max_subagents`,
    /// then falls back to `DEFAULT_MAX_SUBAGENTS`.
    #[must_use]
    pub fn max_subagents(&self) -> usize {
        // Check [subagents] max_concurrent first
        if let Some(subagents_cfg) = self.subagents.as_ref()
            && let Some(max) = subagents_cfg.max_concurrent
        {
            return max.clamp(1, MAX_SUBAGENTS);
        }
        // Fall back to top-level max_subagents. An explicit `0` disables
        // sub-agents entirely (the `simple` preset fills it); the clamp
        // otherwise keeps the value in range.
        match self.max_subagents.unwrap_or(DEFAULT_MAX_SUBAGENTS) {
            0 => 0,
            value => value.clamp(1, MAX_SUBAGENTS),
        }
    }

    /// Resolved maximum sub-agent spawn depth. Reads `[runtime]
    /// max_spawn_depth`; unset falls back to `DEFAULT_MAX_SPAWN_DEPTH` (3).
    /// `0` is honored — it disables sub-agent spawning entirely.
    #[must_use]
    pub fn max_spawn_depth(&self) -> u32 {
        self.runtime
            .as_ref()
            .and_then(|runtime| runtime.max_spawn_depth)
            .unwrap_or(crate::tools::subagent::DEFAULT_MAX_SPAWN_DEPTH)
    }

    /// Resolved wall-clock bound for one `workflow` tool run, in seconds.
    /// Reads `[workflow] timeout_secs`; unset falls back to
    /// `DEFAULT_WORKFLOW_TIMEOUT_SECS` (600). Out-of-range values are
    /// rejected by `validate`, not clamped here.
    #[must_use]
    pub fn workflow_timeout_secs(&self) -> u64 {
        self.workflow
            .as_ref()
            .and_then(|workflow| workflow.timeout_secs)
            .unwrap_or(codesmith_agent_runtime::workflow::DEFAULT_WORKFLOW_TIMEOUT_SECS)
    }

    /// Resolved per-run agent cap for workflow runs. `None` lets the
    /// engine apply its built-in default; an explicit value was already
    /// range-checked by `validate`.
    #[must_use]
    pub fn workflow_max_agents(&self) -> Option<u32> {
        self.workflow
            .as_ref()
            .and_then(|workflow| workflow.max_agents)
    }

    /// Resolved per-step DeepSeek API timeout for sub-agents, in seconds.
    ///
    /// Reads `[subagents] api_timeout_secs` and clamps to
    /// `[MIN_SUBAGENT_API_TIMEOUT_SECS, MAX_SUBAGENT_API_TIMEOUT_SECS]`
    /// (1..=1800). `None` or `0` resolve to the legacy
    /// `DEFAULT_SUBAGENT_API_TIMEOUT_SECS` (120) so existing configs keep
    /// their old behavior; explicit `1` is honored, useful only in fast
    /// fail-fast tests, not production (#1806, #1808).
    #[must_use]
    pub fn subagent_api_timeout_secs(&self) -> u64 {
        let raw = self
            .subagents
            .as_ref()
            .and_then(|cfg| cfg.api_timeout_secs)
            .unwrap_or(DEFAULT_SUBAGENT_API_TIMEOUT_SECS);
        if raw == 0 {
            return DEFAULT_SUBAGENT_API_TIMEOUT_SECS;
        }
        raw.clamp(MIN_SUBAGENT_API_TIMEOUT_SECS, MAX_SUBAGENT_API_TIMEOUT_SECS)
    }

    /// Resolved result claim verifier switch (P3-8). Reads `[verification]
    /// result_claims`; `None` resolves to `true` (on).
    #[must_use]
    pub fn result_claim_verifier(&self) -> bool {
        self.verification
            .as_ref()
            .and_then(|v| v.result_claims)
            .unwrap_or(true)
    }

    /// Resolved doctor LLM fallback switch (P3-8 step 2). Reads `[doctor]
    /// llm_fallback`; `None` resolves to `false` (off) — `doctor` is a
    /// local diagnostics command, so the advisory network send is opt-in.
    #[must_use]
    pub fn doctor_llm_fallback(&self) -> bool {
        self.doctor
            .as_ref()
            .and_then(|d| d.llm_fallback)
            .unwrap_or(false)
    }

    /// Resolved stream idle watchdog budget, in seconds (P0-1).
    ///
    /// Reads top-level `stream_idle_timeout_secs`. `None` resolves to
    /// `DEFAULT_STREAM_IDLE_TIMEOUT_SECS` (120); explicit `0` disables the
    /// watchdog (returned as-is so the engine maps it to `None`); anything
    /// else clamps to `[MIN_STREAM_IDLE_TIMEOUT_SECS, MAX_STREAM_IDLE_TIMEOUT_SECS]`
    /// (10..=3600).
    #[must_use]
    pub fn stream_idle_timeout_secs(&self) -> u64 {
        let raw = self
            .stream_idle_timeout_secs
            .unwrap_or(codesmith_agent_runtime::engine_config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS);
        if raw == 0 {
            return 0;
        }
        raw.clamp(MIN_STREAM_IDLE_TIMEOUT_SECS, MAX_STREAM_IDLE_TIMEOUT_SECS)
    }

    /// Resolved per-retry widening of the stream idle watchdog window, in
    /// seconds (P0-1 adaptive retry).
    ///
    /// Reads top-level `stream_idle_retry_increment_secs`. `None` resolves to
    /// `DEFAULT_STREAM_IDLE_RETRY_INCREMENT_SECS` (30); explicit `0` disables
    /// the widening (fixed window on every retry, the pre-adaptive behavior);
    /// anything else clamps to `[0, MAX_STREAM_IDLE_RETRY_INCREMENT_SECS]`
    /// (600).
    #[must_use]
    pub fn stream_idle_retry_increment_secs(&self) -> u64 {
        let raw = self.stream_idle_retry_increment_secs.unwrap_or(
            codesmith_agent_runtime::engine_config::DEFAULT_STREAM_IDLE_RETRY_INCREMENT_SECS,
        );
        raw.min(MAX_STREAM_IDLE_RETRY_INCREMENT_SECS)
    }

    /// Whether sub-agents inherit the full parent tool registry (legacy
    /// v0.6.6 behavior) or are restricted to a subset of their parent's
    /// effective tools (Plan 04 / finding F4 `restrictToSubset`).
    ///
    /// Reads `[subagents] inherit_full_registry`. Default `false` = subset
    /// posture (a child can never call a tool its parent lacks); `true`
    /// restores the old unrestricted full-inheritance default.
    #[must_use]
    pub fn subagent_inherit_full_registry(&self) -> bool {
        self.subagents
            .as_ref()
            .and_then(|cfg| cfg.inherit_full_registry)
            .unwrap_or(false)
    }

    /// Raw `[subagents] external_provider` name, trimmed; `None` = in-process
    /// sub-agents. Resolved into a provider object by
    /// `tools::subagent::headless::provider_from_config` at engine
    /// construction and validated at config load.
    #[must_use]
    pub fn subagent_external_provider(&self) -> Option<&str> {
        self.subagents
            .as_ref()
            .and_then(|cfg| cfg.external_provider.as_deref())
            .map(str::trim)
            .filter(|name| !name.is_empty())
    }

    /// Raw sub-agent model override map. Values are validated at spawn time
    /// so an invalid role/type model fails before any partial agent spawn.
    #[must_use]
    pub fn subagent_model_overrides(&self) -> HashMap<String, String> {
        let mut overrides = HashMap::new();
        let Some(cfg) = self.subagents.as_ref() else {
            return overrides;
        };

        let mut insert = |key: &str, value: &Option<String>| {
            if let Some(model) = value.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
                overrides.insert(key.to_string(), model.to_string());
            }
        };
        insert("default", &cfg.default_model);
        insert("worker", &cfg.worker_model);
        insert("general", &cfg.worker_model);
        insert("explorer", &cfg.explorer_model);
        insert("explore", &cfg.explorer_model);
        insert("awaiter", &cfg.awaiter_model);
        insert("plan", &cfg.awaiter_model);
        insert("review", &cfg.review_model);
        insert("custom", &cfg.custom_model);

        if let Some(models) = cfg.models.as_ref() {
            for (key, model) in models {
                let key = key.trim();
                let model = model.trim();
                if !key.is_empty() && !model.is_empty() {
                    overrides.insert(key.to_ascii_lowercase(), model.to_string());
                }
            }
        }

        overrides
    }

    /// Per-agent-type turn-executor override map (`[subagents.executors]`),
    /// with the same key hygiene as [`Self::subagent_model_overrides`]
    /// (trimmed, lower-cased; blank keys/values dropped). Values are raw
    /// registry ids — unknown ids fail loud at the child's turn assembly,
    /// not here.
    #[must_use]
    pub fn subagent_executor_overrides(&self) -> HashMap<String, String> {
        let mut overrides = HashMap::new();
        let Some(cfg) = self.subagents.as_ref() else {
            return overrides;
        };
        if let Some(executors) = cfg.executors.as_ref() {
            for (key, id) in executors {
                let key = key.trim();
                let id = id.trim();
                if !key.is_empty() && !id.is_empty() {
                    overrides.insert(key.to_ascii_lowercase(), id.to_string());
                }
            }
        }
        overrides
    }

    /// Return the configured DeepSeek reasoning-effort tier, if any.
    #[must_use]
    pub fn reasoning_effort(&self) -> Option<&str> {
        self.reasoning_effort.as_deref()
    }

    /// Get hooks configuration, returning default if not configured.
    pub fn hooks_config(&self) -> HooksConfig {
        self.hooks.clone().unwrap_or_default()
    }

    /// Resolve workspace side-git snapshot settings with defaults applied.
    #[must_use]
    pub fn snapshots_config(&self) -> SnapshotsConfig {
        self.snapshots.clone().unwrap_or_default()
    }

    /// Resolve file-editing (parse gate) settings with defaults applied.
    #[must_use]
    pub fn edit_config(&self) -> EditConfig {
        self.edit.clone().unwrap_or_default()
    }

    /// The explicitly selected preset: the `preset` key, falling back to
    /// the deprecated `mode` alias. `None` means no selection was made
    /// (the startup layer then applies the factory default `full`, or
    /// the preset persisted in settings).
    #[must_use]
    pub fn preset_selection(&self) -> Option<&str> {
        self.preset
            .as_deref()
            .or(self.mode.as_deref())
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    /// The effective preset reported to the user: the selected tier, or
    /// `diy` when explicit config values deviate from it. Computed by the
    /// startup preset layer (see `crate::presets::apply_config_preset`);
    /// before that runs this simply reflects the selection.
    #[must_use]
    pub fn effective_preset(&self) -> &str {
        if self.preset_deviated {
            "diy"
        } else {
            self.preset_selection().unwrap_or("full")
        }
    }

    /// Resolve enabled features from defaults and config entries.
    #[must_use]
    pub fn features(&self) -> Features {
        let mut features = Features::with_defaults();
        if let Some(table) = &self.features {
            features.apply_map(&table.entries);
        }
        features
    }

    /// Override a feature flag in memory (used by CLI overrides).
    pub fn set_feature(&mut self, key: &str, enabled: bool) -> Result<()> {
        if !is_known_feature_key(key) {
            anyhow::bail!("Unknown feature flag: {key}");
        }
        let table = self.features.get_or_insert_with(FeaturesToml::default);
        table.entries.insert(key.to_string(), enabled);
        Ok(())
    }

    /// Resolve the effective retry policy with defaults applied.
    #[must_use]
    pub fn retry_policy(&self) -> RetryPolicy {
        let defaults = RetryPolicy {
            enabled: true,
            max_retries: 3,
            initial_delay: 1.0,
            max_delay: 60.0,
            exponential_base: 2.0,
            total_timeout: 0.0,
        };

        let Some(cfg) = &self.retry else {
            return defaults;
        };

        RetryPolicy {
            enabled: cfg.enabled.unwrap_or(defaults.enabled),
            max_retries: cfg.max_retries.unwrap_or(defaults.max_retries),
            initial_delay: cfg.initial_delay.unwrap_or(defaults.initial_delay),
            max_delay: cfg.max_delay.unwrap_or(defaults.max_delay),
            exponential_base: cfg.exponential_base.unwrap_or(defaults.exponential_base),
            total_timeout: cfg.total_timeout.unwrap_or(defaults.total_timeout),
        }
    }
}

// === Defaults ===

pub(crate) use codesmith_agent_runtime::utils::effective_home_dir;
// Workspace trust + config-path helpers moved to
// `codesmith_agent_runtime::workspace_trust`; re-exported here so the rest
// of config.rs (and `crate::config::is_workspace_trusted` callers) keep resolving.
#[cfg(test)]
pub(crate) use codesmith_agent_runtime::workspace_trust::save_workspace_trust;
pub(crate) use codesmith_agent_runtime::workspace_trust::{
    default_config_path, env_config_path, expand_path, expand_pathbuf, home_config_path,
    is_workspace_trusted,
};
// Only the test module below consumes these re-exports today; the cfg gate
// keeps the non-test bin pass from flagging them as unused imports.
#[cfg(test)]
pub(crate) use codesmith_agent_runtime::workspace_trust::{
    workspace_config_key, workspace_trust_level_from_doc,
};

/// Config-file keys neither config model reads — typos and stale keys
/// (round-9 TODO-60). The file is shared: the CLI model ([`Config`], with
/// its `profiles`) and the shared model (`codesmith_config::ConfigToml`,
/// read by auth/onboarding and the app server) each skip keys only the
/// other reads, so a key counts as unknown only when both skip it (or an
/// ancestor table of it). Each model is walked directly rather than
/// through `ConfigFile`'s `flatten`, which hides skipped keys. A file that
/// does not parse yields nothing here — the loader reports that error.
pub(crate) fn unknown_config_keys(contents: &str) -> Vec<String> {
    let Ok(mut table) = toml::from_str::<toml::Table>(contents) else {
        return Vec::new();
    };
    // `serde_ignored` renders an `Option` layer as a `?` segment; the key
    // path a user wrote has none.
    let key_path = |path: &serde_ignored::Path<'_>| {
        path.to_string()
            .split('.')
            .filter(|segment| *segment != "?")
            .collect::<Vec<_>>()
            .join(".")
    };
    let shared_input = toml::Value::Table(table.clone());
    let profiles = table.remove("profiles");

    let mut cli_skipped: Vec<String> = Vec::new();
    let _: Result<Config, _> = serde_ignored::deserialize(toml::Value::Table(table), |path| {
        cli_skipped.push(key_path(&path));
    });
    match profiles {
        Some(toml::Value::Table(profiles)) => {
            for (name, profile) in profiles {
                let _: Result<Config, _> = serde_ignored::deserialize(profile, |path| {
                    cli_skipped.push(format!("profiles.{name}.{}", key_path(&path)));
                });
            }
        }
        Some(_) => cli_skipped.push("profiles".to_string()),
        None => {}
    }

    let mut shared_skipped: Vec<String> = Vec::new();
    let shared: Result<codesmith_config::ConfigToml, _> =
        serde_ignored::deserialize(shared_input, |path| shared_skipped.push(key_path(&path)));
    if let Ok(shared) = shared {
        // The shared model's catch-all keeps unknown top-level keys rather
        // than skipping them; for this check they are skipped all the same.
        shared_skipped.extend(shared.extras.keys().cloned());
    }

    let covers = |ancestor: &str, path: &str| {
        path == ancestor
            || path
                .strip_prefix(ancestor)
                .is_some_and(|rest| rest.starts_with('.'))
    };
    // Tables their owner reads and writes as raw TOML, outside both models.
    let raw_owned = [codesmith_agent_runtime::workspace_trust::PROJECTS_TABLE];
    let mut unknown: Vec<String> = Vec::new();
    for cli in &cli_skipped {
        if raw_owned.iter().any(|owned| covers(owned, cli)) {
            continue;
        }
        for shared in &shared_skipped {
            let deepest = if covers(cli, shared) {
                shared
            } else if covers(shared, cli) {
                cli
            } else {
                continue;
            };
            if !unknown.contains(deepest) {
                unknown.push(deepest.clone());
            }
        }
    }
    unknown.sort();
    unknown
}

/// `config` rendered as TOML for `codesmith config dump` (round-9 TODO-60),
/// every string value under a secret-looking key replaced by
/// `<redacted>` — by name, so a credential field added later is covered
/// without touching this function.
pub(crate) fn effective_config_toml(config: &Config) -> Result<String> {
    let mut value = toml::Value::try_from(config).context("serialize the effective config")?;
    redact_secret_values(&mut value);
    toml::to_string_pretty(&value).context("render the effective config")
}

fn redact_secret_values(value: &mut toml::Value) {
    match value {
        toml::Value::Table(table) => {
            for (key, entry) in table.iter_mut() {
                if entry.is_str() && is_secret_key(key) {
                    *entry = toml::Value::String("<redacted>".to_string());
                } else {
                    redact_secret_values(entry);
                }
            }
        }
        toml::Value::Array(items) => items.iter_mut().for_each(redact_secret_values),
        _ => {}
    }
}

fn is_secret_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase().replace('-', "_");
    key == "key"
        || key == "authorization"
        || ["api_key", "apikey", "token", "secret", "password", "cookie"]
            .iter()
            .any(|needle| key.contains(needle))
}

pub(crate) fn resolve_load_config_path(path: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(path) = path {
        return Some(expand_pathbuf(path));
    }

    if let Some(path) = env_config_path() {
        if path.exists() {
            return Some(path);
        }

        if let Some(home_path) = home_config_path()
            && home_path.exists()
        {
            return Some(home_path);
        }

        return Some(path);
    }

    home_config_path()
}

/// Create an inspectable config file on first interactive launch.
///
/// The template and secure write live in `codesmith-config`
/// (`ensure_config_file_at`); this wrapper keeps the CLI's config-path
/// resolution (explicit path → `$CODESMITH_CONFIG_PATH` → home).
pub fn ensure_config_file_exists(path: Option<PathBuf>) -> Result<Option<PathBuf>> {
    let config_path = path
        .map(expand_pathbuf)
        .or_else(default_config_path)
        .context("Failed to resolve config path: home directory not found.")?;
    if codesmith_config::ensure_config_file_at(&config_path)? {
        Ok(Some(config_path))
    } else {
        Ok(None)
    }
}

fn default_managed_config_path() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        Some(PathBuf::from("/etc/codesmith/managed_config.toml"))
    }
    #[cfg(not(unix))]
    {
        codesmith_config::codesmith_home()
            .ok()
            .map(|home| home.join("managed_config.toml"))
    }
}

fn default_requirements_path() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        Some(PathBuf::from("/etc/codesmith/requirements.toml"))
    }
    #[cfg(not(unix))]
    {
        codesmith_config::codesmith_home()
            .ok()
            .map(|home| home.join("requirements.toml"))
    }
}

fn default_skills_dir() -> Option<PathBuf> {
    codesmith_config::codesmith_home()
        .ok()
        .map(|home| home.join("skills"))
}

fn default_mcp_config_path() -> Option<PathBuf> {
    codesmith_config::codesmith_home()
        .ok()
        .map(|home| home.join("mcp.json"))
}

fn default_notes_path() -> Option<PathBuf> {
    codesmith_config::codesmith_home()
        .ok()
        .map(|home| home.join("notes.txt"))
}

fn default_memory_path() -> Option<PathBuf> {
    codesmith_config::codesmith_home()
        .ok()
        .map(|home| home.join("memory.md"))
}

// === Environment Overrides ===

fn index_parse_bool(raw: &str) -> std::result::Result<bool, ()> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" | "enabled" => Ok(true),
        "0" | "false" | "no" | "off" | "disabled" => Ok(false),
        _ => Err(()),
    }
}

/// Read an app-level env var by name suffix: `app_env("SANDBOX_MODE")` reads
/// `CODESMITH_SANDBOX_MODE`.
fn app_env(suffix: &str) -> Result<String, std::env::VarError> {
    codesmith_config::codesmith_env(suffix).ok_or(std::env::VarError::NotPresent)
}

/// Read a CodeSmith env var by its `CODESMITH_*` name. Empty values are
/// ignored so a blank shell export does not erase configured provider
/// settings.
fn codesmith_env_var(codesmith_name: &str) -> Result<String, std::env::VarError> {
    app_env(
        codesmith_name
            .strip_prefix("CODESMITH_")
            .unwrap_or(codesmith_name),
    )
}

fn parse_env_bool(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "on" | "true" | "yes" | "y" | "enabled"
    )
}

/// Returns `true` if any of the named env vars is set to a truthy value.
fn env_flag_truthy_any(names: &[&str]) -> bool {
    names.iter().any(|name| {
        std::env::var(name)
            .map(|v| parse_env_bool(&v))
            .unwrap_or(false)
    })
}

/// The step of the [`Config::memory_enabled`] cascade that decides. One
/// derivation for the switch and for the readout that names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryDecider {
    /// `CODESMITH_DISABLE_AUTO_MEMORY` is set; `disabled` is what it means.
    DisableEnv { disabled: bool },
    /// Simple mode.
    Simple,
    /// Remote mode without a persistent memory dir.
    RemoteWithoutDir,
    /// `[memory] enabled` in config.toml, or `CODESMITH_MEMORY`.
    Setting(bool),
    /// Nothing overrides the default (on).
    Default,
}

impl MemoryDecider {
    /// What this step makes [`Config::memory_enabled`] answer.
    #[must_use]
    pub fn enabled(self) -> bool {
        match self {
            Self::DisableEnv { disabled } => !disabled,
            Self::Simple | Self::RemoteWithoutDir => false,
            Self::Setting(enabled) => enabled,
            Self::Default => true,
        }
    }
}

/// The platforms `[sandbox] enabled_platforms` accepts — the vocabulary of
/// `codesmith_sandbox::runtime::current_platform`.
const SANDBOX_PLATFORMS: [&str; 3] = ["macos", "linux", "windows"];

fn parse_env_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_string)
        .collect()
}

/// `true` when the config file names no `base_url` for `provider`, so its
/// `<PROVIDER>_BASE_URL` may fill the slot. The variable is a fallback after
/// the file, like the API key: both are read from the same place, so a stale
/// exported address cannot receive a key that was corrected in config.toml.
/// `CODESMITH_BASE_URL` does not go through here — it is the launcher's
/// `--base-url` handoff, i.e. CLI level.
fn provider_base_url_is_unset(config: &Config, provider: ApiProvider) -> bool {
    let in_table = config
        .provider_config_for(provider)
        .and_then(|entry| entry.base_url.as_deref());
    // `provider_base_url` reads one more file value for NIM: the legacy root
    // `base_url` when it names the NVIDIA host.
    let legacy_root = config
        .base_url
        .as_deref()
        .filter(|_| provider == ApiProvider::NvidiaNim)
        .filter(|base| base.contains("integrate.api.nvidia.com"));
    in_table
        .into_iter()
        .chain(legacy_root)
        .all(|value| value.trim().is_empty())
}

fn apply_env_overrides(config: &mut Config) -> Result<()> {
    if let Ok(value) = codesmith_env_var("CODESMITH_PROVIDER") {
        config.provider = Some(value);
    }
    // §D2 slice 46 — `--custom-provider <id>` (forwarded by the cli dispatcher
    // as `CODESMITH_CUSTOM_PROVIDER`) selects a `[[providers.custom]]` entry,
    // overriding the config-file `custom_provider` selector. An empty value is
    // a no-op; builtin-collision and entry-existence are validated downstream
    // (`Config::validate`), matching `--provider`'s deferred validation.
    if let Ok(value) = codesmith_env_var("CODESMITH_CUSTOM_PROVIDER") {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            config.custom_provider = Some(trimmed.to_string());
        }
    }
    if let Ok(value) = codesmith_env_var("CODESMITH_BASE_URL") {
        match config.api_provider() {
            ApiProvider::Deepseek => {
                config.base_url = Some(value);
            }
            ApiProvider::NvidiaNim => {
                config
                    .providers
                    .get_or_insert_with(ProvidersConfig::default)
                    .nvidia_nim
                    .base_url = Some(value);
            }
            ApiProvider::Openai => {
                config
                    .providers
                    .get_or_insert_with(ProvidersConfig::default)
                    .openai
                    .base_url = Some(value);
            }
            ApiProvider::Openrouter => {
                config
                    .providers
                    .get_or_insert_with(ProvidersConfig::default)
                    .openrouter
                    .base_url = Some(value);
            }
            ApiProvider::XiaomiMimo => {
                config
                    .providers
                    .get_or_insert_with(ProvidersConfig::default)
                    .xiaomi_mimo
                    .base_url = Some(value);
            }
            ApiProvider::WanjieArk => {
                config
                    .providers
                    .get_or_insert_with(ProvidersConfig::default)
                    .wanjie_ark
                    .base_url = Some(value);
            }
            ApiProvider::Novita => {
                config
                    .providers
                    .get_or_insert_with(ProvidersConfig::default)
                    .novita
                    .base_url = Some(value);
            }
            ApiProvider::Fireworks => {
                config
                    .providers
                    .get_or_insert_with(ProvidersConfig::default)
                    .fireworks
                    .base_url = Some(value);
            }
            ApiProvider::Siliconflow => {
                config
                    .providers
                    .get_or_insert_with(ProvidersConfig::default)
                    .siliconflow
                    .base_url = Some(value);
            }
            ApiProvider::Moonshot => {
                config
                    .providers
                    .get_or_insert_with(ProvidersConfig::default)
                    .moonshot
                    .base_url = Some(value);
            }
            ApiProvider::Sglang => {
                config
                    .providers
                    .get_or_insert_with(ProvidersConfig::default)
                    .sglang
                    .base_url = Some(value);
            }
            ApiProvider::Vllm => {
                config
                    .providers
                    .get_or_insert_with(ProvidersConfig::default)
                    .vllm
                    .base_url = Some(value);
            }
            ApiProvider::Ollama => {
                config
                    .providers
                    .get_or_insert_with(ProvidersConfig::default)
                    .ollama
                    .base_url = Some(value);
            }
            ApiProvider::Volcengine => {
                config
                    .providers
                    .get_or_insert_with(ProvidersConfig::default)
                    .volcengine
                    .base_url = Some(value);
            }
            ApiProvider::Atlascloud => {
                config
                    .providers
                    .get_or_insert_with(ProvidersConfig::default)
                    .atlascloud
                    .base_url = Some(value);
            }
            ApiProvider::Anthropic => {
                config
                    .providers
                    .get_or_insert_with(ProvidersConfig::default)
                    .anthropic
                    .base_url = Some(value);
            }
        }
    }
    if matches!(config.api_provider(), ApiProvider::NvidiaNim)
        && provider_base_url_is_unset(config, ApiProvider::NvidiaNim)
        && let Ok(value) = std::env::var("NVIDIA_NIM_BASE_URL")
            .or_else(|_| std::env::var("NIM_BASE_URL"))
            .or_else(|_| std::env::var("NVIDIA_BASE_URL"))
    {
        config
            .providers
            .get_or_insert_with(ProvidersConfig::default)
            .nvidia_nim
            .base_url = Some(value);
    }
    // OpenAI-compatible and non-DeepSeek hosted providers are scoped only on
    // their own provider entry — the legacy root `base_url` keeps DeepSeek-only
    // semantics.
    if matches!(config.api_provider(), ApiProvider::Openai)
        && provider_base_url_is_unset(config, ApiProvider::Openai)
        && let Ok(value) = std::env::var("OPENAI_BASE_URL")
        && !value.trim().is_empty()
    {
        config
            .providers
            .get_or_insert_with(ProvidersConfig::default)
            .openai
            .base_url = Some(value);
    }
    if matches!(config.api_provider(), ApiProvider::Atlascloud)
        && provider_base_url_is_unset(config, ApiProvider::Atlascloud)
        && let Ok(value) = std::env::var("ATLASCLOUD_BASE_URL")
        && !value.trim().is_empty()
    {
        config
            .providers
            .get_or_insert_with(ProvidersConfig::default)
            .atlascloud
            .base_url = Some(value);
    }
    if matches!(config.api_provider(), ApiProvider::Openrouter)
        && provider_base_url_is_unset(config, ApiProvider::Openrouter)
        && let Ok(value) = std::env::var("OPENROUTER_BASE_URL")
        && !value.trim().is_empty()
    {
        config
            .providers
            .get_or_insert_with(ProvidersConfig::default)
            .openrouter
            .base_url = Some(value);
    }
    if matches!(config.api_provider(), ApiProvider::XiaomiMimo)
        && provider_base_url_is_unset(config, ApiProvider::XiaomiMimo)
        && let Ok(value) =
            std::env::var("XIAOMI_MIMO_BASE_URL").or_else(|_| std::env::var("MIMO_BASE_URL"))
        && !value.trim().is_empty()
    {
        config
            .providers
            .get_or_insert_with(ProvidersConfig::default)
            .xiaomi_mimo
            .base_url = Some(value);
    }
    if matches!(config.api_provider(), ApiProvider::WanjieArk)
        && provider_base_url_is_unset(config, ApiProvider::WanjieArk)
        && let Ok(value) = std::env::var("WANJIE_ARK_BASE_URL")
            .or_else(|_| std::env::var("WANJIE_BASE_URL"))
            .or_else(|_| std::env::var("WANJIE_MAAS_BASE_URL"))
        && !value.trim().is_empty()
    {
        config
            .providers
            .get_or_insert_with(ProvidersConfig::default)
            .wanjie_ark
            .base_url = Some(value);
    }
    if matches!(config.api_provider(), ApiProvider::Novita)
        && provider_base_url_is_unset(config, ApiProvider::Novita)
        && let Ok(value) = std::env::var("NOVITA_BASE_URL")
        && !value.trim().is_empty()
    {
        config
            .providers
            .get_or_insert_with(ProvidersConfig::default)
            .novita
            .base_url = Some(value);
    }
    if matches!(config.api_provider(), ApiProvider::Fireworks)
        && provider_base_url_is_unset(config, ApiProvider::Fireworks)
        && let Ok(value) = std::env::var("FIREWORKS_BASE_URL")
        && !value.trim().is_empty()
    {
        config
            .providers
            .get_or_insert_with(ProvidersConfig::default)
            .fireworks
            .base_url = Some(value);
    }
    if matches!(config.api_provider(), ApiProvider::Siliconflow)
        && provider_base_url_is_unset(config, ApiProvider::Siliconflow)
        && let Ok(value) = std::env::var("SILICONFLOW_BASE_URL")
        && !value.trim().is_empty()
    {
        config
            .providers
            .get_or_insert_with(ProvidersConfig::default)
            .siliconflow
            .base_url = Some(value);
    }
    if matches!(config.api_provider(), ApiProvider::Moonshot)
        && provider_base_url_is_unset(config, ApiProvider::Moonshot)
        && let Ok(value) =
            std::env::var("MOONSHOT_BASE_URL").or_else(|_| std::env::var("KIMI_BASE_URL"))
        && !value.trim().is_empty()
    {
        config
            .providers
            .get_or_insert_with(ProvidersConfig::default)
            .moonshot
            .base_url = Some(value);
    }
    if matches!(config.api_provider(), ApiProvider::Sglang)
        && provider_base_url_is_unset(config, ApiProvider::Sglang)
        && let Ok(value) = std::env::var("SGLANG_BASE_URL")
        && !value.trim().is_empty()
    {
        config
            .providers
            .get_or_insert_with(ProvidersConfig::default)
            .sglang
            .base_url = Some(value);
    }
    if matches!(config.api_provider(), ApiProvider::Vllm)
        && provider_base_url_is_unset(config, ApiProvider::Vllm)
        && let Ok(value) = std::env::var("VLLM_BASE_URL")
        && !value.trim().is_empty()
    {
        config
            .providers
            .get_or_insert_with(ProvidersConfig::default)
            .vllm
            .base_url = Some(value);
    }
    // A malformed value is refused, not skipped: dropped silently, no
    // header applied and the gateway's 401 pointed nowhere.
    if let Ok(value) = app_env("HTTP_HEADERS")
        && let Err(err) = parse_http_headers(&value)
    {
        return Err(err.context(format!(
            "CODESMITH_HTTP_HEADERS is not in `Name=Value` form: {value:?}"
        )));
    }
    if let Ok(value) = app_env("HTTP_HEADERS")
        && let Ok(headers) = parse_http_headers(&value)
        && !headers.is_empty()
    {
        let mut root_headers = config.http_headers.clone().unwrap_or_default();
        root_headers.extend(headers.clone());
        config.http_headers = Some(root_headers);

        let provider = config.api_provider();
        let providers = config
            .providers
            .get_or_insert_with(ProvidersConfig::default);
        let entry = match provider {
            ApiProvider::Deepseek => &mut providers.deepseek,
            ApiProvider::NvidiaNim => &mut providers.nvidia_nim,
            ApiProvider::Openai => &mut providers.openai,
            ApiProvider::Atlascloud => &mut providers.atlascloud,
            ApiProvider::WanjieArk => &mut providers.wanjie_ark,
            ApiProvider::Openrouter => &mut providers.openrouter,
            ApiProvider::XiaomiMimo => &mut providers.xiaomi_mimo,
            ApiProvider::Novita => &mut providers.novita,
            ApiProvider::Fireworks => &mut providers.fireworks,
            ApiProvider::Siliconflow => &mut providers.siliconflow,
            ApiProvider::Moonshot => &mut providers.moonshot,
            ApiProvider::Sglang => &mut providers.sglang,
            ApiProvider::Vllm => &mut providers.vllm,
            ApiProvider::Ollama => &mut providers.ollama,
            ApiProvider::Volcengine => &mut providers.volcengine,
            ApiProvider::Anthropic => &mut providers.anthropic,
        };
        let mut provider_headers = entry.http_headers.clone().unwrap_or_default();
        provider_headers.extend(headers);
        entry.http_headers = Some(provider_headers);
    }
    if matches!(config.api_provider(), ApiProvider::Anthropic)
        && provider_base_url_is_unset(config, ApiProvider::Anthropic)
        && let Ok(value) = std::env::var("ANTHROPIC_BASE_URL")
        && !value.trim().is_empty()
    {
        config
            .providers
            .get_or_insert_with(ProvidersConfig::default)
            .anthropic
            .base_url = Some(value);
    }
    if matches!(config.api_provider(), ApiProvider::Ollama)
        && provider_base_url_is_unset(config, ApiProvider::Ollama)
        && let Ok(value) = std::env::var("OLLAMA_BASE_URL")
        && !value.trim().is_empty()
    {
        config
            .providers
            .get_or_insert_with(ProvidersConfig::default)
            .ollama
            .base_url = Some(value);
    }
    // The provider-specific `*_MODEL` vars write their own provider's
    // slot. They used to write the legacy root slot, which `default_model()`
    // reads for these providers only when theirs is empty — with a model in
    // config.toml the var had no effect and nothing said so.
    if matches!(config.api_provider(), ApiProvider::Sglang)
        && let Ok(value) = std::env::var("SGLANG_MODEL")
        && !value.trim().is_empty()
    {
        config
            .providers
            .get_or_insert_with(ProvidersConfig::default)
            .sglang
            .model = Some(value);
    }
    if matches!(config.api_provider(), ApiProvider::Vllm)
        && let Ok(value) = std::env::var("VLLM_MODEL")
        && !value.trim().is_empty()
    {
        config
            .providers
            .get_or_insert_with(ProvidersConfig::default)
            .vllm
            .model = Some(value);
    }
    if matches!(config.api_provider(), ApiProvider::Ollama)
        && let Ok(value) = std::env::var("OLLAMA_MODEL")
        && !value.trim().is_empty()
    {
        config
            .providers
            .get_or_insert_with(ProvidersConfig::default)
            .ollama
            .model = Some(value);
    }
    if matches!(config.api_provider(), ApiProvider::Openai)
        && let Ok(value) = std::env::var("OPENAI_MODEL")
        && !value.trim().is_empty()
    {
        config
            .providers
            .get_or_insert_with(ProvidersConfig::default)
            .openai
            .model = Some(value);
    }
    if matches!(config.api_provider(), ApiProvider::XiaomiMimo)
        && let Ok(value) =
            std::env::var("XIAOMI_MIMO_MODEL").or_else(|_| std::env::var("MIMO_MODEL"))
    {
        config
            .providers
            .get_or_insert_with(ProvidersConfig::default)
            .xiaomi_mimo
            .model = Some(value);
    }
    if matches!(config.api_provider(), ApiProvider::Atlascloud)
        && let Ok(value) = std::env::var("ATLASCLOUD_MODEL")
        && !value.trim().is_empty()
    {
        config
            .providers
            .get_or_insert_with(ProvidersConfig::default)
            .atlascloud
            .model = Some(value);
    }
    if matches!(config.api_provider(), ApiProvider::WanjieArk)
        && let Ok(value) = std::env::var("WANJIE_ARK_MODEL")
            .or_else(|_| std::env::var("WANJIE_MODEL"))
            .or_else(|_| std::env::var("WANJIE_MAAS_MODEL"))
    {
        config
            .providers
            .get_or_insert_with(ProvidersConfig::default)
            .wanjie_ark
            .model = Some(value);
    }
    if matches!(config.api_provider(), ApiProvider::Moonshot)
        && let Ok(value) = std::env::var("MOONSHOT_MODEL")
            .or_else(|_| std::env::var("KIMI_MODEL_NAME"))
            .or_else(|_| std::env::var("KIMI_MODEL"))
    {
        config
            .providers
            .get_or_insert_with(ProvidersConfig::default)
            .moonshot
            .model = Some(value);
    }
    if matches!(config.api_provider(), ApiProvider::Siliconflow)
        && let Ok(value) = std::env::var("SILICONFLOW_MODEL")
        && !value.trim().is_empty()
    {
        config
            .providers
            .get_or_insert_with(ProvidersConfig::default)
            .siliconflow
            .model = Some(value);
    }
    if let Ok(value) = codesmith_env_var("CODESMITH_UTILITY_MODEL") {
        let utility = config
            .utility_model
            .get_or_insert_with(|| UtilityModelConfig {
                model: String::new(),
                provider: None,
                api_key: None,
                base_url: None,
            });
        utility.model = value;
    }
    // Before the `CODESMITH_MODEL` handoff: both write the same slot
    // now, and an explicit `--model` wins over the provider-specific var.
    if matches!(config.api_provider(), ApiProvider::NvidiaNim)
        && let Ok(value) = std::env::var("NVIDIA_NIM_MODEL")
        && !value.trim().is_empty()
    {
        config
            .providers
            .get_or_insert_with(ProvidersConfig::default)
            .nvidia_nim
            .model = Some(value);
    }
    if let Ok(value) = codesmith_env_var("CODESMITH_MODEL") {
        // The CLI `--model` handoff always sets CODESMITH_MODEL, never the
        // provider-specific *_MODEL var. Slot selection lives in
        // [`Config::set_explicit_model_override`].
        config.set_explicit_model_override(value);
    }
    if let Ok(value) = app_env("SKILLS_DIR") {
        config.skills_dir = Some(value);
    }
    if let Ok(value) = app_env("MCP_CONFIG") {
        config.mcp_config_path = Some(value);
    }
    if let Ok(value) = app_env("NOTES_PATH") {
        config.notes_path = Some(value);
    }
    if let Ok(value) = app_env("MEMORY_PATH") {
        config.memory_path = Some(value);
    }
    if let Ok(value) = app_env("MEMORY") {
        let on = parse_env_bool(&value);
        config
            .memory
            .get_or_insert_with(MemoryConfig::default)
            .enabled = Some(on);
    }
    if let Ok(value) = app_env("ALLOW_SHELL") {
        config.allow_shell = Some(parse_env_bool(&value));
    }
    if let Ok(value) = app_env("APPROVAL_POLICY") {
        config.approval_policy = Some(value);
    }
    if let Ok(value) = app_env("SANDBOX_MODE") {
        config.sandbox_mode = Some(value);
    }
    if let Ok(value) = app_env("YOLO") {
        config.yolo = Some(parse_env_bool(&value));
    }
    if let Ok(value) = app_env("SANDBOX_BACKEND") {
        config.sandbox_backend = Some(value);
    }
    if let Ok(value) = app_env("SANDBOX_URL") {
        config.sandbox_url = Some(value);
    }
    if let Ok(value) = app_env("SANDBOX_API_KEY") {
        config.sandbox_api_key = Some(value);
    }
    if let Ok(value) = app_env("PREFER_BWRAP") {
        let on = parse_env_bool(&value);
        config.prefer_bwrap = Some(on);
        config
            .sandbox
            .get_or_insert_with(SandboxConfigToml::default)
            .prefer_bwrap = Some(on);
    }
    if let Ok(value) = app_env("SANDBOX_ENABLED") {
        config
            .sandbox
            .get_or_insert_with(SandboxConfigToml::default)
            .enabled = Some(parse_env_bool(&value));
    }
    if let Ok(value) = app_env("SANDBOX_FAIL_IF_UNAVAILABLE") {
        config
            .sandbox
            .get_or_insert_with(SandboxConfigToml::default)
            .fail_if_unavailable = Some(parse_env_bool(&value));
    }
    if let Ok(value) = app_env("SANDBOX_ENABLED_PLATFORMS") {
        config
            .sandbox
            .get_or_insert_with(SandboxConfigToml::default)
            .enabled_platforms = Some(parse_env_list(&value));
    }
    if let Ok(value) = app_env("SANDBOX_EXCLUDED_COMMANDS") {
        config
            .sandbox
            .get_or_insert_with(SandboxConfigToml::default)
            .excluded_commands = Some(parse_env_list(&value));
    }
    if let Ok(value) = app_env("AUTO_ALLOW_BASH_IF_SANDBOXED") {
        config
            .sandbox
            .get_or_insert_with(SandboxConfigToml::default)
            .auto_allow_bash_if_sandboxed = Some(parse_env_bool(&value));
    }
    if let Ok(value) = app_env("MANAGED_CONFIG_PATH") {
        config.managed_config_path = Some(value);
    }
    if let Ok(value) = app_env("SEARCH_API_KEY") {
        config
            .search
            .get_or_insert_with(SearchConfig::default)
            .api_key = Some(value);
    }
    if let Ok(value) = app_env("REQUIREMENTS_PATH") {
        config.requirements_path = Some(value);
    }
    if let Ok(value) = app_env("MAX_SUBAGENTS")
        && let Ok(parsed) = value.parse::<usize>()
    {
        config.max_subagents = Some(parsed.clamp(1, MAX_SUBAGENTS));
    }

    // Tier selection via env (also how the `codesmith` facade forwards a
    // `--preset` flag to the CLI). Applied before the preset layer runs,
    // so the tier's fill-if-unset baselines are computed under this
    // selection. Empty values are a no-op, matching every other override.
    if let Ok(value) = app_env("PRESET") {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            config.preset = Some(trimmed.to_string());
            config.mode = None;
        }
    }

    let capacity = config.capacity.get_or_insert(CapacityConfig {
        enabled: None,
        low_risk_max: None,
        medium_risk_max: None,
        severe_min_slack: None,
        severe_violation_ratio: None,
        refresh_cooldown_turns: None,
        replan_cooldown_turns: None,
        max_replay_per_turn: None,
        min_turns_before_guardrail: None,
        profile_window: None,
        deepseek_v3_2_chat_prior: None,
        deepseek_v3_2_reasoner_prior: None,
        deepseek_v4_pro_prior: None,
        deepseek_v4_flash_prior: None,
        fallback_default_prior: None,
    });

    if let Ok(value) = app_env("CAPACITY_ENABLED") {
        let val = value.trim().to_ascii_lowercase();
        capacity.enabled = Some(matches!(val.as_str(), "1" | "true" | "yes" | "on"));
    }
    if let Ok(value) = app_env("CAPACITY_LOW_RISK_MAX")
        && let Ok(parsed) = value.parse::<f64>()
    {
        capacity.low_risk_max = Some(parsed);
    }
    if let Ok(value) = app_env("CAPACITY_MEDIUM_RISK_MAX")
        && let Ok(parsed) = value.parse::<f64>()
    {
        capacity.medium_risk_max = Some(parsed);
    }
    if let Ok(value) = app_env("CAPACITY_SEVERE_MIN_SLACK")
        && let Ok(parsed) = value.parse::<f64>()
    {
        capacity.severe_min_slack = Some(parsed);
    }
    if let Ok(value) = app_env("CAPACITY_SEVERE_VIOLATION_RATIO")
        && let Ok(parsed) = value.parse::<f64>()
    {
        capacity.severe_violation_ratio = Some(parsed);
    }
    if let Ok(value) = app_env("CAPACITY_REFRESH_COOLDOWN_TURNS")
        && let Ok(parsed) = value.parse::<u64>()
    {
        capacity.refresh_cooldown_turns = Some(parsed);
    }
    if let Ok(value) = app_env("CAPACITY_REPLAN_COOLDOWN_TURNS")
        && let Ok(parsed) = value.parse::<u64>()
    {
        capacity.replan_cooldown_turns = Some(parsed);
    }
    if let Ok(value) = app_env("CAPACITY_MAX_REPLAY_PER_TURN")
        && let Ok(parsed) = value.parse::<usize>()
    {
        capacity.max_replay_per_turn = Some(parsed);
    }
    if let Ok(value) = app_env("CAPACITY_MIN_TURNS_BEFORE_GUARDRAIL")
        && let Ok(parsed) = value.parse::<u64>()
    {
        capacity.min_turns_before_guardrail = Some(parsed);
    }
    if let Ok(value) = app_env("CAPACITY_PROFILE_WINDOW")
        && let Ok(parsed) = value.parse::<usize>()
    {
        capacity.profile_window = Some(parsed);
    }
    if let Ok(value) = app_env("CAPACITY_PRIOR_CHAT")
        && let Ok(parsed) = value.parse::<f64>()
    {
        capacity.deepseek_v3_2_chat_prior = Some(parsed);
    }
    if let Ok(value) = app_env("CAPACITY_PRIOR_REASONER")
        && let Ok(parsed) = value.parse::<f64>()
    {
        capacity.deepseek_v3_2_reasoner_prior = Some(parsed);
    }
    if let Ok(value) = app_env("CAPACITY_PRIOR_V4_PRO")
        && let Ok(parsed) = value.parse::<f64>()
    {
        capacity.deepseek_v4_pro_prior = Some(parsed);
    }
    if let Ok(value) = app_env("CAPACITY_PRIOR_V4_FLASH")
        && let Ok(parsed) = value.parse::<f64>()
    {
        capacity.deepseek_v4_flash_prior = Some(parsed);
    }
    if let Ok(value) = app_env("CAPACITY_PRIOR_FALLBACK")
        && let Ok(parsed) = value.parse::<f64>()
    {
        capacity.fallback_default_prior = Some(parsed);
    }

    if config.capacity.as_ref().is_some_and(|c| {
        c.enabled.is_none()
            && c.low_risk_max.is_none()
            && c.medium_risk_max.is_none()
            && c.severe_min_slack.is_none()
            && c.severe_violation_ratio.is_none()
            && c.refresh_cooldown_turns.is_none()
            && c.replan_cooldown_turns.is_none()
            && c.max_replay_per_turn.is_none()
            && c.min_turns_before_guardrail.is_none()
            && c.profile_window.is_none()
            && c.deepseek_v3_2_chat_prior.is_none()
            && c.deepseek_v3_2_reasoner_prior.is_none()
            && c.deepseek_v4_pro_prior.is_none()
            && c.deepseek_v4_flash_prior.is_none()
            && c.fallback_default_prior.is_none()
    }) {
        config.capacity = None;
    }
    Ok(())
}

fn normalize_model_config(config: &mut Config) {
    // §D2 — a custom provider's model id is arbitrary (OpenAI-compat); never
    // run it through the DeepSeek-namespace normalizer, which would rewrite a
    // custom id into a DeepSeek alias. The custom entry's `model` is already
    // passed through verbatim (no per-builtin normalization arm touches it).
    let custom_active = config.custom_provider().is_some();
    if !custom_active
        && let Some(model) = config.default_text_model.as_deref()
        && !provider_passes_model_through(config.api_provider())
        && !config.active_provider_preserves_custom_base_url_model()
        && let Some(normalized) = normalize_model_for_provider(config.api_provider(), model)
    {
        config.default_text_model = Some(normalized);
    }

    if let Some(providers) = config.providers.as_mut() {
        if let Some(model) = providers.deepseek.model.as_deref()
            && !provider_entry_uses_custom_base_url(ApiProvider::Deepseek, &providers.deepseek)
            && let Some(normalized) = normalize_model_for_provider(ApiProvider::Deepseek, model)
        {
            providers.deepseek.model = Some(normalized);
        }
        if let Some(model) = providers.nvidia_nim.model.as_deref()
            && !provider_entry_uses_custom_base_url(ApiProvider::NvidiaNim, &providers.nvidia_nim)
            && let Some(normalized) = normalize_model_for_provider(ApiProvider::NvidiaNim, model)
        {
            providers.nvidia_nim.model = Some(normalized);
        }
        if let Some(model) = providers.openrouter.model.as_deref()
            && !provider_entry_uses_custom_base_url(ApiProvider::Openrouter, &providers.openrouter)
            && let Some(normalized) = normalize_model_for_provider(ApiProvider::Openrouter, model)
        {
            providers.openrouter.model = Some(normalized);
        }
        if let Some(model) = providers.novita.model.as_deref()
            && !provider_entry_uses_custom_base_url(ApiProvider::Novita, &providers.novita)
            && let Some(normalized) = normalize_model_for_provider(ApiProvider::Novita, model)
        {
            providers.novita.model = Some(normalized);
        }
        if let Some(model) = providers.fireworks.model.as_deref()
            && !provider_entry_uses_custom_base_url(ApiProvider::Fireworks, &providers.fireworks)
            && let Some(normalized) = normalize_model_for_provider(ApiProvider::Fireworks, model)
        {
            providers.fireworks.model = Some(normalized);
        }
        if let Some(model) = providers.siliconflow.model.as_deref()
            && !provider_entry_uses_custom_base_url(
                ApiProvider::Siliconflow,
                &providers.siliconflow,
            )
            && let Some(normalized) = normalize_model_for_provider(ApiProvider::Siliconflow, model)
        {
            providers.siliconflow.model = Some(normalized);
        }
        if let Some(model) = providers.moonshot.model.as_deref()
            && !provider_entry_uses_custom_base_url(ApiProvider::Moonshot, &providers.moonshot)
            && let Some(normalized) = normalize_model_for_provider(ApiProvider::Moonshot, model)
        {
            providers.moonshot.model = Some(normalized);
        }
        if let Some(model) = providers.sglang.model.as_deref()
            && !provider_entry_uses_custom_base_url(ApiProvider::Sglang, &providers.sglang)
            && let Some(normalized) = normalize_model_for_provider(ApiProvider::Sglang, model)
        {
            providers.sglang.model = Some(normalized);
        }
        if let Some(model) = providers.vllm.model.as_deref()
            && !provider_entry_uses_custom_base_url(ApiProvider::Vllm, &providers.vllm)
            && let Some(normalized) = normalize_model_for_provider(ApiProvider::Vllm, model)
        {
            providers.vllm.model = Some(normalized);
        }
    }
}

fn normalize_model_for_provider(provider: ApiProvider, model: &str) -> Option<String> {
    if matches!(provider, ApiProvider::Openrouter)
        && let Some(canonical) = canonical_openrouter_recent_model_id(model)
    {
        return Some(canonical.to_string());
    }
    if provider_passes_model_through(provider) {
        return None;
    }
    normalize_model_name(model).map(|normalized| model_for_provider(provider, normalized))
}

pub(crate) fn provider_passes_model_through(provider: ApiProvider) -> bool {
    matches!(
        provider,
        ApiProvider::Openai
            | ApiProvider::Atlascloud
            | ApiProvider::WanjieArk
            | ApiProvider::Volcengine
            | ApiProvider::XiaomiMimo
            | ApiProvider::Moonshot
            | ApiProvider::Ollama
    )
}

fn provider_entry_uses_custom_base_url(provider: ApiProvider, entry: &ProviderConfig) -> bool {
    entry
        .base_url
        .as_deref()
        .is_some_and(|base_url| provider_preserves_custom_base_url_model(provider, base_url))
}

fn default_base_url_for_provider(provider: ApiProvider) -> &'static str {
    match provider {
        ApiProvider::Deepseek => DEFAULT_DEEPSEEK_BASE_URL,
        ApiProvider::NvidiaNim => DEFAULT_NVIDIA_NIM_BASE_URL,
        ApiProvider::Openai => DEFAULT_OPENAI_BASE_URL,
        ApiProvider::Atlascloud => DEFAULT_ATLASCLOUD_BASE_URL,
        ApiProvider::WanjieArk => DEFAULT_WANJIE_ARK_BASE_URL,
        ApiProvider::Openrouter => DEFAULT_OPENROUTER_BASE_URL,
        ApiProvider::XiaomiMimo => DEFAULT_XIAOMI_MIMO_BASE_URL,
        ApiProvider::Novita => DEFAULT_NOVITA_BASE_URL,
        ApiProvider::Fireworks => DEFAULT_FIREWORKS_BASE_URL,
        ApiProvider::Siliconflow => DEFAULT_SILICONFLOW_BASE_URL,
        ApiProvider::Moonshot => DEFAULT_MOONSHOT_BASE_URL,
        ApiProvider::Sglang => DEFAULT_SGLANG_BASE_URL,
        ApiProvider::Vllm => DEFAULT_VLLM_BASE_URL,
        ApiProvider::Ollama => DEFAULT_OLLAMA_BASE_URL,
        ApiProvider::Volcengine => DEFAULT_VOLCENGINE_BASE_URL,
        ApiProvider::Anthropic => DEFAULT_ANTHROPIC_BASE_URL,
    }
}

fn base_url_is_custom_for_provider(provider: ApiProvider, base_url: &str) -> bool {
    if provider == ApiProvider::Siliconflow && siliconflow_base_url_is_official(base_url) {
        return false;
    }
    normalize_base_url(base_url) != normalize_base_url(default_base_url_for_provider(provider))
}

fn provider_preserves_custom_base_url_model(provider: ApiProvider, base_url: &str) -> bool {
    base_url_is_custom_for_provider(provider, base_url)
}

fn siliconflow_base_url_is_official(base_url: &str) -> bool {
    matches!(
        normalize_base_url(base_url).to_ascii_lowercase().as_str(),
        "https://api.siliconflow.com/v1" | "https://api.siliconflow.cn/v1"
    )
}

fn moonshot_base_url_uses_kimi_code(base_url: &str) -> bool {
    let normalized = normalize_base_url(base_url).to_ascii_lowercase();
    normalized == DEFAULT_KIMI_CODE_BASE_URL
        || normalized == "https://api.kimi.com/coding"
        || normalized.starts_with("https://api.kimi.com/coding/")
}

fn provider_config_uses_kimi_oauth(config: &ProviderConfig) -> bool {
    config
        .auth_mode
        .as_deref()
        .is_some_and(auth_mode_uses_kimi_oauth)
}

fn auth_mode_uses_kimi_oauth(mode: &str) -> bool {
    matches!(
        normalize_auth_mode(mode).as_str(),
        "kimi" | "kimi_oauth" | "kimi_cli" | "oauth"
    )
}

fn normalize_auth_mode(mode: &str) -> String {
    mode.trim().to_ascii_lowercase().replace(['-', ' '], "_")
}

fn base_url_uses_local_host(base_url: &str) -> bool {
    let Some(host) = base_url_host(base_url) else {
        return false;
    };
    let host = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if matches!(host.as_str(), "localhost" | "0.0.0.0") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .is_ok_and(|addr| addr.is_loopback() || addr.is_unspecified())
}

fn base_url_host(base_url: &str) -> Option<&str> {
    let without_scheme = base_url
        .split_once("://")
        .map_or(base_url, |(_, rest)| rest);
    let authority = without_scheme.split('/').next()?.rsplit('@').next()?;
    if let Some(rest) = authority.strip_prefix('[') {
        return rest.split_once(']').map(|(host, _)| host);
    }
    authority.split(':').next().filter(|host| !host.is_empty())
}

fn model_for_provider(provider: ApiProvider, normalized: String) -> String {
    let lowered = normalized.to_ascii_lowercase();
    match (provider, lowered.as_str()) {
        (ApiProvider::NvidiaNim, "deepseek-v4-pro") => DEFAULT_NVIDIA_NIM_MODEL.to_string(),
        (ApiProvider::NvidiaNim, "deepseek-v4-flash") => DEFAULT_NVIDIA_NIM_FLASH_MODEL.to_string(),
        (ApiProvider::Openrouter, "deepseek-v4-pro") => DEFAULT_OPENROUTER_MODEL.to_string(),
        (ApiProvider::Openrouter, "deepseek-v4-flash") => {
            DEFAULT_OPENROUTER_FLASH_MODEL.to_string()
        }
        (ApiProvider::Novita, "deepseek-v4-pro") => DEFAULT_NOVITA_MODEL.to_string(),
        (ApiProvider::Novita, "deepseek-v4-flash") => DEFAULT_NOVITA_FLASH_MODEL.to_string(),
        (ApiProvider::Fireworks, "deepseek-v4-pro") => DEFAULT_FIREWORKS_MODEL.to_string(),
        (ApiProvider::Fireworks, "deepseek-v4-flash") => {
            // Flash not yet available on Fireworks; fall through to normalized name
            "accounts/fireworks/models/deepseek-v4-flash".to_string()
        }
        (ApiProvider::Siliconflow, "deepseek-v4-pro" | "deepseek-reasoner" | "deepseek-r1") => {
            DEFAULT_SILICONFLOW_MODEL.to_string()
        }
        (ApiProvider::Siliconflow, "deepseek-v4-flash" | "deepseek-chat" | "deepseek-v3") => {
            DEFAULT_SILICONFLOW_FLASH_MODEL.to_string()
        }
        (ApiProvider::Sglang, "deepseek-v4-pro") => DEFAULT_SGLANG_MODEL.to_string(),
        (ApiProvider::Sglang, "deepseek-v4-flash") => DEFAULT_SGLANG_FLASH_MODEL.to_string(),
        (ApiProvider::Vllm, "deepseek-v4-pro") => DEFAULT_VLLM_MODEL.to_string(),
        (ApiProvider::Vllm, "deepseek-v4-flash") => DEFAULT_VLLM_FLASH_MODEL.to_string(),
        _ => normalized,
    }
}

fn normalize_base_url(base: &str) -> String {
    let trimmed = base.trim_end_matches('/');
    let deepseek_domains = ["api.deepseek.com", "api.deepseeki.com"];
    if deepseek_domains
        .iter()
        .any(|domain| trimmed.contains(domain))
    {
        return trimmed.trim_end_matches("/v1").to_string();
    }
    trimmed.to_string()
}

fn parse_http_headers(raw: &str) -> Result<HashMap<String, String>> {
    let mut headers = HashMap::new();
    for pair in raw.trim().split(',') {
        let pair = pair.trim();
        if pair.is_empty() {
            continue;
        }
        let Some((name, value)) = pair.split_once('=') else {
            anyhow::bail!("invalid header pair '{pair}', expected name=value");
        };
        let name = name.trim();
        let value = value.trim();
        if name.is_empty() {
            anyhow::bail!("header name cannot be empty");
        }
        if value.is_empty() {
            continue;
        }
        headers.insert(name.to_string(), value.to_string());
    }
    Ok(headers)
}

fn apply_profile(config: ConfigFile, profile: Option<&str>) -> Result<Config> {
    if let Some(profile_name) = profile {
        let profiles = config.profiles.as_ref();
        match profiles.and_then(|profiles| profiles.get(profile_name)) {
            Some(override_cfg) => Ok(merge_config(config.base, override_cfg.clone())),
            None => {
                let available = profiles
                    .map(|profiles| {
                        let mut keys = profiles.keys().cloned().collect::<Vec<_>>();
                        keys.sort();
                        if keys.is_empty() {
                            "none".to_string()
                        } else {
                            keys.join(", ")
                        }
                    })
                    .unwrap_or_else(|| "none".to_string());
                anyhow::bail!("Profile '{profile_name}' not found. Available profiles: {available}")
            }
        }
    } else {
        Ok(config.base)
    }
}

fn merge_config(base: Config, override_cfg: Config) -> Config {
    Config {
        // Load-time diagnostics, not a layer value: `Config::load` sets
        // them after every merge.
        unknown_keys: base.unknown_keys,
        // `[mods]` follows the same override-or-base pattern as every other
        // Option field: resetting it to None here would discard the user's
        // `[mods] enabled = false` on any profile/managed-override merge,
        // silently re-enabling the script-mod layer.
        mods: override_cfg.mods.or(base.mods),
        commands: override_cfg.commands.or(base.commands),
        automations: override_cfg.automations.or(base.automations),
        provider: override_cfg.provider.or(base.provider),
        custom_provider: override_cfg.custom_provider.or(base.custom_provider),
        turn_executor: override_cfg.turn_executor.or(base.turn_executor),
        rhai_loop: override_cfg.rhai_loop.or_else(|| base.rhai_loop.clone()),
        compaction: override_cfg.compaction.or(base.compaction),
        api_key: override_cfg.api_key.or(base.api_key),
        base_url: override_cfg.base_url.or(base.base_url),
        edit: override_cfg.edit.or(base.edit),
        http_headers: override_cfg.http_headers.or(base.http_headers),
        default_text_model: override_cfg.default_text_model.or(base.default_text_model),
        auth_mode: override_cfg.auth_mode.or(base.auth_mode),
        reasoning_effort: override_cfg.reasoning_effort.or(base.reasoning_effort),
        tools_file: override_cfg.tools_file.or(base.tools_file),
        tools: override_cfg.tools.or(base.tools),
        skills_dir: override_cfg.skills_dir.or(base.skills_dir),
        mcp_config_path: override_cfg.mcp_config_path.or(base.mcp_config_path),
        notes_path: override_cfg.notes_path.or(base.notes_path),
        memory_path: override_cfg.memory_path.or(base.memory_path),
        vision_model: override_cfg.vision_model.or(base.vision_model),
        utility_model: override_cfg.utility_model.or(base.utility_model),
        coordinator: override_cfg.coordinator.or(base.coordinator),
        // #454: project's instructions array replaces user's array
        // wholesale. The typical "merge" pattern is for users who want
        // both — they list `~/global.md` inside the project array.
        instructions: override_cfg.instructions.or(base.instructions),
        system_prompt: override_cfg.system_prompt.or(base.system_prompt),
        system_prompt_file: override_cfg.system_prompt_file.or(base.system_prompt_file),
        append_system_prompt: override_cfg
            .append_system_prompt
            .or(base.append_system_prompt),
        personality: override_cfg.personality.or(base.personality),
        allow_shell: override_cfg.allow_shell.or(base.allow_shell),
        yolo: override_cfg.yolo.or(base.yolo),
        mode: override_cfg.mode.or(base.mode),
        preset: override_cfg.preset.or(base.preset),
        preset_deviated: false,
        telemetry: override_cfg.telemetry.or(base.telemetry),
        telemetry_otlp: override_cfg.telemetry_otlp.or(base.telemetry_otlp),
        approval_policy: override_cfg.approval_policy.or(base.approval_policy),
        sandbox_mode: override_cfg.sandbox_mode.or(base.sandbox_mode),
        sandbox_backend: override_cfg.sandbox_backend.or(base.sandbox_backend),
        sandbox_url: override_cfg.sandbox_url.or(base.sandbox_url),
        sandbox_api_key: override_cfg.sandbox_api_key.or(base.sandbox_api_key),
        sandbox: override_cfg.sandbox.or(base.sandbox),
        prefer_bwrap: override_cfg.prefer_bwrap.or(base.prefer_bwrap),
        managed_config_path: override_cfg
            .managed_config_path
            .or(base.managed_config_path),
        requirements_path: override_cfg.requirements_path.or(base.requirements_path),
        max_subagents: override_cfg.max_subagents.or(base.max_subagents),
        retry: override_cfg.retry.or(base.retry),
        stream_idle_timeout_secs: override_cfg
            .stream_idle_timeout_secs
            .or(base.stream_idle_timeout_secs),
        stream_idle_retry_increment_secs: override_cfg
            .stream_idle_retry_increment_secs
            .or(base.stream_idle_retry_increment_secs),
        capacity: override_cfg.capacity.or(base.capacity),
        hooks: override_cfg.hooks.or(base.hooks),
        providers: merge_providers(base.providers, override_cfg.providers),
        features: merge_features(base.features, override_cfg.features),
        network: override_cfg.network.or(base.network),
        verification: override_cfg.verification.or(base.verification),
        doctor: override_cfg.doctor.or(base.doctor),
        skills: override_cfg.skills.or(base.skills),
        snapshots: override_cfg.snapshots.or(base.snapshots),
        desktop: override_cfg.desktop.or(base.desktop),
        search: override_cfg.search.or(base.search),
        index: override_cfg.index.or(base.index),
        memory: override_cfg.memory.or(base.memory),
        auto: override_cfg.auto.or(base.auto),
        lsp: override_cfg.lsp.or(base.lsp),
        context: ContextConfig {
            enabled: override_cfg.context.enabled.or(base.context.enabled),
            project_pack: override_cfg
                .context
                .project_pack
                .or(base.context.project_pack),
            verbatim_window_turns: override_cfg
                .context
                .verbatim_window_turns
                .or(base.context.verbatim_window_turns),
            l1_threshold: override_cfg
                .context
                .l1_threshold
                .or(base.context.l1_threshold),
            l2_threshold: override_cfg
                .context
                .l2_threshold
                .or(base.context.l2_threshold),
            l3_threshold: override_cfg
                .context
                .l3_threshold
                .or(base.context.l3_threshold),
            cycle_threshold: override_cfg
                .context
                .cycle_threshold
                .or(base.context.cycle_threshold),
            seam_model: override_cfg.context.seam_model.or(base.context.seam_model),
            tokenizer_path: override_cfg
                .context
                .tokenizer_path
                .or(base.context.tokenizer_path),
        },
        subagents: override_cfg.subagents.or(base.subagents),
        runtime: override_cfg.runtime.or(base.runtime),
        workflow: override_cfg.workflow.or(base.workflow),
        strict_tool_mode: override_cfg.strict_tool_mode.or(base.strict_tool_mode),
        runtime_api: override_cfg.runtime_api.or(base.runtime_api),
        workshop: override_cfg.workshop.or(base.workshop),
    }
}

fn merge_provider_config(base: ProviderConfig, override_cfg: ProviderConfig) -> ProviderConfig {
    ProviderConfig {
        api_key: override_cfg.api_key.or(base.api_key),
        base_url: override_cfg.base_url.or(base.base_url),
        model: override_cfg.model.or(base.model),
        auth_mode: override_cfg.auth_mode.or(base.auth_mode),
        http_headers: override_cfg.http_headers.or(base.http_headers),
        vision: override_cfg.vision.or(base.vision),
        display_model: override_cfg.display_model.or(base.display_model),
        context_window: override_cfg.context_window.or(base.context_window),
    }
}

fn merge_providers(
    base: Option<ProvidersConfig>,
    override_cfg: Option<ProvidersConfig>,
) -> Option<ProvidersConfig> {
    match (base, override_cfg) {
        (None, None) => None,
        (Some(base), None) => Some(base),
        (None, Some(override_cfg)) => Some(override_cfg),
        (Some(base), Some(override_cfg)) => Some(ProvidersConfig {
            deepseek: merge_provider_config(base.deepseek, override_cfg.deepseek),
            deepseek_cn: merge_provider_config(base.deepseek_cn, override_cfg.deepseek_cn),
            nvidia_nim: merge_provider_config(base.nvidia_nim, override_cfg.nvidia_nim),
            openai: merge_provider_config(base.openai, override_cfg.openai),
            atlascloud: merge_provider_config(base.atlascloud, override_cfg.atlascloud),
            wanjie_ark: merge_provider_config(base.wanjie_ark, override_cfg.wanjie_ark),
            openrouter: merge_provider_config(base.openrouter, override_cfg.openrouter),
            xiaomi_mimo: merge_provider_config(base.xiaomi_mimo, override_cfg.xiaomi_mimo),
            novita: merge_provider_config(base.novita, override_cfg.novita),
            fireworks: merge_provider_config(base.fireworks, override_cfg.fireworks),
            siliconflow: merge_provider_config(base.siliconflow, override_cfg.siliconflow),
            moonshot: merge_provider_config(base.moonshot, override_cfg.moonshot),
            sglang: merge_provider_config(base.sglang, override_cfg.sglang),
            vllm: merge_provider_config(base.vllm, override_cfg.vllm),
            ollama: merge_provider_config(base.ollama, override_cfg.ollama),
            volcengine: merge_provider_config(base.volcengine, override_cfg.volcengine),
            anthropic: merge_provider_config(base.anthropic, override_cfg.anthropic),
            // §D2 — a non-empty override `custom` array replaces the base's
            // (profile-scoped custom providers); an empty override inherits the
            // base's. Duplicates across profiles are the user's responsibility.
            custom: if override_cfg.custom.is_empty() {
                base.custom
            } else {
                override_cfg.custom
            },
        }),
    }
}

fn load_single_config_file(path: &Path) -> Result<Config> {
    let contents = fs::read_to_string(path)
        .with_context(|| format!("Failed to read config file: {}", path.display()))?;
    let parsed: ConfigFile = toml::from_str(&contents)
        .with_context(|| format!("Failed to parse config file: {}", path.display()))?;
    Ok(parsed.base)
}

fn apply_managed_overrides(config: &mut Config) -> Result<()> {
    let explicit = config.managed_config_path.as_deref().map(expand_path);
    let path = explicit.clone().or_else(default_managed_config_path);
    let Some(path) = path else {
        return Ok(());
    };
    if !path.exists() {
        // A path the operator named is a referent, not an optional default:
        // a missing one fails loud instead of skipping the overrides.
        if explicit.is_some() {
            anyhow::bail!("managed config file not found: {}", path.display());
        }
        return Ok(());
    }
    let managed = load_single_config_file(&path)?;
    *config = merge_config(config.clone(), managed);
    Ok(())
}

/// The host's requirements allowlists, on the values the config holds now.
/// `Config::load` runs them once over user + env + managed values; every
/// later startup fold that can set the approval policy or the sandbox mode —
/// the `--approval-policy` / `--sandbox-mode` flags, the project overlay, a
/// preset tier — runs them again, so the allowlists always see the final
/// result (CONFIGURATION.md: "can reject the final result at startup").
pub(crate) fn apply_requirements(config: &mut Config) -> Result<()> {
    let explicit = config.requirements_path.as_deref().map(expand_path);
    let path = explicit.clone().or_else(default_requirements_path);
    let Some(path) = path else {
        return Ok(());
    };
    if !path.exists() {
        // Same rule as the managed config: an explicit path is a referent.
        // The built-in default being absent is the ordinary case — no
        // requirements, nothing to enforce.
        if explicit.is_some() {
            anyhow::bail!("requirements file not found: {}", path.display());
        }
        return Ok(());
    }
    let contents = fs::read_to_string(&path)
        .with_context(|| format!("Failed to read requirements file: {}", path.display()))?;
    let requirements: RequirementsFile = toml::from_str(&contents)
        .with_context(|| format!("Failed to parse requirements file: {}", path.display()))?;

    if !requirements.allowed_approval_policies.is_empty()
        && let Some(policy) = config.approval_policy.as_ref()
    {
        let policy = policy.to_ascii_lowercase();
        if !requirements
            .allowed_approval_policies
            .iter()
            .any(|p| p.eq_ignore_ascii_case(&policy))
        {
            anyhow::bail!(
                "approval_policy '{policy}' is not allowed by requirements ({})",
                requirements.allowed_approval_policies.join(", ")
            );
        }
    }
    if !requirements.allowed_sandbox_modes.is_empty()
        && let Some(mode) = config.sandbox_mode.as_ref()
    {
        let mode = mode.to_ascii_lowercase();
        if !requirements
            .allowed_sandbox_modes
            .iter()
            .any(|m| m.eq_ignore_ascii_case(&mode))
        {
            anyhow::bail!(
                "sandbox_mode '{mode}' is not allowed by requirements ({})",
                requirements.allowed_sandbox_modes.join(", ")
            );
        }
    }

    Ok(())
}

fn merge_features(
    base: Option<FeaturesToml>,
    override_cfg: Option<FeaturesToml>,
) -> Option<FeaturesToml> {
    match (base, override_cfg) {
        (None, None) => None,
        (Some(mut base), Some(override_cfg)) => {
            for (key, value) in override_cfg.entries {
                base.entries.insert(key, value);
            }
            Some(base)
        }
        (Some(base), None) => Some(base),
        (None, Some(override_cfg)) => Some(override_cfg),
    }
}

#[cfg(test)]
fn ensure_parent_dir(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directory: {}", parent.display()))?;
        #[cfg(unix)]
        {
            // Tighten group/other bits on the parent dir as a hardening pass.
            // The dir lives under the user's home, so the chmod is best-effort:
            // filesystems that don't accept Unix permission bits (Docker
            // bind-mounts of NTFS, network shares, FAT, certain CI volumes —
            // see #897) return EPERM/ENOTSUP. The dir already exists by the
            // time we get here, so failing the whole save just because we
            // couldn't tighten perms strands the user mid-onboarding. Warn
            // loudly so a security-sensitive operator can still notice via
            // `RUST_LOG=warn`, then continue.
            if let Ok(meta) = fs::metadata(parent) {
                let mode = meta.permissions().mode();
                if mode & 0o077 != 0 {
                    let mut perms = meta.permissions();
                    perms.set_mode(mode & !0o077);
                    if let Err(err) = fs::set_permissions(parent, perms) {
                        tracing::warn!(
                            target: "codesmith::config",
                            path = %parent.display(),
                            error = %err,
                            "could not tighten parent dir permissions; \
                             filesystem may not support Unix chmod \
                             (Docker bind-mount, NTFS, network share). \
                             Continuing — the file will still be written."
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn has_api_key(config: &Config) -> bool {
    has_api_key_for(config, config.api_provider())
}
pub fn active_provider_has_env_api_key(config: &Config) -> bool {
    match config.api_provider() {
        ApiProvider::Deepseek => {
            app_env("API_KEY").is_ok_and(|k| !k.trim().is_empty())
                || std::env::var("DEEPSEEK_API_KEY").is_ok_and(|k| !k.trim().is_empty())
        }
        ApiProvider::NvidiaNim => {
            std::env::var("NVIDIA_API_KEY").is_ok_and(|k| !k.trim().is_empty())
                || std::env::var("NVIDIA_NIM_API_KEY").is_ok_and(|k| !k.trim().is_empty())
        }
        ApiProvider::Openai => std::env::var("OPENAI_API_KEY").is_ok_and(|k| !k.trim().is_empty()),
        ApiProvider::Atlascloud => {
            std::env::var("ATLASCLOUD_API_KEY").is_ok_and(|k| !k.trim().is_empty())
        }
        ApiProvider::WanjieArk => {
            std::env::var("WANJIE_ARK_API_KEY").is_ok_and(|k| !k.trim().is_empty())
                || std::env::var("WANJIE_API_KEY").is_ok_and(|k| !k.trim().is_empty())
                || std::env::var("WANJIE_MAAS_API_KEY").is_ok_and(|k| !k.trim().is_empty())
        }
        ApiProvider::Openrouter => {
            std::env::var("OPENROUTER_API_KEY").is_ok_and(|k| !k.trim().is_empty())
        }
        ApiProvider::XiaomiMimo => {
            std::env::var("XIAOMI_MIMO_API_KEY").is_ok_and(|k| !k.trim().is_empty())
                || std::env::var("XIAOMI_API_KEY").is_ok_and(|k| !k.trim().is_empty())
                || std::env::var("MIMO_API_KEY").is_ok_and(|k| !k.trim().is_empty())
        }
        ApiProvider::Novita => std::env::var("NOVITA_API_KEY").is_ok_and(|k| !k.trim().is_empty()),
        ApiProvider::Fireworks => {
            std::env::var("FIREWORKS_API_KEY").is_ok_and(|k| !k.trim().is_empty())
        }
        ApiProvider::Siliconflow => {
            std::env::var("SILICONFLOW_API_KEY").is_ok_and(|k| !k.trim().is_empty())
        }
        ApiProvider::Moonshot => {
            std::env::var("MOONSHOT_API_KEY").is_ok_and(|k| !k.trim().is_empty())
                || std::env::var("KIMI_API_KEY").is_ok_and(|k| !k.trim().is_empty())
        }
        ApiProvider::Sglang => std::env::var("SGLANG_API_KEY").is_ok_and(|k| !k.trim().is_empty()),
        ApiProvider::Vllm => std::env::var("VLLM_API_KEY").is_ok_and(|k| !k.trim().is_empty()),
        ApiProvider::Ollama => std::env::var("OLLAMA_API_KEY").is_ok_and(|k| !k.trim().is_empty()),
        ApiProvider::Volcengine => {
            std::env::var("VOLCENGINE_API_KEY").is_ok_and(|k| !k.trim().is_empty())
                || std::env::var("VOLCENGINE_ARK_API_KEY").is_ok_and(|k| !k.trim().is_empty())
                || std::env::var("ARK_API_KEY").is_ok_and(|k| !k.trim().is_empty())
        }
        ApiProvider::Anthropic => {
            std::env::var("ANTHROPIC_API_KEY").is_ok_and(|k| !k.trim().is_empty())
                || std::env::var("CLAUDE_API_KEY").is_ok_and(|k| !k.trim().is_empty())
        }
    }
}
pub fn active_provider_has_config_api_key(config: &Config) -> bool {
    let provider = config.api_provider();

    if provider == ApiProvider::Moonshot
        && config
            .provider_config_for(provider)
            .is_some_and(provider_config_uses_kimi_oauth)
    {
        return kimi_cli_credentials_present();
    }

    if config
        .provider_config_for(provider)
        .and_then(|entry| entry.api_key.as_ref())
        .is_some_and(|k| !k.trim().is_empty() && k != API_KEYRING_SENTINEL)
    {
        return true;
    }

    // §B3 slice 52 — legacy `[providers.deepseek_cn]` api_key fallback for
    // hand-edited configs (the `deepseek_cn` table is a deprecated read sink).
    if matches!(provider, ApiProvider::Deepseek)
        && config
            .legacy_deepseek_cn_api_key()
            .is_some_and(|k| !k.trim().is_empty() && k != API_KEYRING_SENTINEL)
    {
        return true;
    }

    matches!(provider, ApiProvider::Deepseek)
        && config
            .api_key
            .as_ref()
            .is_some_and(|k| !k.trim().is_empty() && k != API_KEYRING_SENTINEL)
}
pub fn active_provider_uses_env_only_api_key(config: &Config) -> bool {
    active_provider_has_env_api_key(config) && !active_provider_has_config_api_key(config)
}
/// One credential-store lookup for
/// [`Config::provider_api_key_from_secrets`]: a stored, non-empty value.
/// Backend errors are logged and treated as "not configured" — the same
/// leniency as `Secrets::resolve`, so an unavailable store does not turn
/// every client build into a hard failure.
fn stored_provider_key(secrets: Option<&codesmith_secrets::Secrets>, slot: &str) -> Option<String> {
    let secrets = secrets?;
    match secrets.get(slot) {
        Ok(Some(value)) if !value.trim().is_empty() => Some(value),
        Ok(_) => None,
        Err(err) => {
            tracing::warn!("credential store read for '{slot}' failed: {err}");
            None
        }
    }
}
pub fn provider_is_self_hosted(provider: ApiProvider) -> bool {
    codesmith_config::ProviderKind::parse(provider.as_str())
        .is_some_and(codesmith_config::provider_is_self_hosted)
}
/// Check whether the given provider has any usable API key — via env var,
/// provider/root config. Used by the `/provider` picker to decide whether to
/// prompt for a key inline.
#[must_use]
pub fn has_api_key_for(config: &Config, provider: ApiProvider) -> bool {
    // The env table the auth commands and the runtime resolver share
    // (`crate::provider_env_vars`, cross-checked against
    // `codesmith_secrets::env_for` by a test in lib.rs). This probe kept a
    // shorter list of its own: a documented alias (`ARK_API_KEY`,
    // `CODESMITH_API_KEY`) read as "no key", and a utility model on that
    // provider was dropped for lack of one.
    if codesmith_config::ProviderKind::parse(provider.as_str()).is_some_and(crate::provider_env_set)
    {
        return true;
    }
    // A `[[providers.custom]]` entry carries its own key: it is the active
    // route's credential when the caller asks about the provider its
    // selector falls back to.
    if config.custom_provider().is_some()
        && provider == config.api_provider()
        && config.custom_provider_entry().is_some_and(|entry| {
            entry
                .api_key
                .as_deref()
                .is_some_and(|k| !k.trim().is_empty())
        })
    {
        return true;
    }

    if provider == ApiProvider::Moonshot
        && config
            .provider_config_for(provider)
            .is_some_and(provider_config_uses_kimi_oauth)
    {
        return kimi_cli_credentials_present();
    }

    // Self-hosted providers typically run without authentication.
    if provider_is_self_hosted(provider) {
        return true;
    }

    if provider == config.api_provider() && base_url_uses_local_host(&config.provider_base_url()) {
        return true;
    }

    if config
        .provider_config_for(provider)
        .and_then(|entry| entry.api_key.as_ref())
        .is_some_and(|k| !k.trim().is_empty() && k != API_KEYRING_SENTINEL)
    {
        return true;
    }

    // §B3 slice 52 — legacy `[providers.deepseek_cn]` api_key fallback for
    // hand-edited configs (the `deepseek_cn` table is a deprecated read sink).
    if matches!(provider, ApiProvider::Deepseek)
        && config
            .legacy_deepseek_cn_api_key()
            .is_some_and(|k| !k.trim().is_empty() && k != API_KEYRING_SENTINEL)
    {
        return true;
    }

    if matches!(provider, ApiProvider::Deepseek)
        && config
            .api_key
            .as_ref()
            .is_some_and(|k| !k.trim().is_empty() && k != API_KEYRING_SENTINEL)
    {
        return true;
    }

    false
}

/// A provider's own configured key: the `[providers.<p>] api_key` entry,
/// or the root `api_key` for DeepSeek (its legacy mirror). Never another
/// provider's, and never the keyring sentinel — that names a stored secret
/// the caller resolves through the secret store, not a key to hand over.
pub(crate) fn configured_provider_api_key(
    config: &Config,
    provider: ApiProvider,
) -> Option<String> {
    let slot = config
        .provider_config_for(provider)
        .and_then(|entry| entry.api_key.as_deref());
    let root = (provider == ApiProvider::Deepseek)
        .then_some(config.api_key.as_deref())
        .flatten();
    slot.or(root)
        .filter(|key| !key.trim().is_empty() && *key != API_KEYRING_SENTINEL)
        .map(str::to_string)
}

const KIMI_CODE_CLIENT_ID: &str = "17e5f671-d194-4dfb-9706-5516cb48c098";
const KIMI_CODE_CREDENTIAL_FILE: &str = "kimi-code.json";

#[derive(Debug, Clone, Deserialize, Serialize)]
struct KimiOAuthCredential {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_at: Option<f64>,
    expires_in: Option<f64>,
    scope: Option<String>,
    token_type: Option<String>,
}

fn kimi_cli_oauth_access_token() -> Result<String> {
    let path = kimi_cli_oauth_credentials_path()?;
    let raw = fs::read_to_string(&path).with_context(|| {
        format!(
            "Kimi OAuth credentials not found at {}. Run `kimi login`, then set \
             [providers.moonshot] auth_mode = \"kimi_oauth\".",
            path.display()
        )
    })?;
    let mut credential: KimiOAuthCredential =
        serde_json::from_str(&raw).context("Failed to parse Kimi OAuth credentials")?;

    if kimi_oauth_access_token_is_fresh(&credential) {
        return credential
            .access_token
            .filter(|token| !token.trim().is_empty())
            .context("Kimi OAuth access token is empty");
    }

    let refresh_token = credential
        .refresh_token
        .as_deref()
        .filter(|token| !token.trim().is_empty())
        .context("Kimi OAuth refresh token is empty. Run `kimi login` again.")?;
    credential = refresh_kimi_oauth_token(refresh_token)?;
    write_kimi_oauth_credential(&path, &credential)?;
    credential
        .access_token
        .filter(|token| !token.trim().is_empty())
        .context("Kimi OAuth refresh returned an empty access token")
}

fn kimi_oauth_access_token_is_fresh(credential: &KimiOAuthCredential) -> bool {
    let Some(now) = now_unix_secs() else {
        return false;
    };

    credential
        .access_token
        .as_deref()
        .is_some_and(|token| !token.trim().is_empty())
        && credential
            .expires_at
            .is_some_and(|expires_at| expires_at - now > 60.0)
}

fn refresh_kimi_oauth_token(refresh_token: &str) -> Result<KimiOAuthCredential> {
    // The closure may cross to a plain thread ('static): own the inputs.
    let refresh_token = refresh_token.to_string();
    let oauth_host = std::env::var("KIMI_CODE_OAUTH_HOST")
        .or_else(|_| std::env::var("KIMI_OAUTH_HOST"))
        .unwrap_or_else(|_| "https://auth.kimi.com".to_string());
    let url = format!("{}/api/oauth/token", oauth_host.trim_end_matches('/'));
    // `reqwest::blocking` panics on a tokio runtime worker, and this
    // refresh is reachable from engine construction (provider_api_key)
    // which runs inside the async host: route the blocking POST to a
    // plain thread when a runtime is active, call directly otherwise.
    let send = move || -> Result<KimiOAuthCredential> {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .context("Failed to build Kimi OAuth refresh client")?;
        let params = [
            ("client_id", KIMI_CODE_CLIENT_ID),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token.as_str()),
        ];
        let response = client
            .post(&url)
            .header("X-Msh-Platform", "kimi_cli")
            .header("X-Msh-Version", env!("CARGO_PKG_VERSION"))
            .form(&params)
            .send()
            .context("Kimi OAuth refresh request failed")?;
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!("Kimi OAuth refresh failed with HTTP {status}. Run `kimi login` again.");
        }
        let mut refreshed: KimiOAuthCredential = response
            .json()
            .context("Failed to parse Kimi OAuth refresh response")?;
        if let Some(expires_in) = refreshed.expires_in
            && let Some(now) = now_unix_secs()
        {
            refreshed.expires_at = Some(now + expires_in);
        }
        Ok(refreshed)
    };
    match tokio::runtime::Handle::try_current() {
        Ok(_) => std::thread::spawn(send)
            .join()
            .map_err(|_| anyhow::anyhow!("Kimi OAuth refresh thread panicked"))?,
        Err(_) => send(),
    }
}

fn kimi_cli_oauth_credentials_path() -> Result<PathBuf> {
    let share_dir = std::env::var("KIMI_SHARE_DIR")
        .map(PathBuf::from)
        .or_else(|_| {
            effective_home_dir()
                .map(|home| home.join(".kimi"))
                .ok_or(std::env::VarError::NotPresent)
        })
        .context("Failed to resolve Kimi share directory")?;
    Ok(share_dir
        .join("credentials")
        .join(KIMI_CODE_CREDENTIAL_FILE))
}

fn write_kimi_oauth_credential(path: &Path, credential: &KimiOAuthCredential) -> Result<()> {
    let serialized = serde_json::to_vec_pretty(credential)
        .context("Failed to serialize Kimi OAuth credentials")?;
    codesmith_agent_runtime::utils::write_atomic(path, &serialized).with_context(|| {
        format!(
            "Failed to write Kimi OAuth credentials to {}",
            path.display()
        )
    })?;
    #[cfg(unix)]
    if let Err(err) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
        tracing::warn!(
            target: "codesmith::config",
            path = %path.display(),
            error = %err,
            "could not enforce 0o600 on Kimi OAuth credentials; relying on host ACLs"
        );
    }
    Ok(())
}

fn now_unix_secs() -> Option<f64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .ok()
}

#[must_use]
pub fn kimi_cli_credentials_present() -> bool {
    kimi_cli_oauth_credentials_path().is_ok_and(|path| path.exists())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Round-9 TODO-60: a typo or stale key is named with its path — at
    /// the top level, inside a table, and inside a profile — while keys only
    /// the shared model reads (`log_level`, `[hook_sinks]`) are not.
    #[test]
    fn unknown_config_keys_name_typos_and_spare_keys_another_model_reads() {
        let contents = r#"
provider = "deepseek"
aproval_mode = "auto"
log_level = "debug"

[lsp]
enabled = true
servrs = {}

[hook_sinks]
unix_socket_path = "/tmp/hooks.sock"

[projects."/tmp/work"]
trust_level = "trusted"

[profiles.work]
modle = "x"
"#;
        assert_eq!(
            unknown_config_keys(contents),
            vec![
                "aproval_mode".to_string(),
                "lsp.servrs".to_string(),
                "profiles.work.modle".to_string(),
            ]
        );
    }

    /// `config dump` renders the effective config as TOML that parses back,
    /// with credentials redacted by key name — including a header map entry.
    #[test]
    fn effective_config_toml_redacts_secrets_and_round_trips() {
        let mut config = Config {
            provider: Some("deepseek".to_string()),
            api_key: Some("sk-live-secret".to_string()),
            ..Config::default()
        };
        config
            .http_headers
            .get_or_insert_with(HashMap::new)
            .insert("Authorization".to_string(), "Bearer hunter2".to_string());
        let rendered = effective_config_toml(&config).expect("render");
        assert!(!rendered.contains("sk-live-secret"), "{rendered}");
        assert!(!rendered.contains("hunter2"), "{rendered}");
        let parsed: toml::Table = toml::from_str(&rendered).expect("dump parses as TOML");
        assert_eq!(parsed["provider"].as_str(), Some("deepseek"));
        assert_eq!(parsed["api_key"].as_str(), Some("<redacted>"));
    }

    /// The published JSON Schema of `config.toml` (round-9 TODO-61):
    /// `docs/schemas/config.schema.json` is generated from the derives on
    /// the CLI config model (`ConfigFile` = `Config` + `[profiles]`), so an
    /// editor or validator reading it cannot drift from what the loader
    /// accepts. Regenerate with
    /// `CODESMITH_UPDATE_SCHEMA=1 cargo test -p codesmith-cli --lib config_schema`.
    /// Known limitation: keys only the shared model reads (`log_level`,
    /// `[hook_sinks]`, …) and the raw `[projects]` trust table are absent.
    #[test]
    fn published_config_schema_is_current() {
        let schema = schemars::generate::SchemaSettings::draft2020_12()
            .into_generator()
            .into_root_schema_for::<ConfigFile>();
        let rendered = format!(
            "{}\n",
            serde_json::to_string_pretty(&schema).expect("render schema")
        );
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/schemas/config.schema.json");
        if std::env::var_os("CODESMITH_UPDATE_SCHEMA").is_some() {
            std::fs::create_dir_all(path.parent().expect("schema dir")).expect("schema dir");
            std::fs::write(&path, &rendered).expect("write schema");
            return;
        }
        let committed = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            committed == rendered,
            "docs/schemas/config.schema.json is stale — regenerate with \
             `CODESMITH_UPDATE_SCHEMA=1 cargo test -p codesmith-cli --lib config_schema`"
        );
    }

    #[test]
    fn a_clean_config_has_no_unknown_keys() {
        let contents = "provider = \"deepseek\"\n[lsp]\nenabled = true\n";
        assert!(unknown_config_keys(contents).is_empty());
    }

    use codesmith_agent_runtime::test_support::{EnvVarGuard, lock_test_env};
    use std::collections::HashMap;
    use std::env;
    use std::ffi::OsString;
    use std::time::{SystemTime, UNIX_EPOCH};

    // GHSA-72w5-pf8h-xfp4 — regression: `allow_shell` must be opt-in.
    #[test]
    fn allow_shell_defaults_to_false_when_unset() {
        let config = Config::default();
        assert_eq!(config.allow_shell, None, "default Config has no opt-in set");
        assert!(
            !config.allow_shell(),
            "Config::allow_shell() must default to false when no opt-in is recorded"
        );
    }

    #[test]
    fn utility_model_defaults_to_none() {
        let config = Config::default();
        assert!(config.utility_model.is_none());
    }

    #[test]
    fn utility_model_deserializes_full_table() {
        let config: Config = toml::from_str(
            r#"
            [utility_model]
            model = "deepseek-v4-flash"
            provider = "deepseek"
            api_key = "sk-utility"
            base_url = "https://api.deepseek.com/beta"
            "#,
        )
        .expect("utility model config");

        let utility = config.utility_model.as_ref().expect("utility model set");
        assert_eq!(utility.model, "deepseek-v4-flash");
        assert_eq!(utility.provider, Some(ApiProvider::Deepseek));
        assert_eq!(utility.api_key.as_deref(), Some("sk-utility"));
        assert_eq!(
            utility.base_url.as_deref(),
            Some("https://api.deepseek.com/beta")
        );
    }

    /// The configuration docs prescribe the kebab spelling of these three
    /// providers, and the top-level `provider` key accepts it. The table
    /// deserialized straight into the enum and rejected it.
    #[test]
    fn utility_model_provider_accepts_the_documented_kebab_spellings() {
        for (spelling, expected) in [
            ("nvidia-nim", ApiProvider::NvidiaNim),
            ("wanjie-ark", ApiProvider::WanjieArk),
            ("xiaomi-mimo", ApiProvider::XiaomiMimo),
        ] {
            let config: Config = toml::from_str(&format!(
                "[utility_model]\nmodel = \"m\"\nprovider = \"{spelling}\"\n"
            ))
            .unwrap_or_else(|err| panic!("provider = {spelling:?}: {err}"));
            assert_eq!(
                config.utility_model.expect("utility model set").provider,
                Some(expected),
                "provider = {spelling:?}"
            );
        }
    }

    #[test]
    fn codesmith_utility_model_env_enables_utility_model() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-utility-model-env-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);
        let _knobs = KnobGuard::new(&["CODESMITH_UTILITY_MODEL"]);

        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("CODESMITH_UTILITY_MODEL", "deepseek-v4-flash");
        }

        let config = Config::load(None, None)?;
        let utility = config.utility_model.as_ref().expect("utility model set");
        assert_eq!(utility.model, "deepseek-v4-flash");
        Ok(())
    }

    #[test]
    fn network_policy_toml_maps_proxy_hosts_to_runtime_policy() {
        let policy: NetworkPolicyToml = toml::from_str(
            r#"
            default = "allow"
            proxy = ["github.com", ".githubusercontent.com"]
            "#,
        )
        .expect("network policy toml");

        let runtime = policy.into_runtime();

        assert_eq!(runtime.proxy, ["github.com", ".githubusercontent.com"]);
        assert!(runtime.trusts_proxy_fakeip_host("github.com"));
        assert!(runtime.trusts_proxy_fakeip_host("raw.githubusercontent.com"));
    }

    #[test]
    fn search_provider_defaults_to_duckduckgo() {
        assert_eq!(SearchProvider::default(), SearchProvider::DuckDuckGo);
    }

    #[test]
    fn progressive_disclosure_parses_and_defaults_off() {
        let parsed: ConfigFile = toml::from_str(
            r#"
            [tools]
            progressive_disclosure = true
            "#,
        )
        .expect("tools config");
        assert!(parsed.base.tools_progressive_disclosure());
        assert!(
            !ConfigFile::default().base.tools_progressive_disclosure(),
            "an absent setting means off at the config layer"
        );
        // Absent and explicit `false` must stay distinguishable: the preset
        // baseline only fills the former, so a user who wrote `false` while
        // the tier ships `true` keeps their value (and reports `diy`).
        let off: ConfigFile = toml::from_str(
            r#"
            [tools]
            progressive_disclosure = false
            "#,
        )
        .expect("tools config");
        assert_eq!(
            off.base
                .tools
                .as_ref()
                .and_then(|tools| tools.progressive_disclosure),
            Some(false)
        );
        assert!(!off.base.tools_progressive_disclosure());
    }

    #[test]
    fn tools_always_load_parses_and_trims_names() {
        let parsed: ConfigFile = toml::from_str(
            r#"
            [tools]
            always_load = ["git_show", " notify ", ""]
            "#,
        )
        .expect("tools config");

        let names = parsed.base.tools_always_load();

        assert!(names.contains("git_show"));
        assert!(names.contains("notify"));
        assert!(!names.contains(""));
    }

    #[test]
    fn explicit_duckduckgo_search_provider_is_preserved() {
        let config: Config = toml::from_str(
            r#"
            [search]
            provider = "duckduckgo"
            "#,
        )
        .expect("search config");

        assert_eq!(
            config.search.and_then(|search| search.provider),
            Some(SearchProvider::DuckDuckGo)
        );
    }

    #[test]
    fn explicit_baidu_search_provider_is_preserved() {
        let config: Config = toml::from_str(
            r#"
            [search]
            provider = "baidu"
            "#,
        )
        .expect("search config");

        assert_eq!(
            config.search.and_then(|search| search.provider),
            Some(SearchProvider::Baidu)
        );
    }

    #[test]
    fn baidu_search_provider_aliases_parse() {
        assert_eq!(SearchProvider::parse("baidu"), Some(SearchProvider::Baidu));
        assert_eq!(
            SearchProvider::parse("baidu-search"),
            Some(SearchProvider::Baidu)
        );
        assert_eq!(
            SearchProvider::parse("baidu_ai_search"),
            Some(SearchProvider::Baidu)
        );
    }

    #[test]
    fn volcengine_search_provider_aliases_parse_and_deserialize() {
        assert_eq!(
            SearchProvider::parse("volcengine"),
            Some(SearchProvider::Volcengine)
        );
        assert_eq!(
            SearchProvider::parse("volcengine-ark"),
            Some(SearchProvider::Volcengine)
        );

        let config: Config = toml::from_str(
            r#"
            [search]
            provider = "volcengine-ark"
            "#,
        )
        .expect("volcengine search config");

        assert_eq!(
            config.search.and_then(|search| search.provider),
            Some(SearchProvider::Volcengine)
        );
    }

    #[test]
    fn provider_native_search_provider_parses_and_deserializes() {
        for raw in ["provider_native", "provider-native", "native", "anthropic"] {
            assert_eq!(
                SearchProvider::parse(raw),
                Some(SearchProvider::ProviderNative),
                "`{raw}` must select the provider-native backend"
            );
        }

        let config: Config = toml::from_str(
            r#"
            [search]
            provider = "provider_native"
            "#,
        )
        .expect("provider_native search config");

        assert_eq!(
            config.search.and_then(|search| search.provider),
            Some(SearchProvider::ProviderNative)
        );
    }

    #[test]
    fn web_service_provider_native_reuses_provider_connection_details() {
        let _guard = lock_test_env();
        let config: Config = toml::from_str(
            r#"
            provider = "anthropic"

            [providers.anthropic]
            api_key = "test-key"
            base_url = "https://open.bigmodel.cn/api/anthropic"
            model = "glm-5.3"

            [search]
            provider = "provider_native"
            "#,
        )
        .expect("native search config");

        let service = config.web_service().expect("native web service");
        assert_eq!(
            service.search_hosts(),
            vec!["open.bigmodel.cn".to_string()],
            "the approval gate must see the provider's own host"
        );
    }

    #[test]
    fn web_service_provider_native_fails_loud_on_non_anthropic_provider() {
        let _guard = lock_test_env();
        let config: Config = toml::from_str(
            r#"
            provider = "deepseek"

            [search]
            provider = "provider_native"
            "#,
        )
        .expect("native search config");

        let err = match config.web_service() {
            Ok(_) => panic!("a non-Anthropic provider cannot serve web_search"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("provider_native"),
            "error must name the setting; got `{err}`"
        );
    }

    #[test]
    fn index_config_defaults_to_enabled_tree_sitter() {
        let _guard = lock_test_env();
        {
            let var = "CODESMITH_INDEX_ENABLED";
            unsafe { env::remove_var(var) };
        }
        let config: Config = toml::from_str("").expect("empty config");
        let index = config.index_config();
        assert!(index.is_enabled());
        assert!(index.symbols.is_enabled());
        assert!(index.files.is_enabled());
        assert!(!index.semantic.is_enabled());
        assert_eq!(index.symbols.backend_id(), "tree-sitter");
        assert!(config.index_tools_enabled());
    }

    #[test]
    fn index_config_parses_table_and_respects_switches() {
        let _guard = lock_test_env();
        {
            let var = "CODESMITH_INDEX_ENABLED";
            unsafe { env::remove_var(var) };
        }
        let config: Config = toml::from_str(
            "[index.symbols]\nbackend = \"tree-sitter\"\n[index.symbols.languages]\npython = false\n",
        )
        .expect("index config");
        let index = config.index_config();
        assert!(
            !index
                .symbols
                .language_enabled(codesmith_index::Language::Python)
        );
        assert!(
            index
                .symbols
                .language_enabled(codesmith_index::Language::Rust)
        );

        let disabled: Config = toml::from_str("[index]\nenabled = false\n").expect("cfg");
        assert!(!disabled.index_tools_enabled());

        let symbols_off: Config =
            toml::from_str("[index.symbols]\nenabled = false\n").expect("cfg");
        assert!(!symbols_off.index_tools_enabled());
    }

    #[test]
    fn index_env_overrides_apply_at_resolution_time() {
        let _guard = lock_test_env();
        let prev_enabled = env::var_os("CODESMITH_INDEX_ENABLED");
        let prev_backend = env::var_os("CODESMITH_INDEX_SYMBOLS_BACKEND");

        unsafe { env::set_var("CODESMITH_INDEX_ENABLED", "false") };
        assert!(!Config::default().index_tools_enabled());

        unsafe {
            env::set_var("CODESMITH_INDEX_ENABLED", "true");
            env::set_var("CODESMITH_INDEX_SYMBOLS_BACKEND", "none");
        }
        let index = Config::default().index_config();
        assert_eq!(index.symbols.backend_id(), "none");

        unsafe {
            EnvGuard::restore_var("CODESMITH_INDEX_ENABLED", prev_enabled);
            EnvGuard::restore_var("CODESMITH_INDEX_SYMBOLS_BACKEND", prev_backend);
        }
    }

    #[test]
    fn search_provider_resolution_reports_default_source() {
        let _guard = lock_test_env();
        let prev = env::var_os("CODESMITH_SEARCH_PROVIDER");
        unsafe { env::remove_var("CODESMITH_SEARCH_PROVIDER") };

        let resolution = Config::default().search_provider_resolution();

        unsafe { EnvGuard::restore_var("CODESMITH_SEARCH_PROVIDER", prev) };
        assert_eq!(resolution.provider, SearchProvider::DuckDuckGo);
        assert_eq!(resolution.source, SearchProviderSource::Default);
    }

    #[test]
    fn search_provider_resolution_reports_config_source() {
        let _guard = lock_test_env();
        let prev = env::var_os("CODESMITH_SEARCH_PROVIDER");
        unsafe { env::remove_var("CODESMITH_SEARCH_PROVIDER") };
        let config: Config = toml::from_str(
            r#"
            [search]
            provider = "tavily"
            "#,
        )
        .expect("search config");

        let resolution = config.search_provider_resolution();

        unsafe { EnvGuard::restore_var("CODESMITH_SEARCH_PROVIDER", prev) };
        assert_eq!(resolution.provider, SearchProvider::Tavily);
        assert_eq!(resolution.source, SearchProviderSource::Config);
    }

    #[test]
    fn search_provider_resolution_reports_env_override_source() {
        let _guard = lock_test_env();
        let prev = env::var_os("CODESMITH_SEARCH_PROVIDER");
        unsafe { env::set_var("CODESMITH_SEARCH_PROVIDER", "bocha") };
        let config: Config = toml::from_str(
            r#"
            [search]
            provider = "duckduckgo"
            "#,
        )
        .expect("search config");

        let resolution = config.search_provider_resolution();

        unsafe { EnvGuard::restore_var("CODESMITH_SEARCH_PROVIDER", prev) };
        assert_eq!(resolution.provider, SearchProvider::Bocha);
        assert_eq!(resolution.source, SearchProviderSource::EnvOverride);
    }

    #[test]
    fn search_provider_env_override_accepts_baidu() {
        let _guard = lock_test_env();
        let prev = env::var_os("CODESMITH_SEARCH_PROVIDER");
        unsafe { env::set_var("CODESMITH_SEARCH_PROVIDER", "baidu") };
        let config: Config = toml::from_str(
            r#"
            [search]
            provider = "duckduckgo"
            "#,
        )
        .expect("search config");

        let resolution = config.search_provider_resolution();

        unsafe { EnvGuard::restore_var("CODESMITH_SEARCH_PROVIDER", prev) };
        assert_eq!(resolution.provider, SearchProvider::Baidu);
        assert_eq!(resolution.source, SearchProviderSource::EnvOverride);
    }

    #[test]
    fn apply_env_overrides_sets_search_api_key() {
        let _guard = lock_test_env();
        let prev = env::var_os("CODESMITH_SEARCH_API_KEY");
        unsafe { env::set_var("CODESMITH_SEARCH_API_KEY", "search-env-key") };
        let mut config = Config::default();

        apply_env_overrides(&mut config).expect("env overrides apply");

        unsafe { EnvGuard::restore_var("CODESMITH_SEARCH_API_KEY", prev) };
        assert_eq!(
            config.search.and_then(|search| search.api_key),
            Some("search-env-key".to_string())
        );
    }

    // §D2 slice 46 — `--custom-provider <id>` reaches the CLI via env.

    #[test]
    fn apply_env_overrides_sets_custom_provider() {
        let _guard = lock_test_env();
        let prev = env::var_os("CODESMITH_CUSTOM_PROVIDER");
        unsafe { env::set_var("CODESMITH_CUSTOM_PROVIDER", "acme") };
        let mut config = Config::default();
        assert!(
            config.custom_provider.is_none(),
            "default has no custom provider"
        );

        apply_env_overrides(&mut config).expect("env overrides apply");

        unsafe { EnvGuard::restore_var("CODESMITH_CUSTOM_PROVIDER", prev) };
        assert_eq!(config.custom_provider.as_deref(), Some("acme"));
    }

    #[test]
    fn apply_env_overrides_custom_provider_env_overrides_file_value() {
        let _guard = lock_test_env();
        let prev = env::var_os("CODESMITH_CUSTOM_PROVIDER");
        unsafe { env::set_var("CODESMITH_CUSTOM_PROVIDER", "  from-cli  ") };
        // config-file value already set — env (CLI-sourced) must win.
        let mut config = Config {
            custom_provider: Some("from-file".to_string()),
            ..Config::default()
        };

        apply_env_overrides(&mut config).expect("env overrides apply");

        unsafe { EnvGuard::restore_var("CODESMITH_CUSTOM_PROVIDER", prev) };
        // trimmed; env wins over the file selector.
        assert_eq!(config.custom_provider.as_deref(), Some("from-cli"));
    }

    #[test]
    fn apply_env_overrides_custom_provider_empty_is_noop() {
        let _guard = lock_test_env();
        let prev = env::var_os("CODESMITH_CUSTOM_PROVIDER");
        unsafe { env::set_var("CODESMITH_CUSTOM_PROVIDER", "   ") };
        let mut config = Config {
            custom_provider: Some("from-file".to_string()),
            ..Config::default()
        };

        apply_env_overrides(&mut config).expect("env overrides apply");

        unsafe { EnvGuard::restore_var("CODESMITH_CUSTOM_PROVIDER", prev) };
        // empty env value does not clobber the config-file selector.
        assert_eq!(config.custom_provider.as_deref(), Some("from-file"));
    }

    #[test]
    fn edit_config_defaults_on_and_parses_off() {
        let _guard = lock_test_env();
        let default: Config = toml::from_str("").expect("empty config");
        assert!(default.edit_config().parse_gate_enabled());

        let disabled: Config = toml::from_str(
            r#"
            [edit]
            parse_gate = false
            "#,
        )
        .expect("edit config");
        assert!(!disabled.edit_config().parse_gate_enabled());
    }

    #[test]
    fn search_provider_resolution_ignores_invalid_env_override() {
        let _guard = lock_test_env();
        let prev = env::var_os("CODESMITH_SEARCH_PROVIDER");
        unsafe { env::set_var("CODESMITH_SEARCH_PROVIDER", "not-a-provider") };
        let config: Config = toml::from_str(
            r#"
            [search]
            provider = "tavily"
            "#,
        )
        .expect("search config");

        let resolution = config.search_provider_resolution();

        unsafe { EnvGuard::restore_var("CODESMITH_SEARCH_PROVIDER", prev) };
        assert_eq!(resolution.provider, SearchProvider::Tavily);
        assert_eq!(resolution.source, SearchProviderSource::Config);
    }

    struct EnvGuard {
        home: Option<OsString>,
        userprofile: Option<OsString>,
        codesmith_home: Option<OsString>,
        codesmith_config_path: Option<OsString>,
        codesmith_secret_backend: Option<OsString>,
        deepseek_api_key: Option<OsString>,
        codesmith_provider: Option<OsString>,
        codesmith_model: Option<OsString>,
        codesmith_base_url: Option<OsString>,
        nvidia_api_key: Option<OsString>,
        nvidia_nim_api_key: Option<OsString>,
        nim_base_url: Option<OsString>,
        nvidia_base_url: Option<OsString>,
        nvidia_nim_base_url: Option<OsString>,
        nvidia_nim_model: Option<OsString>,
        openai_api_key: Option<OsString>,
        openai_base_url: Option<OsString>,
        openai_model: Option<OsString>,
        atlascloud_api_key: Option<OsString>,
        atlascloud_base_url: Option<OsString>,
        atlascloud_model: Option<OsString>,
        wanjie_ark_api_key: Option<OsString>,
        wanjie_api_key: Option<OsString>,
        wanjie_maas_api_key: Option<OsString>,
        wanjie_ark_base_url: Option<OsString>,
        wanjie_base_url: Option<OsString>,
        wanjie_maas_base_url: Option<OsString>,
        wanjie_ark_model: Option<OsString>,
        wanjie_model: Option<OsString>,
        wanjie_maas_model: Option<OsString>,
        openrouter_api_key: Option<OsString>,
        openrouter_base_url: Option<OsString>,
        xiaomi_mimo_api_key: Option<OsString>,
        xiaomi_api_key: Option<OsString>,
        mimo_api_key: Option<OsString>,
        xiaomi_mimo_base_url: Option<OsString>,
        mimo_base_url: Option<OsString>,
        xiaomi_mimo_model: Option<OsString>,
        mimo_model: Option<OsString>,
        novita_api_key: Option<OsString>,
        novita_base_url: Option<OsString>,
        fireworks_api_key: Option<OsString>,
        fireworks_base_url: Option<OsString>,
        siliconflow_api_key: Option<OsString>,
        siliconflow_base_url: Option<OsString>,
        siliconflow_model: Option<OsString>,
        moonshot_api_key: Option<OsString>,
        moonshot_base_url: Option<OsString>,
        moonshot_model: Option<OsString>,
        kimi_api_key: Option<OsString>,
        kimi_base_url: Option<OsString>,
        kimi_model: Option<OsString>,
        kimi_model_name: Option<OsString>,
        kimi_share_dir: Option<OsString>,
        kimi_code_oauth_host: Option<OsString>,
        kimi_oauth_host: Option<OsString>,
        sglang_api_key: Option<OsString>,
        sglang_base_url: Option<OsString>,
        sglang_model: Option<OsString>,
        vllm_api_key: Option<OsString>,
        vllm_base_url: Option<OsString>,
        vllm_model: Option<OsString>,
        ollama_api_key: Option<OsString>,
        ollama_base_url: Option<OsString>,
        ollama_model: Option<OsString>,
        anthropic_base_url: Option<OsString>,
    }

    impl EnvGuard {
        fn new(home: &Path) -> Self {
            let home_str = OsString::from(home.as_os_str());
            let config_path = home.join(".codesmith").join("config.toml");
            let config_str = OsString::from(config_path.as_os_str());
            let home_prev = env::var_os("HOME");
            let userprofile_prev = env::var_os("USERPROFILE");
            let codesmith_home_prev = env::var_os("CODESMITH_HOME");
            let codesmith_config_prev = env::var_os("CODESMITH_CONFIG_PATH");
            let codesmith_secret_backend_prev = env::var_os("CODESMITH_SECRET_BACKEND");
            let api_key_prev = env::var_os("DEEPSEEK_API_KEY");
            let codesmith_provider_prev = env::var_os("CODESMITH_PROVIDER");
            let codesmith_model_prev = env::var_os("CODESMITH_MODEL");
            let codesmith_base_url_prev = env::var_os("CODESMITH_BASE_URL");
            let nvidia_api_key_prev = env::var_os("NVIDIA_API_KEY");
            let nvidia_nim_api_key_prev = env::var_os("NVIDIA_NIM_API_KEY");
            let nim_base_url_prev = env::var_os("NIM_BASE_URL");
            let nvidia_base_url_prev = env::var_os("NVIDIA_BASE_URL");
            let nvidia_nim_base_url_prev = env::var_os("NVIDIA_NIM_BASE_URL");
            let nvidia_nim_model_prev = env::var_os("NVIDIA_NIM_MODEL");
            let openai_api_key_prev = env::var_os("OPENAI_API_KEY");
            let openai_base_url_prev = env::var_os("OPENAI_BASE_URL");
            let openai_model_prev = env::var_os("OPENAI_MODEL");
            let atlascloud_api_key_prev = env::var_os("ATLASCLOUD_API_KEY");
            let atlascloud_base_url_prev = env::var_os("ATLASCLOUD_BASE_URL");
            let atlascloud_model_prev = env::var_os("ATLASCLOUD_MODEL");
            let wanjie_ark_api_key_prev = env::var_os("WANJIE_ARK_API_KEY");
            let wanjie_api_key_prev = env::var_os("WANJIE_API_KEY");
            let wanjie_maas_api_key_prev = env::var_os("WANJIE_MAAS_API_KEY");
            let wanjie_ark_base_url_prev = env::var_os("WANJIE_ARK_BASE_URL");
            let wanjie_base_url_prev = env::var_os("WANJIE_BASE_URL");
            let wanjie_maas_base_url_prev = env::var_os("WANJIE_MAAS_BASE_URL");
            let wanjie_ark_model_prev = env::var_os("WANJIE_ARK_MODEL");
            let wanjie_model_prev = env::var_os("WANJIE_MODEL");
            let wanjie_maas_model_prev = env::var_os("WANJIE_MAAS_MODEL");
            let openrouter_api_key_prev = env::var_os("OPENROUTER_API_KEY");
            let openrouter_base_url_prev = env::var_os("OPENROUTER_BASE_URL");
            let xiaomi_mimo_api_key_prev = env::var_os("XIAOMI_MIMO_API_KEY");
            let xiaomi_api_key_prev = env::var_os("XIAOMI_API_KEY");
            let mimo_api_key_prev = env::var_os("MIMO_API_KEY");
            let xiaomi_mimo_base_url_prev = env::var_os("XIAOMI_MIMO_BASE_URL");
            let mimo_base_url_prev = env::var_os("MIMO_BASE_URL");
            let xiaomi_mimo_model_prev = env::var_os("XIAOMI_MIMO_MODEL");
            let mimo_model_prev = env::var_os("MIMO_MODEL");
            let novita_api_key_prev = env::var_os("NOVITA_API_KEY");
            let novita_base_url_prev = env::var_os("NOVITA_BASE_URL");
            let fireworks_api_key_prev = env::var_os("FIREWORKS_API_KEY");
            let fireworks_base_url_prev = env::var_os("FIREWORKS_BASE_URL");
            let siliconflow_api_key_prev = env::var_os("SILICONFLOW_API_KEY");
            let siliconflow_base_url_prev = env::var_os("SILICONFLOW_BASE_URL");
            let siliconflow_model_prev = env::var_os("SILICONFLOW_MODEL");
            let moonshot_api_key_prev = env::var_os("MOONSHOT_API_KEY");
            let moonshot_base_url_prev = env::var_os("MOONSHOT_BASE_URL");
            let moonshot_model_prev = env::var_os("MOONSHOT_MODEL");
            let kimi_api_key_prev = env::var_os("KIMI_API_KEY");
            let kimi_base_url_prev = env::var_os("KIMI_BASE_URL");
            let kimi_model_prev = env::var_os("KIMI_MODEL");
            let kimi_model_name_prev = env::var_os("KIMI_MODEL_NAME");
            let kimi_share_dir_prev = env::var_os("KIMI_SHARE_DIR");
            let kimi_code_oauth_host_prev = env::var_os("KIMI_CODE_OAUTH_HOST");
            let kimi_oauth_host_prev = env::var_os("KIMI_OAUTH_HOST");
            let sglang_api_key_prev = env::var_os("SGLANG_API_KEY");
            let sglang_base_url_prev = env::var_os("SGLANG_BASE_URL");
            let sglang_model_prev = env::var_os("SGLANG_MODEL");
            let vllm_api_key_prev = env::var_os("VLLM_API_KEY");
            let vllm_base_url_prev = env::var_os("VLLM_BASE_URL");
            let vllm_model_prev = env::var_os("VLLM_MODEL");
            let ollama_api_key_prev = env::var_os("OLLAMA_API_KEY");
            let ollama_base_url_prev = env::var_os("OLLAMA_BASE_URL");
            let ollama_model_prev = env::var_os("OLLAMA_MODEL");
            let anthropic_base_url_prev = env::var_os("ANTHROPIC_BASE_URL");
            // Safety: test-only environment mutation guarded by a global mutex.
            unsafe {
                env::set_var("HOME", &home_str);
                env::set_var("USERPROFILE", &home_str);
                env::remove_var("CODESMITH_HOME");
                env::remove_var("CODESMITH_CONFIG_PATH");
                env::set_var("CODESMITH_CONFIG_PATH", &config_str);
                env::remove_var("CODESMITH_SECRET_BACKEND");
                env::remove_var("DEEPSEEK_API_KEY");
                env::remove_var("CODESMITH_PROVIDER");
                env::remove_var("CODESMITH_MODEL");
                env::remove_var("CODESMITH_BASE_URL");
                env::remove_var("NVIDIA_API_KEY");
                env::remove_var("NVIDIA_NIM_API_KEY");
                env::remove_var("NIM_BASE_URL");
                env::remove_var("NVIDIA_BASE_URL");
                env::remove_var("NVIDIA_NIM_BASE_URL");
                env::remove_var("NVIDIA_NIM_MODEL");
                env::remove_var("OPENAI_API_KEY");
                env::remove_var("OPENAI_BASE_URL");
                env::remove_var("OPENAI_MODEL");
                env::remove_var("ATLASCLOUD_API_KEY");
                env::remove_var("ATLASCLOUD_BASE_URL");
                env::remove_var("ATLASCLOUD_MODEL");
                env::remove_var("WANJIE_ARK_API_KEY");
                env::remove_var("WANJIE_API_KEY");
                env::remove_var("WANJIE_MAAS_API_KEY");
                env::remove_var("WANJIE_ARK_BASE_URL");
                env::remove_var("WANJIE_BASE_URL");
                env::remove_var("WANJIE_MAAS_BASE_URL");
                env::remove_var("WANJIE_ARK_MODEL");
                env::remove_var("WANJIE_MODEL");
                env::remove_var("WANJIE_MAAS_MODEL");
                env::remove_var("OPENROUTER_API_KEY");
                env::remove_var("OPENROUTER_BASE_URL");
                env::remove_var("XIAOMI_MIMO_API_KEY");
                env::remove_var("XIAOMI_API_KEY");
                env::remove_var("MIMO_API_KEY");
                env::remove_var("XIAOMI_MIMO_BASE_URL");
                env::remove_var("MIMO_BASE_URL");
                env::remove_var("XIAOMI_MIMO_MODEL");
                env::remove_var("MIMO_MODEL");
                env::remove_var("NOVITA_API_KEY");
                env::remove_var("NOVITA_BASE_URL");
                env::remove_var("FIREWORKS_API_KEY");
                env::remove_var("FIREWORKS_BASE_URL");
                env::remove_var("SILICONFLOW_API_KEY");
                env::remove_var("SILICONFLOW_BASE_URL");
                env::remove_var("SILICONFLOW_MODEL");
                env::remove_var("MOONSHOT_API_KEY");
                env::remove_var("MOONSHOT_BASE_URL");
                env::remove_var("MOONSHOT_MODEL");
                env::remove_var("KIMI_API_KEY");
                env::remove_var("KIMI_BASE_URL");
                env::remove_var("KIMI_MODEL");
                env::remove_var("KIMI_MODEL_NAME");
                env::remove_var("KIMI_SHARE_DIR");
                env::remove_var("KIMI_CODE_OAUTH_HOST");
                env::remove_var("KIMI_OAUTH_HOST");
                env::remove_var("SGLANG_API_KEY");
                env::remove_var("SGLANG_BASE_URL");
                env::remove_var("SGLANG_MODEL");
                env::remove_var("VLLM_API_KEY");
                env::remove_var("VLLM_BASE_URL");
                env::remove_var("VLLM_MODEL");
                env::remove_var("OLLAMA_API_KEY");
                env::remove_var("OLLAMA_BASE_URL");
                env::remove_var("OLLAMA_MODEL");
                env::remove_var("ANTHROPIC_BASE_URL");
            }
            Self {
                home: home_prev,
                userprofile: userprofile_prev,
                codesmith_home: codesmith_home_prev,
                codesmith_config_path: codesmith_config_prev,
                codesmith_secret_backend: codesmith_secret_backend_prev,
                deepseek_api_key: api_key_prev,
                codesmith_provider: codesmith_provider_prev,
                codesmith_model: codesmith_model_prev,
                codesmith_base_url: codesmith_base_url_prev,
                nvidia_api_key: nvidia_api_key_prev,
                nvidia_nim_api_key: nvidia_nim_api_key_prev,
                nim_base_url: nim_base_url_prev,
                nvidia_base_url: nvidia_base_url_prev,
                nvidia_nim_base_url: nvidia_nim_base_url_prev,
                nvidia_nim_model: nvidia_nim_model_prev,
                openai_api_key: openai_api_key_prev,
                openai_base_url: openai_base_url_prev,
                openai_model: openai_model_prev,
                atlascloud_api_key: atlascloud_api_key_prev,
                atlascloud_base_url: atlascloud_base_url_prev,
                atlascloud_model: atlascloud_model_prev,
                wanjie_ark_api_key: wanjie_ark_api_key_prev,
                wanjie_api_key: wanjie_api_key_prev,
                wanjie_maas_api_key: wanjie_maas_api_key_prev,
                wanjie_ark_base_url: wanjie_ark_base_url_prev,
                wanjie_base_url: wanjie_base_url_prev,
                wanjie_maas_base_url: wanjie_maas_base_url_prev,
                wanjie_ark_model: wanjie_ark_model_prev,
                wanjie_model: wanjie_model_prev,
                wanjie_maas_model: wanjie_maas_model_prev,
                openrouter_api_key: openrouter_api_key_prev,
                openrouter_base_url: openrouter_base_url_prev,
                xiaomi_mimo_api_key: xiaomi_mimo_api_key_prev,
                xiaomi_api_key: xiaomi_api_key_prev,
                mimo_api_key: mimo_api_key_prev,
                xiaomi_mimo_base_url: xiaomi_mimo_base_url_prev,
                mimo_base_url: mimo_base_url_prev,
                xiaomi_mimo_model: xiaomi_mimo_model_prev,
                mimo_model: mimo_model_prev,
                novita_api_key: novita_api_key_prev,
                novita_base_url: novita_base_url_prev,
                fireworks_api_key: fireworks_api_key_prev,
                fireworks_base_url: fireworks_base_url_prev,
                siliconflow_api_key: siliconflow_api_key_prev,
                siliconflow_base_url: siliconflow_base_url_prev,
                siliconflow_model: siliconflow_model_prev,
                moonshot_api_key: moonshot_api_key_prev,
                moonshot_base_url: moonshot_base_url_prev,
                moonshot_model: moonshot_model_prev,
                kimi_api_key: kimi_api_key_prev,
                kimi_base_url: kimi_base_url_prev,
                kimi_model: kimi_model_prev,
                kimi_model_name: kimi_model_name_prev,
                kimi_share_dir: kimi_share_dir_prev,
                kimi_code_oauth_host: kimi_code_oauth_host_prev,
                kimi_oauth_host: kimi_oauth_host_prev,
                sglang_api_key: sglang_api_key_prev,
                sglang_base_url: sglang_base_url_prev,
                sglang_model: sglang_model_prev,
                vllm_api_key: vllm_api_key_prev,
                vllm_base_url: vllm_base_url_prev,
                vllm_model: vllm_model_prev,
                ollama_api_key: ollama_api_key_prev,
                ollama_base_url: ollama_base_url_prev,
                ollama_model: ollama_model_prev,
                anthropic_base_url: anthropic_base_url_prev,
            }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // Safety: test-only environment mutation guarded by a global mutex.
            unsafe {
                Self::restore_var("HOME", self.home.take());
                Self::restore_var("USERPROFILE", self.userprofile.take());
                Self::restore_var("CODESMITH_HOME", self.codesmith_home.take());
                Self::restore_var("CODESMITH_CONFIG_PATH", self.codesmith_config_path.take());
                Self::restore_var(
                    "CODESMITH_SECRET_BACKEND",
                    self.codesmith_secret_backend.take(),
                );
                Self::restore_var("DEEPSEEK_API_KEY", self.deepseek_api_key.take());
                Self::restore_var("CODESMITH_PROVIDER", self.codesmith_provider.take());
                Self::restore_var("CODESMITH_MODEL", self.codesmith_model.take());
                Self::restore_var("CODESMITH_BASE_URL", self.codesmith_base_url.take());
                Self::restore_var("NVIDIA_API_KEY", self.nvidia_api_key.take());
                Self::restore_var("NVIDIA_NIM_API_KEY", self.nvidia_nim_api_key.take());
                Self::restore_var("NIM_BASE_URL", self.nim_base_url.take());
                Self::restore_var("NVIDIA_BASE_URL", self.nvidia_base_url.take());
                Self::restore_var("NVIDIA_NIM_BASE_URL", self.nvidia_nim_base_url.take());
                Self::restore_var("NVIDIA_NIM_MODEL", self.nvidia_nim_model.take());
                Self::restore_var("OPENAI_API_KEY", self.openai_api_key.take());
                Self::restore_var("OPENAI_BASE_URL", self.openai_base_url.take());
                Self::restore_var("OPENAI_MODEL", self.openai_model.take());
                Self::restore_var("ATLASCLOUD_API_KEY", self.atlascloud_api_key.take());
                Self::restore_var("ATLASCLOUD_BASE_URL", self.atlascloud_base_url.take());
                Self::restore_var("ATLASCLOUD_MODEL", self.atlascloud_model.take());
                Self::restore_var("WANJIE_ARK_API_KEY", self.wanjie_ark_api_key.take());
                Self::restore_var("WANJIE_API_KEY", self.wanjie_api_key.take());
                Self::restore_var("WANJIE_MAAS_API_KEY", self.wanjie_maas_api_key.take());
                Self::restore_var("WANJIE_ARK_BASE_URL", self.wanjie_ark_base_url.take());
                Self::restore_var("WANJIE_BASE_URL", self.wanjie_base_url.take());
                Self::restore_var("WANJIE_MAAS_BASE_URL", self.wanjie_maas_base_url.take());
                Self::restore_var("WANJIE_ARK_MODEL", self.wanjie_ark_model.take());
                Self::restore_var("WANJIE_MODEL", self.wanjie_model.take());
                Self::restore_var("WANJIE_MAAS_MODEL", self.wanjie_maas_model.take());
                Self::restore_var("OPENROUTER_API_KEY", self.openrouter_api_key.take());
                Self::restore_var("OPENROUTER_BASE_URL", self.openrouter_base_url.take());
                Self::restore_var("XIAOMI_MIMO_API_KEY", self.xiaomi_mimo_api_key.take());
                Self::restore_var("XIAOMI_API_KEY", self.xiaomi_api_key.take());
                Self::restore_var("MIMO_API_KEY", self.mimo_api_key.take());
                Self::restore_var("XIAOMI_MIMO_BASE_URL", self.xiaomi_mimo_base_url.take());
                Self::restore_var("MIMO_BASE_URL", self.mimo_base_url.take());
                Self::restore_var("XIAOMI_MIMO_MODEL", self.xiaomi_mimo_model.take());
                Self::restore_var("MIMO_MODEL", self.mimo_model.take());
                Self::restore_var("NOVITA_API_KEY", self.novita_api_key.take());
                Self::restore_var("NOVITA_BASE_URL", self.novita_base_url.take());
                Self::restore_var("FIREWORKS_API_KEY", self.fireworks_api_key.take());
                Self::restore_var("FIREWORKS_BASE_URL", self.fireworks_base_url.take());
                Self::restore_var("SILICONFLOW_API_KEY", self.siliconflow_api_key.take());
                Self::restore_var("SILICONFLOW_BASE_URL", self.siliconflow_base_url.take());
                Self::restore_var("SILICONFLOW_MODEL", self.siliconflow_model.take());
                Self::restore_var("MOONSHOT_API_KEY", self.moonshot_api_key.take());
                Self::restore_var("MOONSHOT_BASE_URL", self.moonshot_base_url.take());
                Self::restore_var("MOONSHOT_MODEL", self.moonshot_model.take());
                Self::restore_var("KIMI_API_KEY", self.kimi_api_key.take());
                Self::restore_var("KIMI_BASE_URL", self.kimi_base_url.take());
                Self::restore_var("KIMI_MODEL", self.kimi_model.take());
                Self::restore_var("KIMI_MODEL_NAME", self.kimi_model_name.take());
                Self::restore_var("KIMI_SHARE_DIR", self.kimi_share_dir.take());
                Self::restore_var("KIMI_CODE_OAUTH_HOST", self.kimi_code_oauth_host.take());
                Self::restore_var("KIMI_OAUTH_HOST", self.kimi_oauth_host.take());
                Self::restore_var("SGLANG_API_KEY", self.sglang_api_key.take());
                Self::restore_var("SGLANG_BASE_URL", self.sglang_base_url.take());
                Self::restore_var("SGLANG_MODEL", self.sglang_model.take());
                Self::restore_var("VLLM_API_KEY", self.vllm_api_key.take());
                Self::restore_var("VLLM_BASE_URL", self.vllm_base_url.take());
                Self::restore_var("VLLM_MODEL", self.vllm_model.take());
                Self::restore_var("OLLAMA_API_KEY", self.ollama_api_key.take());
                Self::restore_var("OLLAMA_BASE_URL", self.ollama_base_url.take());
                Self::restore_var("OLLAMA_MODEL", self.ollama_model.take());
                Self::restore_var("ANTHROPIC_BASE_URL", self.anthropic_base_url.take());
            }
        }
    }

    impl EnvGuard {
        /// Restore an env var to its prior value (or remove it if it was unset).
        ///
        /// # Safety
        /// Must only be called from test code guarded by a global mutex.
        unsafe fn restore_var(key: &str, prev: Option<OsString>) {
            if let Some(value) = prev {
                unsafe { env::set_var(key, value) };
            } else {
                unsafe { env::remove_var(key) };
            }
        }
    }

    #[test]
    fn max_subagents_defaults_to_ten() {
        assert_eq!(Config::default().max_subagents(), DEFAULT_MAX_SUBAGENTS);
        assert_eq!(DEFAULT_MAX_SUBAGENTS, 10);
    }

    #[test]
    fn subagents_max_concurrent_overrides_top_level_cap() {
        let config = Config {
            max_subagents: Some(3),
            subagents: Some(SubagentsConfig {
                max_concurrent: Some(12),
                ..SubagentsConfig::default()
            }),
            ..Config::default()
        };

        assert_eq!(config.max_subagents(), 12);
    }

    #[test]
    fn max_subagents_clamps_subagents_max_concurrent() {
        let low = Config {
            subagents: Some(SubagentsConfig {
                max_concurrent: Some(0),
                ..SubagentsConfig::default()
            }),
            ..Config::default()
        };
        assert_eq!(low.max_subagents(), 1);

        let high = Config {
            subagents: Some(SubagentsConfig {
                max_concurrent: Some(MAX_SUBAGENTS + 10),
                ..SubagentsConfig::default()
            }),
            ..Config::default()
        };
        assert_eq!(high.max_subagents(), MAX_SUBAGENTS);
    }

    #[test]
    fn max_spawn_depth_defaults_to_three_and_honors_runtime_table() {
        assert_eq!(
            Config::default().max_spawn_depth(),
            crate::tools::subagent::DEFAULT_MAX_SPAWN_DEPTH
        );
        assert_eq!(crate::tools::subagent::DEFAULT_MAX_SPAWN_DEPTH, 3);

        let with = |max| Config {
            runtime: Some(RuntimeConfig {
                max_spawn_depth: Some(max),
            }),
            ..Config::default()
        };
        // `0` is honored: it disables sub-agent spawning (the depth gate
        // rejects `spawn_depth + 1 > 0` at every level).
        assert_eq!(with(0).max_spawn_depth(), 0);
        assert_eq!(with(1).max_spawn_depth(), 1);
        assert_eq!(with(9).max_spawn_depth(), 9);
        // Absent table entry keeps the default.
        assert_eq!(
            Config {
                runtime: Some(RuntimeConfig::default()),
                ..Config::default()
            }
            .max_spawn_depth(),
            3
        );

        let parsed: Config = toml::from_str("[runtime]\nmax_spawn_depth = 1\n").unwrap();
        assert_eq!(parsed.max_spawn_depth(), 1);
        // The real load path goes through ConfigFile's flatten — the table
        // must survive that hop too.
        let parsed: ConfigFile = toml::from_str("[runtime]\nmax_spawn_depth = 0\n").unwrap();
        assert_eq!(parsed.base.max_spawn_depth(), 0);
        // A negative value fails loud at load, not silently at spawn time.
        assert!(toml::from_str::<Config>("[runtime]\nmax_spawn_depth = -1\n").is_err());
    }

    #[test]
    fn workflow_config_defaults_and_parses() {
        use codesmith_agent_runtime::workflow::DEFAULT_WORKFLOW_TIMEOUT_SECS;
        assert_eq!(
            Config::default().workflow_timeout_secs(),
            DEFAULT_WORKFLOW_TIMEOUT_SECS
        );
        assert_eq!(Config::default().workflow_max_agents(), None);

        let parsed: Config =
            toml::from_str("[workflow]\ntimeout_secs = 900\nmax_agents = 6\n").unwrap();
        assert_eq!(parsed.workflow_timeout_secs(), 900);
        assert_eq!(parsed.workflow_max_agents(), Some(6));
        parsed.validate().expect("in-range values are valid");

        // The real load path goes through ConfigFile's flatten — the table
        // must survive that hop too.
        let parsed: ConfigFile = toml::from_str("[workflow]\ntimeout_secs = 1200\n").unwrap();
        assert_eq!(parsed.base.workflow_timeout_secs(), 1200);

        // The framework engine's hard cap mirrors the CLI sub-agent
        // ceiling. If they drift, config-accepted values would be
        // engine-rejected (or vice versa) — fail the test, not the user.
        assert_eq!(
            codesmith_agent_runtime::workflow::MAX_WORKFLOW_AGENTS as usize,
            MAX_SUBAGENTS,
            "MAX_WORKFLOW_AGENTS must mirror MAX_SUBAGENTS"
        );
    }

    #[test]
    fn workflow_config_rejects_unknown_keys_at_load() {
        let err = toml::from_str::<Config>("[workflow]\ntimeout_sec = 900\n");
        assert!(
            err.is_err(),
            "a typo'd key must fail loud, not be ignored: {err:?}"
        );
        let err = toml::from_str::<Config>("[workflow]\nbogus = true\n");
        assert!(err.is_err(), "unknown keys must fail loud: {err:?}");
    }

    #[test]
    fn workflow_config_rejects_out_of_range_values() {
        for bad in [0u64, 1801, 9999] {
            let config = Config {
                workflow: Some(WorkflowConfig {
                    timeout_secs: Some(bad),
                    max_agents: None,
                }),
                ..Config::default()
            };
            assert!(
                config.validate().is_err(),
                "workflow.timeout_secs {bad} must be rejected at load"
            );
        }
        for bad in [0u32, 21, 100] {
            let config = Config {
                workflow: Some(WorkflowConfig {
                    timeout_secs: None,
                    max_agents: Some(bad),
                }),
                ..Config::default()
            };
            assert!(
                config.validate().is_err(),
                "workflow.max_agents {bad} must be rejected at load"
            );
        }
        // The boundary values themselves are valid.
        let edge = Config {
            workflow: Some(WorkflowConfig {
                timeout_secs: Some(1800),
                max_agents: Some(MAX_SUBAGENTS as u32),
            }),
            ..Config::default()
        };
        edge.validate().expect("boundary values are valid");
    }

    #[test]
    fn subagent_api_timeout_defaults_and_clamps() {
        assert_eq!(
            Config::default().subagent_api_timeout_secs(),
            DEFAULT_SUBAGENT_API_TIMEOUT_SECS
        );
        let zero = Config {
            subagents: Some(SubagentsConfig {
                api_timeout_secs: Some(0),
                ..SubagentsConfig::default()
            }),
            ..Config::default()
        };
        assert_eq!(
            zero.subagent_api_timeout_secs(),
            DEFAULT_SUBAGENT_API_TIMEOUT_SECS
        );

        let explicit_min = Config {
            subagents: Some(SubagentsConfig {
                api_timeout_secs: Some(MIN_SUBAGENT_API_TIMEOUT_SECS),
                ..SubagentsConfig::default()
            }),
            ..Config::default()
        };
        assert_eq!(explicit_min.subagent_api_timeout_secs(), 1);

        let high = Config {
            subagents: Some(SubagentsConfig {
                api_timeout_secs: Some(MAX_SUBAGENT_API_TIMEOUT_SECS + 60),
                ..SubagentsConfig::default()
            }),
            ..Config::default()
        };
        assert_eq!(
            high.subagent_api_timeout_secs(),
            MAX_SUBAGENT_API_TIMEOUT_SECS
        );
    }

    #[test]
    fn stream_idle_timeout_defaults_zero_and_clamps() {
        // Unset → default 120s watchdog.
        assert_eq!(
            Config::default().stream_idle_timeout_secs(),
            codesmith_agent_runtime::engine_config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS
        );

        // Explicit 0 is the opt-out — passed through so the engine maps it
        // to `None` (watchdog disabled).
        let zero = Config {
            stream_idle_timeout_secs: Some(0),
            ..Config::default()
        };
        assert_eq!(zero.stream_idle_timeout_secs(), 0);

        // Below-min clamps up (a hair-trigger watchdog would abort healthy
        // slow-thinking streams).
        let low = Config {
            stream_idle_timeout_secs: Some(1),
            ..Config::default()
        };
        assert_eq!(low.stream_idle_timeout_secs(), MIN_STREAM_IDLE_TIMEOUT_SECS);

        // Above-max clamps down (don't mask real stalls for an unbounded wait).
        let high = Config {
            stream_idle_timeout_secs: Some(MAX_STREAM_IDLE_TIMEOUT_SECS + 60),
            ..Config::default()
        };
        assert_eq!(
            high.stream_idle_timeout_secs(),
            MAX_STREAM_IDLE_TIMEOUT_SECS
        );
    }

    /// P0-1 adaptive retry: `stream_idle_retry_increment_secs` defaults to
    /// 30, `0` keeps the window fixed, and large values clamp at the cap.
    #[test]
    fn stream_idle_retry_increment_defaults_zero_and_clamps() {
        use super::*;

        // Absent → default increment (30s).
        assert_eq!(
            Config::default().stream_idle_retry_increment_secs(),
            codesmith_agent_runtime::engine_config::DEFAULT_STREAM_IDLE_RETRY_INCREMENT_SECS
        );

        // Explicit 0 is the opt-out — fixed window on every retry.
        let zero = Config {
            stream_idle_retry_increment_secs: Some(0),
            ..Config::default()
        };
        assert_eq!(zero.stream_idle_retry_increment_secs(), 0);

        // Mid-range values pass through untouched.
        let mid = Config {
            stream_idle_retry_increment_secs: Some(45),
            ..Config::default()
        };
        assert_eq!(mid.stream_idle_retry_increment_secs(), 45);

        // Above-max clamps down (don't turn retries into near-permanent waits).
        let high = Config {
            stream_idle_retry_increment_secs: Some(MAX_STREAM_IDLE_RETRY_INCREMENT_SECS + 60),
            ..Config::default()
        };
        assert_eq!(
            high.stream_idle_retry_increment_secs(),
            MAX_STREAM_IDLE_RETRY_INCREMENT_SECS
        );
    }

    /// P1-5: absent `[network]` now yields a prompt-default decider (not the
    /// old `None` = allow-all); an explicit table is honored verbatim.
    #[test]
    fn network_policy_decider_defaults_to_prompt_when_table_absent() {
        // Absent table → default = prompt for unlisted hosts.
        let decider = Config::default().network_policy_decider();
        let policy = decider.policy();
        assert_eq!(
            policy.decide("unlisted.example.com"),
            codesmith_agent_runtime::network_policy::Decision::Prompt
        );

        // Explicit table is honored: default allow for everyone except deny.
        let explicit = Config {
            network: Some(NetworkPolicyToml {
                default: "allow".to_string(),
                allow: Vec::new(),
                deny: vec!["evil.example.com".to_string()],
                proxy: Vec::new(),
                audit: Some(false),
            }),
            ..Config::default()
        };
        let decider = explicit.network_policy_decider();
        let policy = decider.policy();
        assert_eq!(
            policy.decide("anything.example.com"),
            codesmith_agent_runtime::network_policy::Decision::Allow
        );
        assert_eq!(
            policy.decide("evil.example.com"),
            codesmith_agent_runtime::network_policy::Decision::Deny
        );
    }

    #[test]
    fn subagent_inherit_full_registry_default_and_explicit() {
        // Plan 04 / finding F4: default is `false` (subset posture — children
        // cannot escalate beyond the parent's effective tools).
        assert!(!Config::default().subagent_inherit_full_registry());

        let unset = Config {
            subagents: Some(SubagentsConfig {
                ..SubagentsConfig::default()
            }),
            ..Config::default()
        };
        assert!(!unset.subagent_inherit_full_registry());

        let explicit_off = Config {
            subagents: Some(SubagentsConfig {
                inherit_full_registry: Some(false),
                ..SubagentsConfig::default()
            }),
            ..Config::default()
        };
        assert!(!explicit_off.subagent_inherit_full_registry());

        let explicit_on = Config {
            subagents: Some(SubagentsConfig {
                inherit_full_registry: Some(true),
                ..SubagentsConfig::default()
            }),
            ..Config::default()
        };
        assert!(
            explicit_on.subagent_inherit_full_registry(),
            "explicit true restores legacy full-inheritance"
        );
    }

    #[test]
    fn ensure_config_file_exists_creates_first_run_template() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-first-run-config-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let created = ensure_config_file_exists(None)?.expect("should create config");
        let content = fs::read_to_string(&created)?;

        assert_eq!(created, temp_root.join(".codesmith").join("config.toml"));
        assert!(content.contains("default_text_model = \"deepseek-v4-pro\""));
        assert!(content.contains("reasoning_effort = \"auto\""));
        assert!(!content.contains("api_key ="));
        assert!(ensure_config_file_exists(None)?.is_none());
        Ok(())
    }

    #[test]
    fn workspace_trust_round_trips_through_global_config() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-workspace-trust-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);
        let workspace = temp_root.join("project");
        fs::create_dir_all(&workspace)?;

        assert!(!is_workspace_trusted(&workspace));
        let saved = save_workspace_trust(&workspace)?;

        assert_eq!(saved, temp_root.join(".codesmith").join("config.toml"));
        assert!(is_workspace_trusted(&workspace));
        assert!(!codesmith_agent_runtime::onboarding::needs_trust(
            &workspace
        ));
        assert!(
            !workspace.join(".codesmith").exists(),
            "trust persistence must not create a project-local .codesmith directory"
        );

        let parsed: toml::Value = toml::from_str(&fs::read_to_string(saved)?)?;
        assert_eq!(
            workspace_trust_level_from_doc(&parsed, &workspace),
            Some("trusted")
        );
        Ok(())
    }

    #[test]
    fn workspace_trust_reads_existing_projects_table() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-existing-project-trust-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);
        let workspace = temp_root.join("project");
        fs::create_dir_all(&workspace)?;
        let config_path = temp_root.join(".codesmith").join("config.toml");
        fs::create_dir_all(config_path.parent().unwrap())?;
        fs::write(
            &config_path,
            format!(
                "[projects.\"{}\"]\ntrust_level = \"trusted\"\n",
                workspace_config_key(&workspace)
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"")
            ),
        )?;

        assert!(is_workspace_trusted(&workspace));
        assert!(!codesmith_agent_runtime::onboarding::needs_trust(
            &workspace
        ));
        Ok(())
    }

    #[test]
    fn has_api_key_detects_in_memory_override_and_env_var() -> Result<()> {
        // Pins the v0.8.8 contract: `has_api_key` covers the prompt-free
        // sources used by `Config::provider_api_key` (in-memory override,
        // env var, config-file slot).
        let _lock = lock_test_env();
        let tmp = tempfile::tempdir()?;
        let _guard = EnvGuard::new(tmp.path());
        // A DeepSeek key source EnvGuard does not cover.
        let _knobs = KnobGuard::new(&["CODESMITH_API_KEY"]);
        // Control: no key anywhere reads as none, so each yes below comes
        // from the slot it names and not from the shell.
        assert!(
            !has_api_key(&Config::default()),
            "no key anywhere must read as no key"
        );

        // Explicit in-memory key wins over every other source per
        // `Config::provider_api_key`'s "Path 0" override.
        let cfg = Config {
            api_key: Some("sk-in-memory-override".to_string()),
            ..Default::default()
        };
        assert!(
            has_api_key(&cfg),
            "in-memory override must be detected as a usable key"
        );

        // Env var path.
        let _env = EnvVarGuard::set("DEEPSEEK_API_KEY", "sk-test-from-env");
        assert!(
            has_api_key(&Config::default()),
            "env-var key must be detected even with empty config"
        );
        Ok(())
    }

    fn config_with_provider_scoped_key(provider: &str, api_key: &str) -> Config {
        let mut providers = ProvidersConfig::default();
        match provider {
            "deepseek" | "deepseek-cn" => {
                providers.deepseek.api_key = Some(api_key.to_string());
            }
            "nvidia-nim" => {
                providers.nvidia_nim.api_key = Some(api_key.to_string());
            }
            "openai" => {
                providers.openai.api_key = Some(api_key.to_string());
            }
            "wanjie-ark" => {
                providers.wanjie_ark.api_key = Some(api_key.to_string());
            }
            "openrouter" => {
                providers.openrouter.api_key = Some(api_key.to_string());
            }
            "novita" => {
                providers.novita.api_key = Some(api_key.to_string());
            }
            "fireworks" => {
                providers.fireworks.api_key = Some(api_key.to_string());
            }
            "siliconflow" => {
                providers.siliconflow.api_key = Some(api_key.to_string());
            }
            "sglang" => {
                providers.sglang.api_key = Some(api_key.to_string());
            }
            "vllm" => {
                providers.vllm.api_key = Some(api_key.to_string());
            }
            "ollama" => {
                providers.ollama.api_key = Some(api_key.to_string());
            }
            _ => panic!("unexpected provider {provider}"),
        }

        Config {
            provider: Some(provider.to_string()),
            providers: Some(providers),
            ..Config::default()
        }
    }

    #[test]
    fn has_api_key_uses_active_provider_scoped_config_key() -> Result<()> {
        // The environment is consulted first. EnvGuard clears every
        // provider key: without it an exported key answers for a config
        // slot the test is named for and never reaches.
        let _lock = lock_test_env();
        let tmp = tempfile::tempdir()?;
        let _guard = EnvGuard::new(tmp.path());
        for provider in [
            "openai",
            "wanjie-ark",
            "openrouter",
            "novita",
            "fireworks",
            "siliconflow",
        ] {
            // Control: the same provider with no key anywhere.
            let keyless = Config {
                provider: Some(provider.to_string()),
                ..Config::default()
            };
            assert!(!has_api_key(&keyless), "{provider}: no key anywhere");

            let config = config_with_provider_scoped_key(provider, "provider-config-key");

            assert!(
                has_api_key(&config),
                "active provider config key must satisfy onboarding auth check for {provider}"
            );
        }
        Ok(())
    }

    #[test]
    fn has_api_key_uses_active_provider_env_key() -> Result<()> {
        let _lock = lock_test_env();
        for (provider, env_var) in [
            ("openai", "OPENAI_API_KEY"),
            ("wanjie-ark", "WANJIE_ARK_API_KEY"),
            ("openrouter", "OPENROUTER_API_KEY"),
            ("novita", "NOVITA_API_KEY"),
            ("fireworks", "FIREWORKS_API_KEY"),
            ("siliconflow", "SILICONFLOW_API_KEY"),
        ] {
            unsafe {
                std::env::set_var(env_var, "provider-env-key");
            }

            let config = Config {
                provider: Some(provider.to_string()),
                ..Config::default()
            };

            assert!(
                has_api_key(&config),
                "active provider env key must satisfy onboarding auth check for {provider}"
            );

            unsafe {
                std::env::remove_var(env_var);
            }
        }
        Ok(())
    }

    #[test]
    fn has_api_key_uses_root_config_key_for_deepseek_variants() -> Result<()> {
        // The environment is consulted first; `CODESMITH_API_KEY` is a
        // DeepSeek key source EnvGuard does not cover.
        let _lock = lock_test_env();
        let tmp = tempfile::tempdir()?;
        let _guard = EnvGuard::new(tmp.path());
        let _knobs = KnobGuard::new(&["CODESMITH_API_KEY"]);
        for provider in ["deepseek", "deepseek-cn"] {
            // Control: the same provider with no key anywhere.
            let keyless = Config {
                provider: Some(provider.to_string()),
                ..Config::default()
            };
            assert!(!has_api_key(&keyless), "{provider}: no key anywhere");

            let config = Config {
                provider: Some(provider.to_string()),
                api_key: Some("root-config-key".to_string()),
                ..Config::default()
            };

            assert!(
                has_api_key(&config),
                "root config api_key must satisfy onboarding auth check for {provider}"
            );
        }
        Ok(())
    }

    /// Regression for #343: explicit in-memory `api_key` (non-empty,
    /// non-sentinel) wins over env/config so a freshly-typed onboarding
    /// key takes effect immediately.
    #[test]
    fn provider_api_key_prefers_explicit_in_memory_override() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-override-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config = Config {
            api_key: Some("freshly-typed-key".to_string()),
            ..Config::default()
        };
        let resolved = config
            .provider_api_key()
            .expect("explicit override must resolve");
        assert_eq!(resolved, "freshly-typed-key");
        Ok(())
    }

    #[test]
    fn provider_api_key_prefers_saved_config_over_stale_env() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-config-over-env-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        unsafe {
            env::set_var("DEEPSEEK_API_KEY", "stale-env-key");
        }
        let config = Config {
            api_key: Some("fresh-config-key".to_string()),
            ..Config::default()
        };
        assert_eq!(config.provider_api_key()?, "fresh-config-key");
        unsafe {
            env::remove_var("DEEPSEEK_API_KEY");
        }
        Ok(())
    }

    #[test]
    fn active_provider_detects_env_only_api_key() -> Result<()> {
        let _lock = lock_test_env();
        let temp_root =
            env::temp_dir().join(format!("codesmith-cli-env-only-key-{}", std::process::id()));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        unsafe {
            env::set_var("DEEPSEEK_API_KEY", "env-only-key");
        }
        let mut config = Config::default();
        assert!(active_provider_has_env_api_key(&config));
        assert!(!active_provider_has_config_api_key(&config));
        assert!(active_provider_uses_env_only_api_key(&config));

        config.api_key = Some("config-key".to_string());
        assert!(active_provider_has_config_api_key(&config));
        assert!(!active_provider_uses_env_only_api_key(&config));

        unsafe {
            env::remove_var("DEEPSEEK_API_KEY");
        }
        Ok(())
    }

    #[test]
    fn provider_api_key_ignores_sentinel_placeholder() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-sentinel-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config = Config {
            api_key: Some(API_KEYRING_SENTINEL.to_string()),
            ..Config::default()
        };
        // Sentinel must not be treated as a real key — the resolver should
        // fall through to env / config-provider and ultimately bail out
        // with a "key not found" error.
        let _err = config
            .provider_api_key()
            .expect_err("sentinel placeholder must not satisfy the API key check");
        Ok(())
    }

    fn in_memory_secrets() -> codesmith_secrets::Secrets {
        codesmith_secrets::Secrets::new(std::sync::Arc::new(
            codesmith_secrets::InMemoryKeyringStore::new(),
        ))
    }

    /// The additive runtime layer: a key only the credential store holds (the
    /// desktop Models page's write path) resolves at client construction,
    /// while the prompt-free accessor keeps ignoring the store.
    #[test]
    fn provider_api_key_from_secrets_falls_back_to_store_for_builtin() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-store-fallback-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);
        // EnvGuard does not clear the app-wide fallback name.
        let _codesmith_key =
            codesmith_agent_runtime::test_support::EnvVarGuard::remove("CODESMITH_API_KEY");

        let secrets = in_memory_secrets();
        secrets.set("deepseek", "store-only-key")?;
        let config = Config::default();

        assert!(
            config.provider_api_key().is_err(),
            "provider_api_key must stay prompt-free (it is doctor/status's path)"
        );
        assert_eq!(
            config.provider_api_key_from_secrets(&secrets)?,
            "store-only-key"
        );

        // An empty stored value is not a key.
        secrets.set("deepseek", "   ")?;
        assert!(config.provider_api_key_from_secrets(&secrets).is_err());
        Ok(())
    }

    /// Config file and environment still win: the store is the last layer,
    /// consulted only before the missing-key error.
    #[test]
    fn provider_api_key_from_secrets_keeps_config_and_env_ahead_of_store() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-store-precedence-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);
        let _codesmith_key =
            codesmith_agent_runtime::test_support::EnvVarGuard::remove("CODESMITH_API_KEY");

        let secrets = in_memory_secrets();
        secrets.set("deepseek", "store-key")?;

        let config = Config {
            api_key: Some("config-key".to_string()),
            ..Config::default()
        };
        assert_eq!(
            config.provider_api_key_from_secrets(&secrets)?,
            "config-key"
        );

        let config = Config::default();
        unsafe { env::set_var("DEEPSEEK_API_KEY", "env-key") };
        assert_eq!(config.provider_api_key_from_secrets(&secrets)?, "env-key");
        unsafe { env::remove_var("DEEPSEEK_API_KEY") };
        assert_eq!(config.provider_api_key_from_secrets(&secrets)?, "store-key");
        Ok(())
    }

    /// A custom route reads the store under its `[[providers.custom]]` id and
    /// an unset puts the missing-key error back — the desktop page's set /
    /// unset contract, seen from the runtime side.
    #[test]
    fn provider_api_key_from_secrets_serves_custom_provider_by_id() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-store-custom-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config = Config {
            custom_provider: Some("acme".to_string()),
            providers: Some(ProvidersConfig {
                custom: vec![CustomProviderConfig {
                    id: "acme".to_string(),
                    base_url: Some("https://gateway.acme.example/v1".to_string()),
                    model: Some("acme-flagship".to_string()),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Config::default()
        };
        let secrets = in_memory_secrets();
        assert!(
            config.provider_api_key().is_err(),
            "no config or env key exists for the remote custom route"
        );

        secrets.set("acme", "custom-store-key")?;
        assert_eq!(
            config.provider_api_key_from_secrets(&secrets)?,
            "custom-store-key"
        );

        secrets.delete("acme")?;
        assert!(
            config.provider_api_key_from_secrets(&secrets).is_err(),
            "unset must restore the missing-key error"
        );
        Ok(())
    }

    #[test]
    fn default_user_paths_use_codesmith_home_for_fresh_installs() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-fresh-home-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config = Config::default();
        assert_eq!(
            default_config_path().unwrap(),
            temp_root.join(".codesmith").join("config.toml")
        );
        assert_eq!(
            config.mcp_config_path(),
            temp_root.join(".codesmith").join("mcp.json")
        );
        assert_eq!(
            config.notes_path(),
            temp_root.join(".codesmith").join("notes.txt")
        );
        assert_eq!(
            config.memory_path(),
            temp_root.join(".codesmith").join("memory.md")
        );

        Ok(())
    }

    #[test]
    fn resolve_load_config_path_honors_codesmith_home() {
        let _lock = lock_test_env();
        let prev_home = env::var_os("CODESMITH_HOME");
        let prev_config_path = env::var_os("CODESMITH_CONFIG_PATH");
        let scratch = tempfile::tempdir().expect("scratch CODESMITH_HOME");
        unsafe {
            env::remove_var("CODESMITH_CONFIG_PATH");
            env::set_var("CODESMITH_HOME", scratch.path());
        }

        let resolved = resolve_load_config_path(None);

        unsafe {
            EnvGuard::restore_var("CODESMITH_HOME", prev_home);
            EnvGuard::restore_var("CODESMITH_CONFIG_PATH", prev_config_path);
        }
        assert_eq!(
            resolved,
            Some(scratch.path().join("config.toml")),
            "CODESMITH_HOME is the documented base-data-directory override; \
             Config::load must read its config.toml, not the real ~/.codesmith one"
        );
    }

    #[test]
    fn home_data_defaults_follow_codesmith_home() {
        let _lock = lock_test_env();
        let prev_home = env::var_os("CODESMITH_HOME");
        let scratch = tempfile::tempdir().expect("scratch CODESMITH_HOME");
        unsafe { env::set_var("CODESMITH_HOME", scratch.path()) };

        let config = Config::default();
        let resolved = [
            config.skills_dir(),
            config.mcp_config_path(),
            config.notes_path(),
            config.memory_path(),
        ];

        unsafe { EnvGuard::restore_var("CODESMITH_HOME", prev_home) };
        let expected = [
            scratch.path().join("skills"),
            scratch.path().join("mcp.json"),
            scratch.path().join("notes.txt"),
            scratch.path().join("memory.md"),
        ];
        for (got, want) in resolved.iter().zip(&expected) {
            assert_eq!(
                got, want,
                "home-dir defaults are base-data-directory contents and must \
                 follow the documented CODESMITH_HOME override"
            );
        }
    }

    #[test]
    fn codesmith_config_path_env_overrides_default() -> Result<()> {
        let _lock = lock_test_env();
        let prev_codesmith = env::var_os("CODESMITH_CONFIG_PATH");
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-config-env-test-{}-{}",
            std::process::id(),
            nanos
        ));
        let preferred = temp_root.join("preferred.toml");

        unsafe {
            env::set_var("CODESMITH_CONFIG_PATH", &preferred);
        }

        assert_eq!(env_config_path().unwrap(), preferred);

        unsafe {
            EnvGuard::restore_var("CODESMITH_CONFIG_PATH", prev_codesmith);
        }

        Ok(())
    }

    #[test]
    fn test_tilde_expansion_in_paths() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-tilde-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config = Config {
            skills_dir: Some("~/.codesmith/skills".to_string()),
            ..Default::default()
        };
        let expected_skills = temp_root.join(".codesmith").join("skills");
        let actual_skills = config.skills_dir();
        assert_eq!(
            actual_skills.components().collect::<Vec<_>>(),
            expected_skills.components().collect::<Vec<_>>()
        );

        Ok(())
    }

    #[test]
    fn test_load_uses_tilde_expanded_codesmith_config_path() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-load-tilde-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config_path = temp_root.join(".custom-codesmith").join("config.toml");
        ensure_parent_dir(&config_path)?;
        fs::write(&config_path, "api_key = \"test-key\"\n")?;

        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("CODESMITH_CONFIG_PATH", "~/.custom-codesmith/config.toml");
        }

        let config = Config::load(None, None)?;
        assert_eq!(config.api_key.as_deref(), Some("test-key"));
        Ok(())
    }

    #[test]
    fn test_load_falls_back_to_home_config_when_env_path_missing() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-load-fallback-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let home_config = temp_root.join(".codesmith").join("config.toml");
        ensure_parent_dir(&home_config)?;
        fs::write(&home_config, "api_key = \"home-key\"\n")?;

        let missing = temp_root.join("missing-config.toml");
        let home = home_config_path().expect("EnvGuard points the home config at the temp root");

        // `$CODESMITH_CONFIG_PATH` names no file and a home config exists:
        // `Config::load` runs on the home config instead. Pinned as what
        // the code does today — the explicit `--config` branch and the
        // workspace-trust store (`default_config_path`) do not fall back,
        // and whether the operator's path should fail loud instead is an
        // open product question; this assertion changes with the answer.
        {
            let _env = EnvVarGuard::set("CODESMITH_CONFIG_PATH", missing.clone());
            assert_eq!(resolve_load_config_path(None), Some(home.clone()));
            let config = Config::load(None, None)?;
            assert_eq!(config.api_key.as_deref(), Some("home-key"));
        }

        // An existing env path is the config; the home file is not read.
        let env_config = temp_root.join("env-config.toml");
        fs::write(&env_config, "api_key = \"env-key\"\n")?;
        {
            let _env = EnvVarGuard::set("CODESMITH_CONFIG_PATH", env_config.clone());
            assert_eq!(resolve_load_config_path(None), Some(env_config.clone()));
            let config = Config::load(None, None)?;
            assert_eq!(config.api_key.as_deref(), Some("env-key"));
        }

        // Neither file exists: the env path is returned as given, so the
        // load yields defaults there — where first-run creation writes.
        fs::remove_file(&home)?;
        {
            let _env = EnvVarGuard::set("CODESMITH_CONFIG_PATH", missing.clone());
            assert_eq!(resolve_load_config_path(None), Some(missing.clone()));
            Config::load(None, None)?;
        }
        Ok(())
    }

    #[test]
    fn test_nonexistent_profile_error() {
        let mut profiles = HashMap::new();
        profiles.insert("work".to_string(), Config::default());
        let config = ConfigFile {
            base: Config::default(),
            profiles: Some(profiles),
        };

        let err = apply_profile(config, Some("nonexistent")).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("Profile 'nonexistent' not found"));
        assert!(message.contains("Available profiles"));
        assert!(message.contains("work"));
    }

    #[test]
    fn test_profile_with_no_profiles_section() {
        let config = ConfigFile {
            base: Config::default(),
            profiles: None,
        };

        let err = apply_profile(config, Some("missing")).unwrap_err();
        assert!(err.to_string().contains("Available profiles: none"));
    }

    #[test]
    fn test_empty_api_key_rejected() {
        let config = Config {
            api_key: Some("   ".to_string()),
            ..Default::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn test_missing_api_key_allowed() -> Result<()> {
        let config = Config::default();
        config.validate()?;
        Ok(())
    }

    #[test]
    fn apply_env_overrides_ignores_empty_api_key() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-empty-key-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        // Simulate a fresh user who copied .env.example to .env without
        // filling in DEEPSEEK_API_KEY: dotenv loads it as the empty string.
        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("DEEPSEEK_API_KEY", "");
        }

        let mut config = Config {
            api_key: Some("from-config-file".to_string()),
            ..Default::default()
        };
        apply_env_overrides(&mut config).expect("env overrides apply");

        assert_eq!(config.api_key.as_deref(), Some("from-config-file"));
        config.validate()?;
        Ok(())
    }

    /// Found in the review: an `OPENAI_MODEL=` left unfilled in a copied
    /// `.env` became `Some("")` and every request went out with an empty
    /// model id.
    #[test]
    fn an_empty_provider_model_env_keeps_the_configured_model() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-empty-model-env-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("OPENAI_MODEL", "");
            env::set_var("VLLM_MODEL", "");
        }
        let mut config = Config {
            provider: Some("openai".to_string()),
            providers: Some(ProvidersConfig {
                openai: ProviderConfig {
                    model: Some("file-model".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        apply_env_overrides(&mut config).expect("env overrides apply");
        assert_eq!(config.default_model(), "file-model");

        config.provider = Some("vllm".to_string());
        apply_env_overrides(&mut config).expect("env overrides apply");
        assert!(
            config
                .providers
                .as_ref()
                .and_then(|providers| providers.vllm.model.as_ref())
                .is_none(),
            "a blank VLLM_MODEL writes nothing"
        );
        Ok(())
    }

    #[test]
    fn apply_env_overrides_does_not_copy_api_key_into_config() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-env-key-not-config-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        unsafe {
            env::set_var("DEEPSEEK_API_KEY", "env-key");
        }
        let mut config = Config::default();
        apply_env_overrides(&mut config).expect("env overrides apply");

        assert_eq!(config.api_key, None);
        assert_eq!(config.provider_api_key()?, "env-key");
        unsafe {
            env::remove_var("DEEPSEEK_API_KEY");
        }
        Ok(())
    }

    #[test]
    fn normalize_model_name_preserves_v_series_snapshots() {
        // v4 canonical forms still resolve
        assert_eq!(
            normalize_model_name("deepseek-v4-pro").as_deref(),
            Some("deepseek-v4-pro")
        );
        assert_eq!(
            normalize_model_name("deepseek-v4pro").as_deref(),
            Some("deepseek-v4-pro")
        );
        // v-series dated snapshots pass through unchanged
        assert_eq!(
            normalize_model_name("deepseek-v4-flash-20260423").as_deref(),
            Some("deepseek-v4-flash-20260423")
        );
        // future v-series identities pass through
        assert_eq!(
            normalize_model_name("deepseek-v5-pro-20270101").as_deref(),
            Some("deepseek-v5-pro-20270101")
        );
        // legacy names pass through unchanged — server decides
        assert_eq!(
            normalize_model_name("deepseek-chat").as_deref(),
            Some("deepseek-chat")
        );
        // cross-provider names still normalize
        assert_eq!(
            normalize_model_name("deepseek-ai/deepseek-v4-pro").as_deref(),
            Some("deepseek-ai/deepseek-v4-pro")
        );
        // preserve exact case for providers that require case-sensitive model IDs
        assert_eq!(
            normalize_model_name("DeepSeek-V4-Pro").as_deref(),
            Some("DeepSeek-V4-Pro")
        );
        assert_eq!(
            normalize_model_name("deepseek-ai/DeepSeek-V4-Pro").as_deref(),
            Some("deepseek-ai/DeepSeek-V4-Pro")
        );
    }

    #[test]
    fn normalize_model_for_provider_keeps_provider_remaps_when_case_is_preserved() {
        assert_eq!(
            normalize_model_for_provider(ApiProvider::Deepseek, "DeepSeek-V4-Pro").as_deref(),
            Some("DeepSeek-V4-Pro")
        );
        assert_eq!(
            normalize_model_for_provider(ApiProvider::NvidiaNim, "DeepSeek-V4-Pro").as_deref(),
            Some(DEFAULT_NVIDIA_NIM_MODEL)
        );
    }

    #[test]
    fn normalize_model_name_rejects_invalid_or_non_deepseek_ids() {
        assert!(normalize_model_name("qwen3-coder").is_none());
        assert!(normalize_model_name("codesmith v4").is_none());
        assert!(normalize_model_name("").is_none());
    }

    #[test]
    fn normalize_model_name_accepts_provider_prefixed_deepseek_ids() {
        assert_eq!(
            normalize_model_name("accounts/fireworks/models/deepseek-v4-flash").as_deref(),
            Some("accounts/fireworks/models/deepseek-v4-flash")
        );
        assert_eq!(
            normalize_model_name("provider/deepseek-ai/deepseek-v4-pro").as_deref(),
            Some("provider/deepseek-ai/deepseek-v4-pro")
        );
    }

    #[test]
    fn default_context_seams_are_opt_in() {
        let config = Config::default();
        assert!(!config.context.enabled.unwrap_or(false));
        // The config table leaves every seam knob unset: each default is
        // the consumer's (`seam_manager::DEFAULT_*`), applied where the
        // value is read — so what the config holds for each is "unset".
        assert!(config.context.l1_threshold.is_none());
        assert!(config.context.cycle_threshold.is_none());
        assert!(config.context.seam_model.is_none());
    }

    #[test]
    fn profile_without_context_does_not_disable_base_context() {
        let mut profiles = HashMap::new();
        profiles.insert("work".to_string(), Config::default());
        let config = ConfigFile {
            base: Config {
                context: ContextConfig {
                    enabled: Some(true),
                    ..Default::default()
                },
                ..Default::default()
            },
            profiles: Some(profiles),
        };

        let merged = apply_profile(config, Some("work")).expect("profile");
        assert_eq!(merged.context.enabled, Some(true));
    }

    #[test]
    fn removed_context_per_model_table_is_ignored_for_compatibility() -> Result<()> {
        let parsed: ConfigFile = toml::from_str(
            r#"
            [context]
            enabled = true

            [context.per_model.deepseek-v4-pro]
            l1_threshold = 111
            l2_threshold = 222
            l3_threshold = 333
            cycle_threshold = 444
            "#,
        )?;

        assert_eq!(parsed.base.context.enabled, Some(true));
        Ok(())
    }

    #[test]
    fn project_context_pack_defaults_on_and_can_be_disabled() {
        let mut config = Config::default();
        assert!(config.project_context_pack_enabled());

        config.context.project_pack = Some(false);
        assert!(!config.project_context_pack_enabled());
    }

    #[test]
    fn validate_accepts_future_deepseek_model_id() -> Result<()> {
        let config = Config {
            default_text_model: Some("deepseek-v4".to_string()),
            ..Default::default()
        };
        config.validate()?;
        Ok(())
    }

    #[test]
    fn validate_accepts_auto_default_text_model() -> Result<()> {
        let config = Config {
            default_text_model: Some("auto".to_string()),
            ..Default::default()
        };
        config.validate()?;
        assert_eq!(config.default_model(), "auto");
        Ok(())
    }

    #[test]
    fn personality_defaults_to_calm_and_resolves_configured_value() {
        let config = Config::default();
        assert_eq!(config.personality(), crate::prompts::Personality::Calm);

        let config = Config {
            personality: Some("Playful".to_string()),
            ..Default::default()
        };
        assert_eq!(config.personality(), crate::prompts::Personality::Playful);

        // Invalid values degrade to calm here; `validate` is what rejects
        // them at load time.
        let config = Config {
            personality: Some("bogus".to_string()),
            ..Default::default()
        };
        assert_eq!(config.personality(), crate::prompts::Personality::Calm);
    }

    #[test]
    fn validate_rejects_unknown_personality() -> Result<()> {
        let config = Config {
            personality: Some("bogus".to_string()),
            ..Default::default()
        };
        assert!(config.validate().is_err());

        let config = Config {
            personality: Some("playful".to_string()),
            ..Default::default()
        };
        config.validate()?;
        Ok(())
    }

    #[test]
    fn retry_total_timeout_reaches_the_retry_config() {
        let config: Config = toml::from_str("[retry]\ntotal_timeout = 12.5\n").expect("config");
        let retry = codesmith_agent::llm_client::RetryConfig::from(config.retry_policy());
        assert_eq!(retry.total_timeout, 12.5);

        // Unset: no cap.
        let retry =
            codesmith_agent::llm_client::RetryConfig::from(Config::default().retry_policy());
        assert_eq!(retry.total_timeout, 0.0);
    }

    #[test]
    fn retry_total_timeout_rejects_negative_and_nan() {
        for bad in ["-1", "nan", "-inf"] {
            let config: Config =
                toml::from_str(&format!("[retry]\ntotal_timeout = {bad}\n")).expect("config");
            let err = config.validate().expect_err("must fail loud at load");
            assert!(
                err.to_string().contains("[retry] total_timeout"),
                "{bad}: {err}"
            );
        }
        // `inf` is the TOML spelling of "no cap".
        let config: Config = toml::from_str("[retry]\ntotal_timeout = inf\n").expect("config");
        config.validate().expect("+inf is no cap");
    }

    #[test]
    fn turn_executor_selects_builtin_and_defers_id_validation_to_assembly() -> Result<()> {
        // Default resolves to the builtin loop.
        assert_eq!(Config::default().turn_executor_id(), "builtin".to_string());

        // `validate` does NOT gate the id anymore: a dylib-tier
        // contribution resolves only at turn assembly, so a pre-load check
        // would reject a valid id (the gate is the engine's per-turn
        // resolution — pinned in codesmith-agent-runtime's
        // `resolve_miss_names_ids_and_remedy`). An unknown id still
        // validates structurally here.
        let config = Config {
            turn_executor: Some("some-dylib-loop".to_string()),
            ..Default::default()
        };
        config.validate()?;
        Ok(())
    }

    #[test]
    fn merge_config_lets_profile_override_personality() {
        let base = Config {
            personality: Some("calm".to_string()),
            ..Default::default()
        };
        let profile = Config {
            personality: Some("playful".to_string()),
            ..Default::default()
        };
        let merged = merge_config(base, profile);
        assert_eq!(merged.personality.as_deref(), Some("playful"));

        // Profile without the key keeps the user-level value.
        let merged = merge_config(merged, Config::default());
        assert_eq!(merged.personality.as_deref(), Some("playful"));
    }

    #[test]
    fn deepseek_provider_defaults_to_beta_endpoint() {
        let config = Config::default();

        assert_eq!(config.api_provider(), ApiProvider::Deepseek);
        assert_eq!(config.provider_base_url(), DEFAULT_DEEPSEEK_BASE_URL);
    }

    #[test]
    fn explicit_deepseek_base_url_overrides_beta_default() {
        let config = Config {
            base_url: Some("https://api.deepseek.com".to_string()),
            ..Default::default()
        };

        assert_eq!(config.api_provider(), ApiProvider::Deepseek);
        assert_eq!(config.provider_base_url(), "https://api.deepseek.com");
    }

    #[test]
    fn loopback_deepseek_base_url_runs_without_api_key() -> Result<()> {
        let _lock = lock_test_env();
        // With `DEEPSEEK_API_KEY` exported the resolver below reads it
        // before the loopback rule; the guard keeps the answer the test's.
        let tmp = tempfile::tempdir()?;
        let _guard = EnvGuard::new(tmp.path());
        let config = Config {
            base_url: Some("http://127.0.0.1:8000/v1".to_string()),
            ..Default::default()
        };

        assert_eq!(config.api_provider(), ApiProvider::Deepseek);
        assert!(has_api_key(&config));
        assert_eq!(config.provider_api_key()?, "");
        Ok(())
    }

    #[test]
    fn deepseek_model_env_overrides_default_text_model() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-model-env-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("CODESMITH_MODEL", "deepseek-v4-flash-20260423");
        }

        let config = Config::load(None, None)?;
        // v-series snapshots pass through unchanged — no alias folding
        assert_eq!(
            config.default_text_model.as_deref(),
            Some("deepseek-v4-flash-20260423")
        );
        Ok(())
    }

    #[test]
    fn http_headers_load_from_root_config() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-http-headers-root-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config_path = temp_root.join(".codesmith").join("config.toml");
        ensure_parent_dir(&config_path)?;
        fs::write(
            &config_path,
            r#"
api_key = "test-key"
http_headers = { "X-Model-Provider-Id" = "tongyi" }
"#,
        )?;

        let config = Config::load(None, None)?;
        assert_eq!(
            config
                .http_headers()
                .get("X-Model-Provider-Id")
                .map(String::as_str),
            Some("tongyi")
        );
        Ok(())
    }

    #[test]
    fn provider_http_headers_extend_and_override_root_config() {
        let mut providers = ProvidersConfig::default();
        providers.deepseek.http_headers = Some(HashMap::from([
            ("X-Model-Provider-Id".to_string(), "tongyi".to_string()),
            ("X-Shared".to_string(), "provider".to_string()),
        ]));
        let config = Config {
            http_headers: Some(HashMap::from([
                ("X-Root".to_string(), "root".to_string()),
                ("X-Shared".to_string(), "root".to_string()),
            ])),
            providers: Some(providers),
            ..Default::default()
        };

        let headers = config.http_headers();
        assert_eq!(
            headers.get("X-Model-Provider-Id").map(String::as_str),
            Some("tongyi")
        );
        assert_eq!(headers.get("X-Root").map(String::as_str), Some("root"));
        assert_eq!(
            headers.get("X-Shared").map(String::as_str),
            Some("provider")
        );

        // Found in the review: with a custom entry selected, the fallback
        // table's headers were merged in and sent to the other endpoint.
        let custom = Config {
            custom_provider: Some("gw".to_string()),
            providers: Some(ProvidersConfig {
                deepseek: ProviderConfig {
                    http_headers: Some(HashMap::from([("X-Dept".to_string(), "a".to_string())])),
                    ..Default::default()
                },
                custom: vec![CustomProviderConfig {
                    id: "gw".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(
            !custom.http_headers().contains_key("X-Dept"),
            "a custom gateway does not inherit the builtin table's headers: {:?}",
            custom.http_headers()
        );
    }

    #[test]
    fn http_headers_env_overrides_config() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-http-headers-env-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config_path = temp_root.join(".codesmith").join("config.toml");
        ensure_parent_dir(&config_path)?;
        fs::write(
            &config_path,
            r#"
api_key = "test-key"
http_headers = { "X-Model-Provider-Id" = "from-file" }
"#,
        )?;
        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("CODESMITH_HTTP_HEADERS", "X-Model-Provider-Id=from-env");
        }

        let config = Config::load(None, None)?;
        assert_eq!(
            config
                .http_headers()
                .get("X-Model-Provider-Id")
                .map(String::as_str),
            Some("from-env")
        );
        // Found in the review: a malformed value was dropped silently —
        // no header applied, nothing printed.
        unsafe {
            env::set_var("CODESMITH_HTTP_HEADERS", "Authorization: Bearer abc");
        }
        let err = Config::load(None, None).expect_err("a malformed header list fails loud");
        let err = format!("{err:#}");
        assert!(err.contains("Authorization: Bearer abc"), "{err}");
        unsafe {
            env::remove_var("CODESMITH_HTTP_HEADERS");
        }
        Ok(())
    }

    #[test]
    fn nvidia_nim_provider_uses_nim_defaults() -> Result<()> {
        let config = Config {
            provider: Some("nvidia-nim".to_string()),
            ..Default::default()
        };

        config.validate()?;
        assert_eq!(config.api_provider(), ApiProvider::NvidiaNim);
        assert_eq!(config.default_model(), DEFAULT_NVIDIA_NIM_MODEL);
        assert_eq!(config.provider_base_url(), DEFAULT_NVIDIA_NIM_BASE_URL);
        Ok(())
    }

    #[test]
    fn nvidia_nim_provider_normalizes_deepseek_v4_pro_alias() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-nim-model-alias-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config_path = temp_root.join(".codesmith").join("config.toml");
        ensure_parent_dir(&config_path)?;
        fs::write(
            &config_path,
            "provider = \"nvidia-nim\"\ndefault_text_model = \"deepseek-v4-pro\"\napi_key = \"nim-key\"\n",
        )?;

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::NvidiaNim);
        assert_eq!(
            config.default_text_model.as_deref(),
            Some(DEFAULT_NVIDIA_NIM_MODEL)
        );
        Ok(())
    }

    #[test]
    fn nvidia_nim_provider_normalizes_deepseek_v4_flash_alias() -> Result<()> {
        let config = Config {
            provider: Some("nvidia-nim".to_string()),
            default_text_model: Some("deepseek-v4-flash".to_string()),
            ..Default::default()
        };

        config.validate()?;
        assert_eq!(config.default_model(), DEFAULT_NVIDIA_NIM_FLASH_MODEL);
        Ok(())
    }

    #[test]
    fn nvidia_nim_env_overrides_provider_and_credentials() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-nim-env-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("CODESMITH_PROVIDER", "nvidia-nim");
            env::set_var("NVIDIA_API_KEY", "nim-env-key");
            env::set_var("NVIDIA_NIM_MODEL", "deepseek-ai/deepseek-v4-pro");
        }

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::NvidiaNim);
        assert_eq!(config.provider_api_key()?, "nim-env-key");
        assert_eq!(config.default_model(), DEFAULT_NVIDIA_NIM_MODEL);
        Ok(())
    }

    #[test]
    fn nvidia_nim_env_accepts_short_nim_base_url_alias() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-nim-base-url-alias-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("CODESMITH_PROVIDER", "nvidia-nim");
            env::set_var("NIM_BASE_URL", "https://short-nim.example/v1");
        }

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::NvidiaNim);
        assert_eq!(config.provider_base_url(), "https://short-nim.example/v1");
        Ok(())
    }

    /// Snapshot-and-restore guard for app-knob env vars that the big
    /// [`EnvGuard`] does not cover (approval/sandbox/skills and their
    /// `CODESMITH_*` aliases).
    struct KnobGuard(Vec<(&'static str, Option<OsString>)>);

    impl KnobGuard {
        fn new(keys: &[&'static str]) -> Self {
            let saved: Vec<_> = keys.iter().map(|k| (*k, env::var_os(k))).collect();
            // Safety: test-only environment mutation guarded by a global mutex.
            unsafe {
                keys.iter().for_each(|k| env::remove_var(k));
            }
            Self(saved)
        }
    }

    impl Drop for KnobGuard {
        fn drop(&mut self) {
            // Safety: restoring snapshots taken under the test env mutex.
            unsafe {
                for (key, value) in self.0.iter() {
                    if let Some(value) = value {
                        env::set_var(key, value);
                    } else {
                        env::remove_var(key);
                    }
                }
            }
        }
    }

    #[test]
    fn codesmith_env_knobs_take_precedence_in_tui_overrides() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-knob-precedence-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);
        let _knobs = KnobGuard::new(&[
            "CODESMITH_APPROVAL_POLICY",
            "CODESMITH_SANDBOX_MODE",
            "CODESMITH_SKILLS_DIR",
        ]);

        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("CODESMITH_APPROVAL_POLICY", "on-request");
            env::set_var("CODESMITH_SANDBOX_MODE", "workspace-write");
            env::set_var("CODESMITH_SKILLS_DIR", "/tmp/codesmith-skills");
        }

        let config = Config::load(None, None)?;
        assert_eq!(config.approval_policy.as_deref(), Some("on-request"));
        assert_eq!(config.sandbox_mode.as_deref(), Some("workspace-write"));
        assert_eq!(config.skills_dir.as_deref(), Some("/tmp/codesmith-skills"));
        Ok(())
    }

    #[test]
    fn nvidia_nim_env_accepts_facade_base_url_forwarding() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-nim-forwarded-base-url-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("CODESMITH_PROVIDER", "nvidia-nim");
            env::set_var("CODESMITH_BASE_URL", "https://forwarded-nim.example/v1");
        }

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::NvidiaNim);
        assert_eq!(
            config.provider_base_url(),
            "https://forwarded-nim.example/v1"
        );
        Ok(())
    }

    #[test]
    fn openai_provider_uses_openai_compatible_defaults() -> Result<()> {
        let config = Config {
            provider: Some("openai".to_string()),
            ..Default::default()
        };

        config.validate()?;
        assert_eq!(config.api_provider(), ApiProvider::Openai);
        assert_eq!(config.default_model(), DEFAULT_OPENAI_MODEL);
        assert_eq!(config.provider_base_url(), DEFAULT_OPENAI_BASE_URL);
        Ok(())
    }

    #[test]
    fn xiaomi_mimo_provider_uses_documented_defaults() -> Result<()> {
        let config = Config {
            provider: Some("xiaomi-mimo".to_string()),
            ..Default::default()
        };

        config.validate()?;
        assert_eq!(config.api_provider(), ApiProvider::XiaomiMimo);
        assert_eq!(config.default_model(), DEFAULT_XIAOMI_MIMO_MODEL);
        assert_eq!(config.provider_base_url(), DEFAULT_XIAOMI_MIMO_BASE_URL);
        Ok(())
    }

    #[test]
    fn xiaomi_mimo_env_overrides_provider_base_url_model_and_key() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-xiaomi-mimo-env-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("CODESMITH_PROVIDER", "mimo");
            env::set_var("MIMO_API_KEY", "mimo-env-key");
            env::set_var("MIMO_BASE_URL", "https://mimo-gateway.example/v1");
            env::set_var("MIMO_MODEL", "mimo-v2.5");
        }

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::XiaomiMimo);
        assert_eq!(config.provider_api_key()?, "mimo-env-key");
        assert_eq!(
            config.provider_base_url(),
            "https://mimo-gateway.example/v1"
        );
        assert_eq!(config.default_model(), "mimo-v2.5");
        Ok(())
    }

    #[test]
    fn atlascloud_provider_uses_documented_defaults() -> Result<()> {
        let config = Config {
            provider: Some("atlascloud".to_string()),
            ..Default::default()
        };

        config.validate()?;
        assert_eq!(config.api_provider(), ApiProvider::Atlascloud);
        assert_eq!(config.default_model(), DEFAULT_ATLASCLOUD_MODEL);
        assert_eq!(config.provider_base_url(), DEFAULT_ATLASCLOUD_BASE_URL);
        Ok(())
    }

    #[test]
    fn atlascloud_env_overrides_provider_base_url_and_model() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-atlascloud-env-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        unsafe {
            env::set_var("CODESMITH_PROVIDER", "atlascloud");
            env::set_var("ATLASCLOUD_API_KEY", "atlascloud-env-key");
            env::set_var("ATLASCLOUD_BASE_URL", "https://api.atlascloud.ai/v1");
            env::set_var("ATLASCLOUD_MODEL", "deepseek-ai/deepseek-v4-flash");
        }

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::Atlascloud);
        assert_eq!(config.provider_api_key()?, "atlascloud-env-key");
        assert_eq!(config.provider_base_url(), "https://api.atlascloud.ai/v1");
        assert_eq!(config.default_model(), "deepseek-ai/deepseek-v4-flash");
        Ok(())
    }

    #[test]
    fn wanjie_ark_provider_uses_documented_defaults() -> Result<()> {
        let config = Config {
            provider: Some("wanjie-ark".to_string()),
            ..Default::default()
        };

        config.validate()?;
        assert_eq!(config.api_provider(), ApiProvider::WanjieArk);
        assert_eq!(config.default_model(), DEFAULT_WANJIE_ARK_MODEL);
        assert_eq!(config.provider_base_url(), DEFAULT_WANJIE_ARK_BASE_URL);
        Ok(())
    }

    #[test]
    fn wanjie_ark_env_overrides_provider_base_url_model_and_key() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-wanjie-env-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        unsafe {
            env::set_var("CODESMITH_PROVIDER", "ark-wanjie");
            env::set_var("WANJIE_ARK_API_KEY", "wanjie-env-key");
            env::set_var("WANJIE_ARK_BASE_URL", "https://wanjie.example/api/v1");
            env::set_var("WANJIE_ARK_MODEL", "wanjie-model-id");
        }

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::WanjieArk);
        assert_eq!(config.provider_api_key()?, "wanjie-env-key");
        assert_eq!(config.provider_base_url(), "https://wanjie.example/api/v1");
        assert_eq!(config.default_model(), "wanjie-model-id");
        Ok(())
    }

    #[test]
    fn wanjie_ark_provider_accepts_custom_model_and_table_key() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-wanjie-table-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config_path = temp_root.join(".codesmith").join("config.toml");
        ensure_parent_dir(&config_path)?;
        fs::write(
            &config_path,
            r#"provider = "wanjie-ark"

[providers.wanjie_ark]
api_key = "wanjie-table-key"
base_url = "https://maas-openapi.wanjiedata.com/api/v1"
model = "account-model-id"
"#,
        )?;

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::WanjieArk);
        assert_eq!(config.provider_api_key()?, "wanjie-table-key");
        assert_eq!(
            config.provider_base_url(),
            "https://maas-openapi.wanjiedata.com/api/v1"
        );
        assert_eq!(config.default_model(), "account-model-id");
        Ok(())
    }

    #[test]
    fn anthropic_provider_reads_anthropic_base_url_env() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-anthropic-base-url-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        // `EnvGuard` does not save the ANTHROPIC_* pair: each value rides an
        // `EnvVarGuard` so it is restored when this test returns.
        let _provider = EnvVarGuard::set("CODESMITH_PROVIDER", "anthropic");
        let _api_key = EnvVarGuard::set("ANTHROPIC_API_KEY", "anthropic-env-key");
        let _base_url = EnvVarGuard::set(
            "ANTHROPIC_BASE_URL",
            "https://token-plan.cn-beijing.maas.aliyuncs.com/apps/anthropic",
        );

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::Anthropic);
        assert_eq!(config.provider_api_key()?, "anthropic-env-key");
        assert_eq!(
            config.provider_base_url(),
            "https://token-plan.cn-beijing.maas.aliyuncs.com/apps/anthropic"
        );
        Ok(())
    }

    /// The test above used to leave `ANTHROPIC_API_KEY` and
    /// `ANTHROPIC_BASE_URL` exported for the rest of the process — `EnvGuard`
    /// never saved them — so a later test reading the Anthropic key
    /// (`utility_provider_own_key_reads_the_providers_config_and_env`) saw a
    /// key nobody set. Run as a function, it must leave both as it found them.
    #[test]
    fn anthropic_env_test_leaves_the_anthropic_environment_as_it_found_it() {
        let before = {
            let _lock = lock_test_env();
            (
                env::var_os("ANTHROPIC_API_KEY"),
                env::var_os("ANTHROPIC_BASE_URL"),
            )
        };
        anthropic_provider_reads_anthropic_base_url_env().expect("the env test itself passes");
        let _lock = lock_test_env();
        assert_eq!(
            env::var_os("ANTHROPIC_API_KEY"),
            before.0,
            "ANTHROPIC_API_KEY was left exported"
        );
        assert_eq!(
            env::var_os("ANTHROPIC_BASE_URL"),
            before.1,
            "ANTHROPIC_BASE_URL was left exported"
        );
    }

    #[test]
    fn openai_provider_accepts_custom_model_and_base_url() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-openai-table-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config_path = temp_root.join(".codesmith").join("config.toml");
        ensure_parent_dir(&config_path)?;
        fs::write(
            &config_path,
            r#"provider = "openai"

[providers.openai]
api_key = "openai-table-key"
base_url = "https://openai-compatible.example/api/coding/paas/v4"
model = "glm-5"
"#,
        )?;

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::Openai);
        assert_eq!(config.provider_api_key()?, "openai-table-key");
        assert_eq!(
            config.provider_base_url(),
            "https://openai-compatible.example/api/coding/paas/v4"
        );
        assert_eq!(config.default_model(), "glm-5");
        Ok(())
    }

    // Regression for issue #1714: `codesmith --provider openai --model
    // MiniMax-M2.7` forwards the choice via CODESMITH_MODEL (never
    // OPENAI_MODEL) and uses the DEFAULT base_url. The explicit custom model
    // must pass through verbatim instead of silently becoming a
    // DeepSeek/provider default.
    #[test]
    fn deepseek_model_env_passes_custom_model_through_for_non_deepseek_providers() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-1714-passthrough-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;

        // (a) provider=openai + model="MiniMax-M2.7" via env, NO OPENAI_MODEL,
        // DEFAULT base_url.
        {
            let _guard = EnvGuard::new(&temp_root);
            // Safety: test-only environment mutation guarded by a global mutex.
            unsafe {
                env::set_var("CODESMITH_PROVIDER", "openai");
                env::set_var("OPENAI_API_KEY", "openai-env-key");
                env::set_var("CODESMITH_MODEL", "MiniMax-M2.7");
            }

            let config = Config::load(None, None)?;
            assert_eq!(config.api_provider(), ApiProvider::Openai);
            assert_eq!(config.provider_base_url(), DEFAULT_OPENAI_BASE_URL);
            assert_eq!(config.default_model(), "MiniMax-M2.7");
        }

        // (b) a non-passthrough provider (novita) with an unknown custom model
        // and the DEFAULT base_url must also be preserved verbatim — never
        // rewritten to DEFAULT_NOVITA_MODEL.
        {
            let _guard = EnvGuard::new(&temp_root);
            // Safety: test-only environment mutation guarded by a global mutex.
            unsafe {
                env::set_var("CODESMITH_PROVIDER", "novita");
                env::set_var("NOVITA_API_KEY", "novita-env-key");
                env::set_var("CODESMITH_MODEL", "MiniMax-M2.7");
            }

            let config = Config::load(None, None)?;
            assert_eq!(config.api_provider(), ApiProvider::Novita);
            assert_eq!(config.provider_base_url(), DEFAULT_NOVITA_BASE_URL);
            assert_ne!(config.default_model(), DEFAULT_NOVITA_MODEL);
            assert_eq!(config.default_model(), "MiniMax-M2.7");
        }

        Ok(())
    }

    #[test]
    fn set_explicit_model_override_targets_provider_slot() {
        // DeepSeek: the legacy root slot (a DeepSeek-only slot).
        let mut deepseek = Config::default();
        deepseek.set_explicit_model_override("deepseek-v4-flash".to_string());
        assert_eq!(
            deepseek.default_text_model.as_deref(),
            Some("deepseek-v4-flash")
        );

        // Non-DeepSeek: the provider-scoped slot so verbatim passthrough
        // honors it (issue #1714) — the root slot stays untouched.
        let mut openai = Config {
            provider: Some("openai".to_string()),
            ..Config::default()
        };
        openai.set_explicit_model_override("glm-4.6".to_string());
        assert_eq!(openai.default_text_model, None);
        assert_eq!(
            openai
                .providers
                .as_ref()
                .and_then(|providers| providers.openai.model.as_deref()),
            Some("glm-4.6")
        );
        assert_eq!(openai.default_model(), "glm-4.6");
    }

    /// Found in the review: with `custom_provider = "acme"` the override
    /// was folded into the fallback table's slot, and `default_model()`
    /// reads the entry first — `--model glm-4.6` was accepted and dropped.
    #[test]
    fn set_explicit_model_override_targets_the_custom_entry() {
        let mut config = Config {
            custom_provider: Some("acme".to_string()),
            providers: Some(ProvidersConfig {
                custom: vec![CustomProviderConfig {
                    id: "acme".to_string(),
                    model: Some("glm-5".to_string()),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        config.set_explicit_model_override("glm-4.6".to_string());
        assert_eq!(
            config
                .custom_provider_entry()
                .and_then(|entry| entry.model.as_deref()),
            Some("glm-4.6")
        );
        assert_eq!(config.default_model(), "glm-4.6");
        assert_eq!(
            config.default_text_model, None,
            "the root slot is untouched"
        );
    }

    #[test]
    fn openai_env_overrides_provider_base_url_and_model() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-openai-env-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("CODESMITH_PROVIDER", "openai");
            env::set_var("OPENAI_API_KEY", "openai-env-key");
            env::set_var("OPENAI_BASE_URL", "https://openai-compatible.example/v4");
            env::set_var("OPENAI_MODEL", "glm-5");
        }

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::Openai);
        assert_eq!(config.provider_api_key()?, "openai-env-key");
        assert_eq!(
            config.provider_base_url(),
            "https://openai-compatible.example/v4"
        );
        assert_eq!(config.default_model(), "glm-5");
        Ok(())
    }

    // A custom OpenAI-compatible gateway (OPENAI_BASE_URL pointing at a
    // third-party endpoint) has no notion of the provider default model and
    // answers unknown ids with an opaque upstream 403 (model_access_denied).
    // Config load must fail fast instead — unless an explicit model is set.
    #[test]
    fn openai_custom_base_url_without_model_fails_fast() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-openai-custom-base-url-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;

        // (a) custom gateway, no model anywhere → the dedicated check fails
        // with an error naming the fixes.
        {
            let _guard = EnvGuard::new(&temp_root);
            // Safety: test-only environment mutation guarded by a global mutex.
            unsafe {
                env::set_var("CODESMITH_PROVIDER", "openai");
                env::set_var("OPENAI_API_KEY", "openai-env-key");
                env::set_var("OPENAI_BASE_URL", "https://open.bigmodel.cn/api/v1");
            }

            let config = Config::load(None, None)?;
            let err = config
                .require_explicit_model_on_custom_gateway(None)
                .expect_err("custom base_url without an explicit model must fail");
            assert!(
                err.to_string().contains("requires an explicit model"),
                "unexpected error: {err}"
            );
            assert!(
                err.to_string().contains("OPENAI_MODEL"),
                "error must point at OPENAI_MODEL: {err}"
            );
        }

        // (b) official endpoint, no model → the check passes and the provider
        // default applies.
        {
            let _guard = EnvGuard::new(&temp_root);
            // Safety: test-only environment mutation guarded by a global mutex.
            unsafe {
                env::set_var("CODESMITH_PROVIDER", "openai");
                env::set_var("OPENAI_API_KEY", "openai-env-key");
            }

            let config = Config::load(None, None)?;
            config.require_explicit_model_on_custom_gateway(None)?;
            assert_eq!(config.provider_base_url(), DEFAULT_OPENAI_BASE_URL);
            assert_eq!(config.default_model(), DEFAULT_OPENAI_MODEL);
            Ok(())
        }
    }

    #[test]
    fn openai_custom_base_url_with_explicit_model_loads() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-openai-custom-base-url-model-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;

        // (a) CODESMITH_MODEL is how the facade forwards the top-level
        // `--model`; apply_env_overrides folds it into the provider slot, so
        // the check passes with no exec-level model.
        {
            let _guard = EnvGuard::new(&temp_root);
            // Safety: test-only environment mutation guarded by a global mutex.
            unsafe {
                env::set_var("CODESMITH_PROVIDER", "openai");
                env::set_var("OPENAI_API_KEY", "openai-env-key");
                env::set_var("OPENAI_BASE_URL", "https://open.bigmodel.cn/api/v1");
                env::set_var("CODESMITH_MODEL", "glm-4.6");
            }

            let config = Config::load(None, None)?;
            config.require_explicit_model_on_custom_gateway(None)?;
            assert_eq!(config.api_provider(), ApiProvider::Openai);
            assert_eq!(config.default_model(), "glm-4.6");
        }

        // (b) `exec --model` reaches this binary as a passthrough arg, so it
        // is passed to the check directly rather than through the env.
        {
            let _guard = EnvGuard::new(&temp_root);
            // Safety: test-only environment mutation guarded by a global mutex.
            unsafe {
                env::set_var("CODESMITH_PROVIDER", "openai");
                env::set_var("OPENAI_API_KEY", "openai-env-key");
                env::set_var("OPENAI_BASE_URL", "https://open.bigmodel.cn/api/v1");
            }

            let config = Config::load(None, None)?;
            config.require_explicit_model_on_custom_gateway(Some("glm-5.2"))?;
        }

        Ok(())
    }

    #[test]
    fn openai_env_accepts_facade_base_url_forwarding() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-openai-forwarded-base-url-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("CODESMITH_PROVIDER", "openai");
            env::set_var("OPENAI_API_KEY", "forwarded-openai-key");
            env::set_var("CODESMITH_BASE_URL", "https://forwarded-openai.example/v4");
            env::set_var("CODESMITH_MODEL", "glm-5");
        }

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::Openai);
        assert_eq!(config.provider_api_key()?, "forwarded-openai-key");
        assert_eq!(
            config.provider_base_url(),
            "https://forwarded-openai.example/v4"
        );
        assert_eq!(config.default_model(), "glm-5");
        Ok(())
    }

    #[test]
    fn openrouter_provider_uses_canonical_defaults() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-or-defaults-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config = Config {
            provider: Some("openrouter".to_string()),
            ..Default::default()
        };
        config.validate()?;
        assert_eq!(config.api_provider(), ApiProvider::Openrouter);
        assert_eq!(config.default_model(), DEFAULT_OPENROUTER_MODEL);
        assert_eq!(config.provider_base_url(), DEFAULT_OPENROUTER_BASE_URL);
        Ok(())
    }

    #[test]
    fn novita_provider_uses_canonical_defaults() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-novita-defaults-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config = Config {
            provider: Some("novita".to_string()),
            ..Default::default()
        };
        config.validate()?;
        assert_eq!(config.api_provider(), ApiProvider::Novita);
        assert_eq!(config.default_model(), DEFAULT_NOVITA_MODEL);
        assert_eq!(config.provider_base_url(), DEFAULT_NOVITA_BASE_URL);
        Ok(())
    }

    #[test]
    fn fireworks_provider_uses_canonical_defaults() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-fireworks-defaults-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config = Config {
            provider: Some("fireworks".to_string()),
            ..Default::default()
        };
        config.validate()?;
        assert_eq!(config.api_provider(), ApiProvider::Fireworks);
        assert_eq!(config.default_model(), DEFAULT_FIREWORKS_MODEL);
        assert_eq!(config.provider_base_url(), DEFAULT_FIREWORKS_BASE_URL);
        Ok(())
    }

    #[test]
    fn sglang_provider_works_without_api_key() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-sglang-defaults-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config = Config {
            provider: Some("sglang".to_string()),
            ..Default::default()
        };
        config.validate()?;
        assert_eq!(config.api_provider(), ApiProvider::Sglang);
        assert_eq!(config.default_model(), DEFAULT_SGLANG_MODEL);
        assert_eq!(config.provider_base_url(), DEFAULT_SGLANG_BASE_URL);
        assert_eq!(config.provider_api_key()?, "");
        assert!(has_api_key_for(&config, ApiProvider::Sglang));
        Ok(())
    }

    #[test]
    fn ollama_provider_uses_local_defaults_without_api_key() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-ollama-defaults-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config = Config {
            provider: Some("ollama".to_string()),
            ..Default::default()
        };
        config.validate()?;
        assert_eq!(config.api_provider(), ApiProvider::Ollama);
        assert_eq!(config.default_model(), DEFAULT_OLLAMA_MODEL);
        assert_eq!(config.provider_base_url(), DEFAULT_OLLAMA_BASE_URL);
        assert_eq!(config.provider_api_key()?, "");
        assert!(has_api_key_for(&config, ApiProvider::Ollama));
        Ok(())
    }

    #[test]
    fn ollama_model_is_passed_through_verbatim() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-ollama-model-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config_path = temp_root.join(".codesmith").join("config.toml");
        ensure_parent_dir(&config_path)?;
        fs::write(
            &config_path,
            r#"provider = "ollama"

[providers.ollama]
base_url = "http://127.0.0.1:11434/v1"
model = "qwen2.5-coder:7b"
"#,
        )?;

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::Ollama);
        assert_eq!(config.default_model(), "qwen2.5-coder:7b");
        assert_eq!(config.provider_base_url(), "http://127.0.0.1:11434/v1");
        Ok(())
    }

    #[test]
    fn provider_base_url_env_scopes_to_self_hosted_providers() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-self-hosted-base-url-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("CODESMITH_PROVIDER", "ollama");
            env::set_var("CODESMITH_BASE_URL", "http://ollama.remote:11434/v1");
        }
        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::Ollama);
        assert_eq!(config.provider_base_url(), "http://ollama.remote:11434/v1");

        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("CODESMITH_PROVIDER", "vllm");
            env::set_var("CODESMITH_BASE_URL", "http://vllm.remote:8000/v1");
        }
        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::Vllm);
        assert_eq!(config.provider_base_url(), "http://vllm.remote:8000/v1");
        Ok(())
    }

    /// Found in the review: `VLLM_MODEL` wrote the legacy root slot, which
    /// `default_model()` reads only when the provider's own slot is empty
    /// — with `[providers.vllm] model` set the var had no effect.
    #[test]
    fn provider_model_env_reaches_the_provider_slot() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-provider-model-env-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("VLLM_MODEL", "env-model");
            env::set_var("NVIDIA_NIM_MODEL", "nim-env-model");
        }
        let mut config = Config {
            providers: Some(ProvidersConfig {
                vllm: ProviderConfig {
                    model: Some("file-model".to_string()),
                    ..Default::default()
                },
                nvidia_nim: ProviderConfig {
                    model: Some("nim-file-model".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };

        config.provider = Some("vllm".to_string());
        apply_env_overrides(&mut config).expect("env overrides apply");
        assert_eq!(config.default_model(), "env-model");

        config.provider = Some("nvidia-nim".to_string());
        config.providers.as_mut().unwrap().vllm.model = None;
        apply_env_overrides(&mut config).expect("env overrides apply");
        assert_eq!(config.default_model(), "nim-env-model");
        Ok(())
    }

    #[test]
    fn vllm_env_resolves_reported_lan_http_endpoint_and_model() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-vllm-lan-http-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("CODESMITH_PROVIDER", "vllm");
            env::set_var("VLLM_BASE_URL", "http://192.168.0.110:8000/v1");
            env::set_var("CODESMITH_MODEL", "deepseek-v4-flash");
        }

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::Vllm);
        assert_eq!(config.provider_base_url(), "http://192.168.0.110:8000/v1");
        assert_eq!(config.default_model(), "deepseek-v4-flash");
        Ok(())
    }

    #[test]
    fn ollama_env_overrides_base_url_and_model() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-ollama-env-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("CODESMITH_PROVIDER", "ollama-local");
            env::set_var("OLLAMA_BASE_URL", "http://ollama.example/v1");
            env::set_var("OLLAMA_MODEL", "deepseek-coder-v2:16b");
        }

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::Ollama);
        assert_eq!(config.provider_base_url(), "http://ollama.example/v1");
        assert_eq!(config.default_model(), "deepseek-coder-v2:16b");
        Ok(())
    }

    #[test]
    fn openrouter_env_api_key_resolves_via_provider_api_key() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-or-env-key-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("CODESMITH_PROVIDER", "openrouter");
            env::set_var("OPENROUTER_API_KEY", "or-env-key");
        }

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::Openrouter);
        assert_eq!(config.provider_api_key()?, "or-env-key");
        Ok(())
    }

    #[test]
    fn novita_env_api_key_resolves_via_provider_api_key() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-novita-env-key-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("CODESMITH_PROVIDER", "novita");
            env::set_var("NOVITA_API_KEY", "novita-env-key");
        }

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::Novita);
        assert_eq!(config.provider_api_key()?, "novita-env-key");
        Ok(())
    }

    #[test]
    fn siliconflow_env_overrides_key_base_url_and_model() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-siliconflow-env-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("CODESMITH_PROVIDER", "siliconflow");
            env::set_var("SILICONFLOW_API_KEY", "sf-env-key");
            env::set_var("SILICONFLOW_BASE_URL", "https://sf-mirror.example/v1");
            env::set_var("SILICONFLOW_MODEL", "deepseek-v4-flash");
        }

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::Siliconflow);
        assert_eq!(config.provider_api_key()?, "sf-env-key");
        assert_eq!(config.provider_base_url(), "https://sf-mirror.example/v1");
        assert_eq!(config.default_model(), "deepseek-v4-flash");
        Ok(())
    }

    #[test]
    fn siliconflow_cn_base_url_env_normalizes_model_aliases() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-siliconflow-cn-env-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("CODESMITH_PROVIDER", "siliconflow");
            env::set_var("SILICONFLOW_API_KEY", "sf-env-key");
            env::set_var("SILICONFLOW_BASE_URL", "https://api.siliconflow.cn/v1");
            env::set_var("SILICONFLOW_MODEL", "deepseek-reasoner");
        }

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::Siliconflow);
        assert_eq!(config.provider_api_key()?, "sf-env-key");
        assert_eq!(config.provider_base_url(), "https://api.siliconflow.cn/v1");
        assert_eq!(config.default_model(), DEFAULT_SILICONFLOW_MODEL);
        Ok(())
    }

    #[test]
    fn openrouter_base_url_env_overrides_default() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-or-base-url-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("CODESMITH_PROVIDER", "openrouter");
            env::set_var("OPENROUTER_BASE_URL", "https://or-mirror.example/v1");
        }

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::Openrouter);
        assert_eq!(config.provider_base_url(), "https://or-mirror.example/v1");
        Ok(())
    }

    #[test]
    fn openrouter_reads_provider_table_from_config_file() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-or-table-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config_path = temp_root.join(".codesmith").join("config.toml");
        ensure_parent_dir(&config_path)?;
        fs::write(
            &config_path,
            r#"provider = "openrouter"

[providers.openrouter]
api_key = "or-table-key"
base_url = "https://or-table.example/v1"
"#,
        )?;

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::Openrouter);
        assert_eq!(config.provider_api_key()?, "or-table-key");
        assert_eq!(config.provider_base_url(), "https://or-table.example/v1");
        Ok(())
    }

    /// A `<PROVIDER>_BASE_URL` left in the shell is a fallback after the
    /// config file, like the API key.
    #[test]
    fn provider_base_url_env_falls_back_after_the_config_file() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-env-after-file-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);
        let config_path = temp_root.join(".codesmith").join("config.toml");
        ensure_parent_dir(&config_path)?;
        let load = |file: &str| -> Result<String> {
            fs::write(&config_path, file)?;
            Ok(Config::load(None, None)?.provider_base_url())
        };

        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("CODESMITH_PROVIDER", "openrouter");
            env::set_var("OPENROUTER_BASE_URL", "https://stale.example/v1");
        }

        // The file names an address: the exported one does not replace it.
        assert_eq!(
            load("[providers.openrouter]\nbase_url = \"https://or-file.example/v1\"\n")?,
            "https://or-file.example/v1"
        );
        // The file names none: the exported one fills the slot.
        assert_eq!(
            load("[providers.openrouter]\n")?,
            "https://stale.example/v1"
        );

        // The legacy root `base_url` counts as the file's address for NIM.
        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("CODESMITH_PROVIDER", "nvidia-nim");
            env::set_var("NVIDIA_NIM_BASE_URL", "https://stale-nim.example/v1");
        }
        assert_eq!(
            load("base_url = \"https://integrate.api.nvidia.com/v1\"\n")?,
            "https://integrate.api.nvidia.com/v1"
        );

        // `CODESMITH_BASE_URL` is the launcher's `--base-url` handoff: CLI
        // level, still ahead of the file.
        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("CODESMITH_BASE_URL", "https://handoff.example/v1");
        }
        assert_eq!(
            load("[providers.nvidia_nim]\nbase_url = \"https://nim-file.example/v1\"\n")?,
            "https://handoff.example/v1"
        );
        Ok(())
    }

    #[test]
    fn siliconflow_reads_provider_table_from_config_file() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-siliconflow-table-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config_path = temp_root.join(".codesmith").join("config.toml");
        ensure_parent_dir(&config_path)?;
        fs::write(
            &config_path,
            r#"provider = "siliconflow"

[providers.siliconflow]
api_key = "sf-table-key"
model = "deepseek-v4-flash"
"#,
        )?;

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::Siliconflow);
        assert_eq!(config.provider_api_key()?, "sf-table-key");
        assert_eq!(config.provider_base_url(), DEFAULT_SILICONFLOW_BASE_URL);
        assert_eq!(config.default_model(), DEFAULT_SILICONFLOW_FLASH_MODEL);
        Ok(())
    }

    #[test]
    fn openrouter_custom_base_url_preserves_provider_model() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-or-custom-model-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config_path = temp_root.join(".codesmith").join("config.toml");
        ensure_parent_dir(&config_path)?;
        fs::write(
            &config_path,
            r#"provider = "openrouter"

[providers.openrouter]
api_key = "or-table-key"
base_url = "https://gateway.example.com/v1"
model = "DeepSeek-V4-Pro"
"#,
        )?;

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::Openrouter);
        assert_eq!(config.provider_api_key()?, "or-table-key");
        assert_eq!(config.provider_base_url(), "https://gateway.example.com/v1");
        assert_eq!(config.default_model(), "DeepSeek-V4-Pro");
        Ok(())
    }

    #[test]
    fn novita_reads_provider_table_from_config_file() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-novita-table-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config_path = temp_root.join(".codesmith").join("config.toml");
        ensure_parent_dir(&config_path)?;
        fs::write(
            &config_path,
            r#"provider = "novita"

[providers.novita]
api_key = "novita-table-key"
"#,
        )?;

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::Novita);
        assert_eq!(config.provider_api_key()?, "novita-table-key");
        assert_eq!(config.provider_base_url(), DEFAULT_NOVITA_BASE_URL);
        Ok(())
    }

    #[test]
    fn moonshot_kimi_oauth_reads_fresh_cli_credential() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-kimi-oauth-key-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let kimi_share_dir = temp_root.join(".kimi");
        let credential_dir = kimi_share_dir.join("credentials");
        fs::create_dir_all(&credential_dir)?;
        unsafe { env::set_var("KIMI_SHARE_DIR", &kimi_share_dir) };

        let expires_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
            + 3600.0;
        let credential = json!({
            "access_token": "fresh-oauth-token",
            "refresh_token": "refresh-token",
            "expires_at": expires_at,
            "scope": "openid profile email",
            "token_type": "Bearer",
        });
        fs::write(
            credential_dir.join(KIMI_CODE_CREDENTIAL_FILE),
            serde_json::to_string(&credential)?,
        )?;

        let config_path = temp_root.join(".codesmith").join("config.toml");
        ensure_parent_dir(&config_path)?;
        fs::write(
            &config_path,
            r#"provider = "moonshot"

[providers.moonshot]
auth_mode = "kimi_oauth"
api_key = "stale-api-key"
"#,
        )?;

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::Moonshot);
        assert_eq!(config.provider_base_url(), DEFAULT_KIMI_CODE_BASE_URL);
        assert_eq!(config.default_model(), DEFAULT_KIMI_CODE_MODEL);
        assert_eq!(config.provider_api_key()?, "fresh-oauth-token");
        assert!(has_api_key_for(&config, ApiProvider::Moonshot));
        Ok(())
    }

    #[test]
    fn moonshot_kimi_code_api_key_uses_coding_model() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-kimi-code-key-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config_path = temp_root.join(".codesmith").join("config.toml");
        ensure_parent_dir(&config_path)?;
        fs::write(
            &config_path,
            r#"provider = "moonshot"

[providers.moonshot]
api_key = "kimi-code-key"
base_url = "https://api.kimi.com/coding/v1"
"#,
        )?;

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::Moonshot);
        assert_eq!(config.provider_base_url(), DEFAULT_KIMI_CODE_BASE_URL);
        assert_eq!(config.default_model(), DEFAULT_KIMI_CODE_MODEL);
        assert_eq!(config.provider_api_key()?, "kimi-code-key");
        assert!(has_api_key_for(&config, ApiProvider::Moonshot));
        Ok(())
    }

    /// Env-var-only path: `CODESMITH_BASE_URL=https://api.kimi.com/coding/v1`
    /// combined with `CODESMITH_PROVIDER=moonshot` must trigger Kimi Code
    /// model selection even when the TOML has no `base_url`.
    #[test]
    fn moonshot_kimi_code_env_base_url_selects_coding_model() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-kimi-code-env-url-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config_path = temp_root.join(".codesmith").join("config.toml");
        ensure_parent_dir(&config_path)?;
        fs::write(
            &config_path,
            r#"[providers.moonshot]
api_key = "kimi-code-env-key"
"#,
        )?;
        // Safety: test-only env mutation guarded by lock_test_env().
        unsafe {
            env::set_var("CODESMITH_PROVIDER", "moonshot");
            env::set_var("CODESMITH_BASE_URL", "https://api.kimi.com/coding/v1");
        }

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::Moonshot);
        assert_eq!(config.provider_base_url(), DEFAULT_KIMI_CODE_BASE_URL);
        assert_eq!(config.default_model(), DEFAULT_KIMI_CODE_MODEL);
        assert_eq!(config.provider_api_key()?, "kimi-code-env-key");
        assert!(has_api_key_for(&config, ApiProvider::Moonshot));
        Ok(())
    }

    /// Regression for issue #2160: a stale root `default_text_model` carried
    /// over from a DeepSeek setup must not steer the Kimi Code endpoint to
    /// `deepseek-v4-pro`. The user-facing trigger here is the
    /// `CODESMITH_PROVIDER` env var produced by the `codesmith
    /// --provider moonshot` dispatcher.
    #[test]
    fn moonshot_kimi_code_model_overrides_root_deepseek_default() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-kimi-code-root-model-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config_path = temp_root.join(".codesmith").join("config.toml");
        ensure_parent_dir(&config_path)?;
        fs::write(
            &config_path,
            r#"provider = "deepseek"
default_text_model = "deepseek-v4-pro"

[providers.moonshot]
api_key = "kimi-code-key"
base_url = "https://api.kimi.com/coding/v1"
"#,
        )?;
        // Safety: test-only env mutation guarded by lock_test_env().
        unsafe { env::set_var("CODESMITH_PROVIDER", "moonshot") };

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::Moonshot);
        assert_eq!(config.provider_base_url(), DEFAULT_KIMI_CODE_BASE_URL);
        assert_eq!(config.default_model(), DEFAULT_KIMI_CODE_MODEL);
        Ok(())
    }

    /// Same regression as above, but driven by the public `CODESMITH_PROVIDER`
    /// env var. Documents the recommended user-facing setup path: never
    /// `DEEPSEEK_PROVIDER=moonshot`, always `CODESMITH_PROVIDER=moonshot`
    /// (or `codesmith --provider moonshot`, which also resolves through
    /// this code path internally).
    #[test]
    fn moonshot_kimi_code_model_resolves_via_codesmith_provider_env() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-kimi-code-cw-env-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config_path = temp_root.join(".codesmith").join("config.toml");
        ensure_parent_dir(&config_path)?;
        fs::write(
            &config_path,
            r#"provider = "deepseek"
default_text_model = "deepseek-v4-pro"

[providers.moonshot]
api_key = "kimi-code-key"
base_url = "https://api.kimi.com/coding/v1"
"#,
        )?;
        // Safety: test-only env mutation guarded by lock_test_env().
        unsafe { env::set_var("CODESMITH_PROVIDER", "moonshot") };

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::Moonshot);
        assert_eq!(config.provider_base_url(), DEFAULT_KIMI_CODE_BASE_URL);
        assert_eq!(config.default_model(), DEFAULT_KIMI_CODE_MODEL);
        Ok(())
    }

    /// Moonshot Platform path: when [providers.moonshot] is empty (or
    /// missing) and no Kimi Code endpoint is configured, the resolver
    /// defaults to the Moonshot Platform base URL and the `kimi-k2.6`
    /// model. This is the "I have a Moonshot Platform API key, not a
    /// Kimi Code plan key" path.
    #[test]
    fn moonshot_platform_defaults_to_kimi_k26() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-moonshot-platform-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config_path = temp_root.join(".codesmith").join("config.toml");
        ensure_parent_dir(&config_path)?;
        fs::write(
            &config_path,
            r#"provider = "moonshot"

[providers.moonshot]
api_key = "moonshot-platform-key"
"#,
        )?;

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::Moonshot);
        assert_eq!(config.provider_base_url(), DEFAULT_MOONSHOT_BASE_URL);
        assert_eq!(config.default_model(), DEFAULT_MOONSHOT_MODEL);
        assert_eq!(config.provider_api_key()?, "moonshot-platform-key");
        Ok(())
    }

    #[test]
    fn has_api_key_for_detects_env_and_config_per_provider() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-has-key-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let mut config = Config::default();
        assert!(!has_api_key_for(&config, ApiProvider::Openai));
        assert!(!has_api_key_for(&config, ApiProvider::WanjieArk));
        assert!(!has_api_key_for(&config, ApiProvider::Openrouter));
        assert!(!has_api_key_for(&config, ApiProvider::XiaomiMimo));
        assert!(!has_api_key_for(&config, ApiProvider::Siliconflow));
        assert!(
            has_api_key_for(&config, ApiProvider::Sglang),
            "SGLang is self-hosted and does not require a key by default"
        );
        assert!(
            has_api_key_for(&config, ApiProvider::Vllm),
            "vLLM is self-hosted and does not require a key by default"
        );

        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("OPENROUTER_API_KEY", "or-env");
            env::set_var("OPENAI_API_KEY", "openai-env");
            env::set_var("WANJIE_API_KEY", "wanjie-env");
            env::set_var("MIMO_API_KEY", "mimo-env");
            env::set_var("SILICONFLOW_API_KEY", "sf-env");
        }
        assert!(has_api_key_for(&config, ApiProvider::Openai));
        assert!(has_api_key_for(&config, ApiProvider::WanjieArk));
        assert!(has_api_key_for(&config, ApiProvider::Openrouter));
        assert!(has_api_key_for(&config, ApiProvider::XiaomiMimo));
        assert!(has_api_key_for(&config, ApiProvider::Siliconflow));
        assert!(!has_api_key_for(&config, ApiProvider::Novita));

        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::remove_var("OPENROUTER_API_KEY");
            env::remove_var("OPENAI_API_KEY");
            env::remove_var("WANJIE_API_KEY");
            env::remove_var("MIMO_API_KEY");
            env::remove_var("SILICONFLOW_API_KEY");
        }
        let mut providers = ProvidersConfig::default();
        providers.openai.api_key = Some("file-openai".to_string());
        providers.wanjie_ark.api_key = Some("file-wanjie".to_string());
        providers.xiaomi_mimo.api_key = Some("file-mimo".to_string());
        providers.novita.api_key = Some("file-novita".to_string());
        providers.siliconflow.api_key = Some("file-siliconflow".to_string());
        config.providers = Some(providers);
        assert!(has_api_key_for(&config, ApiProvider::Openai));
        assert!(has_api_key_for(&config, ApiProvider::WanjieArk));
        assert!(has_api_key_for(&config, ApiProvider::XiaomiMimo));
        assert!(has_api_key_for(&config, ApiProvider::Novita));
        assert!(has_api_key_for(&config, ApiProvider::Siliconflow));
        assert!(!has_api_key_for(&config, ApiProvider::Openrouter));

        // Found in the review: a documented alias read as "no key" here.
        // Safety: test-only environment mutation guarded by a global mutex.
        unsafe {
            env::set_var("ARK_API_KEY", "ark-alias");
            env::set_var("CODESMITH_API_KEY", "app-key");
        }
        assert!(
            has_api_key_for(&config, ApiProvider::Volcengine),
            "ARK_API_KEY is a documented volcengine key"
        );
        assert!(
            has_api_key_for(&config, ApiProvider::NvidiaNim),
            "CODESMITH_API_KEY is an app-wide fallback for nvidia-nim"
        );
        unsafe {
            env::remove_var("ARK_API_KEY");
            env::remove_var("CODESMITH_API_KEY");
        }
        // The selected custom entry's own key is the active route's key —
        // and nobody else's.
        let mut custom = Config {
            custom_provider: Some("acme".to_string()),
            ..Default::default()
        };
        assert!(!has_api_key_for(&custom, custom.api_provider()));
        custom.providers = Some(ProvidersConfig {
            custom: vec![CustomProviderConfig {
                id: "acme".to_string(),
                api_key: Some("sk-acme".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        });
        assert!(has_api_key_for(&custom, custom.api_provider()));
        assert!(!has_api_key_for(&custom, ApiProvider::Novita));
        Ok(())
    }

    #[test]
    fn has_api_key_for_deepseek_falls_back_to_legacy_deepseek_cn_table() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-has-key-cn-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let mut providers = ProvidersConfig::default();
        providers.deepseek_cn.api_key = Some("cn-file-key".to_string());
        let config = Config {
            providers: Some(providers),
            ..Config::default()
        };

        // §B3 slice 52 — `DeepseekCN` folded onto `Deepseek`; the active
        // provider is `Deepseek`, and the legacy `[providers.deepseek_cn]`
        // table is surfaced via the read-side fallback in `has_api_key_for`.
        assert!(has_api_key_for(&config, ApiProvider::Deepseek));
        // …and the resolver returns the key the probe reports (found in the
        // review: it did not).
        assert_eq!(config.provider_api_key()?, "cn-file-key");
        Ok(())
    }

    #[test]
    fn has_api_key_for_uses_root_config_key_for_deepseek_variants() -> Result<()> {
        // The environment is consulted first; `CODESMITH_API_KEY` is a
        // DeepSeek key source EnvGuard does not cover.
        let _lock = lock_test_env();
        let tmp = tempfile::tempdir()?;
        let _guard = EnvGuard::new(tmp.path());
        let _knobs = KnobGuard::new(&["CODESMITH_API_KEY"]);
        // Control: with no root key and no key in the environment.
        assert!(
            !has_api_key_for(&Config::default(), ApiProvider::Deepseek),
            "no key anywhere must read as no key"
        );

        let config = Config {
            api_key: Some("root-config-key".to_string()),
            ..Config::default()
        };

        assert!(has_api_key_for(&config, ApiProvider::Deepseek));
        Ok(())
    }

    #[test]
    fn nvidia_nim_reads_facade_provider_table() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-nim-provider-table-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config_path = temp_root.join(".codesmith").join("config.toml");
        ensure_parent_dir(&config_path)?;
        fs::write(
            &config_path,
            r#"provider = "nvidia-nim"
default_text_model = "deepseek-v4-flash"

[providers.nvidia_nim]
api_key = "nim-table-key"
base_url = "https://nim-table.example/v1"
model = "deepseek-v4-pro"
"#,
        )?;

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::NvidiaNim);
        assert_eq!(config.provider_api_key()?, "nim-table-key");
        assert_eq!(config.provider_base_url(), "https://nim-table.example/v1");
        // Custom base URL preserves the user-specified model name; normalisation
        // is skipped because the gateway expects the model name as-provided.
        assert_eq!(config.default_model(), "deepseek-v4-pro");
        Ok(())
    }

    #[test]
    fn nvidia_nim_provider_table_key_overrides_root_deepseek_key() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-nim-root-key-precedence-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        let config_path = temp_root.join(".codesmith").join("config.toml");
        ensure_parent_dir(&config_path)?;
        fs::write(
            &config_path,
            r#"api_key = "codesmith-root-key"
provider = "nvidia-nim"

[providers.nvidia_nim]
api_key = "nim-table-key"
base_url = "https://integrate.api.nvidia.com/v1"
model = "deepseek-ai/deepseek-v4-pro"
"#,
        )?;

        let config = Config::load(None, None)?;
        assert_eq!(config.api_provider(), ApiProvider::NvidiaNim);
        assert_eq!(config.provider_api_key()?, "nim-table-key");
        Ok(())
    }

    // ========================================================================
    // Provider Capability Matrix tests
    // ========================================================================

    #[test]
    fn provider_capability_deepseek_v4_pro_has_1m_window_and_thinking() {
        let cap = provider_capability(ApiProvider::Deepseek, "deepseek-v4-pro");
        assert_eq!(
            cap.context_window,
            crate::models::DEEPSEEK_V4_CONTEXT_WINDOW_TOKENS
        );
        assert_eq!(cap.max_output, 384_000);
        assert!(cap.thinking_supported);
        assert!(cap.cache_telemetry_supported);
        assert_eq!(
            cap.request_payload_mode,
            RequestPayloadMode::ChatCompletions
        );
    }

    #[test]
    fn provider_capability_deepseek_v4_flash_has_1m_window_and_thinking() {
        let cap = provider_capability(ApiProvider::Deepseek, "deepseek-v4-flash");
        assert_eq!(
            cap.context_window,
            crate::models::DEEPSEEK_V4_CONTEXT_WINDOW_TOKENS
        );
        assert_eq!(cap.max_output, 384_000);
        assert!(cap.thinking_supported);
        assert!(cap.cache_telemetry_supported);
    }

    #[test]
    fn provider_capability_deepseek_chat_alias_has_v4_flash_caps_and_metadata() {
        let cap = provider_capability(ApiProvider::Deepseek, "deepseek-chat");
        assert_eq!(
            cap.context_window,
            crate::models::DEEPSEEK_V4_CONTEXT_WINDOW_TOKENS
        );
        assert_eq!(cap.max_output, 384_000);
        assert!(cap.thinking_supported);
        assert!(cap.cache_telemetry_supported);

        let deprecation = cap
            .alias_deprecation
            .as_ref()
            .expect("alias deprecation metadata");
        assert_eq!(deprecation.alias, "deepseek-chat");
        assert_eq!(deprecation.replacement, "deepseek-v4-flash");
        assert_eq!(deprecation.retirement_date, "2026-07-24");
        assert_eq!(deprecation.retirement_utc, "2026-07-24T15:59:00Z");
    }

    #[test]
    fn provider_capability_deepseek_reasoner_alias_has_v4_flash_caps_and_metadata() {
        let cap = provider_capability(ApiProvider::Deepseek, "deepseek-reasoner");
        assert_eq!(
            cap.context_window,
            crate::models::DEEPSEEK_V4_CONTEXT_WINDOW_TOKENS
        );
        assert_eq!(cap.max_output, 384_000);
        assert!(cap.thinking_supported);
        assert!(cap.cache_telemetry_supported);

        let deprecation = cap
            .alias_deprecation
            .as_ref()
            .expect("alias deprecation metadata");
        assert_eq!(deprecation.alias, "deepseek-reasoner");
        assert_eq!(deprecation.replacement, "deepseek-v4-flash");
    }

    #[test]
    fn provider_capability_deepseek_v4_flash_has_no_alias_deprecation() {
        let cap = provider_capability(ApiProvider::Deepseek, "deepseek-v4-flash");
        assert!(cap.alias_deprecation.is_none());
    }

    #[test]
    fn provider_capability_nvidia_nim_v4_pro_maps_correctly() {
        let cap = provider_capability(ApiProvider::NvidiaNim, DEFAULT_NVIDIA_NIM_MODEL);
        assert_eq!(
            cap.context_window,
            crate::models::DEEPSEEK_V4_CONTEXT_WINDOW_TOKENS
        );
        assert_eq!(cap.max_output, 384_000);
        assert!(cap.thinking_supported);
        assert!(cap.cache_telemetry_supported);
        assert_eq!(
            cap.request_payload_mode,
            RequestPayloadMode::ChatCompletions
        );
    }

    #[test]
    fn provider_capability_nvidia_nim_v4_flash_maps_correctly() {
        let cap = provider_capability(ApiProvider::NvidiaNim, DEFAULT_NVIDIA_NIM_FLASH_MODEL);
        assert_eq!(
            cap.context_window,
            crate::models::DEEPSEEK_V4_CONTEXT_WINDOW_TOKENS
        );
        assert_eq!(cap.max_output, 384_000);
        assert!(cap.thinking_supported);
        assert!(cap.cache_telemetry_supported);
    }

    #[test]
    fn provider_capability_openrouter_v4_pro_has_thinking_no_cache() {
        let cap = provider_capability(ApiProvider::Openrouter, DEFAULT_OPENROUTER_MODEL);
        assert_eq!(
            cap.context_window,
            crate::models::DEEPSEEK_V4_CONTEXT_WINDOW_TOKENS
        );
        assert_eq!(cap.max_output, 384_000);
        assert!(cap.thinking_supported);
        // OpenRouter does not return DeepSeek prompt-cache telemetry.
        assert!(!cap.cache_telemetry_supported);
        assert_eq!(
            cap.request_payload_mode,
            RequestPayloadMode::ChatCompletions
        );
    }

    #[test]
    fn provider_capability_openrouter_recent_large_models_are_reasoning_aware() {
        for (model, expected_window, expected_output) in [
            (
                OPENROUTER_ARCEE_TRINITY_LARGE_THINKING_MODEL,
                262_144,
                262_144,
            ),
            (OPENROUTER_QWEN_3_7_MAX_MODEL, 1_000_000, 65_536),
            (OPENROUTER_XIAOMI_MIMO_V2_5_PRO_MODEL, 1_000_000, 131_072),
        ] {
            let cap = provider_capability(ApiProvider::Openrouter, model);

            assert_eq!(cap.context_window, expected_window);
            assert_eq!(cap.max_output, expected_output);
            assert!(cap.thinking_supported);
            assert!(!cap.cache_telemetry_supported);
            assert_eq!(
                cap.request_payload_mode,
                RequestPayloadMode::ChatCompletions
            );
        }
    }

    #[test]
    fn provider_capability_xiaomi_mimo_has_thinking_no_cache() {
        let cap = provider_capability(ApiProvider::XiaomiMimo, DEFAULT_XIAOMI_MIMO_MODEL);
        assert_eq!(cap.context_window, 1_000_000);
        assert_eq!(cap.max_output, 128_000);
        assert!(cap.thinking_supported);
        assert!(!cap.cache_telemetry_supported);
        assert_eq!(
            cap.request_payload_mode,
            RequestPayloadMode::ChatCompletions
        );
    }

    #[test]
    fn provider_capability_vision_matrix_name_heuristics() {
        // Text-only DeepSeek family and unknown names report false.
        assert!(!provider_capability(ApiProvider::Deepseek, "deepseek-v4-pro").vision_supported);
        assert!(!provider_capability(ApiProvider::Deepseek, "deepseek-chat").vision_supported);
        // VL / -v-suffix / vision families report true.
        for (provider, model) in [
            (ApiProvider::Deepseek, "deepseek-vl2"),
            (ApiProvider::Openrouter, "z-ai/glm-5v-turbo"),
            (ApiProvider::Openrouter, "qwen/qwen3-vl-235b"),
            (ApiProvider::Ollama, "llama3.2-vision"),
            (ApiProvider::Ollama, "llama3.1"),
        ] {
            let expected = !model.contains("llama3.1");
            assert_eq!(
                provider_capability(provider, model).vision_supported,
                expected,
                "model {model}"
            );
        }
        // Claude family and OpenAI multimodal generations.
        assert!(provider_capability(ApiProvider::Anthropic, "claude-sonnet-4").vision_supported);
        assert!(provider_capability(ApiProvider::Openai, "gpt-4o").vision_supported);
        assert!(provider_capability(ApiProvider::Openai, "o3-mini").vision_supported);
        assert!(!provider_capability(ApiProvider::Openai, "gpt-3.5-turbo").vision_supported);
        // Xiaomi MiMo v2.5 is multimodal.
        assert!(
            provider_capability(ApiProvider::XiaomiMimo, DEFAULT_XIAOMI_MIMO_MODEL)
                .vision_supported
        );
    }

    /// Found in the review: the vision table inherited only the root
    /// `api_key` — DeepSeek's legacy slot — so with any other main provider
    /// every image request went out with an empty bearer.
    #[test]
    fn vision_model_inherits_the_active_providers_key() {
        let vision = VisionModelConfig {
            model: "gpt-4o-mini".to_string(),
            api_key: None,
            base_url: None,
        };
        let config = Config {
            provider: Some("openai".to_string()),
            providers: Some(ProvidersConfig {
                openai: ProviderConfig {
                    api_key: Some("sk-openai".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            }),
            vision_model: Some(vision.clone()),
            ..Default::default()
        };
        let key = |config: &Config| {
            config
                .vision_model_config()
                .and_then(|vision| vision.api_key)
        };
        assert_eq!(key(&config).as_deref(), Some("sk-openai"));

        // Its own key still wins.
        let own = VisionModelConfig {
            api_key: Some("sk-vision".to_string()),
            ..vision
        };
        let config = Config {
            vision_model: Some(own),
            ..config
        };
        assert_eq!(key(&config).as_deref(), Some("sk-vision"));
    }

    #[test]
    fn vision_supported_prefers_provider_override_then_matrix() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-vision-supported-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);

        // Default DeepSeek (text-only matrix) reports false.
        let config_path = temp_root.join(".codesmith").join("config.toml");
        ensure_parent_dir(&config_path)?;
        fs::write(
            &config_path,
            r#"api_key = "codesmith-test-key"
provider = "deepseek"
"#,
        )?;
        let config = Config::load(None, None)?;
        assert!(!config.vision_supported());
        // Explicit model id drives the matrix (e.g. a /model switch).
        assert!(config.vision_supported_for_model("deepseek-vl2"));

        // [providers.deepseek] vision = true overrides the matrix.
        fs::write(
            &config_path,
            r#"api_key = "codesmith-test-key"
provider = "deepseek"

[providers.deepseek]
vision = true
"#,
        )?;
        let config = Config::load(None, None)?;
        assert!(config.vision_supported());

        // Custom gateways default to false and honor their own override.
        fs::write(
            &config_path,
            r#"api_key = "codesmith-test-key"
custom_provider = "my-gateway"

[[providers.custom]]
id = "my-gateway"
base_url = "https://gw.example.com/v1"
model = "some-private-model"

[[providers.custom]]
id = "vision-gateway"
base_url = "https://gw2.example.com/v1"
model = "some-vision-model"
vision = true
"#,
        )?;
        let config = Config::load(None, None)?;
        assert!(!config.vision_supported());
        fs::write(
            &config_path,
            r#"api_key = "codesmith-test-key"
custom_provider = "vision-gateway"

[[providers.custom]]
id = "my-gateway"
base_url = "https://gw.example.com/v1"
model = "some-private-model"

[[providers.custom]]
id = "vision-gateway"
base_url = "https://gw2.example.com/v1"
model = "some-vision-model"
vision = true
"#,
        )?;
        let config = Config::load(None, None)?;
        assert!(config.vision_supported());
        Ok(())
    }

    #[test]
    fn gateway_overrides_resolve_for_window_and_display_name() -> Result<()> {
        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-gateway-override-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);
        let config_path = temp_root.join(".codesmith").join("config.toml");
        ensure_parent_dir(&config_path)?;

        // A `claude-*` alias on a gateway: the static table guesses Claude's
        // 200k window and there is no display override.
        fs::write(
            &config_path,
            r#"api_key = "codesmith-test-key"
provider = "anthropic"

[providers.anthropic]
base_url = "https://open.bigmodel.cn/api/anthropic"
model = "claude-sonnet-4-5"
"#,
        )?;
        let config = Config::load(None, None)?;
        assert_eq!(
            config.effective_context_window("claude-sonnet-4-5"),
            Some(200_000)
        );
        assert_eq!(config.model_display_name(), None);

        // The gateway declares both: the window it really accepts and the name
        // to show for the alias.
        fs::write(
            &config_path,
            r#"api_key = "codesmith-test-key"
provider = "anthropic"

[providers.anthropic]
base_url = "https://open.bigmodel.cn/api/anthropic"
model = "claude-sonnet-4-5"
context_window = 131072
display_model = "GLM-4.6 (BigModel)"
"#,
        )?;
        let config = Config::load(None, None)?;
        assert_eq!(
            config.effective_context_window("claude-sonnet-4-5"),
            Some(131_072)
        );
        // The override belongs to the provider, so it holds for any model id
        // selected on it (e.g. after a `/model` switch).
        assert_eq!(
            config.effective_context_window("claude-haiku-4-5"),
            Some(131_072)
        );
        assert_eq!(config.model_display_name(), Some("GLM-4.6 (BigModel)"));

        // A profile layer merges field-wise with the base file: the profile's
        // `display_model` applies while the base `context_window` survives.
        fs::write(
            &config_path,
            r#"api_key = "codesmith-test-key"
provider = "anthropic"

[providers.anthropic]
model = "claude-sonnet-4-5"
context_window = 131072

[profiles.small.providers.anthropic]
display_model = "profile label"
"#,
        )?;
        let config = Config::load(None, Some("small"))?;
        assert_eq!(
            config.effective_context_window("claude-sonnet-4-5"),
            Some(131_072)
        );
        assert_eq!(config.model_display_name(), Some("profile label"));

        // A custom entry's own override applies without the builtin table.
        fs::write(
            &config_path,
            r#"api_key = "codesmith-test-key"
custom_provider = "my-gateway"

[[providers.custom]]
id = "my-gateway"
base_url = "https://gw.example.com/v1"
model = "claude-sonnet-4-5"
context_window = 65536
display_model = "behind-the-gateway"
"#,
        )?;
        let config = Config::load(None, None)?;
        assert_eq!(
            config.effective_context_window("claude-sonnet-4-5"),
            Some(65_536)
        );
        assert_eq!(config.model_display_name(), Some("behind-the-gateway"));

        // A large override still drives the trigger, now through the preflight
        // budget: a 500K window reserves the full 262K turn output, so the
        // trigger is (500,000 − 262,144 − 1,024 − 13,000) × 2/3 — not
        // window − 33K.
        fs::write(
            &config_path,
            r#"api_key = "codesmith-test-key"
provider = "anthropic"

[providers.anthropic]
base_url = "https://open.bigmodel.cn/api/anthropic"
model = "claude-sonnet-4-5"
context_window = 500000
"#,
        )?;
        let config = Config::load(None, None)?;
        assert_eq!(
            config.effective_context_window("claude-sonnet-4-5"),
            Some(500_000)
        );
        assert_eq!(config.compaction_threshold("claude-sonnet-4-5"), 149_221);
        Ok(())
    }

    /// The clean auto-compaction trigger must never sit above what the
    /// capacity preflight lets through. On windows of 200K and up the old
    /// table formula (window − 33K, capped at 4/5) did: the forced emergency
    /// compaction — no pins, no `SessionBeforeCompact`, no strategy — always
    /// fired first, and the threshold `/autocompact` printed was unreachable.
    /// The trigger is bounded by the preflight's own budget function, here
    /// through the production entry `Config::compaction_threshold`, and it
    /// keeps the 13K buffer under that budget for what the preflight counts
    /// on top of the transcript.
    #[test]
    fn compaction_threshold_never_exceeds_the_preflight_budget() -> Result<()> {
        use codesmith_agent_runtime::engine::context_input_budget_for_window;

        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after the epoch")
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-trigger-under-budget-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);
        let config_path = temp_root.join(".codesmith").join("config.toml");
        ensure_parent_dir(&config_path)?;

        for (provider, model, base_url, window_override, expected_window) in [
            // 128K is not regressed: an id no table knows resolves to the
            // legacy 128K window, whose tightened table trigger already fit.
            (
                "openai",
                "totally-unknown-model-xyz",
                "https://gateway.example.com/v1",
                None,
                128_000u32,
            ),
            (
                "anthropic",
                "glm-5.3",
                "https://open.bigmodel.cn/api/anthropic",
                None,
                200_000,
            ),
            (
                "openai",
                "totally-unknown-model-xyz",
                "https://gateway.example.com/v1",
                Some(200_000),
                200_000,
            ),
            (
                "anthropic",
                "glm-5.3",
                "https://open.bigmodel.cn/api/anthropic",
                Some(500_000),
                500_000,
            ),
            (
                "deepseek",
                "deepseek-v4-pro",
                "https://api.deepseek.com/beta",
                None,
                1_000_000,
            ),
        ] {
            let override_line = window_override.map_or(String::new(), |window| {
                format!("context_window = {window}\n")
            });
            fs::write(
                &config_path,
                format!(
                    "api_key = \"codesmith-test-key\"\nprovider = \"{provider}\"\n\n\
                     [providers.{provider}]\nbase_url = \"{base_url}\"\nmodel = \"{model}\"\n\
                     {override_line}"
                ),
            )?;
            let config = Config::load(None, None)?;
            assert_eq!(
                config.effective_context_window(model),
                Some(expected_window),
                "{model}"
            );
            let budget =
                context_input_budget_for_window(expected_window, config.api_provider(), model)
                    .expect("a resolved window always has a budget");
            let threshold = config.compaction_threshold(model);
            assert!(
                threshold * 3 / 2 + 13_000 <= budget,
                "{model} @ {expected_window}: trigger {threshold} × 3/2 plus the 13K buffer \
                 exceeds the preflight budget {budget}"
            );
        }
        Ok(())
    }

    /// A user/assistant transcript of messages of roughly 2K tokens whose raw
    /// token estimate is the first value above `raw_tokens`: the state the
    /// trigger fires in, holding nothing the trigger does not count (no
    /// kept-recent tail, no thinking blocks).
    fn transcript_reaching(raw_tokens: usize) -> Vec<crate::models::Message> {
        use crate::models::{ContentBlock, Message};
        use codesmith_agent_runtime::compaction::estimate_text_tokens_conservative;

        let message = |role: &str, text: String| Message {
            role: role.to_string(),
            content: vec![ContentBlock::Text {
                text,
                cache_control: None,
            }],
        };
        let filler = "x".repeat(8_000);
        let per_message = estimate_text_tokens_conservative(&filler);
        let full = raw_tokens / per_message;
        // The last message closes the remaining distance: the shortest text
        // whose estimate exceeds it.
        let rest = raw_tokens - full * per_message;
        let (mut low, mut high) = (0usize, filler.len());
        while low < high {
            let mid = (low + high) / 2;
            if estimate_text_tokens_conservative(&"x".repeat(mid)) > rest {
                high = mid;
            } else {
                low = mid + 1;
            }
        }
        (0..=full)
            .map(|index| {
                let role = if index.is_multiple_of(2) {
                    "user"
                } else {
                    "assistant"
                };
                let text = if index == full {
                    "x".repeat(low)
                } else {
                    filler.clone()
                };
                message(role, text)
            })
            .collect()
    }

    /// The trigger must clear the preflight *with what the preflight counts
    /// on top of it*. At the first step of a turn there is no usage anchor,
    /// so the preflight estimates the whole request — the transcript × 3/2
    /// plus the unscaled system prompt and per-message framing — while the
    /// trigger measures the transcript alone. With the cap at exactly
    /// budget × 2/3 the preflight tripped first from a few thousand raw
    /// tokens below the trigger and took the emergency path; the cap now
    /// keeps 13K of the preflight's estimate free for that overhead.
    ///
    /// The request here is the smallest one that reaches the trigger under
    /// the default Agent-mode system prompt: messages of roughly 2K tokens,
    /// no kept-recent tail, no thinking blocks. Those compete for the same
    /// 13K (see the known limitation on `compaction_threshold_for_window`).
    #[test]
    fn compaction_trigger_clears_the_unanchored_preflight_at_the_turn_start() -> Result<()> {
        use crate::app_state::AppMode;
        use crate::models::SystemPrompt;
        use codesmith_agent_runtime::engine::context_input_budget_for_window;
        use codesmith_agent_runtime::prompts::{Personality, compose_prompt};

        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after the epoch")
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-trigger-clears-preflight-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);
        let config_path = temp_root.join(".codesmith").join("config.toml");
        ensure_parent_dir(&config_path)?;

        for (provider, model, base_url, window_override, expected_window) in [
            (
                "anthropic",
                "glm-5.3",
                "https://open.bigmodel.cn/api/anthropic",
                None,
                200_000u32,
            ),
            (
                "anthropic",
                "glm-5.3",
                "https://open.bigmodel.cn/api/anthropic",
                Some(500_000),
                500_000,
            ),
            (
                "deepseek",
                "deepseek-v4-pro",
                "https://api.deepseek.com/beta",
                None,
                1_000_000,
            ),
        ] {
            let override_line = window_override.map_or(String::new(), |window| {
                format!("context_window = {window}\n")
            });
            fs::write(
                &config_path,
                format!(
                    "api_key = \"codesmith-test-key\"\nprovider = \"{provider}\"\n\n\
                     [providers.{provider}]\nbase_url = \"{base_url}\"\nmodel = \"{model}\"\n\
                     {override_line}"
                ),
            )?;
            let config = Config::load(None, None)?;
            assert_eq!(
                config.effective_context_window(model),
                Some(expected_window),
                "{model}"
            );
            let budget =
                context_input_budget_for_window(expected_window, config.api_provider(), model)
                    .expect("a resolved window always has a budget");
            let threshold = config.compaction_threshold(model);
            let transcript = transcript_reaching(threshold);
            let system = SystemPrompt::Text(compose_prompt(AppMode::Agent, Personality::Calm));
            let preflight =
                crate::compaction::estimate_input_tokens_conservative(&transcript, Some(&system));
            assert!(
                preflight <= budget,
                "{model} @ {expected_window}: the transcript sitting at the trigger \
                 ({threshold} raw tokens in {} messages) estimates {preflight} against the \
                 preflight budget {budget}",
                transcript.len()
            );
        }
        Ok(())
    }

    #[test]
    fn effective_context_window_is_one_answer_across_status_preflight_and_compaction() -> Result<()>
    {
        use codesmith_agent_runtime::engine::context_input_budget_for_window;

        let _lock = lock_test_env();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = env::temp_dir().join(format!(
            "codesmith-cli-one-window-test-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&temp_root)?;
        let _guard = EnvGuard::new(&temp_root);
        let config_path = temp_root.join(".codesmith").join("config.toml");
        ensure_parent_dir(&config_path)?;

        // 1. No override: an Anthropic-compatible endpoint serving GLM-5.3
        // resolves through provider capability (200K), which wins over the
        // static table's 202,752 for the same id.
        fs::write(
            &config_path,
            r#"api_key = "codesmith-test-key"
provider = "anthropic"

[providers.anthropic]
base_url = "https://open.bigmodel.cn/api/anthropic"
model = "glm-5.3"
"#,
        )?;
        let config = Config::load(None, None)?;
        assert_eq!(config.effective_context_window("glm-5.3"), Some(200_000));
        assert_eq!(
            context_input_budget_for_window(200_000, ApiProvider::Anthropic, "glm-5.3"),
            Some(200_000 - 8_192 - 1_024)
        );
        // The trigger is that budget minus the 13K buffer, ÷ 1.5: the table
        // formula (167,000) no longer decides.
        assert_eq!(config.compaction_threshold("glm-5.3"), 118_522);

        // 2. An override moves the preflight budget in lockstep: a 500K
        // window reserves the full 262K turn output, giving 236,832 tokens.
        fs::write(
            &config_path,
            r#"api_key = "codesmith-test-key"
provider = "anthropic"

[providers.anthropic]
base_url = "https://open.bigmodel.cn/api/anthropic"
model = "glm-5.3"
context_window = 500000
"#,
        )?;
        let config = Config::load(None, None)?;
        assert_eq!(config.effective_context_window("glm-5.3"), Some(500_000));
        assert_eq!(
            context_input_budget_for_window(500_000, ApiProvider::Anthropic, "glm-5.3"),
            Some(500_000 - 262_144 - 1_024)
        );
        assert_eq!(config.compaction_threshold("glm-5.3"), 149_221);

        // 3. An unknown model on an OpenAI-compatible gateway: only the
        // override supplies the window, and the status value, the preflight
        // budget and the compaction threshold all derive from it (the
        // gateway reserves 4,096 output tokens: (194,880 − 13,000) ÷ 1.5).
        fs::write(
            &config_path,
            r#"api_key = "codesmith-test-key"
provider = "openai"

[providers.openai]
base_url = "https://gateway.example.com/v1"
model = "totally-unknown-model-xyz"
context_window = 200000
"#,
        )?;
        let config = Config::load(None, None)?;
        let model = "totally-unknown-model-xyz";
        assert_eq!(config.effective_context_window(model), Some(200_000));
        assert_eq!(
            context_input_budget_for_window(200_000, ApiProvider::Openai, model),
            Some(200_000 - 4_096 - 1_024)
        );
        assert_eq!(config.compaction_threshold(model), 121_253);
        Ok(())
    }

    #[test]
    fn provider_capability_novita_v4_pro_has_thinking_no_cache() {
        let cap = provider_capability(ApiProvider::Novita, DEFAULT_NOVITA_MODEL);
        assert_eq!(
            cap.context_window,
            crate::models::DEEPSEEK_V4_CONTEXT_WINDOW_TOKENS
        );
        assert_eq!(cap.max_output, 384_000);
        assert!(cap.thinking_supported);
        assert!(!cap.cache_telemetry_supported);
    }

    #[test]
    fn provider_capability_fireworks_v4_pro_has_thinking_no_cache() {
        let cap = provider_capability(ApiProvider::Fireworks, DEFAULT_FIREWORKS_MODEL);
        assert_eq!(
            cap.context_window,
            crate::models::DEEPSEEK_V4_CONTEXT_WINDOW_TOKENS
        );
        assert_eq!(cap.max_output, 384_000);
        assert!(cap.thinking_supported);
        assert!(!cap.cache_telemetry_supported);
    }

    #[test]
    fn provider_capability_siliconflow_v4_pro_has_thinking_no_cache() {
        let cap = provider_capability(ApiProvider::Siliconflow, DEFAULT_SILICONFLOW_MODEL);
        assert_eq!(
            cap.context_window,
            crate::models::DEEPSEEK_V4_CONTEXT_WINDOW_TOKENS
        );
        assert_eq!(cap.max_output, 384_000);
        assert!(cap.thinking_supported);
        assert!(!cap.cache_telemetry_supported);
        assert_eq!(
            cap.request_payload_mode,
            RequestPayloadMode::ChatCompletions
        );
    }

    #[test]
    fn provider_capability_sglang_v4_pro_has_thinking_no_cache() {
        let cap = provider_capability(ApiProvider::Sglang, DEFAULT_SGLANG_MODEL);
        assert_eq!(
            cap.context_window,
            crate::models::DEEPSEEK_V4_CONTEXT_WINDOW_TOKENS
        );
        assert_eq!(cap.max_output, 384_000);
        assert!(cap.thinking_supported);
        assert!(!cap.cache_telemetry_supported);
    }

    #[test]
    fn provider_capability_openai_custom_model_is_chat_completions_without_thinking() {
        let cap = provider_capability(ApiProvider::Openai, "glm-5");
        assert_eq!(
            cap.context_window,
            crate::models::LEGACY_MODEL_CONTEXT_WINDOW_TOKENS
        );
        assert_eq!(cap.max_output, 4096);
        assert!(!cap.thinking_supported);
        assert!(!cap.cache_telemetry_supported);
        assert_eq!(
            cap.request_payload_mode,
            RequestPayloadMode::ChatCompletions
        );
    }

    #[test]
    fn provider_capability_atlascloud_custom_model_is_chat_completions_without_thinking() {
        // Unknown gateway model: the OpenAI-family branch falls back to the
        // 128K legacy floor. A model the static table knows (including a
        // `_Nk` served-name hint) reports its real window instead.
        let cap = provider_capability(ApiProvider::Atlascloud, "atlascloud-custom-model");
        assert_eq!(
            cap.context_window,
            crate::models::LEGACY_MODEL_CONTEXT_WINDOW_TOKENS
        );
        assert_eq!(cap.max_output, 4096);
        assert!(!cap.thinking_supported);
        assert!(!cap.cache_telemetry_supported);
        assert_eq!(
            cap.request_payload_mode,
            RequestPayloadMode::ChatCompletions
        );
    }

    #[test]
    fn provider_capability_openai_family_uses_the_static_table_for_known_models() {
        // Gateways front many backends: a model the static table (or a `_Nk`
        // served-name hint) knows reports its real window, not the 128K floor.
        assert_eq!(
            provider_capability(ApiProvider::Openai, "z-ai/glm-5.3").context_window,
            202_752
        );
        assert_eq!(
            provider_capability(ApiProvider::Atlascloud, "deepseek-ai/deepseek-v4-flash")
                .context_window,
            crate::models::DEEPSEEK_V4_CONTEXT_WINDOW_TOKENS
        );
        assert_eq!(
            provider_capability(ApiProvider::Moonshot, "moonshotai/kimi-k2.6").context_window,
            262_144
        );
        // Unknown names keep the legacy floor.
        assert_eq!(
            provider_capability(ApiProvider::Openai, "totally-unknown-model-xyz").context_window,
            crate::models::LEGACY_MODEL_CONTEXT_WINDOW_TOKENS
        );
    }

    #[test]
    fn provider_capability_wanjie_ark_reasoner_has_thinking_no_cache() {
        let cap = provider_capability(ApiProvider::WanjieArk, DEFAULT_WANJIE_ARK_MODEL);
        assert_eq!(
            cap.context_window,
            crate::models::LEGACY_MODEL_CONTEXT_WINDOW_TOKENS
        );
        assert_eq!(cap.max_output, 4096);
        assert!(cap.thinking_supported);
        assert!(!cap.cache_telemetry_supported);
        assert_eq!(
            cap.request_payload_mode,
            RequestPayloadMode::ChatCompletions
        );
    }

    #[test]
    fn provider_capability_ollama_is_openai_compatible_without_thinking() {
        let cap = provider_capability(ApiProvider::Ollama, "deepseek-v3.1:671b");
        assert_eq!(cap.context_window, 8192);
        assert_eq!(cap.max_output, 4096);
        assert!(!cap.thinking_supported);
        assert!(!cap.cache_telemetry_supported);
        assert_eq!(
            cap.request_payload_mode,
            RequestPayloadMode::ChatCompletions
        );
    }

    #[test]
    fn provider_capability_non_v4_model_has_smaller_window() {
        let cap = provider_capability(ApiProvider::Deepseek, "deepseek-coder");
        assert_eq!(
            cap.context_window,
            crate::models::LEGACY_MODEL_CONTEXT_WINDOW_TOKENS
        );
        assert_eq!(cap.max_output, 4096);
        assert!(!cap.thinking_supported);
    }

    #[test]
    fn provider_capability_roundtrip_serialization() {
        let cap = provider_capability(ApiProvider::Deepseek, "deepseek-v4-pro");
        let json = serde_json::to_value(&cap).unwrap();
        let deserialized: ProviderCapability = serde_json::from_value(json).unwrap();
        assert_eq!(cap, deserialized);
    }

    #[test]
    fn api_provider_accepts_legacy_deepseek_cn_aliases() {
        // §B3 slice 52 — `DeepseekCN` folded onto `Deepseek`; all legacy alias
        // strings (incl. the old `deepseek_cn` snake_case rename of the deleted
        // variant) collapse to `Deepseek`, mirroring `ProviderKind`
        // (crates/config/src/lib.rs `provider_kind_accepts_legacy_deepseek_cn_aliases`).
        // `parse()` is typo-tolerant (also accepts `deep-seek`); serde accepts
        // the canonical `deepseek` + the documented aliases (not `deep-seek`).
        for alias in [
            "deepseek",
            "deep-seek",
            "deepseek-cn",
            "deepseek_china",
            "deepseekcn",
            "deepseek-china",
            "deepseek_cn",
        ] {
            assert_eq!(ApiProvider::parse(alias), Some(ApiProvider::Deepseek));
        }
        for alias in [
            "deepseek",
            "deepseek-cn",
            "deepseek_china",
            "deepseekcn",
            "deepseek-china",
            "deepseek_cn",
        ] {
            let v = serde_json::Value::String(alias.to_string());
            assert_eq!(
                serde_json::from_value::<ApiProvider>(v).expect("legacy alias"),
                ApiProvider::Deepseek
            );
        }
        // Canonical serialization is the bare provider name (not the old
        // `deepseek-cn` / `deepseek_cn` forms emitted by the deleted variant).
        assert_eq!(
            serde_json::to_value(ApiProvider::Deepseek).expect("serialize"),
            serde_json::Value::String("deepseek".to_string())
        );
    }

    // === memory_enabled cascade (Claude-style isAutoMemoryEnabled) ===

    /// Remove every env var the cascade consults, returning guards that restore
    /// them on drop. Callers must hold `lock_test_env()` for the guard lifetime.
    fn clear_memory_env() -> [EnvVarGuard; 5] {
        [
            EnvVarGuard::remove("CODESMITH_DISABLE_AUTO_MEMORY"),
            EnvVarGuard::remove("CODESMITH_SIMPLE"),
            EnvVarGuard::remove("CODESMITH_SIMPLE"),
            EnvVarGuard::remove("CODESMITH_REMOTE"),
            EnvVarGuard::remove("CODESMITH_REMOTE_MEMORY_DIR"),
        ]
    }

    #[test]
    fn memory_enabled_defaults_on_when_unset() {
        let _guard = lock_test_env();
        let _env = clear_memory_env();
        assert!(Config::default().memory_enabled());
    }

    #[test]
    fn memory_enabled_disable_env_closes() {
        let _guard = lock_test_env();
        let _env = clear_memory_env();
        let _d = EnvVarGuard::set("CODESMITH_DISABLE_AUTO_MEMORY", "1");
        assert!(!Config::default().memory_enabled());
    }

    #[test]
    fn memory_enabled_disable_env_falsy_opens() {
        let _guard = lock_test_env();
        let _env = clear_memory_env();
        let _d = EnvVarGuard::set("CODESMITH_DISABLE_AUTO_MEMORY", "false");
        assert!(Config::default().memory_enabled());
    }

    #[test]
    fn memory_enabled_bare_mode_closes() {
        let _guard = lock_test_env();
        let _env = clear_memory_env();
        let _s = EnvVarGuard::set("CODESMITH_SIMPLE", "true");
        assert!(!Config::default().memory_enabled());
    }

    #[test]
    fn memory_enabled_codesmith_simple_alias_closes() {
        let _guard = lock_test_env();
        let _env = clear_memory_env();
        let _s = EnvVarGuard::set("CODESMITH_SIMPLE", "on");
        assert!(!Config::default().memory_enabled());
    }

    #[test]
    fn memory_enabled_remote_without_dir_closes() {
        let _guard = lock_test_env();
        let _env = clear_memory_env();
        let _r = EnvVarGuard::set("CODESMITH_REMOTE", "true");
        let _dir = EnvVarGuard::remove("CODESMITH_REMOTE_MEMORY_DIR");
        assert!(!Config::default().memory_enabled());
    }

    #[test]
    fn memory_enabled_remote_with_dir_stays_open() {
        let _guard = lock_test_env();
        let _env = clear_memory_env();
        let _r = EnvVarGuard::set("CODESMITH_REMOTE", "true");
        let _dir = EnvVarGuard::set("CODESMITH_REMOTE_MEMORY_DIR", "/tmp/mem");
        assert!(Config::default().memory_enabled());
    }

    /// The readout's source of truth: a variable that is set but decides
    /// nothing (remote WITH a memory dir, a falsy simple flag) is not the
    /// decider — `[memory] enabled` is.
    #[test]
    fn memory_decision_names_the_step_that_decides() {
        let _guard = lock_test_env();
        let _env = clear_memory_env();
        let off = Config {
            memory: Some(MemoryConfig {
                enabled: Some(false),
                ..MemoryConfig::default()
            }),
            ..Config::default()
        };
        let _r = EnvVarGuard::set("CODESMITH_REMOTE", "true");
        let _dir = EnvVarGuard::set("CODESMITH_REMOTE_MEMORY_DIR", "/tmp/mem");
        assert_eq!(off.memory_decision(), MemoryDecider::Setting(false));
        let _s = EnvVarGuard::set("CODESMITH_SIMPLE", "0");
        assert_eq!(off.memory_decision(), MemoryDecider::Setting(false));
        assert!(!off.memory_enabled());

        let _d = EnvVarGuard::set("CODESMITH_DISABLE_AUTO_MEMORY", "0");
        assert_eq!(
            off.memory_decision(),
            MemoryDecider::DisableEnv { disabled: false }
        );
        assert!(
            off.memory_enabled(),
            "a falsy disable variable explicitly opens memory"
        );
    }

    #[test]
    fn memory_enabled_explicit_setting_overrides_default() {
        let _guard = lock_test_env();
        let _env = clear_memory_env();
        let off = Config {
            memory: Some(MemoryConfig {
                enabled: Some(false),
                ..MemoryConfig::default()
            }),
            ..Config::default()
        };
        assert!(!off.memory_enabled());

        let on = Config {
            memory: Some(MemoryConfig {
                enabled: Some(true),
                ..MemoryConfig::default()
            }),
            ..Config::default()
        };
        assert!(on.memory_enabled());
    }

    #[test]
    fn memory_enabled_disable_env_beats_explicit_enable() {
        let _guard = lock_test_env();
        let _env = clear_memory_env();
        let _d = EnvVarGuard::set("CODESMITH_DISABLE_AUTO_MEMORY", "1");
        let on = Config {
            memory: Some(MemoryConfig {
                enabled: Some(true),
                ..MemoryConfig::default()
            }),
            ..Config::default()
        };
        // Priority 1 (disable env) wins over priority 4 (explicit setting).
        assert!(!on.memory_enabled());
    }

    #[test]
    fn memory_enabled_bare_beats_explicit_enable() {
        let _guard = lock_test_env();
        let _env = clear_memory_env();
        let _s = EnvVarGuard::set("CODESMITH_SIMPLE", "true");
        let on = Config {
            memory: Some(MemoryConfig {
                enabled: Some(true),
                ..MemoryConfig::default()
            }),
            ..Config::default()
        };
        // Priority 2 (bare) wins over priority 4 (explicit setting).
        assert!(!on.memory_enabled());
    }

    #[test]
    fn memory_enabled_kod_requires_memory_enabled() {
        let _guard = lock_test_env();
        let _env = clear_memory_env();
        let off = Config {
            memory: Some(MemoryConfig {
                enabled: Some(false),
                kod_enabled: Some(true),
                ..MemoryConfig::default()
            }),
            ..Config::default()
        };
        assert!(!off.kod_enabled());
    }

    // ─────────────────────────────────────────────────────────────────────────
    // §D2 — custom provider escape hatch (`[[providers.custom]]`)
    // ─────────────────────────────────────────────────────────────────────────

    /// Helper: wrap `[[providers.custom]]` entries in a `ProvidersConfig`.
    fn custom_providers(entries: Vec<CustomProviderConfig>) -> Option<ProvidersConfig> {
        Some(ProvidersConfig {
            custom: entries,
            ..ProvidersConfig::default()
        })
    }

    #[test]
    fn validate_accepts_custom_provider_with_matching_entry() -> Result<()> {
        let _guard = lock_test_env();
        let config = Config {
            custom_provider: Some("acme".to_string()),
            providers: custom_providers(vec![CustomProviderConfig {
                id: "acme".to_string(),
                api_key: Some("acme-key".to_string()),
                base_url: Some("https://gateway.acme.example/v1".to_string()),
                model: Some("acme-flagship".to_string()),
                ..Default::default()
            }]),
            ..Config::default()
        };
        config.validate()?;
        Ok(())
    }

    #[test]
    fn validate_rejects_custom_provider_without_matching_entry() -> Result<()> {
        let _guard = lock_test_env();
        let config = Config {
            custom_provider: Some("acme".to_string()),
            // A declared entry, but with a different id — must not match.
            providers: custom_providers(vec![CustomProviderConfig {
                id: "other".to_string(),
                ..Default::default()
            }]),
            ..Config::default()
        };
        let err = config
            .validate()
            .err()
            .context("expected a validation error for an unmatched custom_provider")?;
        let msg = format!("{err:#}");
        assert!(
            msg.contains("custom_provider 'acme' has no matching [[providers.custom]] entry"),
            "unexpected error: {msg}"
        );
        Ok(())
    }

    #[test]
    fn validate_rejects_custom_provider_colliding_with_builtin() -> Result<()> {
        let _guard = lock_test_env();
        let config = Config {
            custom_provider: Some("deepseek".to_string()),
            ..Config::default()
        };
        let err = config
            .validate()
            .err()
            .context("expected a validation error for a builtin-name collision")?;
        let msg = format!("{err:#}");
        assert!(
            msg.contains("custom_provider 'deepseek' collides with a builtin provider name"),
            "unexpected error: {msg}"
        );
        Ok(())
    }

    #[test]
    fn custom_provider_accessors_read_entry_fields() -> Result<()> {
        let _guard = lock_test_env();
        // Root fields are set to DeepSeek values the custom branch must NOT fall
        // through to — the entry-supplied fields must win.
        let config = Config {
            api_key: Some("root-key".to_string()),
            base_url: Some("https://api.deepseek.com/beta".to_string()),
            default_text_model: Some("deepseek-v4-pro".to_string()),
            http_headers: Some(HashMap::from([("X-Root".to_string(), "r".to_string())])),
            custom_provider: Some("acme".to_string()),
            providers: custom_providers(vec![CustomProviderConfig {
                id: "acme".to_string(),
                api_key: Some("acme-key".to_string()),
                base_url: Some("https://gateway.acme.example/v1".to_string()),
                model: Some("acme-flagship".to_string()),
                // Entry header overrides the root X-Root and adds X-Org,
                // proving the entry is merged on top (not replaced).
                http_headers: Some(HashMap::from([
                    ("X-Root".to_string(), "overridden".to_string()),
                    ("X-Org".to_string(), "acme".to_string()),
                ])),
                ..Default::default()
            }]),
            ..Config::default()
        };

        // default_model: entry.model verbatim — no DeepSeek-namespace normalization.
        assert_eq!(config.default_model(), "acme-flagship");
        // deepseek_base_url: entry.base_url — no DeepSeek default URL leaks in.
        assert_eq!(
            config.provider_base_url(),
            "https://gateway.acme.example/v1"
        );
        // deepseek_api_key: entry.api_key wins over the root api_key.
        assert_eq!(config.provider_api_key()?, "acme-key");
        // http_headers: entry headers merged on top of root.
        let headers = config.http_headers();
        assert_eq!(
            headers.get("X-Root").map(String::as_str),
            Some("overridden")
        );
        assert_eq!(headers.get("X-Org").map(String::as_str), Some("acme"));
        Ok(())
    }

    #[test]
    fn custom_provider_api_key_falls_back_to_root_then_bails_for_remote() -> Result<()> {
        let _guard = lock_test_env();
        // Entry has no api_key — the root api_key is the fallback.
        let with_root_key = Config {
            api_key: Some("root-key".to_string()),
            custom_provider: Some("acme".to_string()),
            providers: custom_providers(vec![CustomProviderConfig {
                id: "acme".to_string(),
                base_url: Some("https://gateway.acme.example/v1".to_string()),
                model: Some("acme-flagship".to_string()),
                ..Default::default()
            }]),
            ..Config::default()
        };
        assert_eq!(with_root_key.provider_api_key()?, "root-key");

        // No entry api_key, no root api_key, remote base_url → bail with a
        // custom-specific error pointing at the [[providers.custom]] block.
        let without_key = Config {
            custom_provider: Some("acme".to_string()),
            providers: custom_providers(vec![CustomProviderConfig {
                id: "acme".to_string(),
                base_url: Some("https://gateway.acme.example/v1".to_string()),
                model: Some("acme-flagship".to_string()),
                ..Default::default()
            }]),
            ..Config::default()
        };
        let err = without_key
            .provider_api_key()
            .err()
            .context("expected an api_key resolution error for a remote custom provider")?;
        let msg = format!("{err:#}");
        assert!(
            msg.contains("custom provider 'acme' API key not found"),
            "unexpected error: {msg}"
        );
        Ok(())
    }

    #[test]
    fn custom_provider_localhost_runs_without_api_key() -> Result<()> {
        let _guard = lock_test_env();
        let config = Config {
            custom_provider: Some("internal".to_string()),
            providers: custom_providers(vec![CustomProviderConfig {
                id: "internal".to_string(),
                base_url: Some("http://localhost:8080/v1".to_string()),
                model: Some("internal-dev".to_string()),
                ..Default::default()
            }]),
            ..Config::default()
        };
        // localhost endpoint: an empty key is allowed, matching builtins.
        assert_eq!(config.provider_api_key()?, "");
        assert_eq!(config.provider_base_url(), "http://localhost:8080/v1");
        assert_eq!(config.default_model(), "internal-dev");
        Ok(())
    }

    #[test]
    fn custom_provider_default_model_falls_back_to_root_then_generic() -> Result<()> {
        let _guard = lock_test_env();
        // Entry has no model — fall back to the root default_text_model.
        let with_root_model = Config {
            default_text_model: Some("custom-from-root".to_string()),
            custom_provider: Some("acme".to_string()),
            providers: custom_providers(vec![CustomProviderConfig {
                id: "acme".to_string(),
                base_url: Some("https://gateway.acme.example/v1".to_string()),
                ..Default::default()
            }]),
            ..Config::default()
        };
        assert_eq!(with_root_model.default_model(), "custom-from-root");

        // No entry model and no root default_text_model → generic fallback.
        let bare = Config {
            custom_provider: Some("acme".to_string()),
            providers: custom_providers(vec![CustomProviderConfig {
                id: "acme".to_string(),
                base_url: Some("https://gateway.acme.example/v1".to_string()),
                ..Default::default()
            }]),
            ..Config::default()
        };
        assert_eq!(bare.default_model(), "deepseek-v4-pro");
        Ok(())
    }

    // ── Pure accessors and helpers (function-coverage slice) ──

    #[test]
    fn canonical_openrouter_recent_model_id_maps_aliases() {
        assert_eq!(
            canonical_openrouter_recent_model_id("trinity"),
            Some(OPENROUTER_ARCEE_TRINITY_LARGE_THINKING_MODEL)
        );
        assert_eq!(
            canonical_openrouter_recent_model_id("Arcee Trinity Large Thinking"),
            Some(OPENROUTER_ARCEE_TRINITY_LARGE_THINKING_MODEL)
        );
        assert_eq!(
            canonical_openrouter_recent_model_id("glm_5.1"),
            Some(OPENROUTER_GLM_5_1_MODEL)
        );
        assert_eq!(
            canonical_openrouter_recent_model_id("kimi k2 6"),
            Some(OPENROUTER_KIMI_K2_6_MODEL)
        );
        assert_eq!(
            canonical_openrouter_recent_model_id("qwen-3.7-max"),
            Some(OPENROUTER_QWEN_3_7_MAX_MODEL)
        );
        assert_eq!(
            canonical_openrouter_recent_model_id("  Xiaomi-MiMo-V2-5-Pro "),
            Some(OPENROUTER_XIAOMI_MIMO_V2_5_PRO_MODEL)
        );
        assert_eq!(
            canonical_openrouter_recent_model_id("nemotron-3-nano-omni-reasoning"),
            Some(OPENROUTER_NEMOTRON_3_NANO_OMNI_MODEL)
        );
        assert_eq!(
            canonical_openrouter_recent_model_id("totally-unknown-model"),
            None
        );
    }

    #[test]
    fn snapshots_max_age_converts_days_to_duration() {
        let cfg = SnapshotsConfig {
            max_age_days: 2,
            ..SnapshotsConfig::default()
        };
        assert_eq!(cfg.max_age(), std::time::Duration::from_secs(48 * 3600));
        assert_eq!(
            SnapshotsConfig::default().max_age(),
            std::time::Duration::from_secs(SnapshotsConfig::default().max_age_days * 24 * 3600)
        );
    }

    #[test]
    fn telemetry_otlp_exporter_settings_gates_on_url() {
        assert_eq!(TelemetryOtlpConfig::default().exporter_settings(), None);
        assert_eq!(
            TelemetryOtlpConfig {
                url: Some("   ".to_string()),
                ..Default::default()
            }
            .exporter_settings(),
            None,
            "blank url = exporter off (zero-network contract)"
        );
        assert_eq!(
            TelemetryOtlpConfig {
                url: Some(" https://collector.example:4318 ".to_string()),
                ..Default::default()
            }
            .exporter_settings(),
            Some(("https://collector.example:4318", true, false))
        );
        assert_eq!(
            TelemetryOtlpConfig {
                url: Some("https://collector.example:4318".to_string()),
                events: Some(false),
                session_log: Some(true),
            }
            .exporter_settings(),
            Some(("https://collector.example:4318", false, true))
        );
    }

    #[test]
    fn coordinator_trigger_settings_apply_defaults_and_overrides() {
        let defaults = CoordinatorTriggerConfig::default().to_trigger_settings();
        assert!(defaults.interval_minutes > 0);
        assert!(!defaults.reasons.is_empty());

        let custom = CoordinatorTriggerConfig {
            interval_minutes: Some(5),
            reasons: Some(vec!["mention".to_string()]),
            repos: Some(vec!["Owner/Repo".to_string()]),
            ..Default::default()
        }
        .to_trigger_settings();
        assert_eq!(custom.interval_minutes, 5);
        assert_eq!(custom.reasons, ["mention".to_string()]);
        assert!(custom.repos.iter().any(|r| !r.is_empty()));
    }

    #[test]
    fn compaction_executor_mods_and_preset_accessors() {
        let config: Config = toml::from_str(
            r#"
            preset = "full"

            [compaction]
            strategy = " custom "
            summary_model = " deepseek-v4-flash "

            [mods]
            builtin = ["turn_rewriter"]
            turn_executor = "builtin"
            "#,
        )
        .expect("config");
        assert_eq!(config.compaction_strategy(), "custom");
        assert_eq!(
            config.compaction_summary_model().as_deref(),
            Some("deepseek-v4-flash")
        );
        assert_eq!(
            config.builtin_mods_selected(),
            ["turn_rewriter".to_string()]
        );
        assert_eq!(config.turn_executor_id(), "builtin");
        assert_eq!(config.preset_selection(), Some("full"));

        // Defaults: builtin strategy, session-model summary, no mods.
        let default = Config::default();
        assert_eq!(
            default.compaction_strategy(),
            codesmith_agent_runtime::compaction::strategy::BUILTIN_COMPACTION_STRATEGY
        );
        assert_eq!(default.compaction_summary_model(), None);
        assert!(default.builtin_mods_selected().is_empty());
        assert_eq!(
            default.turn_executor_id(),
            codesmith_agent_runtime::engine::BUILTIN_TURN_EXECUTOR_ID
        );
        assert_eq!(default.preset_selection(), None);

        // Blank values fall back to defaults; `mode` is the preset alias.
        let blank: Config = toml::from_str(
            r#"
            mode = "simple"

            [compaction]
            strategy = "  "
            summary_model = "  "
            "#,
        )
        .expect("config");
        assert_eq!(
            blank.compaction_strategy(),
            codesmith_agent_runtime::compaction::strategy::BUILTIN_COMPACTION_STRATEGY
        );
        assert_eq!(blank.compaction_summary_model(), None);
        assert_eq!(blank.preset_selection(), Some("simple"));
    }

    #[test]
    fn lsp_config_toml_into_runtime_fills_defaults_and_overrides() {
        let full: LspConfigToml = toml::from_str(
            r#"
            enabled = false
            poll_after_edit_ms = 1000
            max_diagnostics_per_file = 5
            include_warnings = true
            servers = { rust = ["rust-analyzer"] }
            "#,
        )
        .expect("lsp toml");
        let runtime = full.into_runtime();
        assert!(!runtime.enabled);
        assert_eq!(runtime.poll_after_edit_ms, 1000);
        assert_eq!(runtime.max_diagnostics_per_file, 5);
        assert!(runtime.include_warnings);
        assert_eq!(runtime.servers.len(), 1);

        let defaults = LspConfigToml::default().into_runtime();
        assert_eq!(defaults.enabled, crate::lsp::LspConfig::default().enabled);
        assert!(defaults.servers.is_empty());
    }

    #[test]
    fn model_tier_and_router_overrides_on_a_custom_provider() {
        // A custom gateway keeps explicit overrides verbatim (no slug
        // canonicalization) and falls back to the configured default model.
        let config = Config {
            custom_provider: Some("acme".to_string()),
            default_text_model: Some("acme-default".to_string()),
            auto: Some(AutoConfig {
                heavy_model: Some(" acme-heavy ".to_string()),
                light_model: None,
                router_model: Some(" acme-router ".to_string()),
                ..AutoConfig::default()
            }),
            providers: custom_providers(vec![CustomProviderConfig {
                id: "acme".to_string(),
                base_url: Some("https://gateway.acme.example/v1".to_string()),
                ..Default::default()
            }]),
            ..Config::default()
        };
        assert_eq!(
            config.resolve_model_tier(ModelTier::Heavy),
            "acme-heavy",
            "explicit override, trimmed, kept verbatim on a custom gateway"
        );
        assert_eq!(
            config.resolve_model_tier(ModelTier::Light),
            "acme-default",
            "no light override on a custom gateway routes to the default model"
        );
        assert_eq!(
            config.auto_router_model_override().as_deref(),
            Some("acme-router")
        );

        let none = Config::default();
        assert_eq!(none.auto_router_model_override(), None);
        // Builtin provider with no overrides resolves the provider tier pair.
        let heavy = none.resolve_model_tier(ModelTier::Heavy);
        let light = none.resolve_model_tier(ModelTier::Light);
        assert!(!heavy.is_empty() && !light.is_empty());
    }

    #[test]
    fn provider_base_url_custom_entry_and_nvidia_sniff() {
        // Custom entry's own base_url wins.
        let entry_base = Config {
            custom_provider: Some("acme".to_string()),
            base_url: Some("https://root.example/v1".to_string()),
            providers: custom_providers(vec![CustomProviderConfig {
                id: "acme".to_string(),
                base_url: Some("https://entry.example/v1".to_string()),
                ..Default::default()
            }]),
            ..Config::default()
        };
        assert_eq!(entry_base.provider_base_url(), "https://entry.example/v1");

        // Entry without base_url falls back to the root field.
        let root_fallback = Config {
            custom_provider: Some("acme".to_string()),
            base_url: Some(" https://root.example/v1 ".to_string()),
            providers: custom_providers(vec![CustomProviderConfig {
                id: "acme".to_string(),
                ..Default::default()
            }]),
            ..Config::default()
        };
        assert_eq!(root_fallback.provider_base_url(), "https://root.example/v1");

        // NvidiaNim back-compat: only the integrate.api.nvidia.com root
        // base_url is honoured.
        let nvidia: Config = toml::from_str(
            r#"
            provider = "nvidia-nim"
            base_url = "https://integrate.api.nvidia.com/v1"
            "#,
        )
        .expect("config");
        assert_eq!(
            nvidia.provider_base_url(),
            "https://integrate.api.nvidia.com/v1"
        );
        let nvidia_other: Config = toml::from_str(
            r#"
            provider = "nvidia-nim"
            base_url = "https://elsewhere.example/v1"
            "#,
        )
        .expect("config");
        assert_ne!(
            nvidia_other.provider_base_url(),
            "https://elsewhere.example/v1",
            "a non-NVIDIA root base_url is not read for nvidia-nim"
        );
    }

    #[test]
    fn path_accessors_prefer_configured_values() {
        let _lock = lock_test_env();
        let home = tempfile::tempdir().expect("tempdir");
        let _guard = EnvVarGuard::set("CODESMITH_HOME", home.path());

        let config: Config = toml::from_str(
            r#"
            skills_dir = "/custom/skills"
            mcp_config_path = "/custom/mcp.json"
            notes_path = "/custom/notes.txt"
            memory_path = "/custom/memory.md"
            instructions = [" /a.md ", "", "b.md" ]
            append_system_prompt = [" /append.md "]
            "#,
        )
        .expect("config");
        assert_eq!(config.skills_dir(), PathBuf::from("/custom/skills"));
        assert_eq!(config.mcp_config_path(), PathBuf::from("/custom/mcp.json"));
        assert_eq!(config.notes_path(), PathBuf::from("/custom/notes.txt"));
        assert_eq!(config.memory_path(), PathBuf::from("/custom/memory.md"));
        assert_eq!(
            config.instructions_paths(),
            vec![PathBuf::from("/a.md"), PathBuf::from("b.md")]
        );
        assert_eq!(
            config.append_system_prompt_paths(),
            vec![PathBuf::from("/append.md")]
        );

        // Unset values resolve under the (isolated) codesmith home.
        let default = Config::default();
        assert_eq!(default.skills_dir(), home.path().join("skills"));
        assert_eq!(default.mcp_config_path(), home.path().join("mcp.json"));
        assert_eq!(default.notes_path(), home.path().join("notes.txt"));
        assert_eq!(default.memory_path(), home.path().join("memory.md"));
        assert!(default.instructions_paths().is_empty());
        assert!(default.append_system_prompt_paths().is_empty());
    }

    #[test]
    fn system_prompt_override_text_inline_file_and_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("prompt.md");
        std::fs::write(&file, " file prompt ").unwrap();

        let inline: Config = toml::from_str(r#"system_prompt = " inline ""#).expect("config");
        assert_eq!(
            inline.system_prompt_override_text().as_deref(),
            Some("inline")
        );

        let from_file: Config = toml::from_str(&format!(
            "system_prompt_file = {:?}",
            file.display().to_string()
        ))
        .expect("config");
        assert_eq!(
            from_file.system_prompt_override_text().as_deref(),
            Some(" file prompt ")
        );

        // Inline wins over the file.
        let both: Config = toml::from_str(&format!(
            "system_prompt = \"inline\"\nsystem_prompt_file = {:?}",
            file.display().to_string()
        ))
        .expect("config");
        assert_eq!(
            both.system_prompt_override_text().as_deref(),
            Some("inline")
        );

        // Blank file content and missing files yield None (warn, not fail).
        let empty = tmp.path().join("empty.md");
        std::fs::write(&empty, "   ").unwrap();
        let empty_cfg: Config = toml::from_str(&format!(
            "system_prompt_file = {:?}",
            empty.display().to_string()
        ))
        .expect("config");
        assert_eq!(empty_cfg.system_prompt_override_text(), None);

        let missing: Config = toml::from_str(&format!(
            "system_prompt_file = {:?}",
            tmp.path().join("nope.md").display().to_string()
        ))
        .expect("config");
        assert_eq!(missing.system_prompt_override_text(), None);

        assert_eq!(Config::default().system_prompt_override_text(), None);
    }

    #[test]
    fn memory_overrides_and_excludes() {
        let config: Config = toml::from_str(
            r#"
            [memory]
            directory = " /custom/memory "
            excludes = [" /a.md ", "", "b.md" ]
            "#,
        )
        .expect("config");
        assert_eq!(config.memory_dir_override(), Some("/custom/memory"));
        assert_eq!(
            config.memory_excludes(),
            ["/a.md".to_string(), "b.md".to_string()]
        );

        let default = Config::default();
        assert_eq!(default.memory_dir_override(), None);
        assert!(default.memory_excludes().is_empty());
    }

    /// A misspelled platform in `[sandbox] enabled_platforms` matched
    /// nothing, so the sandbox was silently disabled and every command ran
    /// unconfined. It fails validation, naming the entry.
    #[test]
    fn misspelled_sandbox_platform_fails_validation() {
        let config: Config = toml::from_str(
            r#"
            [sandbox]
            enabled_platforms = ["mac"]
            "#,
        )
        .expect("config");
        let err = config
            .validate()
            .expect_err("an unknown platform must fail loud");
        let err = format!("{err:#}");
        assert!(err.contains(r#""mac""#), "{err}");
        assert!(err.contains("macos, linux or windows"), "{err}");

        // Case and surrounding space are forgiven.
        let config: Config = toml::from_str(
            r#"
            [sandbox]
            enabled_platforms = ["MacOS", " linux ", "WINDOWS"]
            "#,
        )
        .expect("config");
        assert!(
            !config
                .validate()
                .err()
                .is_some_and(|err| err.to_string().contains("enabled_platforms")),
            "a correctly spelled platform list is not rejected"
        );
    }

    #[test]
    fn sandbox_runtime_config_maps_structured_table() {
        let config: Config = toml::from_str(
            r#"
            sandbox_backend = "OpenSandbox"
            prefer_bwrap = true

            [sandbox]
            enabled = true
            fail_if_unavailable = true
            enabled_platforms = ["macos"]
            excluded_commands = ["cargo"]
            auto_allow_bash_if_sandboxed = true

            [sandbox.filesystem]
            mode = "write-temp"
            writable_roots = ["/tmp/w"]
            "#,
        )
        .expect("config");
        let runtime = config.sandbox_runtime_config();
        assert!(runtime.enabled);
        assert!(runtime.fail_if_unavailable);
        assert_eq!(runtime.enabled_platforms, ["macos".to_string()]);
        assert_eq!(runtime.excluded_commands, ["cargo".to_string()]);
        assert!(runtime.auto_allow_bash_if_sandboxed);
        assert!(runtime.prefer_bwrap);
        assert_eq!(runtime.filesystem.mode.as_deref(), Some("write-temp"));
        assert_eq!(runtime.filesystem.writable_roots, [PathBuf::from("/tmp/w")]);
        assert_eq!(
            runtime.backend,
            crate::sandbox::SandboxBackendKind::External(crate::sandbox::SandboxKind::OpenSandbox)
        );

        let default = Config::default().sandbox_runtime_config();
        assert_eq!(default.backend, crate::sandbox::SandboxBackendKind::Local);
        // Default runtime controls: enabled + fail-closed, no bwrap pref.
        assert!(default.enabled);
        assert!(default.fail_if_unavailable);
        assert!(!default.prefer_bwrap);
    }

    #[test]
    fn subagent_model_overrides_map_roles_and_models_table() {
        assert!(Config::default().subagent_model_overrides().is_empty());

        let config: Config = toml::from_str(
            r#"
            [subagents]
            default_model = "d"
            worker_model = "w"
            explorer_model = "e"
            awaiter_model = "a"
            review_model = "r"
            custom_model = " "

            [subagents.models]
            "Planner" = " planner-model "
            "" = "ignored"
            "#,
        )
        .expect("config");
        let overrides = config.subagent_model_overrides();
        assert_eq!(overrides["default"], "d");
        assert_eq!(overrides["worker"], "w");
        assert_eq!(overrides["general"], "w");
        assert_eq!(overrides["explorer"], "e");
        assert_eq!(overrides["explore"], "e");
        assert_eq!(overrides["awaiter"], "a");
        assert_eq!(overrides["plan"], "a");
        assert_eq!(overrides["review"], "r");
        // Blank values are dropped, models keys lowercased.
        assert!(!overrides.contains_key("custom"));
        assert_eq!(overrides["planner"], "planner-model");
    }

    #[test]
    fn subagent_executor_overrides_map_types_and_drop_blanks() {
        assert!(Config::default().subagent_executor_overrides().is_empty());

        let config: Config = toml::from_str(
            r#"
            [subagents.executors]
            "Explore" = " rhai "
            plan = "builtin"
            "" = "ignored"
            custom = " "
            "#,
        )
        .expect("config");
        let overrides = config.subagent_executor_overrides();
        // Keys lower-cased, values trimmed; blank keys and blank values drop.
        assert_eq!(overrides["explore"], "rhai");
        assert_eq!(overrides["plan"], "builtin");
        assert!(!overrides.contains_key("custom"));
    }

    #[test]
    fn set_feature_rejects_unknown_keys_and_updates_known_ones() {
        let mut config = Config::default();
        assert!(config.set_feature("not_a_feature", true).is_err());
        config.set_feature("shell_tool", false).expect("known key");
        let entry = config
            .features
            .as_ref()
            .and_then(|t| t.entries.get("shell_tool"))
            .copied();
        assert_eq!(entry, Some(false));
    }

    #[test]
    fn parse_env_list_splits_trims_and_drops_empty_entries() {
        assert_eq!(
            parse_env_list(" a , b ,, c "),
            ["a".to_string(), "b".to_string(), "c".to_string()]
        );
        assert!(parse_env_list("  ").is_empty());
    }

    #[test]
    fn load_single_config_file_parses_reports_and_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let valid = tmp.path().join("valid.toml");
        std::fs::write(&valid, "provider = \"openai\"\n").unwrap();
        let parsed = load_single_config_file(&valid).expect("valid config");
        assert_eq!(parsed.provider.as_deref(), Some("openai"));

        let err = load_single_config_file(&tmp.path().join("missing.toml"));
        assert!(err.is_err());

        let broken = tmp.path().join("broken.toml");
        std::fs::write(&broken, "provider = ").unwrap();
        assert!(load_single_config_file(&broken).is_err());
    }

    #[test]
    fn apply_requirements_enforces_allowlists() {
        let tmp = tempfile::tempdir().unwrap();
        let req = tmp.path().join("requirements.toml");
        std::fs::write(
            &req,
            "allowed_approval_policies = [\"never\"]\nallowed_sandbox_modes = [\"read-only\"]\n",
        )
        .unwrap();

        // Values `validate()` accepts, as the load path hands them to this
        // check: "yolo" and "write" are not postures the product can hold.
        let mut config = Config {
            approval_policy: Some("on-request".to_string()),
            requirements_path: Some(req.display().to_string()),
            ..Config::default()
        };
        // The rejection names the value and the allowlist it missed.
        let err = apply_requirements(&mut config).expect_err("policy outside the allowlist");
        assert!(err.to_string().contains("on-request"), "{err}");
        assert!(err.to_string().contains("never"), "{err}");

        // Matched against the allowlist case-insensitively.
        config.approval_policy = Some("NEVER".to_string());
        config.sandbox_mode = Some("workspace-write".to_string());
        // Still fails on the sandbox allowlist.
        let err = apply_requirements(&mut config).expect_err("sandbox mode outside the allowlist");
        assert!(err.to_string().contains("workspace-write"), "{err}");
        assert!(err.to_string().contains("read-only"), "{err}");

        config.approval_policy = Some("never".to_string());
        config.sandbox_mode = Some("read-only".to_string());
        apply_requirements(&mut config).expect("both policies allowed");
        config
            .validate()
            .expect("the allowed values are ones the config can hold");
    }

    /// A `requirements_path` the operator named and that names no file is
    /// a missing referent: it fails loud, naming the path, instead of
    /// enforcing nothing (a typo'd path used to disable every allowlist).
    #[test]
    fn apply_requirements_fails_loud_for_a_missing_explicit_file() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("nope.toml");
        assert!(!missing.exists());

        let mut config = Config {
            approval_policy: Some("on-request".to_string()),
            requirements_path: Some(missing.display().to_string()),
            ..Config::default()
        };
        let err = apply_requirements(&mut config)
            .expect_err("an explicit requirements file must not be silently skipped");
        assert!(err.to_string().contains("nope.toml"), "{err:#}");
    }

    /// The built-in default being absent is the ordinary case: no
    /// requirements, nothing to enforce.
    #[test]
    fn apply_requirements_is_a_no_op_without_the_default_file() {
        if default_requirements_path().is_some_and(|path| path.exists()) {
            // This host has a real requirements file; nothing to assert here.
            eprintln!("the default requirements file exists on this host: not asserted");
            return;
        }
        let mut config = Config::default();
        apply_requirements(&mut config).expect("no requirements file is a no-op");
    }

    #[test]
    fn apply_managed_overrides_fails_loud_for_a_missing_explicit_file() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("nope.toml");
        assert!(!missing.exists());
        let mut config = Config {
            managed_config_path: Some(missing.display().to_string()),
            ..Config::default()
        };
        let err = apply_managed_overrides(&mut config)
            .expect_err("an explicit managed config file must not be silently skipped");
        assert!(err.to_string().contains("nope.toml"), "{err:#}");
    }

    #[test]
    fn apply_managed_overrides_is_a_no_op_without_the_default_file() {
        if default_managed_config_path().is_some_and(|path| path.exists()) {
            eprintln!("the default managed config file exists on this host: not asserted");
            return;
        }
        let mut config = Config::default();
        apply_managed_overrides(&mut config).expect("no managed config file is a no-op");
    }

    #[test]
    fn ensure_parent_dir_creates_missing_parents() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("a").join("b").join("config.toml");
        ensure_parent_dir(&target).expect("parents created");
        assert!(target.parent().unwrap().is_dir());
    }

    #[test]
    fn config_load_names_read_and_parse_failures_with_the_path() {
        let _lock = lock_test_env();
        let tmp = tempfile::tempdir().unwrap();
        let _guard = EnvVarGuard::set(
            "CODESMITH_CONFIG_PATH",
            tmp.path().join("scratch-config.toml"),
        );

        // A directory parses as an existing path but fails to read.
        let read_err =
            Config::load(Some(tmp.path().to_path_buf()), None).expect_err("read failure");
        assert!(
            read_err
                .to_string()
                .contains(&tmp.path().display().to_string())
        );

        let broken = tmp.path().join("broken.toml");
        std::fs::write(&broken, "provider = ").unwrap();
        let parse_err = Config::load(Some(broken), None).expect_err("parse failure");
        assert!(parse_err.to_string().contains("broken.toml"));
    }

    /// A `MakeWriter` whose writers all append to one shared buffer.
    #[derive(Clone, Default)]
    struct WarningBuffer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for WarningBuffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .expect("warning buffer")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl tracing_subscriber::fmt::MakeWriter<'_> for WarningBuffer {
        type Writer = Self;

        fn make_writer(&self) -> Self::Writer {
            self.clone()
        }
    }

    /// The `WARN`+ `tracing` events one synchronous call emits, as text.
    /// `with_default` installs the subscriber for this thread only: no
    /// global subscriber is replaced and nothing outlives the call.
    fn captured_warnings(run: impl FnOnce()) -> String {
        let buffer = WarningBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(buffer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, run);
        let bytes = buffer.0.lock().expect("warning buffer").clone();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[test]
    fn warn_on_misplaced_root_base_url_covers_provider_table_arm() {
        // The warning is the function's only output: each case runs
        // under a scoped subscriber and asserts on what it emitted.
        let warns = |config: &Config| {
            captured_warnings(|| config.warn_on_misplaced_root_base_url())
                .contains("is ignored for the")
        };

        // Root base_url + a non-DeepSeek provider with a per-provider
        // base_url: the provider table is consulted and the root field is
        // dead config — no warning.
        let config: Config = toml::from_str(
            r#"
            provider = "openai"
            base_url = "https://proxy.example/v1"

            [providers.openai]
            base_url = "https://per-provider.example/v1"
            "#,
        )
        .expect("config");
        assert!(
            !warns(&config),
            "a per-provider base_url wins: the root field is dead config, nothing to warn about"
        );

        // Without a per-provider base_url the same config reaches the warning.
        let warning: Config = toml::from_str(
            r#"
            provider = "openai"
            base_url = "https://proxy.example/v1"
            "#,
        )
        .expect("config");
        assert!(
            warns(&warning),
            "no per-provider base_url: the root field is silently ignored, so it must be warned about"
        );

        // DeepSeek reads the root field — no warning path.
        let deepseek: Config = toml::from_str(
            r#"
            provider = "deepseek"
            base_url = "https://api.deepseek.com"
            "#,
        )
        .expect("config");
        assert!(
            !warns(&deepseek),
            "DeepSeek reads the root field: no warning"
        );

        // No root base_url at all — early return.
        assert!(!warns(&Config::default()), "no root base_url: no warning");
    }

    #[test]
    fn validate_reads_subagent_acp_config_and_gateway_model_rule() {
        // acp external provider with a command validates; the acp closures
        // in validate() only run when the subagent table is present.
        let acp: Config = toml::from_str(
            r#"
            [subagents]
            external_provider = "acp"

            [subagents.acp]
            command = "echo"
            "#,
        )
        .expect("config");
        acp.validate().expect("acp with command is valid");

        // Custom gateway (openai + custom base_url) needs an explicit model:
        // default_text_model satisfies the third check.
        let gateway: Config = toml::from_str(
            r#"
            provider = "openai"
            default_text_model = "local-model"

            [providers.openai]
            base_url = "http://127.0.0.1:9999/v1"
            "#,
        )
        .expect("config");
        gateway
            .require_explicit_model_on_custom_gateway(None)
            .expect("explicit default_text_model satisfies the gateway rule");

        let bare_gateway: Config = toml::from_str(
            r#"
            provider = "openai"

            [providers.openai]
            base_url = "http://127.0.0.1:9999/v1"
            "#,
        )
        .expect("config");
        assert!(
            bare_gateway
                .require_explicit_model_on_custom_gateway(None)
                .is_err(),
            "a custom-gateway openai provider without any model must fail loud"
        );
    }

    #[test]
    fn active_provider_env_api_key_detects_every_builtin_provider() {
        let _lock = lock_test_env();

        // Set one env var per provider (plus the alternates) — every match
        // arm's closure then runs and finds its key.
        let cases: &[(&str, &[&str])] = &[
            ("deepseek", &["DEEPSEEK_API_KEY"]),
            ("nvidia-nim", &["NVIDIA_API_KEY", "NVIDIA_NIM_API_KEY"]),
            ("openai", &["OPENAI_API_KEY"]),
            ("atlascloud", &["ATLASCLOUD_API_KEY"]),
            (
                "wanjie-ark",
                &[
                    "WANJIE_ARK_API_KEY",
                    "WANJIE_API_KEY",
                    "WANJIE_MAAS_API_KEY",
                ],
            ),
            ("openrouter", &["OPENROUTER_API_KEY"]),
            (
                "xiaomi-mimo",
                &["XIAOMI_MIMO_API_KEY", "XIAOMI_API_KEY", "MIMO_API_KEY"],
            ),
            ("novita", &["NOVITA_API_KEY"]),
            ("fireworks", &["FIREWORKS_API_KEY"]),
            ("siliconflow", &["SILICONFLOW_API_KEY"]),
            ("moonshot", &["MOONSHOT_API_KEY", "KIMI_API_KEY"]),
            ("sglang", &["SGLANG_API_KEY"]),
            ("vllm", &["VLLM_API_KEY"]),
            ("ollama", &["OLLAMA_API_KEY"]),
            (
                "volcengine",
                &[
                    "VOLCENGINE_API_KEY",
                    "VOLCENGINE_ARK_API_KEY",
                    "ARK_API_KEY",
                ],
            ),
            ("anthropic", &["ANTHROPIC_API_KEY", "CLAUDE_API_KEY"]),
        ];
        let mut guards = Vec::new();
        for (_, vars) in cases {
            for var in *vars {
                guards.push(EnvVarGuard::set(var, "test-key"));
            }
        }
        for (provider, _) in cases {
            let config = Config {
                provider: Some(provider.to_string()),
                ..Config::default()
            };
            assert!(
                active_provider_has_env_api_key(&config),
                "{provider} must see its env key"
            );
            assert!(
                has_api_key_for(&config, config.api_provider()),
                "has_api_key_for must see {provider}'s env key"
            );
        }
        drop(guards);

        // With no env keys and no config keys, a hosted provider has none.
        let tmp = tempfile::tempdir().unwrap();
        let _home = EnvGuard::new(tmp.path());
        let config = Config {
            provider: Some("openai".to_string()),
            ..Config::default()
        };
        assert!(!active_provider_has_env_api_key(&config));
        assert!(!has_api_key_for(&config, ApiProvider::Openai));
    }

    #[test]
    fn active_provider_config_api_key_from_root_and_kimi_oauth() {
        let _lock = lock_test_env();

        // Root api_key on the deepseek provider counts.
        let config = Config {
            provider: Some("deepseek".to_string()),
            api_key: Some("sk-config".to_string()),
            ..Config::default()
        };
        assert!(active_provider_has_config_api_key(&config));

        // Sentinel (keyring-backed) values do not count as present.
        let sentinel = Config {
            provider: Some("deepseek".to_string()),
            api_key: Some(API_KEYRING_SENTINEL.to_string()),
            ..Config::default()
        };
        assert!(!active_provider_has_config_api_key(&sentinel));

        // Moonshot with kimi_oauth auth mode defers to the credential file.
        let share = tempfile::tempdir().unwrap();
        let _share = EnvVarGuard::set("KIMI_SHARE_DIR", share.path());
        let moonshot: Config = toml::from_str(
            r#"
            provider = "moonshot"

            [providers.moonshot]
            auth_mode = "kimi_oauth"
            "#,
        )
        .expect("config");
        assert!(!active_provider_has_config_api_key(&moonshot));
        assert!(!kimi_cli_credentials_present());

        std::fs::create_dir_all(share.path().join("credentials")).unwrap();
        std::fs::write(
            share.path().join("credentials").join("kimi-code.json"),
            "{}",
        )
        .unwrap();
        assert!(kimi_cli_credentials_present());
        assert!(active_provider_has_config_api_key(&moonshot));
    }

    #[test]
    fn kimi_oauth_credential_paths_and_fresh_access_token() {
        let _lock = lock_test_env();
        let share = tempfile::tempdir().unwrap();

        // KIMI_SHARE_DIR wins when set.
        let _share = EnvVarGuard::set("KIMI_SHARE_DIR", share.path());
        let path = kimi_cli_oauth_credentials_path().expect("path");
        assert_eq!(
            path,
            share.path().join("credentials").join("kimi-code.json")
        );

        // Without it, the credential lives under ~/.kimi.
        drop(_share);
        let home = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::new(home.path());
        let home_path = kimi_cli_oauth_credentials_path().expect("path");
        assert_eq!(
            home_path,
            home.path()
                .join(".kimi")
                .join("credentials")
                .join("kimi-code.json")
        );

        // Missing file → actionable error.
        assert!(kimi_cli_oauth_access_token().is_err());

        // A fresh credential returns its access token without any refresh.
        let cred_path = home_path;
        std::fs::create_dir_all(cred_path.parent().unwrap()).unwrap();
        let fresh = KimiOAuthCredential {
            access_token: Some("tok-fresh".to_string()),
            refresh_token: Some("refresh".to_string()),
            expires_at: Some(now_unix_secs().unwrap() + 3600.0),
            expires_in: None,
            scope: None,
            token_type: None,
        };
        write_kimi_oauth_credential(&cred_path, &fresh).expect("write credential");
        assert_eq!(
            kimi_cli_oauth_access_token().expect("fresh token"),
            "tok-fresh"
        );

        // A stale credential without a refresh token errors instead of
        // attempting a network refresh.
        let stale = KimiOAuthCredential {
            access_token: Some("tok-stale".to_string()),
            refresh_token: None,
            expires_at: Some(now_unix_secs().unwrap() - 3600.0),
            expires_in: None,
            scope: None,
            token_type: None,
        };
        write_kimi_oauth_credential(&cred_path, &stale).expect("write credential");
        let err = kimi_cli_oauth_access_token().expect_err("no refresh token");
        assert!(err.to_string().contains("refresh token is empty"));

        // Round-trip: what write puts on disk parses back.
        let raw = std::fs::read_to_string(&cred_path).unwrap();
        let parsed: KimiOAuthCredential = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed.access_token.as_deref(), Some("tok-stale"));
    }

    /// `[automations] max_run_record_bytes` is a plain byte count: the
    /// bundled default is 10 GiB, `0` is an explicit "keep everything", and
    /// anything that is not a non-negative integer fails to parse.
    #[test]
    fn automations_run_record_budget_defaults_to_ten_gib_and_reads_the_key() {
        let unset = Config::default();
        assert_eq!(
            unset.automation_max_run_record_bytes(),
            AUTOMATION_DEFAULT_MAX_RUN_RECORD_BYTES
        );
        assert_eq!(
            AUTOMATION_DEFAULT_MAX_RUN_RECORD_BYTES,
            10 * 1024 * 1024 * 1024
        );

        let table: AutomationsConfig =
            toml::from_str("max_run_record_bytes = 0\nmax_steps = 7\n").expect("parse");
        assert_eq!(table.max_run_record_bytes, Some(0));
        assert_eq!(table.max_steps, Some(7));
        for bad in [
            "max_run_record_bytes = \"10GiB\"",
            "max_run_record_bytes = -1",
            "max_run_record_bytes = 1.5",
        ] {
            assert!(
                toml::from_str::<AutomationsConfig>(bad).is_err(),
                "{bad} must fail loud"
            );
        }
    }
}
