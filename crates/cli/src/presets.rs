//! Applying named configuration presets to the CLI.
//!
//! A preset (see `codesmith_config::presets`) is a bundle of agent dials
//! and resource-switch baselines. This module owns the *application* of a
//! preset:
//!
//! - **startup** ([`apply_config_preset`] + [`ReplState::apply_preset_at_startup`]):
//!   preset
//!   values are folded into the loaded [`Config`] with fill-if-unset
//!   semantics — explicit user configuration (file, profile, project
//!   overlay, env, CLI) always wins. Any explicit value that differs from
//!   the selected tier marks the effective preset as `diy`.
//! - **hot switch** (`/preset <name>`, handled in the interactive command
//!   layer): the user's real-time
//!   command overrides the live session immediately; config-bound dials
//!   (index, LSP, snapshots, …) are flagged as restart-required.
//!
//! Selection precedence: `--preset` CLI > `preset` (or legacy `mode`) key
//! in config.toml > the preset persisted by the last `/preset` command >
//! the factory default `full`.

use std::fmt::Write as _;

use codesmith_config::presets::{
    MemoryLevel, PresetCatalog, PresetDefinitionToml, PresetToolsToml, canonicalize_preset_name,
    former_name_notice,
};

use crate::config::Config;

/// Fill `slot` from the preset's `value` when unset; flag a deviation
/// when the explicit value disagrees with the preset.
fn fill_bool(slot: &mut Option<bool>, value: Option<bool>, deviated: &mut bool) {
    match (&mut *slot, value) {
        (None, Some(value)) => *slot = Some(value),
        (Some(existing), Some(value)) if *existing != value => *deviated = true,
        _ => {}
    }
}

fn fill_string(slot: &mut Option<String>, value: Option<&str>, deviated: &mut bool) {
    match (&mut *slot, value) {
        (None, Some(value)) => *slot = Some(value.to_string()),
        (Some(existing), Some(value)) if existing != value => *deviated = true,
        _ => {}
    }
}

fn fill_usize(slot: &mut Option<usize>, value: Option<usize>, deviated: &mut bool) {
    match (&mut *slot, value) {
        (None, Some(value)) => *slot = Some(value),
        (Some(existing), Some(value)) if *existing != value => *deviated = true,
        _ => {}
    }
}

