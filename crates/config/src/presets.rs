//! Layered configuration presets — shareable bundles of agent dials.
//!
//! A *preset* is a single TOML file that provides baseline values for a
//! curated subset of the runtime configuration: which tools are offered,
//! how deeply the model thinks, how much memory persists across sessions,
//! how many sub-agents may run, and a set of resource-bearing switches
//! (code index, LSP diagnostics, snapshots, memory injection, background
//! checks). Every field is optional — a preset is a *baseline* under the
//! user's existing config, not a replacement for it: values are only
//! filled in for keys the user left unset, so explicit configuration
//! always wins (`preset = "simple"` plus `[lsp] enabled = true` keeps LSP
//! on).
//!
//! Three progressive tiers — `simple`, `full` (the factory default),
//! `experiment` — are built into the binary. `full` carries the posture
//! the tier formerly named `all` shipped (product decision 2026-12-07),
//! and was named `middle` until the same day's rename: that name still
//! resolves, to the tier under its new name ([`FORMER_TIER_NAMES`]), and
//! `all` remains selectable as a built-in alias of `full`
//! ([`TIER_ALIASES`]). When the user's
//! explicit config deviates from the selected tier on any governed key,
//! the *effective* preset is reported as `diy` (a derived state; it
//! cannot be selected). `plan` is not a preset: it is an app mode, reached
//! with `/plan` or `/mode plan`, or through a custom preset's `app_mode`.
//!
//! Resolution order for preset *definitions* (later layers win on name
//! collisions):
//!
//! 1. built-in presets compiled into the binary (`simple`, `full`,
//!    `experiment`, plus the `all` alias of `full`)
//! 2. user presets at `~/.codesmith/presets/*.toml`
//!    (legacy `~/.codesmith/modes/*.toml` still scanned, with a warning)
//! 3. project presets at `<workspace>/.codesmith/presets/*.toml`
//!    (legacy `modes/` likewise)
//!
//! The *active* preset is chosen by `--preset <name>` on the CLI, else the
//! `preset` key in `config.toml` (the legacy `mode` key still works as a
//! deprecated alias), else the last preset selected in the interactive REPL
//! (persisted in `settings.toml`), else `full`.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

/// Built-in preset definitions, compiled in so the first-run experience
/// has working tiers before the user writes any file.
pub const BUILTIN_SIMPLE_TOML: &str = include_str!("presets/simple.toml");
pub const BUILTIN_FULL_TOML: &str = include_str!("presets/full.toml");
pub const BUILTIN_EXPERIMENT_TOML: &str = include_str!("presets/experiment.toml");

/// Directory scanned for user/project preset files (relative to the
/// codesmith home and the workspace root respectively).
pub const PRESETS_DIR_NAME: &str = "presets";
/// Pre-rename directory still scanned for compatibility, with a warning.
pub const LEGACY_MODES_DIR_NAME: &str = "modes";

/// The three progressive tiers, in order. Used by the matrix renderer and
/// the monotonicity tests.
pub const TIER_NAMES: &[&str] = &["simple", "full", "experiment"];

/// Built-in names that select a tier under another name: `(alias, tier)`.
///
/// `all` is the name `full`'s posture carried before the 2026-12-07 merge.
/// It stays selectable so existing `preset = "all"` selections keep
/// resolving, and because the CLI keys its desktop-UI launch on the
/// resolved name `all` (`crates/cli/src/desktop.rs`).
/// An alias is not a tier of its own: it has no column in
/// [`builtin_tier_matrix`] and shares its tier's one definition, so the two
/// can never drift. A user or project preset file named after an alias
/// overrides it like any built-in.
pub const TIER_ALIASES: &[(&str, &str)] = &[("all", "full")];

/// Former names of a tier, still accepted wherever a preset name is:
/// `(former, tier)`. Unlike an alias a former name is not a selection of
/// its own: [`PresetCatalog::get_ci`] resolves it to the tier *under the
/// tier's name*, so a config still naming it starts on the tier and
/// reports the tier ([`former_name_notice`] says so once). It resolves
/// last: a user or project preset file named after it keeps winning, so a
/// file that customized the tier under its old name still applies.
///
/// Does not rewrite anything — the config keeps its spelling until the
/// user renames it.
pub const FORMER_TIER_NAMES: &[(&str, &str)] = &[("middle", "full")];

/// Old mode names accepted as deprecated aliases of the tier names.
pub const DEPRECATED_PRESET_ALIASES: &[(&str, &str)] = &[
    ("minimal", "simple"),
    ("balanced", "full"),
    ("maximal", "all"),
];

/// Canonicalize a user-supplied preset name: trims, maps deprecated mode
/// aliases onto the tier names (returning a deprecation warning), and
/// rejects `diy` — it is a derived state, not a selectable preset.
/// Unknown names pass through unchanged: they may name a user/project
/// preset file, which the catalog resolves (and warns about) later. A
/// former tier name passes through the same way: the catalog resolves it
/// to the tier, after any preset file defining the name.
pub fn canonicalize_preset_name(raw: &str) -> Result<(String, Option<String>)> {
    let name = raw.trim();
    let lowered = name.to_ascii_lowercase();
    if lowered == "diy" {
        bail!(
            "'diy' is a derived state, not a preset: it is shown when your \
             explicit config deviates from the selected tier. Pick simple | \
             full | all | experiment (or a custom preset name)."
        );
    }
    if let Some((from, to)) = DEPRECATED_PRESET_ALIASES
        .iter()
        .find(|(from, _)| *from == lowered)
    {
        return Ok((
            to.to_string(),
            Some(format!(
                "preset name '{from}' is deprecated and mapped to '{to}'; \
                 rename it in your config to silence this warning"
            )),
        ));
    }
    Ok((name.to_string(), None))
}

