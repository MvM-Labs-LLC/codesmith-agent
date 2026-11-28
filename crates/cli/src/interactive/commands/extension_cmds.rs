//! `/extension …` — the in-REPL extension manager (the §F port).
//!
//! Readouts use the same sources the engine's populate pass uses
//! (compiled-in inventory + `~/.codesmith/extensions` /
//! `<workspace>/.codesmith/extensions` dylibs + `extensions_state.toml`);
//! `reload` funnels through [`crate::mod_ops::reload_mods`], the single
//! reload chokepoint shared with the `manage_mods` tool. Install/uninstall
//! drive the `codesmith_extensions` installer library (fetch → build →
//! place → sha256 sidecar). Known limitation: discovery-side trust gating
//! stays at load time — install is trust-agnostic and only *warns* for
//! project scope into an untrusted workspace.

use std::path::PathBuf;
use std::sync::Arc;

use colored::Colorize;

use super::ReplState;

/// `/extension [list|info|enable|disable|status|reload|install|uninstall]`
pub async fn extension_command(state: &ReplState, arg: &str) {
    let mut parts = arg.split_whitespace();
    let sub = parts.next().unwrap_or("list").to_ascii_lowercase();
    let rest: Vec<&str> = parts.collect();
    match sub.as_str() {
        "" | "list" | "ls" => list(state).await,
        "status" => status(state),
        "info" => match rest.first() {
            Some(id) => info(state, id).await,
            None => println!("{} usage: /extension info <id>", "✗".red()),
        },
        "enable" | "disable" => match rest.first() {
            Some(id) => set_enabled(state, id, sub == "enable").await,
            None => println!("{} usage: /extension {sub} <id>", "✗".red()),
        },
        "reload" => match super::mods_cmds::reload_note(state).await {
            Ok(text) => println!("{text}"),
            Err(err) => println!("{} {err}", "✗".red()),
        },
        "install" => install(state, rest.join(" ").trim()).await,
        "uninstall" => match rest.first() {
            Some(id) => uninstall(state, id).await,
            None => println!("{} usage: /extension uninstall <id>", "✗".red()),
        },
        other => println!(
            "{} unknown subcommand `{other}` — list | info | enable | disable | status | reload | install | uninstall",
            "✗".red()
        ),
    }
}

/// Global (`~/.codesmith/extensions`) and project
/// (`<workspace>/.codesmith/extensions`) dylib roots — mirrors the engine's
/// discovery paths (core/engine.rs).
fn extension_roots(workspace: &std::path::Path) -> (Vec<PathBuf>, PathBuf) {
    let global = codesmith_config::codesmith_home()
        .ok()
        .map(|home| home.join("extensions"));
    (
        global.into_iter().collect(),
        workspace.join(".codesmith").join("extensions"),
    )
}

async fn list(state: &ReplState) {
    let workspace = state.workspace.clone();
    let listing = tokio::task::spawn_blocking(move || list_sync(&workspace))
        .await
        .unwrap_or_else(|err| Err(format!("list worker failed: {err}")));
    match listing {
        Ok(text) => println!("{text}"),
        Err(err) => println!("{} {err}", "✗".red()),
    }
}

fn list_sync(workspace: &std::path::Path) -> Result<String, String> {
    let store = crate::extension_state::ExtensionStateStore::load_default()
        .map_err(|err| format!("extension state unreadable: {err}"))?;
    let (global_roots, project_root) = extension_roots(workspace);
    let dylibs = codesmith_extensions::discover_dylib(&global_roots, &[project_root]);

    let mut out = String::from("Extensions:\n");
    for reg in codesmith_extensions::discover_static() {
        out.push_str(&format!(
            "  {} (v{}) [compiled-in] — {}\n",
            reg.metadata.id,
            reg.metadata.version,
            enabled_label(&store, &reg.metadata.id)
        ));
    }
    for d in &dylibs {
        let provenance = store
            .provenance_for(&d.id)
            .map(|p| format!(" (installed from {p})"))
            .unwrap_or_default();
        out.push_str(&format!(
            "  {} (v{}) [{}] — {}{provenance}\n",
            d.id,
            d.version,
            if d.global { "global" } else { "project" },
            enabled_label(&store, &d.id)
        ));
    }
    out.push_str(
        "\nDylib roots: ~/.codesmith/extensions, <workspace>/.codesmith/extensions. \
         enable/disable take effect on the next /extension reload.",
    );
    Ok(out)
}