/// Fold a preset's config-bound dials into a loaded [`Config`] with
/// fill-if-unset semantics: only keys the user left unset are filled,
/// and any explicit value that differs from the preset flags a
/// deviation (which reports the effective preset as `diy`).
///
/// Returns whether a deviation was detected.
pub fn apply_to_config(config: &mut Config, definition: &PresetDefinitionToml) -> bool {
    let mut deviated = false;

    fill_string(
        &mut config.provider,
        definition.provider.as_deref(),
        &mut deviated,
    );
    fill_string(
        &mut config.approval_policy,
        definition.approval_policy.as_deref(),
        &mut deviated,
    );
    fill_string(
        &mut config.sandbox_mode,
        definition.sandbox_mode.as_deref(),
        &mut deviated,
    );
    fill_string(
        &mut config.reasoning_effort,
        definition.reasoning_effort.as_deref(),
        &mut deviated,
    );
    fill_usize(
        &mut config.max_subagents,
        definition.max_subagents,
        &mut deviated,
    );

    if let Some(features) = &definition.features
        && !features.is_empty()
    {
        let table = config.features.get_or_insert_with(Default::default);
        for (key, value) in features {
            match table.entries.get(key) {
                None => {
                    table.entries.insert(key.clone(), *value);
                }
                Some(&existing) if existing != *value => deviated = true,
                _ => {}
            }
        }
    }

    // Tool catalog baseline. Same materialize-only-when-defined rule as the
    // sections below: `[tools]` also carries plugin/override keys the preset
    // layer does not own.
    if definition.tools_progressive_disclosure.is_some() {
        let tools = config.tools.get_or_insert_with(Default::default);
        fill_bool(
            &mut tools.progressive_disclosure,
            definition.tools_progressive_disclosure,
            &mut deviated,
        );
    }

    // Only materialize a config section when the preset actually defines
    // one of its keys: `get_or_insert_with(Default::default)` on an unset
    // section would turn `None` into `Some(empty)`, leaking empty tables
    // into a re-persisted config.toml and defeating `is_some()`-based
    // "did the user configure this?" checks.
    if definition.index_enabled.is_some() {
        let index = config.index.get_or_insert_with(Default::default);
        fill_bool(&mut index.enabled, definition.index_enabled, &mut deviated);
    }

    if definition.lsp_enabled.is_some() || definition.lsp_include_warnings.is_some() {
        let lsp = config.lsp.get_or_insert_with(Default::default);
        fill_bool(&mut lsp.enabled, definition.lsp_enabled, &mut deviated);
        fill_bool(
            &mut lsp.include_warnings,
            definition.lsp_include_warnings,
            &mut deviated,
        );
    }

    if definition.snapshots_enabled.is_some() {
        let snapshots = config.snapshots.get_or_insert_with(Default::default);
        fill_bool(
            &mut snapshots.enabled,
            definition.snapshots_enabled,
            &mut deviated,
        );
    }

    if definition.sandbox_enabled.is_some() {
        let sandbox = config.sandbox.get_or_insert_with(Default::default);
        fill_bool(
            &mut sandbox.enabled,
            definition.sandbox_enabled,
            &mut deviated,
        );
    }

    // Resolve BOTH preset-side memory sources into one desired value
    // first (explicit keys override the derived level): feeding them
    // through fill_bool separately let a preset that sets both
    // `memory_level` and `memory_kod_enabled` compare its own two keys
    // against each other, spuriously flagging `deviated` (mislabeling the
    // tier as diy) and letting the level silently win.
    let derived = match definition.memory_level.as_deref() {
        Some(level) => match MemoryLevel::from_setting(level) {
            Some(parsed) => Some(match parsed {
                MemoryLevel::Goldfish => (Some(false), Some(false)),
                MemoryLevel::Notebook => (Some(true), Some(false)),
                MemoryLevel::Elephant => (Some(true), Some(true)),
            }),
            None => {
                // Same visibility as the other misconfiguration paths in
                // this module (canonicalize/catalog warnings).
                tracing::warn!(memory_level = %level, "invalid memory_level in preset; ignoring");
                None
            }
        },
        None => None,
    };
    let (want_enabled, want_kod) = match derived {
        Some((enabled, kod)) => (
            definition.memory_enabled.or(enabled),
            definition.memory_kod_enabled.or(kod),
        ),
        None => (definition.memory_enabled, definition.memory_kod_enabled),
    };
    if want_enabled.is_some() || want_kod.is_some() {
        let memory = config.memory.get_or_insert_with(Default::default);
        fill_bool(&mut memory.enabled, want_enabled, &mut deviated);
        fill_bool(&mut memory.kod_enabled, want_kod, &mut deviated);
    }

    fill_bool(
        &mut config.context.enabled,
        definition.context_enabled,
        &mut deviated,
    );
    fill_bool(
        &mut config.context.project_pack,
        definition.context_project_pack,
        &mut deviated,
    );

    if definition.capacity_enabled.is_some() {
        let capacity = config.capacity.get_or_insert_with(Default::default);
        fill_bool(
            &mut capacity.enabled,
            definition.capacity_enabled,
            &mut deviated,
        );
    }

    if definition.auto_cost_saving.is_some() {
        let auto = config.auto.get_or_insert_with(Default::default);
        fill_bool(
            &mut auto.cost_saving,
            definition.auto_cost_saving,
            &mut deviated,
        );
    }

    if definition.network_audit.is_some() {
        let network = config.network.get_or_insert_with(Default::default);
        fill_bool(&mut network.audit, definition.network_audit, &mut deviated);
    }

    fill_bool(
        &mut config.strict_tool_mode,
        definition.strict_tool_mode,
        &mut deviated,
    );

    deviated
}

/// A preset resolved and folded into the config at startup.
#[derive(Debug, Clone)]
pub struct AppliedPreset {
    /// Canonical preset name (aliases like `minimal` already mapped).
    pub name: String,
    /// The definition that was applied.
    pub definition: PresetDefinitionToml,
    /// Whether explicit config values deviated from the tier (`diy`).
    pub deviated: bool,
}

