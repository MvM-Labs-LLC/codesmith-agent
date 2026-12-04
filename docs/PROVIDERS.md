# Provider Registry

This registry describes provider behavior that is wired into the current
CodeSmith codebase. It is intentionally conservative: shipped entries are
limited to provider IDs, config keys, auth paths, base URLs, model resolution,
and capability metadata that the code already knows about.

All shipped providers are first-class and provider-neutral: the same terminal
harness runs against hosted or local model endpoints from Anthropic,
DeepSeek, NVIDIA NIM, OpenRouter, Volcengine Ark, Xiaomi MiMo, Novita, Fireworks,
SiliconFlow, generic OpenAI-compatible gateways, self-hosted runtimes, and
Moonshot/Kimi. When no provider is configured, the CLI falls back to `deepseek`
with `deepseek-v4-pro`. Hugging Face Inference Providers are a planned additive
open-model routing layer; they are not a native provider in this checkout yet.

Sources to keep in sync:

- `crates/config/src/lib.rs` - shared provider IDs, defaults, env precedence.
- `crates/agent-runtime/src/config_types.rs` - live `ApiProvider` IDs.
- `crates/cli/src/config.rs` - provider capability metadata,
  and provider-specific env handling.
- `crates/agent/src/lib.rs` - static `ModelRegistry` used by
  `codesmith model list` and `codesmith model resolve`.
- `config.example.toml` and `docs/CONFIGURATION.md` - user-facing config
  examples and environment variable reference.
- `scripts/check-provider-registry.py` - drift check for canonical provider
  IDs, live runtime provider IDs, TOML table names, static registry rows, and
  documented defaults.

## Provider Selection

The canonical provider IDs are:

`deepseek`, `anthropic`, `nvidia-nim`, `openai`, `atlascloud`, `wanjie-ark`,
`volcengine`, `openrouter`, `xiaomi-mimo`, `novita`, `fireworks`, `siliconflow`,
`moonshot`, `sglang`, `vllm`, and `ollama`.

Use any of these surfaces to select a provider:

- First run: the `codesmith` dispatcher's CLI onboarding asks once, before it
  asks for a key (the OpenAI-compatible and Anthropic-compatible routes also
  ask for an endpoint URL)
- CLI: `codesmith --provider <id>`
- REPL: `/provider <id>` (bare `/provider` prints the active provider)
- Env: `CODESMITH_PROVIDER=<id>`
- Config: `provider = "<id>"`

First-run onboarding writes `provider =` plus the provider's default model
in `[providers.<name>]` to `~/.codesmith/config.toml`; `/provider <id>`
switches the provider in memory for the current session and prints a
restart hint — it persists nothing. To persist a default provider across
sessions, set `default_provider = "<id>"` yourself in
`~/.codesmith/settings.toml`; that key outranks `provider =` in the config
file. A picked provider
starts on its own default model, and a provider whose credential already
resolves — an environment variable, the config file, or a self-hosted runtime
such as Ollama — skips the key prompt.

Selecting the OpenAI-compatible or Anthropic-compatible route in first-run
onboarding adds one more question: a custom endpoint URL. Enter keeps the
service URL, an entered URL is written to `[providers.<name>] base_url`, and
the matching `OPENAI_BASE_URL` / `ANTHROPIC_BASE_URL` environment variable
also works. Every other provider can be re-pointed the same way by hand — the
root `base_url` field is DeepSeek-only and is ignored for the rest.

`deepseek-cn`, `deepseek_china`, `deepseekcn`, and `deepseek-china` are accepted
as legacy aliases for `deepseek`. They do not select a different official host;
DeepSeek uses the same official API host worldwide.

Shared config lives at `~/.codesmith/config.toml`.

## Auth And Env Rules

For hosted providers, `codesmith auth set --provider <id>` saves an API key for
that provider. An explicit process-level `--api-key` still wins for that
launch; otherwise runtime client construction resolves `config -> env ->
store` (the credential store is the last fallback), while `codesmith auth
status` probes `config -> store -> env`.

For base URL and model selection, prefer:

- `CODESMITH_BASE_URL` / `CODESMITH_MODEL` for the active provider.
- Provider-specific base URL/model env vars when listed below.

A provider-specific `*_BASE_URL` is a fallback after the `base_url` saved in
config.toml; `CODESMITH_BASE_URL` still comes ahead of it (it forwards the
top-level `--base-url`).

Both loopback and non-local `http://` base URLs are accepted (self-hosted
and LAN runtimes); there is no opt-in gate for plain HTTP. Prefer `https://`
endpoints for anything reachable over the internet.

