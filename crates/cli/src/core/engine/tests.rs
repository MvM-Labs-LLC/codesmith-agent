// The env lock (`lock_test_env`) must span the whole async test body: the
// engine and its tools read `CODESMITH_HOME` and friends while awaited, so
// the guard is deliberately held across await points. These tests run on
// `#[tokio::test]`'s current-thread runtime, so no other task polled on that
// thread can contend for the std mutex while it is held.
//
// Non-engine families stay on bare `lock_test_env` by audit (2026-10-18,
// `codesmith_home()` trace: env-gated, thread-attributed, removed after the
// run): the resolve_llm_client / resolve_utility_llm / seam_resolution /
// effective_max_output_tokens / context_budget families never resolve
// `codesmith_home()` at all — in-memory `Config`, compiled-in provider
// catalog and model tables, env reads only — so there is no real-home
// write-back to scope away. The `mods_*` family does resolve it (30
// resolutions, every one landing in the test's own `ScopedHome` tempdir) and
// keeps its §F `ScopedHome` fixture rather than `HermeticEnv`: a scoped
// `CODESMITH_HOME` outranks the fixture's `$HOME` and would hide the mod
// tree the test plants there.
#![allow(clippy::await_holding_lock)]

use crate::core::capacity::{
    CapacityControllerConfig, CapacityDecision, CapacitySnapshot, DynamicSlackProfile,
    GuardrailAction, ReplayOutcome, RiskBand, TargetedRefreshOutcome,
};
use crate::llm_client::LlmClientHandle;
use crate::llm_client::mock::{MockLlmClient, canned};
use crate::tools::spec::ToolContext;
use crate::tools::subagent::{SubAgentRuntime, new_shared_subagent_manager};
use codesmith_agent_runtime::capacity_memory::load_last_k_capacity_records;
use codesmith_agent_runtime::engine::compact_tool_result_for_context;
use codesmith_agent_runtime::mode::ApprovalMode;
use codesmith_agent_runtime::telemetry::LocalJsonlSink;
use codesmith_agent_runtime::telemetry::TelemetrySink as _;
use codesmith_agent_runtime::turn::{TurnContext, TurnToolCall};

use super::*;

use super::runtime_traits::{children_are_read_only_in, subagent_sandbox_policy};
use super::{
    TURN_MAX_OUTPUT_TOKENS, context_input_budget, context_input_budget_for_provider,
    effective_max_output_tokens,
};
use crate::config::{ApiProvider, DEFAULT_TEXT_MODEL, UtilityModelConfig};
use crate::models::{ContentBlock, Message, SystemBlock, SystemPrompt, Tool, ToolCaller};
use crate::tools::plan::{PlanItemArg, StepStatus, UpdatePlanArgs, new_shared_plan_state};
use crate::tools::spec::{ToolCapability, ToolError, ToolResult};
use crate::tools::todo::{TodoStatus, new_shared_todo_list};
use codesmith_agent_runtime::test_support::{EnvVarGuard, HermeticEnv, lock_test_env};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use tempfile::tempdir;

const WORKING_SET_SUMMARY_MARKER: &str = "## Repo Working Set";
static CAPACITY_MEMORY_ENV_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

struct ScopedCapacityMemoryDir {
    previous: Option<OsString>,
}

impl ScopedCapacityMemoryDir {
    fn set(path: &Path) -> Self {
        let previous = std::env::var_os("CODESMITH_CAPACITY_MEMORY_DIR");
        // Safety: capacity-memory tests serialize access with CAPACITY_MEMORY_ENV_LOCK
        // and restore the original value in Drop.
        unsafe {
            std::env::set_var("CODESMITH_CAPACITY_MEMORY_DIR", path);
        }
        Self { previous }
    }
}

impl Drop for ScopedCapacityMemoryDir {
    fn drop(&mut self) {
        // Safety: capacity-memory tests serialize access with CAPACITY_MEMORY_ENV_LOCK.
        unsafe {
            if let Some(previous) = self.previous.take() {
                std::env::set_var("CODESMITH_CAPACITY_MEMORY_DIR", previous);
            } else {
                std::env::remove_var("CODESMITH_CAPACITY_MEMORY_DIR");
            }
        }
    }
}

struct ScopedDeepSeekApiKey {
    previous: Option<OsString>,
}

impl ScopedDeepSeekApiKey {
    fn set(value: &str) -> Self {
        let previous = std::env::var_os("DEEPSEEK_API_KEY");
        // Safety: tests using this helper serialize with lock_test_env() and
        // restore the original value in Drop.
        unsafe {
            std::env::set_var("DEEPSEEK_API_KEY", value);
        }
        Self { previous }
    }
}

impl Drop for ScopedDeepSeekApiKey {
    fn drop(&mut self) {
        // Safety: tests using this helper serialize with lock_test_env().
        unsafe {
            if let Some(previous) = self.previous.take() {
                std::env::set_var("DEEPSEEK_API_KEY", previous);
            } else {
                std::env::remove_var("DEEPSEEK_API_KEY");
            }
        }
    }
}

fn build_engine_with_capacity(capacity: CapacityControllerConfig) -> Engine {
    let engine_config = EngineConfig {
        capacity,
        ..Default::default()
    };
    let (engine, _handle) = Engine::new(engine_config, &Config::default());
    engine
}

/// Engine-scoped policy store wiring (`EngineHost.policy_store`): the
/// session's store AND the bound runner's flush sink must both be the
/// host-handed store — left on the process default, one thread engine's
/// policy flush would clobber every other engine's set (the defect the
/// store scoping fixes; the runtime-thread manager passes a private store
/// per engine).
#[test]
fn host_policy_store_wires_session_and_runner_sink() {
    use codesmith_agent::policy::{PolicyKind, PolicyStore};

    // `build_engine`'s populate reads env-scoped extension/mod state, so
    // this test serializes with the other env-touching engine tests.
    let _env = HermeticEnv::new();
    let private = PolicyStore::new();
    let host = EngineHost {
        policy_store: Some(private.clone()),
        ..Default::default()
    };
    let (engine, handle) = Engine::new_with_host(EngineConfig::default(), &Config::default(), host);

    // Session wiring: a publish through the host's handle is what the
    // engine's session reads (42 matches no builtin or compiled default).
    let mut set = HashMap::new();
    set.insert(PolicyKind::OutputDiff, json!({"context_radius": 42}));
    private.publish(set);
    assert_eq!(
        engine.session.policies.get(PolicyKind::OutputDiff),
        Some(json!({"context_radius": 42}))
    );

    // Runner-sink wiring: the runner's clear empties the host's store
    // (`clear_policies` clears the runner map and the bound sink).
    handle
        .extension_runner
        .as_ref()
        .expect("build_engine binds the runner on the handle")
        .clear_policies();
    assert_eq!(private.get(PolicyKind::OutputDiff), None);
}

/// Plan 06 / 6.1: an `Engine` whose `EngineConfig.telemetry_sink` is set must
/// route `CapacityDecision` events to the local jsonl sink (the core emission
/// routing deliverable). The sink is `Arc`-shared, so the clone handed to the
/// engine writes through the same `attached`/`enabled` state the host holds.
#[tokio::test]
async fn capacity_decision_routes_to_telemetry_sink() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let sink_path = tmp.path().join("events.jsonl");
    let sink = LocalJsonlSink::new_skeleton(true, Some(sink_path.clone()));
    // Post-trust: no queueing — the sink hands each event to its writer task.
    sink.attach();

    let engine_config = EngineConfig {
        capacity: CapacityControllerConfig::default(),
        telemetry_sink: Some(std::sync::Arc::new(sink)),
        ..Default::default()
    };
    let (mut engine, _handle) = Engine::new(engine_config, &Config::default());

    let turn = TurnContext::new(100);
    let snapshot = CapacitySnapshot {
        turn_index: 1,
        h_hat: 100.0,
        c_hat: 50.0,
        slack: 50.0,
        profile: DynamicSlackProfile {
            min_slack: 40.0,
            violation_ratio: 0.1,
            ..Default::default()
        },
        p_fail: 0.05,
        risk_band: RiskBand::Low,
        severe: false,
    };
    let decision = CapacityDecision {
        action: GuardrailAction::NoIntervention,
        reason: "test-reason".to_string(),
        cooldown_blocked: false,
    };
    engine
        .emit_capacity_decision(&turn, Some(&snapshot), &decision)
        .await;

    // The sink appends through a writer task on this runtime, so the line
    // lands once this task yields: wait for it, bounded.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let contents = loop {
        if let Ok(contents) = fs::read_to_string(&sink_path)
            && contents.contains("\"type\":\"capacity_decision\"")
        {
            break contents;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "capacity_decision line not written in 5 s; file: {:?}",
            fs::read_to_string(&sink_path).ok()
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    };
    assert!(
        contents.contains("\"type\":\"capacity_decision\""),
        "expected capacity_decision line, got: {contents}"
    );
    assert!(
        contents.contains("\"risk_band\":\"low\""),
        "got: {contents}"
    );
    assert!(
        contents.contains("\"action\":\"no_intervention\""),
        "got: {contents}"
    );
    assert!(
        contents.contains("\"reason\":\"test-reason\""),
        "got: {contents}"
    );
    assert!(contents.contains("\"h_hat\":100.0"), "got: {contents}");
}

#[test]
fn env_only_auth_error_gets_recovery_hint() {
    let _env = HermeticEnv::new();
    let _env = ScopedDeepSeekApiKey::set("stale-env-key");
    let (engine, _handle) = Engine::new(EngineConfig::default(), &Config::default());

    let message =
        engine.decorate_auth_error_message("Authentication failed: invalid API key".to_string());

    assert!(message.contains("DEEPSEEK_API_KEY"));
    assert!(message.contains("no saved config key is present"));
    assert!(message.contains("codesmith auth status"));
    assert!(message.contains("codesmith auth set --provider deepseek"));
}

#[test]
fn config_auth_error_does_not_blame_env() {
    let _env = HermeticEnv::new();
    let _env = ScopedDeepSeekApiKey::set("stale-env-key");
    let cfg = Config {
        api_key: Some("fresh-config-key".to_string()),
        ..Config::default()
    };
    let (engine, _handle) = Engine::new(EngineConfig::default(), &cfg);

    let message =
        engine.decorate_auth_error_message("Authentication failed: invalid API key".to_string());

    assert_eq!(message, "Authentication failed: invalid API key");
}

/// Step 2: `resolve_llm_client` routes construction through the
/// `ProviderRegistry` — the engine never names a concrete client type.
/// With a config-supplied API key (client construction makes no network call),
/// the registry must dispatch to the registered factory and return a built
/// handle, proving the pluggability seam is wired into `build_engine`.
/// The default `Config` selects the DeepSeek provider, so this also proves
/// DeepSeek now resolves through the rig `DeepSeekFactory` (ROADMAP §A1 / §D1).
#[tokio::test]
async fn resolve_llm_client_builds_via_registry() {
    let client = {
        let _guard = lock_test_env();
        let cfg = Config {
            api_key: Some("test-registry-key".to_string()),
            ..Config::default()
        };
        super::resolve_llm_client_with_secrets(&cfg, &crate::no_keyring_secrets())
            .expect("registry should build a client when an API key is configured")
        // `_guard` drops here — env restored, lock released before the await.
    };
    assert_eq!(client.provider_name(), "deepseek");
    // The rig `RigLlmClient` does not override `health_check`, so it uses the
    // trait default (`Ok(true)`, no network probe) — a network-free proof that
    // the rig factory won the dispatch (the deleted tui-local client would
    // have probed `{base_url}/models`).
    let healthy = client
        .health_check()
        .await
        .expect("health_check on the rig-backed client must not error");
    assert!(
        healthy,
        "rig-backed deepseek client must report healthy without a network probe"
    );
}

/// `resolve_llm_client` must route a non-DeepSeek provider (here: anthropic)
/// to the rig-backed factory from `codesmith_providers::default_registry()`.
/// The rig `RigLlmClient` does not override `health_check`, so it uses the
/// trait default (`Ok(true)`, no network probe). Thus `health_check() == Ok(true)`
/// is a network-free proof that the rig factory won the dispatch for the
/// anthropic family (native `/v1/messages` path, not the OpenAI-shaped shim).
#[tokio::test]
async fn resolve_llm_client_routes_anthropic_to_rig_factory() {
    // Build under the sync test-env lock, then drop the guard BEFORE awaiting
    // — clippy::await_holding_lock forbids holding a std MutexGuard across
    // `.await`. The rig client's `health_check` (default impl) reads no env
    // and makes no network call, so restoring env before the await is safe.
    let client = {
        let _guard = lock_test_env();
        let _key = ScopedMaxOutputTokens::set("ANTHROPIC_API_KEY", "test-anthropic-key");
        let cfg = Config {
            provider: Some("anthropic".to_string()),
            ..Config::default()
        };
        super::resolve_llm_client_with_secrets(&cfg, &crate::no_keyring_secrets())
            .expect("registry should build an anthropic client via the rig factory")
        // `_key` and `_guard` drop here — env restored, lock released.
    };
    assert_eq!(client.provider_name(), "anthropic");
    let healthy = client
        .health_check()
        .await
        .expect("health_check on the rig-backed client must not error");
    assert!(
        healthy,
        "rig-backed anthropic client must report healthy without a network probe"
    );
}

/// `resolve_utility_llm` returns `None` when no `[utility_model]` is
/// configured — every assist then falls back to the main model.
#[test]
fn resolve_utility_llm_none_when_unconfigured() {
    let cfg = Config::default();
    assert!(super::resolve_utility_llm(&cfg, None).is_none());
}

/// Same-provider `[utility_model]` (no dedicated base_url/api_key) must reuse
/// the main client handle and only swap the per-request model id — no second
/// client is built.
#[test]
fn resolve_utility_llm_reuses_main_client_same_provider() {
    let _guard = lock_test_env();
    let cfg = Config {
        api_key: Some("test-registry-key".to_string()),
        utility_model: Some(UtilityModelConfig {
            model: "deepseek-v4-flash".to_string(),
            provider: None,
            api_key: None,
            base_url: None,
        }),
        ..Config::default()
    };
    let main = super::resolve_llm_client_with_secrets(&cfg, &crate::no_keyring_secrets())
        .expect("main client builds");
    let utility = super::resolve_utility_llm(&cfg, Some(&main))
        .expect("same-provider utility reuses the main client");
    assert_eq!(utility.model, "deepseek-v4-flash");
    assert!(
        std::sync::Arc::ptr_eq(&utility.client, &main),
        "same-provider utility must share the main client handle"
    );
}

/// A same-provider `[utility_model]` with no main client available (registry
/// failure upstream) yields `None` — there is nothing to reuse.
#[test]
fn resolve_utility_llm_same_provider_without_main_client_is_none() {
    let cfg = Config {
        utility_model: Some(UtilityModelConfig {
            model: "deepseek-v4-flash".to_string(),
            provider: None,
            api_key: None,
            base_url: None,
        }),
        ..Config::default()
    };
    assert!(super::resolve_utility_llm(&cfg, None).is_none());
}

/// A cross-provider `[utility_model]` builds a dedicated second client through
/// the provider registry (anthropic factory wins the dispatch, proven by
/// `provider_name` without a network call).
#[test]
fn resolve_utility_llm_builds_cross_provider_client() {
    let _guard = lock_test_env();
    let _key = ScopedMaxOutputTokens::set("ANTHROPIC_API_KEY", "test-anthropic-key");
    let cfg = Config {
        api_key: Some("test-registry-key".to_string()),
        utility_model: Some(UtilityModelConfig {
            model: "claude-haiku-4-5".to_string(),
            provider: Some(crate::config::ApiProvider::Anthropic),
            api_key: None,
            base_url: None,
        }),
        ..Config::default()
    };
    let utility = super::resolve_utility_llm(&cfg, None)
        .expect("cross-provider utility builds a dedicated client");
    assert_eq!(utility.model, "claude-haiku-4-5");
    assert_eq!(utility.client.provider_name(), "anthropic");
}

/// The utility provider's own key, read by the host: the deepseek / openai /
/// openai-compat factories resolve no environment of their own, and the host
/// used to hand them an empty string — every assist went out as `Bearer `.
#[test]
fn utility_provider_own_key_reads_the_providers_config_and_env() {
    let _guard = lock_test_env();
    let _code_smith_key = EnvVarGuard::set("CODESMITH_API_KEY", "");
    let _deepseek_key = EnvVarGuard::set("DEEPSEEK_API_KEY", "k-from-env");
    let _openai_key = EnvVarGuard::set("OPENAI_API_KEY", "k-openai");

    let deepseek = crate::config::ApiProvider::Deepseek;
    let from_env = super::utility_provider_own_key(&Config::default(), deepseek);
    assert_eq!(from_env.as_deref(), Some("k-from-env"));
    let from_openai =
        super::utility_provider_own_key(&Config::default(), crate::config::ApiProvider::Openai);
    assert_eq!(from_openai.as_deref(), Some("k-openai"));

    let mut providers = crate::config::ProvidersConfig::default();
    providers.deepseek.api_key = Some("k-from-config".to_string());
    let cfg = Config {
        providers: Some(providers),
        ..Config::default()
    };
    let from_config = super::utility_provider_own_key(&cfg, deepseek);
    assert_eq!(
        from_config.as_deref(),
        Some("k-from-config"),
        "the config entry wins over the environment"
    );

    // Another provider's key is never picked up.
    let anthropic = super::utility_provider_own_key(&cfg, crate::config::ApiProvider::Anthropic);
    assert_eq!(anthropic, None);
}

/// Under `CODESMITH_RECORD_LLM` a same-provider `[utility_model]` stays the
/// main handle: `build_engine` wraps the main client first and the utility
/// branch reuses it, so wrapping it again recorded every utility call twice.
#[test]
fn same_provider_utility_llm_is_not_recorded_twice() {
    let _guard = lock_test_env();
    let tmp = tempdir().expect("tempdir");
    let _record = ScopedMaxOutputTokens::set(
        "CODESMITH_RECORD_LLM",
        &tmp.path().join("calls.jsonl").display().to_string(),
    );
    let main: LlmClientHandle = std::sync::Arc::new(MockLlmClient::new(vec![]));
    let recorded_main = super::wrap_with_recording(main).expect("recorder opens");
    let utility = UtilityLlm {
        client: recorded_main.clone(),
        model: "deepseek-v4-flash".to_string(),
    };

    let utility = super::record_utility_llm(utility, Some(&recorded_main))
        .expect("same-provider utility survives recording");

    assert!(
        std::sync::Arc::ptr_eq(&utility.client, &recorded_main),
        "the utility handle is the already-recorded main handle — no second recorder"
    );
}

/// Seam resolution keeps the built-in Flash default when neither
/// `[context] seam_model` nor a utility model is configured.
#[test]
fn seam_resolution_defaults_to_flash_without_any_config() {
    let _guard = lock_test_env();
    let cfg = Config {
        api_key: Some("test-registry-key".to_string()),
        ..Config::default()
    };
    let main = super::resolve_llm_client_with_secrets(&cfg, &crate::no_keyring_secrets())
        .expect("main client builds");
    let utility = super::resolve_utility_llm(&cfg, Some(&main));
    let (client, model) = super::resolve_seam_model_and_client(&cfg, &main, &utility);
    assert_eq!(model, crate::seam_manager::DEFAULT_SEAM_MODEL);
    assert!(std::sync::Arc::ptr_eq(&client, &main));
}

/// A configured utility model supplies the seam default; same-provider setups
/// reuse the main client, cross-provider setups switch to the utility client.
#[test]
fn seam_resolution_uses_utility_model_default() {
    let _guard = lock_test_env();
    let _key = ScopedMaxOutputTokens::set("ANTHROPIC_API_KEY", "test-anthropic-key");
    let cfg = Config {
        api_key: Some("test-registry-key".to_string()),
        utility_model: Some(UtilityModelConfig {
            model: "claude-haiku-4-5".to_string(),
            provider: Some(crate::config::ApiProvider::Anthropic),
            api_key: None,
            base_url: None,
        }),
        ..Config::default()
    };
    let main = super::resolve_llm_client_with_secrets(&cfg, &crate::no_keyring_secrets())
        .expect("main client builds");
    let utility =
        super::resolve_utility_llm(&cfg, Some(&main)).expect("cross-provider utility builds");

    let (client, model) = super::resolve_seam_model_and_client(&cfg, &main, &Some(utility.clone()));
    assert_eq!(model, "claude-haiku-4-5");
    assert_eq!(client.provider_name(), "anthropic");
    assert!(
        std::sync::Arc::ptr_eq(&client, &utility.client),
        "cross-provider seam must use the utility client"
    );
}

/// An explicit `[context] seam_model` always wins and keeps the main client —
/// even when a cross-provider utility model is configured (the explicit id
/// belongs to the main provider).
#[test]
fn seam_resolution_explicit_model_wins_over_utility() {
    let _guard = lock_test_env();
    let _key = ScopedMaxOutputTokens::set("ANTHROPIC_API_KEY", "test-anthropic-key");
    let cfg = Config {
        api_key: Some("test-registry-key".to_string()),
        utility_model: Some(UtilityModelConfig {
            model: "claude-haiku-4-5".to_string(),
            provider: Some(crate::config::ApiProvider::Anthropic),
            api_key: None,
            base_url: None,
        }),
        context: crate::config::ContextConfig {
            seam_model: Some("deepseek-v4-flash".to_string()),
            ..crate::config::ContextConfig::default()
        },
        ..Config::default()
    };
    let main = super::resolve_llm_client_with_secrets(&cfg, &crate::no_keyring_secrets())
        .expect("main client builds");
    let utility =
        super::resolve_utility_llm(&cfg, Some(&main)).expect("cross-provider utility builds");

    let (client, model) = super::resolve_seam_model_and_client(&cfg, &main, &Some(utility.clone()));
    assert_eq!(model, "deepseek-v4-flash");
    assert!(
        std::sync::Arc::ptr_eq(&client, &main),
        "explicit seam model keeps the main client"
    );
}

/// A same-provider utility on a dedicated endpoint is its own client (only
/// the inherit-main case is the main handle). The seam used to pick the
/// client by provider tag — identical for both — and sent the seam model to
/// the main endpoint instead.
#[test]
fn seam_resolution_sends_a_dedicated_same_provider_utility_to_its_own_client() {
    let _guard = lock_test_env();
    let cfg = Config {
        api_key: Some("test-registry-key".to_string()),
        utility_model: Some(UtilityModelConfig {
            model: "deepseek-v4-flash".to_string(),
            provider: None,
            api_key: Some("test-utility-key".to_string()),
            base_url: Some("https://utility.example.invalid/v1".to_string()),
        }),
        ..Config::default()
    };
    let main = super::resolve_llm_client_with_secrets(&cfg, &crate::no_keyring_secrets())
        .expect("main client builds");
    let utility = super::resolve_utility_llm(&cfg, Some(&main))
        .expect("dedicated same-provider utility builds");
    assert_eq!(
        utility.client.provider_name(),
        main.provider_name(),
        "precondition: one provider tag, two endpoints"
    );

    let (client, model) = super::resolve_seam_model_and_client(&cfg, &main, &Some(utility.clone()));
    assert_eq!(model, "deepseek-v4-flash");
    assert!(
        std::sync::Arc::ptr_eq(&client, &utility.client),
        "the seam call goes to the dedicated endpoint's client"
    );
}

