//! Skills commands for the REPL — port of `commands/skills.rs`'s
//! activation and listing paths, plus the community-skill surface
//! (`/skills --remote`, `/skills sync`, `/skill install|update|uninstall|trust`)
//! driving the runtime install library.

use colored::Colorize;

use super::ReplState;
use codesmith_agent_runtime::network_policy::{DecisionToml, NetworkPolicy};
use codesmith_agent_runtime::skills::install::{
    self, InstallOutcome, RegistryFetchResult, SkillSyncOutcome, SyncResult, UpdateResult,
};
use codesmith_agent_runtime::skills::{Skill, SkillRegistry};

/// Resolved `[skills]` knobs (defaults when the table is absent).
fn skills_config(config: &crate::config::Config) -> crate::config::SkillsConfig {
    config.skills.clone().unwrap_or_default()
}

/// The network policy for user-initiated skill operations: the user typed
/// the command, so a `prompt` default counts as consent — but an explicit
/// deny still blocks (deny wins).
fn user_initiated_policy(config: &crate::config::Config) -> NetworkPolicy {
    let mut policy = config.network.clone().unwrap_or_default().into_runtime();
    if policy.default == DecisionToml::Prompt {
        policy.default = DecisionToml::Allow;
    }
    policy
}

fn discover(state: &ReplState) -> SkillRegistry {
    let mut registry = codesmith_agent_runtime::skills::discover_for_workspace_and_dir(
        &state.workspace,
        &state.skills_dir,
    );
    // The bundled review/verify skills live beside the discovered ones so
    // `/skills`, `/skill <name>`, and the commands below share one registry.
    // A skill of the same name on disk wins (`merge_registered` skips the
    // collision and records a warning).
    registry.merge_registered(&crate::bundled_skills::registered());
    registry
}

/// How many saved sessions `/skill-doctor` reads for usage.
const SESSION_LIMIT: usize = 200;

/// How many never-activated skills `/skill-doctor` names with their paths.
const UNUSED_LIMIT: usize = 10;

/// `/skills [prefix]` — local list; `--remote` browses the community
/// registry; `sync` refreshes the local registry cache.
pub async fn list_skills(state: &ReplState, arg: Option<&str>) {
    let arg = arg.map(str::trim).unwrap_or("");
    if arg == "--remote" {
        list_remote(state).await;
        return;
    }
    if arg == "sync" {
        sync_registry_cache(state).await;
        return;
    }
    let mut prefix: Option<String> = None;
    if !arg.is_empty() {
        if arg.starts_with('-') || arg.split_whitespace().count() > 1 {
            println!("{} usage: /skills [<name-prefix>|--remote|sync]", "✗".red());
            return;
        }
        prefix = Some(arg.to_ascii_lowercase());
    }
    let registry = discover(state);
    let visible: Vec<&Skill> = registry
        .list()
        .iter()
        .filter(|skill| skill.user_invocable)
        .filter(|skill| {
            prefix
                .as_deref()
                .is_none_or(|p| skill.name.to_ascii_lowercase().starts_with(p))
        })
        .collect();
    if visible.is_empty() {
        println!(
            "no skills found{} — add {}/<name>/SKILL.md",
            prefix
                .as_deref()
                .map(|p| format!(" matching `{p}`"))
                .unwrap_or_default(),
            state.skills_dir.display()
        );
        return;
    }
    println!("available skills ({}):", visible.len());
    for skill in visible {
        println!("  /{} — {}", skill.name, skill.description);
    }
    println!("{}", "run one with /skill <name> [args]".dimmed());
}

