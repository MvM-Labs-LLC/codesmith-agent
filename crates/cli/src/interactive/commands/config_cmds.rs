//! Configuration commands for the REPL — port of the non-view half of
//! `commands/config.rs`. The TUI's config editor view and the
//! `/statusline`/`/theme` pickers degrade to notes: the REPL status line
//! is fixed and theming is the terminal's own palette.
//!
//! Known limitation: `/config <key> <value> --save` and `/sandbox <mode>
//! --save` are synchronous handlers that take the config-file lock on the
//! runtime thread — a short local write, or up to the lock's timeout while
//! another process holds it.

use colored::Colorize;

use super::ReplState;
use crate::app_state::ReasoningEffort;
use crate::settings::Settings;
use codesmith_agent_runtime::mode::ApprovalMode;
use codesmith_agent_runtime::ops::Op;

/// `/config` — show the settings summary or the config file path.
pub fn show_config(state: &ReplState) {
    println!("{}", "configuration".bold());
    match crate::config::default_config_path() {
        Some(path) => println!("  config file:     {}", path.display()),
        None => println!("  config file:     (could not resolve home)"),
    }
    match Settings::load() {
        Ok(settings) => {
            println!("{}", settings.display(state.ui_locale));
        }
        Err(err) => println!("{} failed to load settings: {err}", "✗".red()),
    }
    println!(
        "{}",
        "usage: /config <key> <value> [--save] sets a value; /config <key> shows it".dimmed()
    );
}

/// `/config <key> [value] [--save|-s]`
pub fn config_command(state: &mut ReplState, arg: &str) {
    let raw = arg.trim();
    if raw.is_empty() {
        show_config(state);
        return;
    }
    let parts: Vec<&str> = raw.splitn(2, ' ').collect();
    if parts.len() == 1 {
        show_single_setting(state, parts[0]);
        return;
    }
    // The persist flag is a whitespace-delimited word, not a string suffix:
    // suffix matching corrupted values that legitimately ended in " -s" and
    // mis-parsed `/config key --save` (the flag itself became the value).
    let mut words: Vec<&str> = parts[1].split_whitespace().collect();
    let persist = matches!(words.last(), Some(&"--save") | Some(&"-s"));
    if persist {
        words.pop();
    }
    let value = words.join(" ");
    if value.is_empty() {
        // `/config key --save` with no value is a read, not a set.
        show_single_setting(state, parts[0]);
        return;
    }
    set_config_value(state, parts[0], &value, persist);
}

fn show_single_setting(state: &ReplState, key: &str) {
    let key = key.to_ascii_lowercase();
    let value = match key.as_str() {
        "model" => Some(if state.auto_model {
            format!("auto (last: {})", state.model_display_label())
        } else {
            state.model.clone()
        }),
        "approval_mode" | "approval" => Some(state.approval_mode.label().to_string()),
        "mcp_config_path" | "mcp" => Some(state.mcp_config_path.display().to_string()),
        "reasoning_effort" | "effort" => Some(state.reasoning_effort_display_label()),
        "show_thinking" | "thinking" => Some(state.show_thinking.to_string()),
        "is_simple" | "simple" => Some(state.is_simple.to_string()),
        "status_icons" | "icons" => Some(state.settings.status_icons.summary()),
        "editor_mode" | "composer_vim_mode" => Some(state.settings.composer_vim_mode.clone()),
        "preset" | "mode" => Some(
            state
                .active_preset
                .clone()
                .unwrap_or_else(|| "(none)".to_string()),
        ),
        _ => None,
    };
    match value {
        Some(value) => println!("{key} = {value}"),
        None => println!(
            "{} unknown key {key:?} — /settings lists everything; appearance keys are set via the config file",
            "✗".red()
        ),
    }
}