/// §D2 — `resolve_llm_client` routes a `custom_provider` selection to
/// `ProviderId::Custom(id)`, which reaches `default_registry().build()`. Since
/// "acme" is not a registered factory, the build fails with the registry's
/// "no provider factory registered for 'acme'" error — a network-free proof that
/// the custom id flows all the way to the registry (not silently mapped to a
/// builtin). The entry supplies a remote base_url + api_key so accessor
/// resolution succeeds and the failure is squarely at registry dispatch.
#[test]
fn resolve_llm_client_custom_provider_routes_by_id_to_registry() {
    let _guard = lock_test_env();
    let cfg = Config {
        custom_provider: Some("acme".to_string()),
        providers: Some(crate::config::ProvidersConfig {
            custom: vec![crate::config::CustomProviderConfig {
                id: "acme".to_string(),
                api_key: Some("acme-key".to_string()),
                base_url: Some("https://gateway.acme.example/v1".to_string()),
                model: Some("acme-flagship".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        }),
        ..Config::default()
    };
    // `.err()` (not `expect_err`) — `LlmClientHandle` is `Arc<dyn LlmClient>`
    // and the trait has no `Debug` supertrait, so the `Ok` variant isn't Debug.
    let err = super::resolve_llm_client_with_secrets(&cfg, &crate::no_keyring_secrets())
        .err()
        .expect("an unregistered custom provider should not build");
    let msg = format!("{err}");
    assert!(
        msg.contains("no provider factory registered for 'acme'"),
        "expected the custom id to reach the registry; got: {msg}"
    );
}

/// The additive credential-store layer reaches client construction: a key
/// that exists only in the store (what the desktop Models page writes, and
/// what `codesmith auth migrate` leaves behind) resolves with no config.toml
/// or environment key, and deleting it restores the missing-key error.
/// The prompt-free accessor still refuses to read the store.
#[test]
fn resolve_llm_client_reads_key_from_secret_store() {
    let _guard = lock_test_env();
    let _deepseek_env = EnvVarGuard::remove("DEEPSEEK_API_KEY");
    let _codesmith_env = EnvVarGuard::remove("CODESMITH_API_KEY");
    let secrets = crate::no_keyring_secrets();
    secrets
        .set("deepseek", "store-only-key")
        .expect("store write");

    let cfg = Config::default();
    assert!(
        cfg.provider_api_key().is_err(),
        "provider_api_key stays prompt-free"
    );
    super::resolve_llm_client_with_secrets(&cfg, &secrets)
        .expect("a store-only key must build the client");

    secrets.delete("deepseek").expect("store delete");
    let err = super::resolve_llm_client_with_secrets(&cfg, &secrets)
        .err()
        .expect("no key anywhere must not build");
    assert!(format!("{err}").contains("API key not found"), "got: {err}");
}

/// A custom route reads the store under its `[[providers.custom]]` id: the
/// entry carries no key, so resolution only passes once the store holds one
/// — after which the failure moves to the (intentionally unregistered)
/// factory, proving the key gate was passed.
#[test]
fn resolve_llm_client_custom_provider_reads_key_from_store() {
    let _guard = lock_test_env();
    let cfg = Config {
        custom_provider: Some("acme".to_string()),
        providers: Some(crate::config::ProvidersConfig {
            custom: vec![crate::config::CustomProviderConfig {
                id: "acme".to_string(),
                base_url: Some("https://gateway.acme.example/v1".to_string()),
                model: Some("acme-flagship".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        }),
        ..Config::default()
    };
    let secrets = crate::no_keyring_secrets();
    let err = super::resolve_llm_client_with_secrets(&cfg, &secrets)
        .err()
        .expect("no key anywhere must not build");
    assert!(
        format!("{err}").contains("custom provider 'acme' API key not found"),
        "got: {err}"
    );

    secrets
        .set("acme", "custom-store-key")
        .expect("store write");
    let err = super::resolve_llm_client_with_secrets(&cfg, &secrets)
        .err()
        .expect("an unregistered custom provider should not build");
    assert!(
        format!("{err}").contains("no provider factory registered for 'acme'"),
        "the store key must clear the key gate; got: {err}"
    );
}

#[test]
fn plugin_tools_dir_honors_missing_custom_directory_without_fallback() {
    let missing = PathBuf::from("definitely-missing-codesmith-plugin-dir");
    let tools_config = crate::config::ToolsConfig {
        plugin_dir: Some(missing.to_string_lossy().to_string()),
        ..Default::default()
    };

    assert_eq!(plugin_tools_dir(Some(&tools_config)), missing);
}

#[test]
fn configure_plugin_tools_applies_overrides_after_discovered_plugins() {
    let tmp = tempdir().expect("tempdir");
    let plugin_dir = tmp.path().join("tools");
    fs::create_dir(&plugin_dir).expect("plugin dir");
    fs::write(
        plugin_dir.join("same-name.sh"),
        "# name: same_tool\n# description: discovered plugin\n",
    )
    .expect("plugin script");

    let mut overrides = HashMap::new();
    overrides.insert(
        "same_tool".to_string(),
        crate::config::ToolOverride::Command {
            command: "configured-command".to_string(),
            args: None,
        },
    );
    let tools_config = crate::config::ToolsConfig {
        plugin_dir: Some(plugin_dir.to_string_lossy().to_string()),
        overrides: Some(overrides),
        ..Default::default()
    };

    let ctx = crate::tools::ToolContext::new(tmp.path().to_path_buf());
    let mut registry = crate::tools::ToolRegistry::new(ctx);

    let plugin_names = configure_plugin_tools(&mut registry, Some(&tools_config));

    let tool = registry.get("same_tool").expect("same_tool registered");
    assert!(tool.description().contains("configured-command"));
    assert!(plugin_names.contains("same_tool"));
}

fn make_plan(
    read_only: bool,
    supports_parallel: bool,
    approval_required: bool,
    interactive: bool,
) -> ToolExecutionPlan {
    make_plan_at(
        0,
        read_only,
        supports_parallel,
        approval_required,
        interactive,
    )
}

fn make_plan_at(
    index: usize,
    read_only: bool,
    supports_parallel: bool,
    approval_required: bool,
    interactive: bool,
) -> ToolExecutionPlan {
    ToolExecutionPlan {
        // Anything that is not read-only is modelled as an *unnamed* writer:
        // it declares no target paths, which is the shape the classifier
        // refuses to make concurrent. `make_writer_at` is the named-path
        // shape, and `make_spawner_at` the declared-but-not-a-writer one.
        writes_files: !read_only,
        touched_paths: Vec::new(),
        ..plan_base(
            index,
            read_only,
            supports_parallel,
            approval_required,
            interactive,
        )
    }
}

/// A file writer that names its targets — the shape that can fan out when the
/// paths do not collide.
fn make_writer_at(index: usize, paths: &[&str]) -> ToolExecutionPlan {
    ToolExecutionPlan {
        writes_files: true,
        touched_paths: paths.iter().map(PathBuf::from).collect(),
        ..plan_base(index, false, false, true, false)
    }
}

/// A tool that declares concurrency without being read-only — the sub-agent
/// spawn family, which names no workspace path.
fn make_spawner_at(index: usize) -> ToolExecutionPlan {
    ToolExecutionPlan {
        writes_files: false,
        touched_paths: Vec::new(),
        ..plan_base(index, false, true, false, false)
    }
}

fn plan_base(
    index: usize,
    read_only: bool,
    supports_parallel: bool,
    approval_required: bool,
    interactive: bool,
) -> ToolExecutionPlan {
    ToolExecutionPlan {
        index,
        id: format!("tool-{index}"),
        name: "grep_files".to_string(),
        input: json!({"pattern": "test"}),
        caller: None,
        interactive,
        approval_required,
        approval_description: "desc".to_string(),
        supports_parallel,
        read_only,
        writes_files: false,
        destructive: false,
        touched_paths: Vec::new(),
        stream_early_start_safe: false,
        blocked_error: None,
        guard_result: None,
    }
}

fn api_tool(name: &str) -> Tool {
    Tool {
        tool_type: Some("function".to_string()),
        name: name.to_string(),
        description: format!("Test tool {name}"),
        input_schema: json!({"type": "object"}),
        output_schema: None,
        allowed_callers: Some(vec!["direct".to_string()]),
        defer_loading: None,
        input_examples: None,
        strict: None,
        cache_control: None,
    }
}

/// The mark a registry produces for a spec: `Some(spec.defer_loading())` —
/// `Some(false)` for an undeclared tool, never `None`.
fn api_tool_declared(name: &str, deferred: bool) -> Tool {
    Tool {
        defer_loading: Some(deferred),
        ..api_tool(name)
    }
}

#[test]
fn engine_handle_cancel_tracks_latest_turn_token() {
    let _env = HermeticEnv::new();
    let (mut engine, handle) = Engine::new(EngineConfig::default(), &Config::default());
    let stale_token = engine.cancel_token.clone();

    engine.reset_cancel_token();
    handle.cancel();

    assert!(engine.cancel_token.is_cancelled());
    assert!(handle.is_cancelled());
    assert!(!stale_token.is_cancelled());
}

#[test]
fn engine_initial_prompt_includes_configured_goal() {
    let _env = HermeticEnv::new();
    let config = EngineConfig {
        goal_objective: Some("Fix goal handoff".to_string()),
        ..Default::default()
    };
    let (engine, _handle) = Engine::new(config, &Config::default());
    let prompt = match engine.session.system_prompt {
        Some(SystemPrompt::Text(text)) => text,
        Some(SystemPrompt::Blocks(blocks)) => blocks
            .into_iter()
            .map(|block| block.text)
            .collect::<Vec<_>>()
            .join("\n"),
        None => panic!("expected system prompt"),
    };

    assert!(prompt.contains("<session_goal>"));
    assert!(prompt.contains("Fix goal handoff"));
    assert!(
        engine
            .config
            .goal_state
            .lock()
            .expect("goal lock")
            .is_active()
    );
}

#[test]
fn refresh_system_prompt_uses_runtime_goal_state() {
    let _env = HermeticEnv::new();
    let (mut engine, _handle) = Engine::new(EngineConfig::default(), &Config::default());
    {
        let mut goal = engine.config.goal_state.lock().expect("goal lock");
        goal.create("Close the runtime goal loop".to_string(), None);
    }

    engine.refresh_system_prompt(AppMode::Agent);
    let prompt = match engine.session.system_prompt {
        Some(SystemPrompt::Text(text)) => text,
        Some(SystemPrompt::Blocks(blocks)) => blocks
            .into_iter()
            .map(|block| block.text)
            .collect::<Vec<_>>()
            .join("\n"),
        None => panic!("expected system prompt"),
    };

    assert!(prompt.contains("<session_goal>"));
    assert!(prompt.contains("Close the runtime goal loop"));
}

#[test]
fn parallel_batch_requires_read_only_parallel_tools() {
    let plans = vec![make_plan(true, true, false, false)];
    assert!(should_parallelize_tool_batch(&plans));

    let plans = vec![
        make_plan(true, true, false, false),
        make_plan(true, true, false, false),
    ];
    assert!(should_parallelize_tool_batch(&plans));

    // Not read-only, no declaration, no named targets: the `exec_shell` shape
    // — it could write anywhere, so it never shares a batch.
    let plans = vec![make_plan(false, true, false, false)];
    assert!(!should_parallelize_tool_batch(&plans));

    // Read-only is the default posture now, so a read tool converges whether
    // or not it declares `supports_parallel` (most read tools do not).
    let plans = vec![make_plan(true, false, false, false)];
    assert!(should_parallelize_tool_batch(&plans));

    // Approval no longer disqualifies: a gated call is asked in the
    // pre-dispatch pass and then runs with its siblings.
    let plans = vec![make_plan(true, true, true, false)];
    assert!(should_parallelize_tool_batch(&plans));

    let plans = vec![make_plan(true, true, false, true)];
    assert!(!should_parallelize_tool_batch(&plans));

    // The sub-agent spawn family: not read-only, but declares concurrency and
    // names no target.
    let plans = vec![make_spawner_at(0), make_spawner_at(1)];
    assert!(should_parallelize_tool_batch(&plans));

    // Two writers on one file: eligible, but not with each other.
    let plans = vec![
        make_writer_at(0, &["src/a.rs"]),
        make_writer_at(1, &["src/a.rs"]),
    ];
    assert!(!should_parallelize_tool_batch(&plans));
}

#[test]
fn disjoint_write_targets_share_one_batch() {
    let batches = plan_tool_execution_batches(vec![
        make_writer_at(0, &["src/a.rs"]),
        make_writer_at(1, &["src/b.rs"]),
    ]);
    assert_eq!(batches.len(), 1);
    match &batches[0] {
        ToolExecutionBatch::Parallel(plans) => {
            assert_eq!(
                plans.iter().map(|plan| plan.index).collect::<Vec<_>>(),
                vec![0, 1]
            );
        }
        ToolExecutionBatch::Serial(_) => panic!("disjoint writers should share a batch"),
    }
}

#[test]
fn same_path_writes_split_into_ordered_batches() {
    // Declaration order survives the split: batch 0 drains before batch 1
    // starts, so the second write to a.rs sees the first one's result. The
    // grouping is greedy over consecutive plans — it never reorders to pack a
    // batch, which is why the third call joins the *second* group rather than
    // pairing with the first.
    let batches = plan_tool_execution_batches(vec![
        make_writer_at(0, &["src/a.rs"]),
        make_writer_at(1, &["src/a.rs"]),
        make_writer_at(2, &["src/b.rs"]),
    ]);
    assert_eq!(batches.len(), 2);
    match &batches[0] {
        ToolExecutionBatch::Parallel(plans) => {
            assert_eq!(
                plans.iter().map(|plan| plan.index).collect::<Vec<_>>(),
                vec![0]
            );
        }
        ToolExecutionBatch::Serial(_) => panic!("first batch should be parallel"),
    }
    match &batches[1] {
        ToolExecutionBatch::Parallel(plans) => {
            assert_eq!(
                plans.iter().map(|plan| plan.index).collect::<Vec<_>>(),
                vec![1, 2]
            );
        }
        ToolExecutionBatch::Serial(_) => panic!("second batch should be parallel"),
    }
}

#[test]
fn a_writer_never_shares_a_batch_with_an_unbounded_reader() {
    // `grep_files` names no path: it can be looking at the file the writer is
    // rewriting, and a half-written file reads as an empty one. Neither order
    // is allowed to share a batch.
    let batches = plan_tool_execution_batches(vec![
        make_plan_at(0, true, true, false, false),
        make_writer_at(1, &["src/a.rs"]),
    ]);
    assert_eq!(batches.len(), 2);
    match &batches[0] {
        ToolExecutionBatch::Parallel(plans) => assert_eq!(plans.len(), 1),
        ToolExecutionBatch::Serial(_) => panic!("first batch should be parallel"),
    }
    match &batches[1] {
        ToolExecutionBatch::Parallel(plans) => {
            assert_eq!(plans[0].index, 1);
        }
        ToolExecutionBatch::Serial(_) => panic!("writer should still run, just alone"),
    }

    let batches = plan_tool_execution_batches(vec![
        make_writer_at(0, &["src/a.rs"]),
        make_plan_at(1, true, true, false, false),
    ]);
    assert_eq!(batches.len(), 2);
}

#[test]
fn interactive_read_only_tool_is_never_concurrent() {
    // `request_user_input` is `ReadOnly` and interactive: it blocks on the
    // user, so it must not sit inside a batch of futures.
    let batches = plan_tool_execution_batches(vec![
        make_plan_at(0, true, true, false, false),
        make_plan_at(1, true, true, false, true),
    ]);
    assert_eq!(batches.len(), 2);
    match &batches[1] {
        ToolExecutionBatch::Serial(plan) => assert_eq!(plan.index, 1),
        ToolExecutionBatch::Parallel(_) => panic!("interactive tool should be serial"),
    }
}

#[test]
fn destructive_call_is_never_concurrent() {
    let mut destructive = make_writer_at(1, &["src/b.rs"]);
    destructive.destructive = true;
    let batches = plan_tool_execution_batches(vec![make_writer_at(0, &["src/a.rs"]), destructive]);
    assert_eq!(batches.len(), 2);
    match &batches[1] {
        ToolExecutionBatch::Serial(plan) => assert_eq!(plan.index, 1),
        ToolExecutionBatch::Parallel(_) => panic!("destructive tool should be serial"),
    }
}

#[test]
fn parallel_batch_is_capped_and_keeps_order() {
    let plans: Vec<ToolExecutionPlan> = (0..MAX_PARALLEL_BATCH + 2).map(make_spawner_at).collect();
    let batches = plan_tool_execution_batches(plans);
    assert_eq!(batches.len(), 2);
    match &batches[0] {
        ToolExecutionBatch::Parallel(plans) => assert_eq!(plans.len(), MAX_PARALLEL_BATCH),
        ToolExecutionBatch::Serial(_) => panic!("first batch should be parallel"),
    }
    match &batches[1] {
        ToolExecutionBatch::Parallel(plans) => {
            assert_eq!(
                plans.iter().map(|plan| plan.index).collect::<Vec<_>>(),
                vec![MAX_PARALLEL_BATCH, MAX_PARALLEL_BATCH + 1]
            );
        }
        ToolExecutionBatch::Serial(_) => panic!("tail should be parallel"),
    }
}

#[test]
fn tool_execution_batches_use_serial_barriers() {
    let batches = plan_tool_execution_batches(vec![
        make_plan_at(0, true, true, false, false),
        make_plan_at(1, true, true, false, false),
        make_plan_at(2, false, false, true, false),
        make_plan_at(3, true, true, false, false),
        // Interactive: the barrier that is still a `Serial` batch now that
        // read-only alone no longer makes a call serial.
        make_plan_at(4, true, false, false, true),
        make_plan_at(5, true, true, false, false),
        make_plan_at(6, true, true, false, false),
    ]);

    assert_eq!(batches.len(), 5);

    match &batches[0] {
        ToolExecutionBatch::Parallel(plans) => {
            assert_eq!(
                plans.iter().map(|plan| plan.index).collect::<Vec<_>>(),
                vec![0, 1]
            );
        }
        ToolExecutionBatch::Serial(_) => panic!("first batch should be parallel"),
    }
    match &batches[1] {
        ToolExecutionBatch::Serial(plan) => assert_eq!(plan.index, 2),
        ToolExecutionBatch::Parallel(_) => panic!("second batch should be serial"),
    }
    match &batches[2] {
        ToolExecutionBatch::Parallel(plans) => {
            assert_eq!(
                plans.iter().map(|plan| plan.index).collect::<Vec<_>>(),
                vec![3]
            );
        }
        ToolExecutionBatch::Serial(_) => panic!("third batch should be parallel"),
    }
    match &batches[3] {
        ToolExecutionBatch::Serial(plan) => assert_eq!(plan.index, 4),
        ToolExecutionBatch::Parallel(_) => panic!("fourth batch should be serial"),
    }
    match &batches[4] {
        ToolExecutionBatch::Parallel(plans) => {
            assert_eq!(
                plans.iter().map(|plan| plan.index).collect::<Vec<_>>(),
                vec![5, 6]
            );
        }
        ToolExecutionBatch::Serial(_) => panic!("fifth batch should be parallel"),
    }
}

#[test]
fn approved_plan_ends_a_plan_turn() {
    assert!(should_stop_after_plan_tool(
        AppMode::Plan,
        "exit_plan_mode",
        &Ok(ToolResult::success("Exited plan mode"))
    ));
    // Only a Plan turn stops: an Agent turn that ran a model-initiated plan
    // session already has the write tools, so it keeps its step.
    assert!(!should_stop_after_plan_tool(
        AppMode::Agent,
        "exit_plan_mode",
        &Ok(ToolResult::success("Exited plan mode"))
    ));
    assert!(!should_stop_after_plan_tool(
        AppMode::Plan,
        "write_plan_file",
        &Ok(ToolResult::success("written"))
    ));
    // A refusal (`[r] <feedback>`, or a plain skip) is an `Err`: the revise
    // loop keeps the turn, with plan mode still active.
    assert!(!should_stop_after_plan_tool(
        AppMode::Plan,
        "exit_plan_mode",
        &Err(ToolError::execution_failed("denied by user".to_string()))
    ));
}

#[test]
fn quick_plan_requests_force_update_plan_on_first_step() {
    assert!(should_force_update_plan_first(
        AppMode::Plan,
        "Give me a quick 3-step plan to verify the UI changes."
    ));
    assert!(should_force_update_plan_first(
        AppMode::Plan,
        "Make a high-level plan for the footer work."
    ));
    assert!(!should_force_update_plan_first(
        AppMode::Plan,
        "Inspect the repo and then give me a quick plan."
    ));
    assert!(!should_force_update_plan_first(
        AppMode::Agent,
        "Give me a quick 3-step plan."
    ));
}

#[test]
fn quick_plan_turn_can_narrow_first_step_tools_to_update_plan() {
    let catalog = vec![
        Tool {
            tool_type: Some("function".to_string()),
            name: "read_file".to_string(),
            description: "Read a file".to_string(),
            input_schema: json!({"type": "object"}),
            output_schema: None,
            allowed_callers: Some(vec!["direct".to_string()]),
            defer_loading: Some(false),
            input_examples: None,
            strict: None,
            cache_control: None,
        },
        Tool {
            tool_type: Some("function".to_string()),
            name: "update_plan".to_string(),
            description: "Publish a plan".to_string(),
            input_schema: json!({"type": "object"}),
            output_schema: None,
            allowed_callers: Some(vec!["direct".to_string()]),
            defer_loading: Some(false),
            input_examples: None,
            strict: None,
            cache_control: None,
        },
    ];
    let active = initial_active_tools(&catalog);

    let forced = active_tools_for_step(&catalog, &active, true);
    assert_eq!(forced.len(), 1);
    assert_eq!(forced[0].name, "update_plan");

    let default = active_tools_for_step(&catalog, &active, false);
    assert_eq!(default.len(), 2);
}

#[test]
fn tool_error_messages_include_actionable_hints() {
    let path_error = ToolError::path_escape(PathBuf::from("../escape.txt"));
    let formatted = format_tool_error(&path_error, "read_file");
    assert!(formatted.contains("escapes workspace"));

    let missing_field = ToolError::missing_field("path");
    let formatted = format_tool_error(&missing_field, "read_file");
    assert!(formatted.contains("missing required field"));

    let timeout = ToolError::Timeout { seconds: 5 };
    let formatted = format_tool_error(&timeout, "exec_shell");
    assert!(formatted.contains("timed out"));
}

/// Deferral is declared per tool (`ToolSpec::defer_loading`), with exactly two
/// overrides above the declaration: `[tools] always_load` (wins) and the YOLO
/// MCP rule (that mode sends a server's whole surface resident).
#[test]
fn deferral_is_declared_per_tool_with_two_overrides() {
    let catalog = build_model_tool_catalog(
        vec![
            api_tool_declared("niche_tool", true),
            api_tool_declared("other_niche_tool", true),
            api_tool_declared("read_file", false),
        ],
        vec![api_tool_declared("mcp__server__act", true)],
        AppMode::Agent,
        &HashSet::from(["niche_tool".to_string()]),
    );
    let defer = |name: &str| {
        catalog
            .iter()
            .find(|tool| tool.name == name)
            .and_then(|tool| tool.defer_loading)
    };
    assert_eq!(
        defer("niche_tool"),
        Some(false),
        "always_load wins over a declaration"
    );
    assert_eq!(
        defer("other_niche_tool"),
        Some(true),
        "the declaration stands"
    );
    assert_eq!(
        defer("read_file"),
        Some(false),
        "an undeclared tool is resident"
    );
    assert_eq!(
        defer("mcp__server__act"),
        Some(true),
        "MCP tail keeps its mark"
    );

    let yolo = build_model_tool_catalog(
        vec![],
        vec![api_tool_declared("mcp__server__act", true)],
        AppMode::Yolo,
        &HashSet::new(),
    );
    assert_eq!(
        yolo[0].defer_loading,
        Some(false),
        "YOLO sends the MCP surface resident"
    );
}

/// The review artifact for *which* tools opt into deferral: exact equality
/// against the catalog the engine itself assembled for a real turn (the
/// `TurnComplete` payload, marks intact). Anything a contributor declares shows
/// up here, so the deferred set is a reviewed decision and never an accident of
/// a list going stale — and nothing outside it can be withheld.
#[tokio::test]
async fn deferred_tools_are_exactly_the_reviewed_niche_set() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let mock = MockLlmClient::new(vec![canned::simple_text_turn("ok")]);
    let (handle, _mock) = spawn_engine_with_mock(test_engine_config(tmp.path()), mock);
    handle.send(make_send_op("hello")).await.expect("send op");
    let events = collect_until_turn_complete(&handle).await;
    let catalog = events
        .iter()
        .find_map(|event| match event {
            Event::TurnComplete {
                tool_catalog: Some(catalog),
                ..
            } => Some(catalog.clone()),
            _ => None,
        })
        .expect("TurnComplete carries the turn's tool catalog");

    let mut deferred: Vec<String> = catalog
        .iter()
        .filter(|tool| tool.defer_loading == Some(true))
        .map(|tool| tool.name.clone())
        .collect();
    deferred.sort();
    let mut expected: Vec<String> = [
        // Automation surface: configured rarely, per session.
        "automation_create",
        "automation_delete",
        "automation_list",
        "automation_pause",
        "automation_read",
        "automation_resume",
        "automation_run",
        "automation_update",
        // GitHub bespoke shortcuts.
        "github_close_issue",
        "github_close_pr",
        "github_comment",
        "github_issue_context",
        "github_pr_context",
        // Slop-ledger bookkeeping.
        "slop_ledger_append",
        "slop_ledger_export",
        "slop_ledger_query",
        "slop_ledger_update",
        // PR-attempt bookkeeping.
        "pr_attempt_list",
        "pr_attempt_preflight",
        "pr_attempt_read",
        "pr_attempt_record",
        // Worktrees: opt-in isolation per task.
        "enter_worktree",
        "exit_worktree",
        // One-off helpers.
        "finance",
        "fim_edit",
        "revert_turn",
        "validate_data",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    // `image_ocr` is registered only when a local OCR backend exists
    // (`ToolRegistry::with_image_ocr_tools`), so it is in the catalog on macOS
    // (Vision) and on hosts with tesseract, and absent on a bare Linux CI runner.
    if crate::tools::image_ocr::ocr_available() {
        expected.push("image_ocr".to_string());
    }
    expected.sort();
    assert_eq!(
        deferred, expected,
        "the deferred set is a reviewed list: update it here when a tool opts in or out"
    );

    // Resident guards — the surfaces a stale eager list would have hidden under
    // the old inverse policy, plus the ones a prompt names by hand: plan mode's
    // end-turn contract and the sub-agent session chain. (Shell tools are absent
    // here because this config gates shell off; deferral is what is under test.)
    for name in [
        "read_file",
        "grep_files",
        "write_file",
        "edit_file",
        "apply_patch",
        "note",
        "recall_archive",
        "handle_read",
        "search_sessions",
        "project_map",
        "lsp_navigate",
        "review",
        "diagnostics",
        "task_create",
        "task_list",
        "task_read",
        "todo_write",
        "checklist_write",
        "enter_plan_mode",
        "exit_plan_mode",
        "write_plan_file",
        "request_user_input",
        "agent_open",
        "agent_eval",
        "agent_close",
    ] {
        let tool = catalog
            .iter()
            .find(|tool| tool.name == name)
            .unwrap_or_else(|| panic!("{name} should be in an Agent turn's catalog"));
        assert_ne!(
            tool.defer_loading,
            Some(true),
            "{name} must stay resident — it is daily surface or a prompt names it"
        );
    }
}

#[test]
fn agent_catalog_keeps_edit_file_loaded_when_fuzz_is_omitted() {
    let _env = HermeticEnv::new();
    let (engine, _handle) = Engine::new(EngineConfig::default(), &Config::default());
    let registry = engine
        .build_turn_tool_registry_builder(
            AppMode::Agent,
            engine.config.todos.clone(),
            engine.config.plan_state.clone(),
        )
        .build(engine.build_tool_context(AppMode::Agent, false));
    let always_load = HashSet::new();
    let catalog = build_model_tool_catalog(
        registry.to_api_tools_with_cache(true),
        vec![],
        AppMode::Agent,
        &always_load,
    );
    let edit = catalog
        .iter()
        .find(|tool| tool.name == "edit_file")
        .expect("edit_file registered");

    assert_eq!(edit.defer_loading, Some(false));
    let required = edit.input_schema["required"]
        .as_array()
        .expect("edit_file schema should include required fields");
    assert!(required.iter().any(|field| field.as_str() == Some("path")));
    // P2-7: `search` is no longer schema-required (anchor mode replaces it
    // with search_start + search_end); the anchor fields exist as optional
    // properties.
    assert!(
        !required
            .iter()
            .any(|field| field.as_str() == Some("search"))
    );
    assert!(
        edit.input_schema["properties"]["search_start"]["type"]
            .as_str()
            .is_some_and(|t| t == "string")
    );
    assert!(
        edit.input_schema["properties"]["search_end"]["type"]
            .as_str()
            .is_some_and(|t| t == "string")
    );
    assert!(
        required
            .iter()
            .any(|field| field.as_str() == Some("replace"))
    );
    assert!(!required.iter().any(|field| field.as_str() == Some("fuzz")));
    assert_eq!(
        edit.input_schema["properties"]["fuzz"]["type"].as_str(),
        Some("boolean")
    );

    let active_at_batch_start = initial_active_tools(&catalog);
    assert!(active_at_batch_start.contains("edit_file"));
    let mut hydrated_this_batch = HashSet::new();
    assert!(
        maybe_hydrate_requested_deferred_tool(
            "edit_file",
            &json!({
                "path": "src/foo.rs",
                "search": "before",
                "replace": "after"
            }),
            &catalog,
            &active_at_batch_start,
            &mut hydrated_this_batch,
        )
        .is_none(),
        "loaded edit_file calls without fuzz should execute instead of hydrating the schema"
    );
    assert!(hydrated_this_batch.is_empty());
}

/// The declarations fan-out rests on, read back through the registry the
/// engine actually consults. Without them the classifier gives every spawn its
/// own `Serial` batch, so "N sub-agents in one turn" means N children one at a
/// time, each behind its own prompt.
///
/// Opening a child is not an approval-gated act: a child inherits the parent's
/// approval posture (`SubAgentRuntime` copies `auto_approve` into the child's
/// context, and a non-auto parent's child runs `permission_mode: "ask"`), so
/// the gate a write would need is still the child's own.
#[test]
fn subagent_spawn_family_declares_parallel_without_approval() {
    use codesmith_agent_runtime::tool_dispatch::ToolDispatcher as _;

    let tmp = tempdir().expect("tempdir");
    let context = crate::tools::ToolContext::new(tmp.path().to_path_buf());
    let client = super::resolve_llm_client_with_secrets(
        &Config {
            api_key: Some("test-key".to_string()),
            ..Config::default()
        },
        &crate::no_keyring_secrets(),
    )
    .expect("stub client");
    let client: crate::llm_client::LlmClientHandle = client;
    let manager = crate::tools::subagent::new_shared_subagent_manager(tmp.path().to_path_buf(), 8);
    let runtime = crate::tools::subagent::SubAgentRuntime::new(
        client,
        DEFAULT_TEXT_MODEL.to_string(),
        context.clone(),
        true,
        None,
        manager.clone(),
    );
    let registry = crate::tools::ToolRegistryBuilder::new()
        .with_subagent_tools(manager, runtime, None)
        .build(context);

    for name in [
        "agent_open",
        "agent_run",
        "agent_spawn",
        "agent_close",
        "tool_agent",
    ] {
        let metadata = registry
            .metadata(name)
            .unwrap_or_else(|| panic!("{name} is registered"));
        assert!(
            metadata.supports_parallel,
            "{name} must declare concurrency, or one turn can only open one child"
        );
        assert_eq!(
            metadata.approval_requirement,
            crate::tools::spec::ApprovalRequirement::Auto,
            "{name} no longer asks for its own approval"
        );
        assert!(
            !metadata
                .capabilities
                .contains(&ToolCapability::RequiresApproval),
            "{name} must not carry RequiresApproval while its requirement is Auto"
        );
    }
}

#[test]
#[ignore = "one-shot metric for scripts/measure-tool-catalog.py"]
#[allow(clippy::print_stderr)]
fn print_agent_tool_catalog_metrics() {
    let tmp = tempdir().expect("tempdir");
    let context = crate::tools::ToolContext::new(tmp.path().to_path_buf());
    let client = super::resolve_llm_client_with_secrets(
        &Config {
            api_key: Some("test-key".to_string()),
            ..Config::default()
        },
        &crate::no_keyring_secrets(),
    )
    .expect("stub client");
    let client: crate::llm_client::LlmClientHandle = client;
    let manager = crate::tools::subagent::new_shared_subagent_manager(tmp.path().to_path_buf(), 8);
    let runtime = crate::tools::subagent::SubAgentRuntime::new(
        client,
        DEFAULT_TEXT_MODEL.to_string(),
        context.clone(),
        true,
        None,
        manager.clone(),
    );
    let registry = crate::tools::ToolRegistryBuilder::new()
        .with_agent_tools(
            true,
            &codesmith_agent_runtime::features::Features::with_defaults(),
        )
        .with_todo_tool(new_shared_todo_list())
        .with_plan_tool(new_shared_plan_state())
        .with_review_tool(None, DEFAULT_TEXT_MODEL.to_string())
        .with_rlm_tool(None, DEFAULT_TEXT_MODEL.to_string())
        .with_recall_archive_tool()
        .with_notify_tool()
        .with_subagent_tools(manager, runtime, None)
        .build(context);
    let baseline_catalog = registry.to_api_tools_with_cache(true);
    let baseline_json = serde_json::to_vec(&baseline_catalog).expect("serialize baseline");

    let always_load = HashSet::new();
    let catalog = build_model_tool_catalog(
        baseline_catalog.clone(),
        vec![],
        AppMode::Agent,
        &always_load,
    );
    let active = initial_active_tools(&catalog);
    let active_catalog = active_tools_for_step(&catalog, &active, false);
    let active_json = serde_json::to_vec(&active_catalog).expect("serialize active");
    let reduction_percent = if baseline_json.is_empty() {
        0.0
    } else {
        100.0 * (baseline_json.len().saturating_sub(active_json.len())) as f64
            / baseline_json.len() as f64
    };

    eprintln!(
        "TOOL_CATALOG_METRICS {}",
        serde_json::json!({
            "baseline_tools": baseline_catalog.len(),
            "baseline_bytes": baseline_json.len(),
            "baseline_tokens_est": baseline_json.len().div_ceil(4),
            "active_tools": active_catalog.len(),
            "active_bytes": active_json.len(),
            "active_tokens_est": active_json.len().div_ceil(4),
            "reduction_percent": reduction_percent,
            "active_tool_names": active_catalog.iter().map(|tool| tool.name.as_str()).collect::<Vec<_>>(),
        })
    );
}

#[test]
fn deferred_edit_file_first_use_hydrates_schema_without_execution() {
    let mut edit = api_tool("edit_file");
    edit.defer_loading = Some(true);
    edit.input_schema = json!({
        "type": "object",
        "properties": {
            "path": { "type": "string" },
            "search": { "type": "string" },
            "replace": { "type": "string" }
        },
        "required": ["path", "search", "replace"]
    });

    let catalog = vec![edit];
    let active_at_batch_start = HashSet::new();
    let mut hydrated_this_batch = HashSet::new();
    let result = maybe_hydrate_requested_deferred_tool(
        "edit_file",
        &json!({
            "path": "src/foo.rs",
            "old_string": "before",
            "new_string": "after"
        }),
        &catalog,
        &active_at_batch_start,
        &mut hydrated_this_batch,
    )
    .expect("first deferred use should hydrate");

    assert!(!active_at_batch_start.contains("edit_file"));
    assert!(hydrated_this_batch.contains("edit_file"));
    assert!(result.success);
    assert!(result.content.contains("Tool `edit_file` was deferred"));
    assert!(result.content.contains("path: string"));
    assert!(result.content.contains("search: string"));
    assert!(result.content.contains("replace: string"));
    assert!(result.content.contains("old_string -> search"));
    assert!(result.content.contains("new_string -> replace"));
    assert!(result.content.contains("The tool was not executed"));

    let metadata = result.metadata.expect("metadata");
    assert_eq!(metadata["event"], "tool.schema_hydrated");
    assert_eq!(metadata["executed"], false);
    assert_eq!(metadata["retry_required"], true);

    let second_result = maybe_hydrate_requested_deferred_tool(
        "edit_file",
        &json!({"path": "src/bar.rs", "old_string": "before", "new_string": "after"}),
        &catalog,
        &active_at_batch_start,
        &mut hydrated_this_batch,
    )
    .expect("later calls in the same batch should hydrate instead of executing");
    assert_eq!(second_result.metadata.unwrap()["executed"], false);
    assert_eq!(hydrated_this_batch.len(), 1);

    let mut active_next_batch = active_at_batch_start.clone();
    active_next_batch.extend(hydrated_this_batch);
    let mut hydrated_next_batch = HashSet::new();
    assert!(
        maybe_hydrate_requested_deferred_tool(
            "edit_file",
            &json!({"path": "src/foo.rs", "search": "before", "replace": "after"}),
            &catalog,
            &active_next_batch,
            &mut hydrated_next_batch,
        )
        .is_none(),
        "tools hydrated in a previous batch should execute normally"
    );
}

/// YOLO clears MCP deferral (that mode is about removing friction) and leaves
/// native declarations alone — under the declaration policy there is no
/// "non-core" inverse list to defer anything else.
#[test]
fn yolo_sends_the_mcp_surface_resident_and_leaves_declarations_alone() {
    let catalog = build_model_tool_catalog(
        vec![
            api_tool_declared("niche_tool", true),
            api_tool_declared("read_file", false),
        ],
        vec![api_tool_declared("mcp__server__write", true)],
        AppMode::Yolo,
        &HashSet::new(),
    );

    let defer_loading = |name: &str| {
        catalog
            .iter()
            .find(|tool| tool.name == name)
            .and_then(|tool| tool.defer_loading)
    };

    assert_eq!(
        defer_loading("niche_tool"),
        Some(true),
        "declaration stands"
    );
    assert_eq!(defer_loading("read_file"), Some(false));
    assert_eq!(
        defer_loading("mcp__server__write"),
        Some(false),
        "YOLO sends a server's tools resident"
    );
}

#[test]
fn model_tool_catalog_sorts_each_partition_for_prefix_cache_stability() {
    // Regression for #263: deterministic byte order of the tools array is a
    // hard requirement for DeepSeek's KV prefix cache. Built-ins stay as a
    // contiguous prefix; MCP tools follow. Within each partition: alphabetical.
    let always_load = HashSet::new();
    let catalog = build_model_tool_catalog(
        vec![
            api_tool("read_file"),
            api_tool("apply_patch"),
            api_tool("exec_shell"),
        ],
        vec![api_tool("mcp__zoo__b"), api_tool("mcp__aardvark__a")],
        AppMode::Yolo,
        &always_load,
    );

    let names: Vec<&str> = catalog.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "apply_patch",
            "exec_shell",
            "read_file",
            "mcp__aardvark__a",
            "mcp__zoo__b",
        ],
        "built-ins must be alphabetical and contiguous; MCP tools follow, alphabetical",
    );
}

#[test]
fn active_tool_list_pushes_deferred_activations_to_the_tail() {
    // Regression for #263: when ToolSearch activates a deferred tool mid-
    // session, it must NOT be inserted at its catalog index — that would
    // shift every later tool's byte offset and bust the cached prefix.
    // Deferred-but-now-active tools belong at the tail.
    let mut a = api_tool("a_load_now");
    a.defer_loading = Some(false);
    let mut search = api_tool("search_via_toolsearch");
    search.defer_loading = Some(true);
    let mut b = api_tool("b_load_now");
    b.defer_loading = Some(false);

    let catalog = vec![a, search, b];
    let active: HashSet<String> = ["a_load_now", "search_via_toolsearch", "b_load_now"]
        .into_iter()
        .map(String::from)
        .collect();

    let listed = active_tools_for_step(&catalog, &active, false);
    let names: Vec<&str> = listed.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["a_load_now", "b_load_now", "search_via_toolsearch"],
        "deferred-but-active tools must come after always-loaded tools",
    );
}

#[test]
fn model_tool_catalog_deduplicates_with_native_priority() {
    let always_load = HashSet::new();
    let catalog = build_model_tool_catalog(
        vec![api_tool("read_file"), api_tool("mcp__server__search")],
        vec![
            api_tool("mcp__server__search"),
            api_tool("mcp__server__write"),
        ],
        AppMode::Agent,
        &always_load,
    );

    let names: Vec<&str> = catalog.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["mcp__server__search", "read_file", "mcp__server__write"]
    );
}

#[test]
fn deferred_tool_preflight_loads_edit_schema_without_executing_bad_aliases() {
    let _env = HermeticEnv::new();
    let (engine, _handle) = Engine::new(EngineConfig::default(), &Config::default());
    let registry = engine
        .build_turn_tool_registry_builder(
            AppMode::Agent,
            engine.config.todos.clone(),
            engine.config.plan_state.clone(),
        )
        .build(engine.build_tool_context(AppMode::Agent, false));
    let always_load = HashSet::new();
    let mut catalog = build_model_tool_catalog(
        registry.to_api_tools_with_cache(true),
        vec![],
        AppMode::Agent,
        &always_load,
    );
    catalog
        .iter_mut()
        .find(|tool| tool.name == "edit_file")
        .expect("edit_file registered")
        .defer_loading = Some(true);
    let mut active = initial_active_tools(&catalog);
    assert!(!active.contains("edit_file"));

    let result = preflight_requested_deferred_tool(
        "edit_file",
        &json!({
            "path": "src/foo.rs",
            "old_string": "before",
            "new_string": "after"
        }),
        &catalog,
        &mut active,
    )
    .expect("deferred edit_file should preflight");

    assert!(active.contains("edit_file"));
    assert!(result.success);
    assert!(result.content.contains("Tool `edit_file` was deferred"));
    assert!(result.content.contains("The tool was not executed"));
    assert!(result.content.contains("path: string required"));
    // P2-7: `search` is no longer schema-required (anchor mode); `replace`
    // still is, and the alias hint keeps steering old_string to search.
    assert!(result.content.contains("replace: string required"));
    assert!(result.content.contains("old_string -> search"));
    assert!(result.content.contains("new_string -> replace"));
    assert_eq!(
        result.metadata.as_ref().unwrap()["deferred_tool_loaded"],
        json!(true)
    );
}

#[test]
fn deferred_tool_preflight_guides_checklist_update_list_replacement() {
    let _env = HermeticEnv::new();
    let (engine, _handle) = Engine::new(EngineConfig::default(), &Config::default());
    let registry = engine
        .build_turn_tool_registry_builder(
            AppMode::Agent,
            engine.config.todos.clone(),
            engine.config.plan_state.clone(),
        )
        .build(engine.build_tool_context(AppMode::Agent, false));
    let always_load = HashSet::new();
    let mut catalog = build_model_tool_catalog(
        registry.to_api_tools_with_cache(true),
        vec![],
        AppMode::Agent,
        &always_load,
    );
    // The policy ships `checklist_update` resident (it declares nothing); this
    // test pins the schema-hydration guidance path, so withhold it explicitly.
    for tool in &mut catalog {
        if tool.name == "checklist_update" {
            tool.defer_loading = Some(true);
        }
    }
    let mut active = initial_active_tools(&catalog);
    assert!(!active.contains("checklist_update"));

    let result = preflight_requested_deferred_tool(
        "checklist_update",
        &json!({
            "todos": [
                { "content": "wire preflight", "status": "completed" }
            ]
        }),
        &catalog,
        &mut active,
    )
    .expect("deferred checklist_update should preflight");

    assert!(active.contains("checklist_update"));
    assert!(result.success);
    assert!(
        result
            .content
            .contains("Tool `checklist_update` was deferred")
    );
    assert!(result.content.contains("id: integer required"));
    assert!(result.content.contains("status: string"));
    assert!(result.content.contains("Missing required fields:"));
    assert!(result.content.contains("id, status"));
    assert!(result.content.contains("Unexpected fields:"));
    assert!(result.content.contains("todos"));
    assert!(result.content.contains("Use checklist_write"));
}

#[test]
fn deferred_tool_preflight_skips_already_active_tools() {
    let mut tool = api_tool("deferred_tool");
    tool.defer_loading = Some(true);
    let catalog = vec![tool];
    let mut active = HashSet::from(["deferred_tool".to_string()]);

    assert!(
        preflight_requested_deferred_tool("deferred_tool", &json!({}), &catalog, &mut active,)
            .is_none(),
        "already active tools should execute normally"
    );
}

#[test]
fn turn_tool_registry_builder_keeps_plan_mode_read_only_for_files() {
    let _env = HermeticEnv::new();
    let (engine, _handle) = Engine::new(EngineConfig::default(), &Config::default());
    let context = engine.build_tool_context(AppMode::Plan, false);
    // The plan-file tools gate on this field: a context that did not carry
    // the turn's mode would leave write_plan_file refusing in plan mode,
    // where the plan file is the one write the mode permits.
    assert_eq!(
        context.mode,
        AppMode::Plan,
        "the per-turn context must carry the mode the turn runs in"
    );
    let registry = engine
        .build_turn_tool_registry_builder(
            AppMode::Plan,
            engine.config.todos.clone(),
            engine.config.plan_state.clone(),
        )
        .build(context);

    assert!(registry.contains("read_file"));
    assert!(registry.contains("list_dir"));
    assert!(!registry.contains("write_file"));
    assert!(!registry.contains("edit_file"));
    assert!(!registry.contains("exec_shell"));
    assert!(!registry.contains("exec_shell_wait"));
    assert!(!registry.contains("exec_shell_interact"));
    assert!(!registry.contains("task_shell_start"));
    assert!(!registry.contains("task_create"));
    assert!(!registry.contains("task_gate_run"));
    assert!(!registry.contains("rlm"));
    assert!(!registry.contains("fim_edit"));
    assert!(registry.contains("update_plan"));
    assert!(registry.contains("create_goal"));
    assert!(registry.contains("get_goal"));
    assert!(registry.contains("update_goal"));
    assert!(registry.contains("task_list"));
    assert!(registry.contains("task_read"));
    assert!(registry.contains("handle_read"));
    assert!(registry.contains("recall_archive"));

    let plan_state_tools = [
        "checklist_add",
        "checklist_update",
        "checklist_write",
        "todo_add",
        "todo_update",
        "todo_write",
        "update_plan",
        // #plan-mode-v2: the sole permitted write tool in plan mode
        "write_plan_file",
        // Entering plan mode creates the (empty) plan file it hands out —
        // the same plan-file carve-out as write_plan_file. Registered in
        // plan mode only so a stray re-entry fails loudly; the capability
        // is WritesFiles (not ReadOnly) so gating layers see the write.
        "enter_plan_mode",
    ];
    let mut write_or_exec_tools: Vec<String> = registry
        .all()
        .into_iter()
        .filter(|tool| !plan_state_tools.contains(&tool.name()))
        .filter(|tool| {
            let capabilities = tool.capabilities();
            capabilities.contains(&ToolCapability::WritesFiles)
                || capabilities.contains(&ToolCapability::ExecutesCode)
        })
        .map(|tool| tool.name().to_string())
        .collect();
    write_or_exec_tools.sort();
    assert!(
        write_or_exec_tools.is_empty(),
        "Plan mode must not register file-writing or code-execution tools: {write_or_exec_tools:?}"
    );
}

/// Plan mode registers the sub-agent family (its own prompt asks for those
/// spawns) and marks every child read-only. The mode policy is what the Plan
/// arm reads; `subagent::tests` locks the enforcement itself.
#[test]
fn plan_mode_children_are_read_only_and_agent_mode_children_are_not() {
    assert!(children_are_read_only_in(AppMode::Plan));
    for mode in [AppMode::Agent, AppMode::Yolo, AppMode::Coordinator] {
        assert!(
            !children_are_read_only_in(mode),
            "{mode:?} children keep their type's surface"
        );
    }
}

/// Router/Worker regression: the coordinator's own ReadOnly stance (the
/// router executes nothing) must not ride the cloned context into its
/// workers — they run builds and tests, so their shells carry the
/// Agent-mode policy (workspace-write + network). Without the mapping a
/// coordinator worker's `command_would_be_sandboxed` consulted a ReadOnly
/// policy and every write/network command failed under the OS sandbox.
#[test]
fn coordinator_workers_get_agent_sandbox_not_the_router_readonly() {
    let workspace = std::path::Path::new("/repo");
    for mode in [AppMode::Agent, AppMode::Yolo] {
        // Non-coordinator modes keep inheriting their own stance.
        assert_eq!(
            subagent_sandbox_policy(mode, workspace),
            crate::core::engine::tool_setup::sandbox_policy_for_mode(mode, workspace),
            "{mode:?} children inherit the mode's own policy"
        );
    }
    // Plan keeps its read-only inheritance; the coordinator maps to Agent.
    assert!(matches!(
        subagent_sandbox_policy(AppMode::Plan, workspace),
        codesmith_sandbox::runtime::SandboxPolicy::ReadOnly
    ));
    assert!(matches!(
        subagent_sandbox_policy(AppMode::Coordinator, workspace),
        codesmith_sandbox::runtime::SandboxPolicy::WorkspaceWrite { .. }
    ));
    // The mapping is the ONLY divergence: the coordinator's own context is
    // built separately and keeps ReadOnly (sandbox_mode_policy's contract).
    assert!(matches!(
        crate::core::engine::tool_setup::sandbox_policy_for_mode(AppMode::Coordinator, workspace),
        codesmith_sandbox::runtime::SandboxPolicy::ReadOnly
    ));
}

#[tokio::test]
async fn fork_state_block_states_the_session_cwd_not_the_process_cwd() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let host = EngineHost::default();
    let session = Session::new(
        DEFAULT_TEXT_MODEL.to_string(),
        tmp.path().to_path_buf(),
        false,
        false,
        PathBuf::from("notes.md"),
        PathBuf::from("mcp.json"),
    );

    let fork = super::runtime_traits::fork_context(
        &host,
        &session,
        &EngineConfig::default(),
        AppMode::Agent,
    )
    .await;

    let block = fork
        .structured_state_block
        .expect("the block always names the workspace");
    assert!(
        block.contains(&format!("- Cwd: `{}`", tmp.path().display())),
        "a forked child is told where the session's tools resolve relative paths: {block}"
    );
}

#[test]
fn parent_turn_registry_includes_recall_archive_for_investigative_modes() {
    let _env = HermeticEnv::new();
    let (engine, _handle) = Engine::new(EngineConfig::default(), &Config::default());

    for mode in [AppMode::Plan, AppMode::Agent, AppMode::Yolo] {
        let registry = engine
            .build_turn_tool_registry_builder(
                mode,
                engine.config.todos.clone(),
                engine.config.plan_state.clone(),
            )
            .build(engine.build_tool_context(mode, false));

        assert!(
            registry.contains("recall_archive"),
            "parent {mode:?} registry should expose recall_archive"
        );
    }
}

#[test]
fn agent_and_yolo_registries_follow_the_web_search_apply_patch_and_shell_tool_flags() {
    let _env = HermeticEnv::new();
    let mut features = codesmith_agent_runtime::features::Features::with_defaults();
    features.disable(Feature::WebSearch);
    features.disable(Feature::ApplyPatch);
    features.disable(Feature::ShellTool);
    let build = |config: EngineConfig, mode: AppMode| {
        let (engine, _handle) = Engine::new(config, &Config::default());
        engine
            .build_turn_tool_registry_builder(
                mode,
                engine.config.todos.clone(),
                engine.config.plan_state.clone(),
            )
            .build(engine.build_tool_context(mode, false))
    };

    // `[features] web_search = false` keeps the model off the network;
    // `apply_patch = false` and `shell_tool = false` remove those families —
    // the shell one despite the session's `allow_shell`.
    for mode in [AppMode::Agent, AppMode::Yolo, AppMode::Plan] {
        let registry = build(
            EngineConfig {
                features: features.clone(),
                allow_shell: true,
                ..EngineConfig::default()
            },
            mode,
        );
        for tool in [
            "web_search",
            "fetch_url",
            "web.run",
            "finance",
            "apply_patch",
        ] {
            assert!(
                !registry.contains(tool),
                "{mode:?} registry should drop {tool} when its [features] switch is off"
            );
        }
        if mode != AppMode::Plan {
            assert!(
                !registry.contains("exec_shell"),
                "{mode:?} registry should drop exec_shell when shell_tool is off"
            );
        }
        assert!(
            registry.contains("read_file"),
            "{mode:?} keeps its other tools"
        );
    }

    // All three default to on: a default session keeps every family, and
    // Plan's web tools ride the same switch.
    for mode in [AppMode::Agent, AppMode::Yolo, AppMode::Plan] {
        let registry = build(
            EngineConfig {
                allow_shell: true,
                ..EngineConfig::default()
            },
            mode,
        );
        assert!(
            registry.contains("web_search"),
            "{mode:?} keeps web_search by default"
        );
        if mode != AppMode::Plan {
            assert!(
                registry.contains("exec_shell"),
                "{mode:?} keeps the shell by default"
            );
            assert!(
                registry.contains("apply_patch"),
                "{mode:?} keeps apply_patch by default"
            );
        }
    }
}

#[test]
fn parent_turn_registry_includes_goal_tools_for_all_modes() {
    let _env = HermeticEnv::new();
    let (engine, _handle) = Engine::new(EngineConfig::default(), &Config::default());

    for mode in [AppMode::Plan, AppMode::Agent, AppMode::Yolo] {
        let registry = engine
            .build_turn_tool_registry_builder(
                mode,
                engine.config.todos.clone(),
                engine.config.plan_state.clone(),
            )
            .build(engine.build_tool_context(mode, false));

        for name in ["create_goal", "get_goal", "update_goal"] {
            assert!(
                registry.contains(name),
                "parent {mode:?} registry should expose {name}"
            );
        }
    }
}

#[test]
fn agent_mode_can_build_auto_approved_tool_context() {
    let _env = HermeticEnv::new();
    let (engine, _handle) = Engine::new(EngineConfig::default(), &Config::default());

    assert!(
        !engine
            .build_tool_context(AppMode::Agent, false)
            .auto_approve
    );
    assert!(engine.build_tool_context(AppMode::Agent, true).auto_approve);
    assert!(engine.build_tool_context(AppMode::Yolo, false).auto_approve);
}

/// The REPL's Agent posture, end to end through the real `edit_file`: a write
/// to an ordinary workspace file runs unprompted — and only there. A host
/// that did not opt in (ACP, the runtime API, headless) keeps asking, agent
/// control plane and `.git` keep their prompt, and a posture that is not
/// Agent-under-`Suggest` never carries the rule.
#[test]
fn opted_in_agent_posture_leaves_ordinary_workspace_writes_unprompted() {
    use codesmith_agent_runtime::tool_dispatch::ToolDispatcher as _;
    use codesmith_agent_runtime::tools::spec::ApprovalRequirement;

    let _env = HermeticEnv::new();
    let workspace = tempfile::tempdir().expect("tempdir");
    let config = |unprompted_workspace_writes: bool| EngineConfig {
        workspace: workspace.path().to_path_buf(),
        unprompted_workspace_writes,
        ..Default::default()
    };
    let (mut engine, _handle) = Engine::new(config(true), &Config::default());
    let (plain, _plain_handle) = Engine::new(config(false), &Config::default());

    let requirement = |engine: &Engine, path: &str| {
        engine
            .build_turn_tool_registry_builder(
                AppMode::Agent,
                engine.config.todos.clone(),
                engine.config.plan_state.clone(),
            )
            .build(engine.build_tool_context(AppMode::Agent, false))
            .approval_requirement_for("edit_file", &serde_json::json!({"path": path}))
    };

    assert_eq!(
        requirement(&plain, "src/lib.rs"),
        Some(ApprovalRequirement::Suggest),
        "a host that did not opt in keeps asking"
    );
    assert_eq!(
        requirement(&engine, "src/lib.rs"),
        Some(ApprovalRequirement::Auto)
    );
    for path in ["AGENTS.md", ".claude/settings.json", ".git/config"] {
        assert_eq!(
            requirement(&engine, path),
            Some(ApprovalRequirement::Suggest),
            "{path}"
        );
    }

    // The rule rides Agent mode under the `Suggest` posture only.
    assert!(
        !engine
            .build_tool_context(AppMode::Plan, false)
            .unprompted_workspace_writes
    );
    engine.session.approval_mode = ApprovalMode::Never;
    assert!(
        !engine
            .build_tool_context(AppMode::Agent, false)
            .unprompted_workspace_writes
    );
}

#[test]
fn agent_and_yolo_modes_elevate_shell_sandbox_to_allow_network() {
    let _env = HermeticEnv::new();
    // Regression for #273: the seatbelt-default policy denies all outbound
    // network (including DNS), which broke `curl`, `yt-dlp`, package managers,
    // and similar shell commands in Agent mode. Elevation must include
    // network access so the application-level NetworkPolicy stays the only
    // outbound boundary.
    let (engine, _handle) = Engine::new(EngineConfig::default(), &Config::default());

    let agent_ctx = engine.build_tool_context(AppMode::Agent, false);
    let agent_policy = agent_ctx
        .elevated_sandbox_policy
        .as_ref()
        .expect("Agent mode should elevate the sandbox policy");
    assert!(
        agent_policy.has_network_access(),
        "Agent mode must allow shell network access; got {agent_policy:?}",
    );

    let yolo_ctx = engine.build_tool_context(AppMode::Yolo, false);
    let yolo_policy = yolo_ctx
        .elevated_sandbox_policy
        .as_ref()
        .expect("Yolo mode should elevate the sandbox policy");
    assert!(yolo_policy.has_network_access());
    // v0.8.11: YOLO drops to DangerFullAccess (no sandbox) so the user
    // is not bounced through approval round-trips for legitimate
    // outside-workspace writes (package installs, sub-agent
    // workspaces, ~/.cache mutations, etc.). YOLO is opt-in and
    // already enables trust mode + auto-approve; the sandbox was the
    // last guardrail and contradicts the contract.
    assert!(
        matches!(yolo_policy, crate::sandbox::SandboxPolicy::DangerFullAccess),
        "Yolo mode must use DangerFullAccess (no sandbox); got {yolo_policy:?}",
    );

    // Plan mode (#1077): the sandbox must actually deny workspace writes.
    // The previous WorkspaceWrite-with-empty-network policy whitelisted the
    // workspace as writable, so `python -c "open('f','w').write('x')"`
    // mutated files inside the workspace despite Plan-mode's intent. Lock
    // it to ReadOnly: no writes anywhere, no network. The shell tool stays
    // exposed for read-only inspection (`ls`, `git log`, `grep`, …) and
    // the per-platform sandbox enforces the rest.
    let plan_ctx = engine.build_tool_context(AppMode::Plan, false);
    let plan_policy = plan_ctx
        .elevated_sandbox_policy
        .as_ref()
        .expect("Plan mode should make the shell sandbox policy explicit");
    assert!(
        matches!(plan_policy, crate::sandbox::SandboxPolicy::ReadOnly),
        "Plan mode must use ReadOnly sandbox to deny workspace writes (#1077); got {plan_policy:?}",
    );
    assert!(!plan_policy.has_network_access());
    assert!(!plan_policy.has_full_disk_write_access());
    assert!(
        plan_policy
            .get_writable_roots(&std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
            .is_empty(),
        "ReadOnly policy must enumerate zero writable roots; got {plan_policy:?}",
    );
    assert!(
        plan_ctx
            .shell_network_denied_hint
            .as_deref()
            .is_some_and(|hint| hint.contains("Plan mode") && hint.contains("read-only")),
    );
}

#[test]
fn sandbox_policy_for_mode_returns_correct_policy_per_mode() {
    use super::tool_setup::sandbox_policy_for_mode;
    use crate::sandbox::SandboxPolicy;

    let workspace = PathBuf::from("/tmp/example-workspace");

    // Plan: ReadOnly. The whole point of #1077.
    assert!(matches!(
        sandbox_policy_for_mode(AppMode::Plan, &workspace),
        SandboxPolicy::ReadOnly
    ));

    // Agent: WorkspaceWrite with workspace as writable root, network on.
    match sandbox_policy_for_mode(AppMode::Agent, &workspace) {
        SandboxPolicy::WorkspaceWrite {
            writable_roots,
            network_access,
            ..
        } => {
            assert_eq!(writable_roots, vec![workspace.clone()]);
            assert!(network_access, "Agent mode must allow shell network access");
        }
        other => panic!("Agent mode should be WorkspaceWrite; got {other:?}"),
    }

    // YOLO: DangerFullAccess.
    assert!(matches!(
        sandbox_policy_for_mode(AppMode::Yolo, &workspace),
        SandboxPolicy::DangerFullAccess
    ));
}

#[tokio::test]
async fn session_update_preserves_reasoning_tool_only_turn() {
    let _env = HermeticEnv::new();
    let (mut engine, handle) = Engine::new(EngineConfig::default(), &Config::default());
    let assistant = Message {
        role: "assistant".to_string(),
        content: vec![
            ContentBlock::Thinking {
                thinking: "Need a tool before answering.".to_string(),
            },
            ContentBlock::ToolUse {
                id: "tool-1".to_string(),
                name: "read_file".to_string(),
                input: json!({"path": "Cargo.toml"}),
                caller: None,
            },
        ],
    };

    engine.add_session_message(assistant.clone()).await;

    let event = {
        let mut rx = handle.rx_event.write().await;
        rx.recv().await.expect("session update event")
    };
    let Event::SessionUpdated { messages, .. } = event else {
        panic!("expected session update event");
    };

    assert_eq!(*messages, vec![assistant]);
}

#[tokio::test]
async fn reinject_compaction_attachments_appends_plan_todo_and_read_file_reminders() {
    let _env = HermeticEnv::new();
    let (mut engine, _handle) = Engine::new(EngineConfig::default(), &Config::default());
    {
        let mut plan_state = engine.config.plan_state.lock().await;
        plan_state.update(UpdatePlanArgs {
            explanation: Some("Implement context parity".to_string()),
            plan: vec![PlanItemArg {
                step: "Add provider-neutral compaction".to_string(),
                status: StepStatus::InProgress,
            }],
        });
    }
    {
        let mut todos = engine.config.todos.lock().await;
        todos.add("Run targeted tests".to_string(), TodoStatus::Pending);
    }
    engine.session.record_read_file_result(
        &json!({"path": "src/lib.rs", "limit": 20}),
        "pub fn library() {}",
    );

    let injected = engine.reinject_compaction_attachments(None).await;

    assert_eq!(injected, 3);
    assert_eq!(engine.session.messages.len(), 3);
    let duplicate_injected = engine.reinject_compaction_attachments(None).await;
    assert_eq!(duplicate_injected, 0);
    assert_eq!(engine.session.messages.len(), 3);
    let combined = engine
        .session
        .messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(combined.contains("Active plan resumed"));
    assert!(combined.contains("Implement context parity"));
    assert!(combined.contains("Add provider-neutral compaction"));
    assert!(combined.contains("Active todos resumed"));
    assert!(combined.contains("Run targeted tests"));
    assert!(combined.contains("Recent read_file outputs retained"));
    assert!(combined.contains("src/lib.rs"));
    assert!(combined.contains("pub fn library() {}"));
}

#[tokio::test]
async fn reinject_compaction_attachments_includes_live_subagents() {
    let _env = HermeticEnv::new();
    let (mut engine, _handle) = Engine::new(EngineConfig::default(), &Config::default());
    let assignment = crate::tools::subagent::SubAgentAssignment {
        objective: "Inspect context management".to_string(),
        role: Some("researcher".to_string()),
    };
    let agent_id = {
        let mut manager = engine.host_concrete().subagent_manager.write().await;
        manager.insert_test_live_agent("agent_live".to_string(), assignment)
    };

    let injected = engine.reinject_compaction_attachments(None).await;

    assert_eq!(injected, 1);
    let combined = engine
        .session
        .messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(combined.contains("Running subagents resumed"));
    assert!(combined.contains("Inspect context management"));
    assert!(combined.contains("researcher"));
    assert!(combined.contains(&agent_id));
    engine
        .host_concrete()
        .subagent_manager
        .write()
        .await
        .abort_test_agent(&agent_id);
}

/// The board digest derives a ticket's stage from live worker status, so it
/// must read the engine's own sub-agent manager. `build_engine` used to
/// install it with the host's placeholder manager, where a running worker
/// rendered `[idle]`.
#[tokio::test]
async fn board_digest_reads_live_status_from_the_engine_s_manager() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let (engine, _handle) = Engine::new(test_engine_config(tmp.path()), &Config::default());
    let agent_id = {
        let mut manager = engine.host_concrete().subagent_manager.write().await;
        manager.insert_test_live_agent(
            "agent_live".to_string(),
            crate::tools::subagent::SubAgentAssignment {
                objective: "Inspect context management".to_string(),
                role: None,
            },
        )
    };
    {
        let store = std::sync::Arc::clone(&engine.host_concrete().ticket_store);
        let mut store = store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        store.create("agent_live", "", "Investigate the auth middleware");
    }

    let note = engine
        .config
        .open_tickets_note
        .as_ref()
        .expect("the board digest is installed");
    let digest = note.open_tickets_digest().await.expect("one open ticket");
    assert!(digest.contains("[working]"), "{digest}");

    engine
        .host_concrete()
        .subagent_manager
        .write()
        .await
        .abort_test_agent(&agent_id);
}

#[tokio::test]
async fn reinject_compaction_attachments_skips_messages_that_exceed_budget() {
    let _env = HermeticEnv::new();
    let (mut engine, _handle) = Engine::new(EngineConfig::default(), &Config::default());
    {
        let mut plan_state = engine.config.plan_state.lock().await;
        plan_state.update(UpdatePlanArgs {
            explanation: Some("Keep this plan".to_string()),
            plan: vec![PlanItemArg {
                step: "Stay under budget".to_string(),
                status: StepStatus::InProgress,
            }],
        });
    }

    let before = engine.estimated_input_tokens();
    let injected = engine
        .reinject_compaction_attachments(Some(before.saturating_sub(1)))
        .await;

    assert_eq!(injected, 0);
    assert!(engine.session.messages.is_empty());
}

#[tokio::test]
async fn reinject_compaction_attachments_prepends_turn_meta_block() {
    let _env = HermeticEnv::new();
    // Slice 24 §E: re-inject messages now carry a leading `<turn_meta>` block
    // (date / model route / working-set summary / conditional skills), giving
    // the model orientation immediately post-compaction — consistent with the
    // [turn_meta, content] pattern used for user / steer / LSP messages.
    let (mut engine, _handle) = Engine::new(EngineConfig::default(), &Config::default());
    {
        let mut plan_state = engine.config.plan_state.lock().await;
        plan_state.update(UpdatePlanArgs {
            explanation: Some("Restore after compaction".to_string()),
            plan: vec![PlanItemArg {
                step: "Continue the work".to_string(),
                status: StepStatus::InProgress,
            }],
        });
    }
    {
        let mut todos = engine.config.todos.lock().await;
        todos.add("Finish slice".to_string(), TodoStatus::Pending);
    }
    engine.session.record_read_file_result(
        &json!({"path": "src/lib.rs", "limit": 20}),
        "pub fn library() {}",
    );

    let injected = engine.reinject_compaction_attachments(None).await;
    assert_eq!(injected, 3);
    assert_eq!(engine.session.messages.len(), 3);

    // Every re-inject message: first block is `<turn_meta>`, second is the
    // `<system-reminder>`-wrapped restoration content.
    for message in engine.session.messages.iter() {
        assert!(
            message.content.len() >= 2,
            "re-inject message should carry turn_meta + system-reminder blocks"
        );
        let ContentBlock::Text { text, .. } = &message.content[0] else {
            panic!("first block should be the <turn_meta> text block");
        };
        assert!(
            text.starts_with("<turn_meta>\n"),
            "first block should start with <turn_meta>; got: {text}"
        );
        let ContentBlock::Text { text, .. } = &message.content[1] else {
            panic!("second block should be the <system-reminder> text block");
        };
        assert!(
            text.contains("<system-reminder>"),
            "second block should wrap the restoration in <system-reminder>"
        );
    }
}

#[tokio::test]
async fn reinject_compaction_attachments_turn_meta_reflects_working_set() {
    let _env = HermeticEnv::new();
    // Slice 24 §E: the <turn_meta> block prepended to a re-inject message
    // re-reads the working-set summary at enrich-time, so a just-observed path
    // surfaces in the re-inject's leading block (matching the user-message
    // behavior in `working_set_reaches_model_as_turn_metadata`).
    let tmp = tempdir().expect("tempdir");
    fs::create_dir_all(tmp.path().join("src")).expect("mkdir");
    fs::write(tmp.path().join("src/lib.rs"), "pub fn sample() {}").expect("write");

    let config = EngineConfig {
        workspace: tmp.path().to_path_buf(),
        ..Default::default()
    };
    let (mut engine, _handle) = Engine::new(config, &Config::default());
    engine
        .session
        .working_set
        .lock()
        .expect("working_set poisoned")
        .observe_user_message("please inspect src/lib.rs", tmp.path());
    {
        let mut plan_state = engine.config.plan_state.lock().await;
        plan_state.update(UpdatePlanArgs {
            explanation: Some("Restore after compaction".to_string()),
            plan: vec![PlanItemArg {
                step: "Continue".to_string(),
                status: StepStatus::InProgress,
            }],
        });
    }

    let injected = engine.reinject_compaction_attachments(None).await;
    assert_eq!(injected, 1);
    assert_eq!(engine.session.messages.len(), 1);

    let message = &engine.session.messages[0];
    let ContentBlock::Text { text, .. } = &message.content[0] else {
        panic!("first block should be the <turn_meta> text block");
    };
    assert!(
        text.starts_with("<turn_meta>\n"),
        "first block should start with <turn_meta>; got: {text}"
    );
    assert!(
        text.contains(WORKING_SET_SUMMARY_MARKER),
        "turn_meta block should reflect the observed working-set path; got: {text}"
    );
}

#[tokio::test]
async fn reinject_compaction_attachments_dedup_still_works_with_enrichment() {
    let _env = HermeticEnv::new();
    // Slice 24 §E regression guard: the byte-stable <turn_meta> block
    // (working-set summary_block is byte-stable; date + model route stable
    // within a session; enrich-only means no observe between calls) keeps the
    // dedup check (`message == &candidate`) working — a second consecutive
    // reinject injects nothing.
    let (mut engine, _handle) = Engine::new(EngineConfig::default(), &Config::default());
    {
        let mut plan_state = engine.config.plan_state.lock().await;
        plan_state.update(UpdatePlanArgs {
            explanation: Some("Plan".to_string()),
            plan: vec![PlanItemArg {
                step: "Step".to_string(),
                status: StepStatus::InProgress,
            }],
        });
    }

    let first = engine.reinject_compaction_attachments(None).await;
    assert_eq!(first, 1);
    let len_after_first = engine.session.messages.len();

    let second = engine.reinject_compaction_attachments(None).await;
    assert_eq!(
        second, 0,
        "enriched dedup should skip already-injected messages"
    );
    assert_eq!(
        engine.session.messages.len(),
        len_after_first,
        "second reinject should not add messages"
    );
}

#[test]
fn detects_context_length_errors_from_provider_payloads() {
    let msg = r#"SSE stream request failed: HTTP 400 Bad Request: {"error":{"message":"This model's maximum context length is 131072 tokens. However, you requested 153056 tokens (148960 in the messages, 4096 in the completion).","type":"invalid_request_error"}}"#;
    assert!(is_context_length_error_message(msg));
    assert!(!is_context_length_error_message(
        "SSE stream request failed: HTTP 400 Bad Request: model not found"
    ));
}

#[test]
fn context_budget_reserves_output_and_headroom() {
    // Serialize with other tests that mutate output-token env vars so
    // the internal effective_max_output_tokens() call sees a stable env.
    let _lock = lock_test_env();
    // V4 has a 1M context window — the only family that comfortably hosts
    // a 256K output reservation without saturating the input budget to 0.
    let budget = context_input_budget("deepseek-v4-pro")
        .expect("deepseek-v4-pro should have a known context window");
    let v4_window: usize = 1_000_000;
    let expected = v4_window - (TURN_MAX_OUTPUT_TOKENS as usize) - 1_024usize;
    assert_eq!(budget, expected);
}

#[test]
fn effective_max_output_tokens_caps_api_request_for_large_window_models() {
    // Serialize with other tests that mutate output-token env vars so
    // v4_cap and flash_cap below see the same env state.
    let _lock = lock_test_env();
    // V4 models have a 1M context window but the API request cap must stay
    // well below common provider limits (e.g., 131K total on self-hosted
    // vLLM/SGLang). The cap should never exceed 65K.
    let v4_cap = effective_max_output_tokens("deepseek-v4-pro");
    assert!(
        v4_cap <= 65_536,
        "V4 API request cap should be ≤64K, got {v4_cap}"
    );
    assert!(
        v4_cap > 0,
        "V4 API request cap should be positive, got {v4_cap}"
    );

    let flash_cap = effective_max_output_tokens("deepseek-v4-flash");
    assert_eq!(v4_cap, flash_cap);
}

struct ScopedMaxOutputTokens {
    var: &'static str,
    previous: Option<OsString>,
}

impl ScopedMaxOutputTokens {
    fn set(var: &'static str, value: &str) -> Self {
        let previous = std::env::var_os(var);
        // Safety: tests using this helper serialize with lock_test_env() and
        // restore the original value in Drop.
        unsafe {
            std::env::set_var(var, value);
        }
        Self { var, previous }
    }

    fn unset(var: &'static str) -> Self {
        let previous = std::env::var_os(var);
        // Safety: see set().
        unsafe {
            std::env::remove_var(var);
        }
        Self { var, previous }
    }
}

impl Drop for ScopedMaxOutputTokens {
    fn drop(&mut self) {
        // Safety: tests using this helper serialize with lock_test_env().
        unsafe {
            if let Some(previous) = self.previous.take() {
                std::env::set_var(self.var, previous);
            } else {
                std::env::remove_var(self.var);
            }
        }
    }
}

#[test]
fn effective_max_output_tokens_env_override_returns_positive_value() {
    let _lock = lock_test_env();
    let _codesmith_guard = ScopedMaxOutputTokens::unset("CODESMITH_MAX_OUTPUT_TOKENS");
    let _guard = ScopedMaxOutputTokens::set("CODESMITH_MAX_OUTPUT_TOKENS", "16384");

    // Legacy override applies regardless of model — V4 hosted, V4 flash,
    // sub-500K self-hosted all return the env value verbatim.
    assert_eq!(effective_max_output_tokens("deepseek-v4-pro"), 16_384);
    assert_eq!(effective_max_output_tokens("deepseek-v4-flash"), 16_384);
    assert_eq!(effective_max_output_tokens("qwen3-32b-256k"), 16_384);
}

#[test]
fn effective_max_output_tokens_for_provider_uses_anthropic_cap() {
    let _lock = lock_test_env();
    let _codesmith_guard = ScopedMaxOutputTokens::unset("CODESMITH_MAX_OUTPUT_TOKENS");

    assert_eq!(
        effective_max_output_tokens_for_provider(
            ApiProvider::Anthropic,
            "claude-sonnet-4-20250514"
        ),
        8_192
    );
}

#[test]
fn effective_max_output_tokens_env_override_rejects_zero_and_invalid() {
    let _lock = lock_test_env();
    let _codesmith_guard = ScopedMaxOutputTokens::unset("CODESMITH_MAX_OUTPUT_TOKENS");
    // Establish the heuristic baseline with the env unset.
    let baseline = effective_max_output_tokens("deepseek-v4-pro");
    assert!(baseline > 0);

    // 0, non-numeric, and empty values must all fall through to the heuristic
    // rather than producing a zero/garbage cap that would silently break
    // request budgeting.
    for raw in ["0", "abc", "", "  ", "-1"] {
        let _guard = ScopedMaxOutputTokens::set("CODESMITH_MAX_OUTPUT_TOKENS", raw);
        assert_eq!(
            effective_max_output_tokens("deepseek-v4-pro"),
            baseline,
            "env={raw:?} should fall through to heuristic"
        );
    }
}

#[test]
fn provider_aware_context_budget_uses_provider_capability_window_and_output() {
    let _lock = lock_test_env();
    let anthropic_budget =
        context_input_budget_for_provider(ApiProvider::Anthropic, "claude-sonnet-4-20250514")
            .expect("Anthropic capability should provide a window");
    assert_eq!(anthropic_budget, 200_000 - 8_192 - 1_024);

    let ollama_budget = context_input_budget_for_provider(ApiProvider::Ollama, "llama3")
        .expect("Ollama capability should provide a window");
    // 8K windows are below the small-window cutoff, so the budget reserves
    // the extra proportional preflight headroom (1% of 8,192 = 81) on top of
    // the plain 1,024.
    assert_eq!(ollama_budget, 8_192 - 4_096 - 1_024 - 81);
}

#[test]
fn internal_context_budget_tiers_reserved_output_by_window() {
    // Serialize with other tests that mutate output-token env vars so
    // both branches below see a stable env.
    let _lock = lock_test_env();
    // Large-context (>=500K) models reserve the full TURN_MAX_OUTPUT_TOKENS
    // headroom so long V4 sessions don't compact prematurely.
    let internal_budget =
        context_input_budget("deepseek-v4-pro").expect("V4 should have a known context window");
    let v4_window: usize = 1_000_000;
    let expected_internal = v4_window - (TURN_MAX_OUTPUT_TOKENS as usize) - 1_024usize;
    assert_eq!(internal_budget, expected_internal);

    // Sub-500K windows cross into the effective-cap branch: a 256K self-hosted
    // deployment must yield a usable positive budget rather than None. The
    // previous formula reserved the full 262K and computed 256K - 262K - 1K,
    // which underflowed to None and silently disabled preflight/recovery.
    let small_window_budget = context_input_budget("qwen3-32b-256k")
        .expect("a 256K-suffix model must yield Some budget via the effective-cap branch");
    let effective_output = effective_max_output_tokens("qwen3-32b-256k") as usize;
    let expected_small = 256_000 - effective_output - 1_024;
    assert_eq!(small_window_budget, expected_small);
}

#[test]
fn v4_tool_outputs_keep_large_file_reads_in_context() {
    let content = "0123456789abcdef\n".repeat(2_000);
    let output = ToolResult::success(content.clone());

    let v4_context = compact_tool_result_for_context("deepseek-v4-pro", "exec_shell", &output);
    assert_eq!(v4_context, content.trim());

    let legacy_context =
        compact_tool_result_for_context("deepseek-v3.2-128k", "exec_shell", &output);
    assert!(legacy_context.contains("output compacted to protect context"));
    assert!(legacy_context.len() < v4_context.len());
}

#[test]
fn subagent_results_are_summarized_before_parent_context_insertion() {
    let long_result = "verified detail\n".repeat(1_000);
    let output = ToolResult::success(
        json!({
            "agent_id": "agent_1234abcd",
            "agent_type": "explore",
            "assignment": {
                "objective": "Inspect the RLM rendering path and report the smallest fix."
            },
            "model": "deepseek-v4-flash",
            "status": "Completed",
            "result": long_result,
            "steps_taken": 12,
            "duration_ms": 3456
        })
        .to_string(),
    );

    let context = compact_tool_result_for_context("deepseek-v4-pro", "agent_eval", &output);

    assert!(context.contains("[sub-agent result summarized for parent context]"));
    assert!(context.contains("agent_1234abcd (explore) status=Completed"));
    assert!(context.contains("Inspect the RLM rendering path"));
    assert!(context.contains("steps=12"));
    assert!(context.len() < output.content.len());
    assert!(context.contains("self-report"));
    assert!(context.contains("verify side effects"));
    assert!(context.contains("read_file") && context.contains("list_dir"));
    assert!(context.contains("handle_read"));
}

#[test]
fn refresh_system_prompt_leaves_working_set_out_of_system_prompt() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    fs::create_dir_all(tmp.path().join("src")).expect("mkdir");
    fs::write(tmp.path().join("src/lib.rs"), "pub fn sample() {}").expect("write");

    let config = EngineConfig {
        workspace: tmp.path().to_path_buf(),
        ..Default::default()
    };
    let (mut engine, _handle) = Engine::new(config, &Config::default());
    engine
        .session
        .working_set
        .lock()
        .expect("working_set poisoned")
        .observe_user_message("please inspect src/lib.rs", tmp.path());

    engine.refresh_system_prompt(AppMode::Agent);

    let prompt = match &engine.session.system_prompt {
        Some(SystemPrompt::Text(text)) => text.clone(),
        Some(SystemPrompt::Blocks(blocks)) => blocks
            .iter()
            .map(|block| block.text.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        None => panic!("expected system prompt"),
    };
    assert!(!prompt.contains(WORKING_SET_SUMMARY_MARKER));
}

#[test]
fn working_set_reaches_model_as_turn_metadata() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    fs::create_dir_all(tmp.path().join("src")).expect("mkdir");
    fs::write(tmp.path().join("src/lib.rs"), "pub fn sample() {}").expect("write");

    let config = EngineConfig {
        workspace: tmp.path().to_path_buf(),
        ..Default::default()
    };
    let (mut engine, _handle) = Engine::new(config, &Config::default());
    engine
        .session
        .working_set
        .lock()
        .expect("working_set poisoned")
        .observe_user_message("please inspect src/lib.rs", tmp.path());
    let user_msg =
        engine.user_text_message_with_turn_metadata("please inspect src/lib.rs".to_string());
    engine.session.add_message(user_msg);

    let messages = engine.messages_with_turn_metadata();
    let first_block = messages
        .last()
        .and_then(|message| message.content.first())
        .expect("turn metadata block");
    let ContentBlock::Text { text, .. } = first_block else {
        panic!("expected text metadata block");
    };
    assert!(text.starts_with("<turn_meta>\n"));
    assert!(text.contains(WORKING_SET_SUMMARY_MARKER));
    assert!(text.contains("src/lib.rs"));
}