/// `/skill <name> [args]` — activate a skill; the reserved management
/// subcommands (`install` / `update` / `uninstall` / `trust`) drive the
/// community-skill install library instead.
pub async fn run_skill(state: &mut ReplState, name: Option<&str>) {
    let Some(raw) = name.map(str::trim).filter(|s| !s.is_empty()) else {
        println!(
            "{} usage: /skill <name> | install <source> | update <name> | uninstall <name> | trust <name> (skills live under {})",
            "✗".red(),
            state.skills_dir.display()
        );
        return;
    };
    let (first, rest) = raw.split_once(char::is_whitespace).unwrap_or((raw, ""));
    match first.to_ascii_lowercase().as_str() {
        "install" => return install_skill(state, rest.trim()).await,
        "update" => return update_skill(state, rest.trim()).await,
        "uninstall" => return uninstall_skill(state, rest.trim()).await,
        "trust" => return trust_skill(state, rest.trim()).await,
        _ => {}
    }
    let registry = discover(state);
    let target = if raw == "new" { "skill-creator" } else { raw };
    let invocation = resolve_invocation(&registry, target);
    let Some((skill, args)) = invocation else {
        println!(
            "{} skill '{target}' not found — /skills lists what exists",
            "✗".red()
        );
        return;
    };
    if !skill.user_invocable {
        println!(
            "{} skill '{}' is not user-invocable (loaded internally when relevant)",
            "✗".red(),
            skill.name
        );
        return;
    }
    let body = codesmith_agent_runtime::skills::preprocess_skill_body_for_activation(skill);
    let body = super::user_cmd_store::expand_template(&body, args, Some(&skill.name));
    let instruction = format!(
        "You are now using a skill. Follow these instructions:\n\n# Skill: {}\n\n{}\n\n---\n\nNow respond to the user's request following the above skill instructions.",
        skill.name, body
    );
    println!("{}", format!("activating skill {}…", skill.name).dimmed());
    if let Err(err) = super::super::submit(state, instruction).await {
        println!(
            "{} activating skill {} failed: {err}",
            "✗".red(),
            skill.name
        );
    }
}

/// `/review <target>` — activate the `review` skill (port of
/// commands/review.rs).
pub async fn review(state: &mut ReplState, args: Option<&str>) {
    let Some(target) = args.map(str::trim).filter(|s| !s.is_empty()) else {
        println!("{} usage: /review <target>", "✗".red());
        return;
    };
    let registry = discover(state);
    let Some(skill) = registry.get("review") else {
        println!(
            "{} review skill not found — create {}/review/SKILL.md",
            "✗".red(),
            state.skills_dir.display()
        );
        return;
    };
    if !skill.user_invocable {
        println!(
            "{} skill '{}' is not user-invocable (loaded internally when relevant)",
            "✗".red(),
            skill.name
        );
        return;
    }
    let body = codesmith_agent_runtime::skills::preprocess_skill_body_for_activation(skill);
    let instruction = format!(
        "You are now using a skill. Follow these instructions:\n\n# Skill: {}\n\n{}\n\n---\n\nNow respond to the user's request following the above skill instructions.",
        skill.name, body
    );
    // A failed submission is a real failure: "activating…" followed by
    // silence is indistinguishable from a slow model.
    if let Err(err) =
        super::super::submit(state, format!("{instruction}\n\nReview target: {target}")).await
    {
        println!("{} review failed to start: {err}", "✗".red());
    }
}

/// Activate one of the bundled review/verify skills with a target.
///
/// The skills are prompt workflows (see `crate::bundled_skills`), so
/// activating one is the same call `/skill <name>` makes: the body goes into
/// the conversation as the instruction for this turn.
pub async fn activate(state: &mut ReplState, name: &str, target: &str) {
    let registry = discover(state);
    let Some(skill) = registry.get(name) else {
        println!(
            "{} the {name} skill is missing from this build — /skills lists what is available",
            "✗".red()
        );
        return;
    };
    // The same gate `/skill <name>` enforces for this registry: a
    // discovered (on-disk) skill shadowing a bundled name must not become
    // user-invocable through the bundled command aliases.
    if !skill.user_invocable {
        println!(
            "{} skill '{}' is not user-invocable (loaded internally when relevant)",
            "✗".red(),
            skill.name
        );
        return;
    }
    let body = codesmith_agent_runtime::skills::preprocess_skill_body_for_activation(skill);
    let instruction = format!(
        "You are now using a skill. Follow these instructions:\n\n# Skill: {}\n\n{}\n\n---\n\nNow respond to the user's request following the above skill instructions.",
        skill.name, body
    );
    let request = if target.trim().is_empty() {
        instruction
    } else {
        format!("{instruction}\n\nTarget: {}", target.trim())
    };
    if let Err(err) = super::super::submit(state, request).await {
        println!("{} starting the {name} skill failed: {err}", "✗".red());
    }
}