/// Resolve the selected preset (falling back to the factory default
/// `full`), fold its config-bound dials into `config` with fill-if-unset
/// semantics, and record the effective state on the config. Unknown
/// selections log a warning and fall back to `full` rather than failing
/// the launch. A selection naming a tier by a former name (`middle`)
/// applies the tier under its new name and says so once.
/// `workspace` is the opened workspace, or `None` when startup was not
/// allowed to read workspace-controlled input (an untrusted workspace): the
/// catalog's workspace layer — `<workspace>/.codesmith/presets/` — is then
/// skipped, exactly like the project config and `.env`, because a repository
/// must not pick this session's mode, approval posture or tool surface.
///
/// `Err` when the tier's approval policy or sandbox mode is not allowed by
/// the host's requirements: the allowlists get the last word on the folded
/// result, as they do over the CLI flags and the project overlay.
pub fn apply_config_preset(
    config: &mut Config,
    workspace: Option<&std::path::Path>,
) -> anyhow::Result<Option<AppliedPreset>> {
    let selection = match config.preset_selection().map(str::to_string) {
        Some(raw) => match canonicalize_preset_name(&raw) {
            Ok((name, Some(warning))) => {
                tracing::warn!("{warning}");
                name
            }
            Ok((name, None)) => name,
            Err(err) => {
                tracing::warn!(
                    selection = %raw,
                    error = %err,
                    "invalid preset selection; falling back to the default tier"
                );
                "full".to_string()
            }
        },
        None => "full".to_string(),
    };

    let catalog = PresetCatalog::load(workspace);
    // Stderr stays: these warnings are the only notice that a workspace
    // preset sets security dials, and the file log is not what the user is
    // watching. The `tracing` twin is the copy the file log keeps
    // (`logging::file_log`).
    for warning in &catalog.warnings {
        eprintln!("warning: {warning}");
        tracing::warn!("{warning}");
    }
    let loaded = match catalog.get_ci(&selection).cloned() {
        Some(loaded) => loaded,
        None => {
            tracing::warn!(
                preset = %selection,
                available = ?catalog.names(),
                "preset not found; falling back to the default tier"
            );
            // `full` is compiled in, so this only fails if the catalog
            // itself is broken; that case carries no preset layer.
            let Some(loaded) = catalog.get_ci("full").cloned() else {
                return Ok(None);
            };
            loaded
        }
    };
    if let Some(notice) = former_name_notice(&selection, &loaded.name) {
        tracing::warn!("{notice}");
    }
    fold(config, loaded).map(Some)
}

fn fold(
    config: &mut Config,
    loaded: codesmith_config::presets::LoadedPreset,
) -> anyhow::Result<AppliedPreset> {
    let definition = loaded.definition.clone();
    let deviated = apply_to_config(config, &definition);
    config.preset_deviated |= deviated;
    config.preset = Some(loaded.name.clone());
    // The deprecated alias is consumed: the canonical selection replaces it.
    config.mode = None;
    // A preset may set the approval policy or the sandbox mode.
    crate::config::apply_requirements(config)?;
    Ok(AppliedPreset {
        name: loaded.name,
        definition,
        deviated,
    })
}

/// The preset persisted by the last `/preset <name>` command (if any),
/// for startup selection when neither the CLI nor config.toml chose one.
pub fn persisted_selection() -> Option<String> {
    let settings = match crate::settings::Settings::load() {
        Ok(settings) => settings,
        Err(err) => {
            // A corrupt or unreadable settings file silently reset the
            // persisted selection before; warn so the reset is visible.
            tracing::warn!(
                %err,
                "could not load settings; persisted preset selection falls back to the default tier"
            );
            return None;
        }
    };
    settings
        .active_preset
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
}