## Custom DeepSeek-Compatible Endpoints

Most custom DeepSeek-compatible deployments can use an existing provider ID.
Do not create `[providers.deepseek_custom]`; the provider table names are fixed.
Instead, choose the closest shipped route and override its endpoint/model:

- DeepSeek-compatible hosted API: keep `provider = "deepseek"` and set
  `[providers.deepseek].base_url` plus `[providers.deepseek].model`, or launch
  with `CODESMITH_BASE_URL` and `CODESMITH_MODEL`.
- Generic OpenAI-compatible gateway: use `provider = "openai"` with
  `[providers.openai].base_url` plus `[providers.openai].model`, or launch with
  `OPENAI_BASE_URL` and `OPENAI_MODEL`. A custom gateway URL without any
  explicit model fails fast at startup — gateway model catalogs do not include
  the provider default.
- Local OpenAI-compatible runtimes: use `provider = "vllm"`, `"sglang"`, or
  `"ollama"` with the matching provider-specific base URL/model values.

Example user config for a DeepSeek-compatible host:

```toml
provider = "deepseek"

[providers.deepseek]
api_key = "YOUR_API_KEY"
base_url = "https://your-provider.example/v1"
model = "deepseek-ai/DeepSeek-V4-Pro"
```

Example user config for a generic gateway:

```toml
provider = "openai"

[providers.openai]
api_key = "YOUR_GATEWAY_API_KEY"
base_url = "https://gateway.example/v1"
model = "your-deepseek-compatible-model"
```

Keep `provider`, `api_key`, and `base_url` in user config or process
environment. Project-local config overlays intentionally cannot set those keys,
so a repository cannot silently redirect prompts or credentials to another
endpoint.

## Shipped Providers