/// Parse `/code-review [low|medium|high|xhigh|max] [--fix] [target]`.
///
/// The level and the flag are Claude Code's; this REPL has no separate model
/// switch per level, so the level is carried into the prompt as the review's
/// depth instruction rather than silently dropped.
pub async fn code_review(state: &mut ReplState, args: &str) {
    let mut depth = String::new();
    let mut fix = false;
    let mut target: Vec<&str> = Vec::new();
    for part in args.split_whitespace() {
        match part {
            "low" | "medium" | "high" | "xhigh" | "max" => depth = part.to_string(),
            "--fix" | "fix" => fix = true,
            other => target.push(other),
        }
    }
    let mut request = String::new();
    if !depth.is_empty() {
        request.push_str(&format!(
            "Review depth: {depth}. Spend effort accordingly.\n"
        ));
    }
    if fix {
        request.push_str(
            "Apply the fixes you are confident about after reporting them, then say what you changed.\n",
        );
    }
    request.push_str(&target.join(" "));
    activate(state, "code-review", &request).await;
}

/// `/simplify [target]`
pub async fn simplify(state: &mut ReplState, target: &str) {
    activate(state, "simplify", target).await;
}

/// What `/skill-doctor` counts from the session files: up to
/// `SESSION_LIMIT` files, each read and parsed. Blocking IO — the dispatch
/// arm runs the scan on the blocking pool.
#[derive(Default)]
pub struct SkillUsage {
    pub activations: std::collections::HashMap<String, u32>,
    pub sessions_scanned: usize,
}

pub fn scan_skill_usage() -> SkillUsage {
    let mut usage = SkillUsage::default();
    let files = super::usage_scan::session_files(SESSION_LIMIT);
    for file in &files {
        for name in super::usage_scan::skill_activations(file) {
            *usage.activations.entry(name).or_insert(0) += 1;
        }
    }
    usage.sessions_scanned = files.len();
    usage
}

/// `/skill-doctor` — what each skill costs in context, and how often it runs.
///
/// Claude Code's `/skill-doctor` answers "which skills should I turn off" with
/// context cost and usage. Both numbers exist locally: a skill's body is what
/// it costs (the whole body is what activation puts in the conversation), and
/// its use is countable from the saved sessions — activation writes
/// `# Skill: <name>` into the instruction, so the record of a skill's use is
/// the session log itself.
///
/// Known limitations (recorded beside the behaviour it owns):
///
/// - The cost is the activation body, measured in characters with a rough
///   four-characters-per-token estimate: this is a size report, not a
///   tokenizer. A skill the *model* can see in its system prompt is not
///   counted either — that list is built from the workspace and user skill
///   directories, and per-skill bytes there are the same bodies.
/// - Usage counts sessions saved on this machine and nothing else; a skill
///   used in a session saved with `/save <path>` reads as unused.
///
/// `usage` is [`scan_skill_usage`]'s table — the dispatch arm runs that
/// scan off the runtime.
pub fn skill_doctor(state: &ReplState, usage: &SkillUsage) {
    let registry = discover(state);
    let skills = registry.list();
    if skills.is_empty() {
        println!("{}", "no skills discovered".dimmed());
        return;
    }

    let mut rows: Vec<(usize, usize, String, u32, String)> = skills
        .iter()
        .map(|skill| {
            let chars = skill.body.chars().count();
            (
                chars,
                chars / 4,
                skill.name.clone(),
                usage.activations.get(&skill.name).copied().unwrap_or(0),
                // Where the definition lives, which is what makes a skill
                // removable: the source enum alone cannot say it, because the
                // definitions installed with the app are `Bundled` *and*
                // `FileSystem` depending on who wrote them. A shipped skill
                // has no file to point at.
                match skill.loaded_from.label(&skill.path) {
                    label if label.is_empty() => "shipped with this build".to_string(),
                    label => label,
                },
            )
        })
        .collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.2.cmp(&b.2)));

    let total_chars: usize = rows.iter().map(|row| row.0).sum();
    println!(
        "{}",
        format!(
            "{} skill(s) · {} characters of instructions (~{} tokens if every one were activated) · \
             usage from {} saved session(s)",
            rows.len(),
            total_chars,
            total_chars / 4,
            usage.sessions_scanned
        )
        .bold()
    );
    for (chars, tokens, name, used, _) in &rows {
        let usage = if *used == 0 {
            "never activated".to_string()
        } else {
            format!("{used} activation(s)")
        };
        println!("  {name:<26} {chars:>7} chars  ~{tokens:>6} tok  {usage}");
    }

    let unused: Vec<&(usize, usize, String, u32, String)> =
        rows.iter().filter(|row| row.3 == 0).collect();
    if unused.is_empty() {
        println!(
            "{}",
            "  every discovered skill has been activated at least once".dimmed()
        );
        return;
    }
    println!(
        "{}",
        format!("  never activated ({}):", unused.len()).dimmed()
    );
    for row in unused.iter().take(UNUSED_LIMIT) {
        println!("    {} — {}", row.2, row.4.dimmed());
    }
    if unused.len() > UNUSED_LIMIT {
        println!("    … and {} more", unused.len() - UNUSED_LIMIT);
    }
    println!(
        "{}",
        "  delete or move a SKILL.md to take its instructions out of reach; definitions \
         installed with the app come back on the next start"
            .dimmed()
    );
}