/// Set a config value. The REPL-meaningful keys apply live; appearance
/// keys persist (with --save) but have no live effect in line mode.
pub fn set_config_value(state: &mut ReplState, key: &str, value: &str, persist: bool) {
    let key = key.to_ascii_lowercase();
    match key.as_str() {
        "model" => {
            println!(
                "{} use /model {value} — the dedicated command handles auto-routing",
                "→".cyan()
            );
        }
        "approval_mode" | "approval" => match ApprovalMode::from_config_value(value) {
            Some(mode) => {
                state.approval_mode = mode;
                println!("approval_mode = {}", mode.label());
            }
            None => println!(
                "{} invalid approval_mode — use auto, suggest/on-request/untrusted, never/deny",
                "✗".red()
            ),
        },
        "show_thinking" | "thinking" => match parse_bool(value) {
            Some(next) => {
                state.show_thinking = next;
                if persist {
                    persist_setting_string("show_thinking", &next.to_string());
                }
                println!("show_thinking = {next}");
            }
            None => println!("{} expected true/false", "✗".red()),
        },
        "is_simple" | "simple" => match parse_bool(value) {
            Some(next) => {
                state.is_simple = next;
                if persist {
                    persist_setting_string("is_simple", &next.to_string());
                }
                println!("is_simple = {next}");
            }
            None => println!("{} expected true/false", "✗".red()),
        },
        "locale" | "language" => {
            let tag = value.trim();
            // `normalize_configured_locale` is the parser the startup path
            // trusts (it accepts `auto`/`system` and known tags, rejects the
            // rest); reverse-engineering validity from the resolved locale
            // rejected valid settings on English machines.
            match crate::localization::normalize_configured_locale(tag) {
                Some(normalized) => {
                    if persist {
                        persist_setting_string("locale", normalized);
                    }
                    println!("locale = {normalized} (applies fully on restart)");
                }
                None => println!(
                    "{} unknown locale {tag:?} — try auto, en, zh-Hans, zh-Hant, hi, es-419",
                    "✗".red()
                ),
            }
        }
        "mcp_config_path" | "mcp" => {
            if value.trim().is_empty() {
                println!("{} mcp_config_path cannot be empty", "✗".red());
                return;
            }
            state.mcp_config_path = std::path::PathBuf::from(expand_tilde(value));
            if persist {
                match crate::interactive::commands::auto_route::persist_root_string_key(
                    state.config_path.as_deref(),
                    "mcp_config_path",
                    value,
                ) {
                    Ok(path) => println!(
                        "mcp_config_path = {} (saved to {}; restart required for the MCP tool pool)",
                        state.mcp_config_path.display(),
                        path.display()
                    ),
                    Err(err) => println!("{} failed to save: {err}", "✗".red()),
                }
            } else {
                println!(
                    "mcp_config_path = {} (session only; restart required for the MCP tool pool)",
                    state.mcp_config_path.display()
                );
            }
        }
        "base_url" => {
            if value.trim().is_empty() {
                println!("{} base_url cannot be empty", "✗".red());
                return;
            }
            match crate::interactive::commands::auto_route::persist_root_string_key(
                state.config_path.as_deref(),
                "base_url",
                value,
            ) {
                Ok(path) => println!("base_url = {value} (saved to {})", path.display()),
                Err(err) => println!("{} failed to save: {err}", "✗".red()),
            }
            println!(
                "{}",
                "restart and re-open your session for the new base URL".dimmed()
            );
        }
        "preset" | "mode" => {
            println!(
                "{} use /preset {value} — the dedicated command handles tiers",
                "→".cyan()
            );
        }
        "editor_mode" | "composer_vim_mode" => {
            let mode = match value.trim().to_ascii_lowercase().as_str() {
                "vim" | "vi" => "vim",
                "emacs" | "normal" | "default" => "normal",
                other => {
                    println!(
                        "{} unknown editor mode {other:?} — usage: /config editor_mode vim|normal",
                        "✗".red()
                    );
                    return;
                }
            };
            state.settings.composer_vim_mode = mode.to_string();
            if persist {
                persist_setting_string("composer_vim_mode", mode);
            }
            println!(
                "editor mode = {mode} (the prompt is rebuilt at the next line{}).",
                if persist {
                    ""
                } else {
                    "; add --save to keep it"
                }
            );
        }
        "reasoning_effort" | "effort" => {
            let Some(effort) = ReasoningEffort::from_setting(value) else {
                println!(
                    "{} unknown effort {value:?} — usage: /config reasoning_effort off|low|medium|high|auto|max",
                    "✗".red(),
                );
                return;
            };
            state.reasoning_effort = effort;
            state.update_model_compaction_budget();
            if persist {
                // Canonical form, matching `/effort`: the raw input may spell
                // the tier in any case, and settings.toml holds one spelling.
                persist_setting_string("reasoning_effort", effort.as_setting());
            }
            println!("reasoning_effort = {}", effort.short_label());
        }
        _ if key.starts_with("status_icons.") => {
            let slot = &key["status_icons.".len()..];
            // An empty value is a read above, so hiding a glyph needs a
            // word: `off` (or its aliases) means "no glyph".
            let next = match value.trim().to_ascii_lowercase().as_str() {
                "off" | "none" | "hide" | "-" => String::new(),
                _ => value.to_string(),
            };
            let field = match slot {
                "context" => &mut state.settings.status_icons.context,
                "mode" => &mut state.settings.status_icons.mode,
                "agents" => &mut state.settings.status_icons.agents,
                "effort" => &mut state.settings.status_icons.effort,
                _ => {
                    println!(
                        "{} unknown status icon slot {slot:?} — use context, mode, agents, or effort",
                        "✗".red()
                    );
                    return;
                }
            };
            *field = next;
            if persist {
                persist_setting_string(&format!("status_icons.{slot}"), field.as_str());
            }
            println!(
                "status_icons.{slot} = {:?} (applies at the next prompt{})",
                field,
                if persist {
                    ""
                } else {
                    "; add --save to keep it"
                }
            );
        }
        _ => {
            // A closed list of root keys `/config` may persist verbatim:
            // it keeps typos out of config.toml and stops an unknown key
            // (e.g. `models`, `network`) from replacing a table section
            // with a plain string on the next save.
            const PERSISTABLE_ROOT_KEYS: &[&str] = &[
                "api_key",
                "base_url",
                "default_text_model",
                "custom_provider",
                "model",
                "auth_mode",
                "output_mode",
                "log_level",
                "preset",
                "approval_policy",
                "sandbox_mode",
                "mode",
            ];
            if !PERSISTABLE_ROOT_KEYS.contains(&key.as_str()) {
                println!(
                    "{} unknown key {key:?} — /settings lists everything; edit config.toml for the rest",
                    "✗".red()
                );
                return;
            }
            // Known-but-not-live keys: persist verbatim when asked.
            if persist {
                match crate::interactive::commands::auto_route::persist_root_string_key(
                    state.config_path.as_deref(),
                    &key,
                    value,
                ) {
                    Ok(path) => println!(
                        "{key} = {value} (saved to {}; appearance keys have no live effect in the REPL)",
                        path.display()
                    ),
                    Err(err) => println!("{} failed to save: {err}", "✗".red()),
                }
            } else {
                println!(
                    "{} {key} is not live-settable in the REPL; append --save to persist it to config.toml",
                    "✗".red()
                );
            }
        }
    }
}

