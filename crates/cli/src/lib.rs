mod metrics;
mod update;

pub(crate) use codesmith_agent_runtime::auto_reasoning;

use main_root::Cli;

mod acp_server;
mod app_state;
mod approval_grants;
mod audit;
mod auto_mode;
mod automation_manager;
mod background_task;
mod bench;
mod bundled_skills;
mod capabilities;
pub mod clipboard;
mod compaction;
mod config;
mod coordinator;
mod core;
mod cycle_manager;
mod desktop;
mod doctor_llm;
mod eval;
mod extension_state;
mod handoff;
mod hooks;
mod index;
mod interactive;
mod llm_client;
mod localization;
mod logging;
mod lsp;
mod main_root;
mod mcp_server;
mod media;
mod memory_consolidate;
mod mod_ops;
mod mod_state;
mod models;
mod notifications;
mod onboarding;
mod preset_center;
mod presets;
mod prompts;
mod purge;
pub mod repl;
pub mod rlm;
mod runtime_api;
mod runtime_threads;
mod sandbox;
mod schema_migration;
mod seam_manager;
mod settings;
mod shell_dispatcher;
mod skill_state;
mod slop_ledger;
mod task_manager;
mod telemetry_otlp;
mod tool_summary;
mod tools;
mod vision;
mod workspace_trust;

use std::io::{self, Read};
use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::builder::StyledStr;
use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{Args, CommandFactory, Subcommand, ValueEnum};
use codesmith_agent::ModelRegistry;
use codesmith_app_server::{
    AppServerOptions, run as run_app_server, run_stdio as run_app_server_stdio,
};
use codesmith_config::{ConfigStore, ProviderKind};
use codesmith_execpolicy::{
    AskForApproval, ExecPolicyContext, ExecPolicyDecision, ExecPolicyEngine,
};
use codesmith_mcp::{McpServerDefinition, run_stdio_server};
use codesmith_secrets::Secrets;
use codesmith_state::{StateStore, ThreadListFilters};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum ProviderArg {
    Deepseek,
    NvidiaNim,
    Openai,
    Atlascloud,
    WanjieArk,
    Volcengine,
    Openrouter,
    XiaomiMimo,
    Novita,
    Fireworks,
    Siliconflow,
    Moonshot,
    Sglang,
    Vllm,
    Ollama,
    Anthropic,
}

impl From<ProviderArg> for ProviderKind {
    fn from(value: ProviderArg) -> Self {
        match value {
            ProviderArg::Deepseek => ProviderKind::Deepseek,
            ProviderArg::NvidiaNim => ProviderKind::NvidiaNim,
            ProviderArg::Openai => ProviderKind::Openai,
            ProviderArg::Atlascloud => ProviderKind::Atlascloud,
            ProviderArg::WanjieArk => ProviderKind::WanjieArk,
            ProviderArg::Volcengine => ProviderKind::Volcengine,
            ProviderArg::Openrouter => ProviderKind::Openrouter,
            ProviderArg::XiaomiMimo => ProviderKind::XiaomiMimo,
            ProviderArg::Novita => ProviderKind::Novita,
            ProviderArg::Fireworks => ProviderKind::Fireworks,
            ProviderArg::Siliconflow => ProviderKind::Siliconflow,
            ProviderArg::Moonshot => ProviderKind::Moonshot,
            ProviderArg::Sglang => ProviderKind::Sglang,
            ProviderArg::Vllm => ProviderKind::Vllm,
            ProviderArg::Ollama => ProviderKind::Ollama,
            ProviderArg::Anthropic => ProviderKind::Anthropic,
        }
    }
}