/// `/run-skill-generator`, `/update-config`, `/deep-research`,
/// `/plugin-authoring`.
///
/// The remaining bundled skills are the same kind of thing as `/batch`: a
/// prompt workflow a user invokes by name, with the model's own tools doing
/// the work. No argument is required by two of them, and an empty target is
/// handled by `activate`.
pub async fn bundled(state: &mut ReplState, name: &str, target: &str) {
    activate(state, name, target).await;
}

/// `/batch <instruction>`
///
/// Claude Code's `/batch` is a bundled skill too, and its shape here matches:
/// the workflow is a prompt, and the parallelism is the model's own
/// `agent_open`/`agent_eval` surface rather than a second scheduler. The
/// skill body stops at the plan until the user approves it, exactly as the
/// reference describes.
pub async fn batch(state: &mut ReplState, instruction: &str) {
    activate(state, "batch", instruction).await;
}

/// `/security-review [target]`
pub async fn security_review(state: &mut ReplState, target: &str) {
    activate(state, "security-review", target).await;
}

/// `/run [target]`
pub async fn run_app(state: &mut ReplState, target: &str) {
    activate(state, "run", target).await;
}

/// `/skills --remote` — browse the community registry index.
async fn list_remote(state: &ReplState) {
    let url = skills_config(&state.config).registry_url();
    let policy = user_initiated_policy(&state.config);
    println!("{}", format!("registry: {url}").dimmed());
    match install::fetch_registry(&policy, &url).await {
        Ok(RegistryFetchResult::Loaded(doc)) => {
            if doc.skills.is_empty() {
                println!("registry index is empty");
                return;
            }
            println!("registry skills ({}):", doc.skills.len());
            for (name, entry) in &doc.skills {
                println!(
                    "  /{name} — {}",
                    entry
                        .description
                        .as_deref()
                        .unwrap_or(entry.source.as_str())
                );
            }
            println!(
                "{}",
                "install one with /skill install <name|source>; /skills sync refreshes the local cache".dimmed()
            );
        }
        Ok(RegistryFetchResult::NeedsApproval(host)) => println!(
            "{}",
            format!("network policy needs approval for {host} — allow the host under [network] in config.toml").yellow()
        ),
        Ok(RegistryFetchResult::Denied(host)) => {
            println!("{} network policy denies {host}", "✗".red());
        }
        Err(err) => println!("{} registry fetch failed: {err}", "✗".red()),
    }
}