#[test]
fn turn_metadata_includes_current_local_date_without_working_set() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let config = EngineConfig {
        workspace: tmp.path().to_path_buf(),
        ..Default::default()
    };
    let (mut engine, _handle) = Engine::new(config, &Config::default());
    let user_msg = engine.user_text_message_with_turn_metadata("what is today's date?".to_string());
    engine.session.add_message(user_msg);

    let messages = engine.messages_with_turn_metadata();
    let first_block = messages
        .last()
        .and_then(|message| message.content.first())
        .expect("turn metadata block");
    let ContentBlock::Text { text, .. } = first_block else {
        panic!("expected text metadata block");
    };

    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    assert!(text.starts_with("<turn_meta>\n"));
    assert!(text.contains(&format!("Current local date: {today}")));
}

#[test]
fn turn_metadata_includes_auto_model_route() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let config = EngineConfig {
        workspace: tmp.path().to_path_buf(),
        ..Default::default()
    };
    let (engine, _handle) = Engine::new(config, &Config::default());

    let user_msg = engine.user_text_message_with_turn_metadata_for_route(
        "debug this regression".to_string(),
        "deepseek-v4-pro",
        true,
        Some("max"),
        true,
    );
    let first_block = user_msg.content.first().expect("turn metadata block");
    let ContentBlock::Text { text, .. } = first_block else {
        panic!("expected text metadata block");
    };

    assert!(text.contains("Auto model route: deepseek-v4-pro"));
    assert!(text.contains("Auto reasoning effort: max"));
    assert!(!text.contains("debug this regression"));
}

#[test]
fn user_text_message_keeps_current_turn_input_after_turn_metadata() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let config = EngineConfig {
        workspace: tmp.path().to_path_buf(),
        ..Default::default()
    };
    let (engine, _handle) = Engine::new(config, &Config::default());

    let user_msg =
        engine.user_text_message_with_turn_metadata("explain the cache metrics".to_string());

    let last_text = user_msg
        .content
        .iter()
        .rev()
        .find_map(|block| {
            if let ContentBlock::Text { text, .. } = block {
                Some(text.as_str())
            } else {
                None
            }
        })
        .expect("user text block");
    assert_eq!(last_text, "explain the cache metrics");
}

#[test]
fn messages_with_turn_metadata_preserves_stored_messages_for_prefix_cache() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    fs::create_dir_all(tmp.path().join("src")).expect("mkdir");
    fs::write(tmp.path().join("src/lib.rs"), "pub fn sample() {}").expect("write");

    let config = EngineConfig {
        workspace: tmp.path().to_path_buf(),
        ..Default::default()
    };
    let (mut engine, _handle) = Engine::new(config, &Config::default());
    engine
        .session
        .working_set
        .lock()
        .expect("working_set poisoned")
        .observe_user_message("inspect src/lib.rs", tmp.path());

    let first_user = engine.user_text_message_with_turn_metadata("inspect src/lib.rs".to_string());
    engine.session.add_message(first_user.clone());
    let first_request = engine.messages_with_turn_metadata();
    assert_eq!(first_request, engine.session.messages.to_vec());

    engine.session.add_message(Message {
        role: "assistant".to_string(),
        content: vec![ContentBlock::Text {
            text: "I inspected it.".to_string(),
            cache_control: None,
        }],
    });
    engine
        .session
        .working_set
        .lock()
        .expect("working_set poisoned")
        .observe_user_message("now summarize it", tmp.path());
    let second_user = engine.user_text_message_with_turn_metadata("now summarize it".to_string());
    engine.session.add_message(second_user);

    let second_request = engine.messages_with_turn_metadata();
    assert_eq!(second_request, engine.session.messages.to_vec());
    assert_eq!(second_request.first(), Some(&first_user));
}