#[derive(Debug, Clone, Args)]
pub(crate) struct UpdateArgs {
    /// Update to the latest beta release instead of the latest stable release.
    #[arg(long)]
    beta: bool,
    /// Only check the latest release; do not download or replace binaries.
    #[arg(long)]
    check: bool,
    /// Proxy URL to use for update HTTP requests.
    #[arg(long, value_name = "URL")]
    proxy: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct MetricsArgs {
    /// Emit machine-readable JSON.
    #[arg(long)]
    json: bool,
    /// Restrict to events newer than this duration (e.g. 7d, 24h, 30m, now-2h).
    #[arg(long, value_name = "DURATION")]
    since: Option<String>,
}

#[derive(Debug, Args)]
struct RunArgs {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    args: Vec<String>,
}

#[derive(Debug, Args)]
pub(crate) struct LoginArgs {
    #[arg(long, value_enum, hide = true)]
    provider: Option<ProviderArg>,
    #[arg(long)]
    api_key: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct AuthArgs {
    #[command(subcommand)]
    pub(crate) command: AuthCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub(crate) enum AuthCommand {
    Status,
    Set {
        #[arg(long, value_enum)]
        provider: ProviderArg,
        /// Inline value (discouraged — appears in shell history).
        #[arg(long)]
        api_key: Option<String>,
        /// Read the key from stdin instead of prompting.
        #[arg(long = "api-key-stdin", default_value_t = false)]
        api_key_stdin: bool,
    },
    Get {
        #[arg(long, value_enum)]
        provider: ProviderArg,
    },
    Clear {
        #[arg(long, value_enum)]
        provider: ProviderArg,
    },
    List,
    /// Advanced: migrate config-file keys into a platform credential store.
    #[command(hide = true)]
    Migrate {
        /// Don't actually write anything; print what would change.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
}

#[derive(Debug, Clone, Args)]
pub(crate) struct ConfigArgs {
    #[command(subcommand)]
    pub(crate) command: ConfigCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub(crate) enum ConfigCommand {
    Get {
        key: String,
    },
    Set {
        key: String,
        value: String,
    },
    Unset {
        key: String,
    },
    List,
    Path,
    /// Print the effective configuration — every layer folded the way an
    /// interactive session folds it — as TOML, secrets redacted.
    Dump,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct ModelArgs {
    #[command(subcommand)]
    pub(crate) command: ModelCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub(crate) enum ModelCommand {
    List {
        #[arg(long, value_enum)]
        provider: Option<ProviderArg>,
    },
    Resolve {
        model: Option<String>,
        #[arg(long, value_enum)]
        provider: Option<ProviderArg>,
    },
}

#[derive(Debug, Clone, Args)]
pub(crate) struct ThreadArgs {
    #[command(subcommand)]
    pub(crate) command: ThreadCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub(crate) enum ThreadCommand {
    List {
        #[arg(long, default_value_t = false)]
        all: bool,
        #[arg(long)]
        limit: Option<usize>,
    },
    Read {
        thread_id: String,
    },
    Resume {
        thread_id: String,
    },
    Fork {
        thread_id: String,
    },
    Archive {
        thread_id: String,
    },
    Unarchive {
        thread_id: String,
    },
    SetName {
        thread_id: String,
        name: String,
    },
    ClearName {
        thread_id: String,
    },
}

#[derive(Debug, Args)]
struct SandboxArgs {
    #[command(subcommand)]
    command: SandboxCommand,
}

#[derive(Debug, Subcommand)]
enum SandboxCommand {
    Check {
        command: String,
        #[arg(long, value_enum, default_value_t = ApprovalModeArg::OnRequest)]
        ask: ApprovalModeArg,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum ApprovalModeArg {
    UnlessTrusted,
    OnFailure,
    OnRequest,
    Never,
}

impl From<ApprovalModeArg> for AskForApproval {
    fn from(value: ApprovalModeArg) -> Self {
        match value {
            ApprovalModeArg::UnlessTrusted => AskForApproval::UnlessTrusted,
            ApprovalModeArg::OnFailure => AskForApproval::OnFailure,
            ApprovalModeArg::OnRequest => AskForApproval::OnRequest,
            ApprovalModeArg::Never => AskForApproval::Never,
        }
    }
}

#[derive(Debug, Clone, Args)]
pub(crate) struct AppServerArgs {
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    #[arg(long, default_value_t = 8787)]
    port: u16,
    #[arg(long)]
    config: Option<PathBuf>,
    #[arg(long = "auth-token")]
    auth_token: Option<String>,
    #[arg(long, default_value_t = false)]
    insecure_no_auth: bool,
    #[arg(long = "cors-origin")]
    cors_origin: Vec<String>,
    #[arg(long, default_value_t = false)]
    stdio: bool,
}

use codesmith_config::MCP_SERVER_DEFINITIONS_KEY;

/// Static snapshot of the container quick start. `docs/DOCKER.md` is the
/// canonical copy: changing the image tag, volume layout, or env var there
/// means updating this string and `docs/CLI.md` / `docs/CLI_cn.md` in the
/// same change.
const DOCKER_USAGE: &str = "\
Run CodeSmith in the published container image:

  docker volume create codesmith-home

  docker run --rm -it \\
    -e CODESMITH_API_KEY=\"$CODESMITH_API_KEY\" \\
    -v codesmith-home:/home/codesmith/.codesmith \\
    -v \"$PWD:/workspace\" \\
    -w /workspace \\
    ghcr.io/camilesing/codesmith:latest

Pinned tags, local image builds, volume ownership, and non-interactive
pipelines: https://github.com/camilesing/CodeSmith/blob/main/docs/DOCKER.md
";

/// True when argv holds exactly one free (non-option) word — the shape in
/// which clap reports `InvalidSubcommand` for a mistyped subcommand name.
/// Free words cannot reach the model: the prompt is delivered only through
/// the `-p`/`--prompt` flag, so a lone bare word can only be a typo, and
/// routing it through `unknown_subcommand_error` gives the user the `-p`
/// hint instead of clap's raw usage error.
pub(crate) fn is_single_bare_word<S: AsRef<std::ffi::OsStr>>(argv: &[S]) -> bool {
    let mut free = 0usize;
    for arg in argv.iter().skip(1) {
        let arg = arg.as_ref();
        if arg == "--" {
            // Everything after the terminator is prompt text by intent.
            return false;
        }
        let Some(text) = arg.to_str() else {
            return false;
        };
        if text.starts_with('-') {
            continue;
        }
        free += 1;
        if free > 1 {
            return false;
        }
    }
    free == 1
}

/// clap's own `unrecognized subcommand` usage error (exit code 2) carrying the
/// two ways out: `-p` to send the word as a prompt, `--help` for the command list.
///
/// Built through the context path rather than `Command::error`, because a raw
/// message is rendered as-is and would drop the `tip:` lines; the context
/// formatter is what draws them.
fn unknown_subcommand_error(word: &str) -> clap::Error {
    let mut cmd = Cli::command();
    let usage = cmd.render_usage();
    let mut err = clap::Error::new(ErrorKind::InvalidSubcommand).with_cmd(&cmd);
    err.insert(
        ContextKind::InvalidSubcommand,
        ContextValue::String(word.to_string()),
    );
    err.insert(ContextKind::Usage, ContextValue::StyledStr(usage));
    err.insert(
        ContextKind::Suggested,
        ContextValue::StyledStrs(vec![
            StyledStr::from(format!(
                "to send this as a prompt, run: codesmith -p {word}"
            )),
            StyledStr::from("run `codesmith --help` to see all commands"),
        ]),
    );
    err
}

pub fn run_cli() -> std::process::ExitCode {
    match main_root::real_main() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            // Use the full anyhow chain so callers see the underlying
            // cause (e.g. the actual TOML parse error with line/column)
            // instead of just the top-level context message. The bare
            // `{err}` Display impl drops the chain — see #767, where
            // users hit "failed to parse config at <path>" with no
            // hint that the real error was a stray BOM or unbalanced
            // quote a few lines down.
            eprint!("{}", format_error_chain(&err));
            std::process::ExitCode::FAILURE
        }
    }
}

/// What `run_cli` prints for a failed run: `error: <err>`, then one
/// `  caused by: <cause>` line per link of the chain below the top.
fn format_error_chain(err: &anyhow::Error) -> String {
    let mut out = format!("error: {err}\n");
    for cause in err.chain().skip(1) {
        out.push_str(&format!("  caused by: {cause}\n"));
    }
    out
}

pub(crate) fn run_login_command(store: &mut ConfigStore, args: LoginArgs) -> Result<()> {
    let secrets = Secrets::auto_detect();
    report_secret_backend_notice(&secrets);
    run_login_command_with_secrets(store, args, &secrets)
}

fn run_login_command_with_secrets(
    store: &mut ConfigStore,
    args: LoginArgs,
    secrets: &Secrets,
) -> Result<()> {
    let provider: ProviderKind = args.provider.unwrap_or(ProviderArg::Deepseek).into();
    store.config.provider = provider;

    let api_key = match args.api_key {
        Some(v) => v,
        None => read_api_key_from_stdin()?,
    };
    write_provider_api_key_to_config(store, provider, &api_key);
    let keyring_saved = write_provider_api_key_to_keyring(secrets, provider, &api_key);
    store.save()?;
    let destination = if keyring_saved {
        format!("{} and {}", store.path().display(), secrets.backend_name())
    } else {
        store.path().display().to_string()
    };
    if provider == ProviderKind::Deepseek {
        println!("logged in using API key mode (deepseek); saved key to {destination}");
    } else {
        println!(
            "logged in using API key mode ({}); saved key to {destination}",
            provider.as_str(),
        );
    }
    Ok(())
}

pub(crate) fn run_logout_command(store: &mut ConfigStore) -> Result<()> {
    run_logout_command_with_secrets(store, &Secrets::auto_detect())
}

fn run_logout_command_with_secrets(store: &mut ConfigStore, secrets: &Secrets) -> Result<()> {
    store.config.api_key = None;
    let mut keyring_failure = None;
    for provider in PROVIDER_LIST {
        clear_provider_api_key_from_config(store, provider);
        // The keyring entry must go for every provider whose config slot is
        // cleared: `auth set --provider openrouter` wrote its key to the
        // platform keyring, and clearing only the active provider's slot
        // left those authenticated while `logout` printed an unqualified
        // "logged out".
        if let Err(err) = clear_provider_api_key_from_keyring(secrets, provider)
            && keyring_failure.is_none()
        {
            keyring_failure = Some(err);
        }
    }
    // A `[[providers.custom]]` entry carries its own key, and the
    // credential store keeps it under the entry id: left alone,
    // `custom_provider = "acme"` kept authenticating after "logged out",
    // and `auth status` / `auth list` never showed it.
    for entry in &mut store.config.providers.custom {
        entry.api_key = None;
        let deleted = secrets.delete(&entry.id).with_context(|| {
            format!(
                "could not delete the custom provider '{}' key from {}",
                entry.id,
                secrets.backend_name()
            )
        });
        if let Err(err) = deleted
            && keyring_failure.is_none()
        {
            keyring_failure = Some(err);
        }
    }
    store.config.auth_mode = None;
    // The config is saved before any keyring failure is returned: the file
    // IS cleared, and keys that are still live in the store must not be
    // reported as "logged out".
    store.save()?;
    if let Some(err) = keyring_failure {
        return Err(err.context("config.toml is cleared, but a key is still in the secret store"));
    }
    println!("logged out");
    Ok(())
}

/// Map [`ProviderKind`] to the canonical provider credential slot.
fn provider_slot(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::Deepseek => "deepseek",
        ProviderKind::NvidiaNim => "nvidia-nim",
        ProviderKind::Openai => "openai",
        ProviderKind::Atlascloud => "atlascloud",
        ProviderKind::WanjieArk => "wanjie-ark",
        ProviderKind::Volcengine => "volcengine",
        ProviderKind::Openrouter => "openrouter",
        ProviderKind::XiaomiMimo => "xiaomi-mimo",
        ProviderKind::Novita => "novita",
        ProviderKind::Fireworks => "fireworks",
        ProviderKind::Siliconflow => "siliconflow",
        ProviderKind::Moonshot => "moonshot",
        ProviderKind::Sglang => "sglang",
        ProviderKind::Vllm => "vllm",
        ProviderKind::Ollama => "ollama",
        ProviderKind::Anthropic => "anthropic",
    }
}

/// Provider order used by the `auth list` and `auth status` outputs.
const PROVIDER_LIST: [ProviderKind; 16] = [
    ProviderKind::Deepseek,
    ProviderKind::NvidiaNim,
    ProviderKind::Openai,
    ProviderKind::Atlascloud,
    ProviderKind::WanjieArk,
    ProviderKind::Volcengine,
    ProviderKind::Openrouter,
    ProviderKind::XiaomiMimo,
    ProviderKind::Novita,
    ProviderKind::Fireworks,
    ProviderKind::Siliconflow,
    ProviderKind::Moonshot,
    ProviderKind::Sglang,
    ProviderKind::Vllm,
    ProviderKind::Ollama,
    ProviderKind::Anthropic,
];

#[cfg(test)]
fn no_keyring_secrets() -> Secrets {
    Secrets::new(std::sync::Arc::new(
        codesmith_secrets::InMemoryKeyringStore::new(),
    ))
}

fn write_provider_api_key_to_keyring(
    secrets: &Secrets,
    provider: ProviderKind,
    api_key: &str,
) -> bool {
    match secrets.set(provider_slot(provider), api_key) {
        Ok(()) => true,
        Err(err) => {
            // The caller still saves the key in plaintext config.toml as the
            // fallback; without this warning the only signal is a missing
            // backend name in the success message, and the user never learns
            // the secret-store write failed (cf. `run_auth_migrate`).
            eprintln!(
                "warning: failed to store API key in {}: {err}",
                secrets.backend_name()
            );
            false
        }
    }
}
/// Whether the runtime reads the secret store for `provider` as it is
/// configured in this file (no CLI or environment override in play).
fn config_reads_secret_store(store: &ConfigStore, provider: ProviderKind) -> bool {
    let provider_cfg = store.config.providers.for_provider(provider);
    let base_url = provider_cfg
        .base_url
        .clone()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            (provider == ProviderKind::Deepseek)
                .then(|| store.config.base_url.clone())
                .flatten()
        })
        .unwrap_or_default();
    let auth_mode = provider_cfg
        .auth_mode
        .clone()
        .or_else(|| store.config.auth_mode.clone());
    !codesmith_config::should_skip_secret_store_for_provider(
        provider,
        &base_url,
        auth_mode.as_deref(),
    )
}

/// Move plaintext keys from config.toml into the configured secret store.
/// Hidden in v0.8.8 because the normal setup path is config/env only.
fn run_auth_migrate(store: &mut ConfigStore, secrets: &Secrets, dry_run: bool) -> Result<()> {
    let mut migrated: Vec<(ProviderKind, &'static str)> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut kept: Vec<&'static str> = Vec::new();

    for provider in PROVIDER_LIST {
        let slot = provider_slot(provider);
        let from_provider_block = store
            .config
            .providers
            .for_provider(provider)
            .api_key
            .clone()
            .filter(|v| !v.trim().is_empty());
        let from_root = (provider == ProviderKind::Deepseek)
            .then(|| store.config.api_key.clone())
            .flatten()
            .filter(|v| !v.trim().is_empty());
        let value = from_provider_block.or(from_root);
        let Some(value) = value else { continue };

        // The runtime reads some providers' keys from config or the
        // environment only; a key moved into the store for one of those
        // was moved out of its only readable source.
        if !config_reads_secret_store(store, provider) {
            kept.push(slot);
            continue;
        }

        if let Ok(Some(existing)) = secrets.get(slot)
            && existing == value
        {
            // Already migrated; safe to strip the file slot.
        } else if dry_run {
            migrated.push((provider, slot));
            continue;
        } else if let Err(err) = secrets.set(slot, &value) {
            warnings.push(format!(
                "skipped {slot}: failed to write to secret store: {err}"
            ));
            continue;
        }
        if !dry_run {
            store.config.providers.for_provider_mut(provider).api_key = None;
            if provider == ProviderKind::Deepseek {
                store.config.api_key = None;
            }
        }
        migrated.push((provider, slot));
    }

    if !dry_run && !migrated.is_empty() {
        store
            .save()
            .context("failed to write updated config.toml")?;
    }

    println!("secret store backend: {}", secrets.backend_name());
    if migrated.is_empty() && kept.is_empty() {
        println!("nothing to migrate (config.toml has no plaintext api_key entries)");
    } else {
        println!(
            "{} {} provider key(s):",
            if dry_run { "would migrate" } else { "migrated" },
            migrated.len()
        );
        for (_, slot) in &migrated {
            println!("  - {slot}");
        }
        if !dry_run {
            println!(
                "config.toml at {} no longer contains api_key entries for migrated providers.",
                store.path().display()
            );
        }
    }
    if !kept.is_empty() {
        println!(
            "kept in config.toml — the runtime reads these keys from config or the environment, never from the secret store:"
        );
        for slot in &kept {
            println!("  - {slot}");
        }
    }
    for w in warnings {
        eprintln!("warning: {w}");
    }
    Ok(())
}
fn write_provider_api_key_to_config(
    store: &mut ConfigStore,
    provider: ProviderKind,
    api_key: &str,
) {
    store.config.provider = provider;
    store.config.auth_mode = Some("api_key".to_string());
    store.config.providers.for_provider_mut(provider).api_key = Some(api_key.to_string());
    if provider == ProviderKind::Deepseek {
        store.config.api_key = Some(api_key.to_string());
        if store.config.default_text_model.is_none() {
            store.config.default_text_model = Some(
                store
                    .config
                    .providers
                    .deepseek
                    .model
                    .clone()
                    .unwrap_or_else(|| "deepseek-v4-pro".to_string()),
            );
        }
    }
}

fn clear_provider_api_key_from_config(store: &mut ConfigStore, provider: ProviderKind) {
    store.config.providers.for_provider_mut(provider).api_key = None;
    if provider == ProviderKind::Deepseek {
        store.config.api_key = None;
    }
}

fn provider_env_set(provider: ProviderKind) -> bool {
    provider_env_value(provider).is_some()
}

fn provider_env_vars(provider: ProviderKind) -> &'static [&'static str] {
    match provider {
        ProviderKind::Deepseek => &["CODESMITH_API_KEY", "DEEPSEEK_API_KEY"],
        ProviderKind::Openrouter => &["OPENROUTER_API_KEY"],
        ProviderKind::XiaomiMimo => &["XIAOMI_MIMO_API_KEY", "XIAOMI_API_KEY", "MIMO_API_KEY"],
        ProviderKind::Novita => &["NOVITA_API_KEY"],
        ProviderKind::NvidiaNim => &["NVIDIA_API_KEY", "NVIDIA_NIM_API_KEY", "CODESMITH_API_KEY"],
        ProviderKind::Fireworks => &["FIREWORKS_API_KEY"],
        ProviderKind::Siliconflow => &["SILICONFLOW_API_KEY"],
        ProviderKind::Moonshot => &["MOONSHOT_API_KEY", "KIMI_API_KEY"],
        ProviderKind::Sglang => &["SGLANG_API_KEY"],
        ProviderKind::Vllm => &["VLLM_API_KEY"],
        ProviderKind::Ollama => &["OLLAMA_API_KEY"],
        ProviderKind::Anthropic => &["ANTHROPIC_API_KEY", "CLAUDE_API_KEY"],
        ProviderKind::Openai => &["OPENAI_API_KEY"],
        ProviderKind::Atlascloud => &["ATLASCLOUD_API_KEY"],
        ProviderKind::Volcengine => &[
            "VOLCENGINE_API_KEY",
            "VOLCENGINE_ARK_API_KEY",
            "ARK_API_KEY",
        ],
        ProviderKind::WanjieArk => &[
            "WANJIE_ARK_API_KEY",
            "WANJIE_API_KEY",
            "WANJIE_MAAS_API_KEY",
        ],
    }
}

fn provider_env_value(provider: ProviderKind) -> Option<(&'static str, String)> {
    provider_env_vars(provider).iter().find_map(|var| {
        std::env::var(var)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(|value| (*var, value))
    })
}

fn provider_config_api_key(store: &ConfigStore, provider: ProviderKind) -> Option<&str> {
    let slot = store
        .config
        .providers
        .for_provider(provider)
        .api_key
        .as_deref();
    let root = (provider == ProviderKind::Deepseek)
        .then_some(store.config.api_key.as_deref())
        .flatten();
    slot.or(root).filter(|v| !v.trim().is_empty())
}

fn provider_config_set(store: &ConfigStore, provider: ProviderKind) -> bool {
    provider_config_api_key(store, provider).is_some()
}

fn provider_keyring_api_key(secrets: &Secrets, provider: ProviderKind) -> Option<String> {
    try_provider_keyring_api_key(secrets, provider)
        .ok()
        .flatten()
}

/// The keyring key, with a store failure kept as `Err` instead of reading
/// as "no key": a locked keyring or an insecurely-permissioned file is not
/// the same as "nothing stored".
fn try_provider_keyring_api_key(
    secrets: &Secrets,
    provider: ProviderKind,
) -> Result<Option<String>> {
    let slot = provider_slot(provider);
    let key = secrets.get(slot).with_context(|| {
        format!(
            "could not read the {slot} key from {}",
            secrets.backend_name()
        )
    })?;
    Ok(key.filter(|v| !v.trim().is_empty()))
}

fn provider_keyring_set(secrets: &Secrets, provider: ProviderKind) -> bool {
    provider_keyring_api_key(secrets, provider).is_some()
}

/// `Err` when the secret store kept the key (it refuses to touch a file
/// with insecure permissions, or the OS keyring is locked): a caller must
/// not report a clean clear while the key is still live in there.
fn clear_provider_api_key_from_keyring(secrets: &Secrets, provider: ProviderKind) -> Result<()> {
    let slot = provider_slot(provider);
    secrets.delete(slot).with_context(|| {
        format!(
            "could not delete the {slot} key from {}",
            secrets.backend_name()
        )
    })
}

fn auth_status_lines(store: &ConfigStore, secrets: &Secrets) -> Vec<String> {
    let provider = store.config.provider;
    let config_key = provider_config_api_key(store, provider);
    let (keyring_key, keyring_error) = match try_provider_keyring_api_key(secrets, provider) {
        Ok(key) => (key, None),
        Err(err) => (None, Some(err)),
    };
    // The runtime never consults the store for a provider whose key comes
    // from config or the environment: a key sitting there is not a source.
    let store_consulted = config_reads_secret_store(store, provider);
    let keyring_key = keyring_key.filter(|_| store_consulted);
    let env_key = provider_env_value(provider);

    let active_source = if config_key.is_some() {
        "config"
    } else if keyring_key.is_some() {
        "secret store"
    } else if env_key.is_some() {
        "env"
    } else {
        "missing"
    };
    let active_last4 = config_key
        .map(last4_label)
        .or_else(|| keyring_key.as_deref().map(last4_label))
        .or_else(|| env_key.as_ref().map(|(_, value)| last4_label(value)));
    let active_label = active_last4
        .map(|last4| format!("{active_source} (last4: {last4})"))
        .unwrap_or_else(|| active_source.to_string());

    let env_var_label = env_key
        .as_ref()
        .map(|(name, _)| (*name).to_string())
        .unwrap_or_else(|| provider_env_vars(provider).join("/"));
    let env_status = env_key
        .as_ref()
        .map(|(_, value)| format!("set, last4: {}", last4_label(value)))
        .unwrap_or_else(|| "unset".to_string());

    vec![
        format!("provider: {}", provider.as_str()),
        format!(
            "auth mode: {}",
            store.config.auth_mode.as_deref().unwrap_or("api_key")
        ),
        format!("active source: {active_label}"),
        if store_consulted {
            "lookup order: config -> secret store -> env".to_string()
        } else {
            "lookup order: config -> env (the runtime does not read the secret store for this provider)"
                .to_string()
        },
        format!(
            "config file: {} ({})",
            store.path().display(),
            source_status(config_key, "missing")
        ),
        format!(
            "secret store: {} ({})",
            secrets.backend_name(),
            if !store_consulted {
                "not consulted for this provider".to_string()
            } else {
                keyring_error
                    .as_ref()
                    .map(|err| format!("error: {err:#}"))
                    .unwrap_or_else(|| source_status(keyring_key.as_deref(), "missing"))
            }
        ),
        format!("env var: {env_var_label} ({env_status})"),
    ]
}

fn source_status(value: Option<&str>, missing_label: &str) -> String {
    value
        .map(|v| format!("set, last4: {}", last4_label(v)))
        .unwrap_or_else(|| missing_label.to_string())
}

fn last4_label(value: &str) -> String {
    let trimmed = value.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 4 {
        return "<redacted>".to_string();
    }
    let last4: String = chars[chars.len() - 4..].iter().collect();
    format!("...{last4}")
}

/// The secret store only warns through `tracing` when it refuses the
/// configured backend and falls back to the file store. That event lands in
/// the file log, which nobody is reading while a key lands in plaintext — the
/// notice is repeated on stderr, where the user is looking.
fn report_secret_backend_notice(secrets: &Secrets) {
    if let Some(notice) = secrets.backend_notice() {
        eprintln!("warning: {notice}");
    }
}

pub(crate) fn run_auth_command(store: &mut ConfigStore, command: AuthCommand) -> Result<()> {
    let secrets = Secrets::auto_detect();
    report_secret_backend_notice(&secrets);
    run_auth_command_with_secrets(store, command, &secrets)
}

fn run_auth_command_with_secrets(
    store: &mut ConfigStore,
    command: AuthCommand,
    secrets: &Secrets,
) -> Result<()> {
    match command {
        AuthCommand::Status => {
            for line in auth_status_lines(store, secrets) {
                println!("{line}");
            }
            Ok(())
        }
        AuthCommand::Set {
            provider,
            api_key,
            api_key_stdin,
        } => {
            let provider: ProviderKind = provider.into();
            let slot = provider_slot(provider);
            if provider == ProviderKind::Ollama && api_key.is_none() && !api_key_stdin {
                store.config.provider = provider;
                let provider_cfg = store.config.providers.for_provider_mut(provider);
                if provider_cfg.base_url.is_none() {
                    provider_cfg.base_url = Some("http://localhost:11434/v1".to_string());
                }
                store.save()?;
                println!(
                    "configured {slot} provider in {} (API key optional)",
                    store.path().display()
                );
                return Ok(());
            }
            let api_key = match (api_key, api_key_stdin) {
                (Some(v), _) => v,
                (None, true) => read_api_key_from_stdin()?,
                (None, false) => prompt_api_key(slot)?,
            };
            write_provider_api_key_to_config(store, provider, &api_key);
            let keyring_saved = write_provider_api_key_to_keyring(secrets, provider, &api_key);
            store.save()?;
            // Don't print the key. Don't echo length.
            if keyring_saved {
                println!(
                    "saved API key for {slot} to {} and {}",
                    store.path().display(),
                    secrets.backend_name()
                );
            } else {
                println!("saved API key for {slot} to {}", store.path().display());
            }
            Ok(())
        }
        AuthCommand::Get { provider } => {
            let provider: ProviderKind = provider.into();
            let slot = provider_slot(provider);
            let in_file = provider_config_set(store, provider);
            let in_keyring = !in_file && provider_keyring_set(secrets, provider);
            let in_env = provider_env_set(provider);
            // Report the highest-priority source that has it.
            let source = if in_file {
                Some("config-file")
            } else if in_keyring {
                Some("secret-store")
            } else if in_env {
                Some("env")
            } else {
                None
            };
            match source {
                Some(source) => println!("{slot}: set (source: {source})"),
                None => println!("{slot}: not set"),
            }
            Ok(())
        }
        AuthCommand::Clear { provider } => {
            let provider: ProviderKind = provider.into();
            let slot = provider_slot(provider);
            clear_provider_api_key_from_config(store, provider);
            let keyring = clear_provider_api_key_from_keyring(secrets, provider);
            store.save()?;
            keyring?;
            println!("cleared API key for {slot} from config and secret store");
            Ok(())
        }
        AuthCommand::List => {
            println!("provider     config store env  active");
            let active_provider = store.config.provider;
            for provider in PROVIDER_LIST {
                let slot = provider_slot(provider);
                let file = provider_config_set(store, provider);
                let keyring = (provider == active_provider && !file)
                    .then(|| provider_keyring_set(secrets, provider));
                let env = provider_env_set(provider);
                let active = if file {
                    "config"
                } else if keyring == Some(true) {
                    "store"
                } else if env {
                    "env"
                } else {
                    "missing"
                };
                println!(
                    "{slot:<12}  {}     {}      {}   {active}",
                    yes_no(file),
                    keyring_status_short(keyring),
                    yes_no(env)
                );
            }
            Ok(())
        }
        AuthCommand::Migrate { dry_run } => run_auth_migrate(store, secrets, dry_run),
    }
}

fn yes_no(b: bool) -> &'static str {
    if b { "yes" } else { "no " }
}

fn keyring_status_short(state: Option<bool>) -> &'static str {
    match state {
        Some(true) => "yes",
        Some(false) => "no ",
        None => "n/a",
    }
}

fn prompt_api_key(slot: &str) -> Result<String> {
    use std::io::{IsTerminal, Write};
    eprint!("Enter API key for {slot}: ");
    io::stderr().flush().ok();
    if !io::stdin().is_terminal() {
        // Non-interactive: read directly without prompting twice.
        return read_api_key_from_stdin();
    }
    let mut buf = String::new();
    io::stdin()
        .read_line(&mut buf)
        .context("failed to read API key from stdin")?;
    let key = buf.trim().to_string();
    if key.is_empty() {
        bail!("empty API key provided");
    }
    Ok(key)
}

pub(crate) fn run_config_command(store: &mut ConfigStore, command: ConfigCommand) -> Result<()> {
    match command {
        ConfigCommand::Get { key } => {
            if let Some(value) = store.config.get_display_value(&key) {
                println!("{value}");
                return Ok(());
            }
            bail!("key not found: {key}");
        }
        ConfigCommand::Set { key, value } => {
            store.config.set_value(&key, &value)?;
            store.save()?;
            println!("set {key}");
            Ok(())
        }
        ConfigCommand::Unset { key } => {
            store.config.unset_value(&key)?;
            store.save()?;
            println!("unset {key}");
            Ok(())
        }
        ConfigCommand::List => {
            for (key, value) in store.config.list_values() {
                println!("{key} = {value}");
            }
            Ok(())
        }
        ConfigCommand::Path => {
            println!("{}", store.path().display());
            Ok(())
        }
        // Needs the full layered load, not the raw file store; dispatched
        // before the store opens (`main_root::dump_effective_config`).
        ConfigCommand::Dump => bail!("`config dump` is dispatched with the layered load"),
    }
}

pub(crate) fn run_model_command(command: ModelCommand) -> Result<()> {
    for line in model_command_lines(command) {
        println!("{line}");
    }
    Ok(())
}

/// The lines a `model` sub-command prints — the listed models, or the
/// resolution — so a test can read what the command reports.
fn model_command_lines(command: ModelCommand) -> Vec<String> {
    let registry = ModelRegistry::default();
    match command {
        ModelCommand::List { provider } => {
            let filter = provider.map(ProviderKind::from);
            registry
                .list()
                .into_iter()
                .filter(|model| match filter {
                    Some(provider) => model.provider == provider,
                    None => true,
                })
                .map(|model| format!("{} ({})", model.id, model.provider.as_str()))
                .collect()
        }
        ModelCommand::Resolve { model, provider } => {
            let resolved = registry.resolve(model.as_deref(), provider.map(ProviderKind::from));
            vec![
                format!("requested: {}", resolved.requested.unwrap_or_default()),
                format!("resolved: {}", resolved.resolved.id),
                format!("provider: {}", resolved.resolved.provider.as_str()),
                format!("used_fallback: {}", resolved.used_fallback),
            ]
        }
    }
}

pub(crate) fn run_thread_command(command: ThreadCommand) -> Result<()> {
    let state = StateStore::open(None)?;
    match command {
        ThreadCommand::List { all, limit } => {
            let threads = state.list_threads(ThreadListFilters {
                include_archived: all,
                limit,
            })?;
            for thread in threads {
                println!(
                    "{} | {} | {} | {}",
                    thread.id,
                    thread
                        .name
                        .clone()
                        .unwrap_or_else(|| "(unnamed)".to_string()),
                    thread.model_provider,
                    thread.cwd.display()
                );
            }
            Ok(())
        }
        ThreadCommand::Read { thread_id } => {
            let thread = state.get_thread(&thread_id)?;
            println!("{}", serde_json::to_string_pretty(&thread)?);
            Ok(())
        }
        ThreadCommand::Resume { thread_id } => {
            println!("resume this thread interactively: codesmith resume {thread_id}");
            Ok(())
        }
        ThreadCommand::Fork { thread_id } => {
            println!("fork this thread into a new session: codesmith fork {thread_id}");
            Ok(())
        }
        ThreadCommand::Archive { thread_id } => {
            state.mark_archived(&thread_id)?;
            println!("archived {thread_id}");
            Ok(())
        }
        ThreadCommand::Unarchive { thread_id } => {
            state.mark_unarchived(&thread_id)?;
            println!("unarchived {thread_id}");
            Ok(())
        }
        ThreadCommand::SetName { thread_id, name } => {
            let mut thread = state
                .get_thread(&thread_id)?
                .with_context(|| format!("thread not found: {thread_id}"))?;
            thread.name = Some(name);
            thread.updated_at = chrono::Utc::now().timestamp();
            state.upsert_thread(&thread)?;
            println!("renamed {thread_id}");
            Ok(())
        }
        ThreadCommand::ClearName { thread_id } => {
            let mut thread = state
                .get_thread(&thread_id)?
                .with_context(|| format!("thread not found: {thread_id}"))?;
            thread.name = None;
            thread.updated_at = chrono::Utc::now().timestamp();
            state.upsert_thread(&thread)?;
            println!("cleared name for {thread_id}");
            Ok(())
        }
    }
}

pub(crate) fn run_sandbox_check(command: String, ask: ApprovalModeArg) -> Result<()> {
    let decision = sandbox_check_decision(&command, ask)?;
    println!(
        "note: decision computed with the built-in default policy (user exec rules not loaded)"
    );
    println!("{}", serde_json::to_string_pretty(&decision)?);
    Ok(())
}

/// The verdict `sandbox check` reports for `command` under the built-in
/// default policy.
fn sandbox_check_decision(command: &str, ask: ApprovalModeArg) -> Result<ExecPolicyDecision> {
    // The same default denied-prefix set the app-server tool channel builds
    // its engine with (`default_denied_exec_prefixes` there) — the old
    // single hardcoded `rm -rf` pattern printed verdicts the real runtime
    // would deny or gate, actively misleading for a diagnostics command.
    // Known limitation: user-configured exec rules are not loaded here;
    // the note in `run_sandbox_check` says so.
    let denied_prefixes = [
        "rm -rf /",
        "rm -rf /*",
        "rm -rf ~",
        "rm -rf $HOME",
        "sudo rm",
        "mkfs",
        "dd if=/dev/zero of=/dev/",
        "chmod -R 777 /",
        "shred /dev/",
        "> /dev/sda",
    ]
    .map(str::to_string)
    .to_vec();
    let engine = ExecPolicyEngine::new(Vec::new(), denied_prefixes);
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    engine.check(ExecPolicyContext {
        command,
        cwd: &cwd.display().to_string(),
        tool: Some("exec_shell"),
        path: None,
        ask_for_approval: ask.into(),
        sandbox_mode: Some("workspace-write"),
    })
}

pub(crate) fn run_app_server_command(args: AppServerArgs) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to create tokio runtime")?;
    if args.stdio {
        return runtime.block_on(run_app_server_stdio(args.config));
    }
    let listen: SocketAddr = format!("{}:{}", args.host, args.port)
        .parse()
        .with_context(|| {
            format!(
                "invalid app-server listen address {}:{}",
                args.host, args.port
            )
        })?;
    runtime.block_on(run_app_server(AppServerOptions {
        listen,
        config_path: args.config,
        auth_token: args.auth_token.or_else(app_server_token_from_env),
        insecure_no_auth: args.insecure_no_auth,
        cors_origins: args.cors_origin,
    }))
}

fn app_server_token_from_env() -> Option<String> {
    std::env::var("CODESMITH_APP_SERVER_TOKEN").ok()
}

pub(crate) fn run_mcp_server_command(store: &mut ConfigStore) -> Result<()> {
    let persisted = load_mcp_server_definitions(store)?;
    let updated = run_stdio_server(persisted)?;
    persist_mcp_server_definitions(store, &updated)
}

fn load_mcp_server_definitions(store: &ConfigStore) -> Result<Vec<McpServerDefinition>> {
    let Some(raw) = store.config.get_value(MCP_SERVER_DEFINITIONS_KEY) else {
        return Ok(Vec::new());
    };

    match parse_mcp_server_definitions(&raw) {
        Ok(definitions) => Ok(definitions),
        Err(err) => {
            eprintln!(
                "warning: failed to parse persisted MCP server definitions ({MCP_SERVER_DEFINITIONS_KEY}): {err}"
            );
            // Quarantine the raw value so the definitions stay
            // recoverable, then ABORT: proceeding with an empty list made
            // the persist below overwrite the user's saved definitions.
            eprintln!(
                "warning: quarantined the raw value to mcp-server-definitions.corrupt.txt in the config directory"
            );
            let _ = std::fs::write(
                codesmith_config::codesmith_home()
                    .map(|home| home.join("mcp-server-definitions.corrupt.txt"))
                    .unwrap_or_else(|_| {
                        std::path::PathBuf::from("mcp-server-definitions.corrupt.txt")
                    }),
                &raw,
            );
            Err(anyhow::anyhow!(
                "refusing to rewrite key {MCP_SERVER_DEFINITIONS_KEY}; \
                 fix or unset it first (the raw value was quarantined)"
            ))
        }
    }
}

fn parse_mcp_server_definitions(raw: &str) -> Result<Vec<McpServerDefinition>> {
    if let Ok(parsed) = serde_json::from_str::<Vec<McpServerDefinition>>(raw) {
        return Ok(parsed);
    }

    let unwrapped: String = serde_json::from_str(raw)
        .with_context(|| format!("invalid JSON payload at key {MCP_SERVER_DEFINITIONS_KEY}"))?;
    serde_json::from_str::<Vec<McpServerDefinition>>(&unwrapped).with_context(|| {
        format!("invalid MCP server definition list in key {MCP_SERVER_DEFINITIONS_KEY}")
    })
}

fn persist_mcp_server_definitions(
    store: &mut ConfigStore,
    definitions: &[McpServerDefinition],
) -> Result<()> {
    let encoded =
        serde_json::to_string(definitions).context("failed to encode MCP server definitions")?;
    store
        .config
        .set_value(MCP_SERVER_DEFINITIONS_KEY, &encoded)?;
    store.save()
}

pub(crate) fn run_metrics_command(args: MetricsArgs) -> Result<()> {
    let since = match args.since.as_deref() {
        Some(s) => {
            Some(metrics::parse_since(s).with_context(|| format!("invalid --since value: {s:?}"))?)
        }
        None => None,
    };
    metrics::run(metrics::MetricsArgs {
        json: args.json,
        since,
    })
}

fn read_api_key_from_stdin() -> Result<String> {
    let mut input = String::new();
    io::stdin()
        .read_to_string(&mut input)
        .context("failed to read api key from stdin")?;
    let key = input.trim().to_string();
    if key.is_empty() {
        bail!("empty API key provided");
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;
    use clap::error::ErrorKind;

    fn parse_ok(argv: &[&str]) -> Cli {
        Cli::try_parse_from(argv).unwrap_or_else(|err| panic!("parse failed for {argv:?}: {err}"))
    }

    fn help_for(argv: &[&str]) -> String {
        let err = Cli::try_parse_from(argv).expect_err("expected --help to short-circuit parsing");
        assert_eq!(err.kind(), ErrorKind::DisplayHelp);
        err.to_string()
    }

    #[test]
    fn clap_command_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    // Regression for #767: `run_cli` prints the full anyhow chain so users
    // see the underlying TOML parser error (line/column, expected token)
    // instead of just the top-level "failed to parse config at <path>"
    // wrapper. anyhow's bare `Display` impl drops the chain — pin what
    // `run_cli` prints, not what anyhow iterates.
    #[test]
    fn anyhow_chain_surfaces_toml_parse_cause() {
        use anyhow::Context;
        let err = Err::<(), _>(anyhow::anyhow!("TOML parse error at line 1, column 20"))
            .context("failed to parse config at C:\\Users\\test\\.codesmith\\config.toml")
            .unwrap_err();

        assert_eq!(
            format_error_chain(&err),
            concat!(
                "error: failed to parse config at C:\\Users\\test\\.codesmith\\config.toml\n",
                "  caused by: TOML parse error at line 1, column 20\n",
            )
        );
        // No cause below the top: no `caused by` line.
        assert_eq!(
            format_error_chain(&anyhow::anyhow!("only a top-level message")),
            "error: only a top-level message\n"
        );
    }

    #[test]
    fn parses_config_command_matrix() {
        let cli = parse_ok(&["codesmith", "config", "get", "provider"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Config(crate::ConfigArgs {
                command: ConfigCommand::Get { ref key }
            })) if key == "provider"
        ));

        let cli = parse_ok(&["codesmith", "config", "set", "model", "deepseek-v4-flash"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Config(crate::ConfigArgs {
                command: ConfigCommand::Set { ref key, ref value }
            })) if key == "model" && value == "deepseek-v4-flash"
        ));

        let cli = parse_ok(&["codesmith", "config", "unset", "model"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Config(crate::ConfigArgs {
                command: ConfigCommand::Unset { ref key }
            })) if key == "model"
        ));