/// Build a preset-definition snapshot for `/preset export <name>`: start
/// from the active definition (keeping its config-bound dials), overlay
/// the live dials the REPL tracks (mode + tool lists), and rename. This is
/// a snapshot of preset-owned state, not a full config dump.
pub fn export_definition(
    base: Option<&PresetDefinitionToml>,
    app_mode: &str,
    allowed_tools: Option<&[String]>,
    blocked_tools: Option<&[String]>,
    name: &str,
) -> PresetDefinitionToml {
    let mut definition = base.cloned().unwrap_or_default();
    definition.name = Some(name.to_string());
    definition.app_mode = Some(app_mode.to_string());
    // Only overwrite the tool lists that have live values, and keep the
    // base's `tools` untouched when neither is provided: unconditionally
    // writing `Some(..)` discarded the active preset's include/exclude
    // restrictions whenever the session tracked no tool lists.
    if allowed_tools.is_some() || blocked_tools.is_some() {
        let base_tools = definition.tools.take().unwrap_or_default();
        definition.tools = Some(PresetToolsToml {
            include: allowed_tools.map(<[String]>::to_vec).or(base_tools.include),
            exclude: blocked_tools.map(<[String]>::to_vec).or(base_tools.exclude),
        });
    }
    definition
}

/// Render the `/preset` listing: every preset with its source,
/// description, and active marker.
pub fn describe(catalog: &PresetCatalog, active: Option<&str>) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Presets (switch with /preset <name>):");
    for preset in catalog.iter() {
        let marker = if Some(preset.name.as_str()) == active {
            "← active"
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "  {:<12} [{:<8}] {} {}",
            preset.name,
            preset.source.label(),
            preset.definition.description.as_deref().unwrap_or(""),
            marker
        );
    }
    if !catalog.warnings.is_empty() {
        out.push('\n');
        for warning in &catalog.warnings {
            let _ = writeln!(out, "⚠ {warning}");
        }
    }
    out.push('\n');
    let _ = writeln!(
        out,
        "Tiers: simple < full (default) < experiment; explicit config keys always win."
    );
    let _ = writeln!(
        out,
        "`all` selects the same switches and opens the desktop UI instead of the REPL; `middle` is full's former name."
    );
    let _ = writeln!(
        out,
        "Layers: built-in < ~/.codesmith/presets/ < <workspace>/.codesmith/presets/ (later wins)."
    );
    let _ = writeln!(
        out,
        "Share a preset by committing its .toml file; /preset export writes one."
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_enabled_baseline_fills_and_explicit_config_wins() {
        let runtime_off = PresetDefinitionToml {
            sandbox_enabled: Some(false),
            ..PresetDefinitionToml::default()
        };

        // User left [sandbox] unset: the tier baseline applies, and the
        // runtime config every engine consumes reflects it.
        let mut config = Config::default();
        assert!(!apply_to_config(&mut config, &runtime_off));
        assert_eq!(
            config.sandbox.as_ref().and_then(|sandbox| sandbox.enabled),
            Some(false)
        );
        assert!(!config.sandbox_runtime_config().enabled);

        // An explicit value wins — and flags the deviation that reports the
        // effective preset as `diy`.
        let mut config: Config =
            toml::from_str("[sandbox]\nenabled = true\n").expect("test config");
        assert!(apply_to_config(&mut config, &runtime_off));
        assert!(config.sandbox_runtime_config().enabled);

        // A tier that baselines the sandbox runtime on fills it on — the
        // built-in `full` posture.
        let runtime_on = PresetDefinitionToml {
            sandbox_enabled: Some(true),
            ..PresetDefinitionToml::default()
        };
        let mut config = Config::default();
        assert!(!apply_to_config(&mut config, &runtime_on));
        assert!(config.sandbox_runtime_config().enabled);
    }

    #[test]
    fn former_name_middle_starts_on_full() {
        // A config written before the 2026-12-07 rename still names
        // `middle`: startup applies `full` under its own name, so the
        // banner, the status line and `preset show` report the tier.
        let _lock = codesmith_agent_runtime::test_support::lock_test_env();
        let tmp = tempfile::tempdir().expect("tempdir");
        let _home = codesmith_agent_runtime::test_support::EnvVarGuard::set(
            "CODESMITH_HOME",
            tmp.path().join("home"),
        );
        let mut config = Config {
            preset: Some("middle".to_string()),
            ..Config::default()
        };
        let applied = apply_config_preset(&mut config, None)
            .expect("fold")
            .expect("a preset applied");
        assert_eq!(applied.name, "full");
        assert_eq!(config.preset.as_deref(), Some("full"));
        assert_eq!(config.effective_preset(), "full");
    }

    #[test]
    fn export_definition_without_live_tool_lists_keeps_base_tools() {
        let mut base = PresetDefinitionToml {
            name: Some("all".to_string()),
            ..PresetDefinitionToml::default()
        };
        base.tools = Some(PresetToolsToml {
            include: Some(vec!["read_file".to_string()]),
            exclude: Some(vec!["exec_shell".to_string()]),
        });

        let exported = export_definition(Some(&base), "agent", None, None, "snapshot");

        // The base's restrictions survive when the session tracked no
        // tool lists — the user still relies on them.
        assert_eq!(
            exported.tools, base.tools,
            "export must not discard the base preset's tool lists"
        );
    }

    #[test]
    fn apply_to_config_does_not_materialize_unused_sections() {
        let mut config = Config::default();
        let definition = PresetDefinitionToml::default();

        assert!(!apply_to_config(&mut config, &definition));
        // Fill-if-unset must not conjure `Some(empty)` sections for keys
        // neither the preset nor the user defines.
        assert!(config.index.is_none());
        assert!(config.lsp.is_none());
        assert!(config.snapshots.is_none());
        assert!(config.sandbox.is_none());
        assert!(config.memory.is_none());
        assert!(config.capacity.is_none());
        assert!(config.auto.is_none());
        assert!(config.network.is_none());
        assert!(config.tools.is_none());
    }

    #[test]
    fn preset_baselines_progressive_disclosure_but_explicit_config_wins() {
        let mut definition = PresetDefinitionToml {
            tools_progressive_disclosure: Some(true),
            ..PresetDefinitionToml::default()
        };

        // User left the key unset: the tier's baseline applies.
        let mut config = Config::default();
        assert!(!apply_to_config(&mut config, &definition));
        assert!(config.tools_progressive_disclosure());

        // An explicit value wins — and flags the deviation that reports the
        // effective preset as `diy`.
        let mut config = Config::default();
        config.tools = Some(crate::config::ToolsConfig {
            progressive_disclosure: Some(false),
            ..Default::default()
        });
        assert!(apply_to_config(&mut config, &definition));
        assert!(!config.tools_progressive_disclosure());

        // A tier with no opinion leaves the key alone entirely.
        definition.tools_progressive_disclosure = None;
        let mut config = Config::default();
        assert!(!apply_to_config(&mut config, &definition));
        assert!(config.tools.is_none());
    }

    #[test]
    fn export_definition_overlays_live_dials_on_the_active_base() {
        let mut base = PresetDefinitionToml {
            name: Some("all".to_string()),
            app_mode: Some("agent".to_string()),
            max_subagents: Some(4),
            ..PresetDefinitionToml::default()
        };
        base.memory_level = Some("elephant".to_string());
        let allowed = vec!["exec_shell".to_string(), "read_file".to_string()];

        let exported = export_definition(Some(&base), "yolo", Some(&allowed), None, "my-setup");

        // Live dials win.
        assert_eq!(exported.name.as_deref(), Some("my-setup"));
        assert_eq!(exported.app_mode.as_deref(), Some("yolo"));
        assert_eq!(
            exported.tools.as_ref().and_then(|t| t.include.clone()),
            Some(allowed)
        );
        assert_eq!(
            exported.tools.as_ref().and_then(|t| t.exclude.clone()),
            None
        );
        // Config-bound dials carry over from the active definition.
        assert_eq!(exported.max_subagents, Some(4));
        assert_eq!(exported.memory_level.as_deref(), Some("elephant"));
    }

    #[test]
    fn export_definition_without_base_snapshots_mode_and_tools() {
        let exported = export_definition(
            None,
            "plan",
            None,
            Some(&["web_search".to_string()]),
            "solo",
        );
        assert_eq!(exported.name.as_deref(), Some("solo"));
        assert_eq!(exported.app_mode.as_deref(), Some("plan"));
        assert_eq!(
            exported.tools.as_ref().and_then(|t| t.exclude.clone()),
            Some(vec!["web_search".to_string()])
        );
        assert!(exported.tools.as_ref().is_some_and(|t| t.include.is_none()));
        // Round-trips through the preset parser.
        let body = toml::to_string_pretty(&exported).expect("serialize");
        let parsed = PresetDefinitionToml::parse_toml(&body, "fallback").expect("parse back");
        assert_eq!(parsed.app_mode.as_deref(), Some("plan"));
    }
}