/// `/settings` — the full settings dump.
pub fn show_settings(state: &ReplState) {
    show_config(state);
}

/// `/verbose [on|off]` — thinking detail toggle. The REPL does not stream
/// thinking deltas; the flag still governs what the engine records.
pub fn verbose(state: &mut ReplState, arg: Option<&str>) {
    let next = match arg.map(str::trim).filter(|s| !s.is_empty()) {
        None => !state.show_thinking,
        Some(raw) => match raw.to_ascii_lowercase().as_str() {
            "on" | "true" | "1" | "yes" => true,
            "off" | "false" | "0" | "no" => false,
            "toggle" => !state.show_thinking,
            _ => {
                println!("{} usage: /verbose [on|off]", "✗".red());
                return;
            }
        },
    };
    state.show_thinking = next;
    println!(
        "{}",
        format!("show_thinking = {next} (the REPL does not stream thinking deltas live)").dimmed()
    );
}

/// `/trust` — workspace trust state and per-path allowlist.
pub fn trust(state: &mut ReplState, arg: Option<&str>) {
    let raw = arg.map(str::trim).unwrap_or("");
    let mut parts = raw.splitn(2, char::is_whitespace);
    let sub = parts.next().unwrap_or_default().to_lowercase();
    let rest = parts.next().map(str::trim).unwrap_or("");
    let workspace = state.workspace.clone();

    match sub.as_str() {
        "" | "status" | "list" => trust_status(&workspace, state.trust_mode, sub == "list"),
        "on" | "enable" | "yes" | "y" => {
            state.trust_mode = true;
            println!(
                "{}",
                "workspace trust enabled — file tools can read/write any path. Use /trust off to revert; prefer /trust add <path> for a narrower opt-in".yellow()
            );
        }
        "off" | "disable" | "no" | "n" => {
            state.trust_mode = false;
            println!("workspace trust disabled.");
        }
        "add" => trust_add(&workspace, rest),
        "remove" | "rm" | "del" | "delete" => trust_remove(&workspace, rest),
        other => println!(
            "{} unknown /trust action `{other}` — use /trust, /trust on|off, /trust add <path>, /trust remove <path>",
            "✗".red()
        ),
    }
}

fn trust_status(workspace: &std::path::Path, trust_mode: bool, force_paths: bool) {
    let trust = crate::workspace_trust::WorkspaceTrust::load_for(workspace);
    println!(
        "workspace trust mode: {}",
        if trust_mode { "enabled" } else { "disabled" }
    );
    if trust.paths().is_empty() {
        if force_paths {
            println!("no external paths trusted from this workspace.");
        } else {
            println!("no external paths trusted yet — /trust add <path> to allow a directory.");
        }
    } else {
        println!("trusted external paths ({}):", trust.paths().len());
        for path in trust.paths() {
            println!("  • {}", path.display());
        }
    }
}

fn trust_add(workspace: &std::path::Path, raw: &str) {
    if raw.is_empty() {
        println!("{} usage: /trust add <path>", "✗".red());
        return;
    }
    let path = std::path::PathBuf::from(expand_tilde(raw));
    if !path.exists() {
        println!(
            "{} path not found: {} — supply an existing directory or file",
            "✗".red(),
            path.display()
        );
        return;
    }
    match crate::workspace_trust::add(workspace, &path) {
        Ok(stored) => println!(
            "added to trust list for this workspace: {}",
            stored.display()
        ),
        Err(err) => println!("{} failed to update trust list: {err}", "✗".red()),
    }
}

fn trust_remove(workspace: &std::path::Path, raw: &str) {
    if raw.is_empty() {
        println!("{} usage: /trust remove <path>", "✗".red());
        return;
    }
    let path = std::path::PathBuf::from(expand_tilde(raw));
    match crate::workspace_trust::remove(workspace, &path) {
        Ok(true) => println!("removed from trust list: {}", path.display()),
        Ok(false) => println!("not in trust list: {}", path.display()),
        Err(err) => println!("{} failed to update trust list: {err}", "✗".red()),
    }
}

/// `/slop` — the slop ledger (#2127).
pub fn slop(arg: Option<&str>) {
    let arg = arg.map(str::trim).unwrap_or("");
    let Ok(ledger) = crate::slop_ledger::SlopLedger::load() else {
        println!("{} failed to load slop ledger", "✗".red());
        return;
    };
    match arg {
        "" => println!("{}", ledger.summary()),
        "query" | "q" => {
            if ledger.is_empty() {
                println!("slop ledger is empty.");
                return;
            }
            for entry in ledger.query(&Default::default()) {
                println!(
                    "[{}] {} ({:?} | {:?}) — {}",
                    crate::slop_ledger::short_id(&entry.id),
                    entry.bucket.as_str(),
                    entry.severity,
                    entry.status,
                    entry.title
                );
            }
        }
        "export" | "e" => println!("{}", ledger.export_markdown(None, None)),
        other => println!(
            "{} unknown /slop action '{other}' — use /slop, /slop query, or /slop export",
            "✗".red()
        ),
    }
}