fn enabled_label(store: &crate::extension_state::ExtensionStateStore, id: &str) -> &'static str {
    if store.is_enabled(id) {
        "enabled"
    } else {
        "disabled"
    }
}

/// Whether `id` names an extension discovery can see: compiled-in, or a
/// dylib under either root.
fn extension_exists(workspace: &std::path::Path, id: &str) -> bool {
    codesmith_extensions::discover_static()
        .iter()
        .any(|reg| reg.metadata.id == id)
        || {
            let (global_roots, project_root) = extension_roots(workspace);
            codesmith_extensions::discover_dylib(&global_roots, &[project_root])
                .iter()
                .any(|dylib| dylib.id == id)
        }
}

async fn info(state: &ReplState, id: &str) {
    let workspace = state.workspace.clone();
    let id = id.to_string();
    let info = tokio::task::spawn_blocking(move || info_sync(&workspace, &id))
        .await
        .unwrap_or_else(|err| Err(format!("info worker failed: {err}")));
    match info {
        Ok(text) => println!("{text}"),
        Err(err) => println!("{} {err}", "✗".red()),
    }
}

fn info_sync(workspace: &std::path::Path, id: &str) -> Result<String, String> {
    let store = crate::extension_state::ExtensionStateStore::load_default()
        .map_err(|err| format!("extension state unreadable: {err}"))?;
    for reg in codesmith_extensions::discover_static() {
        if reg.metadata.id == id {
            return Ok(format!(
                "extension {}:\n  name: {}\n  version: {}\n  source: compiled-in\n  enabled: {}",
                reg.metadata.id,
                reg.metadata.name,
                reg.metadata.version,
                store.is_enabled(id)
            ));
        }
    }
    let (global_roots, project_root) = extension_roots(workspace);
    for d in &codesmith_extensions::discover_dylib(&global_roots, &[project_root]) {
        if d.id == id {
            let provenance = store
                .provenance_for(id)
                .unwrap_or_else(|| "(not recorded)".to_string());
            return Ok(format!(
                "extension {}:\n  version: {}\n  source: {}\n  dylib: {}\n  config: {}\n  installed from: {}\n  enabled: {}",
                d.id,
                d.version,
                if d.global { "global" } else { "project" },
                d.dylib_path.display(),
                d.config_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "(none)".to_string()),
                provenance,
                store.is_enabled(id)
            ));
        }
    }
    Err(format!(
        "no extension '{id}' — /extension list shows what exists"
    ))
}

fn status(state: &ReplState) {
    match &state.extension_runner {
        Some(runner) => {
            println!("extension runtime: generation {}", runner.generation());
            println!("  bound tools:     {}", runner.bound_tools().len());
            println!("  bound commands:  {}", runner.bound_command_names().len());
            if let Some(engine) = state.engine.as_ref() {
                let failed = crate::core::engine::failed_audit_lines(&engine.mods_audit);
                if !failed.is_empty() {
                    println!("  {} {}", "✗".red(), failed.join("; "));
                }
            }
        }
        None => println!(
            "{}",
            "no extension runner bound in this session (embed or pre-engine start)".dimmed()
        ),
    }
    // general-agent D1 — the turn-executor slots (process-shared registry) and this
    // session's selection; in-flight counts are the lease census.
    let selected = state.config.turn_executor_id();
    println!("turn executors:");
    for slot in codesmith_agent_runtime::engine::turn_executor_status() {
        let marker = if slot.id == selected {
            " (selected)"
        } else {
            ""
        };
        println!("  {}{marker}  {}", slot.id, in_flight_summary(&slot));
    }
}

/// One line of in-flight census for a turn-executor slot.
fn in_flight_summary(slot: &codesmith_agent_runtime::engine::TurnExecutorSlot) -> String {
    if slot.main_turns == 0 && slot.subagent_turns.is_empty() {
        return "idle".to_string();
    }
    let mut parts = Vec::new();
    if slot.main_turns > 0 {
        parts.push(format!("main turn ×{}", slot.main_turns));
    }
    for (depth, count) in &slot.subagent_turns {
        parts.push(format!("sub-agents depth {depth} ×{count}"));
    }
    format!("in flight: {}", parts.join(", "))
}