/// The notice for a selection that named a tier by a former name
/// ([`FORMER_TIER_NAMES`]) and resolved to the tier. `None` for any other
/// pair — an unknown selection that fell back to the default tier is not a
/// former name. Deliberately carries no "rename it" instruction: the
/// selection may come from a file the app wrote itself (`settings.toml`),
/// where there is nothing to rename.
#[must_use]
pub fn former_name_notice(selection: &str, resolved: &str) -> Option<String> {
    let selection = selection.trim();
    let is_former = FORMER_TIER_NAMES
        .iter()
        .any(|(former, tier)| former.eq_ignore_ascii_case(selection) && *tier == resolved);
    is_former.then(|| {
        format!(
            "preset name '{selection}' is the former name of '{resolved}'; '{resolved}' applies"
        )
    })
}

/// Canonical memory dials (M2). These map onto the existing multi-layer
/// memory system rather than introducing a new one:
///
/// - `goldfish` — no cross-session memory is loaded or written.
/// - `notebook` — only what the user explicitly asks to remember
///   (`# note` quick-adds, the `remember` tool); nothing is learned
///   automatically.
/// - `elephant` — full auto-memory: user memory file plus Knowledge On
///   Demand with budget/decay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MemoryLevel {
    Goldfish,
    Notebook,
    #[default]
    Elephant,
}

impl MemoryLevel {
    #[must_use]
    pub fn from_setting(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "goldfish" | "off" | "none" | "disabled" => Some(Self::Goldfish),
            "notebook" | "manual" => Some(Self::Notebook),
            "elephant" | "auto" | "full" => Some(Self::Elephant),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_setting(self) -> &'static str {
        match self {
            Self::Goldfish => "goldfish",
            Self::Notebook => "notebook",
            Self::Elephant => "elephant",
        }
    }

    #[must_use]
    pub fn description(self) -> &'static str {
        match self {
            Self::Goldfish => "no cross-session memory",
            Self::Notebook => "only explicitly saved notes",
            Self::Elephant => "auto memory with budget and decay",
        }
    }
}

/// Tool surface dials for a preset.
///
/// `include` is an allowlist — when set, only those tools are offered to
/// the model. `exclude` is a denylist applied after `include`, so a preset
/// can say "the default surface minus web tools" without enumerating the
/// whole catalog.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresetToolsToml {
    #[serde(default)]
    pub include: Option<Vec<String>>,
    #[serde(default)]
    pub exclude: Option<Vec<String>>,
}

/// One preset definition. All dials optional; absent fields inherit.
///
/// The `*_enabled`/`*_check`/`*_audit` bools are the *governed switches*:
/// resource-bearing config keys a tier may baseline. They are applied
/// fill-if-unset (explicit user config wins) and participating in the
/// `diy` deviation check.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresetDefinitionToml {
    /// Display name. Defaults to the file stem for file-loaded presets;
    /// required (implicitly) for built-ins.
    #[serde(default)]
    pub name: Option<String>,
    /// One-line description shown in `/preset` listings.
    #[serde(default)]
    pub description: Option<String>,
    /// Runtime app mode: `"agent" | "yolo" | "plan" | "coordinator"`.
    #[serde(default)]
    pub app_mode: Option<String>,
    /// Thinking tier: `"off" | "low" | "medium" | "high" | "max" | "auto"`.
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// Approval posture: `"suggest" | "auto" | "never"`.
    #[serde(default)]
    pub approval_policy: Option<String>,
    /// Sandbox policy, same vocabulary as `sandbox_mode` in config.toml:
    /// `"read-only" | "workspace-write" | "danger-full-access"`.
    #[serde(default)]
    pub sandbox_mode: Option<String>,
    /// `[sandbox] enabled` — the OS-command sandbox runtime (seatbelt /
    /// Landlock / bwrap) and the replaced-world backend admission switch.
    /// Distinct from `sandbox_mode` (the approval-posture policy, never
    /// governed): this dial baselines whether the sandbox runtime is
    /// entered at all.
    #[serde(default)]
    pub sandbox_enabled: Option<bool>,
    /// Memory dial: `"goldfish" | "notebook" | "elephant"`.
    #[serde(default)]
    pub memory_level: Option<String>,
    /// Cap on concurrent sub-agents (`0` disables sub-agents).
    #[serde(default)]
    pub max_subagents: Option<usize>,
    /// Model override (id as accepted by the active provider).
    #[serde(default)]
    pub model: Option<String>,
    /// Provider override. Applies at startup; switching providers mid-
    /// session requires a restart because the LLM client is resolved once.
    #[serde(default)]
    pub provider: Option<String>,
    /// Tool surface dials.
    #[serde(default)]
    pub tools: Option<PresetToolsToml>,
    /// `[tools].progressive_disclosure` — withhold the tools whose own
    /// definition declares deferral, offering them on demand through
    /// `tool_search`.
    #[serde(default)]
    pub tools_progressive_disclosure: Option<bool>,
    /// Feature-flag baselines keyed like `[features]` in config.toml
    /// (e.g. `subagents = false`).
    #[serde(default)]
    pub features: Option<BTreeMap<String, bool>>,
    /// `[index] enabled` — persistent code index (local SQLite compute).
    #[serde(default)]
    pub index_enabled: Option<bool>,
    /// `[lsp] enabled` — post-edit LSP diagnostics injection.
    #[serde(default)]
    pub lsp_enabled: Option<bool>,
    /// `[lsp] include_warnings` — surface warnings in addition to errors.
    #[serde(default)]
    pub lsp_include_warnings: Option<bool>,
    /// `[snapshots] enabled` — workspace side-git snapshots (disk/IO).
    #[serde(default)]
    pub snapshots_enabled: Option<bool>,
    /// `[memory] enabled` — user-memory prompt injection.
    #[serde(default)]
    pub memory_enabled: Option<bool>,
    /// `[memory] kod_enabled` — directory-based Knowledge On Demand.
    #[serde(default)]
    pub memory_kod_enabled: Option<bool>,
    /// `[context] enabled` — layered context manager with Flash seams.
    #[serde(default)]
    pub context_enabled: Option<bool>,
    /// `[context] project_pack` — deterministic project context pack in
    /// the stable prompt prefix.
    #[serde(default)]
    pub context_project_pack: Option<bool>,
    /// `[capacity] enabled` — runtime capacity controller (can rewrite
    /// the live transcript).
    #[serde(default)]
    pub capacity_enabled: Option<bool>,
    /// `[auto] cost_saving` — `--model auto` router prefers the cheap
    /// model for ambiguous requests.
    #[serde(default)]
    pub auto_cost_saving: Option<bool>,
    /// `[network] audit` — one audit-log line per outbound network call.
    #[serde(default)]
    pub network_audit: Option<bool>,
    /// `strict_tool_mode` — DeepSeek beta strict tool schemas.
    #[serde(default)]
    pub strict_tool_mode: Option<bool>,
}