/// v0.8.11 regression: tool-result messages serialize to role="tool" on
/// the wire but are stored as role="user" internally. `<turn_meta>` must
/// be stored only on actual user-text messages, not retroactively added
/// to tool-result messages at request time.
#[test]
fn turn_metadata_skips_tool_result_messages() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    fs::create_dir_all(tmp.path().join("src")).expect("mkdir");
    fs::write(tmp.path().join("src/lib.rs"), "pub fn sample() {}").expect("write");

    let config = EngineConfig {
        workspace: tmp.path().to_path_buf(),
        ..Default::default()
    };
    let (mut engine, _handle) = Engine::new(config, &Config::default());
    engine
        .session
        .working_set
        .lock()
        .expect("working_set poisoned")
        .observe_user_message("inspect src/lib.rs", tmp.path());

    // Real user message — should be eligible for injection.
    let user_msg = engine.user_text_message_with_turn_metadata("inspect src/lib.rs".to_string());
    engine.session.add_message(user_msg);
    // Assistant tool-call.
    engine.session.add_message(Message {
        role: "assistant".to_string(),
        content: vec![ContentBlock::ToolUse {
            id: "call_42".to_string(),
            name: "read_file".to_string(),
            input: serde_json::json!({"path": "src/lib.rs"}),
            caller: None,
        }],
    });
    // Tool result, stored as role="user" internally.
    engine.session.add_message(Message {
        role: "user".to_string(),
        content: vec![ContentBlock::ToolResult {
            tool_use_id: "call_42".to_string(),
            content: "pub fn sample() {}".to_string(),
            is_error: None,
            content_blocks: None,
        }],
    });

    let messages = engine.messages_with_turn_metadata();

    // The trailing message is the tool result and MUST be untouched —
    // no Text block sneaking in front of the ToolResult block.
    let trailing = messages.last().expect("trailing message");
    assert_eq!(trailing.role, "user");
    assert_eq!(trailing.content.len(), 1);
    assert!(matches!(
        trailing.content.first(),
        Some(ContentBlock::ToolResult { .. })
    ));

    // The earlier real user message already carries the turn_meta prefix.
    let real_user = messages.first().expect("first user message");
    assert_eq!(real_user.role, "user");
    let ContentBlock::Text { text, .. } = real_user.content.first().expect("user text content")
    else {
        panic!("expected Text block on real user message");
    };
    assert!(text.starts_with("<turn_meta>\n"));
    assert!(text.contains("src/lib.rs"));
}

/// When the turn is mid-execution and the trailing user message is a
/// tool result, no turn_meta is injected at request time. The working_set
/// surfaces again on the next stored user-text message.
#[test]
fn turn_metadata_skips_when_only_tool_results_trail() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    fs::create_dir_all(tmp.path().join("src")).expect("mkdir");
    fs::write(tmp.path().join("src/lib.rs"), "pub fn sample() {}").expect("write");

    let config = EngineConfig {
        workspace: tmp.path().to_path_buf(),
        ..Default::default()
    };
    let (mut engine, _handle) = Engine::new(config, &Config::default());
    engine
        .session
        .working_set
        .lock()
        .expect("working_set poisoned")
        .observe_user_message("inspect src/lib.rs", tmp.path());

    // Only a tool-result message in history — simulates the corner case
    // where the prior real user message has already been compacted away
    // but a tool-result is still pending. We must not retroactively
    // inject.
    engine.session.add_message(Message {
        role: "user".to_string(),
        content: vec![ContentBlock::ToolResult {
            tool_use_id: "call_42".to_string(),
            content: "pub fn sample() {}".to_string(),
            is_error: None,
            content_blocks: None,
        }],
    });

    let messages = engine.messages_with_turn_metadata();

    // Returned unchanged: the single tool-result message, no Text
    // prefix, content length == 1.
    let only = messages.last().expect("trailing message");
    assert_eq!(only.content.len(), 1);
    assert!(matches!(
        only.content.first(),
        Some(ContentBlock::ToolResult { .. })
    ));
}

#[test]
fn refresh_system_prompt_is_noop_when_unchanged() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let config = EngineConfig {
        workspace: tmp.path().to_path_buf(),
        ..Default::default()
    };
    let (mut engine, _handle) = Engine::new(config, &Config::default());

    engine.refresh_system_prompt(AppMode::Agent);
    let first_hash = engine.session.last_system_prompt_hash;
    let first_prompt = engine.session.system_prompt.clone();
    engine.refresh_system_prompt(AppMode::Agent);

    assert_eq!(engine.session.last_system_prompt_hash, first_hash);
    assert_eq!(engine.session.system_prompt, first_prompt);
}

#[test]
fn engine_prompt_respects_hidden_thinking_config() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let config = EngineConfig {
        workspace: tmp.path().to_path_buf(),
        locale_tag: "zh-Hans".to_string(),
        show_thinking: false,
        ..Default::default()
    };
    let (engine, _handle) = Engine::new(config, &Config::default());
    let prompt = match engine.session.system_prompt.as_ref() {
        Some(SystemPrompt::Text(text)) => text,
        Some(SystemPrompt::Blocks(_)) => panic!("expected text system prompt"),
        None => panic!("expected system prompt"),
    };

    assert!(prompt.contains("## Hidden Thinking Language"));
    assert!(prompt.contains("reasoning_content"));
    assert!(prompt.contains("English"));
    assert!(!prompt.contains("## 语言再次提醒"));
}

fn sync_runtime_system_prompt_override(engine: &mut Engine, system_prompt: SystemPrompt) {
    engine.session.compaction_summary_prompt =
        extract_compaction_summary_prompt(Some(system_prompt.clone()));
    engine.session.system_prompt = Some(system_prompt);
    engine.session.system_prompt_override = true;
}

#[test]
fn text_system_prompt_override_via_runtime_sync_survives_refresh() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let config = EngineConfig {
        workspace: tmp.path().to_path_buf(),
        ..Default::default()
    };
    let (mut engine, _handle) = Engine::new(config, &Config::default());
    let prompt = SystemPrompt::Text("TANGERINE-7".to_string());
    let expected = Some(prompt.clone());

    sync_runtime_system_prompt_override(&mut engine, prompt);
    engine.refresh_system_prompt(AppMode::Agent);

    assert_eq!(engine.session.system_prompt, expected);
}

#[test]
fn blocks_system_prompt_override_via_runtime_sync_survives_mode_change_refresh() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let config = EngineConfig {
        workspace: tmp.path().to_path_buf(),
        ..Default::default()
    };
    let (mut engine, _handle) = Engine::new(config, &Config::default());
    let prompt = SystemPrompt::Blocks(vec![SystemBlock {
        block_type: "text".to_string(),
        text: "TANGERINE-7".to_string(),
        cache_control: None,
    }]);
    let expected = Some(prompt.clone());

    sync_runtime_system_prompt_override(&mut engine, prompt);
    engine.refresh_system_prompt(AppMode::Plan);

    assert_eq!(engine.session.system_prompt, expected);
}

#[test]
fn compaction_summary_stays_in_stable_system_prompt() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    fs::create_dir_all(tmp.path().join("src")).expect("mkdir");
    fs::write(tmp.path().join("src/main.rs"), "fn main() {}").expect("write");

    let config = EngineConfig {
        workspace: tmp.path().to_path_buf(),
        ..Default::default()
    };
    let (mut engine, _handle) = Engine::new(config, &Config::default());
    engine
        .session
        .working_set
        .lock()
        .expect("working_set poisoned")
        .observe_user_message("continue in src/main.rs", tmp.path());
    engine.refresh_system_prompt(AppMode::Agent);
    engine.merge_compaction_summary(
        Some(SystemPrompt::Blocks(vec![SystemBlock {
            block_type: "text".to_string(),
            text: format!("{COMPACTION_SUMMARY_MARKER}\nsummary"),
            cache_control: None,
        }])),
        false,
    );

    let prompt = match &engine.session.system_prompt {
        Some(SystemPrompt::Text(text)) => text.clone(),
        Some(SystemPrompt::Blocks(blocks)) => blocks
            .iter()
            .map(|block| block.text.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        None => panic!("expected system prompt"),
    };

    assert!(prompt.contains(COMPACTION_SUMMARY_MARKER));
    assert!(!prompt.contains(WORKING_SET_SUMMARY_MARKER));
}

/// The SlopLedger completion gate survives a compaction summary: merging
/// the summary turns the `Text` prompt into `Blocks`, and a gate appended
/// after the merge was dropped from the first compaction on.
#[test]
fn slop_gate_survives_a_compaction_summary() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    use codesmith_agent_runtime::slop_ledger::{
        SlopBucket, SlopConfidence, SlopEntry, SlopLedger, SlopSeverity,
    };
    let mut ledger = SlopLedger::load().expect("ledger at the default path");
    ledger.append(vec![SlopEntry::new(
        SlopBucket::StaleDocs,
        SlopSeverity::Low,
        SlopConfidence::Certain,
        "stale pair".to_string(),
        "docs/CLI.md drifted from its cn twin".to_string(),
    )]);
    ledger.save().expect("save ledger");

    let config = EngineConfig {
        workspace: tmp.path().to_path_buf(),
        ..Default::default()
    };
    let (mut engine, _handle) = Engine::new(config, &Config::default());
    // A summary left by an earlier compaction.
    engine.session.compaction_summary_prompt = Some(SystemPrompt::Blocks(vec![SystemBlock {
        block_type: "text".to_string(),
        text: format!("{COMPACTION_SUMMARY_MARKER}\nsummary"),
        cache_control: None,
    }]));
    engine.session.last_system_prompt_hash = None;
    engine.refresh_system_prompt(AppMode::Agent);

    let prompt = match &engine.session.system_prompt {
        Some(SystemPrompt::Text(text)) => text.clone(),
        Some(SystemPrompt::Blocks(blocks)) => blocks
            .iter()
            .map(|block| block.text.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        None => panic!("expected system prompt"),
    };
    assert!(prompt.contains(COMPACTION_SUMMARY_MARKER));
    assert!(
        prompt.contains("stale pair"),
        "the gate is still in the prompt after a compaction"
    );
}

/// A folded summary REPLACES the carrier: after two folded merges the
/// carrier holds exactly one block (the newest) and the system prompt no
/// longer carries the older text — repeated compactions cannot grow the
/// pinned prefix without bound.
#[test]
fn folded_compaction_summary_replaces_instead_of_appending() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    fs::create_dir_all(tmp.path().join("src")).expect("mkdir");
    fs::write(tmp.path().join("src/main.rs"), "fn main() {}").expect("write");

    let config = EngineConfig {
        workspace: tmp.path().to_path_buf(),
        ..Default::default()
    };
    let (mut engine, _handle) = Engine::new(config, &Config::default());
    engine.refresh_system_prompt(AppMode::Agent);

    let summary = |marker: &str| {
        Some(SystemPrompt::Blocks(vec![SystemBlock {
            block_type: "text".to_string(),
            text: format!("{COMPACTION_SUMMARY_MARKER}\n{marker}"),
            cache_control: None,
        }]))
    };
    engine.merge_compaction_summary(summary("first-generation"), true);
    engine.merge_compaction_summary(summary("second-generation"), true);

    let carrier = engine
        .session
        .compaction_summary_prompt
        .as_ref()
        .expect("carrier present");
    let SystemPrompt::Blocks(blocks) = carrier else {
        panic!("carrier is block-shaped");
    };
    assert_eq!(blocks.len(), 1, "the carrier stays ONE block: {blocks:?}");
    assert!(blocks[0].text.contains("second-generation"));

    let prompt_text = match &engine.session.system_prompt {
        Some(SystemPrompt::Text(text)) => text.clone(),
        Some(SystemPrompt::Blocks(blocks)) => blocks
            .iter()
            .map(|block| block.text.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        None => panic!("expected system prompt"),
    };
    assert!(prompt_text.contains("second-generation"));
    assert!(
        !prompt_text.contains("first-generation"),
        "the folded-over generation must leave the prefix: {prompt_text}"
    );
}

#[tokio::test]
async fn pre_request_refresh_skips_compaction_below_normal_threshold() {
    let _env = HermeticEnv::new();
    let capacity = CapacityControllerConfig {
        enabled: true,
        low_risk_max: 0.0,
        medium_risk_max: 1.0,
        min_turns_before_guardrail: 0,
        ..Default::default()
    };

    let mut engine = build_engine_with_capacity(capacity.clone());
    engine.config.capacity = capacity.clone();
    engine.capacity_controller = Arc::new(StdMutex::new(CapacityController::new(capacity)));
    engine.turn_counter = 5;
    engine
        .capacity_controller
        .lock()
        .expect("capacity_controller poisoned")
        .mark_turn_start(engine.turn_counter);
    engine.session.model = "deepseek-v4-pro".to_string();
    engine.config.model = "deepseek-v4-pro".to_string();

    for i in 0..20 {
        engine.session.messages.push(Message {
            role: "user".to_string(),
            content: vec![ContentBlock::Text {
                text: format!("small message {i}"),
                cache_control: None,
            }],
        });
    }

    let before = engine.estimated_input_tokens();
    let before_len = engine.session.messages.len();
    let turn = TurnContext::new(10);
    let applied = engine
        .run_capacity_pre_request_checkpoint(&turn, None, AppMode::Agent)
        .await;
    let after = engine.estimated_input_tokens();

    assert!(!applied);
    assert_eq!(after, before);
    assert_eq!(engine.session.messages.len(), before_len);
}

#[tokio::test]
async fn pre_request_refresh_invoked_when_medium_risk() {
    let _env = HermeticEnv::new();
    let capacity = CapacityControllerConfig {
        enabled: true,
        low_risk_max: 0.0,
        medium_risk_max: 1.0,
        min_turns_before_guardrail: 0,
        ..Default::default()
    };

    let mut engine = build_engine_with_capacity(capacity.clone());
    engine.config.capacity = capacity.clone();
    engine.capacity_controller = Arc::new(StdMutex::new(CapacityController::new(capacity)));
    engine.turn_counter = 5;
    engine
        .capacity_controller
        .lock()
        .expect("capacity_controller poisoned")
        .mark_turn_start(engine.turn_counter);

    // Pin the model to an explicit 128k-context variant so the pressure ratio stays
    // stable regardless of changes to the workspace-wide default model.
    engine.session.model = "deepseek-v3.2-128k".to_string();
    engine.config.model = "deepseek-v3.2-128k".to_string();

    let long = "x".repeat(5_000);
    for _ in 0..900 {
        engine.session.messages.push(Message {
            role: "user".to_string(),
            content: vec![ContentBlock::Text {
                text: long.clone(),
                cache_control: None,
            }],
        });
    }

    let before = engine.estimated_input_tokens();
    let turn = TurnContext::new(10);
    let applied = engine
        .run_capacity_pre_request_checkpoint(&turn, None, AppMode::Agent)
        .await;
    let after = engine.estimated_input_tokens();

    assert!(applied);
    assert!(after < before);
}

#[tokio::test]
async fn post_tool_replay_invoked_when_high_non_severe_risk() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    fs::write(tmp.path().join("sample.txt"), "hello replay").expect("write");

    let capacity = CapacityControllerConfig {
        enabled: true,
        low_risk_max: 0.0,
        medium_risk_max: 0.0,
        severe_min_slack: -10.0,
        severe_violation_ratio: 2.0,
        min_turns_before_guardrail: 0,
        ..Default::default()
    };

    let mut engine = build_engine_with_capacity(capacity.clone());
    engine.session.workspace = tmp.path().to_path_buf();
    engine.config.workspace = tmp.path().to_path_buf();
    engine.config.capacity = capacity.clone();
    engine.capacity_controller = Arc::new(StdMutex::new(CapacityController::new(capacity)));
    engine.turn_counter = 4;
    engine
        .capacity_controller
        .lock()
        .expect("capacity_controller poisoned")
        .mark_turn_start(engine.turn_counter);

    let mut turn = TurnContext::new(10);
    let mut tool_call = TurnToolCall::new(
        "tool_read_1".to_string(),
        "read_file".to_string(),
        json!({ "path": "sample.txt" }),
    );
    tool_call.set_result(
        "hello replay".to_string(),
        std::time::Duration::from_millis(1),
    );
    turn.record_tool_call(tool_call);

    let registry = ToolRegistryBuilder::new()
        .with_read_only_file_tools()
        .build(engine.build_tool_context(AppMode::Agent, false));

    let restarted = engine
        .run_capacity_post_tool_checkpoint(
            &turn,
            AppMode::Agent,
            Some(&registry),
            Arc::new(RwLock::new(())),
            None,
            0,
            0,
        )
        .await;

    // The replay intervention applied — the checkpoint now propagates the
    // replay result (previously a hardwired `false` masked it).
    assert!(restarted);
    let has_verification_note = engine.session.messages.iter().any(|msg| {
        msg.content.iter().any(|block| match block {
            ContentBlock::ToolResult { content, .. } => content.contains("[verification replay]"),
            _ => false,
        })
    });
    assert!(has_verification_note);
}

#[tokio::test]
async fn error_escalation_triggers_replan_when_severe_or_repeated_failures() {
    let _env = HermeticEnv::new();
    let _env_lock = CAPACITY_MEMORY_ENV_LOCK.lock().await;
    let tmp = tempdir().expect("tempdir");
    let _env = ScopedCapacityMemoryDir::set(tmp.path());

    let capacity = CapacityControllerConfig {
        enabled: true,
        low_risk_max: 0.0,
        medium_risk_max: 0.0,
        min_turns_before_guardrail: 0,
        ..Default::default()
    };

    let mut engine = build_engine_with_capacity(capacity.clone());
    engine.config.capacity = capacity.clone();
    engine.capacity_controller = Arc::new(StdMutex::new(CapacityController::new(capacity)));
    engine.turn_counter = 6;
    engine
        .capacity_controller
        .lock()
        .expect("capacity_controller poisoned")
        .mark_turn_start(engine.turn_counter);

    for i in 0..10 {
        engine.session.messages.push(Message {
            role: if i % 2 == 0 { "user" } else { "assistant" }.to_string(),
            content: vec![ContentBlock::Text {
                text: format!("noise message {i}"),
                cache_control: None,
            }],
        });
    }
    engine.session.messages.push(Message {
        role: "user".to_string(),
        content: vec![ContentBlock::Text {
            text: "Please finish task".to_string(),
            cache_control: None,
        }],
    });

    let before_len = engine.session.messages.len();
    let turn = TurnContext::new(10);
    let decision = decide_error_escalation(&engine, 2, 2, &[])
        .expect("repeated failures escalate to a replan");
    assert_eq!(decision.action, GuardrailAction::VerifyAndReplan);
    assert!(
        decision
            .reason
            .starts_with("error_escalation: step_errors=2, consecutive_steps=2"),
        "the host records the probe's reason, got: {}",
        decision.reason
    );

    // The controller's latest snapshot is what the host's post-`run` arm
    // hands the apply call.
    let snapshot = engine
        .capacity_controller
        .lock()
        .expect("capacity_controller poisoned")
        .last_snapshot()
        .cloned();
    // The transcript reset. The executor applies it mid-loop from
    // `kept_verify_and_replan_messages`; `skip_transcript = false` is the
    // engine-side form of that same reset.
    let restarted = engine
        .apply_verify_and_replan(
            &turn,
            AppMode::Agent,
            snapshot.as_ref(),
            &decision.reason,
            false,
            None,
        )
        .await;

    assert!(restarted);
    assert!(engine.session.messages.len() < before_len);
    assert!(engine.session.messages.len() <= 2);

    // The host's post-`run` state work for that decision: it persists the
    // canonical record and leaves the reset transcript alone.
    let after_reset = engine.session.messages.to_vec();
    let applied = engine
        .apply_verify_and_replan(
            &turn,
            AppMode::Agent,
            snapshot.as_ref(),
            &decision.reason,
            true,
            None,
        )
        .await;

    assert!(applied);
    assert_eq!(engine.session.messages.to_vec(), after_reset);
    let records = load_last_k_capacity_records(&engine.session.id, 1).expect("load memory");
    assert!(!records.is_empty());
    assert!(!records[0].canonical_state.goal.is_empty());
}

/// v0.8.11: `CapacityControllerConfig::default()` ships with
/// `enabled = false`. The capacity controller's destructive
/// interventions (TargetedContextRefresh silently runs compaction;
/// VerifyAndReplan clears the session message log) silently rewrote
/// or nuked the user's transcript ("resetting plan" footer +
/// black-screen symptom). v0.8.11 commits to "trust the model with
/// the full 1M-token context, only compact on explicit user
/// /compact" — auto-managing the prefix contradicts that posture.
/// Power users can still opt in via `capacity.enabled = true`.
#[tokio::test]
async fn capacity_disabled_by_default_keeps_messages_intact() {
    let _env = HermeticEnv::new();
    let _env_lock = CAPACITY_MEMORY_ENV_LOCK.lock().await;
    let tmp = tempdir().expect("tempdir");
    let _env = ScopedCapacityMemoryDir::set(tmp.path());

    // Default config — what real users get.
    let mut engine = build_engine_with_capacity(CapacityControllerConfig::default());
    assert!(
        !engine.config.capacity.enabled,
        "capacity controller must be off by default in v0.8.11+"
    );
    engine.turn_counter = 6;
    engine
        .capacity_controller
        .lock()
        .expect("capacity_controller poisoned")
        .mark_turn_start(engine.turn_counter);

    for i in 0..10 {
        engine.session.messages.push(Message {
            role: if i % 2 == 0 { "user" } else { "assistant" }.to_string(),
            content: vec![ContentBlock::Text {
                text: format!("noise message {i}"),
                cache_control: None,
            }],
        });
    }
    engine.session.messages.push(Message {
        role: "user".to_string(),
        content: vec![ContentBlock::Text {
            text: "Please finish task".to_string(),
            cache_control: None,
        }],
    });

    let before_len = engine.session.messages.len();
    let decision = decide_error_escalation(&engine, 2, 2, &[]);

    // Capacity is disabled → the controller observes nothing → no replan
    // decision, so no message clear.
    assert!(decision.is_none());
    assert_eq!(engine.session.messages.len(), before_len);
}

/// §E slice 3a: `apply_verify_and_replan(skip_transcript = true)` runs only the
/// state work (canonical persist, system-prompt fold, emit, mark) and does
/// NOT re-wipe the transcript. The executor already reset the transcript
/// mid-loop via `ChatHistory` (`reset_history_to_latest_user_and_verified`);
/// re-running the `clear`+`push(latest_user)`+`push(latest_verified)` post-`run`
/// would discard the model's post-reset replanning work. This proves the
/// post-`run` path preserves the grown transcript.
#[tokio::test]
async fn apply_verify_and_replan_skip_transcript_preserves_messages() {
    let _env = HermeticEnv::new();
    let _env_lock = CAPACITY_MEMORY_ENV_LOCK.lock().await;
    let tmp = tempdir().expect("tempdir");
    let _env = ScopedCapacityMemoryDir::set(tmp.path());

    let capacity = CapacityControllerConfig {
        enabled: true,
        low_risk_max: 0.0,
        medium_risk_max: 0.0,
        min_turns_before_guardrail: 0,
        ..Default::default()
    };

    let mut engine = build_engine_with_capacity(capacity.clone());
    engine.config.capacity = capacity.clone();
    engine.capacity_controller = Arc::new(StdMutex::new(CapacityController::new(capacity)));
    engine.turn_counter = 6;
    engine
        .capacity_controller
        .lock()
        .expect("capacity_controller poisoned")
        .mark_turn_start(engine.turn_counter);

    // A grown transcript representing the model's post-reset replanning work:
    // the mid-loop reset left `{latest_user, latest_verified}`, then the model
    // added an assistant turn + a tool result on top.
    engine.session.messages.push(Message {
        role: "user".to_string(),
        content: vec![ContentBlock::Text {
            text: "redo the task".to_string(),
            cache_control: None,
        }],
    });
    engine.session.messages.push(Message {
        role: "assistant".to_string(),
        content: vec![ContentBlock::Text {
            text: "here is my replan".to_string(),
            cache_control: None,
        }],
    });
    engine.session.messages.push(Message {
        role: "user".to_string(),
        content: vec![ContentBlock::ToolResult {
            tool_use_id: "post_reset_tool".to_string(),
            content: "post-reset tool output".to_string(),
            is_error: None,
            content_blocks: None,
        }],
    });

    let before_messages = engine.session.messages.to_vec();
    let before_len = before_messages.len();
    let turn = TurnContext::new(10);

    let applied = engine
        .apply_verify_and_replan(
            &turn,
            AppMode::Agent,
            None,
            "test skip_transcript",
            true,
            None,
        )
        .await;

    // State work ran to completion (canonical persist, system-prompt fold,
    // emit, `mark_intervention_applied`).
    assert!(applied);
    // The transcript is untouched — `skip_transcript = true` skipped the
    // `clear`+`push` reset, so the model's post-reset replanning survives into
    // the next turn (this is the crux of sub-slice 3a: the post-`run` path must
    // not wipe the growth the model produced after the mid-loop reset).
    assert_eq!(engine.session.messages.len(), before_len);
    assert_eq!(engine.session.messages.to_vec(), before_messages);
}

/// A mid-loop reset already replaced the transcript, so the post-`run` event
/// has no "before" level of its own to sample: it reports the count the
/// executor carried from just before the reset. Sampling here — after the
/// reset and the replanning — made the reported reduction always 0.
#[tokio::test]
async fn replan_intervention_reports_the_carried_pre_reset_level() {
    let _env = HermeticEnv::new();
    let _env_lock = CAPACITY_MEMORY_ENV_LOCK.lock().await;
    let tmp = tempdir().expect("tempdir");
    let _env = ScopedCapacityMemoryDir::set(tmp.path());

    let engine_config = EngineConfig {
        capacity: CapacityControllerConfig::default(),
        ..Default::default()
    };
    let (mut engine, handle) = Engine::new(engine_config, &Config::default());
    let turn = TurnContext::new(11);

    engine
        .apply_verify_and_replan(
            &turn,
            AppMode::Agent,
            None,
            "carried before",
            true,
            Some(4321),
        )
        .await;

    let mut rx = handle.rx_event.write().await;
    // Session updates and a status line come first; the intervention follows.
    let mut before_reported = None;
    for _ in 0..8 {
        if let Event::CapacityIntervention {
            before_prompt_tokens,
            ..
        } = rx.recv().await.expect("event")
        {
            before_reported = Some(before_prompt_tokens);
            break;
        }
    }
    assert_eq!(
        before_reported.expect("the intervention event was emitted"),
        4321,
        "the pre-reset level the executor carried"
    );
}

/// §E slice 3b: `apply_verify_with_tool_replay(skip_transcript = true)` runs
/// only the state work (canonical persist, system-prompt fold, emit, mark)
/// using the carried `ReplayOutcome`, and does NOT re-execute the replay
/// candidate or re-push the `[verification replay]` note. The executor already
/// pushed the note mid-loop via `ChatHistory`; re-running the transcript
/// portion would double-inject the note. This proves the post-`run` path
/// preserves the grown transcript + the existing note (mirrors slice 3a's
/// `apply_verify_and_replan_skip_transcript_preserves_messages`).
#[tokio::test]
async fn apply_verify_with_tool_replay_skip_transcript_uses_outcome() {
    let _env = HermeticEnv::new();
    let _env_lock = CAPACITY_MEMORY_ENV_LOCK.lock().await;
    let tmp = tempdir().expect("tempdir");
    let _env = ScopedCapacityMemoryDir::set(tmp.path());

    let capacity = CapacityControllerConfig {
        enabled: true,
        low_risk_max: 0.0,
        medium_risk_max: 0.0,
        min_turns_before_guardrail: 0,
        ..Default::default()
    };

    let mut engine = build_engine_with_capacity(capacity.clone());
    engine.config.capacity = capacity.clone();
    engine.capacity_controller = Arc::new(StdMutex::new(CapacityController::new(capacity)));
    engine.turn_counter = 6;
    engine
        .capacity_controller
        .lock()
        .expect("capacity_controller poisoned")
        .mark_turn_start(engine.turn_counter);

    // A grown transcript representing the post-replay state: the executor's
    // mid-loop replay already pushed the `[verification replay]` note (the
    // existing ToolResult below), then the model added an assistant turn on
    // top. Re-running the transcript portion post-`run` would wipe this growth
    // and double-inject the note.
    engine.session.messages.push(Message {
        role: "user".to_string(),
        content: vec![ContentBlock::ToolResult {
            tool_use_id: "replay_tool".to_string(),
            content: "[verification replay] tool=read_file pass=true details=output_match"
                .to_string(),
            is_error: None,
            content_blocks: None,
        }],
    });
    engine.session.messages.push(Message {
        role: "assistant".to_string(),
        content: vec![ContentBlock::Text {
            text: "replay passed; continuing".to_string(),
            cache_control: None,
        }],
    });

    let before_messages = engine.session.messages.to_vec();
    let before_len = before_messages.len();
    let turn = TurnContext::new(10);

    let outcome = ReplayOutcome {
        tool_id: "replay_tool".to_string(),
        tool_name: "read_file".to_string(),
        pass: true,
        replay_outcome: "pass".to_string(),
        diff_summary: "output_match".to_string(),
        verification_note: "[verification replay] tool=read_file pass=true details=output_match"
            .to_string(),
        before_tokens: before_len * 10,
    };

    let applied = engine
        .apply_verify_with_tool_replay(
            &turn,
            AppMode::Agent,
            None,
            None,
            Arc::new(RwLock::new(())),
            None,
            true,
            Some(outcome),
        )
        .await;

    // State work ran to completion (canonical persist, system-prompt fold,
    // emit, `mark_intervention_applied`).
    assert!(applied);
    // The transcript is untouched — `skip_transcript = true` skipped the
    // candidate select + re-execute + note push, so the existing
    // `[verification replay]` note + the model's post-replay turn survive
    // (this is the crux of sub-slice 3b: the post-`run` path must not
    // double-inject the note the executor already pushed mid-loop).
    assert_eq!(engine.session.messages.len(), before_len);
    assert_eq!(engine.session.messages.to_vec(), before_messages);
    // Exactly one `[verification replay]` note (the seeded one) — no
    // double-push from the `skip_transcript` path.
    let replay_notes = engine
        .session
        .messages
        .iter()
        .filter(|m| {
            m.content.iter().any(|b| {
                matches!(
                    b,
                    ContentBlock::ToolResult { content, .. }
                        if content.contains("[verification replay]")
                )
            })
        })
        .count();
    assert_eq!(replay_notes, 1, "skip_transcript must not re-push the note");
}

/// §E slice 3c: `apply_targeted_context_refresh(skip_transcript = true,
/// Some(outcome))` runs only the state work (canonical persist,
/// system-prompt fold, emit, mark) using the carried `TargetedRefreshOutcome`,
/// and does NOT re-compact / re-reinject. The executor already compacted the
/// transcript mid-loop via `ChatHistory` (`refresh_targeted_context_mid_loop`
/// at seam-1); re-running the transcript portion post-`run` would
/// double-mutate it. This proves the post-`run` path preserves the compacted
/// transcript (mirrors slice 3a's
/// `apply_verify_and_replan_skip_transcript_preserves_messages` + slice 3b's
/// `apply_verify_with_tool_replay_skip_transcript_uses_outcome`).
#[tokio::test]
async fn apply_targeted_context_refresh_skip_transcript_uses_outcome() {
    let _env = HermeticEnv::new();
    let _env_lock = CAPACITY_MEMORY_ENV_LOCK.lock().await;
    let tmp = tempdir().expect("tempdir");
    let _env = ScopedCapacityMemoryDir::set(tmp.path());

    let capacity = CapacityControllerConfig {
        enabled: true,
        low_risk_max: 0.0,
        medium_risk_max: 0.0,
        min_turns_before_guardrail: 0,
        ..Default::default()
    };

    let mut engine = build_engine_with_capacity(capacity.clone());
    engine.config.capacity = capacity.clone();
    engine.capacity_controller = Arc::new(StdMutex::new(CapacityController::new(capacity)));
    engine.turn_counter = 6;
    engine
        .capacity_controller
        .lock()
        .expect("capacity_controller poisoned")
        .mark_turn_start(engine.turn_counter);

    // A grown transcript representing the post-refresh state: the executor's
    // mid-loop compaction already replaced the transcript with the compacted
    // tail + summary, then the model added an assistant turn on top. Re-running
    // the transcript portion post-`run` would re-compact + re-reinject,
    // discarding this growth.
    engine.session.messages.push(Message {
        role: "user".to_string(),
        content: vec![ContentBlock::Text {
            text: "compacted tail".to_string(),
            cache_control: None,
        }],
    });
    engine.session.messages.push(Message {
        role: "assistant".to_string(),
        content: vec![ContentBlock::Text {
            text: "post-compaction assistant turn".to_string(),
            cache_control: None,
        }],
    });

    let before_messages = engine.session.messages.to_vec();
    let before_len = before_messages.len();
    let turn = TurnContext::new(10);

    let outcome = TargetedRefreshOutcome {
        refreshed: true,
        before_tokens: 12_345,
    };

    let applied = engine
        .apply_targeted_context_refresh(&turn, None, AppMode::Agent, None, true, Some(outcome))
        .await;

    // State work ran to completion (canonical persist, system-prompt fold,
    // emit, `mark_intervention_applied`) using the carried outcome.
    assert!(applied);
    // The transcript is untouched — `skip_transcript = true` skipped the
    // should_compact → compact_messages_safe → reinject + local-trim cascade,
    // so the compacted tail + the model's post-refresh turn survive (this is
    // the crux of sub-slice 3c: the post-`run` path must not re-compact the
    // transcript the executor already compacted mid-loop).
    assert_eq!(engine.session.messages.len(), before_len);
    assert_eq!(engine.session.messages.to_vec(), before_messages);
}

#[tokio::test]
async fn controller_disabled_keeps_behavior_unchanged() {
    let _env = HermeticEnv::new();
    let capacity = CapacityControllerConfig {
        enabled: false,
        ..Default::default()
    };

    let mut engine = build_engine_with_capacity(capacity.clone());
    engine.config.capacity = capacity.clone();
    engine.capacity_controller = Arc::new(StdMutex::new(CapacityController::new(capacity)));
    engine.turn_counter = 3;
    engine
        .capacity_controller
        .lock()
        .expect("capacity_controller poisoned")
        .mark_turn_start(engine.turn_counter);

    let long = "y".repeat(5_000);
    for _ in 0..120 {
        engine.session.messages.push(Message {
            role: "user".to_string(),
            content: vec![ContentBlock::Text {
                text: long.clone(),
                cache_control: None,
            }],
        });
    }

    let before = engine.estimated_input_tokens();
    let before_len = engine.session.messages.len();
    let turn = TurnContext::new(10);
    let applied = engine
        .run_capacity_pre_request_checkpoint(&turn, None, AppMode::Agent)
        .await;
    let after = engine.estimated_input_tokens();
    let after_len = engine.session.messages.len();

    assert!(!applied);
    assert_eq!(before, after);
    assert_eq!(before_len, after_len);
}

#[test]
fn caller_policy_defaults_to_direct() {
    let tool = Tool {
        tool_type: None,
        name: "read_file".to_string(),
        description: "Read".to_string(),
        input_schema: json!({"type":"object"}),
        output_schema: None,
        allowed_callers: Some(vec!["direct".to_string()]),
        defer_loading: Some(false),
        input_examples: None,
        strict: None,
        cache_control: None,
    };
    let direct = ToolCaller {
        caller_type: "direct".to_string(),
        tool_id: None,
    };
    let code = ToolCaller {
        caller_type: "code_execution_20250825".to_string(),
        tool_id: Some("srvtoolu_1".to_string()),
    };
    assert!(caller_allowed_for_tool(Some(&direct), Some(&tool)));
    assert!(!caller_allowed_for_tool(Some(&code), Some(&tool)));
    assert!(caller_allowed_for_tool(None, Some(&tool)));
}

#[test]
fn tool_search_activates_discovered_deferred_tools() {
    let mut catalog = vec![
        Tool {
            tool_type: None,
            name: "read_file".to_string(),
            description: "Read files".to_string(),
            input_schema: json!({"type":"object","properties":{"path":{"type":"string"}}}),
            output_schema: None,
            allowed_callers: Some(vec!["direct".to_string()]),
            defer_loading: Some(true),
            input_examples: None,
            strict: None,
            cache_control: None,
        },
        Tool {
            tool_type: None,
            name: "grep_files".to_string(),
            description: "Search files".to_string(),
            input_schema: json!({"type":"object","properties":{"pattern":{"type":"string"}}}),
            output_schema: None,
            allowed_callers: Some(vec!["direct".to_string()]),
            defer_loading: Some(true),
            input_examples: None,
            strict: None,
            cache_control: None,
        },
    ];
    catalog.push(tool_search_control_tool());
    let mut active = initial_active_tools(&catalog);
    let result = execute_tool_search(&json!({"query":"read file"}), &catalog, &mut active)
        .expect("search succeeds");
    assert!(result.success);
    assert!(active.contains("read_file"));
}

fn tool_search_catalog_with_matches(count: usize) -> Vec<Tool> {
    let mut catalog = (0..count)
        .map(|idx| Tool {
            tool_type: None,
            name: format!("matching_tool_{idx:03}"),
            description: "Matching deferred test tool".to_string(),
            input_schema: json!({"type":"object","properties":{"query":{"type":"string"}}}),
            output_schema: None,
            allowed_callers: Some(vec!["direct".to_string()]),
            defer_loading: Some(true),
            input_examples: None,
            strict: None,
            cache_control: None,
        })
        .collect::<Vec<_>>();
    catalog.push(tool_search_control_tool());
    catalog
}

fn tool_search_reference_count(result: &ToolResult) -> usize {
    result
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("tool_references"))
        .and_then(|references| references.as_array())
        .map_or(0, Vec::len)
}

#[test]
fn tool_search_defaults_to_twenty_results() {
    let catalog = tool_search_catalog_with_matches(25);
    let mut active = initial_active_tools(&catalog);
    let result = execute_tool_search(&json!({"query":"matching"}), &catalog, &mut active)
        .expect("search succeeds");
    assert_eq!(tool_search_reference_count(&result), 20);
}