/// `/lsp` — LSP status (the TUI version also restarted diagnostics).
pub fn lsp(state: &ReplState) {
    println!(
        "lsp: {}",
        if state.lsp_enabled {
            "enabled"
        } else {
            "disabled"
        }
    );
    match state.config.lsp.as_ref() {
        Some(config) => {
            println!(
                "  configured servers: {}",
                config
                    .servers
                    .as_ref()
                    .map_or(0, std::collections::HashMap::len)
            );
            println!(
                "{}",
                "restart the session for LSP configuration changes".dimmed()
            );
        }
        None => println!("  no [lsp] section in config.toml — using defaults"),
    }
}

/// `/keybindings` — the active key table: the compiled-in defaults plus
/// whatever `~/.codesmith/keybindings.toml` remapped (marked `*`). The
/// rebindable `app.*` action ids are listed in `interactive::keymap`.
pub fn keybindings() {
    println!("{}", "keyboard shortcuts:".bold());
    println!("{}", crate::interactive::bindings::help_panel().dimmed());
}

/// `/effort [low|medium|high|max|auto|off|status]` — the reasoning-effort
/// tier, which `/config reasoning_effort` also sets.
///
/// `max` is session-only, as in Claude Code: it is the most expensive stop
/// on the ring and every other stop persists to settings.toml.
pub fn effort(state: &mut ReplState, arg: Option<&str>) {
    let Some(value) = arg.map(str::trim).filter(|v| !v.is_empty()) else {
        println!("effort: {}", state.reasoning_effort_display_label());
        return;
    };
    let value = value.to_ascii_lowercase();
    if value == "status" {
        println!("effort: {}", state.reasoning_effort_display_label());
        return;
    }
    let accepted = ["off", "low", "medium", "high", "max", "auto"];
    if !accepted.contains(&value.as_str()) {
        println!(
            "{} unknown effort {value:?} — usage: /effort {}",
            "✗".red(),
            accepted.join("|")
        );
        return;
    }
    let effort =
        ReasoningEffort::from_setting(&value).expect("value validated against `accepted` above");
    state.reasoning_effort = effort;
    state.update_model_compaction_budget();
    if effort == ReasoningEffort::Max {
        println!(
            "effort = {} (this session only — /effort persists every other level)",
            effort.short_label()
        );
        return;
    }
    persist_setting_string("reasoning_effort", effort.as_setting());
    println!("effort = {}", effort.short_label());
}

/// `/autocompact [auto|<tokens>]` — the auto-compaction window.
///
/// `auto` returns the model-derived threshold; a size (`500k`, `250000`)
/// pins it for the session. Claude Code's 500k-style shorthand is accepted
/// so a value can be typed the way it is documented.
pub async fn autocompact(state: &mut ReplState, arg: Option<&str>) {
    let Some(value) = arg.map(str::trim).filter(|v| !v.is_empty()) else {
        println!(
            "autocompact: {} (threshold {}{})",
            if state.auto_compact { "on" } else { "off" },
            state.compact_threshold,
            if state.auto_compact {
                String::new()
            } else {
                " — compaction is disabled".to_string()
            }
        );
        return;
    };
    if value.eq_ignore_ascii_case("auto") {
        state.update_model_compaction_budget();
        state.auto_compact = true;
        apply_compaction(state).await;
        persist_setting_string("auto_compact", "true");
        println!(
            "autocompact: on, window back to the model default ({} tokens)",
            state.compact_threshold
        );
        return;
    }
    match parse_token_size(value) {
        Some(tokens) => {
            state.compact_threshold = tokens;
            state.auto_compact = true;
            apply_compaction(state).await;
            println!("autocompact: on, window pinned at {tokens} tokens (this session)");
        }
        None => println!(
            "{} unknown window {value:?} — usage: /autocompact auto|<tokens> (500k, 250000)",
            "✗".red()
        ),
    }
}

/// Push the current compaction settings into the running engine.
///
/// Both failure modes are surfaced: a dropped `SetCompaction` or a missing
/// engine would otherwise leave the running engine on the old window while
/// the caller printed success. Model switches call this after `SetModel` so
/// `compaction.model` and `token_threshold` follow the new model too.
pub(crate) async fn apply_compaction(state: &ReplState) {
    let config = state.compaction_config();
    match state.engine() {
        Ok(engine) => {
            if let Err(err) = engine.send(Op::SetCompaction { config }).await {
                println!(
                    "{}",
                    format!(
                        "warning: could not push the new compaction window to the engine: {err}"
                    )
                    .yellow()
                );
            }
        }
        Err(err) => println!(
            "{}",
            format!("warning: engine unavailable — the window applies to the next session: {err}")
                .yellow()
        ),
    }
}