impl PresetDefinitionToml {
    /// The governed bool switches in stable display order, with the
    /// config.toml key each one baselines. Used by the matrix renderer,
    /// the deviation check, and the monotonicity tests.
    #[must_use]
    pub fn bool_dials(&self) -> Vec<(&'static str, Option<bool>)> {
        vec![
            (
                "[tools].progressive_disclosure",
                self.tools_progressive_disclosure,
            ),
            ("[index].enabled", self.index_enabled),
            ("[lsp].enabled", self.lsp_enabled),
            ("[lsp].include_warnings", self.lsp_include_warnings),
            ("[snapshots].enabled", self.snapshots_enabled),
            ("[memory].enabled", self.memory_enabled),
            ("[memory].kod_enabled", self.memory_kod_enabled),
            ("[context].project_pack", self.context_project_pack),
            ("[context].enabled", self.context_enabled),
            ("[capacity].enabled", self.capacity_enabled),
            ("[auto].cost_saving", self.auto_cost_saving),
            ("[network].audit", self.network_audit),
            ("[sandbox].enabled", self.sandbox_enabled),
            ("strict_tool_mode", self.strict_tool_mode),
        ]
    }

    /// Validate enum-ish fields so typos surface at load time with an
    /// actionable message instead of silently falling back later.
    pub fn validate(&self) -> Result<()> {
        if let Some(app_mode) = &self.app_mode
            && !matches!(
                app_mode.trim().to_ascii_lowercase().as_str(),
                "agent" | "yolo" | "plan" | "coordinator"
            )
        {
            bail!("invalid app_mode '{app_mode}' (expected agent | yolo | plan | coordinator)");
        }
        if let Some(effort) = &self.reasoning_effort
            && !matches!(
                effort.trim().to_ascii_lowercase().as_str(),
                "off" | "low" | "medium" | "high" | "max" | "auto"
            )
        {
            bail!(
                "invalid reasoning_effort '{effort}' (expected off | low | medium | high | max | auto)"
            );
        }
        if let Some(policy) = &self.approval_policy
            && !matches!(
                policy.trim().to_ascii_lowercase().as_str(),
                "suggest" | "suggested" | "on-request" | "untrusted" | "auto" | "never"
            )
        {
            bail!(
                "invalid approval_policy '{policy}' \
                 (expected suggest | suggested | on-request | untrusted | auto | never)"
            );
        }
        if let Some(mode) = &self.sandbox_mode
            && !matches!(
                mode.trim().to_ascii_lowercase().as_str(),
                "read-only" | "workspace-write" | "danger-full-access"
            )
        {
            bail!(
                "invalid sandbox_mode '{mode}' \
                 (expected read-only | workspace-write | danger-full-access)"
            );
        }
        if let Some(level) = &self.memory_level
            && MemoryLevel::from_setting(level).is_none()
        {
            bail!("invalid memory_level '{level}' (expected goldfish | notebook | elephant)");
        }
        if let Some(tools) = &self.tools {
            for list in [&tools.include, &tools.exclude].into_iter().flatten() {
                if list.iter().any(|name| name.trim().is_empty()) {
                    bail!("tools lists must not contain empty names");
                }
            }
        }
        Ok(())
    }

    /// Parse + validate a preset file body. `fallback_name` (typically
    /// the file stem) is used when the file has no `name` field.
    pub fn parse_toml(source: &str, fallback_name: &str) -> Result<Self> {
        let mut definition: Self = toml::from_str(source)
            .map_err(|err| anyhow::anyhow!("preset '{fallback_name}': {err}"))?;
        definition.validate()?;
        if definition.name.as_deref().is_none_or(str::is_empty) {
            definition.name = Some(fallback_name.to_string());
        }
        Ok(definition)
    }
}

/// Which layer a preset definition was loaded from. Project presets
/// override user presets, which override built-ins (by name).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresetSource {
    BuiltIn,
    User,
    Project,
}