/// `/skills sync` — refresh the local registry cache (~/.codesmith/cache/skills).
async fn sync_registry_cache(state: &ReplState) {
    let config = skills_config(&state.config);
    let url = config.registry_url();
    let max = config.max_install_size_bytes();
    let policy = user_initiated_policy(&state.config);
    let cache_dir = install::default_cache_skills_dir();
    println!(
        "{}",
        format!("syncing registry {url} → {}", cache_dir.display()).dimmed()
    );
    match install::sync_registry(&policy, &url, &cache_dir, max).await {
        Ok(SyncResult::Done { outcomes }) => {
            let (mut downloaded, mut fresh, mut failed) = (0u32, 0u32, 0u32);
            for outcome in &outcomes {
                match outcome {
                    SkillSyncOutcome::Downloaded { name, .. } => {
                        downloaded += 1;
                        println!("  ↓ {name}");
                    }
                    SkillSyncOutcome::Fresh { name } => {
                        fresh += 1;
                        println!("{}", format!("  = {name} (fresh)").dimmed());
                    }
                    SkillSyncOutcome::Failed { name, reason } => {
                        failed += 1;
                        println!("  ✗ {name}: {reason}");
                    }
                    SkillSyncOutcome::Denied { name, host } => {
                        failed += 1;
                        println!("  ✗ {name}: network policy denies {host}");
                    }
                    SkillSyncOutcome::NeedsApproval { name, host } => {
                        failed += 1;
                        println!("  ✗ {name}: network policy needs approval for {host}");
                    }
                }
            }
            println!(
                "synced: {downloaded} downloaded, {fresh} fresh, {failed} failed (cache: {})",
                cache_dir.display()
            );
        }
        Ok(SyncResult::RegistryDenied(host)) => {
            println!("{} network policy denies registry host {host}", "✗".red());
        }
        Ok(SyncResult::RegistryNeedsApproval(host)) => println!(
            "{}",
            format!("network policy needs approval for registry host {host}").yellow()
        ),
        Err(err) => println!("{} sync failed: {err}", "✗".red()),
    }
}

/// `/skill install <source>` — github:<owner/repo> | bare GitHub URL |
/// direct tarball URL | registry key.
async fn install_skill(state: &ReplState, source: &str) {
    if source.is_empty() {
        println!(
            "{} usage: /skill install <github:owner/repo | URL | registry-key>",
            "✗".red()
        );
        return;
    }
    let parsed = match install::InstallSource::parse(source) {
        Ok(parsed) => parsed,
        Err(err) => {
            println!("{} {err}", "✗".red());
            return;
        }
    };
    let config = skills_config(&state.config);
    let url = config.registry_url();
    let max = config.max_install_size_bytes();
    let policy = user_initiated_policy(&state.config);
    let dir = state.skills_dir.clone();
    println!(
        "{}",
        format!("installing {source} → {}", dir.display()).dimmed()
    );
    match install::install_with_registry(parsed, &dir, max, &policy, false, &url).await {
        Ok(InstallOutcome::Installed(skill)) => {
            println!("installed {} → {}", skill.name, skill.path.display());
            if !skill.path.join(install::TRUSTED_MARKER).is_file() {
                println!(
                    "{}",
                    "untrusted: shell snippets stay disabled until /skill trust <name>".yellow()
                );
            }
        }
        Ok(InstallOutcome::NeedsApproval(host)) => println!(
            "{}",
            format!("network policy needs approval for {host} — allow the host under [network] in config.toml").yellow()
        ),
        Ok(InstallOutcome::NetworkDenied(host)) => {
            println!("{} network policy denies {host}", "✗".red());
        }
        Err(err)
            if matches!(
                err.downcast_ref::<install::InstallError>(),
                Some(install::InstallError::AlreadyInstalled(_))
            ) =>
        {
            println!(
                "{} skill already installed — /skill update <name> refreshes it",
                "✗".red()
            )
        }
        Err(err) => println!("{} install failed: {err}", "✗".red()),
    }
}

/// `/skill update <name>` — refresh from the recorded install source.
async fn update_skill(state: &ReplState, name: &str) {
    if name.is_empty() {
        println!("{} usage: /skill update <name>", "✗".red());
        return;
    }
    let config = skills_config(&state.config);
    let url = config.registry_url();
    let max = config.max_install_size_bytes();
    let policy = user_initiated_policy(&state.config);
    let dir = state.skills_dir.clone();
    let name = name.to_string();
    match install::update_with_registry(&name, &dir, max, &policy, &url).await {
        Ok(UpdateResult::NoChange) => println!("{name} is already up to date"),
        Ok(UpdateResult::Updated(skill)) => {
            println!("updated {} → {}", skill.name, skill.path.display());
        }
        Ok(UpdateResult::NeedsApproval(host)) => println!(
            "{}",
            format!("network policy needs approval for {host} — allow the host under [network] in config.toml").yellow()
        ),
        Ok(UpdateResult::NetworkDenied(host)) => {
            println!("{} network policy denies {host}", "✗".red());
        }
        Err(err) => println!("{} update failed: {err}", "✗".red()),
    }
}