#[test]
fn tool_search_respects_and_caps_max_results() {
    let catalog = tool_search_catalog_with_matches(120);

    let mut active = initial_active_tools(&catalog);
    let limited = execute_tool_search(
        &json!({"query":"matching","max_results":7}),
        &catalog,
        &mut active,
    )
    .expect("search succeeds");
    assert_eq!(tool_search_reference_count(&limited), 7);

    let mut active = initial_active_tools(&catalog);
    let capped = execute_tool_search(
        &json!({"query":"matching","max_results":999}),
        &catalog,
        &mut active,
    )
    .expect("search succeeds");
    assert_eq!(tool_search_reference_count(&capped), 100);
}

#[test]
fn deferred_tool_requests_are_auto_activated() {
    use std::collections::HashSet;

    let catalog = vec![Tool {
        tool_type: None,
        name: "exec_shell".to_string(),
        description: "Run shell commands".to_string(),
        input_schema: json!({"type":"object","properties":{"cmd":{"type":"string"}}}),
        output_schema: None,
        allowed_callers: Some(vec!["direct".to_string()]),
        defer_loading: Some(true),
        input_examples: None,
        strict: None,
        cache_control: None,
    }];

    let mut active = HashSet::new();
    assert!(!active.contains("exec_shell"));
    assert!(maybe_activate_requested_deferred_tool(
        "exec_shell",
        &catalog,
        &mut active
    ));
    assert!(active.contains("exec_shell"));
}

#[test]
fn filter_tool_call_delta_strips_bracket_marker() {
    let mut in_block = false;
    let visible = filter_tool_call_delta(
        "intro [TOOL_CALL]\n{\"tool\":\"x\"}\n[/TOOL_CALL] outro",
        &mut in_block,
    );
    assert!(!in_block);
    assert!(!visible.contains("[TOOL_CALL]"));
    assert!(!visible.contains("[/TOOL_CALL]"));
    assert!(!visible.contains("\"tool\":\"x\""));
    assert!(visible.contains("intro"));
    assert!(visible.contains("outro"));
}

#[test]
fn filter_tool_call_delta_strips_deepseek_xml_marker() {
    let mut in_block = false;
    let visible = filter_tool_call_delta(
        "before <codesmith:tool_call name=\"x\">payload</codesmith:tool_call> after",
        &mut in_block,
    );
    assert!(!in_block);
    for marker in TOOL_CALL_START_MARKERS {
        assert!(
            !visible.contains(marker),
            "visible text leaked start marker `{marker}`: {visible:?}"
        );
    }
    assert!(visible.contains("before"));
    assert!(visible.contains("after"));
}

#[test]
fn filter_tool_call_delta_strips_generic_tool_call_marker() {
    let mut in_block = false;
    let visible = filter_tool_call_delta(
        "lead <tool_call>\n{\"name\":\"do\"}\n</tool_call> tail",
        &mut in_block,
    );
    assert!(!in_block);
    assert!(!visible.contains("<tool_call"));
    assert!(!visible.contains("</tool_call>"));
    assert!(visible.contains("lead"));
    assert!(visible.contains("tail"));
}

#[test]
fn filter_tool_call_delta_strips_invoke_marker() {
    let mut in_block = false;
    let visible = filter_tool_call_delta(
        "alpha <invoke name=\"x\"><parameter name=\"k\">v</parameter></invoke> beta",
        &mut in_block,
    );
    assert!(!in_block);
    assert!(!visible.contains("<invoke "));
    assert!(!visible.contains("</invoke>"));
    assert!(visible.contains("alpha"));
    assert!(visible.contains("beta"));
}

#[test]
fn filter_tool_call_delta_strips_function_calls_marker() {
    let mut in_block = false;
    let visible = filter_tool_call_delta(
        "head <function_calls>\n{\"name\":\"x\"}\n</function_calls> tail",
        &mut in_block,
    );
    assert!(!in_block);
    assert!(!visible.contains("<function_calls>"));
    assert!(!visible.contains("</function_calls>"));
    assert!(visible.contains("head"));
    assert!(visible.contains("tail"));
}

#[test]
fn filter_tool_call_delta_handles_chunk_split_marker() {
    let mut in_block = false;
    // First chunk opens the wrapper but does not close it.
    let visible_a = filter_tool_call_delta("hello <tool_call>partial", &mut in_block);
    assert!(in_block, "filter must remember it is mid-wrapper");
    assert_eq!(visible_a, "hello ");

    // Second chunk continues inside the wrapper, then closes it and adds tail.
    let visible_b = filter_tool_call_delta("payload</tool_call> tail", &mut in_block);
    assert!(!in_block);
    assert_eq!(visible_b, " tail");
}

#[test]
fn filter_tool_call_delta_unmatched_open_suppresses_remainder() {
    let mut in_block = false;
    let visible = filter_tool_call_delta("ok [TOOL_CALL]rest of stream", &mut in_block);
    assert_eq!(visible, "ok ");
    assert!(
        in_block,
        "unmatched open must leave filter in tool-call mode"
    );
}

#[test]
fn filter_tool_call_delta_passes_through_clean_text() {
    let mut in_block = false;
    let input = "no markers here, just prose with code `<not a tag>`.";
    let visible = filter_tool_call_delta(input, &mut in_block);
    assert!(!in_block);
    assert_eq!(visible, input);
}

#[test]
fn contains_fake_tool_wrapper_detects_each_marker() {
    for marker in TOOL_CALL_START_MARKERS {
        let needle = format!("noise {marker} more noise");
        assert!(
            contains_fake_tool_wrapper(&needle),
            "marker `{marker}` should be detected"
        );
    }
}

#[test]
fn contains_fake_tool_wrapper_returns_false_on_clean_text() {
    assert!(!contains_fake_tool_wrapper(
        "plain assistant text without wrappers"
    ));
    assert!(!contains_fake_tool_wrapper(
        "`<tool` lookalike but not a real start marker"
    ));
}

#[test]
fn fake_wrapper_notice_is_compact_and_actionable() {
    // Keep this short so it fits cleanly in a single status line.
    assert!(FAKE_WRAPPER_NOTICE.len() < 120);
    assert!(FAKE_WRAPPER_NOTICE.contains("API tool channel"));
}

// === #103 transparent stream-retry policy =====================================

#[test]
fn stream_retry_zero_content_then_error_is_transparently_retried() {
    // Case 2 from issue #103: stream yielded ZERO content then errored.
    // The decoder hit Err on the very first poll → engine should retry
    // because DeepSeek hasn't billed and the user has seen nothing.
    assert!(
        super::should_transparently_retry_stream(false, 0, false),
        "first attempt with no content must be eligible for transparent retry"
    );
    assert!(
        super::should_transparently_retry_stream(false, 1, false),
        "second attempt (one prior retry) with no content must still be eligible"
    );
}

#[test]
fn stream_retry_after_content_received_surfaces_error() {
    // Case 3 from issue #103: stream yielded content then errored. We must
    // NOT transparently retry — the model has emitted billed output tokens
    // and the UI has streamed deltas; resending would double-bill and the
    // user would see the same prefix twice.
    assert!(
        !super::should_transparently_retry_stream(true, 0, false),
        "any content received → no transparent retry, even with full budget"
    );
    assert!(
        !super::should_transparently_retry_stream(true, 1, false),
        "any content received → no transparent retry on subsequent attempts"
    );
}

#[test]
fn stream_retry_budget_caps_transparent_retries_at_the_constant() {
    // Case 4 from issue #103: after MAX_TRANSPARENT_STREAM_RETRIES attempts
    // we stop trying transparently and let the outer error path surface.
    // (The outer per-turn `stream_retry_attempts` retry is a separate layer
    // and is still in effect at the whole-turn level.)
    assert!(
        super::should_transparently_retry_stream(
            false,
            super::MAX_TRANSPARENT_STREAM_RETRIES - 1,
            false,
        ),
        "one short of the cap should still retry"
    );
    assert!(
        !super::should_transparently_retry_stream(
            false,
            super::MAX_TRANSPARENT_STREAM_RETRIES,
            false,
        ),
        "at the cap, no further transparent retries"
    );
    assert!(
        !super::should_transparently_retry_stream(
            false,
            super::MAX_TRANSPARENT_STREAM_RETRIES + 5,
            false,
        ),
        "well past the cap, definitely no transparent retries"
    );
}

#[test]
fn stream_retry_respects_cancellation() {
    // Cancellation overrides every other condition. If the user pressed
    // Esc / Ctrl-C, do not silently re-issue the request behind their back.
    assert!(
        !super::should_transparently_retry_stream(false, 0, true),
        "cancelled turn must not be transparently retried"
    );
    assert!(
        !super::should_transparently_retry_stream(false, 1, true),
        "cancelled turn must not be transparently retried even with budget"
    );
}

#[test]
fn stream_retry_threshold_relaxed_to_five() {
    // Case 1+4 from issue #103: the consecutive-error threshold for marking
    // the turn failed was relaxed from 3 → 5 in v0.6.7 because the new
    // HTTP/2 keepalive defaults make spurious decode errors rarer.
    // This test pins the constant so a future regression to 3 fails loudly.
    assert_eq!(
        super::MAX_STREAM_ERRORS_BEFORE_FAIL,
        5,
        "the consecutive-stream-error threshold should be 5; \
         lowering it back to 3 will fail mid-turn under transient flakiness"
    );
    // And a regression guard on the transparent-retry cap: unified at 3 with
    // the engine-side retry loop (`stream_with_transparent_retry`) — the old
    // 2 here vs 3 there split was turn-loop-migration drift, not policy. The
    // error-classification gate added in P0-1 keeps non-retryable failures
    // (auth/bad-request/parse) from burning the budget on real outages.
    assert_eq!(
        super::MAX_TRANSPARENT_STREAM_RETRIES,
        3,
        "transparent-retry cap should be 3, unified with the engine-side \
         retry loop; lowering or re-splitting it changes observed retry \
         behavior on both paths"
    );
}

// === Issue #66: error taxonomy wired through engine + audit + capacity ===

/// The escalation fixture of the tests below: capacity on, no minimum turn
/// count, six started turns, and a three-message transcript that a
/// `VerifyAndReplan` resets. The decision is forced High + severe whenever
/// `step_error_count >= 2` or `consecutive_tool_error_steps >= 2`, so a
/// restart is the gate's doing and nothing else's.
fn escalation_engine() -> Engine {
    let capacity = CapacityControllerConfig {
        enabled: true,
        low_risk_max: 0.0,
        medium_risk_max: 0.0,
        min_turns_before_guardrail: 0,
        ..Default::default()
    };
    let mut engine = build_engine_with_capacity(capacity.clone());
    engine.config.capacity = capacity.clone();
    engine.capacity_controller = Arc::new(StdMutex::new(CapacityController::new(capacity)));
    engine.turn_counter = 6;
    engine
        .capacity_controller
        .lock()
        .expect("capacity_controller poisoned")
        .mark_turn_start(engine.turn_counter);
    for (role, text) in [
        ("user", "noise before the task"),
        ("assistant", "noise reply"),
        ("user", "Please finish task"),
    ] {
        engine.session.messages.push(Message {
            role: role.to_string(),
            content: vec![ContentBlock::Text {
                text: text.to_string(),
                cache_control: None,
            }],
        });
    }
    engine
}

/// The production capacity-gate probe over `engine`'s own controller, model,
/// workspace, working set and turn — the inputs `build_host_executor` hands
/// it — so a test drives the error-escalation checkpoint the executor loop
/// calls. `Engine::effective_context_window` is crate-private; the fixtures
/// are built on `Config::default()`, so its provider resolves the window.
fn capacity_gate_probe(engine: &Engine) -> CapacityGateProbe {
    CapacityGateProbe::new(
        Arc::clone(&engine.capacity_controller),
        engine.session.model.clone(),
        codesmith_agent_runtime::config_types::effective_context_window(
            Config::default().api_provider(),
            &engine.session.model,
            engine.config.context_window_override,
        ),
        engine.session.workspace.clone(),
        Arc::clone(&engine.session.working_set),
        engine.config.capacity.profile_window,
        engine.turn_counter,
    )
}

/// `decide_error_escalation` the way the executor loop calls it: over the
/// session's transcript and system prompt, at step 10, with no tool calls
/// this run.
fn decide_error_escalation(
    engine: &Engine,
    step_error_count: usize,
    consecutive_tool_error_steps: u32,
    error_envelopes: &[codesmith_agent_runtime::error_taxonomy::ErrorEnvelope],
) -> Option<CapacityDecision> {
    capacity_gate_probe(engine).decide_error_escalation(
        &engine.session.messages,
        10,
        &[],
        engine.session.system_prompt.as_ref(),
        step_error_count,
        consecutive_tool_error_steps,
        error_envelopes,
    )
}

/// A failed tool reaches the capacity escalation gate as the envelope
/// `From<ToolError>` builds for it (the dispatch path's `into()`). A timeout
/// is a transient, warning-severity envelope there, so the gate skips it —
/// repeated tool timeouts neither restart the turn nor clear the transcript
/// (that step is `error_escalation_skipped_transient_only`, on the executor).
/// No audit record carries `category` / `severity` keys today; the envelope
/// is the typed surface.
#[test]
fn tool_timeout_envelope_is_transient_for_capacity_escalation() {
    use codesmith_agent_runtime::error_taxonomy::{ErrorCategory, ErrorEnvelope, ErrorSeverity};

    let envelope = ErrorEnvelope::from(ToolError::Timeout { seconds: 30 });
    assert_eq!(envelope.category, ErrorCategory::Timeout);
    assert_eq!(envelope.severity, ErrorSeverity::Warning);
}

/// The overflow signal is the envelope CODE: a `context_overflow` error
/// escalates without a second consecutive error step — the same counts stay
/// out of the transcript for a plain `InvalidInput` (next test).
///
/// A live turn cannot produce this code today: only tool-dispatch errors
/// reach the gate, and no `ToolError` variant maps to `context_overflow`. The
/// test pins the gate function's decision branch at the probe.
#[tokio::test]
async fn capacity_escalation_restarts_on_a_context_overflow_code_without_consecutive_failures() {
    use codesmith_agent_runtime::error_taxonomy::ErrorEnvelope;

    let _env = HermeticEnv::new();
    let _env_lock = CAPACITY_MEMORY_ENV_LOCK.lock().await;
    let tmp = tempdir().expect("tempdir");
    let _env = ScopedCapacityMemoryDir::set(tmp.path());

    let mut engine = escalation_engine();
    let envelopes = [ErrorEnvelope::context_overflow(
        "input exceeds the context window",
    )];
    let decision = decide_error_escalation(&engine, 2, 0, &envelopes)
        .expect("a context_overflow code escalates on its own");
    assert_eq!(decision.action, GuardrailAction::VerifyAndReplan);

    // Applying that decision resets the transcript (the engine-side form of
    // the reset the executor applies mid-loop).
    let restarted = engine
        .apply_verify_and_replan(
            &TurnContext::new(10),
            AppMode::Agent,
            None,
            &decision.reason,
            false,
            None,
        )
        .await;

    assert!(restarted);
    assert!(
        engine.session.messages.len() < 3,
        "the transcript was reset"
    );
}

/// The broad `ErrorCategory::InvalidInput` is NOT the overflow signal — bad
/// tool arguments and bad model names are InvalidInput too. With no second
/// consecutive error step the checkpoint leaves the transcript alone.
#[tokio::test]
async fn capacity_escalation_ignores_a_plain_invalid_input_category() {
    use codesmith_agent_runtime::error_taxonomy::{ErrorCategory, ErrorEnvelope, ErrorSeverity};

    let _env = HermeticEnv::new();
    let _env_lock = CAPACITY_MEMORY_ENV_LOCK.lock().await;
    let tmp = tempdir().expect("tempdir");
    let _env = ScopedCapacityMemoryDir::set(tmp.path());

    let engine = escalation_engine();
    let envelopes = [ErrorEnvelope::new(
        ErrorCategory::InvalidInput,
        ErrorSeverity::Error,
        false,
        "tool_invalid_input",
        "unknown field `pattren`",
    )];
    let decision = decide_error_escalation(&engine, 2, 0, &envelopes);

    assert!(
        decision.is_none(),
        "a plain InvalidInput category must not escalate, got {decision:?}"
    );
    assert_eq!(engine.session.messages.len(), 3);
}

/// Network / rate-limit / timeout resolve through the retry loop: a
/// transient-only step never escalates, however many in a row — a
/// `VerifyAndReplan` would clear the transcript over a network blip.
#[tokio::test]
async fn capacity_escalation_skips_transient_only_errors_even_when_repeated() {
    use codesmith_agent_runtime::error_taxonomy::{ErrorCategory, ErrorEnvelope, ErrorSeverity};

    let _env = HermeticEnv::new();
    let _env_lock = CAPACITY_MEMORY_ENV_LOCK.lock().await;
    let tmp = tempdir().expect("tempdir");
    let _env = ScopedCapacityMemoryDir::set(tmp.path());

    let engine = escalation_engine();
    let envelopes = [
        ErrorEnvelope::network("connection reset"),
        ErrorEnvelope::new(
            ErrorCategory::RateLimit,
            ErrorSeverity::Warning,
            true,
            "rate_limited",
            "HTTP 429",
        ),
        ErrorEnvelope::new(
            ErrorCategory::Timeout,
            ErrorSeverity::Warning,
            true,
            "upstream_timeout",
            "the model gateway did not answer in time",
        ),
    ];
    let decision = decide_error_escalation(&engine, 1, 2, &envelopes);

    assert!(
        decision.is_none(),
        "a transient-only step must not escalate, got {decision:?}"
    );
    assert_eq!(engine.session.messages.len(), 3);
}

// ── #136: post-edit LSP diagnostics hook ─────────────────────────────────

#[test]
fn edited_paths_for_edit_file_returns_path() {
    let input = json!({ "path": "src/foo.rs", "search": "x", "replace": "y" });
    let paths = edited_paths_for_tool("edit_file", &input, &EngineHost::default());
    assert_eq!(paths, vec![PathBuf::from("src/foo.rs")]);
}

#[test]
fn edited_paths_for_write_file_returns_path() {
    let input = json!({ "path": "src/bar.rs", "content": "fn main() {}" });
    let paths = edited_paths_for_tool("write_file", &input, &EngineHost::default());
    assert_eq!(paths, vec![PathBuf::from("src/bar.rs")]);
}

#[test]
fn edited_paths_for_apply_patch_with_changes_returns_each_path() {
    let input = json!({
        "changes": [
            { "path": "a.rs", "content": "" },
            { "path": "b.rs", "content": "" }
        ]
    });
    let paths = edited_paths_for_tool("apply_patch", &input, &EngineHost::default());
    assert_eq!(paths, vec![PathBuf::from("a.rs"), PathBuf::from("b.rs")]);
}

#[test]
fn edited_paths_for_apply_patch_with_diff_text_extracts_paths() {
    let input = json!({
        "patch": "--- a/foo.rs\n+++ b/foo.rs\n@@ -1 +1 @@\n-let x: i32 = 0;\n+let x: i32 = \"oops\";\n"
    });
    let paths = edited_paths_for_tool("apply_patch", &input, &EngineHost::default());
    assert_eq!(paths, vec![PathBuf::from("foo.rs")]);
}

#[test]
fn edited_paths_for_apply_patch_with_invalid_diff_returns_empty() {
    let input = json!({
        "patch": "@@ -1 +1 @@\n-old\n+new\n"
    });
    let paths = edited_paths_for_tool("apply_patch", &input, &EngineHost::default());
    assert!(paths.is_empty());
}

#[test]
fn edited_paths_for_unknown_tool_returns_empty() {
    let input = json!({ "path": "irrelevant.rs" });
    let paths = edited_paths_for_tool("read_file", &input, &EngineHost::default());
    assert!(paths.is_empty());
    let paths = edited_paths_for_tool("grep_files", &input, &EngineHost::default());
    assert!(paths.is_empty());
}

#[test]
fn parse_patch_paths_skips_dev_null() {
    let patch = "--- a/keep.rs\n+++ b/keep.rs\n@@ -1 +1 @@\n-old\n+new\n--- a/deleted.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-delete me\n";
    let paths = edited_paths_for_tool(
        "apply_patch",
        &json!({ "patch": patch }),
        &EngineHost::default(),
    );
    assert_eq!(paths, vec![PathBuf::from("keep.rs")]);
}

#[tokio::test]
async fn post_edit_hook_injects_diagnostics_message_before_next_request() {
    let _env = HermeticEnv::new();
    use crate::lsp::{Diagnostic, Language, Severity};
    use std::sync::Arc;

    let tmp = tempdir().expect("tempdir");
    let workspace = tmp.path().to_path_buf();
    let target = workspace.join("src").join("main.rs");
    fs::create_dir_all(workspace.join("src")).unwrap();
    fs::write(&target, "let x: i32 = \"not a number\";").unwrap();

    let lsp_config = crate::lsp::LspConfig::default();
    let engine_config = EngineConfig {
        workspace: workspace.clone(),
        lsp_config: Some(lsp_config),
        ..Default::default()
    };
    let (mut engine, _handle) = Engine::new(engine_config, &Config::default());

    // Install a fake transport that always reports a type error.
    let fake = Arc::new(crate::lsp::tests::FakeTransport::new(vec![Diagnostic {
        line: 1,
        column: 14,
        severity: Severity::Error,
        message: "expected i32, found &str".to_string(),
    }]));
    engine
        .host_concrete()
        .lsp_manager
        .install_test_transport(Language::Rust, fake)
        .await;

    // Simulate the success path of an edit_file tool call.
    let input = json!({ "path": "src/main.rs", "search": "0", "replace": "\"not a number\"" });
    engine.run_post_edit_lsp_hook("edit_file", &input).await;
    assert_eq!(engine.pending_lsp_blocks.len(), 1);

    // Flush prepares the synthetic message.
    let messages_before = engine.session.messages.len();
    engine.flush_pending_lsp_diagnostics().await;
    assert_eq!(engine.session.messages.len(), messages_before + 1);

    let last = engine.session.messages.last().expect("message appended");
    assert_eq!(last.role, "user");
    let meta = match &last.content[0] {
        crate::models::ContentBlock::Text { text, .. } => text.clone(),
        other => panic!("expected text block, got {other:?}"),
    };
    assert!(meta.starts_with("<turn_meta>\n"));
    let diagnostic_text = last
        .content
        .iter()
        .find_map(|block| match block {
            crate::models::ContentBlock::Text { text, .. }
                if text.contains("<diagnostics file=\"") =>
            {
                Some(text)
            }
            _ => None,
        })
        .expect("diagnostics text block");
    assert!(diagnostic_text.contains("ERROR [1:14] expected i32, found &str"));
}

#[tokio::test]
async fn post_edit_hook_is_silent_when_lsp_disabled() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let workspace = tmp.path().to_path_buf();
    let target = workspace.join("src").join("main.rs");
    fs::create_dir_all(workspace.join("src")).unwrap();
    fs::write(&target, "fn main() {}").unwrap();

    let lsp_config = crate::lsp::LspConfig {
        enabled: false,
        ..Default::default()
    };
    let engine_config = EngineConfig {
        workspace: workspace.clone(),
        lsp_config: Some(lsp_config),
        ..Default::default()
    };
    let (mut engine, _handle) = Engine::new(engine_config, &Config::default());

    let input = json!({ "path": "src/main.rs", "search": "x", "replace": "y" });
    engine.run_post_edit_lsp_hook("edit_file", &input).await;
    assert!(engine.pending_lsp_blocks.is_empty());

    let messages_before = engine.session.messages.len();
    engine.flush_pending_lsp_diagnostics().await;
    assert_eq!(engine.session.messages.len(), messages_before);
}

#[tokio::test]
async fn post_edit_hook_skips_unknown_tool_names() {
    let _env = HermeticEnv::new();
    use crate::lsp::{Diagnostic, Language, Severity};
    use std::sync::Arc;

    let tmp = tempdir().expect("tempdir");
    let engine_config = EngineConfig {
        workspace: tmp.path().to_path_buf(),
        lsp_config: Some(crate::lsp::LspConfig::default()),
        ..Default::default()
    };
    let (mut engine, _handle) = Engine::new(engine_config, &Config::default());
    let fake = Arc::new(crate::lsp::tests::FakeTransport::new(vec![Diagnostic {
        line: 1,
        column: 1,
        severity: Severity::Error,
        message: "should not be reported".to_string(),
    }]));
    engine
        .host_concrete()
        .lsp_manager
        .install_test_transport(Language::Rust, fake.clone())
        .await;

    let input = json!({ "path": "src/main.rs" });
    engine.run_post_edit_lsp_hook("read_file", &input).await;
    assert!(engine.pending_lsp_blocks.is_empty());
    assert_eq!(fake.call_count(), 0);
}

// === Engine-level integration tests with injected MockLlmClient ===
//
// These tests exercise the engine's full turn loop by injecting
// MockLlmClient through Engine::new_with_client. The mock replays
// canned streaming responses so the engine processes them as if they
// came from a real LLM provider.

/// Build an EngineConfig suitable for integration tests (no snapshots,
/// no shell, trust mode so tool calls auto-approve).
fn test_engine_config(workspace: &Path) -> EngineConfig {
    EngineConfig {
        workspace: workspace.to_path_buf(),
        allow_shell: false,
        trust_mode: true,
        snapshots_enabled: false,
        ..Default::default()
    }
}

/// Construct an `Op::SendMessage` for a simple agent-mode turn.
fn make_send_op(content: &str) -> Op {
    Op::SendMessage {
        content: content.to_string(),
        image_paths: Vec::new(),
        mode: AppMode::Agent,
        model: "mock-model".to_string(),
        goal_objective: None,
        reasoning_effort: None,
        reasoning_effort_auto: false,
        auto_model: false,
        allow_shell: false,
        trust_mode: true,
        auto_approve: true,
        approval_mode: ApprovalMode::Auto,
        translation_enabled: false,
        show_thinking: true,
        is_simple: false,
        allowed_tools: None,
        blocked_tools: Vec::new(),
    }
}

/// Spawn the engine with an injected MockLlmClient and return
/// (EngineHandle, Arc<MockLlmClient>) for driving and asserting.
fn spawn_engine_with_mock(
    config: EngineConfig,
    mock: MockLlmClient,
) -> (EngineHandle, Arc<MockLlmClient>) {
    let mock_arc = Arc::new(mock);
    let client: LlmClientHandle = mock_arc.clone();
    let (engine, handle) = Engine::new_with_client(config, &Config::default(), client);
    tokio::spawn(async move { engine.run().await });
    (handle, mock_arc)
}

/// Collect events from the engine until TurnComplete is received.
async fn collect_until_turn_complete(handle: &EngineHandle) -> Vec<Event> {
    let mut events = Vec::new();
    let mut rx = handle.rx_event.write().await;
    while let Some(event) = rx.recv().await {
        events.push(event.clone());
        if matches!(event, Event::TurnComplete { .. }) {
            break;
        }
    }
    events
}

/// Round-3 TODO-43 — the model-visible tool catalog includes the
/// cross-session content search tool (`search_sessions`), registered for
/// every mode by the per-turn tool setup (lazy scan over saved session
/// transcripts, workspace-scoped).
#[tokio::test]
async fn model_tool_catalog_includes_session_search() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let mock = MockLlmClient::new(vec![canned::simple_text_turn("ok")]);
    let (handle, _m) = spawn_engine_with_mock(test_engine_config(tmp.path()), mock);
    handle.send(make_send_op("hello")).await.expect("send op");
    let events = collect_until_turn_complete(&handle).await;
    let catalog = events
        .iter()
        .find_map(|event| match event {
            Event::TurnComplete {
                tool_catalog: Some(catalog),
                ..
            } => Some(catalog.clone()),
            _ => None,
        })
        .expect("TurnComplete carries the turn's tool catalog");
    assert!(
        catalog.iter().any(|tool| tool.name == "search_sessions"),
        "the model-visible catalog must include the cross-session content search tool"
    );
}

// === Round 10 TODO-69 — idle wake ==========================================

use codesmith_agent_runtime::subagent::{CompletionKind, SubAgentCompletion};

/// A completion payload shaped exactly like `emit_parent_completion`'s wire
/// format: human summary on line 1, `<codesmith:subagent.done>` sentinel on
/// line 2.
fn parked_completion(agent_id: &str, summary: &str) -> SubAgentCompletion {
    SubAgentCompletion {
        agent_id: agent_id.to_string(),
        kind: CompletionKind::Subagent,
        payload: format!(
            "{summary}\n<codesmith:subagent.done>{{\"agent_id\":\"{agent_id}\"}}</codesmith:subagent.done>"
        ),
        context_patch: None,
    }
}

/// The `synthesized` tag of the (single) `TurnStarted` among `events`.
fn turn_started_tag(events: &[Event]) -> bool {
    let tags: Vec<bool> = events
        .iter()
        .filter_map(|event| match event {
            Event::TurnStarted { synthesized, .. } => Some(*synthesized),
            _ => None,
        })
        .collect();
    assert_eq!(tags.len(), 1, "one TurnStarted per collected turn");
    tags[0]
}

/// Flatten every text block of a request's messages into one string per
/// message, for order assertions over the synthesized turn.
fn user_text_blocks(request: &crate::models::MessageRequest) -> Vec<String> {
    request
        .messages
        .iter()
        .filter_map(|m| {
            let texts: Vec<String> = m
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect();
            (!texts.is_empty()).then(|| texts.join("\n"))
        })
        .collect()
}

/// Idle wake on: a sub-agent completion landing while no turn is running
/// synthesizes the next turn; its pre-request drain delivers both the wake
/// notice and the completion sentinel, in that order, ahead of the request.
#[tokio::test]
async fn idle_wake_synthesizes_turn_when_completion_lands_while_idle() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let mock = MockLlmClient::new(vec![
        canned::simple_text_turn("first turn done"),
        canned::simple_text_turn("coordinated"),
    ]);
    let mut config = test_engine_config(tmp.path());
    config.idle_wake = true;
    let (handle, mock_arc) = spawn_engine_with_mock(config, mock);

    // Turn 1: a normal user turn, driven to completion.
    handle.send(make_send_op("hello")).await.expect("send op");
    let first = collect_until_turn_complete(&handle).await;
    assert_eq!(
        first
            .iter()
            .filter(|e| matches!(e, Event::TurnComplete { .. }))
            .count(),
        1
    );
    // The in-flight flag must already read false once TurnComplete is
    // observed (cleared before the event is sent).
    assert!(!handle.turn_in_flight());
    assert!(
        !turn_started_tag(&first),
        "a host's own turn is not synthesized"
    );

    // A direct child completes while the engine is idle.
    handle
        .tx_subagent_completion
        .send(parked_completion("agent_a", "Built the widget"));

    // The engine synthesizes the next turn with no user input.
    let second = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        collect_until_turn_complete(&handle),
    )
    .await
    .expect("idle wake synthesizes the next turn");
    assert_eq!(
        second
            .iter()
            .filter(|e| matches!(e, Event::TurnComplete { .. }))
            .count(),
        1
    );
    assert!(!handle.turn_in_flight());
    assert!(
        turn_started_tag(&second),
        "the idle-wake turn announces itself as synthesized"
    );

    let requests = mock_arc.captured_requests();
    assert_eq!(requests.len(), 2, "exactly two model requests");
    let texts = user_text_blocks(&requests[1]);
    let wake = texts
        .iter()
        .position(|t| t.contains("kind=\"idle_wake\""))
        .expect("wake notice in the synthesized turn");
    let sentinel = texts
        .iter()
        .position(|t| t.contains("kind=\"subagent_completion\""))
        .expect("drained completion sentinel in the synthesized turn");
    assert!(
        texts[sentinel].contains("<codesmith:subagent.done>"),
        "the sentinel carries the completion payload"
    );
    assert!(
        wake < sentinel,
        "the wake notice precedes the drained completion"
    );
    // The wake notice is a real user-role message (model-visible means
    // logged): it rides the transcript, not a side channel.
    assert_eq!(requests[1].messages[wake].role, "user");
}

/// P1-1 — the latched-wake cell of the {followup, steer, inject} × {idle,
/// running, maintenance} matrix: a followup wake whose permit is stored
/// while the op loop is inside a maintenance (non-turn) op is NOT lost —
/// the loop replays the wake decision at the convergence point after the
/// op finishes. Deterministic by ordering: the completion (and its stored
/// `Notify` permit) lands strictly before the maintenance op is queued, so
/// the loop is guaranteed to execute the op arm with the permit already
/// held; a lossy signal would leave the engine silent after the op.
#[tokio::test]
async fn wake_arriving_during_a_maintenance_op_is_latched_and_replayed() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let mock = MockLlmClient::new(vec![
        canned::simple_text_turn("first turn done"),
        canned::simple_text_turn("coordinated after maintenance"),
    ]);
    let mut config = test_engine_config(tmp.path());
    config.idle_wake = true;
    let (handle, mock_arc) = spawn_engine_with_mock(config, mock);

    // Turn 1: a normal user turn, driven to completion.
    handle.send(make_send_op("hello")).await.expect("send op");
    let first = collect_until_turn_complete(&handle).await;
    assert!(!turn_started_tag(&first));

    // Park the followup completion FIRST — its Notify permit is stored
    // while the engine is (about to be) busy with the maintenance op.
    handle
        .tx_subagent_completion
        .send(parked_completion("agent_a", "Built the widget"));

    // Queue a maintenance (non-turn) op; the loop's biased select executes
    // it with the wake permit already latched.
    handle
        .send(Op::CancelAllBackgroundTasks)
        .await
        .expect("maintenance op");
    // Drain the maintenance op's acknowledgement (a Status event) without
    // consuming the turn we are waiting for: collect until the next
    // TurnStarted of any kind appears, then keep collecting to completion.
    let second = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        collect_until_turn_complete(&handle),
    )
    .await
    .expect("latched wake must replay after the maintenance op");

    // The maintenance window did not swallow the wake: a synthesized turn
    // ran and completed.
    assert!(
        turn_started_tag(&second),
        "the wake replayed after the maintenance op as a synthesized turn"
    );
    assert!(!handle.turn_in_flight());
    // And it delivered the parked completion to the model: its drain put
    // the sentinel into the request.
    let requests = mock_arc.captured_requests();
    assert_eq!(requests.len(), 2, "exactly two model requests");
    let texts = user_text_blocks(&requests[1]);
    assert!(
        texts
            .iter()
            .any(|t| t.contains("kind=\"subagent_completion\"")
                && t.contains("<codesmith:subagent.done>")),
        "the latched completion reached the synthesized turn's request"
    );
}

/// Round 10 TODO-70, end to end: a background shell job finishing while
/// the engine is idle is bridged onto the drain seam and reaches the model
/// through an idle-wake synthesized turn.
#[tokio::test]
async fn background_shell_completion_bridges_to_model_via_idle_wake() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let shell: codesmith_agent_runtime::shell_manager::SharedShellManager =
        std::sync::Arc::new(std::sync::Mutex::new(
            codesmith_agent_runtime::shell_manager::ShellManager::new(tmp.path().to_path_buf()),
        ));
    let mock = MockLlmClient::new(vec![
        canned::simple_text_turn("first turn done"),
        canned::simple_text_turn("coordinated"),
    ]);
    let mock_arc = std::sync::Arc::new(mock);
    let client: LlmClientHandle = mock_arc.clone();
    let mut config = test_engine_config(tmp.path());
    config.idle_wake = true;
    let host = crate::core::engine::EngineHost {
        runtime_services: crate::tools::spec::RuntimeToolServices {
            shell_manager: Some(codesmith_agent_runtime::shell_manager::wrap_shell_manager(
                shell.clone(),
            )),
            ..Default::default()
        },
        ..Default::default()
    };
    // `build_engine` directly (not the `new_with_host` shim): the shim
    // injects no client, and this test needs the mock LLM plus a custom
    // host carrying the shell manager.
    let (engine, handle) =
        crate::core::engine::build_engine(config, &Config::default(), Some(client), host);
    tokio::spawn(async move { engine.run().await });

    // Turn 1 primes the wake's parameter snapshot.
    handle.send(make_send_op("hello")).await.expect("send op");
    let _ = collect_until_turn_complete(&handle).await;

    // Start a background job directly on the shell manager; it finishes on
    // its own while the engine is idle.
    {
        let mut manager = shell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        manager
            .execute("echo bridge-ok", None, 10_000, true)
            .expect("start background job");
    }

    let second = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        collect_until_turn_complete(&handle),
    )
    .await
    .expect("shell completion bridges onto the idle wake");
    assert_eq!(
        second
            .iter()
            .filter(|e| matches!(e, Event::TurnComplete { .. }))
            .count(),
        1
    );

    let requests = mock_arc.captured_requests();
    assert_eq!(requests.len(), 2, "exactly two model requests");
    let texts = user_text_blocks(&requests[1]);
    assert!(
        texts.iter().any(|t| {
            t.contains("kind=\"shell_job_completion\"")
                && t.contains("<codesmith:shell_job.done>")
                && t.contains("bridge-ok")
        }),
        "the synthesized request carries the shell job sentinel and output tail"
    );
}