/// `500k` / `2m` / `250000` — Claude Code's size shorthand.
fn parse_token_size(value: &str) -> Option<usize> {
    let lowered = value.trim().to_ascii_lowercase();
    let (digits, scale) = match lowered.strip_suffix('k') {
        Some(head) => (head, 1_000usize),
        None => match lowered.strip_suffix('m') {
            Some(head) => (head, 1_000_000),
            None => (lowered.as_str(), 1),
        },
    };
    digits
        .trim()
        .parse::<usize>()
        .ok()?
        .checked_mul(scale)
        // A zero window pins every turn over-budget while `auto_compact` is
        // forced on — a degenerate value, not a small one.
        .filter(|tokens| *tokens > 0)
}

/// `/sandbox [on|off|status|read-only|workspace-write|danger-full-access|external-sandbox]`.
///
/// The sandbox policy is chosen when the engine is built, so a change here
/// is stored (and persisted with `--save`) and takes effect for the next
/// engine — a restart. `/status` always names the mode in force now.
pub fn sandbox(state: &mut ReplState, arg: Option<&str>, persist: bool) {
    let current = state
        .config
        .sandbox_mode
        .clone()
        .unwrap_or_else(|| "(default)".to_string());
    let Some(value) = arg.map(str::trim).filter(|v| !v.is_empty()) else {
        println!("sandbox: {current}");
        return;
    };
    let requested = value.to_ascii_lowercase();
    let mode = match requested.as_str() {
        "status" => {
            println!("sandbox: {current}");
            return;
        }
        "on" => "workspace-write",
        "off" => "danger-full-access",
        other => other,
    };
    if !matches!(
        mode,
        "read-only" | "workspace-write" | "danger-full-access" | "external-sandbox"
    ) {
        println!(
            "{} unknown sandbox mode {value:?} — on|off|read-only|workspace-write|danger-full-access|external-sandbox",
            "✗".red()
        );
        return;
    }
    let changed = state.config.sandbox_mode.as_deref() != Some(mode);
    state.config.sandbox_mode = Some(mode.to_string());
    if persist {
        match super::auto_route::persist_root_string_key(
            state.config_path.as_deref(),
            "sandbox_mode",
            mode,
        ) {
            Ok(path) => println!("  saved to {}", path.display()),
            Err(err) => println!("{} could not save sandbox_mode: {err}", "✗".red()),
        }
    }
    // The unconfined notice is unconditional: `off` maps to fully unconfined
    // execution, and warning only when the stored value changed stayed silent
    // for a persisted mode and for `/sandbox status`.
    if mode == "danger-full-access" {
        println!(
            "{}",
            "warning: commands will run unconfined outside the sandbox".yellow()
        );
    }
    if changed {
        println!("sandbox = {mode} (applies from the next engine; add --save to keep it)");
    } else {
        println!("sandbox = {mode} (unchanged)");
    }
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "on" | "1" | "yes" => Some(true),
        "false" | "off" | "0" | "no" => Some(false),
        _ => None,
    }
}

/// Persist `[<section>] <key> = <bool>` in config.toml.
///
/// Same shape as [`super::auto_route::persist_root_string_key`] — parse,
/// set, serialize — which means the same trade-off: comments in the file are
/// not preserved by this class of edit. That is pre-existing behaviour for
/// config writes from the REPL, not a new loss introduced here.
pub(crate) fn persist_section_bool(
    config_path: Option<&std::path::Path>,
    section: &str,
    key: &str,
    value: bool,
) -> anyhow::Result<std::path::PathBuf> {
    use anyhow::Context;

    let path = super::auto_route::config_toml_path(config_path)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // The lock every other config.toml writer takes: without it this
    // read-modify-write could interleave with a locked one, and the last
    // rename silently dropped a side's keys.
    codesmith_agent_runtime::settings_file::with_settings_lock(&path, || {
        let mut doc: toml::Value = if path.exists() {
            toml::from_str(&std::fs::read_to_string(&path)?)
                .with_context(|| format!("failed to parse config at {}", path.display()))?
        } else {
            toml::Value::Table(toml::value::Table::new())
        };
        let root = doc
            .as_table_mut()
            .context("config.toml root must be a table")?;
        let table = root
            .entry(section.to_string())
            .or_insert_with(|| toml::Value::Table(toml::value::Table::new()))
            .as_table_mut()
            .with_context(|| format!("[{section}] in config.toml must be a table"))?;
        table.insert(key.to_string(), toml::Value::Boolean(value));
        let body = toml::to_string_pretty(&doc).context("failed to serialize config.toml")?;
        codesmith_agent_runtime::utils::write_atomic(&path, body.as_bytes())
            .with_context(|| format!("failed to write config at {}", path.display()))
    })?;
    Ok(path)
}

/// Persist an `Option<String>` settings key; `None` clears it.
///
/// A companion to [`persist_setting_string`] for the keys whose absent state
/// is meaningful (`prompt_color` follows the theme, `statusline_command` is
/// off), where writing an empty string would be a different value.
pub(crate) fn persist_setting(key: &str, value: Option<&str>) {
    match Settings::load() {
        Ok(mut settings) => {
            match key {
                "prompt_color" => settings.prompt_color = value.map(str::to_string),
                "statusline_command" => settings.statusline_command = value.map(str::to_string),
                _ => {}
            }
            if let Err(err) = settings.save() {
                println!("{} could not persist {key}: {err}", "✗".red());
            }
        }
        Err(err) => println!("{} could not load settings: {err}", "✗".red()),
    }
}