async fn set_enabled(state: &ReplState, id: &str, enabled: bool) {
    let id = id.to_string();
    let worker_id = id.clone();
    let workspace = state.workspace.clone();
    let result = match tokio::task::spawn_blocking(move || {
        // An id nothing provides would be stored and reported as done while
        // the extension it was meant for stays as it was.
        if !extension_exists(&workspace, &worker_id) {
            return Err(anyhow::anyhow!(
                "no extension '{worker_id}' — /extension list shows what exists"
            ));
        }
        crate::extension_state::ExtensionStateStore::load_default()
            .and_then(|mut store| store.set_enabled(&worker_id, enabled))
    })
    .await
    {
        Ok(result) => result,
        Err(err) => {
            println!("{} state worker failed: {err}", "✗".red());
            return;
        }
    };
    match result {
        Ok(()) => println!(
            "{id} {} — /extension reload applies it",
            if enabled { "enabled" } else { "disabled" }
        ),
        Err(err) => println!("{} {err}", "✗".red()),
    }
}

async fn install(state: &ReplState, arg: &str) {
    if arg.is_empty() {
        println!(
            "{} usage: /extension install <source>  (git:<url>[@<ref>] | path:<dir> | crate:<name>[@<version>] | prebuilt:<https-url>; flags: --global, --checksum <sha256>)",
            "✗".red()
        );
        return;
    }
    let spec = match codesmith_extensions::SourceSpec::parse(arg) {
        Ok(spec) => spec,
        Err(err) => {
            println!("{} {err}", "✗".red());
            return;
        }
    };
    let (global_roots, project_root) = extension_roots(&state.workspace);
    let global_scope = matches!(&spec.scope, codesmith_extensions::InstallScope::Global);
    let root = match &spec.scope {
        codesmith_extensions::InstallScope::Global => match global_roots.first() {
            Some(root) => root.clone(),
            None => {
                println!(
                    "{} no home directory — cannot resolve the global extensions root",
                    "✗".red()
                );
                return;
            }
        },
        codesmith_extensions::InstallScope::Project => project_root,
    };
    let untrusted_project = !global_scope && !crate::config::is_workspace_trusted(&state.workspace);
    // Both warnings precede the install: the fetch/build already executes
    // arbitrary code (git clone, cargo build.rs, or a prebuilt dylib), so a
    // notice printed afterwards cannot be declined.
    if matches!(spec.kind, codesmith_extensions::SourceKind::Prebuilt) && spec.checksum.is_none() {
        println!(
            "{}",
            "warning: prebuilt install without --checksum — the dylib is fetched over HTTPS \
             and loaded with no integrity pin; the host's trust is all that protects you"
                .yellow()
        );
    }
    if untrusted_project {
        println!(
            "{}",
            "warning: this workspace is not trusted — the install source runs arbitrary code \
             (git clone / cargo build); project-scope extensions are gated at load; /trust add \
             marks the workspace trusted"
                .yellow()
        );
    }
    let result = tokio::task::spawn_blocking(move || {
        let report = run_install(spec, root)?;
        // Recording the provenance takes the settings lock (a polling wait
        // under contention) and writes the state file: the same blocking
        // pool as the build it follows.
        let warning = crate::extension_state::ExtensionStateStore::load_default()
            .and_then(|mut store| store.add_installed(&report.id, &report.provenance))
            .err()
            .map(|err| format!("warning: could not record install provenance: {err}"));
        Ok::<_, codesmith_extensions::ExtensionError>((report, warning))
    })
    .await;
    match result {
        Ok(Ok((report, warning))) => {
            println!(
                "installed {} (v{}) → {}",
                report.id,
                report.version,
                report.path.display()
            );
            println!("{}", format!("provenance: {}", report.provenance).dimmed());
            if let Some(warning) = warning {
                println!("{}", warning.yellow());
            }
            println!("{}", "run /extension reload to load it".dimmed());
        }
        Ok(Err(err)) => println!("{} install failed: {err}", "✗".red()),
        Err(err) => println!("{} install worker failed: {err}", "✗".red()),
    }
}

/// Cargo target dir for source-building installs (git/path/crate).
///
/// Per-user under the codesmith home rather than a fixed name in the
/// sticky, world-shared `/tmp`: a pre-created or symlinked directory there
/// is a classic tampering target, and the built dylib is loaded as native
/// code after `/extension reload`. A home that cannot be resolved is an
/// error, never a fallback: the shared temp root is exactly what this
/// avoids.
fn build_dir(home: Option<PathBuf>) -> Result<PathBuf, codesmith_extensions::ExtensionError> {
    home.map(|home| home.join("extension-builds"))
        .ok_or_else(|| {
            codesmith_extensions::ExtensionError::Config(
                "no home directory — cannot resolve the extension build directory".to_string(),
            )
        })
}