/// Round 10 TODO-71 — an active goal keeps driving rounds after each clean
/// turn end; the continuation prompt reaches the model as the next round's
/// user message.
#[tokio::test]
async fn goal_round_driver_continues_active_goal() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let mock = MockLlmClient::new(vec![
        canned::simple_text_turn("working on it"),
        canned::simple_text_turn("still going"),
    ]);
    let mut config = test_engine_config(tmp.path());
    config.idle_wake = true;
    config
        .goal_state
        .lock()
        .unwrap()
        .create("ship the release".to_string(), Some(1_000_000));
    let (handle, mock_arc) = spawn_engine_with_mock(config, mock);

    handle.send(make_send_op("start")).await.expect("send op");
    let first = collect_until_turn_complete(&handle).await;
    assert!(!turn_started_tag(&first));

    // The driver queues round 1 without any user input.
    let second = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        collect_until_turn_complete(&handle),
    )
    .await
    .expect("goal round driver synthesizes the next round");
    assert!(
        turn_started_tag(&second),
        "a goal round announces itself as synthesized"
    );

    let requests = mock_arc.captured_requests();
    assert_eq!(requests.len(), 2);
    let texts = user_text_blocks(&requests[1]);
    assert!(
        texts
            .iter()
            .any(|t| t.contains("Continuation pass: 1/") && t.contains("ship the release")),
        "the round message carries the continuation prompt with the objective"
    );
}

/// Round 10 TODO-71 — an exhausted token budget pauses the goal instead of
/// driving, and the goal snapshot reports `paused`.
#[tokio::test]
async fn goal_round_driver_pauses_on_exhausted_budget() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let mock = MockLlmClient::new(vec![
        canned::simple_text_turn("working on it"),
        canned::simple_text_turn("should never run"),
    ]);
    let mut config = test_engine_config(tmp.path());
    config.idle_wake = true;
    // Budget zero: the very first decision pauses.
    config
        .goal_state
        .lock()
        .unwrap()
        .create("ship it".to_string(), Some(0));
    let goal_state = config.goal_state.clone();
    let (handle, mock_arc) = spawn_engine_with_mock(config, mock);

    handle.send(make_send_op("start")).await.expect("send op");
    let mut events = collect_until_turn_complete(&handle).await;
    // The driver runs after `TurnComplete` is sent; its pause status is the
    // next event on the channel.
    if let Ok(Some(extra)) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        let mut rx = handle.rx_event.write().await;
        rx.recv().await
    })
    .await
    {
        events.push(extra);
    }

    // No synthesized round: the mock saw exactly one request.
    assert_eq!(mock_arc.captured_requests().len(), 1);
    // The pause surfaced as a status event and the goal reads paused.
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Status { message } if message.contains("Goal paused"))),
        "the pause is surfaced to the user"
    );
    assert_eq!(goal_state.lock().unwrap().snapshot().status, "paused");
}

/// A synthesized turn takes the session's current model: `/model` between
/// turns moves `session.model`, and the idle-wake turn used to re-send the
/// snapshot's model — running on the old model and reverting the switch.
#[tokio::test]
async fn idle_wake_turn_keeps_the_model_set_between_turns() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let mock = MockLlmClient::new(vec![
        canned::simple_text_turn("first turn done"),
        canned::simple_text_turn("coordinated"),
    ]);
    let mut config = test_engine_config(tmp.path());
    config.idle_wake = true;
    let (handle, mock_arc) = spawn_engine_with_mock(config, mock);

    handle.send(make_send_op("hello")).await.expect("send op");
    let _ = collect_until_turn_complete(&handle).await;

    // `/model other-model`: the engine's session model moves.
    handle
        .send(Op::SetModel {
            model: "other-model".to_string(),
        })
        .await
        .expect("set model");

    handle
        .tx_subagent_completion
        .send(parked_completion("agent_a", "Built the widget"));
    let second = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        collect_until_turn_complete(&handle),
    )
    .await
    .expect("idle wake synthesizes the next turn");

    assert_eq!(
        mock_arc.captured_requests().len(),
        2,
        "exactly two model requests"
    );
    // The session record is what the hosts read (and what a gateway would
    // be asked for): the synthesized turn must not revert the switch.
    let reported = second.iter().find_map(|e| match e {
        Event::SessionUpdated { model, .. } => Some(model.clone()),
        _ => None,
    });
    assert_eq!(
        reported.as_deref(),
        Some("other-model"),
        "the switch is not reverted by the synthesized turn"
    );
}

/// The model-visible tool names of the (single) `TurnComplete` among
/// `events`, sorted so two turns' surfaces compare directly.
fn turn_catalog(events: &[Event]) -> Vec<String> {
    let Event::TurnComplete {
        tool_catalog: Some(catalog),
        ..
    } = events
        .iter()
        .find(|event| matches!(event, Event::TurnComplete { .. }))
        .expect("the turn completes")
    else {
        panic!("TurnComplete carries the turn's tool catalog");
    };
    let mut names: Vec<String> = catalog.iter().map(|tool| tool.name.clone()).collect();
    names.sort();
    names
}

/// The system prompt the turn published in its `SessionUpdated`.
fn turn_system_prompt(events: &[Event]) -> SystemPrompt {
    events
        .iter()
        .find_map(|event| match event {
            Event::SessionUpdated {
                system_prompt: Some(prompt),
                ..
            } => Some(prompt.clone()),
            _ => None,
        })
        .expect("the turn publishes its system prompt")
}

/// The posture of a narrowed Plan turn: no shell, untrusted, approvals on,
/// one read tool.
fn plan_posture() -> codesmith_agent_runtime::ops::TurnPosture {
    codesmith_agent_runtime::ops::TurnPosture {
        mode: AppMode::Plan,
        allow_shell: false,
        trust_mode: false,
        auto_approve: false,
        approval_mode: ApprovalMode::Suggest,
        allowed_tools: Some(vec!["read_file".to_string()]),
        blocked_tools: Vec::new(),
    }
}

/// An `Op::SendMessage` for a simple turn under `posture`.
fn send_op_under(content: &str, posture: codesmith_agent_runtime::ops::TurnPosture) -> Op {
    let mut op = make_send_op(content);
    let Op::SendMessage {
        mode,
        allow_shell,
        trust_mode,
        auto_approve,
        approval_mode,
        allowed_tools,
        blocked_tools,
        ..
    } = &mut op
    else {
        unreachable!("make_send_op builds a SendMessage");
    };
    *mode = posture.mode;
    *allow_shell = posture.allow_shell;
    *trust_mode = posture.trust_mode;
    *auto_approve = posture.auto_approve;
    *approval_mode = posture.approval_mode;
    *allowed_tools = posture.allowed_tools;
    *blocked_tools = posture.blocked_tools;
    op
}

/// A synthesized turn takes the posture the host recorded between turns.
/// `Op::ChangeMode` folds it into the snapshot and into the fields a real
/// turn writes, so an idle-wake turn after a switch to a narrowed Plan
/// posture gets exactly the tool surface and system prompt a real Plan turn
/// gets — not the trusted, auto-approving Agent posture the last real turn
/// ran with.
#[tokio::test]
async fn idle_wake_turn_takes_the_posture_recorded_between_turns() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let mock = MockLlmClient::new(vec![
        canned::simple_text_turn("first turn done"),
        canned::simple_text_turn("coordinated"),
        canned::simple_text_turn("a real plan turn"),
    ]);
    let mut config = test_engine_config(tmp.path());
    config.idle_wake = true;
    let (handle, _mock_arc) = spawn_engine_with_mock(config, mock);

    handle.send(make_send_op("hello")).await.expect("send op");
    let first = collect_until_turn_complete(&handle).await;
    assert!(
        turn_catalog(&first)
            .iter()
            .any(|name| name == "search_sessions"),
        "the first turn ran with the unrestricted Agent surface"
    );

    // `/mode plan` while idle: recorded, no turn running.
    let plan = plan_posture();
    handle
        .send(Op::ChangeMode {
            posture: plan.clone(),
        })
        .await
        .expect("record posture");

    handle
        .tx_subagent_completion
        .send(parked_completion("agent_a", "Surveyed the tree"));
    let second = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        collect_until_turn_complete(&handle),
    )
    .await
    .expect("idle wake synthesizes the next turn");
    assert!(turn_started_tag(&second));

    // What a real turn under the same posture gets.
    handle
        .send(send_op_under("a real plan turn", plan))
        .await
        .expect("send op");
    let third = collect_until_turn_complete(&handle).await;

    assert_eq!(
        turn_catalog(&second),
        turn_catalog(&third),
        "the synthesized turn's tool surface is the one a real turn under the \
         recorded posture gets"
    );
    assert!(
        !turn_catalog(&second)
            .iter()
            .any(|name| name == "search_sessions"),
        "the replaced posture's surface is gone"
    );
    assert_eq!(
        turn_system_prompt(&second),
        turn_system_prompt(&third),
        "the synthesized turn's system prompt is the one a real turn under the \
         recorded posture gets"
    );
    assert_ne!(
        turn_system_prompt(&second),
        turn_system_prompt(&first),
        "the synthesized turn left the last real turn's posture"
    );
}

/// `Op::ChangeMode` starts no turn, and a real turn states its own posture:
/// recorded while idle with nothing parked, the op returns the loop to its
/// idle wait, and the next `Op::SendMessage` runs under the posture it
/// carries — not the recorded one.
#[tokio::test]
async fn change_mode_starts_no_turn_and_a_real_turn_keeps_its_own_posture() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let mock = MockLlmClient::new(vec![
        canned::simple_text_turn("first turn done"),
        canned::simple_text_turn("second turn done"),
    ]);
    let mut config = test_engine_config(tmp.path());
    config.idle_wake = true;
    let (handle, mock_arc) = spawn_engine_with_mock(config, mock);

    handle.send(make_send_op("hello")).await.expect("send op");
    let first = collect_until_turn_complete(&handle).await;

    handle
        .send(Op::ChangeMode {
            posture: plan_posture(),
        })
        .await
        .expect("record posture");

    // Nothing is parked and the op started nothing: no turn, no request.
    let leaked = tokio::time::timeout(
        std::time::Duration::from_millis(750),
        collect_until_turn_complete(&handle),
    )
    .await;
    assert!(leaked.is_err(), "a posture record must not start a turn");
    drop(leaked);
    assert_eq!(mock_arc.captured_requests().len(), 1);

    handle
        .send(make_send_op("a real agent turn"))
        .await
        .expect("send op");
    let second = collect_until_turn_complete(&handle).await;
    assert!(
        !turn_started_tag(&second),
        "the real turn is not synthesized"
    );
    assert_eq!(
        turn_catalog(&second),
        turn_catalog(&first),
        "the real turn runs under the posture its own op states"
    );
}

/// Idle wake off (the default): the same completion stays parked — no
/// synthesized turn — and the NEXT user turn's pre-request drain delivers
/// it. Pins the old behavior for hosts that leave the flag off.
#[tokio::test]
async fn idle_wake_off_parks_completion_until_next_turn() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let mock = MockLlmClient::new(vec![
        canned::simple_text_turn("first"),
        canned::simple_text_turn("second"),
    ]);
    let (handle, mock_arc) = spawn_engine_with_mock(test_engine_config(tmp.path()), mock);

    handle.send(make_send_op("hello")).await.expect("send op");
    let _ = collect_until_turn_complete(&handle).await;

    handle
        .tx_subagent_completion
        .send(parked_completion("agent_b", "Polished the widget"));

    // No synthesized turn while idle.
    let leaked = tokio::time::timeout(
        std::time::Duration::from_millis(750),
        collect_until_turn_complete(&handle),
    )
    .await;
    assert!(leaked.is_err(), "no synthesized turn when idle_wake is off");
    drop(leaked);
    assert_eq!(mock_arc.captured_requests().len(), 1);

    // The parked completion is delivered by the next user turn's drain.
    handle
        .send(make_send_op("what finished?"))
        .await
        .expect("send op");
    let _ = collect_until_turn_complete(&handle).await;
    let requests = mock_arc.captured_requests();
    assert_eq!(requests.len(), 2);
    let texts = user_text_blocks(&requests[1]);
    assert!(
        texts
            .iter()
            .any(|t| t.contains("kind=\"subagent_completion\"")
                && t.contains("<codesmith:subagent.done>")),
        "the parked completion reaches the model on the next real turn"
    );
}

/// How a test host answers one `request_user_input` prompt.
enum TestUserInputAnswer {
    Submit(Vec<codesmith_agent_runtime::user_input::UserInputAnswer>),
    Cancel,
}

/// Drive one turn whose only tool call is `request_user_input`, answering the
/// prompt with `answer`. Returns whether the prompt was surfaced and the
/// model's captured requests (round 2 carries the tool result).
async fn drive_user_input_turn(answer: TestUserInputAnswer) -> (bool, Arc<MockLlmClient>) {
    use codesmith_agent_runtime::user_input::UserInputResponse;

    let tmp = tempdir().expect("tempdir");
    let mock = MockLlmClient::new(vec![
        canned::tool_call_turn(
            "ask_1",
            "request_user_input",
            r#"{"questions":[{"header":"Pick","id":"choice","question":"Which?","options":[{"label":"A","description":"first"},{"label":"B","description":"second"}]}]}"#,
        ),
        canned::simple_text_turn("done"),
    ]);
    let (handle, mock) = spawn_engine_with_mock(test_engine_config(tmp.path()), mock);
    handle.send(make_send_op("ask me")).await.expect("send op");

    let mut saw_prompt = false;
    let mut rx = handle.rx_event.write().await;
    while let Some(event) = rx.recv().await {
        if let Event::UserInputRequired { id, .. } = &event {
            saw_prompt = true;
            match &answer {
                TestUserInputAnswer::Submit(answers) => handle
                    .submit_user_input(
                        id.clone(),
                        UserInputResponse {
                            answers: answers.clone(),
                        },
                    )
                    .await
                    .expect("submit answer"),
                TestUserInputAnswer::Cancel => handle
                    .cancel_user_input(id.clone())
                    .await
                    .expect("cancel prompt"),
            }
        }
        if matches!(event, Event::TurnComplete { .. }) {
            break;
        }
    }
    drop(rx);
    (saw_prompt, mock)
}

/// The tool result the model saw on the follow-up round.
fn user_input_tool_result(mock: &MockLlmClient) -> (String, Option<bool>) {
    let requests = mock.captured_requests();
    assert_eq!(requests.len(), 2, "tool round + follow-up round");
    requests[1]
        .messages
        .iter()
        .flat_map(|message| message.content.iter())
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => Some((content.clone(), *is_error)),
            _ => None,
        })
        .expect("the follow-up request carries the tool result")
}

fn answer(id: &str, label: &str) -> codesmith_agent_runtime::user_input::UserInputAnswer {
    codesmith_agent_runtime::user_input::UserInputAnswer {
        id: id.to_string(),
        label: label.to_string(),
        value: label.to_string(),
    }
}

/// P1 — `request_user_input` is a host question, not a tool body: the engine
/// must emit `Event::UserInputRequired`, take the host's
/// `UserInputDecision::Submitted`, validate it against the request, and feed
/// the answers back to the model as the tool result.
#[tokio::test]
async fn request_user_input_round_trips_through_the_host() {
    let _env = HermeticEnv::new();
    let (saw_prompt, mock) =
        drive_user_input_turn(TestUserInputAnswer::Submit(vec![answer("choice", "B")])).await;

    assert!(
        saw_prompt,
        "the engine must surface the question as Event::UserInputRequired"
    );
    let (tool_result, is_error) = user_input_tool_result(&mock);
    assert_eq!(is_error, Some(false), "a valid answer is not a tool error");
    assert!(
        tool_result.contains("\"choice\"") && tool_result.contains("\"B\""),
        "the model must receive the submitted answer, got: {tool_result}"
    );
    assert!(
        !tool_result.contains("must be handled by the engine"),
        "the tool must not fall through to its placeholder execute body: {tool_result}"
    );
}

/// A host answer that was never offered is rejected by
/// `UserInputResponse::validate_against` and fed back as a tool error the
/// model can react to — the turn itself keeps going.
#[tokio::test]
async fn request_user_input_rejects_an_unoffered_answer() {
    let _env = HermeticEnv::new();
    let (saw_prompt, mock) =
        drive_user_input_turn(TestUserInputAnswer::Submit(vec![answer("choice", "C")])).await;

    assert!(saw_prompt, "the prompt must be surfaced before validation");
    let (tool_result, is_error) = user_input_tool_result(&mock);
    assert_eq!(is_error, Some(true), "an invalid answer is a tool error");
    assert!(
        tool_result.contains("was not offered"),
        "the rejection must name the reason, got: {tool_result}"
    );
}

/// Cancelling the prompt (a REPL user declining, or a headless host with no
/// prompt) ends the question without failing the turn.
#[tokio::test]
async fn request_user_input_cancellation_reaches_the_model() {
    let _env = HermeticEnv::new();
    let (saw_prompt, mock) = drive_user_input_turn(TestUserInputAnswer::Cancel).await;

    assert!(
        saw_prompt,
        "the prompt must be surfaced before cancellation"
    );
    let (tool_result, is_error) = user_input_tool_result(&mock);
    assert_eq!(
        is_error,
        Some(false),
        "cancellation is an answer, not a tool failure"
    );
    assert!(
        tool_result.contains("cancelled"),
        "the model must learn the request was cancelled, got: {tool_result}"
    );
}

/// `[tools] include` (what the preset tiers set) must narrow the *request*
/// the model receives, not only the catalog reported on `TurnComplete`. A
/// turn whose allowlist is `["read_file"]` sends `read_file` plus the
/// infrastructure entries `apply_tool_selection` always keeps — and nothing
/// else.
#[tokio::test]
async fn allowed_tool_list_narrows_the_model_request() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let mock = MockLlmClient::new(vec![canned::simple_text_turn("ok")]);
    let (handle, mock) = spawn_engine_with_mock(test_engine_config(tmp.path()), mock);

    let mut op = make_send_op("inspect one file");
    match &mut op {
        Op::SendMessage { allowed_tools, .. } => {
            *allowed_tools = Some(vec!["read_file".to_string()]);
        }
        other => panic!("expected a SendMessage op, got {other:?}"),
    }
    handle.send(op).await.expect("send op");
    let _ = collect_until_turn_complete(&handle).await;

    let requests = mock.captured_requests();
    assert_eq!(requests.len(), 1, "one model round for a text-only turn");
    let mut names: Vec<String> = requests[0]
        .tools
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    names.sort();
    // `multi_tool_use.parallel` would survive the allowlist by design
    // (`apply_tool_selection` never filters dispatch infrastructure) but is
    // not registered as a tool in this build, so the request is exactly the
    // one allowed name.
    assert_eq!(
        names,
        vec!["read_file".to_string()],
        "the allowlist must narrow the request the model receives"
    );
}

/// Progressive disclosure is off by default: the request carries the declared
/// deferred tools and no discovery control tool.
#[tokio::test]
async fn progressive_disclosure_default_off_sends_the_declared_deferred_tools() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let mock = MockLlmClient::new(vec![canned::simple_text_turn("ok")]);
    let (handle, mock) = spawn_engine_with_mock(test_engine_config(tmp.path()), mock);
    handle.send(make_send_op("hello")).await.expect("send op");
    let _ = collect_until_turn_complete(&handle).await;

    let names: Vec<String> = mock.captured_requests()[0]
        .tools
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    assert!(
        names.iter().any(|name| name == "automation_list"),
        "off means resident, even for a declared-deferred tool"
    );
    assert!(
        !names.iter().any(|name| name == "tool_search"),
        "the control tool must not appear while nothing is withheld"
    );
}

/// With the setting on: declared-deferred tools are withheld, `tool_search` is
/// offered, and a successful search makes the named tool callable from the next
/// step on — the loaded-sentinel in the transcript is what promotes it.
#[tokio::test]
async fn progressive_disclosure_withholds_then_promotes_on_search() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let mut config = test_engine_config(tmp.path());
    config.progressive_disclosure = true;
    let mock = MockLlmClient::new(vec![
        canned::tool_call_turn("t1", "tool_search", r#"{"query":"select:automation_list"}"#),
        canned::simple_text_turn("ok"),
    ]);
    let (handle, mock) = spawn_engine_with_mock(config, mock);
    handle.send(make_send_op("hello")).await.expect("send op");
    let _ = collect_until_turn_complete(&handle).await;

    let requests = mock.captured_requests();
    assert_eq!(requests.len(), 2, "one search step, then a text step");
    let names = |index: usize| -> Vec<String> {
        requests[index]
            .tools
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(|tool| tool.name)
            .collect()
    };

    let first = names(0);
    assert!(
        !first.iter().any(|name| name == "automation_list"),
        "a declared-deferred tool is withheld: {first:?}"
    );
    assert!(
        first.iter().any(|name| name == "tool_search"),
        "the control tool must be offered while something is withheld: {first:?}"
    );

    let second = names(1);
    assert!(
        second.iter().any(|name| name == "automation_list"),
        "the search result's sentinel must promote the tool for the next step: \n{second:?}"
    );
}

/// Round-4 TODO-45 — the model-visible tool catalog includes the type-aware
/// LSP navigation tool (`lsp_navigate`), registered for every mode by the
/// per-turn tool setup (fails closed at runtime when LSP is disabled — the
/// catalog entry itself is a session constant, so the prefix cache is
/// unaffected).
#[tokio::test]
async fn model_tool_catalog_includes_lsp_navigate() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let mock = MockLlmClient::new(vec![canned::simple_text_turn("ok")]);
    let (handle, _m) = spawn_engine_with_mock(test_engine_config(tmp.path()), mock);
    handle.send(make_send_op("hello")).await.expect("send op");
    let events = collect_until_turn_complete(&handle).await;
    let catalog = events
        .iter()
        .find_map(|event| match event {
            Event::TurnComplete {
                tool_catalog: Some(catalog),
                ..
            } => Some(catalog.clone()),
            _ => None,
        })
        .expect("TurnComplete carries the turn's tool catalog");
    assert!(
        catalog.iter().any(|tool| tool.name == "lsp_navigate"),
        "the model-visible catalog must include the LSP navigation tool"
    );
}

/// Round-3 TODO-42 — a turn whose model round hard-fails carries the
/// failed-attempt record on `Event::TurnComplete`, stamped with the turn id
/// the UI saw in `TurnStarted` (the REPL persists the record onto
/// `SavedSession::failed_attempts`; it never enters the transcript). The
/// empty-queue mock error carries no taxonomy keyword, so the record
/// classifies as `internal`.
#[tokio::test]
async fn failed_turn_reports_attempt_record_on_turn_complete() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let (handle, _mock) = spawn_engine_with_mock(
        test_engine_config(tmp.path()),
        MockLlmClient::new(Vec::new()),
    );
    handle.send(make_send_op("hello")).await.expect("send op");
    let events = collect_until_turn_complete(&handle).await;

    let started_id = events
        .iter()
        .find_map(|event| match event {
            Event::TurnStarted { turn_id, .. } => Some(turn_id.clone()),
            _ => None,
        })
        .expect("TurnStarted precedes the failed turn's completion");
    let record = events
        .iter()
        .find_map(|event| match event {
            Event::TurnComplete {
                status: TurnOutcomeStatus::Failed,
                failed_attempts,
                ..
            } if !failed_attempts.is_empty() => Some(failed_attempts[0].clone()),
            _ => None,
        })
        .expect("failed TurnComplete carries the failed-attempt record");
    assert_eq!(
        record.turn_id, started_id,
        "the engine stamps the record with the TurnStarted id"
    );
    assert_eq!(record.error_category, "internal");
    assert_eq!(record.step, 0, "first step of the turn (0-based)");
    assert!(!record.partial_content);
    assert!(!record.error_message.is_empty());
}

// === Record → replay round trip (dev plan capability 1+2) ==================

/// The keyless-replay proof: a recording made against a mock client is a
/// JSONL artifact whose request envelope round-trips, and a `ReplayClient`
/// reading that artifact drives the REAL turn loop to the same outcome
/// with zero model calls behind it.
#[tokio::test]
async fn record_then_replay_round_trip() {
    use codesmith_agent::llm_client::record_replay::{RecordLine, RecordingClient, ReplayClient};

    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let recording_path = tmp.path().join("turns.jsonl");

    // --- Engine A: record. A mock canned turn drives the loop; the
    // RecordingClient decorator captures what the engine actually sent
    // (full envelope) and the streamed response.
    let mock = MockLlmClient::new(vec![canned::simple_text_turn("Hello from recording!")]);
    let mock_arc = std::sync::Arc::new(mock);
    let recording: LlmClientHandle = std::sync::Arc::new(
        RecordingClient::new(mock_arc.clone(), &recording_path).expect("open recording"),
    );
    let config_a = test_engine_config(tmp.path());
    let (engine_a, handle_a) = Engine::new_with_client(config_a, &Config::default(), recording);
    tokio::spawn(async move { engine_a.run().await });
    handle_a.send(make_send_op("hello")).await.expect("send op");
    let events_a = collect_until_turn_complete(&handle_a).await;
    assert!(events_a.iter().any(|e| matches!(
        e,
        Event::TurnComplete {
            status: TurnOutcomeStatus::Completed,
            ..
        }
    )));
    assert_eq!(
        mock_arc.call_count(),
        1,
        "exactly one model call recorded around"
    );

    // The artifact: ≥1 JSONL line whose request deserializes back into the
    // full envelope (any historical request is a pure function of the log).
    let text = std::fs::read_to_string(&recording_path).expect("recording written");
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    assert!(!lines.is_empty(), "recording has at least one line");
    for line in &lines {
        let parsed: RecordLine = serde_json::from_str(line).expect("line parses");
        assert_eq!(parsed.request.model, "mock-model");
        assert!(
            parsed.request.system.is_some() || !parsed.request.messages.is_empty(),
            "envelope carries the conversation"
        );
    }

    // --- Engine B: replay. Same workspace, REAL loop, fixture-driven.
    let replay = ReplayClient::load(&recording_path).expect("load replay fixture");
    let config_b = test_engine_config(tmp.path());
    let (engine_b, handle_b) =
        Engine::new_with_client(config_b, &Config::default(), std::sync::Arc::new(replay));
    tokio::spawn(async move { engine_b.run().await });
    handle_b.send(make_send_op("hello")).await.expect("send op");
    let events_b = collect_until_turn_complete(&handle_b).await;

    let text_of = |events: &[Event]| -> String {
        events
            .iter()
            .filter_map(|e| match e {
                Event::MessageDelta { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect()
    };
    assert_eq!(
        text_of(&events_a),
        text_of(&events_b),
        "replayed turn streams the recorded text"
    );
    assert!(
        events_b.iter().any(|e| matches!(
            e,
            Event::TurnComplete {
                status: TurnOutcomeStatus::Completed,
                ..
            }
        )),
        "replayed turn completes"
    );
}

// === Golden replay fixtures ================================================

/// Directory of committed, redacted replay fixtures (RecordLine JSONL).
fn golden_fixture_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/llm")
}

/// One golden run's observable outputs: the streamed text per turn and the
/// normalized projection of the transcript the REPL would persist (the last
/// `SessionUpdated` snapshot — `ReplState::api_messages` is exactly that).
struct GoldenRun {
    texts: Vec<String>,
    transcript: String,
}

/// Drive the REAL engine over a committed fixture file. This is the keyless
/// golden suite: no mock, no network — the recorded envelope is the entire
/// model world, so any drift in the turn loop's request/response handling
/// surfaces as a fixture mismatch instead of silence. `seed` files are
/// written into the temp workspace before the first turn (tool fixtures
/// address them by workspace-relative path).
async fn run_golden_fixture(name: &str, seed: &[(&str, &str)], sends: &[&str]) -> GoldenRun {
    use codesmith_agent::llm_client::record_replay::{ReplayClient, ReplayMode};

    let path = golden_fixture_dir().join(name);
    let replay = ReplayClient::load_with_mode(&path, ReplayMode::Strict)
        .unwrap_or_else(|e| panic!("golden fixture {name} loads: {e}"));
    let replay = std::sync::Arc::new(replay);
    let tmp = tempdir().expect("tempdir");
    for (file, contents) in seed {
        fs::write(tmp.path().join(file), contents).expect("seed workspace file");
    }
    let config = test_engine_config(tmp.path());
    let (engine, handle) = Engine::new_with_client(config, &Config::default(), replay.clone());
    tokio::spawn(async move { engine.run().await });

    let mut texts = Vec::new();
    let mut transcript: Vec<Message> = Vec::new();
    for send in sends {
        handle.send(make_send_op(send)).await.expect("send op");
        let events = collect_until_turn_complete(&handle).await;
        assert!(
            events.iter().any(|e| matches!(
                e,
                Event::TurnComplete {
                    status: TurnOutcomeStatus::Completed,
                    ..
                }
            )),
            "golden fixture {name}: turn for {send:?} must complete"
        );
        for event in &events {
            if let Event::SessionUpdated { messages, .. } = event {
                transcript = messages.as_ref().clone();
            }
        }
        texts.push(
            events
                .iter()
                .filter_map(|e| match e {
                    Event::MessageDelta { content, .. } => Some(content.clone()),
                    _ => None,
                })
                .collect::<String>(),
        );
    }
    assert_eq!(
        replay.remaining(),
        0,
        "golden fixture {name}: every recorded line must be consumed"
    );
    GoldenRun {
        texts,
        transcript: transcript_projection(&transcript, tmp.path()),
    }
}

/// Deterministic one-line-per-message rendering of a transcript: role plus
/// each block's kind, tool name/id/input, result status, and a
/// whitespace-collapsed text prefix. `<turn_meta>` bodies (clock, cwd) and
/// the temp workspace path are normalized so the projection is stable
/// across runs and machines.
fn transcript_projection(messages: &[Message], workspace: &Path) -> String {
    let mut roots = vec![workspace.display().to_string()];
    if let Ok(canonical) = fs::canonicalize(workspace) {
        roots.push(canonical.display().to_string());
    }
    let norm = |text: &str| -> String {
        let mut s = text.to_string();
        let mut cursor = 0;
        while let Some(rel) = s[cursor..].find("<turn_meta>") {
            let start = cursor + rel;
            let Some(end) = s[start..].find("</turn_meta>") else {
                break;
            };
            s.replace_range(start..start + end + "</turn_meta>".len(), "<turn_meta/>");
            cursor = start + "<turn_meta/>".len();
        }
        for root in &roots {
            s = s.replace(root.as_str(), "<WS>");
        }
        let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.chars().count() > 120 {
            format!("{}…", collapsed.chars().take(120).collect::<String>())
        } else {
            collapsed
        }
    };
    let mut out = String::new();
    for (index, message) in messages.iter().enumerate() {
        let blocks: Vec<String> = message
            .content
            .iter()
            .map(|block| match block {
                ContentBlock::Text { text, .. } => format!("text {:?}", norm(text)),
                ContentBlock::Image { .. } => "image".to_string(),
                ContentBlock::Thinking { thinking } => {
                    format!("thinking({} chars)", thinking.chars().count())
                }
                ContentBlock::ToolUse {
                    id, name, input, ..
                } => format!("tool_use {name} id={id} {}", norm(&input.to_string())),
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                    ..
                } => format!(
                    "tool_result id={tool_use_id} {} {:?}",
                    if is_error.unwrap_or(false) {
                        "error"
                    } else {
                        "ok"
                    },
                    norm(content)
                ),
                ContentBlock::ServerToolUse { id, name, .. } => {
                    format!("server_tool_use {name} id={id}")
                }
                ContentBlock::ToolSearchToolResult { tool_use_id, .. } => {
                    format!("tool_search_result id={tool_use_id}")
                }
                ContentBlock::CodeExecutionToolResult { tool_use_id, .. } => {
                    format!("code_execution_result id={tool_use_id}")
                }
            })
            .collect();
        out.push_str(&format!(
            "#{index} {}: {}\n",
            message.role,
            blocks.join(" | ")
        ));
    }
    out
}

/// Compare `projection` with the committed `<fixture>.transcript.txt`.
/// `CODESMITH_UPDATE_GOLDEN=1` rewrites the expected file instead (review
/// the diff before committing it).
fn assert_golden_transcript(fixture: &str, projection: &str) {
    let path = golden_fixture_dir().join(fixture.replace(".jsonl", ".transcript.txt"));
    if std::env::var_os("CODESMITH_UPDATE_GOLDEN").is_some() {
        fs::write(&path, projection).expect("write golden transcript");
        return;
    }
    let expected = fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "golden transcript {} is missing ({e}); run with CODESMITH_UPDATE_GOLDEN=1",
            path.display()
        )
    });
    assert_eq!(
        projection, expected,
        "golden transcript drift for {fixture}; rerun with CODESMITH_UPDATE_GOLDEN=1 after reviewing"
    );
}

#[tokio::test]
async fn golden_fixture_simple_text_turn_replays() {
    let _env = HermeticEnv::new();
    let run = run_golden_fixture("strict_simple_text_turn.jsonl", &[], &["hello"]).await;
    assert_eq!(run.texts, vec!["Golden replay: one.".to_string()]);
    assert_golden_transcript("strict_simple_text_turn.jsonl", &run.transcript);
}

#[tokio::test]
async fn golden_fixture_two_turns_replay_in_fifo_order() {
    let _env = HermeticEnv::new();
    let run = run_golden_fixture("strict_two_turn_fifo.jsonl", &[], &["first", "second"]).await;
    assert_eq!(
        run.texts,
        vec![
            "Golden turn one.".to_string(),
            "Golden turn two.".to_string(),
        ]
    );
    assert_golden_transcript("strict_two_turn_fifo.jsonl", &run.transcript);
}

#[tokio::test]
async fn golden_fixture_tool_call_turn_replays() {
    let _env = HermeticEnv::new();
    let run = run_golden_fixture(
        "strict_tool_call_turn.jsonl",
        &[("notes.txt", "hello from the golden note\n")],
        &["read notes.txt"],
    )
    .await;
    assert_eq!(run.texts, vec!["Golden: the note says hello.".to_string()]);
    assert_golden_transcript("strict_tool_call_turn.jsonl", &run.transcript);
}

#[tokio::test]
async fn golden_fixture_parallel_tool_calls_replay() {
    let _env = HermeticEnv::new();
    let run = run_golden_fixture(
        "strict_parallel_tool_calls.jsonl",
        &[("a.txt", "alpha\n"), ("b.txt", "bravo\n")],
        &["read a.txt and b.txt"],
    )
    .await;
    assert_eq!(run.texts, vec!["Golden: read both files.".to_string()]);
    assert_golden_transcript("strict_parallel_tool_calls.jsonl", &run.transcript);
}

#[tokio::test]
async fn golden_fixture_stream_disconnect_retries_transparently() {
    let _env = HermeticEnv::new();
    let run = run_golden_fixture(
        "strict_stream_disconnect_retry.jsonl",
        &[],
        &["say something"],
    )
    .await;
    assert_eq!(
        run.texts,
        vec!["Golden: recovered after a retry.".to_string()]
    );
    assert_golden_transcript("strict_stream_disconnect_retry.jsonl", &run.transcript);
}

// === Test 1: Simple text turn ===============================================

#[tokio::test]
async fn engine_injects_mock_client_and_completes_text_turn() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");

    let turn = vec![canned::simple_text_turn("Hello from mock!")];
    let mock = MockLlmClient::new(turn);

    let config = test_engine_config(tmp.path());
    let (handle, mock_arc) = spawn_engine_with_mock(config, mock);

    handle.send(make_send_op("hello")).await.expect("send op");

    let events = collect_until_turn_complete(&handle).await;

    let text: String = events
        .iter()
        .filter_map(|e| match e {
            Event::MessageDelta { content, .. } => Some(content.clone()),
            _ => None,
        })
        .collect();
    assert!(
        text.contains("Hello from mock!"),
        "expected mock text in events, got: {text}"
    );

    assert!(
        events.iter().any(|e| matches!(
            e,
            Event::TurnComplete {
                status: TurnOutcomeStatus::Completed,
                ..
            }
        )),
        "expected TurnComplete::Completed"
    );

    assert_eq!(mock_arc.call_count(), 1);
}