pub(crate) fn persist_setting_string(key: &str, value: &str) {
    match Settings::load() {
        Ok(mut settings) => {
            match key {
                "show_thinking" => settings.show_thinking = value == "true",
                "is_simple" => settings.is_simple = value == "true",
                "locale" => settings.locale = value.to_string(),
                "reasoning_effort" => settings.reasoning_effort = Some(value.to_string()),
                "composer_vim_mode" => settings.composer_vim_mode = value.to_string(),
                "auto_compact" => settings.auto_compact = value == "true",
                "theme" => settings.theme = value.to_string(),
                "status_icons.context" => settings.status_icons.context = value.to_string(),
                "status_icons.mode" => settings.status_icons.mode = value.to_string(),
                "status_icons.agents" => settings.status_icons.agents = value.to_string(),
                "status_icons.effort" => settings.status_icons.effort = value.to_string(),
                _ => {}
            }
            if let Err(err) = settings.save() {
                println!("{} could not persist {key}: {err}", "✗".red());
            }
        }
        Err(err) => println!(
            "{} could not load settings to persist {key}: {err}",
            "✗".red()
        ),
    }
}

fn expand_tilde(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest).to_string_lossy().into_owned();
    } else if raw == "~"
        && let Some(home) = dirs::home_dir()
    {
        return home.to_string_lossy().into_owned();
    }
    raw.to_string()
}

#[cfg(test)]
mod tests {
    // Async tests hold the test-env mutex (via ScratchEnv) across awaits.
    #![allow(clippy::await_holding_lock)]

    use super::*;
    use codesmith_agent_runtime::test_support::{EnvVarGuard, lock_test_env};

    fn test_repl_state() -> ReplState {
        let options = crate::app_state::InteractiveOptions {
            load_project_presets: false,
            model: "test-model".to_string(),
            workspace: std::env::temp_dir(),
            config_path: None,
            config_profile: None,
            allow_shell: false,
            max_subagents: 2,
            skills_dir: std::env::temp_dir(),
            memory_path: std::env::temp_dir().join("memory.md"),
            mcp_config_path: std::env::temp_dir().join("mcp.json"),
            use_memory: false,
            start_in_agent_mode: true,
            yolo: false,
            resume_session_id: None,
            initial_input: None,
        };
        ReplState::new(options, &crate::config::Config::default())
    }

    /// Redirect CODESMITH_CONFIG_PATH (settings.toml + config.toml writes)
    /// and CODESMITH_HOME (trust store) into a scratch dir. Every test that
    /// can reach a persist path must hold the env lock for the whole test.
    struct ScratchEnv {
        // Field order is load-bearing: the guards restore the variables
        // while `_lock` is still held; the scratch dir goes last.
        _home_guard: EnvVarGuard,
        _config_guard: EnvVarGuard,
        _lock: std::sync::MutexGuard<'static, ()>,
        _home: tempfile::TempDir,
    }

    fn scratch_env() -> ScratchEnv {
        let lock = lock_test_env();
        let home = tempfile::tempdir().expect("tempdir");
        let codesmith_home = home.path().join(".codesmith");
        std::fs::create_dir_all(&codesmith_home).expect("create codesmith home");
        let home_guard = EnvVarGuard::set("CODESMITH_HOME", &codesmith_home);
        let config_guard =
            EnvVarGuard::set("CODESMITH_CONFIG_PATH", codesmith_home.join("config.toml"));
        ScratchEnv {
            _home_guard: home_guard,
            _config_guard: config_guard,
            _lock: lock,
            _home: home,
        }
    }

    #[test]
    fn token_sizes_accept_claude_codes_shorthand() {
        assert_eq!(parse_token_size("500k"), Some(500_000));
        assert_eq!(parse_token_size("2m"), Some(2_000_000));
        assert_eq!(parse_token_size("250000"), Some(250_000));
        assert_eq!(parse_token_size(" 12K "), Some(12_000));
        assert_eq!(parse_token_size(""), None);
        assert_eq!(parse_token_size("lots"), None);
        // Overflow is a refusal, not a silent wrap.
        assert_eq!(parse_token_size("99999999999999m"), None);
        // A zero window would pin every turn over-budget.
        assert_eq!(parse_token_size("0"), None);
        assert_eq!(parse_token_size("0k"), None);
    }

    #[test]
    fn parse_bool_accepts_words_and_digits() {
        assert_eq!(parse_bool(" true "), Some(true));
        assert_eq!(parse_bool("ON"), Some(true));
        assert_eq!(parse_bool("1"), Some(true));
        assert_eq!(parse_bool("no"), Some(false));
        assert_eq!(parse_bool("0"), Some(false));
        assert_eq!(parse_bool("maybe"), None);
    }

    #[test]
    fn expand_tilde_resolves_home_prefixes() {
        let _env = scratch_env();
        let home = dirs::home_dir().expect("home");
        assert_eq!(
            std::path::PathBuf::from(expand_tilde("~/skills")),
            home.join("skills")
        );
        assert_eq!(std::path::PathBuf::from(expand_tilde("~")), home);
        assert_eq!(expand_tilde("/abs/path"), "/abs/path");
    }