fn run_install(
    spec: codesmith_extensions::SourceSpec,
    root: PathBuf,
) -> Result<codesmith_extensions::InstallReport, codesmith_extensions::ExtensionError> {
    use codesmith_extensions::{
        CargoBuilder, CratesIoSource, CurlHttpFetcher, GitSource, IdentityBuilder, LocalPathSource,
        PrebuiltDylibSource, SourceKind,
    };

    let source: Box<dyn codesmith_extensions::ExtensionSource> = match spec.kind {
        SourceKind::Git => Box::new(GitSource::new(spec.body.clone(), spec.ref_.clone())),
        SourceKind::Path => Box::new(LocalPathSource::new(spec.body.clone())),
        SourceKind::CratesIo => Box::new(CratesIoSource::new(
            spec.body.clone(),
            spec.ref_.clone(),
            Arc::new(CurlHttpFetcher::new()),
        )),
        SourceKind::Prebuilt => Box::new(PrebuiltDylibSource::new(
            spec.body.clone(),
            spec.checksum.clone(),
            Arc::new(CurlHttpFetcher::new()),
        )),
    };
    let builder: Box<dyn codesmith_extensions::ExtensionBuilder> = match spec.kind {
        SourceKind::Prebuilt => Box::new(IdentityBuilder),
        _ => Box::new(CargoBuilder::new(build_dir(
            codesmith_config::codesmith_home().ok(),
        )?)),
    };
    codesmith_extensions::Installer::new(source.as_ref(), builder.as_ref(), root).install(&spec)
}