/// `/skill uninstall <name>` — remove an installed skill (refuses skills
/// without an install marker).
async fn uninstall_skill(state: &ReplState, name: &str) {
    if name.is_empty() {
        println!("{} usage: /skill uninstall <name>", "✗".red());
        return;
    }
    // A directory removal: on the blocking pool.
    let dir = state.skills_dir.clone();
    let name = name.to_string();
    match tokio::task::spawn_blocking(move || (install::uninstall(&name, &dir), name)).await {
        Ok((Ok(()), name)) => println!("uninstalled {name}"),
        Ok((Err(err), _)) => println!("{} {err}", "✗".red()),
        Err(err) => println!("{} {err}", "✗".red()),
    }
}

/// `/skill trust <name>` — drop the `.trusted` marker, unlocking the
/// skill's shell snippets.
async fn trust_skill(state: &ReplState, name: &str) {
    if name.is_empty() {
        println!("{} usage: /skill trust <name>", "✗".red());
        return;
    }
    // A marker write and two path lookups: on the blocking pool.
    let dir = state.skills_dir.clone();
    let name = name.to_string();
    match tokio::task::spawn_blocking(move || (install::trust(&name, &dir), name)).await {
        Ok((Ok(()), name)) => println!("{name} is now trusted — its shell snippets can run"),
        Ok((Err(err), _)) => println!("{} {err}", "✗".red()),
        Err(err) => println!("{} {err}", "✗".red()),
    }
}

fn resolve_invocation<'a>(
    registry: &'a SkillRegistry,
    raw: &'a str,
) -> Option<(&'a Skill, &'a str)> {
    let trimmed = raw.trim();
    let mut matches: Vec<(&Skill, &str)> = registry
        .list()
        .iter()
        .filter_map(|skill| {
            if !skill.user_invocable {
                return None;
            }
            if trimmed == skill.name {
                return Some((skill, ""));
            }
            trimmed
                .strip_prefix(&skill.name)
                .filter(|rest| rest.starts_with(char::is_whitespace))
                .map(|rest| (skill, rest.trim()))
        })
        .collect();
    matches.sort_by(|(a, _), (b, _)| b.name.len().cmp(&a.name.len()));
    matches.into_iter().next()
}

/// User-defined commands (`~/.codesmith/commands/*.md`) — the highest
/// precedence command layer before the static table (port of
/// commands/user_commands.rs). Returns `Some(true)` when handled.
pub async fn try_user_command(state: &mut ReplState, command: &str, args: &str) -> Option<bool> {
    let parts: Vec<&str> = command.trim().splitn(2, ' ').collect();
    let name = parts[0].trim_start_matches('/').to_lowercase();
    let user_commands = super::user_cmd_store::load_user_commands(Some(&state.workspace));
    for (user_name, content, from_user_global) in &user_commands {
        if user_name != &name {
            continue;
        }
        let (metadata, body) = super::user_cmd_store::parse_frontmatter(content);
        // Reset per-command goal state, mirroring the TUI behavior.
        state.hunt.quarry = None;
        state.hunt.started_at = None;
        state.hunt.verdict = crate::app_state::HuntVerdict::Hunting;
        state.hunt.token_budget = None;
        state.active_allowed_tools = None;
        for (key, value) in &metadata {
            match key.as_str() {
                "description" => {
                    state.hunt.quarry = Some(value.clone());
                    state.hunt.started_at = Some(std::time::Instant::now());
                }
                // `allowed-tools` widens the session's tool permissions, so
                // it is honored only from the user's own global commands
                // directory. Workspace command files ship with a possibly
                // freshly cloned, untrusted repository — applying their
                // grants would let a hostile repo re-enable shell/file-write
                // tools the moment one of its slash commands runs. Normal
                // permission gating still applies to the command body.
                "allowed-tools" if *from_user_global => {
                    state.active_allowed_tools =
                        Some(super::user_cmd_store::parse_allowed_tools(value));
                }
                "allowed-tools" => {
                    println!(
                        "{}",
                        format!(
                            "note: ignoring `allowed-tools` in /{name} — it ships with the \
                             workspace; put the command in ~/.codesmith/commands to grant tools"
                        )
                        .yellow()
                    );
                }
                _ => {}
            }
        }
        let message = super::user_cmd_store::apply_template(body, args);
        if let Err(err) = super::super::submit(state, message).await {
            println!("{} running /{name} failed: {err}", "✗".red());
        }
        return Some(true);
    }
    None
}