| Provider ID | TOML table | Auth env | Base URL env and default | Default or static models | Notes |
| --- | --- | --- | --- | --- | --- |
| `deepseek` | `[providers.deepseek]` | `DEEPSEEK_API_KEY` | `CODESMITH_BASE_URL`; default `https://api.deepseek.com/beta` | `deepseek-v4-pro`, `deepseek-v4-flash`; compatibility aliases `deepseek-chat`, `deepseek-reasoner` | Fallback provider when none is configured. Beta URL enables strict tool mode, chat prefix completion, and FIM completion. Set `https://api.deepseek.com` or `/v1` explicitly to opt out of beta-only features. |
| `anthropic` | `[providers.anthropic]` | `ANTHROPIC_API_KEY` | `ANTHROPIC_BASE_URL`; default `https://api.anthropic.com/v1` | `claude-sonnet-4-5` | Anthropic route, including Anthropic-compatible proxies. First-run onboarding offers the endpoint URL; `claude`, `anthropic-claude`, and `claude-ai` are accepted as provider aliases. |
| `nvidia-nim` | `[providers.nvidia_nim]` | `NVIDIA_API_KEY`, `NVIDIA_NIM_API_KEY`, fallback `DEEPSEEK_API_KEY` | `NVIDIA_NIM_BASE_URL`, `NIM_BASE_URL`, `NVIDIA_BASE_URL`; default `https://integrate.api.nvidia.com/v1` | `deepseek-ai/deepseek-v4-pro`, `deepseek-ai/deepseek-v4-flash` | Hosted DeepSeek V4 through NVIDIA NIM. `NVIDIA_NIM_MODEL` is accepted by the runtime config path. |
| `openai` | `[providers.openai]` | `OPENAI_API_KEY` | `OPENAI_BASE_URL`; default `https://api.openai.com/v1` | Registry entries: `gpt-5`, `deepseek-v4-pro`, `deepseek-v4-flash`; default config model `gpt-5` | Generic OpenAI-compatible route for gateways and custom endpoints, and the only route besides `anthropic` whose first-run onboarding offers the endpoint URL. Use this for explicit third-party OpenAI-compatible routes instead of inventing a new provider ID. `OPENAI_MODEL` is accepted. A custom `OPENAI_BASE_URL` with no explicit model fails fast at startup. |
| `atlascloud` | `[providers.atlascloud]` | `ATLASCLOUD_API_KEY` | `ATLASCLOUD_BASE_URL`; default `https://api.atlascloud.ai/v1` | `deepseek-ai/deepseek-v4-flash`, `deepseek-ai/deepseek-v4-pro` | OpenAI-compatible hosted route. `ATLASCLOUD_MODEL` is accepted by the runtime config path, and the static `ModelRegistry` includes AtlasCloud fallback rows for CLI model resolution. |
| `wanjie-ark` | `[providers.wanjie_ark]` | `WANJIE_ARK_API_KEY`, `WANJIE_API_KEY`, `WANJIE_MAAS_API_KEY` | `WANJIE_ARK_BASE_URL`, `WANJIE_BASE_URL`, `WANJIE_MAAS_BASE_URL`; default `https://maas-openapi.wanjiedata.com/api/v1` | `deepseek-reasoner` | OpenAI-compatible hosted route. `WANJIE_ARK_MODEL`, `WANJIE_MODEL`, and `WANJIE_MAAS_MODEL` are accepted. |
| `volcengine` | `[providers.volcengine]` | `VOLCENGINE_API_KEY`, `VOLCENGINE_ARK_API_KEY`, `ARK_API_KEY` | `VOLCENGINE_BASE_URL`, `VOLCENGINE_ARK_BASE_URL`, `ARK_BASE_URL`; default `https://ark.cn-beijing.volces.com/api/coding/v3` | `DeepSeek-V4-Pro`, `DeepSeek-V4-Flash` | Volcengine/Volcano Engine Ark OpenAI-compatible coding endpoint. `VOLCENGINE_MODEL` and `VOLCENGINE_ARK_MODEL` are accepted. |
| `openrouter` | `[providers.openrouter]` | `OPENROUTER_API_KEY` | `OPENROUTER_BASE_URL`; default `https://openrouter.ai/api/v1` | `deepseek/deepseek-v4-pro`, `deepseek/deepseek-v4-flash`; recent large IDs include `arcee-ai/trinity-large-thinking`, `qwen/qwen3.7-max`, `xiaomi/mimo-v2.5-pro`, `qwen/qwen3.6-35b-a3b`, `google/gemma-4-31b-it`, `z-ai/glm-5.1`, `moonshotai/kimi-k2.6` | Open-model routing layer for supported model IDs, selected explicitly by the user. |
| `xiaomi-mimo` | `[providers.xiaomi_mimo]` | `XIAOMI_MIMO_API_KEY`, `XIAOMI_API_KEY`, `MIMO_API_KEY` | `XIAOMI_MIMO_BASE_URL`, `MIMO_BASE_URL`; default `https://api.xiaomimimo.com/v1` | `mimo-v2.5-pro`, `mimo-v2.5` | Xiaomi MiMo OpenAI-compatible chat completions route. It sends `max_completion_tokens` and uses MiMo's `thinking` field for reasoning control. |
| `novita` | `[providers.novita]` | `NOVITA_API_KEY` | `NOVITA_BASE_URL`; default `https://api.novita.ai/v1` | `deepseek/deepseek-v4-pro`, `deepseek/deepseek-v4-flash` | OpenAI-compatible hosted route for DeepSeek model IDs. Use config or `CODESMITH_MODEL` for model overrides. |
| `fireworks` | `[providers.fireworks]` | `FIREWORKS_API_KEY` | `FIREWORKS_BASE_URL`; default `https://api.fireworks.ai/inference/v1` | `accounts/fireworks/models/deepseek-v4-pro` | OpenAI-compatible hosted route. Use config or `CODESMITH_MODEL` for model overrides. |
| `siliconflow` | `[providers.siliconflow]` | `SILICONFLOW_API_KEY` | `SILICONFLOW_BASE_URL`; default `https://api.siliconflow.com/v1` | `deepseek-ai/DeepSeek-V4-Pro`, `deepseek-ai/DeepSeek-V4-Flash` | OpenAI-compatible hosted route. Official docs use the `.com` endpoint; users who need the regional endpoint can set `https://api.siliconflow.cn/v1` explicitly. `SILICONFLOW_MODEL` is accepted. Reasoning aliases `deepseek-reasoner` and `deepseek-r1` map to Pro; `deepseek-chat` and `deepseek-v3` map to Flash. |
| `moonshot` | `[providers.moonshot]` | `MOONSHOT_API_KEY`, `KIMI_API_KEY` | `MOONSHOT_BASE_URL`, `KIMI_BASE_URL`; default `https://api.moonshot.ai/v1` | `kimi-k2.6`; Kimi Code path uses `kimi-for-coding` at `https://api.kimi.com/coding/v1` | Moonshot/Kimi route. `MOONSHOT_MODEL`, `KIMI_MODEL_NAME`, and `KIMI_MODEL` are accepted. `[providers.moonshot] auth_mode = "kimi_oauth"` reads Kimi CLI OAuth credentials when present. |
| `sglang` | `[providers.sglang]` | Optional `SGLANG_API_KEY` | `SGLANG_BASE_URL`; default `http://localhost:30000/v1` | `deepseek-ai/DeepSeek-V4-Pro`, `deepseek-ai/DeepSeek-V4-Flash` | Self-hosted OpenAI-compatible route. Localhost deployments commonly omit auth. `SGLANG_MODEL` is accepted. |
| `vllm` | `[providers.vllm]` | Optional `VLLM_API_KEY` | `VLLM_BASE_URL`; default `http://localhost:8000/v1` | `deepseek-ai/DeepSeek-V4-Pro`, `deepseek-ai/DeepSeek-V4-Flash` | Self-hosted vLLM OpenAI-compatible route. Localhost deployments commonly omit auth. `VLLM_MODEL` is accepted. |
| `ollama` | `[providers.ollama]` | Optional `OLLAMA_API_KEY` | `OLLAMA_BASE_URL`; default `http://localhost:11434/v1` | `deepseek-coder:1.3b`; provider-hinted custom tags pass through | Self-hosted Ollama OpenAI-compatible route. Localhost deployments commonly omit auth. `OLLAMA_MODEL` is accepted. |