async fn uninstall(state: &ReplState, id: &str) {
    let (mut roots, project_root) = extension_roots(&state.workspace);
    roots.push(project_root);
    let id = id.to_string();
    let result = tokio::task::spawn_blocking(move || {
        let report = codesmith_extensions::Installer::uninstall_files(&id, &roots)?;
        // Clearing the provenance takes the settings lock and writes the
        // state file: the same blocking pool as the removal it follows.
        let warning = report
            .removed
            .then(|| {
                crate::extension_state::ExtensionStateStore::load_default()
                    .and_then(|mut store| store.remove_installed(&report.id))
                    .err()
                    .map(|err| format!("warning: could not clear install provenance: {err}"))
            })
            .flatten();
        Ok::<_, codesmith_extensions::ExtensionError>((report, warning))
    })
    .await;
    match result {
        Ok(Ok((report, warning))) => {
            if report.removed {
                if let Some(warning) = warning {
                    println!("{}", warning.yellow());
                }
                println!(
                    "uninstalled {} — bindings clear on the next /extension reload",
                    report.id
                );
            } else {
                println!(
                    "{}",
                    format!(
                        "no installed files for {} under the extensions roots",
                        report.id
                    )
                    .yellow()
                );
            }
        }
        Ok(Err(err)) => println!("{} uninstall failed: {err}", "✗".red()),
        Err(err) => println!("{} uninstall worker failed: {err}", "✗".red()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codesmith_agent_runtime::engine::TurnExecutorSlot;

    /// `/extension status` runs end to end against the process-shared
    /// registry (the builtin slot is always there) and the census line
    /// names main turn and sub-agent depths.
    #[test]
    fn in_flight_summary_reports_turns_per_depth() {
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
        let state = ReplState::new(options, &crate::config::Config::default());
        status(&state);
        assert!(
            codesmith_agent_runtime::engine::turn_executor_status()
                .iter()
                .any(|slot| slot.id == state.config.turn_executor_id()),
            "the session's selection is a registered slot"
        );

        let idle = TurnExecutorSlot {
            id: "builtin".to_string(),
            main_turns: 0,
            subagent_turns: Vec::new(),
        };
        assert_eq!(in_flight_summary(&idle), "idle");
        let busy = TurnExecutorSlot {
            id: "builtin".to_string(),
            main_turns: 1,
            subagent_turns: vec![(1, 2), (2, 1)],
        };
        assert_eq!(
            in_flight_summary(&busy),
            "in flight: main turn ×1, sub-agents depth 1 ×2, sub-agents depth 2 ×1"
        );
    }

    /// No home means no build directory: a source build must never target
    /// the world-shared temp root the doc above rules out.
    #[test]
    fn build_dir_needs_a_home() {
        let err = build_dir(None).expect_err("no home is an error");
        assert!(err.to_string().contains("no home directory"), "{err}");
        assert_eq!(
            build_dir(Some(PathBuf::from("/home/u/.codesmith"))).expect("home"),
            PathBuf::from("/home/u/.codesmith/extension-builds")
        );
    }

    use codesmith_agent_runtime::test_support::{EnvVarGuard, lock_test_env};

    /// Element order is load-bearing: the guards restore the variables while
    /// the lock is still held, and the scratch dir goes last.
    fn scratch_env() -> (
        EnvVarGuard,
        EnvVarGuard,
        std::sync::MutexGuard<'static, ()>,
        tempfile::TempDir,
    ) {
        let lock = lock_test_env();
        let home = tempfile::tempdir().expect("tempdir");
        let codesmith_home = home.path().join(".codesmith");
        std::fs::create_dir_all(&codesmith_home).expect("mkdir");
        let home_guard = EnvVarGuard::set("CODESMITH_HOME", &codesmith_home);
        let config_guard =
            EnvVarGuard::set("CODESMITH_CONFIG_PATH", codesmith_home.join("config.toml"));
        (home_guard, config_guard, lock, home)
    }

    #[tokio::test]
    async fn extension_command_does_not_panic_across_its_subcommands() {
        #![allow(clippy::await_holding_lock)]
        let _env = scratch_env();
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = test_state_in(tmp.path());

        extension_command(&state, "").await; // list
        extension_command(&state, "list").await;
        extension_command(&state, "status").await;
        extension_command(&state, "info").await; // usage
        extension_command(&state, "info no-such-extension").await;
        extension_command(&state, "enable").await; // usage
        extension_command(&state, "disable").await; // usage
        extension_command(&state, "install").await; // usage
        extension_command(&state, "install :://bad-source").await;
        extension_command(&state, "uninstall").await; // usage
        extension_command(&state, "uninstall ghost-extension").await;
        extension_command(&state, "explode").await; // unknown subcommand
    }

    /// `/extension disable <id>` for an id nothing provides is refused and
    /// writes nothing: it used to store the name and report success while
    /// the extension it was meant for stayed as it was.
    #[tokio::test]
    async fn enabling_or_disabling_an_unknown_extension_id_is_refused() {
        #![allow(clippy::await_holding_lock)]
        let (_home_guard, _config_guard, _lock, home) = scratch_env();
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = test_state_in(tmp.path());
        let state_file = home.path().join(".codesmith").join("extensions_state.toml");

        extension_command(&state, "disable no-such-extension").await;

        let raw = std::fs::read_to_string(&state_file).unwrap_or_default();
        assert!(
            !raw.contains("no-such-extension"),
            "an unknown id must not be stored: {raw}"
        );

        // An id that does exist is still stored.
        if let Some(reg) = codesmith_extensions::discover_static().first() {
            let id = reg.metadata.id.to_string();
            extension_command(&state, &format!("disable {id}")).await;
            let raw = std::fs::read_to_string(&state_file).unwrap_or_default();
            assert!(raw.contains(&id), "a real id is still stored: {raw}");
        }
    }

    #[test]
    fn extension_roots_split_global_and_project_scopes() {
        let _env = scratch_env();
        let tmp = tempfile::tempdir().expect("tempdir");
        let (global, project) = extension_roots(tmp.path());
        assert_eq!(
            global.len(),
            1,
            "the isolated codesmith home provides one root"
        );
        assert!(global[0].ends_with("extensions"));
        assert_eq!(project, tmp.path().join(".codesmith").join("extensions"));
    }

    fn test_state_in(workspace: &std::path::Path) -> ReplState {
        let options = crate::app_state::InteractiveOptions {
            load_project_presets: false,
            model: "test-model".to_string(),
            workspace: workspace.to_path_buf(),
            config_path: None,
            config_profile: None,
            allow_shell: false,
            max_subagents: 2,
            skills_dir: workspace.join("skills"),
            memory_path: workspace.join("memory.md"),
            mcp_config_path: workspace.join("mcp.json"),
            use_memory: false,
            start_in_agent_mode: true,
            yolo: false,
            resume_session_id: None,
            initial_input: None,
        };
        ReplState::new(options, &crate::config::Config::default())
    }
}