        assert!(matches!(
            parse_ok(&["codesmith", "config", "list"]).command,
            Some(main_root::Commands::Config(crate::ConfigArgs {
                command: ConfigCommand::List
            }))
        ));
        assert!(matches!(
            parse_ok(&["codesmith", "config", "path"]).command,
            Some(main_root::Commands::Config(crate::ConfigArgs {
                command: ConfigCommand::Path
            }))
        ));
    }

    #[test]
    fn parses_update_beta_flag() {
        let cli = parse_ok(&["codesmith", "update"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Update(UpdateArgs {
                beta: false,
                check: false,
                proxy: None
            }))
        ));

        let cli = parse_ok(&["codesmith", "update", "--beta"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Update(UpdateArgs {
                beta: true,
                check: false,
                proxy: None
            }))
        ));

        let cli = parse_ok(&["codesmith", "update", "--check"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Update(UpdateArgs {
                beta: false,
                check: true,
                proxy: None
            }))
        ));

        let cli = parse_ok(&["codesmith", "update", "--proxy", "socks5://127.0.0.1:1080"]);
        let Some(main_root::Commands::Update(args)) = cli.command else {
            panic!("expected update command");
        };
        assert!(!args.beta);
        assert!(!args.check);
        assert_eq!(args.proxy.as_deref(), Some("socks5://127.0.0.1:1080"));
    }

    #[test]
    fn parses_model_command_matrix() {
        let cli = parse_ok(&["codesmith", "model", "list"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Model(ModelArgs {
                command: ModelCommand::List { provider: None }
            }))
        ));

        let cli = parse_ok(&["codesmith", "model", "list", "--provider", "openai"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Model(ModelArgs {
                command: ModelCommand::List {
                    provider: Some(ProviderArg::Openai)
                }
            }))
        ));

        let cli = parse_ok(&["codesmith", "model", "resolve", "deepseek-v4-flash"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Model(ModelArgs {
                command: ModelCommand::Resolve {
                    model: Some(ref model),
                    provider: None
                }
            })) if model == "deepseek-v4-flash"
        ));

        let cli = parse_ok(&[
            "codesmith",
            "model",
            "resolve",
            "--provider",
            "deepseek",
            "deepseek-v4-pro",
        ]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Model(ModelArgs {
                command: ModelCommand::Resolve {
                    model: Some(ref model),
                    provider: Some(ProviderArg::Deepseek)
                }
            })) if model == "deepseek-v4-pro"
        ));
    }

    #[test]
    fn parses_thread_command_matrix() {
        let cli = parse_ok(&["codesmith", "thread", "list", "--all", "--limit", "50"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Thread(ThreadArgs {
                command: ThreadCommand::List {
                    all: true,
                    limit: Some(50)
                }
            }))
        ));

        let cli = parse_ok(&["codesmith", "thread", "read", "thread-1"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Thread(ThreadArgs {
                command: ThreadCommand::Read { ref thread_id }
            })) if thread_id == "thread-1"
        ));

        let cli = parse_ok(&["codesmith", "thread", "resume", "thread-2"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Thread(ThreadArgs {
                command: ThreadCommand::Resume { ref thread_id }
            })) if thread_id == "thread-2"
        ));

        let cli = parse_ok(&["codesmith", "thread", "fork", "thread-3"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Thread(ThreadArgs {
                command: ThreadCommand::Fork { ref thread_id }
            })) if thread_id == "thread-3"
        ));

        let cli = parse_ok(&["codesmith", "thread", "archive", "thread-4"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Thread(ThreadArgs {
                command: ThreadCommand::Archive { ref thread_id }
            })) if thread_id == "thread-4"
        ));

        let cli = parse_ok(&["codesmith", "thread", "unarchive", "thread-5"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Thread(ThreadArgs {
                command: ThreadCommand::Unarchive { ref thread_id }
            })) if thread_id == "thread-5"
        ));

        let cli = parse_ok(&["codesmith", "thread", "set-name", "thread-6", "My Thread"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Thread(ThreadArgs {
                command: ThreadCommand::SetName {
                    ref thread_id,
                    ref name
                }
            })) if thread_id == "thread-6" && name == "My Thread"
        ));

        let cli = parse_ok(&["codesmith", "thread", "clear-name", "thread-7"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Thread(ThreadArgs {
                command: ThreadCommand::ClearName { ref thread_id }
            })) if thread_id == "thread-7"
        ));
    }

    #[test]
    fn deepseek_login_writes_shared_config_and_preserves_tui_defaults() {
        let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "codesmith-cli-login-test-{}-{nanos}.toml",
            std::process::id()
        ));
        let mut store = ConfigStore::load(Some(path.clone())).expect("store should load");
        let secrets = no_keyring_secrets();

        run_login_command_with_secrets(
            &mut store,
            LoginArgs {
                provider: Some(ProviderArg::Deepseek),
                api_key: Some("sk-test".to_string()),
            },
            &secrets,
        )
        .expect("login should write config");

        assert_eq!(store.config.api_key.as_deref(), Some("sk-test"));
        assert_eq!(
            store.config.providers.deepseek.api_key.as_deref(),
            Some("sk-test")
        );
        assert_eq!(
            store.config.default_text_model.as_deref(),
            Some("deepseek-v4-pro")
        );
        let saved = std::fs::read_to_string(&path).expect("config should be written");
        assert!(saved.contains("api_key = \"sk-test\""));
        assert!(saved.contains("default_text_model = \"deepseek-v4-pro\""));

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn parses_auth_subcommand_matrix() {
        let cli = parse_ok(&["codesmith", "auth", "set", "--provider", "deepseek"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Auth(AuthArgs {
                command: AuthCommand::Set {
                    provider: ProviderArg::Deepseek,
                    api_key: None,
                    api_key_stdin: false,
                }
            }))
        ));

        let cli = parse_ok(&[
            "codesmith",
            "auth",
            "set",
            "--provider",
            "openrouter",
            "--api-key-stdin",
        ]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Auth(AuthArgs {
                command: AuthCommand::Set {
                    provider: ProviderArg::Openrouter,
                    api_key: None,
                    api_key_stdin: true,
                }
            }))
        ));

        let cli = parse_ok(&["codesmith", "auth", "get", "--provider", "novita"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Auth(AuthArgs {
                command: AuthCommand::Get {
                    provider: ProviderArg::Novita
                }
            }))
        ));

        let cli = parse_ok(&["codesmith", "auth", "clear", "--provider", "nvidia-nim"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Auth(AuthArgs {
                command: AuthCommand::Clear {
                    provider: ProviderArg::NvidiaNim
                }
            }))
        ));

        let cli = parse_ok(&["codesmith", "auth", "set", "--provider", "fireworks"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Auth(AuthArgs {
                command: AuthCommand::Set {
                    provider: ProviderArg::Fireworks,
                    api_key: None,
                    api_key_stdin: false,
                }
            }))
        ));

        let cli = parse_ok(&["codesmith", "auth", "set", "--provider", "siliconflow"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Auth(AuthArgs {
                command: AuthCommand::Set {
                    provider: ProviderArg::Siliconflow,
                    api_key: None,
                    api_key_stdin: false,
                }
            }))
        ));

        let cli = parse_ok(&["codesmith", "auth", "set", "--provider", "moonshot"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Auth(AuthArgs {
                command: AuthCommand::Set {
                    provider: ProviderArg::Moonshot,
                    api_key: None,
                    api_key_stdin: false,
                }
            }))
        ));

        let cli = parse_ok(&["codesmith", "auth", "set", "--provider", "wanjie-ark"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Auth(AuthArgs {
                command: AuthCommand::Set {
                    provider: ProviderArg::WanjieArk,
                    api_key: None,
                    api_key_stdin: false,
                }
            }))
        ));

        let cli = parse_ok(&["codesmith", "auth", "get", "--provider", "sglang"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Auth(AuthArgs {
                command: AuthCommand::Get {
                    provider: ProviderArg::Sglang
                }
            }))
        ));

        let cli = parse_ok(&["codesmith", "auth", "get", "--provider", "vllm"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Auth(AuthArgs {
                command: AuthCommand::Get {
                    provider: ProviderArg::Vllm
                }
            }))
        ));

        let cli = parse_ok(&["codesmith", "auth", "set", "--provider", "ollama"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Auth(AuthArgs {
                command: AuthCommand::Set {
                    provider: ProviderArg::Ollama,
                    api_key: None,
                    api_key_stdin: false,
                }
            }))
        ));

        let cli = parse_ok(&["codesmith", "auth", "list"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Auth(AuthArgs {
                command: AuthCommand::List
            }))
        ));

        let cli = parse_ok(&["codesmith", "auth", "migrate"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Auth(AuthArgs {
                command: AuthCommand::Migrate { dry_run: false }
            }))
        ));

        let cli = parse_ok(&["codesmith", "auth", "migrate", "--dry-run"]);
        assert!(matches!(
            cli.command,
            Some(main_root::Commands::Auth(AuthArgs {
                command: AuthCommand::Migrate { dry_run: true }
            }))
        ));
    }

    #[test]
    fn auth_set_writes_to_shared_config_file() {
        use codesmith_secrets::{InMemoryKeyringStore, KeyringStore};
        use std::sync::Arc;

        let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "codesmith-cli-auth-set-test-{}-{nanos}.toml",
            std::process::id()
        ));
        let mut store = ConfigStore::load(Some(path.clone())).expect("store should load");
        let inner = Arc::new(InMemoryKeyringStore::new());
        let secrets = Secrets::new(inner.clone());

        run_auth_command_with_secrets(
            &mut store,
            AuthCommand::Set {
                provider: ProviderArg::Deepseek,
                api_key: Some("sk-keyring".to_string()),
                api_key_stdin: false,
            },
            &secrets,
        )
        .expect("set should succeed");

        assert_eq!(store.config.api_key.as_deref(), Some("sk-keyring"));
        assert_eq!(
            store.config.providers.deepseek.api_key.as_deref(),
            Some("sk-keyring")
        );
        let saved = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(saved.contains("api_key = \"sk-keyring\""));
        assert_eq!(
            inner.get("deepseek").unwrap().as_deref(),
            Some("sk-keyring")
        );

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn auth_set_ollama_accepts_empty_key_and_records_base_url() {
        let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "codesmith-cli-auth-ollama-test-{}-{nanos}.toml",
            std::process::id()
        ));
        let mut store = ConfigStore::load(Some(path.clone())).expect("store should load");
        let secrets = no_keyring_secrets();

        run_auth_command_with_secrets(
            &mut store,
            AuthCommand::Set {
                provider: ProviderArg::Ollama,
                api_key: None,
                api_key_stdin: false,
            },
            &secrets,
        )
        .expect("ollama auth set should not require a key");

        assert_eq!(store.config.provider, ProviderKind::Ollama);
        assert_eq!(
            store.config.providers.ollama.base_url.as_deref(),
            Some("http://localhost:11434/v1")
        );
        assert_eq!(store.config.providers.ollama.api_key, None);

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn auth_status_and_list_only_probe_active_provider_keyring() {
        use codesmith_secrets::{KeyringStore, SecretsError};
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct RecordingStore {
            gets: Mutex<Vec<String>>,
        }

        impl KeyringStore for RecordingStore {
            fn get(&self, key: &str) -> Result<Option<String>, SecretsError> {
                self.gets.lock().unwrap().push(key.to_string());
                Ok(None)
            }

            fn set(&self, _key: &str, _value: &str) -> Result<(), SecretsError> {
                Ok(())
            }

            fn delete(&self, _key: &str) -> Result<(), SecretsError> {
                Ok(())
            }

            fn backend_name(&self) -> &'static str {
                "recording"
            }
        }

        let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "codesmith-cli-auth-active-keyring-test-{}-{nanos}.toml",
            std::process::id()
        ));
        let mut store = ConfigStore::load(Some(path.clone())).expect("store should load");
        store.config.provider = ProviderKind::Deepseek;
        let inner = Arc::new(RecordingStore::default());
        let secrets = Secrets::new(inner.clone());

        run_auth_command_with_secrets(&mut store, AuthCommand::Status, &secrets)
            .expect("status should succeed");
        run_auth_command_with_secrets(&mut store, AuthCommand::List, &secrets)
            .expect("list should succeed");

        // Set and Clear cross the store too (write/delete paths) — neither
        // probes with a get, so the recorded get sequence is unchanged.
        run_auth_command_with_secrets(
            &mut store,
            AuthCommand::Set {
                provider: ProviderArg::Deepseek,
                api_key: Some("sk-recording".to_string()),
                api_key_stdin: false,
            },
            &secrets,
        )
        .expect("set should succeed");
        run_auth_command_with_secrets(
            &mut store,
            AuthCommand::Clear {
                provider: ProviderArg::Deepseek,
            },
            &secrets,
        )
        .expect("clear should succeed");

        assert_eq!(
            inner.gets.lock().unwrap().as_slice(),
            ["deepseek", "deepseek"]
        );

        let _ = std::fs::remove_file(path);
    }

    /// Found in the review: every secret-store delete can fail (the file
    /// store refuses insecure permissions, the OS keyring is locked) and
    /// the failure was discarded — `logout` and `auth clear` printed
    /// success while the keys stayed live in the store.
    #[test]
    fn a_failing_secret_store_delete_is_reported() {
        use codesmith_secrets::{KeyringStore, SecretsError};

        /// A store that cannot be touched at all.
        struct LockedStore;
        impl KeyringStore for LockedStore {
            fn get(&self, _key: &str) -> Result<Option<String>, SecretsError> {
                Err(SecretsError::Keyring("locked".to_string()))
            }
            fn set(&self, _key: &str, _value: &str) -> Result<(), SecretsError> {
                Err(SecretsError::Keyring("locked".to_string()))
            }
            fn delete(&self, _key: &str) -> Result<(), SecretsError> {
                Err(SecretsError::Keyring("locked".to_string()))
            }
            fn backend_name(&self) -> &'static str {
                "system keyring"
            }
        }

        let secrets = Secrets::new(std::sync::Arc::new(LockedStore));

        let mut store = ConfigStore::load(Some(temp_store_path("locked-logout"))).expect("store");
        let err = run_logout_command_with_secrets(&mut store, &secrets)
            .expect_err("logout must not report success");
        assert!(
            format!("{err:#}").contains("still in the secret store"),
            "{err:#}"
        );
        assert!(
            store.config.api_key.is_none(),
            "the config is cleared regardless"
        );

        let mut store = ConfigStore::load(Some(temp_store_path("locked-clear"))).expect("store");
        let err = run_auth_command_with_secrets(
            &mut store,
            AuthCommand::Clear {
                provider: ProviderArg::Deepseek,
            },
            &secrets,
        )
        .expect_err("clear must not report success");
        assert!(
            format!("{err:#}").contains("could not delete the deepseek key"),
            "{err:#}"
        );

        // `auth status` names the failure instead of reading it as "missing".
        store.config.provider = ProviderKind::Deepseek;
        let lines = auth_status_lines(&store, &secrets);
        assert!(
            lines.iter().any(|l| l
                .contains("secret store: system keyring (error: could not read the deepseek key")),
            "{lines:?}"
        );
    }

    /// Found in the review: `auth migrate` moved a vLLM key into the
    /// secret store and deleted it from config.toml — and the runtime does
    /// not read the store for vLLM, so from then on the request went out
    /// with no key at all.
    #[test]
    fn auth_migrate_keeps_a_key_the_runtime_would_not_find_in_the_store() {
        use codesmith_secrets::{InMemoryKeyringStore, KeyringStore};

        let mut store = ConfigStore::load(Some(temp_store_path("migrate-local"))).expect("store");
        store.config.provider = ProviderKind::Vllm;
        store
            .config
            .providers
            .for_provider_mut(ProviderKind::Vllm)
            .api_key = Some("local-gateway-key".to_string());
        let inner = std::sync::Arc::new(InMemoryKeyringStore::new());
        let secrets = Secrets::new(inner.clone());

        run_auth_command_with_secrets(
            &mut store,
            AuthCommand::Migrate { dry_run: false },
            &secrets,
        )
        .expect("migrate should succeed");

        assert_eq!(
            store
                .config
                .providers
                .for_provider(ProviderKind::Vllm)
                .api_key
                .as_deref(),
            Some("local-gateway-key"),
            "the key stays where the runtime reads it"
        );
        assert_eq!(
            inner.get("vllm").unwrap(),
            None,
            "nothing moved into the store"
        );

        // The status block does not name the store as a source for it.
        store
            .config
            .providers
            .for_provider_mut(ProviderKind::Vllm)
            .api_key = None;
        inner.set("vllm", "invisible-to-the-runtime").expect("seed");
        let lines = auth_status_lines(&store, &secrets);
        assert!(
            lines.iter().any(|l| l.contains("active source: missing")),
            "a key the runtime cannot read is not an active source: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("secret store") && l.contains("not consulted")),
            "{lines:?}"
        );
    }

    #[test]
    fn logout_removes_plaintext_provider_keys() {
        let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "deepseek-cli-logout-test-{}-{nanos}.toml",
            std::process::id()
        ));
        let mut store = ConfigStore::load(Some(path.clone())).expect("store should load");
        store.config.api_key = Some("sk-stale".to_string());
        store.config.providers.deepseek.api_key = Some("sk-stale".to_string());
        store.config.providers.fireworks.api_key = Some("fw-stale".to_string());
        // Found in the review: a custom provider's key is a credential too
        // — `logout` used to leave it, so `custom_provider = "acme"` kept
        // authenticating.
        store
            .config
            .providers
            .custom
            .push(codesmith_config::CustomProviderToml {
                id: "acme".to_string(),
                api_key: Some("sk-acme".to_string()),
                ..Default::default()
            });
        store.save().unwrap();

        let secrets = no_keyring_secrets();

        run_logout_command_with_secrets(&mut store, &secrets).expect("logout should succeed");

        assert!(store.config.api_key.is_none());
        assert!(store.config.providers.deepseek.api_key.is_none());
        assert!(store.config.providers.fireworks.api_key.is_none());
        assert_eq!(
            store.config.providers.custom[0].api_key, None,
            "a custom provider's key goes too"
        );

        let _ = std::fs::remove_file(path);
    }

    /// Found in the review: `/logout` once stripped `api_key` lines from
    /// config.toml by text, which took the Tavily/Bocha `[search]` key and
    /// the `[vision_model]` key with it (web search and image analysis
    /// stopped after the user only signed out of the chat provider) and
    /// missed a provider key written in dotted form. The clearing is
    /// structural now; this pins what it must and must not touch.
    #[test]
    fn logout_clears_chat_provider_keys_only() {
        let path = temp_store_path("logout-scope");
        std::fs::write(
            &path,
            concat!(
                "api_key = \"sk-root\"\n",
                "providers.openai.api_key = \"sk-openai-dotted\"\n",
                "[search]\n",
                "api_key = \"tvly-search\"\n",
                "[vision_model]\n",
                "model = \"gpt-4o-mini\"\n",
                "api_key = \"sk-vision\"\n",
            ),
        )
        .unwrap();
        let mut store = ConfigStore::load(Some(path.clone())).expect("store should load");

        run_logout_command_with_secrets(&mut store, &no_keyring_secrets())
            .expect("logout should succeed");

        let after = std::fs::read_to_string(&path).unwrap();
        assert!(!after.contains("sk-root"), "{after}");
        assert!(
            !after.contains("sk-openai-dotted"),
            "a dotted provider key is cleared too: {after}"
        );
        assert!(
            after.contains("tvly-search"),
            "the search key is not the chat provider's: {after}"
        );
        assert!(
            after.contains("sk-vision"),
            "the vision key is not the chat provider's: {after}"
        );
    }

    #[test]
    fn auth_migrate_moves_plaintext_keys_into_keyring_and_strips_file() {
        use codesmith_secrets::{InMemoryKeyringStore, KeyringStore};
        use std::sync::Arc;

        let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "deepseek-cli-auth-migrate-test-{}-{nanos}.toml",
            std::process::id()
        ));
        let mut store = ConfigStore::load(Some(path.clone())).expect("store should load");
        store.config.api_key = Some("sk-deep".to_string());
        store.config.providers.deepseek.api_key = Some("sk-deep".to_string());
        store.config.providers.openrouter.api_key = Some("or-key".to_string());
        store.config.providers.novita.api_key = Some("nv-key".to_string());
        store.save().unwrap();

        let inner = Arc::new(InMemoryKeyringStore::new());
        let secrets = Secrets::new(inner.clone());

        run_auth_command_with_secrets(
            &mut store,
            AuthCommand::Migrate { dry_run: false },
            &secrets,
        )
        .expect("migrate should succeed");

        assert_eq!(inner.get("deepseek").unwrap(), Some("sk-deep".to_string()));
        assert_eq!(inner.get("openrouter").unwrap(), Some("or-key".to_string()));
        assert_eq!(inner.get("novita").unwrap(), Some("nv-key".to_string()));

        // Config file must no longer contain the api keys.
        assert!(store.config.api_key.is_none());
        assert!(store.config.providers.deepseek.api_key.is_none());
        assert!(store.config.providers.openrouter.api_key.is_none());
        assert!(store.config.providers.novita.api_key.is_none());

        let saved = std::fs::read_to_string(&path).expect("config exists post-migrate");
        assert!(!saved.contains("sk-deep"), "plaintext leaked: {saved}");
        assert!(!saved.contains("or-key"), "plaintext leaked: {saved}");
        assert!(!saved.contains("nv-key"), "plaintext leaked: {saved}");

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn auth_migrate_dry_run_does_not_modify_anything() {
        use codesmith_secrets::{InMemoryKeyringStore, KeyringStore};
        use std::sync::Arc;

        let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "deepseek-cli-auth-migrate-dry-{}-{nanos}.toml",
            std::process::id()
        ));
        let mut store = ConfigStore::load(Some(path.clone())).expect("store should load");
        store.config.providers.openrouter.api_key = Some("or-stay".to_string());
        store.save().unwrap();

        let inner = Arc::new(InMemoryKeyringStore::new());
        let secrets = Secrets::new(inner.clone());

        run_auth_command_with_secrets(&mut store, AuthCommand::Migrate { dry_run: true }, &secrets)
            .expect("dry-run should succeed");

        assert_eq!(inner.get("openrouter").unwrap(), None);
        assert_eq!(
            store.config.providers.openrouter.api_key.as_deref(),
            Some("or-stay")
        );

        let _ = std::fs::remove_file(path);
    }

    // §D2 slice 46 — `--custom-provider <id>` env forwarding + guards.

    #[test]
    fn custom_provider_conflicts_with_provider_flag() {
        // clap `conflicts_with = "provider"` rejects the combination at parse.
        let err = Cli::try_parse_from([
            "deepseek",
            "--provider",
            "openai",
            "--custom-provider",
            "acme",
        ])
        .expect_err("conflicting flags must be rejected");
        assert!(
            err.to_string().contains("cannot be used with"),
            "unexpected: {err}"
        );
    }

    #[test]
    fn custom_provider_flag_reaches_config_and_fails_loud_on_unknown_id() {
        // Before the fold in `load_config_from_cli_with_exec_model` the flag
        // parsed and was dropped, so an unknown id loaded a config silently.
        let _guard = codesmith_agent_runtime::test_support::lock_test_env();
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[[providers.custom]]\nid = \"other\"\nbase_url = \"https://gateway.example/v1\"\n",
        )
        .expect("write config");
        let cli = parse_ok(&[
            "codesmith",
            "--config",
            config_path.to_str().expect("utf8 path"),
            "--custom-provider",
            "acme",
        ]);
        let err = main_root::load_config_from_cli(&cli).expect_err("unknown custom id must fail");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("custom_provider 'acme' has no matching [[providers.custom]] entry"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn known_subcommands_still_parse_before_prompt_tail() {
        let cli = parse_ok(&["codesmith", "doctor"]);

        assert!(cli.prompt.is_empty());
        assert!(matches!(cli.command, Some(main_root::Commands::Doctor(_))));
    }

    #[test]
    fn unknown_subcommand_error_uses_clap_usage_shape() {
        let err = unknown_subcommand_error("docotr");

        assert_eq!(err.kind(), ErrorKind::InvalidSubcommand);
        let rendered = err.to_string();
        for token in [
            "error: unrecognized subcommand 'docotr'",
            "tip: to send this as a prompt, run: codesmith -p docotr",
            "tip: run `codesmith --help` to see all commands",
            "Usage:",
            "[OPTIONS] [COMMAND]",
        ] {
            assert!(
                rendered.contains(token),
                "missing {token:?} in:\n{rendered}"
            );
        }
    }

    #[test]
    fn version_and_docker_are_subcommands() {
        assert!(matches!(
            parse_ok(&["codesmith", "version"]).command,
            Some(main_root::Commands::Version)
        ));
        assert!(matches!(
            parse_ok(&["codesmith", "docker"]).command,
            Some(main_root::Commands::Docker)
        ));

        let rendered = Cli::command().render_version();
        assert!(rendered.starts_with("codesmith "), "{rendered}");
        assert!(
            DOCKER_USAGE.contains("ghcr.io/camilesing/codesmith"),
            "docker help must name the published image"
        );
    }

    #[test]
    fn root_help_surface_contains_expected_subcommands_and_globals() {
        let rendered = help_for(&["deepseek", "--help"]);

        for token in [
            "run",
            "doctor",
            "models",
            "sessions",
            "resume",
            "setup",
            "login",
            "logout",
            "auth",
            "mcp-server",
            "config",
            "model",
            "thread",
            "sandbox",
            "app-server",
            "completion",
            "metrics",
            "docker",
            "version",
            "--provider",
            "--model",
            "--config",
            "--profile",
            "--output-mode",
            "--log-level",
            "--telemetry",
            "--base-url",
            "--api-key",
            "--approval-policy",
            "--sandbox-mode",
            "--skip-onboarding",
            "--continue",
            "--prompt",
        ] {
            assert!(
                rendered.contains(token),
                "expected help to contain token: {token}"
            );
        }
        // TUI-era terminal-chrome flags are gone with the ratatui frontend.
        for gone in ["--no-alt-screen", "--mouse-capture", "--no-mouse-capture"] {
            assert!(
                !rendered.contains(gone),
                "expected help to no longer contain token: {gone}"
            );
        }
    }

    #[test]
    fn subcommand_help_surfaces_are_stable() {
        let cases = [
            ("config", vec!["get", "set", "unset", "list", "path"]),
            ("model", vec!["list", "resolve"]),
            (
                "thread",
                vec![
                    "list",
                    "read",
                    "resume",
                    "fork",
                    "archive",
                    "unarchive",
                    "set-name",
                    "clear-name",
                ],
            ),
            ("sandbox", vec!["check"]),
            (
                "exec",
                vec![
                    "--auto",
                    "--json",
                    "--resume",
                    "--session-id",
                    "--continue",
                    "--output-format",
                    "stream-json",
                ],
            ),
            (
                "app-server",
                vec!["--host", "--port", "--config", "--stdio"],
            ),
            (
                "completion",
                vec![
                    "<SHELL>",
                    "bash",
                    "source <(codesmith completion bash)",
                    "~/.local/share/bash-completion/completions/codesmith",
                    "fpath=(~/.zfunc $fpath)",
                    "codesmith completion fish > ~/.config/fish/completions/codesmith.fish",
                    "codesmith completion powershell | Out-String | Invoke-Expression",
                ],
            ),
            ("metrics", vec!["--json", "--since"]),
        ];

        for (subcommand, expected_tokens) in cases {
            let argv = ["deepseek", subcommand, "--help"];
            let rendered = help_for(&argv);
            for token in expected_tokens {
                assert!(
                    rendered.contains(token),
                    "expected help for `{subcommand}` to include `{token}`"
                );
            }
        }
    }

    // === pure CLI helpers ====================================================

    #[test]
    fn single_bare_word_detection_matches_a_mistyped_subcommand() {
        assert!(is_single_bare_word(&["codesmith", "docotr"]));
        assert!(is_single_bare_word(&["codesmith", "run"]));
        // Flags never count as free words: a flag plus one word still
        // leaves exactly one free word.
        assert!(is_single_bare_word(&["codesmith", "-p", "hello"]));
        assert!(!is_single_bare_word(&["codesmith"]));
        assert!(!is_single_bare_word(&["codesmith", "one", "two"]));
        // Everything after the terminator is prompt text by intent.
        assert!(!is_single_bare_word(&["codesmith", "--", "one", "two"]));
    }

    #[test]
    fn approval_mode_arg_maps_onto_the_runtime_mode() {
        use codesmith_agent_runtime::mode::ApprovalMode;
        assert_eq!(
            AskForApproval::from(ApprovalModeArg::UnlessTrusted),
            AskForApproval::UnlessTrusted
        );
        assert_eq!(
            AskForApproval::from(ApprovalModeArg::OnFailure),
            AskForApproval::OnFailure
        );
        assert_eq!(
            AskForApproval::from(ApprovalModeArg::OnRequest),
            AskForApproval::OnRequest
        );
        assert_eq!(
            AskForApproval::from(ApprovalModeArg::Never),
            AskForApproval::Never
        );
        assert_eq!(ApprovalMode::Suggest, ApprovalMode::default());
    }

    #[test]
    fn last4_label_redacts_short_keys_and_tails_long_ones() {
        assert_eq!(last4_label("abcd"), "<redacted>");
        assert_eq!(last4_label("  "), "<redacted>");
        assert_eq!(last4_label("sk-abcdefgh1234"), "...1234");
        // CJK tails count characters, not bytes.
        assert_eq!(last4_label("密钥一二三四五六"), "...三四五六");
        assert_eq!(source_status(None, "missing"), "missing");
        assert_eq!(
            source_status(Some("sk-abcdefgh1234"), "missing"),
            "set, last4: ...1234"
        );
    }

    fn temp_store_path(label: &str) -> std::path::PathBuf {
        let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
        std::env::temp_dir().join(format!(
            "codesmith-cli-libtest-{label}-{}-{nanos}.toml",
            std::process::id()
        ))
    }

    #[test]
    fn provider_key_lookup_reads_slot_then_root_and_skips_blanks() {
        use codesmith_secrets::KeyringStore;

        let path = temp_store_path("provslot");
        let mut store = ConfigStore::load(Some(path.clone())).expect("store");

        // Blank values never count as configured.
        store.config.providers.deepseek.api_key = Some("   ".to_string());
        assert_eq!(
            provider_config_api_key(&store, ProviderKind::Deepseek),
            None
        );
        assert!(!provider_config_set(&store, ProviderKind::Deepseek));

        // The provider slot wins over the legacy root key.
        store.config.providers.deepseek.api_key = Some("sk-deepseek-9876".to_string());
        assert_eq!(
            provider_config_api_key(&store, ProviderKind::Deepseek),
            Some("sk-deepseek-9876")
        );

        // Deepseek also honors the root `api_key` fallback.
        store.config.providers.deepseek.api_key = None;
        store.config.api_key = Some("sk-root-4321".to_string());
        assert_eq!(
            provider_config_api_key(&store, ProviderKind::Deepseek),
            Some("sk-root-4321")
        );
        // Other providers do not read the root slot.
        assert_eq!(provider_config_api_key(&store, ProviderKind::Novita), None);

        // The keyring half trims blanks too.
        let inner = std::sync::Arc::new(codesmith_secrets::InMemoryKeyringStore::new());
        inner.set("novita", "nv-11112222").expect("seed keyring");
        inner.set("moonshot", "   ").expect("seed blank");
        let secrets = Secrets::new(inner);
        assert_eq!(
            provider_keyring_api_key(&secrets, ProviderKind::Novita),
            Some("nv-11112222".to_string())
        );
        assert_eq!(
            provider_keyring_api_key(&secrets, ProviderKind::Moonshot),
            None
        );
        assert!(!provider_keyring_set(&secrets, ProviderKind::Deepseek));

        let _ = std::fs::remove_file(path);
    }

    /// The status block reports the active source by lookup order, with the
    /// last-4 label of whichever key is active.
    #[test]
    fn auth_status_lines_name_the_active_source() {
        use codesmith_secrets::KeyringStore;

        let _guard = codesmith_agent_runtime::test_support::lock_test_env();
        let _removed: Vec<_> = provider_env_vars(ProviderKind::Deepseek)
            .iter()
            .map(|&var| codesmith_agent_runtime::test_support::EnvVarGuard::remove(var))
            .collect();

        let path = temp_store_path("status");
        let mut store = ConfigStore::load(Some(path.clone())).expect("store");
        store.config.provider = ProviderKind::Deepseek;
        let inner = std::sync::Arc::new(codesmith_secrets::InMemoryKeyringStore::new());
        let secrets = Secrets::new(inner.clone());

        // Nothing anywhere: missing.
        let lines = auth_status_lines(&store, &secrets);
        assert!(
            lines.iter().any(|l| l.contains("active source: missing")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("env var: CODESMITH_API_KEY/DEEPSEEK_API_KEY (unset)")),
            "{lines:?}"
        );

        // Config wins over everything.
        store.config.providers.deepseek.api_key = Some("sk-config-1111".to_string());
        let lines = auth_status_lines(&store, &secrets);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("active source: config (last4: ...1111)")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("config file: ") && l.ends_with("(set, last4: ...1111)")),
            "{lines:?}"
        );

        // Then the secret store.
        store.config.providers.deepseek.api_key = None;
        inner.set("deepseek", "kr-secret-2222").expect("seed");
        let lines = auth_status_lines(&store, &secrets);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("active source: secret store (last4: ...2222)")),
            "{lines:?}"
        );

        // Then the environment.
        inner.delete("deepseek").expect("clear");
        let _env = codesmith_agent_runtime::test_support::EnvVarGuard::set(
            "DEEPSEEK_API_KEY",
            "env-key-3333",
        );
        let lines = auth_status_lines(&store, &secrets);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("active source: env (last4: ...3333)")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("env var: DEEPSEEK_API_KEY (set, last4: ...3333)")),
            "{lines:?}"
        );

        let _ = std::fs::remove_file(path);
    }

    /// Found in the review: three rows of the CLI's env table disagreed
    /// with the resolver the runtime actually uses
    /// (`codesmith_secrets::env_for`): `auth status` reported "env unset"
    /// with `CODESMITH_API_KEY` exported, and "set" for nvidia-nim with
    /// only `DEEPSEEK_API_KEY`. Every var the CLI reads must be one the
    /// resolver reads.
    #[test]
    fn the_env_table_agrees_with_the_runtime_resolver() {
        let _guard = codesmith_agent_runtime::test_support::lock_test_env();
        for provider in PROVIDER_LIST {
            let vars = provider_env_vars(provider);
            let _removed: Vec<_> = vars
                .iter()
                .map(|&var| codesmith_agent_runtime::test_support::EnvVarGuard::remove(var))
                .collect();
            for &var in vars {
                let value = format!("via-{var}");
                let _set = codesmith_agent_runtime::test_support::EnvVarGuard::set(var, &value);
                assert_eq!(
                    provider_env_value(provider).map(|(name, _)| name),
                    Some(var),
                    "{provider:?}: the CLI must read {var}"
                );
                assert_eq!(
                    codesmith_secrets::env_for(provider.as_str()).as_deref(),
                    Some(value.as_str()),
                    "{provider:?}: the runtime resolver must read {var}"
                );
            }
        }
    }

    #[test]
    fn app_server_token_comes_from_the_environment() {
        let _guard = codesmith_agent_runtime::test_support::lock_test_env();
        let _removed = codesmith_agent_runtime::test_support::EnvVarGuard::remove(
            "CODESMITH_APP_SERVER_TOKEN",
        );
        assert_eq!(app_server_token_from_env(), None);
        let _set = codesmith_agent_runtime::test_support::EnvVarGuard::set(
            "CODESMITH_APP_SERVER_TOKEN",
            "token-1",
        );
        assert_eq!(app_server_token_from_env(), Some("token-1".to_string()));
    }

    fn sample_definition() -> McpServerDefinition {
        McpServerDefinition {
            config: codesmith_mcp::McpServerConfig {
                name: "srv".to_string(),
                command: "node".to_string(),
                args: vec!["--stdio".to_string()],
                env: std::collections::HashMap::new(),
                enabled: true,
            },
            filter: Default::default(),
        }
    }

    #[test]
    fn mcp_definitions_parse_direct_and_wrapped_payloads() {
        let defs = vec![sample_definition()];
        let expected = serde_json::to_string(&defs).expect("encode");
        let direct = expected.clone();
        let parsed = parse_mcp_server_definitions(&direct).expect("direct");
        assert_eq!(serde_json::to_string(&parsed).expect("re-encode"), expected);

        // The legacy wrapped form: a JSON string containing the JSON list.
        let wrapped = serde_json::to_string(&direct).expect("wrap");
        let parsed = parse_mcp_server_definitions(&wrapped).expect("wrapped");
        assert_eq!(serde_json::to_string(&parsed).expect("re-encode"), expected);

        let err = parse_mcp_server_definitions("not json at all").expect_err("invalid json");
        assert!(err.to_string().contains("invalid JSON payload"), "{err:#}");
        // A raw sequence that is not a definition list fails at the payload
        // stage (it is not a JSON string either).
        let err = parse_mcp_server_definitions("[{\"config\": null}]").expect_err("bad payload");
        assert!(err.to_string().contains("invalid JSON payload"), "{err:#}");
        // The wrapped form reaches the definition-list stage and names it.
        let wrapped_bad = serde_json::to_string("[{\"config\": null}]").expect("wrap bad");
        let err = parse_mcp_server_definitions(&wrapped_bad).expect_err("bad list");
        assert!(
            err.to_string()
                .contains("invalid MCP server definition list"),
            "{err:#}"
        );
    }

    #[test]
    fn mcp_definitions_load_persist_and_quarantine_corrupt_values() {
        let _guard = codesmith_agent_runtime::test_support::lock_test_env();
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).expect("home dir");
        let _home =
            codesmith_agent_runtime::test_support::EnvVarGuard::set("CODESMITH_HOME", home.clone());
        let path = temp_store_path("mcpdefs");
        let mut store = ConfigStore::load(Some(path.clone())).expect("store");

        // No key yet: an empty list, no error.
        assert!(
            load_mcp_server_definitions(&store)
                .expect("empty")
                .is_empty()
        );

        // Persist → load round-trips, including through a fresh store load:
        // `get_value` returns extras strings verbatim, so the JSON the
        // command wrote is exactly what the next run parses.
        let defs = vec![sample_definition()];
        persist_mcp_server_definitions(&mut store, &defs).expect("persist");
        let reloaded = load_mcp_server_definitions(&store).expect("reload from live store");
        assert_eq!(
            serde_json::to_string(&reloaded).expect("re-encode"),
            serde_json::to_string(&defs).expect("encode"),
            "a persisted non-empty definition list must survive reload"
        );
        let reloaded = load_mcp_server_definitions(
            &ConfigStore::load(Some(path.clone())).expect("reload store"),
        )
        .expect("reload from disk");
        assert_eq!(
            serde_json::to_string(&reloaded).expect("re-encode"),
            serde_json::to_string(&defs).expect("encode"),
            "the definitions must survive a store save→load cycle"
        );

        // A corrupt value is quarantined and the load aborts instead of
        // letting the persist below overwrite the user's definitions.
        store
            .config
            .set_value(MCP_SERVER_DEFINITIONS_KEY, "]]not json[[")
            .expect("plant corrupt value");
        let err = load_mcp_server_definitions(&store).expect_err("corrupt must abort");
        assert!(err.to_string().contains("refusing to rewrite"), "{err:#}");
        assert!(
            home.join("mcp-server-definitions.corrupt.txt").is_file(),
            "the raw value is quarantined under CODESMITH_HOME"
        );

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn config_command_round_trips_keys() {
        let path = temp_store_path("cfgcmd");
        let mut store = ConfigStore::load(Some(path.clone())).expect("store");

        let err = run_config_command(
            &mut store,
            ConfigCommand::Get {
                key: "no.such.key".to_string(),
            },
        )
        .expect_err("missing key");
        assert!(err.to_string().contains("key not found"), "{err:#}");

        run_config_command(
            &mut store,
            ConfigCommand::Set {
                key: "model".to_string(),
                value: "deepseek-chat".to_string(),
            },
        )
        .expect("set");
        run_config_command(
            &mut store,
            ConfigCommand::Get {
                key: "model".to_string(),
            },
        )
        .expect("get");
        run_config_command(&mut store, ConfigCommand::List).expect("list");
        run_config_command(&mut store, ConfigCommand::Path).expect("path");
        run_config_command(
            &mut store,
            ConfigCommand::Unset {
                key: "model".to_string(),
            },
        )
        .expect("unset");
        assert_eq!(
            store.config.get_value("model"),
            None,
            "unset removed the key"
        );

        let err = run_config_command(&mut store, ConfigCommand::Dump).expect_err("dump dispatch");
        assert!(err.to_string().contains("layered load"), "{err:#}");

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn model_list_filters_by_provider() {
        let all = model_command_lines(ModelCommand::List { provider: None });
        let deepseek = model_command_lines(ModelCommand::List {
            provider: Some(ProviderArg::Deepseek),
        });
        // Unfiltered: every registry model, as `<id> (<provider>)`.
        assert_eq!(all.len(), ModelRegistry::default().list().len());
        assert!(all.iter().all(|line| line.contains(" (")), "{all:?}");
        // Filtered: that provider's models only — a strict subset.
        assert_eq!(
            deepseek,
            ["deepseek-v4-pro (deepseek)", "deepseek-v4-flash (deepseek)"]
        );
        assert!(deepseek.len() < all.len());
        assert!(deepseek.iter().all(|line| all.contains(line)));
    }

    #[test]
    fn model_resolve_reports_the_request_and_whether_it_fell_back() {
        // A known model resolves to itself, without a fallback.
        assert_eq!(
            model_command_lines(ModelCommand::Resolve {
                model: Some("deepseek-v4-flash".to_string()),
                provider: None,
            }),
            [
                "requested: deepseek-v4-flash",
                "resolved: deepseek-v4-flash",
                "provider: deepseek",
                "used_fallback: false",
            ]
        );
        // No model named: the provider's own first model, and the line says
        // it is a fallback.
        assert_eq!(
            model_command_lines(ModelCommand::Resolve {
                model: None,
                provider: Some(ProviderArg::Openai),
            }),
            [
                "requested: ",
                "resolved: gpt-5",
                "provider: openai",
                "used_fallback: true",
            ]
        );
    }

    #[test]
    fn thread_command_covers_the_read_only_and_missing_paths() {
        let _guard = codesmith_agent_runtime::test_support::lock_test_env();
        let dir = tempfile::tempdir().expect("tempdir");
        // The state db resolves through the same home convention as the
        // config, so a redirected CODESMITH_HOME keeps the test off the
        // user's thread store.
        let _home = codesmith_agent_runtime::test_support::EnvVarGuard::set(
            "CODESMITH_HOME",
            dir.path().join("home"),
        );

        run_thread_command(ThreadCommand::List {
            all: false,
            limit: Some(20),
        })
        .expect("empty list");
        run_thread_command(ThreadCommand::Resume {
            thread_id: "t-1".to_string(),
        })
        .expect("resume prints the hint");
        run_thread_command(ThreadCommand::Fork {
            thread_id: "t-1".to_string(),
        })
        .expect("fork prints the hint");

        // Read of a missing id reports null rather than failing (the store
        // answers Option; the command prints whatever it holds).
        run_thread_command(ThreadCommand::Read {
            thread_id: "missing".to_string(),
        })
        .expect("read missing prints null");
        let err = run_thread_command(ThreadCommand::Archive {
            thread_id: "missing".to_string(),
        })
        .expect_err("missing thread");
        assert!(err.to_string().contains("missing"), "{err:#}");
    }

    #[test]
    fn sandbox_check_denies_a_catastrophic_command_by_its_prefix() {
        // The verdict, not just "a decision": the denied-prefix rule is what
        // refuses it. Under `Never` every untrusted command is forbidden, so
        // `allow` alone could not tell this path from the generic one.
        let decision = sandbox_check_decision("rm -rf /", ApprovalModeArg::Never)
            .expect("a verdict for a catastrophic command");
        assert!(!decision.allow);
        assert_eq!(decision.matched_rule.as_deref(), Some("rm -rf /"));
        assert!(
            decision.reason().contains("denied prefix rule"),
            "{}",
            decision.reason()
        );
    }

    #[test]
    fn sandbox_check_gates_an_untrusted_command_on_request() {
        // Nothing trusted matches it and the policy is on-request: allowed,
        // gated, and no rule to name.
        let decision = sandbox_check_decision("echo harmless", ApprovalModeArg::OnRequest)
            .expect("a verdict for a benign command");
        assert!(decision.allow);
        assert!(decision.requires_approval);
        assert_eq!(decision.matched_rule, None);
    }

    #[test]
    fn metrics_command_rejects_invalid_durations() {
        let err = run_metrics_command(MetricsArgs {
            json: false,
            since: Some("bogus".to_string()),
        })
        .expect_err("invalid --since");
        assert!(err.to_string().contains("invalid --since value"), "{err:#}");
    }
}