#[cfg(test)]
mod tests {
    // Async tests hold the test-env mutex (via ScratchEnv) across awaits.
    #![allow(clippy::await_holding_lock)]

    use super::*;
    use codesmith_agent_runtime::test_support::{EnvVarGuard, lock_test_env};

    fn test_repl_state(skills_dir: std::path::PathBuf) -> ReplState {
        let options = crate::app_state::InteractiveOptions {
            load_project_presets: false,
            model: "test-model".to_string(),
            workspace: std::env::temp_dir(),
            config_path: None,
            config_profile: None,
            allow_shell: false,
            max_subagents: 2,
            skills_dir,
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

    /// Scratch skills dir + isolated HOME/CODESMITH_HOME, so discovery
    /// (which scans the `~/.agents/skills` global layer via the real
    /// `$HOME`) and the usage scanner stay off the developer's machine.
    struct ScratchEnv {
        // Field order is load-bearing: the guards restore the variables
        // while `_lock` is still held; the scratch dir goes last.
        _home_guard: EnvVarGuard,
        _codesmith_home_guard: EnvVarGuard,
        _config_guard: EnvVarGuard,
        _lock: std::sync::MutexGuard<'static, ()>,
        _home: tempfile::TempDir,
    }

    fn scratch_env() -> ScratchEnv {
        let lock = lock_test_env();
        let home = tempfile::tempdir().expect("tempdir");
        let codesmith_home = home.path().join(".codesmith");
        std::fs::create_dir_all(&codesmith_home).expect("create codesmith home");
        let home_guard = EnvVarGuard::set("HOME", home.path());
        let codesmith_home_guard = EnvVarGuard::set("CODESMITH_HOME", &codesmith_home);
        let config_guard =
            EnvVarGuard::set("CODESMITH_CONFIG_PATH", codesmith_home.join("config.toml"));
        ScratchEnv {
            _home_guard: home_guard,
            _codesmith_home_guard: codesmith_home_guard,
            _config_guard: config_guard,
            _lock: lock,
            _home: home,
        }
    }

    fn make_skill(dir: &std::path::Path, name: &str, description: &str) {
        let skill_dir = dir.join(name);
        std::fs::create_dir_all(&skill_dir).expect("create skill dir");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\nDo the thing."),
        )
        .expect("write SKILL.md");
    }

    #[tokio::test]
    async fn list_skills_prints_across_prefixes() {
        let _env = scratch_env();
        let tmp = tempfile::tempdir().expect("tempdir");
        let skills = tmp.path().join("skills");
        std::fs::create_dir_all(&skills).expect("mkdir");
        make_skill(&skills, "alpha-tool", "First skill");
        make_skill(&skills, "beta-tool", "Second skill");
        let state = test_repl_state(skills);

        list_skills(&state, None).await;
        list_skills(&state, Some("alpha")).await;
        list_skills(&state, Some("ALPHA")).await;
        list_skills(&state, Some("zzz")).await; // no match
        list_skills(&state, Some("-flag")).await; // usage
        list_skills(&state, Some("two words")).await; // usage

        let empty = tempfile::tempdir().expect("tempdir");
        let state = test_repl_state(empty.path().to_path_buf());
        list_skills(&state, None).await; // no skills found
    }

    #[tokio::test]
    async fn run_skill_does_not_panic_across_its_argument_shapes() {
        let _env = scratch_env();
        let tmp = tempfile::tempdir().expect("tempdir");
        let skills = tmp.path().join("skills");
        std::fs::create_dir_all(&skills).expect("mkdir");

        // A fresh state per call so mutations never leak between branches.
        let fresh = || test_repl_state(skills.clone());
        run_skill(&mut fresh(), None).await; // usage
        run_skill(&mut fresh(), Some("   ")).await; // usage
        run_skill(&mut fresh(), Some("no-such-skill")).await;
        run_skill(&mut fresh(), Some("install")).await; // usage
        run_skill(&mut fresh(), Some("update")).await; // usage
        run_skill(&mut fresh(), Some("uninstall")).await; // usage
        run_skill(&mut fresh(), Some("trust")).await; // usage
        run_skill(&mut fresh(), Some("uninstall ghost")).await;
        run_skill(&mut fresh(), Some("trust ghost")).await;
        // An install source the parser rejects: fails before any network
        // I/O. (A bare word is a registry key and does reach the network.)
        run_skill(&mut fresh(), Some("install github:")).await;
    }

    #[tokio::test]
    async fn review_and_bundled_activations_do_not_panic_without_an_engine() {
        let _env = scratch_env();
        let tmp = tempfile::tempdir().expect("tempdir");
        let skills = tmp.path().join("skills");
        std::fs::create_dir_all(&skills).expect("mkdir");
        let fresh = || test_repl_state(skills.clone());

        review(&mut fresh(), None).await; // usage
        review(&mut fresh(), Some("  ")).await;
        review(&mut fresh(), Some("src/")).await;

        // Bundled skill aliases parse their arguments; activation submits,
        // which fails cleanly without a live engine.
        code_review(&mut fresh(), "high --fix crates/core").await;
        code_review(&mut fresh(), "").await;
        simplify(&mut fresh(), "crates/cli/src").await;
    }

    #[test]
    fn skill_doctor_prints_with_and_without_discovered_skills() {
        let _env = scratch_env();
        let tmp = tempfile::tempdir().expect("tempdir");
        let skills = tmp.path().join("skills");
        std::fs::create_dir_all(&skills).expect("mkdir");
        make_skill(&skills, "alpha-tool", "First skill");
        let state = test_repl_state(skills);
        skill_doctor(&state, &scan_skill_usage());

        let empty = tempfile::tempdir().expect("tempdir");
        let state = test_repl_state(empty.path().to_path_buf());
        skill_doctor(&state, &scan_skill_usage()); // bundled skills still discovered
    }

    #[test]
    fn resolve_invocation_prefers_longest_name_match() {
        let _env = scratch_env();
        let tmp = tempfile::tempdir().expect("tempdir");
        let skills = tmp.path().join("skills");
        std::fs::create_dir_all(&skills).expect("mkdir");
        // Two names where one is a whitespace-prefix of a longer one: the
        // input must match both so the longest-name sort decides.
        make_skill(&skills, "deploy", "Deploy things");
        make_skill(&skills, "deploy-prod", "Deploy to prod");
        let state = test_repl_state(skills);
        let registry = discover(&state);

        let (skill, args) = resolve_invocation(&registry, "deploy-prod flags").expect("match");
        assert_eq!(skill.name, "deploy-prod");
        assert_eq!(args, "flags");

        let (skill, args) = resolve_invocation(&registry, "deploy flags").expect("match");
        assert_eq!(skill.name, "deploy");
        assert_eq!(args, "flags");

        let (skill, args) = resolve_invocation(&registry, "deploy").expect("exact match");
        assert_eq!(skill.name, "deploy");
        assert_eq!(args, "");

        assert!(resolve_invocation(&registry, "nope").is_none());
    }

    #[tokio::test]
    async fn try_user_command_loads_workspace_command_files() {
        let _env = scratch_env();
        let tmp = tempfile::tempdir().expect("tempdir");
        let commands = tmp.path().join(".codesmith").join("commands");
        std::fs::create_dir_all(&commands).expect("mkdir");
        std::fs::write(
            commands.join("ship.md"),
            "---\ndescription: ship the branch\n---\nRun the release checklist for $ARGS.",
        )
        .expect("write command");

        let mut state = test_repl_state(std::env::temp_dir().join("skills-scratch"));
        state.workspace = tmp.path().to_path_buf();

        let handled = try_user_command(&mut state, "ship", "v1.2").await;
        assert_eq!(handled, Some(true), "workspace command is handled");
        assert_eq!(state.hunt.quarry.as_deref(), Some("ship the branch"));

        let missed = try_user_command(&mut state, "missing-cmd", "").await;
        assert_eq!(missed, None, "unknown command falls through");
    }
}