    #[test]
    fn show_config_and_settings_render_on_a_fresh_environment() {
        let _env = scratch_env();
        let state = test_repl_state();
        show_config(&state);
        show_settings(&state);
        lsp(&state);
        keybindings();
    }

    #[test]
    fn config_command_routes_reads_and_sets() {
        let _env = scratch_env();
        let mut state = test_repl_state();
        // Settings::default() ships show_thinking=true; pin a known start.
        state.show_thinking = false;

        config_command(&mut state, ""); // → summary
        config_command(&mut state, "model"); // single key read
        config_command(&mut state, "MODEL");
        config_command(&mut state, "no_such_key");
        config_command(&mut state, "mcp"); // alias read
        config_command(&mut state, "effort");
        config_command(&mut state, "preset");
        config_command(&mut state, "thinking --save"); // flag with no value → read

        let approval_before = state.approval_mode;
        config_command(&mut state, "approval_mode never-deny-junk"); // invalid value
        assert_eq!(
            state.approval_mode, approval_before,
            "an invalid approval value must not change the mode"
        );
        config_command(&mut state, "approval on-request");
        config_command(&mut state, "thinking maybe"); // invalid bool
        assert!(!state.show_thinking);
        config_command(&mut state, "thinking on");
        assert!(state.show_thinking);
        config_command(&mut state, "simple true");
        assert!(state.is_simple);
        config_command(&mut state, "locale zh-Hans");
        config_command(&mut state, "locale klingon"); // rejected
        config_command(&mut state, "mcp /tmp/other-mcp.json");
        assert_eq!(
            state.mcp_config_path,
            std::path::PathBuf::from("/tmp/other-mcp.json")
        );
        set_config_value(&mut state, "mcp_config_path", "  ", false); // empty refused
        config_command(&mut state, "editor_mode vim");
        assert_eq!(state.settings.composer_vim_mode, "vim");
        config_command(&mut state, "composer_vim_mode normal");
        assert_eq!(state.settings.composer_vim_mode, "normal");
        config_command(&mut state, "editor_mode wordstar"); // unknown mode
        config_command(&mut state, "effort turbo"); // unknown effort
        config_command(&mut state, "effort high");
        assert_eq!(state.reasoning_effort, ReasoningEffort::High);
        config_command(&mut state, "model gpt-x"); // routed to /model
        config_command(&mut state, "preset middle"); // routed to /preset
        config_command(&mut state, "bogus_key value"); // unknown key
        config_command(&mut state, "log_level debug"); // persistable, not live
    }

    #[test]
    fn config_status_icons_set_clear_and_reject_unknown_slots() {
        let _env = scratch_env();
        let mut state = test_repl_state();
        config_command(&mut state, "status_icons.context ◐");
        assert_eq!(state.settings.status_icons.context, "◐");
        config_command(&mut state, "status_icons.mode off");
        assert_eq!(state.settings.status_icons.mode, "");
        config_command(&mut state, "status_icons.bogus x"); // unknown slot
        config_command(&mut state, "status_icons.agents ⋔");
        assert_eq!(state.settings.status_icons.agents, "⋔");
    }

    #[test]
    fn persist_setting_string_writes_the_scratch_settings_file() {
        let _env = scratch_env();
        let _state = test_repl_state();
        persist_setting_string("show_thinking", "true");
        let settings = Settings::load().expect("settings reload");
        assert!(settings.show_thinking);
        persist_setting_string("locale", "zh-Hans");
        assert_eq!(Settings::load().expect("reload").locale, "zh-Hans");

        persist_setting("prompt_color", Some("cyan"));
        assert_eq!(
            Settings::load().expect("reload").prompt_color.as_deref(),
            Some("cyan")
        );
        persist_setting("prompt_color", None);
        assert_eq!(Settings::load().expect("reload").prompt_color, None);

        persist_section_bool(None, "flags", "beta", true).expect("section write");
        let config_path =
            crate::interactive::commands::auto_route::config_toml_path(None).expect("path");
        let body = std::fs::read_to_string(config_path).expect("config written");
        assert!(
            body.contains("beta = true"),
            "section bool persisted: {body}"
        );
    }

    /// `persist_section_bool` is one of the `config.toml` writers: it takes
    /// the lock the others take, so it waits for a writer that holds it
    /// instead of renaming a stale read over that writer's keys.
    #[test]
    fn persist_section_bool_takes_the_shared_config_lock() {
        use codesmith_agent_runtime::settings_file::with_settings_lock;
        use std::time::Duration;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[flags]\n").expect("seed");

        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = {
            let path = path.clone();
            std::thread::spawn(move || {
                with_settings_lock(&path, || {
                    held_tx.send(()).ok();
                    release_rx.recv_timeout(Duration::from_secs(10)).ok();
                    anyhow::Ok(())
                })
            })
        };
        held_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("holder took the lock");

        let writer = {
            let path = path.clone();
            std::thread::spawn(move || persist_section_bool(Some(&path), "flags", "beta", true))
        };
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            !writer.is_finished(),
            "the write must wait for the lock another writer holds"
        );