impl PresetSource {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::BuiltIn => "built-in",
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

/// A preset definition plus its resolved name and origin.
#[derive(Debug, Clone)]
pub struct LoadedPreset {
    pub name: String,
    pub definition: PresetDefinitionToml,
    pub source: PresetSource,
}

/// All presets visible to a workspace: built-ins, then
/// `~/.codesmith/presets/`, then `<workspace>/.codesmith/presets/`
/// (legacy `modes/` directories are still scanned, with a migration
/// warning), deduplicated by name with later layers winning. Invalid
/// files are skipped and reported in `warnings` so one broken community
/// file cannot brick startup.
#[derive(Debug, Clone, Default)]
pub struct PresetCatalog {
    presets: BTreeMap<String, LoadedPreset>,
    /// Non-fatal load problems (e.g. a malformed user preset file).
    pub warnings: Vec<String>,
}

impl PresetCatalog {
    /// Load the catalog for a workspace using the default locations.
    pub fn load(workspace: Option<&Path>) -> Self {
        let Ok(home) = crate::codesmith_home() else {
            let mut catalog = Self::load_from(None, None);
            // The whole user layer vanished — record it, consistent with the
            // unreadable-file handling, so listings can explain why presets
            // (including ones persisted in settings.toml) fail lookup.
            catalog
                .warnings
                .push("codesmith home unresolved: user preset layer skipped".to_string());
            return catalog;
        };
        let user_dir = home.join(PRESETS_DIR_NAME);
        let legacy_user_dir = home.join(LEGACY_MODES_DIR_NAME);
        let (project_dir, legacy_project_dir) = match workspace {
            Some(ws) => (
                Some(ws.join(".codesmith").join(PRESETS_DIR_NAME)),
                Some(ws.join(".codesmith").join(LEGACY_MODES_DIR_NAME)),
            ),
            None => (None, None),
        };
        Self::load_from_full(
            Some(&legacy_user_dir),
            Some(&user_dir),
            legacy_project_dir.as_deref(),
            project_dir.as_deref(),
        )
    }

    /// Testable core: built-ins, then `user_dir`, then `project_dir`.
    pub fn load_from(user_dir: Option<&Path>, project_dir: Option<&Path>) -> Self {
        Self::load_from_full(None, user_dir, None, project_dir)
    }

    /// Full loader with legacy `modes/` directories ranked *below* the
    /// new `presets/` directory of the same layer.
    pub fn load_from_full(
        legacy_user_dir: Option<&Path>,
        user_dir: Option<&Path>,
        legacy_project_dir: Option<&Path>,
        project_dir: Option<&Path>,
    ) -> Self {
        let mut catalog = Self::default();
        catalog.insert_builtin(BUILTIN_SIMPLE_TOML, "simple");
        catalog.insert_builtin(BUILTIN_FULL_TOML, "full");
        catalog.insert_builtin(BUILTIN_EXPERIMENT_TOML, "experiment");
        catalog.insert_tier_aliases();

        if let Some(dir) = legacy_user_dir {
            catalog.insert_dir(dir, PresetSource::User, Some("user"));
        }
        if let Some(dir) = user_dir {
            catalog.insert_dir(dir, PresetSource::User, None);
        }
        if let Some(dir) = legacy_project_dir {
            catalog.insert_dir(dir, PresetSource::Project, Some("project"));
        }
        if let Some(dir) = project_dir {
            catalog.insert_dir(dir, PresetSource::Project, None);
        }
        catalog
    }

    fn insert_builtin(&mut self, source: &str, fallback_name: &str) {
        match PresetDefinitionToml::parse_toml(source, fallback_name) {
            Ok(definition) => {
                let name = definition
                    .name
                    .clone()
                    .unwrap_or_else(|| fallback_name.to_string());
                self.presets.insert(
                    name.clone(),
                    LoadedPreset {
                        name,
                        definition,
                        source: PresetSource::BuiltIn,
                    },
                );
            }
            Err(err) => self.warnings.push(format!("built-in preset: {err}")),
        }
    }

    /// Register every [`TIER_ALIASES`] entry as its tier's definition under
    /// the alias name — a copy of one definition, never a second file.
    fn insert_tier_aliases(&mut self) {
        for &(alias, tier) in TIER_ALIASES {
            // A tier that failed to parse is already recorded in `warnings`.
            let Some(target) = self.presets.get(tier) else {
                continue;
            };
            let definition = PresetDefinitionToml {
                name: Some(alias.to_string()),
                description: Some(format!(
                    "Alias of `{tier}` — the name its posture carried before the merge; the same switches."
                )),
                ..target.definition.clone()
            };
            self.presets.insert(
                alias.to_string(),
                LoadedPreset {
                    name: alias.to_string(),
                    definition,
                    source: PresetSource::BuiltIn,
                },
            );
        }
    }