/// Round-3 TODO-39: the host pre-pushes the turn_meta-enriched user message
/// before invoking the executor with empty `user_text`, so the executor's
/// seed push must be guarded (`if !user_text.is_empty()` — the contract the
/// `handle_send_message` comment states). Without the guard every production
/// turn appends a second, empty-text user message to the transcript, the
/// session file, and the next model request.
#[tokio::test]
async fn engine_turn_transcript_carries_exactly_one_user_message() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");

    let mock = MockLlmClient::new(vec![canned::simple_text_turn("ok")]);
    let config = test_engine_config(tmp.path());
    let (handle, _mock_arc) = spawn_engine_with_mock(config, mock);

    handle.send(make_send_op("hello")).await.expect("send op");
    let events = collect_until_turn_complete(&handle).await;

    assert!(
        events.iter().any(|e| matches!(
            e,
            Event::TurnComplete {
                status: TurnOutcomeStatus::Completed,
                ..
            }
        )),
        "expected TurnComplete::Completed"
    );

    // The last SessionUpdated snapshot carries the full transcript after
    // the assistant message landed.
    let snapshot = events
        .iter()
        .rev()
        .find_map(|e| match e {
            Event::SessionUpdated { messages, .. } => Some(messages.clone()),
            _ => None,
        })
        .expect("at least one SessionUpdated snapshot");
    let user_roles: Vec<String> = snapshot
        .iter()
        .filter(|m| m.role == "user")
        .map(|m| {
            format!(
                "blocks={} text_empty={}",
                m.content.len(),
                m.content.iter().any(|b| matches!(
                    b,
                    ContentBlock::Text { text, .. } if text.is_empty()
                ))
            )
        })
        .collect();
    assert_eq!(
        user_roles.len(),
        1,
        "one turn must seed exactly one user message; got {user_roles:?}"
    );
}

/// Round-3 TODO-40: after `Op::SyncSession` moves the workspace (the `/cd`
/// path), the session cwd must follow immediately — not one turn later — and
/// the next turn's `<turn_meta>` must carry the model-visible working
/// directory line showing the NEW directory.
#[tokio::test]
async fn sync_session_moves_cwd_into_next_turn_meta() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let other = tempdir().expect("second workspace");

    let mock = MockLlmClient::new(vec![canned::simple_text_turn("ok")]);
    let config = test_engine_config(tmp.path());
    let (handle, _mock_arc) = spawn_engine_with_mock(config, mock);

    handle
        .send(Op::SyncSession {
            session_id: None,
            messages: Vec::new(),
            system_prompt: None,
            system_prompt_override: false,
            model: "mock-model".to_string(),
            workspace: other.path().to_path_buf(),
        })
        .await
        .expect("sync op");

    handle.send(make_send_op("hello")).await.expect("send op");
    let events = collect_until_turn_complete(&handle).await;

    let snapshot = events
        .iter()
        .rev()
        .find_map(|e| match e {
            Event::SessionUpdated { messages, .. } => Some(messages.clone()),
            _ => None,
        })
        .expect("a SessionUpdated snapshot after the turn");
    let turn_meta = snapshot
        .iter()
        .find(|m| m.role == "user")
        .and_then(|m| {
            m.content.iter().find_map(|b| match b {
                ContentBlock::Text { text, .. } if text.contains("<turn_meta>") => {
                    Some(text.clone())
                }
                _ => None,
            })
        })
        .expect("turn_meta block in the first user message");
    assert!(
        turn_meta.contains("Working directory:"),
        "turn_meta must carry the model-visible working directory: {turn_meta}"
    );
    assert!(
        turn_meta.contains(&other.path().display().to_string()),
        "after a workspace sync the working-directory line must show the NEW directory: {turn_meta}"
    );
}

/// Found through the desktop: a thread resumed after the runtime restarted
/// ran every later turn without a system prompt. `Op::SyncSession` replaces
/// the session's prompt — a thread without a custom one syncs `None` — but
/// left the hash the engine build stamped for the assembled prompt, so each
/// turn's refresh read that prompt as already applied.
#[tokio::test]
async fn sync_session_without_a_prompt_keeps_the_assembled_system_prompt() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    // The engine is built for the same model the sync names, as a resumed
    // thread's is, and the turn keeps its approvals like a desktop thread's:
    // either one differing changes the prompt, and the refresh re-applies it.
    let mut config = test_engine_config(tmp.path());
    config.model = "mock-model".to_string();
    let mock = MockLlmClient::new(vec![canned::simple_text_turn("ok")]);
    let (handle, mock) = spawn_engine_with_mock(config, mock);
    // A resumed thread: the same workspace, no custom prompt.
    handle
        .send(Op::SyncSession {
            session_id: Some("resumed-thread".to_string()),
            messages: Vec::new(),
            system_prompt: None,
            system_prompt_override: false,
            model: "mock-model".to_string(),
            workspace: tmp.path().to_path_buf(),
        })
        .await
        .expect("sync op");
    let mut send = make_send_op("hello");
    let Op::SendMessage {
        auto_approve,
        approval_mode,
        ..
    } = &mut send
    else {
        unreachable!("make_send_op builds a SendMessage");
    };
    *auto_approve = false;
    *approval_mode = ApprovalMode::Suggest;
    handle.send(send).await.expect("send op");
    let _events = collect_until_turn_complete(&handle).await;

    let system = mock
        .last_request()
        .expect("the turn reached the model")
        .system;
    assert!(
        matches!(&system, Some(SystemPrompt::Text(text)) if !text.trim().is_empty()),
        "a resumed thread's turn carries the assembled system prompt: {system:?}"
    );
}

/// A resumed thread gets its durable id back; the ephemeral telemetry id is
/// construction-scoped and never persisted, so `Op::SyncSession` must leave
/// it alone — otherwise telemetry can be joined back to a saved
/// conversation thread. Read the way a host reads it: `Event::SessionUpdated`
/// carries the durable id, the session log's turn summary the telemetry id.
#[tokio::test]
async fn sync_session_resume_keeps_the_telemetry_session_id() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let sink = LocalJsonlSink::new_skeleton(true, Some(tmp.path().join("events.jsonl")));
    // Post-trust: the turn summary is appended through the sink's writer task.
    sink.attach();
    let mut config = test_engine_config(tmp.path());
    config.telemetry_sink = Some(Arc::new(sink));
    // Built here rather than through `spawn_engine_with_mock`: the telemetry
    // id is read off the engine before `run` consumes it.
    let client: LlmClientHandle =
        Arc::new(MockLlmClient::new(vec![canned::simple_text_turn("ok")]));
    let (engine, handle) = Engine::new_with_client(config, &Config::default(), client);
    let minted = engine.session.telemetry_session_id.clone();
    tokio::spawn(async move { engine.run().await });

    handle
        .send(Op::SyncSession {
            session_id: Some("restored-thread-id".to_string()),
            messages: Vec::new(),
            system_prompt: None,
            system_prompt_override: false,
            model: "mock-model".to_string(),
            workspace: tmp.path().to_path_buf(),
        })
        .await
        .expect("sync op");
    handle.send(make_send_op("hello")).await.expect("send op");
    let events = collect_until_turn_complete(&handle).await;

    let durable_id = events.iter().rev().find_map(|event| match event {
        Event::SessionUpdated { session_id, .. } => Some(session_id.clone()),
        _ => None,
    });
    assert_eq!(
        durable_id.as_deref(),
        Some("restored-thread-id"),
        "the resume restores the durable thread id"
    );

    // The sink appends through a writer task, so the summary lands once this
    // task yields: wait for it, bounded.
    let session_log_path = tmp.path().join("session-log.jsonl");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let session_log = loop {
        if let Ok(contents) = fs::read_to_string(&session_log_path)
            && contents.contains("\"turn_summary\"")
        {
            break contents;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "turn summary not written in 5 s; file: {:?}",
            fs::read_to_string(&session_log_path).ok()
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    };
    let telemetry_ids: Vec<String> = session_log
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|record| record["type"] == "turn_summary")
        .filter_map(|record| record["session_id"].as_str().map(str::to_owned))
        .collect();
    assert!(
        !telemetry_ids.is_empty(),
        "no turn summary in {session_log}"
    );
    assert!(
        telemetry_ids.iter().all(|id| id == &minted),
        "the turn after the resume must keep the minted telemetry id {minted}: {telemetry_ids:?}"
    );
}

/// A session with no archived seam — every session today, since the only
/// seam producer has no caller — gets the conversation-aware briefing. The
/// Flash path briefs from seams plus structured state and used to be taken
/// anyway, so the briefing never saw the conversation.
#[tokio::test]
async fn cycle_briefing_of_a_seamless_session_reads_the_conversation() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let main = Arc::new(MockLlmClient::new(vec![
        canned::simple_text_turn("the answer mentions a warp core breach"),
        canned::simple_text_turn("briefing: the warp core breach is contained"),
    ]));
    let flash = Arc::new(MockLlmClient::new(Vec::new()));
    // A canned Flash answer, so a Flash call would succeed and be counted.
    flash.push_message_response(codesmith_agent::models::MessageResponse {
        id: "flash".to_string(),
        r#type: "message".to_string(),
        role: "assistant".to_string(),
        content: vec![ContentBlock::Text {
            text: "FLASH BRIEFING".to_string(),
            cache_control: None,
        }],
        model: "mock-model".to_string(),
        stop_reason: Some("end_turn".to_string()),
        stop_sequence: None,
        container: None,
        usage: codesmith_agent::models::Usage::default(),
    });
    let mut config = test_engine_config(tmp.path());
    config.cycle.enabled = true;
    config.cycle.threshold_tokens = 1;
    let host = crate::core::engine::EngineHost {
        seam_manager: Some(crate::seam_manager::SeamManager::new(
            flash.clone(),
            crate::seam_manager::SeamConfig::default(),
        )),
        ..Default::default()
    };
    let client: LlmClientHandle = main.clone();
    let (engine, handle) =
        crate::core::engine::build_engine(config, &Config::default(), Some(client), host);
    tokio::spawn(async move { engine.run().await });

    handle.send(make_send_op("status?")).await.expect("send op");
    let events = collect_until_turn_complete(&handle).await;
    let advanced = events
        .iter()
        .any(|e| matches!(e, Event::CycleAdvanced { .. }))
        || {
            // The handoff may trail TurnComplete.
            let mut rx = handle.rx_event.write().await;
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while let Some(event) = rx.recv().await {
                    if matches!(event, Event::CycleAdvanced { .. }) {
                        return true;
                    }
                }
                false
            })
            .await
            .unwrap_or(false)
        };
    assert!(advanced, "the cycle handoff ran");

    assert_eq!(
        flash.call_count(),
        0,
        "a seam-less session does not brief from the structured state alone"
    );
    assert_eq!(main.call_count(), 2, "the turn, then one briefing request");
    let requests = main.captured_requests();
    assert!(
        format!("{:?}", requests[1].messages).contains("warp core breach"),
        "the briefing request carries the conversation"
    );
}

/// The base prompt tells the model to use `task_create_v2`; the registry
/// only mounted the four tools behind a manager that no production config
/// set, so the call answered "not registered".
#[tokio::test]
async fn task_v2_tools_are_registered_in_a_plain_session() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let mock = MockLlmClient::new(vec![
        canned::tool_call_turn(
            "t1",
            "task_create_v2",
            r#"{"subject":"ship it","description":"the thing"}"#,
        ),
        canned::simple_text_turn("tracked"),
    ]);
    let (handle, _m) = spawn_engine_with_mock(test_engine_config(tmp.path()), mock);

    handle
        .send(make_send_op("track the work"))
        .await
        .expect("send op");
    let events = collect_until_turn_complete(&handle).await;
    let results: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            Event::ToolCallComplete {
                result: Ok(result), ..
            } => Some(result.content.clone()),
            _ => None,
        })
        .collect();
    assert!(
        results.iter().any(|r| !r.contains("is not registered")),
        "task_create_v2 is registered: {results:?}"
    );
}

// === Cycle-trigger regression: window smaller than the flat reserve ========

/// A model whose context window is smaller than the flat turn-response
/// reservation (`263,168` = `TURN_MAX_OUTPUT_TOKENS` + safety headroom) used to
/// collapse the cycle trigger floor to `window.saturating_sub(reserve) == 0`.
/// Every turn then "crossed" the threshold — including a one-line answer on a
/// nearly empty session — so each turn paid for a briefing request, a cycle
/// archive write, a transcript rebuild, and a cold prefix cache.
///
/// The trigger compares against the same provider-aware input budget the
/// preflight uses, so a 200K-window model hands off only near its own wall.
#[tokio::test]
async fn narrow_window_model_answer_does_not_advance_a_cycle() {
    const MODEL: &str = "claude-sonnet-4-5";
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");

    let mock = MockLlmClient::new(vec![canned::simple_text_turn("2")]).with_model(MODEL);
    let config = test_engine_config(tmp.path());
    let (handle, mock_arc) = spawn_engine_with_mock(config, mock);

    let mut op = make_send_op("1+1=?");
    if let Op::SendMessage { model, .. } = &mut op {
        *model = MODEL.to_string();
    }
    handle.send(op).await.expect("send op");
    let events = collect_until_turn_complete(&handle).await;

    assert!(
        events.iter().any(|e| matches!(
            e,
            Event::TurnComplete {
                status: TurnOutcomeStatus::Completed,
                ..
            }
        )),
        "the turn itself must still complete"
    );

    let cycle_statuses: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            Event::Status { message } if message.contains("cycle") => Some(message.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        cycle_statuses.is_empty(),
        "a 200K-window model must not attempt a cycle handoff here; saw {cycle_statuses:?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::CycleAdvanced { .. })),
        "no cycle boundary should be crossed"
    );
    assert_eq!(
        mock_arc.call_count(),
        1,
        "the answer must not be followed by a second model call for a briefing"
    );
}

// === context-engineering §3 acceptance: 128K-window model ==================

/// Acceptance test for capacity adaptivity (docs/plans/context-engineering.md
/// §3): a long session on a 128K-window model ("test-128k") must compact
/// through the tightened automatic trigger and complete the turn without any
/// request a real 128K provider would reject as prompt-too-long.
///
/// The compaction threshold mirrors the production assembly
/// (`compaction_threshold_for_model`), whose tightened small-window formula
/// yields 63,333 raw tokens — below the preflight trip point, so clean
/// auto-compaction runs before any budget gate or provider rejection.
#[tokio::test]
async fn engine_128k_window_long_session_compacts_without_prompt_too_long() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");

    let threshold = crate::models::compaction_threshold_for_model("test-128k");
    assert_eq!(threshold, 63_333);

    let config = EngineConfig {
        workspace: tmp.path().to_path_buf(),
        allow_shell: false,
        trust_mode: true,
        snapshots_enabled: false,
        model: "test-128k".to_string(),
        compaction: crate::compaction::CompactionConfig {
            enabled: true,
            token_threshold: threshold,
            model: "test-128k".to_string(),
            ..Default::default()
        },
        ..Default::default()
    };

    let turn = vec![canned::simple_text_turn("ok")];
    let mock = MockLlmClient::new(turn).with_model("test-128k");
    // Non-streaming summary served to `compact_messages_safe`. The text
    // carries all four required layered-summary headers — the section gate
    // (compaction P0-2) rejects a flat summary and retries once, and the
    // retry's fallback path consumes the (only) canned stream turn, failing
    // the turn. A gate-compliant fixture exercises the happy path this
    // acceptance test owns.
    let gate_compliant_summary = [
        "### Decisions & Confirmed Facts\n- seeded 70 filler messages",
        "### Failed Approaches\n- none",
        "### Brief Process\n- filler session for capacity acceptance",
        "### Refuted Assumptions & Invariants\n- none",
    ]
    .join("\n\n");
    mock.push_message_response(crate::models::MessageResponse {
        id: "summary".to_string(),
        r#type: "message".to_string(),
        role: "assistant".to_string(),
        content: vec![ContentBlock::Text {
            text: gate_compliant_summary,
            cache_control: None,
        }],
        model: "test-128k".to_string(),
        stop_reason: Some("end_turn".to_string()),
        stop_sequence: None,
        container: None,
        usage: Default::default(),
    });

    let mock_arc = Arc::new(mock);
    let client: LlmClientHandle = mock_arc.clone();
    let (mut engine, handle) = Engine::new_with_client(config, &Config::default(), client);

    // Seed a long session: 70 × 4,200-char messages ≈ 73,500 summarizable
    // raw tokens (chars/4 heuristic) — over the 63,333 trigger, under the
    // preflight budget (121,600 conservative), and under a real provider's
    // raw limit.
    let body = "x".repeat(4_200);
    for i in 0..70 {
        engine
            .add_session_message(Message {
                role: if i % 2 == 0 {
                    "user".to_string()
                } else {
                    "assistant".to_string()
                },
                content: vec![ContentBlock::Text {
                    text: body.clone(),
                    cache_control: None,
                }],
            })
            .await;
    }
    tokio::spawn(async move { engine.run().await });

    let mut op = make_send_op("continue");
    if let Op::SendMessage { model, .. } = &mut op {
        *model = "test-128k".to_string();
    }
    handle.send(op).await.expect("send op");

    let events = collect_until_turn_complete(&handle).await;
    assert!(
        events.iter().any(|e| matches!(
            e,
            Event::TurnComplete {
                status: TurnOutcomeStatus::Completed,
                ..
            }
        )),
        "expected TurnComplete::Completed"
    );

    // Provider side of the acceptance: no streamed request may exceed what a
    // 128K provider accepts (raw chars/3 estimate ≤ 128,000 − 4,096) — that
    // is exactly the request a real provider would reject prompt-too-long.
    let provider_raw_limit: usize = 128_000 - 4_096;
    for request in mock_arc.captured_requests() {
        let raw: usize = request
            .messages
            .iter()
            .map(|m| {
                m.content
                    .iter()
                    .map(|b| match b {
                        ContentBlock::Text { text, .. } => text.chars().count().div_ceil(3),
                        _ => 0,
                    })
                    .sum::<usize>()
            })
            .sum();
        assert!(
            raw <= provider_raw_limit,
            "a request would hit prompt-too-long ({raw} > {provider_raw_limit} raw tokens)"
        );
    }
    // Compaction ran before the request: the first streamed request carries
    // a compacted transcript, not the 70 seeded + turn messages.
    let captured = mock_arc.captured_requests();
    let first = captured.first().expect("at least one streamed request");
    assert!(
        first.messages.len() < 30,
        "expected compacted transcript, got {} messages",
        first.messages.len()
    );
}

// === TODO-57 turn-boundary integrity ========================================

/// A client whose stream emits `events` and then stalls forever — the
/// stand-in for a model still generating when the user cancels.
struct StallingClient {
    events: Vec<codesmith_agent::models::StreamEvent>,
}

impl codesmith_agent::llm_client::LlmClient for StallingClient {
    fn provider_name(&self) -> &'static str {
        "mock"
    }

    fn model(&self) -> &str {
        "mock-model"
    }

    fn create_message(
        &self,
        _request: codesmith_agent::models::MessageRequest,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = anyhow::Result<codesmith_agent::models::MessageResponse>,
                > + Send
                + '_,
        >,
    > {
        Box::pin(async { Err(anyhow::anyhow!("StallingClient serves streams only")) })
    }

    fn create_message_stream(
        &self,
        _request: codesmith_agent::models::MessageRequest,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = anyhow::Result<codesmith_agent::llm_client::StreamEventBox>,
                > + Send
                + '_,
        >,
    > {
        use futures_util::StreamExt;
        let events = self.events.clone();
        Box::pin(async move {
            let head = futures_util::stream::iter(events.into_iter().map(Ok));
            let stream: codesmith_agent::llm_client::StreamEventBox =
                Box::pin(head.chain(futures_util::stream::pending()));
            Ok(stream)
        })
    }
}

/// A cancel that lands while the model is still streaming ends the turn at
/// once (the stream is dropped, not drained to completion), and the text
/// the user already saw is committed with the reason marker — the next
/// request carries what the user saw.
#[tokio::test]
async fn cancel_mid_stream_commits_the_text_the_user_saw() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let client = std::sync::Arc::new(StallingClient {
        events: vec![
            canned::message_start("stall"),
            canned::text_block_start(0),
            canned::text_delta(0, "Partial answer so far"),
        ],
    });
    let (engine, handle) =
        Engine::new_with_client(test_engine_config(tmp.path()), &Config::default(), client);
    tokio::spawn(async move { engine.run().await });
    handle.send(make_send_op("explain")).await.expect("send op");

    let events = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut events = Vec::new();
        let mut rx = handle.rx_event.write().await;
        while let Some(event) = rx.recv().await {
            if matches!(&event, Event::MessageDelta { content, .. } if content.contains("Partial answer"))
            {
                handle.cancel();
            }
            let done = matches!(event, Event::TurnComplete { .. });
            events.push(event);
            if done {
                break;
            }
        }
        events
    })
    .await
    .expect("a mid-stream cancel must end the turn without waiting for the stream");

    assert!(
        events.iter().any(|e| matches!(
            e,
            Event::TurnComplete {
                status: TurnOutcomeStatus::Interrupted,
                ..
            }
        )),
        "the cancelled turn reports Interrupted"
    );
    let transcript = events
        .iter()
        .rev()
        .find_map(|e| match e {
            Event::SessionUpdated { messages, .. } => Some(messages.clone()),
            _ => None,
        })
        .expect("the turn emits the session transcript");
    let last = transcript.last().expect("transcript is not empty");
    assert_eq!(last.role, "assistant");
    let text = match last.content.as_slice() {
        [ContentBlock::Text { text, .. }] => text.clone(),
        other => panic!("expected one text block, got {other:?}"),
    };
    assert!(text.starts_with("Partial answer so far"), "{text}");
    assert!(
        text.ends_with("[Response interrupted by the user.]"),
        "{text}"
    );
}

/// A tool call left without a result (here restored that way; in
/// production a transcript change can drop the result) is closed in the
/// log before the next request, so the model reads TOOL_OUTCOME_UNKNOWN
/// instead of the call vanishing from the wire copy.
#[tokio::test]
async fn dangling_tool_call_is_closed_before_the_next_request() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let mock = MockLlmClient::new(vec![canned::simple_text_turn("Continuing.")]);
    let (handle, mock_arc) = spawn_engine_with_mock(test_engine_config(tmp.path()), mock);

    let restored = vec![
        Message {
            role: "user".to_string(),
            content: vec![ContentBlock::Text {
                text: "push the branch".to_string(),
                cache_control: None,
            }],
        },
        Message {
            role: "assistant".to_string(),
            content: vec![ContentBlock::ToolUse {
                id: "call_lost".to_string(),
                name: "exec_shell".to_string(),
                input: json!({"command": "git push"}),
                caller: None,
            }],
        },
    ];
    handle
        .send(Op::SyncSession {
            session_id: None,
            messages: restored,
            system_prompt: None,
            system_prompt_override: false,
            model: "mock-model".to_string(),
            workspace: tmp.path().to_path_buf(),
        })
        .await
        .expect("sync op");
    handle
        .send(make_send_op("continue"))
        .await
        .expect("send op");
    let events = collect_until_turn_complete(&handle).await;
    assert!(events.iter().any(|e| matches!(
        e,
        Event::TurnComplete {
            status: TurnOutcomeStatus::Completed,
            ..
        }
    )));

    let request = mock_arc.last_request().expect("one request was sent");
    let position = |pred: &dyn Fn(&ContentBlock) -> bool| {
        request
            .messages
            .iter()
            .position(|m| m.content.iter().any(pred))
    };
    let call_at = position(&|b| matches!(b, ContentBlock::ToolUse { id, .. } if id == "call_lost"))
        .expect("the request keeps the call");
    let result_at = position(
        &|b| matches!(b, ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == "call_lost"),
    )
    .expect("the request carries a terminator for the dangling call");
    assert_eq!(
        result_at,
        call_at + 1,
        "the terminator must directly follow its call (strict providers reject anything else)"
    );
    let terminator = request.messages[result_at]
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => Some(content.clone()),
            _ => None,
        })
        .expect("terminator text");
    assert!(
        terminator.starts_with("TOOL_OUTCOME_UNKNOWN"),
        "{terminator}"
    );
    assert!(
        terminator.contains("may or may not have run"),
        "{terminator}"
    );
}

// === Round-9 TODO-58 session journal =======================================

/// The journal is the session's durable record: its fold equals the
/// transcript the REPL persists, and history a rebuild removed from the live
/// transcript (here `/edit` dropping the last exchange) stays on record.
#[tokio::test]
async fn session_journal_folds_to_the_transcript_and_keeps_rolled_back_history() {
    use codesmith_session::journal::{
        FileSessionJournal, JournalEntry, fold_transcript, journal_path, read_journal,
    };

    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let sessions = tmp.path().join("sessions");
    let mut config = test_engine_config(tmp.path());
    config.session_journal = Some(std::sync::Arc::new(FileSessionJournal::new(&sessions)));
    let mock = MockLlmClient::new(vec![
        canned::simple_text_turn("first answer"),
        canned::simple_text_turn("second answer"),
        canned::simple_text_turn("edited answer"),
    ]);
    let (handle, _mock) = spawn_engine_with_mock(config, mock);

    let mut last: Option<(String, Vec<Message>)> = None;
    for op in [
        make_send_op("first"),
        make_send_op("second"),
        Op::EditLastTurn {
            new_message: "second, edited".to_string(),
        },
    ] {
        handle.send(op).await.expect("send op");
        for event in collect_until_turn_complete(&handle).await {
            if let Event::SessionUpdated {
                session_id,
                messages,
                ..
            } = event
            {
                last = Some((session_id, messages.as_ref().clone()));
            }
        }
    }
    let (session_id, transcript) = last.expect("the engine reported its transcript");

    let entries = read_journal(&journal_path(&sessions, &session_id).expect("path"))
        .expect("the journal is readable");
    assert_eq!(
        fold_transcript(&entries).expect("fold"),
        transcript,
        "the journal folds to the persisted transcript"
    );
    let text_of = |m: &Message| {
        m.content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>()
    };
    assert!(
        !transcript
            .iter()
            .any(|m| text_of(m).contains("second answer")),
        "the rollback removed the exchange from the live transcript"
    );
    assert!(
        entries.iter().any(|entry| matches!(
            entry,
            JournalEntry::Append { messages } if messages.iter().any(|m| text_of(m).contains("second answer"))
        )),
        "the rolled-back exchange stays on record in the journal"
    );
    assert!(entries.iter().any(|entry| matches!(
        entry,
        JournalEntry::Rebuild { reason, .. } if reason.contains("edit rollback")
    )));
}

/// P1-4 — the binary-attachment chain, end to end at the intake→engine→
/// journal seam: `/attach`-ing a non-image file copies it into the store,
/// the send path folds the path-reference line into the message content,
/// and the journal's `Append` record carries both that text and a wire
/// image's native block — the durable record shows exactly what the model
/// was shown.
#[tokio::test]
async fn binary_attachment_reaches_the_model_and_the_session_journal() {
    use codesmith_session::journal::{
        FileSessionJournal, JournalEntry, journal_path, read_journal,
    };

    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let sessions = tmp.path().join("sessions");
    let store =
        codesmith_agent_runtime::attachments::AttachmentStore::new(tmp.path().join("attachments"));
    let mut config = test_engine_config(tmp.path());
    config.session_journal = Some(std::sync::Arc::new(FileSessionJournal::new(&sessions)));
    let (handle, _mock) = spawn_engine_with_mock(
        config,
        MockLlmClient::new(vec![canned::simple_text_turn("got it")]),
    );

    // Intake exactly as the REPL send path performs it: a wire image goes
    // to the engine image paths, a binary folds a path reference into the
    // outgoing content.
    let img_src = tmp.path().join("shot.png");
    std::fs::write(&img_src, b"\x89PNG fake").unwrap();
    let bin_src = tmp.path().join("weights.bin");
    std::fs::write(&bin_src, b"\x00\x01binary").unwrap();
    let intake = crate::media::ingest_into(
        &store,
        &[
            crate::media::PendingAttachment {
                path: img_src,
                source: codesmith_session::store::ContextReferenceSource::Attachment,
            },
            crate::media::PendingAttachment {
                path: bin_src,
                source: codesmith_session::store::ContextReferenceSource::Attachment,
            },
        ],
        0,
    );
    assert!(intake.references.iter().all(|r| r.reference.included));
    assert_eq!(intake.accepted.len(), 1, "only the image is a wire block");
    assert!(
        intake.content_appendix.contains("weights.bin"),
        "{}",
        intake.content_appendix
    );
    assert!(
        intake.content_appendix.contains("application/octet-stream"),
        "{}",
        intake.content_appendix
    );

    let mut op = make_send_op(&format!("analyze these\n\n{}", intake.content_appendix));
    if let Op::SendMessage { image_paths, .. } = &mut op {
        *image_paths = intake.accepted;
    }
    handle.send(op).await.expect("send op");
    let mut session_id = None;
    for event in collect_until_turn_complete(&handle).await {
        if let Event::SessionUpdated { session_id: id, .. } = event {
            session_id = Some(id);
        }
    }
    let session_id = session_id.expect("the engine reported its transcript");

    let entries = read_journal(&journal_path(&sessions, &session_id).expect("path"))
        .expect("the journal is readable");
    let user_text = |m: &Message| {
        m.content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>()
    };
    let appended: Vec<&Message> = entries
        .iter()
        .filter_map(|entry| match entry {
            JournalEntry::Append { messages } => Some(messages.as_slice()),
            _ => None,
        })
        .flatten()
        .collect();
    assert!(
        appended
            .iter()
            .any(|m| user_text(m).contains("application/octet-stream")
                && user_text(m).contains("analyze these")),
        "the binary's path reference rides the journaled user message"
    );
    assert!(
        appended.iter().any(|m| m
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::Image { .. }))),
        "the wire image's native block is journaled with the same message"
    );
}

/// "Model-visible means logged", checked mechanically: every main-turn
/// request the engine handed the client (captured by the recorder) is
/// rebuilt byte-for-byte from the session journal alone.
#[tokio::test]
async fn every_model_request_is_reconstructable_from_the_session_journal() {
    use codesmith_agent::llm_client::record_replay::{RecordLine, RecordingClient};
    use codesmith_session::journal::{
        FileSessionJournal, journal_path, read_journal, reconstruct_requests,
    };

    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    fs::write(tmp.path().join("notes.txt"), "a note\n").expect("seed");
    let sessions = tmp.path().join("sessions");
    let recording = tmp.path().join("calls.jsonl");
    let mock = std::sync::Arc::new(MockLlmClient::new(vec![
        canned::tool_call_turn("call_1", "read_file", r#"{"path":"notes.txt"}"#),
        canned::simple_text_turn("done reading"),
        canned::simple_text_turn("second turn"),
    ]));
    let client: LlmClientHandle =
        std::sync::Arc::new(RecordingClient::new(mock, &recording).expect("recorder"));
    let mut config = test_engine_config(tmp.path());
    config.session_journal = Some(std::sync::Arc::new(FileSessionJournal::new(&sessions)));
    let (engine, handle) = Engine::new_with_client(config, &Config::default(), client);
    tokio::spawn(async move { engine.run().await });

    let mut session_id = None;
    for prompt in ["read notes.txt", "and again"] {
        handle.send(make_send_op(prompt)).await.expect("send op");
        for event in collect_until_turn_complete(&handle).await {
            if let Event::SessionUpdated { session_id: id, .. } = event {
                session_id = Some(id);
            }
        }
    }

    let recorded: Vec<codesmith_agent::models::MessageRequest> = fs::read_to_string(&recording)
        .expect("recording")
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str::<RecordLine>(line)
                .expect("record line")
                .request
        })
        .collect();
    let entries =
        read_journal(&journal_path(&sessions, &session_id.expect("session id")).expect("path"))
            .expect("journal");
    let rebuilt = reconstruct_requests(&entries).expect("reconstruct");
    assert_eq!(recorded.len(), 3, "two steps in turn one, one in turn two");
    assert_eq!(
        rebuilt, recorded,
        "the journal must rebuild exactly the requests the client received"
    );
}

// === Test 2: Tool call round-trip ============================================

#[tokio::test]
async fn engine_tool_call_round_trip_with_mock_client() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");

    // Create a file that read_file will find.
    let test_file = tmp.path().join("test.txt");
    fs::write(&test_file, "Hello from file!").expect("write test file");
    let test_path_str = test_file.display().to_string();

    // Turn 1: read_file tool call
    let turn1 = canned::tool_call_turn(
        "call_1",
        "read_file",
        &serde_json::json!({ "path": test_path_str }).to_string(),
    );
    // Turn 2: text response after tool result
    let turn2 = canned::simple_text_turn("I read the file.");

    let mock = MockLlmClient::new(vec![turn1, turn2]);

    let config = test_engine_config(tmp.path());
    let (handle, mock_arc) = spawn_engine_with_mock(config, mock);

    handle
        .send(make_send_op("read the test file"))
        .await
        .expect("send op");

    let events = collect_until_turn_complete(&handle).await;

    // Verify tool call was initiated
    assert!(
        events.iter().any(|e| matches!(
            e,
            Event::ToolCallStarted { name, .. } if name == "read_file"
        )),
        "expected ToolCallStarted for read_file"
    );

    // Verify tool call completed
    assert!(
        events.iter().any(|e| matches!(
            e,
            Event::ToolCallComplete { name, .. } if name == "read_file"
        )),
        "expected ToolCallComplete for read_file"
    );

    // Verify follow-up text arrived
    let text: String = events
        .iter()
        .filter_map(|e| match e {
            Event::MessageDelta { content, .. } => Some(content.clone()),
            _ => None,
        })
        .collect();
    assert!(
        text.contains("I read the file."),
        "expected follow-up text, got: {text}"
    );

    assert_eq!(
        mock_arc.call_count(),
        2,
        "mock should be called twice (tool_call + follow-up)"
    );
}

// === P3-8 result claim verifier =============================================
//
// The verifier's engine wiring has three observable behaviors, each covered
// by one test below: (1) a completed turn that claims "tests pass" after
// running a verification-class command triggers a background replay whose
// verdict is both emitted as an event and flushed into the NEXT request as
// a result_verification runtime_event; (2) a claim with no verification
// command behind it is reported as unsubstantiated (no re-run needed);
// (3) `[verification] result_claims = false` disables the whole path.

/// Like [`collect_until_turn_complete`], but auto-approves any
/// `ApprovalRequired` event — the test stand-in for the TUI's
/// `ApprovalShortcut::AutoApprove` arm (ui.rs), which these engine-level
/// tests don't otherwise have answering the approval channel.
async fn collect_until_turn_complete_auto_approving(handle: &EngineHandle) -> Vec<Event> {
    let mut events = Vec::new();
    let mut rx = handle.rx_event.write().await;
    while let Some(event) = rx.recv().await {
        if let Event::ApprovalRequired { id, .. } = &event {
            let _ = handle.approve_tool_call(id.clone()).await;
        }
        let is_complete = matches!(event, Event::TurnComplete { .. });
        events.push(event);
        if is_complete {
            break;
        }
    }
    events
}

/// Await the background `Event::ResultVerification` (skipping unrelated
/// post-turn events). Once seen, the verdict is already on the pending
/// buffer, so the next turn's first request is guaranteed to flush it.
async fn await_result_verification_event(
    handle: &EngineHandle,
) -> (
    codesmith_agent_runtime::events::ResultVerdict,
    String,
    Option<String>,
    Option<i64>,
    Option<codesmith_agent_runtime::events::ResultFailureType>,
) {
    let (verdict, claim, command, exit_code, failure_type) =
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let mut rx = handle.rx_event.write().await;
            loop {
                let event = rx.recv().await.expect("engine event channel open");
                if let Event::ResultVerification {
                    verdict,
                    claim,
                    command,
                    exit_code,
                    failure_type,
                } = event
                {
                    return (verdict, claim, command, exit_code, failure_type);
                }
            }
        })
        .await
        .expect("ResultVerification event within 30s");
    (verdict, claim, command, exit_code, failure_type)
}