        release_tx.send(()).ok();
        holder.join().expect("holder").expect("holder lock");
        writer.join().expect("writer").expect("section write");
        let body = std::fs::read_to_string(&path).expect("reread");
        assert!(body.contains("beta = true"), "{body}");
    }

    #[test]
    fn verbose_toggles_and_validates() {
        let _env = scratch_env();
        let mut state = test_repl_state();
        state.show_thinking = false; // Settings::default() ships true
        verbose(&mut state, None); // toggle
        assert!(state.show_thinking);
        verbose(&mut state, Some("off"));
        assert!(!state.show_thinking);
        verbose(&mut state, Some("yes"));
        assert!(state.show_thinking);
        verbose(&mut state, Some("toggle"));
        assert!(!state.show_thinking);
        verbose(&mut state, Some("  ")); // blank toggles
        assert!(state.show_thinking);
        verbose(&mut state, Some("maybe"));
        assert!(state.show_thinking, "invalid input changes nothing");
    }

    #[test]
    fn trust_status_toggle_and_allowlist_round_trip() {
        let _env = scratch_env();
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut state = test_repl_state();
        state.workspace = tmp.path().to_path_buf();
        // The store these commands write, read back for this workspace.
        let trusted = || crate::workspace_trust::WorkspaceTrust::load_for(tmp.path());

        trust(&mut state, Some("status"));
        assert!(!state.trust_mode);
        trust(&mut state, Some("on"));
        assert!(state.trust_mode);
        trust(&mut state, Some("off"));
        assert!(!state.trust_mode);
        trust(&mut state, Some("add")); // missing path
        trust(&mut state, Some("add /definitely/not/here")); // nonexistent
        trust(&mut state, Some("bogus-action"));
        assert!(
            trusted().paths().is_empty(),
            "a missing, a nonexistent and an unknown action trust nothing"
        );

        trust(&mut state, Some("list"));
        trust(&mut state, Some(&format!("add {}", tmp.path().display())));
        trust(&mut state, Some("list"));
        assert_eq!(
            trusted().paths().len(),
            1,
            "/trust add persists the grant for this workspace"
        );
        assert!(
            trusted().permits(tmp.path()),
            "and the grant is the added path"
        );
        trust(
            &mut state,
            Some(&format!("remove {}", tmp.path().display())),
        );
        assert!(
            trusted().paths().is_empty(),
            "/trust remove revokes the grant"
        );
        trust(
            &mut state,
            Some(&format!("remove {}", tmp.path().display())),
        ); // not in list
        assert!(
            trusted().paths().is_empty(),
            "removing a path that is not trusted trusts nothing"
        );
    }

    #[test]
    fn slop_handles_actions_on_an_isolated_ledger() {
        let _env = scratch_env();
        slop(None);
        slop(Some("query"));
        slop(Some("export"));
        slop(Some("explode"));
    }

    #[test]
    fn effort_command_sets_and_validates() {
        let _env = scratch_env();
        let mut state = test_repl_state();
        let effort_before = state.reasoning_effort;
        effort(&mut state, None); // status
        effort(&mut state, Some("status"));
        effort(&mut state, Some("ultra"));
        assert_eq!(
            state.reasoning_effort, effort_before,
            "an unknown effort tier changes nothing"
        );
        effort(&mut state, Some("low"));
        assert_eq!(state.reasoning_effort, ReasoningEffort::Low);
        assert_eq!(
            Settings::load()
                .expect("reload")
                .reasoning_effort
                .as_deref(),
            Some("low")
        );
        effort(&mut state, Some("max")); // session-only
        assert_eq!(state.reasoning_effort, ReasoningEffort::Max);
        assert_eq!(
            Settings::load()
                .expect("reload")
                .reasoning_effort
                .as_deref(),
            Some("low"),
            "max must not persist"
        );
        effort(&mut state, Some("auto"));
        assert_eq!(state.reasoning_effort, ReasoningEffort::Auto);
    }

    #[tokio::test]
    async fn autocompact_status_pins_and_rejects_values() {
        let _env = scratch_env();
        let mut state = test_repl_state();
        autocompact(&mut state, None).await; // status print
        autocompact(&mut state, Some("500k")).await;
        assert_eq!(state.compact_threshold, 500_000);
        assert!(state.auto_compact);
        autocompact(&mut state, Some("auto")).await; // back to model default
        assert!(state.auto_compact);
        autocompact(&mut state, Some("banana")).await; // rejected
        assert!(
            Settings::load().expect("reload").auto_compact,
            "auto persists the toggle"
        );
    }

    #[test]
    fn sandbox_command_validates_and_updates_config() {
        let _env = scratch_env();
        let mut state = test_repl_state();
        sandbox(&mut state, None, false); // status
        sandbox(&mut state, Some("status"), false);
        sandbox(&mut state, Some("space-mode"), false); // unknown
        assert_eq!(state.config.sandbox_mode, None);

        sandbox(&mut state, Some("on"), false);
        assert_eq!(
            state.config.sandbox_mode.as_deref(),
            Some("workspace-write")
        );
        sandbox(&mut state, Some("off"), false); // → danger-full-access + warning
        assert_eq!(
            state.config.sandbox_mode.as_deref(),
            Some("danger-full-access")
        );
        sandbox(&mut state, Some("read-only"), false);
        assert_eq!(state.config.sandbox_mode.as_deref(), Some("read-only"));
        sandbox(&mut state, Some("read-only"), false); // unchanged branch
        sandbox(&mut state, Some("external-sandbox"), true); // persist path
    }
}