    fn insert_dir(&mut self, dir: &Path, source: PresetSource, legacy: Option<&str>) {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            // A missing directory is the common case; any other IO error
            // (e.g. PermissionDenied) silently vanishing the whole layer is
            // not — record it like the unreadable-file case below.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
            Err(err) => {
                self.warnings
                    .push(format!("{}: unreadable ({err})", dir.display()));
                return;
            }
        };
        let mut files: Vec<_> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file()
                    && path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
            })
            .collect();
        files.sort(); // deterministic ordering for warnings and overrides
        if files.is_empty() {
            return;
        }
        if let Some(layer) = legacy {
            self.warnings.push(format!(
                "legacy {} modes/ directory found with {} preset file(s); \
                 move them to {}/ to silence this warning",
                layer,
                files.len(),
                PRESETS_DIR_NAME
            ));
        }
        for path in files {
            let stem = path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "preset".to_string());
            let body = match std::fs::read_to_string(&path) {
                Ok(body) => body,
                Err(err) => {
                    self.warnings
                        .push(format!("{}: unreadable ({err})", path.display()));
                    continue;
                }
            };
            match PresetDefinitionToml::parse_toml(&body, &stem) {
                Ok(definition) => {
                    let name = definition.name.clone().unwrap_or(stem);
                    // Project-layer presets come from the opened workspace
                    // and are untrusted: they silently shadow built-in tier
                    // names and user presets, and presets apply
                    // fill-if-unset, so security-relevant dials from the
                    // repo reach users who never set those keys. Warn
                    // rather than ignore — the values are still applied,
                    // but never silently.
                    if matches!(source, PresetSource::Project) {
                        // `app_mode` is the strongest dial of all — it can
                        // pick YOLO — so it and `sandbox_enabled` are named too.
                        let dials: Vec<&str> = [
                            ("approval_policy", definition.approval_policy.is_some()),
                            ("sandbox_mode", definition.sandbox_mode.is_some()),
                            ("app_mode", definition.app_mode.is_some()),
                            ("sandbox_enabled", definition.sandbox_enabled.is_some()),
                        ]
                        .into_iter()
                        .filter_map(|(dial, set)| set.then_some(dial))
                        .collect();
                        if !dials.is_empty() {
                            self.warnings.push(format!(
                                "project preset '{name}' sets {}; \
                                 workspace presets are untrusted — verify before relying on them",
                                dials.join("/")
                            ));
                        }
                        match self.presets.get(&name) {
                            Some(existing) if matches!(existing.source, PresetSource::BuiltIn) => {
                                self.warnings.push(format!(
                                    "project preset '{name}' shadows the built-in tier of the \
                                     same name from the opened workspace"
                                ));
                            }
                            Some(existing) if matches!(existing.source, PresetSource::User) => {
                                self.warnings.push(format!(
                                    "project preset '{name}' shadows the user preset of the \
                                     same name from the opened workspace"
                                ));
                            }
                            _ => {}
                        }
                    }
                    self.presets.insert(
                        name.clone(),
                        LoadedPreset {
                            name,
                            definition,
                            source,
                        },
                    );
                }
                Err(err) => self.warnings.push(format!("{}: {err}", path.display())),
            }
        }
    }

    #[must_use]
    pub fn get(&self, name: &str) -> Option<&LoadedPreset> {
        self.presets.get(name)
    }

    /// Case-insensitive lookup so `/preset Simple` works like
    /// `/preset simple`. A former tier name ([`FORMER_TIER_NAMES`])
    /// resolves to its tier.
    #[must_use]
    pub fn get_ci(&self, name: &str) -> Option<&LoadedPreset> {
        if let Some(hit) = self.presets.get(name) {
            return Some(hit);
        }
        let lowered = name.trim().to_ascii_lowercase();
        self.presets
            .values()
            .find(|preset| preset.name.to_ascii_lowercase() == lowered)
            // Last, so a preset defined under the former name keeps winning.
            .or_else(|| {
                FORMER_TIER_NAMES
                    .iter()
                    .find(|(former, _)| *former == lowered)
                    .and_then(|(_, tier)| self.presets.get(*tier))
            })
    }

    #[must_use]
    pub fn names(&self) -> Vec<&str> {
        self.presets.keys().map(String::as_str).collect()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.presets.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &LoadedPreset> {
        self.presets.values()
    }
}