### Xiaomi MiMo Notes

`xiaomi-mimo` defaults to `mimo-v2.5-pro` for long-context reasoning and coding
work, while the static registry also exposes `mimo-v2.5`. Xiaomi's current
[image-understanding guide](https://platform.xiaomimimo.com/docs/en-US/usage-guide/multimodal-understanding/image-understanding)
includes `mimo-v2.5` for image input. CodeSmith exposes image analysis through the
separate `[vision_model]` / `image_analyze` path; set that model to
`mimo-v2.5` when using MiMo for vision.

### Recent OpenRouter Large Models

OpenRouter completions and static registry rows include the April 2026 onward
large open-weight or open-labeled models verified through OpenRouter's model
metadata: `arcee-ai/trinity-large-thinking`, `qwen/qwen3.6-35b-a3b`,
`qwen/qwen3.6-27b`, `xiaomi/mimo-v2.5-pro`, `xiaomi/mimo-v2.5`,
`moonshotai/kimi-k2.6`, `z-ai/glm-5.1`, `tencent/hy3-preview`,
`google/gemma-4-31b-it`, `google/gemma-4-26b-a4b-it`, and
`nvidia/nemotron-3-nano-omni-30b-a3b-reasoning:free`. `qwen/qwen3.7-max`
is also included because it is a current user-requested large OpenRouter model,
but it is treated as a hosted Qwen model rather than documented as open-weight.

## Static Model Registry

`codesmith model list` and `codesmith model resolve` use the static registry in
`crates/agent/src/lib.rs`. This is not the same as live model listing.
Use `codesmith models` to fetch model IDs from the active API
endpoint when the endpoint supports model listing.

| Provider | Static registry entries | Tool calls | Registry reasoning flag |
| --- | --- | --- | --- |
| `deepseek` | `deepseek-v4-pro`, `deepseek-v4-flash` | yes | yes |
| `nvidia-nim` | `deepseek-ai/deepseek-v4-pro`, `deepseek-ai/deepseek-v4-flash` | yes | yes |
| `openai` | `gpt-5`, `deepseek-v4-pro`, `deepseek-v4-flash` | yes | yes |
| `atlascloud` | `deepseek-ai/deepseek-v4-flash`, `deepseek-ai/deepseek-v4-pro` | yes | yes |
| `wanjie-ark` | `deepseek-reasoner` | yes | yes |
| `volcengine` | `DeepSeek-V4-Pro`, `DeepSeek-V4-Flash` | yes | yes |
| `openrouter` | `deepseek/deepseek-v4-pro`, `deepseek/deepseek-v4-flash`, `arcee-ai/trinity-large-thinking`, `qwen/qwen3.7-max`, `xiaomi/mimo-v2.5-pro`, `xiaomi/mimo-v2.5`, `qwen/qwen3.6-35b-a3b`, `qwen/qwen3.6-27b`, `moonshotai/kimi-k2.6`, `z-ai/glm-5.1`, `tencent/hy3-preview`, `google/gemma-4-31b-it`, `google/gemma-4-26b-a4b-it`, `nvidia/nemotron-3-nano-omni-30b-a3b-reasoning:free` | yes | yes |
| `xiaomi-mimo` | `mimo-v2.5-pro`, `mimo-v2.5` | yes | yes |
| `novita` | `deepseek/deepseek-v4-pro`, `deepseek/deepseek-v4-flash` | yes | yes |
| `fireworks` | `accounts/fireworks/models/deepseek-v4-pro` | yes | yes |
| `siliconflow` | `deepseek-ai/DeepSeek-V4-Pro`, `deepseek-ai/DeepSeek-V4-Flash` | yes | yes |
| `moonshot` | `kimi-k2.6` | yes | yes |
| `sglang` | `deepseek-ai/DeepSeek-V4-Pro`, `deepseek-ai/DeepSeek-V4-Flash` | yes | yes |
| `vllm` | `deepseek-ai/DeepSeek-V4-Pro`, `deepseek-ai/DeepSeek-V4-Flash` | yes | yes |
| `ollama` | `deepseek-coder:1.3b`; custom tags pass through when provider hint is `ollama` | yes | no |

AtlasCloud keeps the same default model as the config layer and adds
provider-scoped aliases for the Pro and Flash rows. Other AtlasCloud model IDs
should still be selected through `ATLASCLOUD_MODEL`, config, or live model
listing when available.

## Capability Metadata

`codesmith doctor --json` exposes the `capability` object. It is static
metadata, not a live API probe. Current fields are:

`resolved_provider`, `resolved_model`, `context_window`, `max_output`,
`thinking_supported`, `cache_telemetry_supported`, `request_payload_mode`,
and `alias_deprecation`.

All shipped providers use the Chat Completions request payload mode except
`anthropic`, which uses the Messages request payload mode.

The windows below are what the static model-name heuristics resolve — they
cannot see through a gateway alias. A provider table (or
`[[providers.custom]]` entry) can declare the truth instead:

```toml
[providers.anthropic]
context_window = 131072                # replaces the 200,000 row for claude-*
display_model = "GLM-4.6 (BigModel)"   # what the REPL prints for this provider
```

`context_window` replaces the window in `doctor --json`, the REPL status line,
`/context`, `/tokens`, and the auto-compaction trigger, and it applies to any
model id selected on that provider. The engine resolves that same value once
and budgets its capacity preflight and compaction limits against it — the
status line and the enforced budget cannot disagree. `display_model` is
presentation only — requests, session metadata, and logs keep the real model
id.

| Provider/model class | Context window | Max output metadata | Thinking support | Cache telemetry | FIM endpoint |
| --- | --- | --- | --- | --- | --- |
| DeepSeek V4 (`deepseek-v4-pro`, `deepseek-v4-flash`) | 1,000,000 | 384,000 | yes | yes | DeepSeek beta only |
| DeepSeek compatibility aliases (`deepseek-chat`, `deepseek-reasoner`) | 1,000,000 | 384,000 | yes | yes | DeepSeek beta only |
| Anthropic (`claude-*` models) | 200,000 | 8,192 | yes (Claude 3.7 and 4-series names only) | yes | not documented in code |
| NVIDIA NIM V4 registry models | 1,000,000 | 384,000 | yes | yes | not documented in code |
| Volcengine Ark V4 model IDs | 1,000,000 | 384,000 | yes | yes | not documented in code |
| OpenRouter, Novita, Fireworks, SiliconFlow, SGLang, and vLLM V4 model IDs | 1,000,000 | 384,000 | yes | no | not documented in code |
| Xiaomi MiMo models | 1,000,000 | 128,000 | yes | no | not documented in code |
| Wanjie Ark `reasoner` / `r1` model IDs | 128,000 | 4,096 | yes | no | not documented in code |
| Generic `openai`, AtlasCloud, and Moonshot/Kimi | 128,000 | 4,096 | no in doctor capability metadata | no | not documented in code |
| Ollama | 8,192 | 4,096 | no | no | not documented in code |
| Other recognized DeepSeek model IDs | 128,000 unless the model name carries an explicit `Nk` hint | 4,096 | no unless V4/reasoner logic matches | DeepSeek/NIM only | DeepSeek beta only |

Tool-call support is tracked separately by the static `ModelRegistry` and by
the endpoint's ability to accept OpenAI-compatible `tools` payloads. A custom
OpenAI-compatible or local endpoint can still reject tool calls even if
CodeSmith can send the schema.

DeepSeek compatibility aliases `deepseek-chat` and `deepseek-reasoner` map to
`deepseek-v4-flash` capability metadata and keep resolving.

## Drift Check

Run this before changing provider IDs, provider TOML tables, static model
registry rows, or provider default strings:

```bash
python3 scripts/check-provider-registry.py
```

The check fails when:

- `docs/PROVIDERS.md` omits a canonical `ProviderKind::as_str()` ID.
- `crates/agent-runtime/src/config_types.rs` `ApiProvider::as_str()` diverges
  from `ProviderKind::as_str()`.
- The shipped-provider table omits or adds a `[providers.*]` TOML table.
- The static model registry table drifts from providers used by
  `crates/agent/src/lib.rs`.
- A provider default model or base URL constant in `crates/cli/src/config.rs`
  is not mentioned in this document.

## Planned, Not Shipped Yet

These items belong to the v0.8.47 provider-abstraction milestone or related
provider docs work, but they are not native shipped behavior in this checkout:

- A unified `Provider` trait in `codesmith-agent` that owns env precedence,
  secret resolution, base URL normalization, auth-header construction, and
  provider metadata. Those responsibilities are still split across
  `crates/config`, `crates/secrets`, `crates/cli/src/config.rs`, and the
  provider clients in `crates/providers`.
- A native Hugging Face provider such as `[providers.huggingface]`.
- Native Hugging Face auth envs such as `HF_TOKEN` or `HUGGINGFACE_API_KEY`.
- A default Hugging Face router base URL such as
  `https://router.huggingface.co/v1`.
- Hugging Face model passport metadata in the picker, including license, base
  model, context length, chat template, tool-call support, reasoning support,
  and gated/private status.

Until native Hugging Face support lands, users can only reach an explicitly
configured Hugging Face-compatible OpenAI route through the generic `openai`
provider. That is an explicit user-selected route, not built-in Hub discovery.

## Example Setup Commands

```bash
# NVIDIA NIM
codesmith auth set --provider nvidia-nim --api-key "YOUR_NVIDIA_API_KEY"
codesmith --provider nvidia-nim

# AtlasCloud
codesmith auth set --provider atlascloud --api-key "YOUR_ATLASCLOUD_API_KEY"
codesmith --provider atlascloud

# Wanjie Ark
codesmith auth set --provider wanjie-ark --api-key "YOUR_WANJIE_API_KEY"
codesmith --provider wanjie-ark --model deepseek-reasoner

# OpenRouter
codesmith auth set --provider openrouter --api-key "YOUR_OPENROUTER_API_KEY"
codesmith --provider openrouter --model deepseek/deepseek-v4-pro
codesmith --provider openrouter --model arcee-ai/trinity-large-thinking
codesmith --provider openrouter --model qwen/qwen3.7-max

# Xiaomi MiMo
codesmith auth set --provider xiaomi-mimo --api-key "YOUR_XIAOMI_KEY"
codesmith --provider xiaomi-mimo --model mimo-v2.5-pro

# Novita
codesmith auth set --provider novita --api-key "YOUR_NOVITA_API_KEY"
codesmith --provider novita --model deepseek/deepseek-v4-pro

# Fireworks
codesmith auth set --provider fireworks --api-key "YOUR_FIREWORKS_API_KEY"
codesmith --provider fireworks --model deepseek-v4-pro

# SiliconFlow
codesmith auth set --provider siliconflow --api-key "YOUR_SILICONFLOW_API_KEY"
codesmith --provider siliconflow --model deepseek-ai/DeepSeek-V4-Pro

# Generic OpenAI-compatible endpoint
codesmith auth set --provider openai --api-key "YOUR_OPENAI_COMPATIBLE_API_KEY"
OPENAI_BASE_URL="https://openai-compatible.example/v4" codesmith --provider openai --model glm-5

# Custom DeepSeek-compatible endpoint
CODESMITH_BASE_URL="https://your-provider.example/v1" \
  CODESMITH_MODEL="deepseek-ai/DeepSeek-V4-Pro" \
  codesmith --provider deepseek

# Self-hosted SGLang
SGLANG_BASE_URL="http://localhost:30000/v1" codesmith --provider sglang --model deepseek-v4-flash

# Self-hosted vLLM
VLLM_BASE_URL="http://localhost:8000/v1" codesmith --provider vllm --model deepseek-v4-flash
# Trusted LAN vLLM over HTTP
VLLM_BASE_URL="http://192.168.0.110:8000/v1" codesmith --provider vllm --model deepseek-v4-flash

# Self-hosted Ollama
ollama pull codesmith-coder:1.3b
codesmith --provider ollama --model codesmith-coder:1.3b
```