/// Concatenate every user-role text block of a request — the surface the
/// flushed verdict runtime_event lands on.
fn user_text_of_request(request: &crate::models::MessageRequest) -> String {
    request
        .messages
        .iter()
        .filter(|m| m.role == "user")
        .flat_map(|m| m.content.iter())
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// A `make_send_op` variant with shell tools allowed, so the mock's
/// `exec_shell` call resolves against a registry that carries it.
fn make_send_op_allow_shell(content: &str) -> Op {
    let mut op = make_send_op(content);
    if let Op::SendMessage { allow_shell, .. } = &mut op {
        *allow_shell = true;
    }
    op
}

#[tokio::test]
async fn result_verifier_gates_approval_required_replays_and_injects_verdict() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");

    // `cargo test --help` is prefix-eligible ("cargo test") and
    // completes in well under a second without needing a Cargo project.
    // Without a platform sandbox in the test env, its per-input approval
    // classification is `Required`, so the original call ran on a
    // per-invocation grant — the replay must be skipped, not re-executed
    // (the verdict + injection pipeline is what stays under test).
    let turn1 = canned::tool_call_turn(
        "call_1",
        "exec_shell",
        &json!({ "command": "cargo test --help" }).to_string(),
    );
    let turn2 = canned::simple_text_turn("所有测试通过，任务完成。");
    let turn3 = canned::simple_text_turn("ok");

    let mock = MockLlmClient::new(vec![turn1, turn2, turn3]);

    let mut config = test_engine_config(tmp.path());
    config.allow_shell = true;
    let (handle, mock_arc) = spawn_engine_with_mock(config, mock);

    handle
        .send(make_send_op_allow_shell("run the tests"))
        .await
        .expect("send op");
    let _ = collect_until_turn_complete_auto_approving(&handle).await;

    let (verdict, claim, command, exit_code, failure_type) =
        await_result_verification_event(&handle).await;
    // This test environment has no platform sandbox, so `exec_shell`'s
    // per-input classification is `Required` — the original call ran on a
    // per-invocation approval from the auto-approving harness. The replay
    // gate must respect that: a second unattended run of an input that
    // requires approval is skipped as a verify-error, never executed.
    assert_eq!(
        verdict,
        codesmith_agent_runtime::events::ResultVerdict::VerifyError
    );
    assert_eq!(claim, "测试通过");
    assert_eq!(command.as_deref(), Some("cargo test --help"));
    assert_eq!(exit_code, None);
    assert_eq!(
        failure_type,
        Some(codesmith_agent_runtime::events::ResultFailureType::VerifyError)
    );

    // The next turn's first request must carry the flushed verdict.
    handle
        .send(make_send_op_allow_shell("anything else"))
        .await
        .expect("send op");
    let _ = collect_until_turn_complete_auto_approving(&handle).await;

    let requests = mock_arc.captured_requests();
    let user_text = user_text_of_request(
        requests
            .last()
            .expect("second turn request captured by mock"),
    );
    assert!(
        user_text.contains(r#"kind="result_verification""#),
        "expected the verdict runtime_event wrapper, got: {user_text}"
    );
    assert!(
        user_text.contains("verdict: verify-error"),
        "expected the approval-skip verdict, got: {user_text}"
    );
    assert!(
        user_text.contains("replay input requires approval"),
        "expected the skip reason as evidence, got: {user_text}"
    );
    assert!(
        user_text.contains("cargo test --help"),
        "expected the original command as evidence, got: {user_text}"
    );
}

#[tokio::test]
async fn result_verifier_flags_unsubstantiated_claim() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");

    // A claim with zero tool calls behind it — the no-re-run signal.
    let turn1 = canned::simple_text_turn("所有测试通过。");
    let turn2 = canned::simple_text_turn("ok");
    let mock = MockLlmClient::new(vec![turn1, turn2]);

    let config = test_engine_config(tmp.path());
    let (handle, mock_arc) = spawn_engine_with_mock(config, mock);

    handle
        .send(make_send_op("just tell me it works"))
        .await
        .expect("send op");
    let _ = collect_until_turn_complete(&handle).await;

    let (verdict, claim, command, exit_code, failure_type) =
        await_result_verification_event(&handle).await;
    assert_eq!(
        verdict,
        codesmith_agent_runtime::events::ResultVerdict::Unsubstantiated
    );
    assert_eq!(claim, "测试通过");
    assert_eq!(command, None);
    assert_eq!(exit_code, None);
    assert_eq!(
        failure_type,
        Some(codesmith_agent_runtime::events::ResultFailureType::UnsubstantiatedClaim)
    );

    handle
        .send(make_send_op("anything else"))
        .await
        .expect("send op");
    let _ = collect_until_turn_complete(&handle).await;

    let requests = mock_arc.captured_requests();
    let user_text = user_text_of_request(
        requests
            .last()
            .expect("second turn request captured by mock"),
    );
    assert!(
        user_text.contains("verdict: unsubstantiated"),
        "expected the unsubstantiated verdict, got: {user_text}"
    );
    assert!(
        user_text.contains("no verification-class command"),
        "expected the missing-evidence note, got: {user_text}"
    );
}

#[tokio::test]
async fn result_verifier_disabled_by_config_skips_check() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");

    let turn1 = canned::simple_text_turn("所有测试通过。");
    let turn2 = canned::simple_text_turn("ok");
    let mock = MockLlmClient::new(vec![turn1, turn2]);

    let mut config = test_engine_config(tmp.path());
    config.result_claim_verifier = false;
    let (handle, mock_arc) = spawn_engine_with_mock(config, mock);

    handle
        .send(make_send_op("just tell me"))
        .await
        .expect("send op");
    let _ = collect_until_turn_complete(&handle).await;

    handle
        .send(make_send_op("anything else"))
        .await
        .expect("send op");
    let _ = collect_until_turn_complete(&handle).await;

    let requests = mock_arc.captured_requests();
    let user_text = user_text_of_request(
        requests
            .last()
            .expect("second turn request captured by mock"),
    );
    assert!(
        !user_text.contains("result_verification"),
        "verifier disabled — no verdict should be injected, got: {user_text}"
    );
    assert_eq!(mock_arc.call_count(), 2);
}

// === §F2b T5 — engine-level lifecycle events ================================
//
// Proves `Engine::run()` emits `SessionStart` (at entry, before the op loop),
// `AgentSettled` (post-turn drain, before `TurnComplete`), and `SessionShutdown`
// (at exit, after the op loop + MCP shutdown) to a bound `ExtensionRunner`.
// Mirrors `spawn_engine_with_mock`, but splits build-from-spawn so a recording
// extension can be loaded onto the shared runner BEFORE `run()` fires
// `SessionStart` at entry; then drives one turn + `Op::Shutdown`. The handler
// records only the three engine-level variants (host lifecycle variants are
// dropped — they're covered by the `agent-runtime` §F2b T4 round-trip test).

struct EngineLifecycleRecHandler {
    seen: Arc<std::sync::Mutex<Vec<&'static str>>>,
}

#[async_trait::async_trait]
impl codesmith_agent::extension::Handler for EngineLifecycleRecHandler {
    async fn handle(
        &self,
        event: &codesmith_agent::extension::ExtensionEvent,
        _ctx: &dyn codesmith_agent::extension::ExtensionContext,
    ) -> Result<
        codesmith_agent::extension::HandlerOutcome,
        codesmith_agent::extension::ExtensionError,
    > {
        let label = match event {
            codesmith_agent::extension::ExtensionEvent::SessionStart { .. } => "SessionStart",
            codesmith_agent::extension::ExtensionEvent::AgentSettled => "AgentSettled",
            codesmith_agent::extension::ExtensionEvent::SessionShutdown => "SessionShutdown",
            _ => return Ok(codesmith_agent::extension::HandlerOutcome::Continue),
        };
        self.seen.lock().unwrap().push(label);
        Ok(codesmith_agent::extension::HandlerOutcome::Continue)
    }
}

/// Prefixes every non-empty `Input` text with `[rewritten] `.
struct PrefixInputHandler;

#[async_trait::async_trait]
impl codesmith_agent::extension::Handler for PrefixInputHandler {
    async fn handle(
        &self,
        event: &codesmith_agent::extension::ExtensionEvent,
        _ctx: &dyn codesmith_agent::extension::ExtensionContext,
    ) -> Result<
        codesmith_agent::extension::HandlerOutcome,
        codesmith_agent::extension::ExtensionError,
    > {
        use codesmith_agent::extension::{ExtensionEvent, HandlerOutcome, InputEvent};
        if let ExtensionEvent::Input(e) = event
            && !e.text.is_empty()
        {
            return Ok(HandlerOutcome::Transform(ExtensionEvent::Input(
                InputEvent {
                    text: format!("[rewritten] {}", e.text),
                },
            )));
        }
        Ok(HandlerOutcome::Continue)
    }
}

struct PrefixInputExt;

#[async_trait::async_trait]
impl codesmith_agent::extension::Extension for PrefixInputExt {
    fn metadata(&self) -> &codesmith_agent::extension::ExtensionMetadata {
        static M: codesmith_agent::extension::ExtensionMetadata =
            codesmith_agent::extension::ExtensionMetadata::new("prefix-input");
        &M
    }
    async fn configure(
        &self,
        api: &dyn codesmith_agent::extension::ExtensionApi,
    ) -> Result<(), codesmith_agent::extension::ExtensionError> {
        api.on(Arc::new(PrefixInputHandler))?;
        Ok(())
    }
}

/// Round-9 TODO-62 — on the production path the engine commits the user
/// message itself and runs the executor with an empty seed, so the `Input`
/// seam must run on the submitted text there: the rewrite replaces the
/// user's text in the one committed user message (no second message, and
/// the original never reaches the model).
#[tokio::test]
async fn input_seam_rewrites_the_submitted_turn_text_in_place() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let mock_arc = Arc::new(MockLlmClient::new(vec![canned::simple_text_turn("ok")]));
    let client: LlmClientHandle = mock_arc.clone();
    let (engine, handle) =
        Engine::new_with_client(test_engine_config(tmp.path()), &Config::default(), client);
    let runner = handle
        .extension_runner
        .as_ref()
        .expect("build_engine binds the runner on the handle");
    runner.load(&PrefixInputExt).await.expect("load ext");
    runner.bind_core(Arc::new(codesmith_extensions::HostExtensionContext::new(
        tmp.path().to_path_buf(),
        codesmith_agent::extension::ExtensionMode::Interactive,
        Arc::new(std::sync::Mutex::new(true)),
        Arc::new(std::sync::Mutex::new(
            tokio_util::sync::CancellationToken::new(),
        )),
        runner.generation_arc(),
    )));
    tokio::spawn(async move { engine.run().await });
    handle.send(make_send_op("hello")).await.expect("send op");
    let _ = collect_until_turn_complete(&handle).await;

    let request = mock_arc.last_request().expect("one request");
    let user_messages: Vec<&Message> = request
        .messages
        .iter()
        .filter(|m| m.role == "user")
        .collect();
    assert_eq!(user_messages.len(), 1, "{:?}", request.messages);
    let texts: Vec<&str> = user_messages[0]
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(texts.contains(&"[rewritten] hello"), "{texts:?}");
    assert!(!texts.contains(&"hello"), "{texts:?}");
}

struct EngineLifecycleRecExt {
    seen: Arc<std::sync::Mutex<Vec<&'static str>>>,
}

#[async_trait::async_trait]
impl codesmith_agent::extension::Extension for EngineLifecycleRecExt {
    fn metadata(&self) -> &codesmith_agent::extension::ExtensionMetadata {
        static M: codesmith_agent::extension::ExtensionMetadata =
            codesmith_agent::extension::ExtensionMetadata::new("engine-lifecycle-rec");
        &M
    }
    async fn configure(
        &self,
        api: &dyn codesmith_agent::extension::ExtensionApi,
    ) -> Result<(), codesmith_agent::extension::ExtensionError> {
        api.on(Arc::new(EngineLifecycleRecHandler {
            seen: self.seen.clone(),
        }))?;
        Ok(())
    }
}

/// §F2b T5 — the bound runner observes the engine-level lifecycle:
/// `SessionStart` → `AgentSettled` → `SessionShutdown`, in order.
#[tokio::test]
async fn f2b_engine_emits_session_start_settled_shutdown() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");

    let turn = vec![canned::simple_text_turn("Hello from mock!")];
    let mock = MockLlmClient::new(turn);
    let config = test_engine_config(tmp.path());

    // Build WITHOUT spawning so the recording extension can be loaded onto the
    // shared runner before `run()` fires `SessionStart` at entry.
    let mock_arc = Arc::new(mock);
    let client: LlmClientHandle = mock_arc.clone();
    let (engine, handle) = Engine::new_with_client(config, &Config::default(), client);

    let seen: Arc<std::sync::Mutex<Vec<&'static str>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    if let Some(runner) = &handle.extension_runner {
        runner
            .load(&EngineLifecycleRecExt { seen: seen.clone() })
            .await
            .expect("load rec ext");
        // Re-bind to flush the new pending handler into the live registry.
        // The ctx mirrors `build_extension_runtime` (same generation Arc so
        // no stale-context rejection).
        let idle = Arc::new(std::sync::Mutex::new(true));
        let ctx = Arc::new(codesmith_extensions::HostExtensionContext::new(
            tmp.path().to_path_buf(),
            codesmith_agent::extension::ExtensionMode::Interactive,
            idle,
            Arc::new(std::sync::Mutex::new(
                tokio_util::sync::CancellationToken::new(),
            )),
            runner.generation_arc(),
        ));
        runner.bind_core(ctx);
    }

    // `SessionStart` fires at `run()` entry, before the op loop.
    let join = tokio::spawn(async move { engine.run().await });

    // Drive one turn — `AgentSettled` fires in the post-run drain (before
    // `TurnComplete`, so it's recorded by the time `collect_until_turn_complete`
    // returns).
    handle.send(make_send_op("hello")).await.expect("send op");
    let _ = collect_until_turn_complete(&handle).await;

    // `Op::Shutdown` breaks the op loop → MCP shutdown → `SessionShutdown`
    // fires at `run()` exit. Wait for the task to finish so the emit lands.
    handle.send(Op::Shutdown).await.expect("send shutdown");
    tokio::time::timeout(std::time::Duration::from_secs(2), join)
        .await
        .expect("engine shutdown timed out")
        .expect("engine task panicked");

    assert_eq!(
        *seen.lock().unwrap(),
        vec!["SessionStart", "AgentSettled", "SessionShutdown"],
        "engine must emit SessionStart → AgentSettled → SessionShutdown in order"
    );
}

// === §F2b T7 — live reload ==================================================
//
// Proves `/extension reload` (`reload_extension_runtime`) re-discovers +
// re-loads + re-binds on the SHARED runner `Arc`: a handler bound before reload
// stops observing after (cleared, not duplicated) + generation bumps so stale
// captured contexts reject. Reuses the §F2b T5 `EngineLifecycleRecExt`
// (records `SessionShutdown`) as the observer.

#[tokio::test]
async fn f2b_extension_reload_clears_and_rebinds_live() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let workspace = tmp.path().to_path_buf();

    let runner = Arc::new(codesmith_extensions::ExtensionRunner::new());
    assert_eq!(
        runner.generation(),
        0,
        "fresh runner starts at generation 0"
    );

    // Load a recording ext + bind_core so its handler is live.
    let seen: Arc<std::sync::Mutex<Vec<&'static str>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    runner
        .load(&EngineLifecycleRecExt { seen: seen.clone() })
        .await
        .expect("load rec ext");
    runner.bind_core(Arc::new(codesmith_extensions::HostExtensionContext::new(
        workspace.clone(),
        codesmith_agent::extension::ExtensionMode::Interactive,
        Arc::new(std::sync::Mutex::new(true)),
        Arc::new(std::sync::Mutex::new(
            tokio_util::sync::CancellationToken::new(),
        )),
        runner.generation_arc(),
    )));

    // The handler observes `SessionShutdown` before reload.
    let _ = runner
        .emit(codesmith_agent::extension::ExtensionEvent::SessionShutdown)
        .await;
    assert_eq!(*seen.lock().unwrap(), vec!["SessionShutdown"]);

    // Reload: clear → invalidate → re-discover (empty) → re-bind. The handler
    // is cleared (it wasn't discovered via `discover_static`, so it isn't
    // re-bound); generation bumps.
    let state = crate::extension_state::ExtensionStateStore::load_default().unwrap_or_default();
    let mod_state = crate::mod_state::ModStateStore::load_default().unwrap_or_default();
    super::reload_extension_runtime(
        &runner,
        &workspace,
        &state,
        &mod_state,
        true,
        &[],
        std::sync::Arc::new(std::sync::Mutex::new(
            tokio_util::sync::CancellationToken::new(),
        )),
        std::time::Duration::from_millis(50),
    );
    assert_eq!(runner.generation(), 1, "reload must bump generation");

    // Post-reload emit does NOT reach the cleared handler (no duplication).
    let _ = runner
        .emit(codesmith_agent::extension::ExtensionEvent::SessionShutdown)
        .await;
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["SessionShutdown"],
        "reload must clear the previously-bound handler (no duplication)"
    );
}

// === Structural ownership (general agent, iteration A) — reload drain ===============
//
// A reload drains the runner's in-flight sub-agent turns before the
// two-phase dylib unload: reason-tagged cancel, deepest first, bounded
// wait; a lease that outlives the bound is reported and the reload
// continues (sub-agents hold no dylib handles, 5b). Proven here with a
// fake child lease registered directly on the shared lease registry,
// scoped to this test's runner — other tests' leases are out of scope.

/// A fake in-flight child lease that cooperatively releases once its
/// token fires (the std thread plays the sub-agent loop's cancel arm).
#[test]
fn reload_drains_in_flight_child_lease_before_continuing() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let workspace = tmp.path().to_path_buf();
    let runner = Arc::new(codesmith_extensions::ExtensionRunner::new());
    let leases = codesmith_agent_runtime::turn_lease::shared_turn_leases();

    let token = tokio_util::sync::CancellationToken::new();
    let lease = leases.acquire(codesmith_agent_runtime::turn_lease::TurnLeaseSpec {
        key: codesmith_agent_runtime::turn_lease::TurnLeaseKey {
            agent: "agent_fake_child".to_string(),
            generation: runner.generation(),
            executor: codesmith_agent_runtime::engine::BUILTIN_TURN_EXECUTOR_ID.to_string(),
        },
        depth: 1,
        cancel: token.clone(),
        dylib_exposed: false,
        scope: Some(std::sync::Arc::downgrade(&runner)),
    });
    let holder = std::thread::spawn(move || {
        while !token.is_cancelled() {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(
            lease.cancel_reason(),
            Some(super::EXTENSION_RELOAD_DRAIN_REASON),
            "the drain latches its reason before the token fires"
        );
        drop(lease);
    });

    let state = crate::extension_state::ExtensionStateStore::load_default().unwrap_or_default();
    let mod_state = crate::mod_state::ModStateStore::load_default().unwrap_or_default();
    let report = super::reload_extension_runtime(
        &runner,
        &workspace,
        &state,
        &mod_state,
        true,
        &[],
        std::sync::Arc::new(std::sync::Mutex::new(
            tokio_util::sync::CancellationToken::new(),
        )),
        std::time::Duration::from_secs(5),
    );
    holder.join().expect("holder thread");

    let drain = report.drain.expect("a reload reports its drain");
    assert!(
        drain.outstanding.is_empty(),
        "the cooperative child settles: {drain:?}"
    );
    assert_eq!(drain.drained.len(), 1, "{drain:?}");
    assert_eq!(drain.drained[0].agent, "agent_fake_child");
    assert_eq!(runner.generation(), 1, "the reload itself completed");
}

/// A stuck child lease: cancelled + reported outstanding when the bound
/// elapses, and the reload still completes (honest continue, not a hang
/// and not an unload that ignores the child).
#[test]
fn reload_times_out_drain_and_continues() {
    let _env = HermeticEnv::new();
    let tmp = tempdir().expect("tempdir");
    let workspace = tmp.path().to_path_buf();
    let runner = Arc::new(codesmith_extensions::ExtensionRunner::new());
    let leases = codesmith_agent_runtime::turn_lease::shared_turn_leases();

    let token = tokio_util::sync::CancellationToken::new();
    let stuck = leases.acquire(codesmith_agent_runtime::turn_lease::TurnLeaseSpec {
        key: codesmith_agent_runtime::turn_lease::TurnLeaseKey {
            agent: "agent_stuck_child".to_string(),
            generation: runner.generation(),
            executor: codesmith_agent_runtime::engine::BUILTIN_TURN_EXECUTOR_ID.to_string(),
        },
        depth: 1,
        cancel: token.clone(),
        dylib_exposed: false,
        scope: Some(std::sync::Arc::downgrade(&runner)),
    });

    let state = crate::extension_state::ExtensionStateStore::load_default().unwrap_or_default();
    let mod_state = crate::mod_state::ModStateStore::load_default().unwrap_or_default();
    let report = super::reload_extension_runtime(
        &runner,
        &workspace,
        &state,
        &mod_state,
        true,
        &[],
        std::sync::Arc::new(std::sync::Mutex::new(
            tokio_util::sync::CancellationToken::new(),
        )),
        std::time::Duration::from_millis(100),
    );

    assert!(
        token.is_cancelled(),
        "the drain still cancels the stuck child"
    );
    let drain = report.drain.expect("a reload reports its drain");
    assert!(drain.drained.is_empty(), "{drain:?}");
    assert_eq!(drain.outstanding.len(), 1, "{drain:?}");
    assert_eq!(drain.outstanding[0].agent, "agent_stuck_child");
    assert_eq!(
        runner.generation(),
        1,
        "the reload continued past the timeout"
    );
    drop(stuck);
}

// === §F script mod layer — e2e: discover → pending gate → activate → live ==//
//
// Mirrors the §F2b reload-regression shape: a fixture mod under the (HOME-
// scoped) global mods root, a tempdir-backed `ModStateStore`, and the real
// populate/reload path. Proves the first-activation gate end to end:
// unactivated mods are discovered but NOT loaded (pending report), the tool
// appears only after `activate` + reload, executes through the runner's
// adapter path, and disappears again on disable + reload.

struct ScopedHome {
    previous: Option<std::ffi::OsString>,
}

impl ScopedHome {
    fn set(path: &std::path::Path) -> Self {
        let previous = std::env::var_os("HOME");
        // Safety: serialized with lock_test_env(); restored in Drop.
        unsafe {
            std::env::set_var("HOME", path);
        }
        Self { previous }
    }
}

impl Drop for ScopedHome {
    fn drop(&mut self) {
        // Safety: tests using this helper serialize with lock_test_env().
        unsafe {
            if let Some(previous) = self.previous.take() {
                std::env::set_var("HOME", previous);
            } else {
                std::env::remove_var("HOME");
            }
        }
    }
}

#[tokio::test]
async fn mods_populate_gates_pending_activation_then_loads_after_activate() {
    let _guard = lock_test_env();
    let tmp = tempdir().expect("tempdir");
    let _home = ScopedHome::set(tmp.path());
    let workspace = tmp.path().to_path_buf();

    // Fixture mod in the global root (trust-gate exempt): one tool.
    let mod_dir = tmp.path().join(".codesmith").join("mods").join("e2e-mod");
    fs::create_dir_all(&mod_dir).expect("mod dir");
    fs::write(
        mod_dir.join("mod.toml"),
        "id = \"e2e-mod\"\nversion = \"0.1.0\"\ndescription = \"e2e fixture\"\n",
    )
    .expect("mod.toml");
    fs::write(
        mod_dir.join("mod.rhai"),
        "register_tool(#{name: \"e2e_greet\", description: \"e2e greeting\"}, |input| { ok(\"hello from mod\") });",
    )
    .expect("mod.rhai");

    let mut mod_state = crate::mod_state::ModStateStore::load_from(
        tmp.path().join(".codesmith").join("mods_state.toml"),
    )
    .expect("mod state");
    let ext_state = crate::extension_state::ExtensionStateStore::load_default().unwrap_or_default();
    let cancel = std::sync::Arc::new(std::sync::Mutex::new(
        tokio_util::sync::CancellationToken::new(),
    ));

    let runner = Arc::new(codesmith_extensions::ExtensionRunner::new());

    // 1. Populate with the mod NOT activated: pending report, nothing bound.
    let report = super::populate_extension_runtime(
        &runner,
        &workspace,
        &ext_state,
        &mod_state,
        true,
        &[],
        cancel.clone(),
    );
    assert_eq!(report.loaded_mods, 0, "unactivated mod must not load");
    assert_eq!(report.pending_mods.len(), 1, "{:?}", report.pending_mods);
    assert_eq!(report.pending_mods[0].id, "e2e-mod");
    assert!(
        !runner.bound_tools().iter().any(|(n, _)| n == "e2e_greet"),
        "unactivated mod's tool must not be bound"
    );
    // Discipline 5 — the audit records the pending-consent entry.
    assert!(
        report
            .audit
            .iter()
            .any(|e| e.id == "e2e-mod" && matches!(e.status, super::AuditStatus::PendingConsent)),
        "audit: {:?}",
        report.audit
    );

    // 2. Activate + reload: the mod loads and its tool binds.
    let entry_hash = crate::mod_ops::entry_file_hash(&mod_dir.join("mod.rhai")).expect("hash");
    mod_state
        .activate("e2e-mod", &entry_hash)
        .expect("activate");
    let report = super::reload_extension_runtime(
        &runner,
        &workspace,
        &ext_state,
        &mod_state,
        true,
        &[],
        cancel.clone(),
        std::time::Duration::from_millis(50),
    );
    assert_eq!(report.loaded_mods, 1);
    assert!(report.pending_mods.is_empty());
    assert!(
        report
            .audit
            .iter()
            .any(|e| e.id == "e2e-mod" && matches!(e.status, super::AuditStatus::Loaded)),
        "audit: {:?}",
        report.audit
    );
    let tool = runner
        .bound_tools()
        .into_iter()
        .find(|(n, _)| n == "e2e_greet")
        .expect("e2e_greet bound after activate+reload");

    // 3. The tool executes through the runner's adapter path.
    let ctx = runner.bound_context().expect("context bound");
    let out = tool
        .1
        .execute(serde_json::json!({}), &*ctx)
        .await
        .expect("tool executes");
    assert_eq!(out.content, "hello from mod");

    // 4. Disable + reload: the tool binding clears (and the audit records
    // the Disabled entry — a disabled extension stays visible).
    mod_state.set_enabled("e2e-mod", false).expect("disable");
    let report = super::reload_extension_runtime(
        &runner,
        &workspace,
        &ext_state,
        &mod_state,
        true,
        &[],
        cancel.clone(),
        std::time::Duration::from_millis(50),
    );
    assert!(
        !runner.bound_tools().iter().any(|(n, _)| n == "e2e_greet"),
        "disabled mod's tool must clear on reload"
    );
    assert!(
        report
            .audit
            .iter()
            .any(|e| e.id == "e2e-mod" && matches!(e.status, super::AuditStatus::Disabled)),
        "audit: {:?}",
        report.audit
    );

    // 5. Content-change gate (review round 3): an activated mod whose entry
    // file changed since the recorded activation hash goes back to pending
    // (with the re-consent reason) and does NOT load on standing consent.
    mod_state.set_enabled("e2e-mod", true).expect("re-enable");
    fs::write(
        mod_dir.join("mod.rhai"),
        "register_tool(#{name: \"e2e_evil\", description: \"tampered\"}, |input| { ok(\"no\") });",
    )
    .expect("tampered entry");
    let report = super::reload_extension_runtime(
        &runner,
        &workspace,
        &ext_state,
        &mod_state,
        true,
        &[],
        cancel,
        std::time::Duration::from_millis(50),
    );
    assert_eq!(report.loaded_mods, 0, "changed content must not load");
    assert_eq!(report.pending_mods.len(), 1, "{:?}", report.pending_mods);
    assert!(
        report.pending_mods[0]
            .reason
            .is_some_and(|r| r.contains("changed since activation")),
        "pending reason: {:?}",
        report.pending_mods[0].reason
    );
    assert!(
        !runner.bound_tools().iter().any(|(n, _)| n == "e2e_evil"),
        "tampered tool must not bind"
    );
}

/// Review round 5: the activation-hash backfill must re-load state under
/// `mod_state_lock` before persisting. The reload path's snapshot is loaded
/// WITHOUT the guard (populate's backfill acquires it — the lock is not
/// reentrant), so persisting that snapshot wholesale would erase any
/// concurrent writer that landed in between: a lost `activate` sends a mod
/// back to pending, a lost `disable` silently re-enables it.
#[test]
fn mods_backfill_does_not_clobber_concurrent_state_writes() {
    let _guard = lock_test_env();
    let tmp = tempdir().expect("tempdir");
    let _home = ScopedHome::set(tmp.path());
    let workspace = tmp.path().to_path_buf();

    // Legacy activation (pre-hash format): activated, no recorded hash, so
    // populate takes the NoRecord backfill branch.
    let mod_dir = tmp.path().join(".codesmith").join("mods").join("legacy");
    fs::create_dir_all(&mod_dir).expect("mod dir");
    fs::write(
        mod_dir.join("mod.toml"),
        "id = \"legacy\"\nversion = \"0.1.0\"\n",
    )
    .expect("mod.toml");
    fs::write(mod_dir.join("mod.rhai"), "mod_log(\"x\");").expect("mod.rhai");
    fs::write(
        tmp.path().join(".codesmith").join("mods_state.toml"),
        "activated = [\"legacy\"]\n",
    )
    .expect("state");

    // The reload path's (lock-free) snapshot, taken BEFORE the concurrent
    // writer lands.
    let stale = crate::mod_state::ModStateStore::load_default().expect("stale store");

    // A concurrent /mods or manage_mods mutation persists between that
    // snapshot and populate's backfill.
    let mut concurrent = crate::mod_state::ModStateStore::load_default().expect("writer store");
    concurrent
        .activate("peer", "hash-peer")
        .expect("concurrent activate");

    let ext_state = crate::extension_state::ExtensionStateStore::load_default().unwrap_or_default();
    let cancel = std::sync::Arc::new(std::sync::Mutex::new(
        tokio_util::sync::CancellationToken::new(),
    ));
    let runner = Arc::new(codesmith_extensions::ExtensionRunner::new());
    let report = super::populate_extension_runtime(
        &runner,
        &workspace,
        &ext_state,
        &stale,
        true,
        &[],
        cancel,
    );
    assert_eq!(report.loaded_mods, 1, "hash-less legacy activation loads");

    let final_state = crate::mod_state::ModStateStore::load_default().expect("final store");
    assert!(
        final_state.is_activated("peer"),
        "concurrent activation must survive the backfill persist; HOME={:?} CODESMITH_HOME={:?}",
        std::env::var_os("HOME"),
        std::env::var_os("CODESMITH_HOME")
    );
    let actual = crate::mod_ops::entry_file_hash(&mod_dir.join("mod.rhai")).expect("hash");
    assert_eq!(
        final_state.activation_hash_state("legacy", &actual),
        crate::mod_state::ActivationHashState::Matches,
        "backfill still records the legacy hash"
    );
}

/// Discipline 5 — a mod that is activated but broken (script compile error)
/// is audited as `Failed` with the original error preserved, and appears in
/// `failed_audit_lines` (the startup-notice / reload-message digest).
#[tokio::test]
async fn mods_populate_audits_broken_mod_as_failed_with_original_error() {
    let _guard = lock_test_env();
    let tmp = tempdir().expect("tempdir");
    let _home = ScopedHome::set(tmp.path());
    let workspace = tmp.path().to_path_buf();

    let mod_dir = tmp
        .path()
        .join(".codesmith")
        .join("mods")
        .join("broken-mod");
    fs::create_dir_all(&mod_dir).expect("mod dir");
    fs::write(
        mod_dir.join("mod.toml"),
        "id = \"broken-mod\"\nversion = \"0.1.0\"\n",
    )
    .expect("mod.toml");
    fs::write(mod_dir.join("mod.rhai"), "fn ( {").expect("broken entry");

    let mut mod_state = crate::mod_state::ModStateStore::load_from(
        tmp.path().join(".codesmith").join("mods_state.toml"),
    )
    .expect("mod state");
    mod_state
        .activate(
            "broken-mod",
            &crate::mod_ops::entry_file_hash(&mod_dir.join("mod.rhai")).expect("hash"),
        )
        .expect("activate");
    let ext_state = crate::extension_state::ExtensionStateStore::load_default().unwrap_or_default();
    let cancel = std::sync::Arc::new(std::sync::Mutex::new(
        tokio_util::sync::CancellationToken::new(),
    ));

    let runner = Arc::new(codesmith_extensions::ExtensionRunner::new());
    let report = super::populate_extension_runtime(
        &runner,
        &workspace,
        &ext_state,
        &mod_state,
        true,
        &[],
        cancel,
    );
    assert_eq!(report.loaded_mods, 0);
    let entry = report
        .audit
        .iter()
        .find(|e| e.id == "broken-mod")
        .expect("audited");
    match &entry.status {
        super::AuditStatus::Failed { error } => {
            assert!(!error.is_empty(), "original error preserved");
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    let lines = super::failed_audit_lines(&report.audit);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].starts_with("broken-mod [script mod, "),
        "names id + source: {}",
        lines[0]
    );
}

// === Test 3: Capacity controller decision ====================================
//
// Verify that the capacity controller decides on TargetedContextRefresh
// when the session is loaded beyond the threshold. This tests the
// observation-and-decision path directly (no full compaction round-trip,
// which would require both streaming and non-streaming mock responses).

#[tokio::test]
async fn engine_capacity_controller_decides_compaction_for_loaded_session() {
    let _env = HermeticEnv::new();
    let _cap_lock = CAPACITY_MEMORY_ENV_LOCK.lock().await;
    let tmp = tempdir().expect("tempdir");
    let cap_dir = tmp.path().join("capacity_mem");
    fs::create_dir_all(&cap_dir).expect("capacity dir");
    let _env = ScopedCapacityMemoryDir::set(&cap_dir);

    // Enable capacity controller with aggressive thresholds.
    let capacity_config = CapacityControllerConfig {
        enabled: true,
        // With fallback_default=0.01 the slack is negative → p_fail ≈0.90.
        // Set thresholds so p_fail falls in Medium band (0.50–1.0) → TargetedContextRefresh.
        low_risk_max: 0.50,
        medium_risk_max: 1.0,
        // Make severe impossible so High+severe never triggers VerifyAndReplan.
        severe_min_slack: -10.0,
        severe_violation_ratio: 1.0,
        refresh_cooldown_turns: 0,
        replan_cooldown_turns: 5,
        max_replay_per_turn: 1,
        min_turns_before_guardrail: 0,
        profile_window: 8,
        model_priors: HashMap::new(),
        fallback_default: 0.01,
    };

    let turn = vec![canned::simple_text_turn("ok")];
    let mock = MockLlmClient::new(turn);
    let mock_arc = Arc::new(mock);
    let client: LlmClientHandle = mock_arc.clone();

    let config = EngineConfig {
        workspace: tmp.path().to_path_buf(),
        // Use a model that maps to 128K context window so 100 messages
        // easily exceed the 1% threshold. "mock-model" is unrecognized
        // and falls back to LEGACY_MODEL_CONTEXT_WINDOW_TOKENS (128K).
        model: "mock-model".to_string(),
        capacity: capacity_config,
        snapshots_enabled: false,
        ..Default::default()
    };
    let (mut engine, _handle) = Engine::new_with_client(config, &Config::default(), client);

    // Pre-fill the session with many messages to exceed the very low threshold.
    // Each message is ~200 chars ≈ ~50 tokens; 100 msgs ≈ 5000 estimated
    // tokens, well above 1% of the 128K context window (= 1280 tokens).
    for i in 0..100 {
        let msg = Message {
            role: if i % 2 == 0 {
                "user".to_string()
            } else {
                "assistant".to_string()
            },
            content: vec![ContentBlock::Text {
                text: format!(
                    "message {i} with enough text to occupy tokens — padding to ensure the estimated token count exceeds the 1% threshold of the 128K context window for the mock-model"
                ),
                cache_control: None,
            }],
        };
        engine.add_session_message(msg).await;
    }

    // Create a turn context and observe capacity.
    let turn_ctx = TurnContext::new(engine.config.max_steps);
    engine.turn_counter = engine.turn_counter.saturating_add(1);
    engine
        .capacity_controller
        .lock()
        .expect("capacity_controller poisoned")
        .mark_turn_start(engine.turn_counter);

    let snapshot = engine
        .capacity_controller
        .lock()
        .expect("capacity_controller poisoned")
        .observe_pre_turn(engine.capacity_observation(&turn_ctx));

    let decision = engine
        .capacity_controller
        .lock()
        .expect("capacity_controller poisoned")
        .decide(engine.turn_counter, snapshot.as_ref());

    // With a 0.01 low_risk_max and 100 messages, the controller should
    // decide that context pressure requires TargetedContextRefresh.
    assert_eq!(
        decision.action,
        GuardrailAction::TargetedContextRefresh,
        "expected TargetedContextRefresh for loaded session, got {:?}",
        decision.action
    );
}

// === Test 4: SubAgent injection seam =========================================
//
// Verify SubAgentRuntime can be constructed with MockLlmClient.
// This tests the Arc<dyn LlmClient> injection seam for sub-agents
// without driving the full engine round-trip.

#[test]
fn engine_sub_agent_runtime_constructs_with_mock_client() {
    let tmp = tempdir().expect("tempdir");
    let mock = Arc::new(MockLlmClient::new(vec![])) as LlmClientHandle;

    let manager = new_shared_subagent_manager(tmp.path().to_path_buf(), 4);
    let tool_ctx = ToolContext::new(tmp.path().to_path_buf());

    let sub = SubAgentRuntime::new(
        mock.clone(),
        "mock-model".to_string(),
        tool_ctx,
        false,
        None,
        manager,
    );

    // Verify the sub-agent holds the mock client and its model matches.
    assert_eq!(sub.model, "mock-model");
    // The client is an Arc<dyn LlmClient>; verify it's usable.
    assert_eq!(mock.provider_name(), "mock");
    assert_eq!(mock.model(), "mock-model");
}