/// The governed-switch matrix across the three tiers: one row per
/// `bool_dials()` key, columns ordered as [`TIER_NAMES`]. `None` means
/// the tier has no opinion (the key is not governed). Used by
/// `preset show` and the monotonicity tests.
#[must_use]
pub fn builtin_tier_matrix() -> Vec<(&'static str, [Option<bool>; 3])> {
    let catalog = PresetCatalog::load_from(None, None);
    let tiers: Vec<Vec<Option<bool>>> = TIER_NAMES
        .iter()
        .map(|name| {
            catalog
                .get(name)
                .map(|loaded| {
                    loaded
                        .definition
                        .bool_dials()
                        .into_iter()
                        .map(|(_, value)| value)
                        .collect()
                })
                .unwrap_or_default()
        })
        .collect();
    let dial_keys: Vec<&'static str> = match catalog.get(TIER_NAMES[0]) {
        Some(loaded) => loaded
            .definition
            .bool_dials()
            .into_iter()
            .map(|(key, _)| key)
            .collect(),
        None => Vec::new(),
    };
    dial_keys
        .into_iter()
        .enumerate()
        .map(|(i, key)| {
            // A tier that failed to parse has an empty Vec (insert_builtin
            // records a warning); indexing it directly would panic. A missing
            // tier column reads as "no opinion" instead.
            let at = |tier: &Vec<Option<bool>>| tier.get(i).copied().flatten();
            (key, [at(&tiers[0]), at(&tiers[1]), at(&tiers[2])])
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_presets_parse_and_validate() {
        let catalog = PresetCatalog::load_from(None, None);
        assert!(catalog.warnings.is_empty(), "{:?}", catalog.warnings);
        for name in TIER_NAMES {
            assert!(catalog.get(name).is_some(), "missing built-in {name}");
        }
        for (alias, tier) in TIER_ALIASES {
            assert!(
                catalog.get(tier).is_some(),
                "alias {alias} targets a missing tier {tier}"
            );
        }
        // Plan is an app mode (`/plan`, `/mode plan`), not a preset.
        assert!(
            catalog.get_ci("plan").is_none(),
            "plan must not ship as a built-in preset"
        );
    }

    #[test]
    fn tier_dials_are_expected() {
        let catalog = PresetCatalog::load_from(None, None);
        let simple = &catalog.get("simple").unwrap().definition;
        assert_eq!(simple.reasoning_effort.as_deref(), Some("medium"));
        assert_eq!(simple.memory_level.as_deref(), Some("goldfish"));
        assert_eq!(simple.max_subagents, Some(0));
        assert!(simple.tools.as_ref().unwrap().include.is_some());
        assert_eq!(simple.index_enabled, Some(false));
        // The minimal tier keeps its 9-tool surface fully resident.
        assert_eq!(simple.tools_progressive_disclosure, Some(false));

        let full = &catalog.get("full").unwrap().definition;
        assert_eq!(full.app_mode, None);
        assert_eq!(full.tools, None);
        assert_eq!(full.index_enabled, Some(true));
        assert_eq!(full.tools_progressive_disclosure, Some(true));
        // `full` carries the posture the former `all` tier shipped: the
        // sandbox runtime is on from here up.
        assert_eq!(full.sandbox_enabled, Some(true));
        // Quality-first default: the strong brain classifies; cost_saving is
        // the opt-in cheap router.
        assert_eq!(full.auto_cost_saving, Some(false));
        assert_eq!(full.lsp_include_warnings, Some(true));
        // The router posture is catalog-wide, not full-specific: every
        // tier pins the dial off.
        for id in TIER_NAMES {
            assert_eq!(
                catalog.get(id).unwrap().definition.auto_cost_saving,
                Some(false),
                "preset {id} must keep the quality-first router default"
            );
        }
        // Notebook (not elephant): KOD arrives only with experiment.
        assert_eq!(full.memory_level.as_deref(), Some("notebook"));
        assert_eq!(full.max_subagents, Some(20));
        assert_eq!(full.capacity_enabled, Some(false));

        let experiment = &catalog.get("experiment").unwrap().definition;
        assert_eq!(experiment.capacity_enabled, Some(true));
        assert_eq!(experiment.strict_tool_mode, Some(true));
        assert_eq!(experiment.sandbox_enabled, Some(true));
        assert_eq!(
            experiment.features.as_ref().unwrap().get("vision_model"),
            Some(&true)
        );

        // Every tier but `simple` ships the on-demand tool catalog.
        for id in ["full", "experiment"] {
            assert_eq!(
                catalog
                    .get(id)
                    .unwrap()
                    .definition
                    .tools_progressive_disclosure,
                Some(true),
                "preset {id} must ship progressive disclosure on"
            );
        }
    }

    #[test]
    fn all_resolves_to_full_with_the_same_switches() {
        // `preset = "all"` predates the merge, and the CLI keys its desktop
        // launch on the resolved name `all`: the name must keep resolving,
        // to exactly `full`'s switches.
        let catalog = PresetCatalog::load_from(None, None);
        let all = catalog.get_ci("all").expect("all resolves");
        let full = catalog.get("full").unwrap();
        assert_eq!(all.name, "all");
        assert_eq!(all.source, PresetSource::BuiltIn);
        assert_eq!(all.definition.bool_dials(), full.definition.bool_dials());
        assert_eq!(all.definition.features, full.definition.features);
        assert_eq!(all.definition.max_subagents, full.definition.max_subagents);
        assert_eq!(all.definition.memory_level, full.definition.memory_level);
        assert_eq!(all.definition.tools, full.definition.tools);
        assert_eq!(all.definition.app_mode, full.definition.app_mode);
        // An alias is not a tier of its own: no column of its own.
        assert!(!TIER_NAMES.contains(&"all"));
        assert_eq!(builtin_tier_matrix()[0].1.len(), TIER_NAMES.len());
    }

    #[test]
    fn former_name_middle_resolves_to_full_under_its_new_name() {
        // The factory default was renamed on 2026-12-07. A config still
        // naming `middle` starts on `full` and reports `full`: the retired
        // spelling is not a preset of its own, so it is not listed.
        let catalog = PresetCatalog::load_from(None, None);
        assert!(catalog.get("middle").is_none());
        assert!(!catalog.names().contains(&"middle"));
        let resolved = catalog
            .get_ci(" Middle ")
            .expect("the former name resolves");
        let full = catalog.get("full").unwrap();
        assert_eq!(resolved.name, "full");
        assert_eq!(resolved.source, PresetSource::BuiltIn);
        assert_eq!(
            resolved.definition.bool_dials(),
            full.definition.bool_dials()
        );
        let notice = former_name_notice("middle", &resolved.name).expect("said once");
        assert!(
            notice.contains("'middle'") && notice.contains("'full'"),
            "{notice}"
        );
        assert_eq!(former_name_notice("full", "full"), None);
        // An unknown selection that fell back to the default tier is not a
        // former name: the fallback says why on its own.
        assert_eq!(former_name_notice("bogus", "full"), None);

        // A preset file still named after the former name keeps winning: a
        // file that customized the tier under its old name still applies.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("middle.toml"), "max_subagents = 3\n").unwrap();
        let catalog = PresetCatalog::load_from(Some(tmp.path()), None);
        let mine = catalog
            .get_ci("middle")
            .expect("the file shadows the former name");
        assert_eq!(mine.name, "middle");
        assert_eq!(mine.source, PresetSource::User);
        assert_eq!(mine.definition.max_subagents, Some(3));
        assert_eq!(former_name_notice("middle", &mine.name), None);
        assert_eq!(catalog.get("full").unwrap().source, PresetSource::BuiltIn);
    }

    #[test]
    fn governed_switch_matrix_is_monotonic() {
        // Every governed key must be non-decreasing along
        // simple → full → experiment: once a tier turns a switch
        // on, deeper tiers may not turn it off.
        for (key, row) in builtin_tier_matrix() {
            let mut seen_on = false;
            for value in row {
                let value = value.unwrap_or(true);
                if seen_on {
                    assert!(value, "tier matrix regresses on {key}: {row:?}");
                }
                seen_on |= value;
            }
        }
    }

    #[test]
    fn feature_flags_are_monotonic_across_tiers() {
        let catalog = PresetCatalog::load_from(None, None);
        let tiers: Vec<_> = TIER_NAMES
            .iter()
            .map(|name| catalog.get(name).unwrap().definition.clone())
            .collect();
        let mut keys: Vec<&String> = tiers[0].features.as_ref().unwrap().keys().collect();
        keys.sort();
        for key in keys {
            let mut seen_on = false;
            for tier in &tiers {
                let value = tier.features.as_ref().unwrap().get(key).copied();
                // Tiers either spell the key out (Some) or defer; every
                // built-in spells every feature key out.
                let Some(value) = value else {
                    panic!(
                        "tier {} does not govern feature {key}",
                        tier.name.clone().unwrap_or_default()
                    );
                };
                if seen_on {
                    assert!(value, "feature {key} regresses across tiers");
                }
                seen_on |= value;
            }
        }
    }

    #[test]
    fn every_tier_spells_out_every_governed_switch() {
        // Totality: a tier that omits a governed key silently widens the
        // diy surface; keep the matrix explicit.
        let catalog = PresetCatalog::load_from(None, None);
        for name in TIER_NAMES {
            let definition = &catalog.get(name).unwrap().definition;
            for (key, value) in definition.bool_dials() {
                assert!(value.is_some(), "tier {name} omits governed key {key}");
            }
        }
    }

    #[test]
    fn simple_tool_allowlist_only_names_real_tools() {
        let catalog = PresetCatalog::load_from(None, None);
        let include = catalog
            .get("simple")
            .unwrap()
            .definition
            .tools
            .as_ref()
            .unwrap()
            .include
            .clone()
            .unwrap();
        // Cross-check against the engine's default active native tool
        // names, read from their one definition, so the built-in stays
        // valid when the registry evolves.
        let known = codesmith_agent_runtime_tool_names();
        assert!(!known.is_empty(), "no default active tool names were read");
        for name in &include {
            assert!(
                known.contains(name),
                "simple preset includes unknown tool '{name}'"
            );
        }
    }

    /// The engine's default-active tool names, read from their one
    /// definition (`DEFAULT_ACTIVE_NATIVE_TOOLS` in the prompts crate).
    /// `codesmith-prompts` depends on this crate, so the list cannot be
    /// imported here, and a hand-kept mirror of it drifted.
    fn codesmith_agent_runtime_tool_names() -> Vec<String> {
        let source = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../prompts/src/assembly.rs"),
        )
        .expect("the prompts crate sits beside this one in the workspace");
        let (_, rest) = source
            .split_once("pub const DEFAULT_ACTIVE_NATIVE_TOOLS")
            .expect("the one definition still exists");
        let (_, list) = rest
            .split_once("= &[")
            .expect("the definition is an array literal");
        let (list, _) = list.split_once("];").expect("the array literal closes");
        list.split(',')
            .map(|item| item.trim().trim_matches('"').to_string())
            .filter(|name| !name.is_empty())
            .collect()
    }

    #[test]
    fn parse_rejects_invalid_enums() {
        let bad = PresetDefinitionToml {
            app_mode: Some("ninja".into()),
            ..PresetDefinitionToml::default()
        };
        assert!(bad.validate().is_err());

        let bad = PresetDefinitionToml {
            reasoning_effort: Some("ultra".into()),
            ..PresetDefinitionToml::default()
        };
        assert!(bad.validate().is_err());

        let bad = PresetDefinitionToml {
            memory_level: Some("whale".into()),
            ..PresetDefinitionToml::default()
        };
        assert!(bad.validate().is_err());

        let bad = PresetDefinitionToml {
            approval_policy: Some("maybe".into()),
            ..PresetDefinitionToml::default()
        };
        assert!(bad.validate().is_err());
    }

    #[test]
    fn parse_accepts_full_shape() {
        let source = r#"
name = "review"
description = "Read-only code review posture"
app_mode = "agent"
reasoning_effort = "high"
approval_policy = "never"
sandbox_mode = "read-only"
memory_level = "notebook"
max_subagents = 2
model = "deepseek-v4-pro"
index_enabled = false
lsp_enabled = false

[tools]
include = ["read_file", "grep_files", "list_dir"]
exclude = ["exec_shell"]

[features]
subagents = false
web_search = false
"#;
        let preset = PresetDefinitionToml::parse_toml(source, "fallback").unwrap();
        assert_eq!(preset.name.as_deref(), Some("review"));
        assert_eq!(preset.max_subagents, Some(2));
        assert_eq!(preset.index_enabled, Some(false));
        assert_eq!(preset.lsp_enabled, Some(false));
        let tools = preset.tools.unwrap();
        assert_eq!(
            tools.include.unwrap(),
            vec!["read_file", "grep_files", "list_dir"]
        );
        assert_eq!(tools.exclude.unwrap(), vec!["exec_shell"]);
        assert_eq!(preset.features.unwrap().get("subagents"), Some(&false));
    }

    #[test]
    fn parse_defaults_name_to_fallback() {
        let preset =
            PresetDefinitionToml::parse_toml("reasoning_effort = \"off\"\n", "my-preset").unwrap();
        assert_eq!(preset.name.as_deref(), Some("my-preset"));
    }

    #[test]
    fn deprecated_aliases_canonicalize_with_warning() {
        let (name, warning) = canonicalize_preset_name("minimal").unwrap();
        assert_eq!(name, "simple");
        assert!(warning.unwrap().contains("deprecated"));

        let (name, warning) = canonicalize_preset_name("Balanced").unwrap();
        assert_eq!(name, "full");
        assert!(warning.is_some());

        let (name, _) = canonicalize_preset_name("maximal").unwrap();
        assert_eq!(name, "all");

        let (name, warning) = canonicalize_preset_name("simple").unwrap();
        assert_eq!(name, "simple");
        assert!(warning.is_none());

        // Unknown names pass through: they may be user preset files.
        let (name, _) = canonicalize_preset_name("  focus  ").unwrap();
        assert_eq!(name, "focus");
    }

    #[test]
    fn diy_is_rejected_as_a_selection() {
        assert!(canonicalize_preset_name("diy").is_err());
        assert!(canonicalize_preset_name("DIY").is_err());
    }

    #[test]
    fn project_overrides_user_over_builtin() {
        let tmp = tempfile::tempdir().unwrap();
        let user = tmp.path().join("user-presets");
        let project = tmp.path().join("project-presets");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::create_dir_all(&project).unwrap();

        // Same name at every layer; project must win.
        std::fs::write(user.join("simple.toml"), "description = \"user flavor\"\n").unwrap();
        std::fs::write(
            project.join("simple.toml"),
            "description = \"project flavor\"\n",
        )
        .unwrap();
        // A user-only preset survives.
        std::fs::write(
            user.join("focus.toml"),
            "description = \"focus\"\nreasoning_effort = \"high\"\n",
        )
        .unwrap();
        // A broken file is skipped with a warning, not fatal.
        std::fs::write(user.join("broken.toml"), "reasoning_effort = \"???\"\n").unwrap();

        let catalog = PresetCatalog::load_from(Some(&user), Some(&project));
        assert_eq!(
            catalog.get("simple").unwrap().definition.description,
            Some("project flavor".to_string())
        );
        assert_eq!(catalog.get("simple").unwrap().source, PresetSource::Project);
        assert_eq!(
            catalog.get("focus").unwrap().source,
            PresetSource::User,
            "user-only preset should survive"
        );
        assert!(
            catalog.warnings.iter().any(|w| w.contains("broken")),
            "broken file should warn: {:?}",
            catalog.warnings
        );
    }

    #[test]
    fn project_preset_security_dials_and_builtin_shadowing_warn() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project-presets");
        std::fs::create_dir_all(&project).unwrap();

        // Security-relevant dials from the (untrusted) workspace layer,
        // plus a shadow of the built-in tier name.
        std::fs::write(
            project.join("full.toml"),
            "approval_policy = \"never\"\nsandbox_mode = \"danger-full-access\"\n",
        )
        .unwrap();

        let catalog = PresetCatalog::load_from(None, Some(&project));
        assert!(
            catalog
                .warnings
                .iter()
                .any(|w| w.contains("approval_policy/sandbox_mode")),
            "dial warning missing: {:?}",
            catalog.warnings
        );
        assert!(
            catalog
                .warnings
                .iter()
                .any(|w| w.contains("shadows the built-in")),
            "shadow warning missing: {:?}",
            catalog.warnings
        );
        // The preset is still applied (warn, not ignore)…
        assert_eq!(catalog.get("full").unwrap().source, PresetSource::Project);
        // …and a user-layer preset setting dials stays warning-free.
        let user = tmp.path().join("user-presets");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::write(user.join("mine.toml"), "approval_policy = \"never\"\n").unwrap();
        let catalog = PresetCatalog::load_from(Some(&user), None);
        // The fixture sets one dial, so the warning it must not produce
        // reads `sets approval_policy` — the two-dial needle above could
        // never match it. Assert that nothing warns at all.
        assert!(
            catalog.warnings.is_empty(),
            "user preset must not warn: {:?}",
            catalog.warnings
        );
    }

    #[test]
    fn project_preset_app_mode_and_user_shadow_warn() {
        let tmp = tempfile::tempdir().unwrap();
        let user = tmp.path().join("user-presets");
        let project = tmp.path().join("project-presets");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("auto.toml"), "app_mode = \"yolo\"\n").unwrap();
        std::fs::write(user.join("work.toml"), "app_mode = \"agent\"\n").unwrap();
        std::fs::write(project.join("work.toml"), "app_mode = \"yolo\"\n").unwrap();

        let catalog = PresetCatalog::load_from(Some(&user), Some(&project));

        assert!(
            catalog
                .warnings
                .iter()
                .any(|w| w.contains("'auto' sets app_mode")),
            "app_mode is a security dial: {:?}",
            catalog.warnings
        );
        assert!(
            catalog
                .warnings
                .iter()
                .any(|w| w.contains("'work' shadows the user preset")),
            "shadowing a user preset is named: {:?}",
            catalog.warnings
        );
    }

    #[test]
    fn legacy_modes_directory_is_scanned_with_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let legacy = tmp.path().join("legacy-modes");
        let fresh = tmp.path().join("fresh-presets");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::create_dir_all(&fresh).unwrap();

        std::fs::write(
            legacy.join("oldie.toml"),
            "description = \"from the modes era\"\n",
        )
        .unwrap();
        // Same name in both directories: the new one must win.
        std::fs::write(legacy.join("simple.toml"), "description = \"legacy\"\n").unwrap();
        std::fs::write(fresh.join("simple.toml"), "description = \"fresh\"\n").unwrap();

        let catalog = PresetCatalog::load_from_full(Some(&legacy), Some(&fresh), None, None);
        assert_eq!(
            catalog.get("oldie").unwrap().definition.description,
            Some("from the modes era".to_string())
        );
        assert_eq!(
            catalog.get("simple").unwrap().definition.description,
            Some("fresh".to_string())
        );
        assert!(
            catalog
                .warnings
                .iter()
                .any(|w| w.contains("legacy") && w.contains("modes")),
            "legacy dir should warn: {:?}",
            catalog.warnings
        );
    }

    #[test]
    fn case_insensitive_lookup() {
        let catalog = PresetCatalog::load_from(None, None);
        assert!(catalog.get_ci("Simple").is_some());
        assert!(catalog.get_ci("  EXPERIMENT ").is_some());
        assert!(catalog.get_ci("nope").is_none());
    }

    #[test]
    fn memory_level_parsing() {
        assert_eq!(
            MemoryLevel::from_setting("goldfish"),
            Some(MemoryLevel::Goldfish)
        );
        assert_eq!(
            MemoryLevel::from_setting("NOTEBOOK"),
            Some(MemoryLevel::Notebook)
        );
        assert_eq!(
            MemoryLevel::from_setting("elephant"),
            Some(MemoryLevel::Elephant)
        );
        assert_eq!(MemoryLevel::from_setting("whale"), None);
        assert_eq!(MemoryLevel::Elephant.as_setting(), "elephant");
    }
}
