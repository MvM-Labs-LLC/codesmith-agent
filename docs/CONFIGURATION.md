# Configuration

codesmith reads configuration from a TOML file plus environment variables.
At process startup it also loads a workspace-local `.env` file when present.
Use the tracked `.env.example` as the template; copy it to `.env`, then edit
only the provider and safety knobs you need.

## Configuration Presets — start here

New to codesmith? You only need one key. `preset` selects a progressive
tier that baselines most of the switches documented in this file:

```toml
preset = "simple"      # Pi-style minimal: 9 core tools, nothing in the background
preset = "full"        # factory default: everything stable on (20 sub-agents, LSP warnings, sandbox runtime, …)
preset = "experiment"  # everything on, including preview flags and invasive seams
```

- **Baselines, not overrides**: a tier only fills keys you left unset.
  `preset = "simple"` plus `[lsp] enabled = true` keeps LSP on. Explicit
  config, CLI flags, and env vars always win.
- **`diy`**: when any explicit key differs from the selected tier, the
  effective preset is reported as `diy` (shown in `doctor`, the startup
  log, and `/preset list`). `diy` cannot be selected — it is derived.
- `all` selects the same switches as `full`, and is the selection that
  opens the desktop UI in place of the terminal REPL. `middle` is `full`'s
  former name (renamed 2026-12-07): a config still naming it starts on
  `full`.
- Selection precedence: `--preset` (or `CODESMITH_PRESET`) > the `preset`
  key in config.toml > the last `/preset` choice persisted in
  settings.toml > `full`.
- See the governed-switch matrix with `codesmith preset show`, and the
  full tier documentation (including custom preset files) in
  [PRESETS.md](PRESETS.md). The pre-rename spellings
  (`mode` key, `--mode`, `minimal`/`balanced`/`maximal`) still
  work as deprecated aliases.

## Where It Looks

Default config path:`~/.codesmith/config.toml`

Overrides:

- CLI: `codesmith --config /path/to/config.toml`
- Env: `CODESMITH_CONFIG_PATH=/path/to/config.toml`

If both are set, `--config` wins. Environment variable overrides are applied after the file is loaded.

When the file named by `CODESMITH_CONFIG_PATH` does not exist and
`~/.codesmith/config.toml` does, that home config is loaded instead. `--config`
never falls back like this: a missing file loads defaults. The fallback only
changes what is read. Paths resolved independently of the load — the first-run
template, the workspace-trust store, `codesmith auth set` — still target the
`CODESMITH_CONFIG_PATH` file, so an interactive launch creates a file there and
a trust decision is recorded in it, not in the home config that was read.

Consolidated resolution order (highest first):

1. CLI flags (`--provider`, `--model`, `--approval-policy`, …)
2. config file values — the selected `[profiles.<name>]` profile over the
   file's top-level keys, then the per-project overlay merged on top
3. API-key fallbacks after any explicit CLI `--api-key`, by caller:
   runtime client construction (REPL, `exec`, `serve`) resolves
   `config -> env -> store`; `codesmith auth status` and the library
   runtime-options resolver probe `config -> store -> env`
4. managed config (`managed_config_path`, default
   `/etc/codesmith/managed_config.toml`), applied after user + env values
5. requirements validation (`requirements_path`, default
   `/etc/codesmith/requirements.toml`), which can reject the final result
   at startup

The base URL follows the same file-first order as the API key: CLI flag →
config file → `<PROVIDER>_BASE_URL` → built-in default. A stale
`<PROVIDER>_BASE_URL` left in the environment no longer overrides an address
written in config.toml. `CODESMITH_BASE_URL` is the exception: it still comes
before the config file, because it is the channel a launcher uses to forward
the top-level `--base-url`. A DeepSeek user who exported it in a shell keeps
having the config file's `base_url` overridden by it.

`codesmith config dump` prints the result of this whole fold for the
current workspace, secrets redacted.

`docs/schemas/config.schema.json` is a JSON Schema (draft 2020-12) of the
keys the CLI reads from `config.toml`, profiles included, generated from the
config model — point an editor's TOML schema support at it for completion and
validation. A test fails when it falls behind the model. Keys read only by
the app server (`log_level`, `[hook_sinks]`, …) and the workspace-trust
`[projects]` table are not in it.

Keys nothing reads are named, not silently dropped: when the loaded file
(top level, any table, or a `[profiles.<name>]` entry) carries a key no
part of CodeSmith reads — a typo such as `aproval_mode`, or a key a newer or
older release used — startup prints one `warning: config.toml has keys
CodeSmith does not read …` line on stderr, and `codesmith doctor` lists the
same keys (`config_unknown_keys` in `doctor --json`). The keys are ignored
and the run continues; this is a warning today, not a refusal.

### Per-project overlay

When codesmith starts in a workspace that contains a
`<workspace>/.codesmith/config.toml` file, the values declared in that
file are merged on top of the global config. The overlay is only read
after the workspace passes the startup trust boundary — the same gate
that admits the workspace `.env` file — so an untrusted clone cannot
steer initialization. Pass `--no-project-config` to skip the overlay for
one launch.

Supported keys in the project overlay (top-level fields only):

| Key | Effect |
|---|---|
| `model` | override `default_text_model` |
| `reasoning_effort` | force `"high"` / `"max"` for a complex repo |
| `approval_policy` | tighten only — see below |
| `sandbox_mode` | tighten only — see below |
| `notes_path` | keep notes in-repo |
| `personality` | per-repo voice/tone overlay (`"calm"` / `"playful"`) |
| `max_subagents` | clamp concurrency for a constrained repo (clamped to 1..=20) |
| `allow_shell` | gate shell tool access on `false` |
| `instructions` | **replaces** the user's array wholesale; `instructions = []` clears it for this repo |

`approval_policy` and `sandbox_mode` may only move in the tightening
direction: a project can turn `on-request` into `never`, or
`workspace-write` into `read-only`, but never loosen the user's setting;
`external-sandbox` is accepted only when the user config already uses it.
Non-tightening values are ignored with a stderr warning. Headless subcommands
apply the same rules to their own file reads and additionally
honour `output_mode`, `log_level`, the `[tools]` table, and per-provider
`model` overrides from the project file.

Denied at project scope: `provider`, `api_key`, `base_url`, and
`mcp_config_path` are ignored with a stderr warning. A malicious project
file could otherwise exfiltrate prompts to a look-alike endpoint by
swapping the user's credentials and target host, or point the MCP loader
at a config that spawns arbitrary stdio servers under the user's
identity. Everything else (credentials, endpoints, `custom_provider`,
telemetry, `[network]`, `[skills]`, `[lsp].servers`, `[edit]`,
`[snapshots]`, …) stays user-global. If your repo needs more, file an
issue describing the specific use case.

The `codesmith` binary uses the same config file for
provider auth and model defaults. `codesmith auth set --provider <id>` saves the
key to `~/.codesmith/config.toml`, and `codesmith --model <model>` resolves to
`CODESMITH_MODEL` for the session.

Credential lookup after any explicit CLI `--api-key` depends on the caller:
runtime client construction (REPL, `exec`, `serve`) resolves
`config -> env -> store` (a `[[providers.custom]]` route has no per-id
environment slot, so it resolves `config -> store`), while `codesmith auth
status` and the library runtime-options resolver probe
`config -> store -> env`. Run `codesmith auth status` to inspect the active
provider's config file, secret store backend, environment variable, winning
source, and last-four label without printing the key itself. The command only
probes the active provider's store entry.

For hosted, generic OpenAI-compatible, or self-hosted providers, set
`provider = "nvidia-nim"`, `"openai"`, `"atlascloud"`, `"wanjie-ark"`,
`"volcengine"`, `"openrouter"`, `"xiaomi-mimo"`, `"novita"`, `"fireworks"`,
`"siliconflow"`, `"moonshot"`, `"sglang"`, `"vllm"`, `"ollama"`, or
`"anthropic"`, or pass `codesmith --provider <name>`.
For the provider-by-provider registry, including auth variables, default base
URLs, model IDs, and capability metadata, see [PROVIDERS.md](PROVIDERS.md).
`codesmith auth set` saves provider credentials to the shared user config; the
resolved key, base URL, provider, and model are read from it at session start. Use
`codesmith auth set --provider nvidia-nim --api-key "YOUR_NVIDIA_API_KEY"` or
`codesmith auth set --provider openai --api-key "YOUR_OPENAI_COMPATIBLE_API_KEY"` or
`codesmith auth set --provider atlascloud --api-key "YOUR_ATLASCLOUD_API_KEY"` or
`codesmith auth set --provider wanjie-ark --api-key "YOUR_WANJIE_API_KEY"` or
`codesmith auth set --provider xiaomi-mimo --api-key "YOUR_XIAOMI_KEY"` or
`codesmith auth set --provider fireworks --api-key "YOUR_FIREWORKS_API_KEY"` or
`codesmith auth set --provider siliconflow --api-key "YOUR_SILICONFLOW_API_KEY"`
to save provider keys. The generic `openai` provider defaults
to `https://api.openai.com/v1`, accepts `OPENAI_BASE_URL`, and defaults to
`gpt-5`. Pointing `OPENAI_BASE_URL` at a third-party gateway requires an
explicit model (`OPENAI_MODEL`, `--model`, or `[providers.openai].model`);
without one, startup fails fast instead of sending the provider default to a
gateway that cannot serve it. `atlascloud` defaults to
`https://api.atlascloud.ai/v1`, accepts `ATLASCLOUD_BASE_URL`, and uses
`deepseek-ai/deepseek-v4-flash` as its default model. `wanjie-ark` targets
Wanjie Ark's OpenAI-compatible endpoint at
`https://maas-openapi.wanjiedata.com/api/v1`, defaults to `deepseek-reasoner`,
and passes model IDs through unchanged because Wanjie model access is
account-scoped. SGLang, vLLM, and Ollama are
self-hosted and can run without an API key by default. Ollama defaults to
`http://localhost:11434/v1` and sends model tags such as `codesmith-coder:1.3b`
or `qwen2.5-coder:7b` unchanged. Self-hosted providers and loopback custom
URLs (`localhost`, `127.0.0.1`, `[::1]`, `0.0.0.0`) do not read the secret store
unless API-key auth is explicitly requested; use an env var or config-file key
when a local server does require bearer auth.
SiliconFlow defaults to `https://api.siliconflow.com/v1`, accepts
`SILICONFLOW_BASE_URL`, and uses `deepseek-ai/DeepSeek-V4-Pro` by default.
`https://api.siliconflow.cn/v1` can still be configured explicitly when a user
needs the regional endpoint.

### Custom OpenAI-Compatible Gateways

For a third-party service that implements the OpenAI Chat Completions API, use
the built-in `openai` provider name and point its provider table at the gateway:

```toml
provider = "openai"
default_text_model = "your-model-id"

[providers.openai]
api_key = "YOUR_OPENAI_COMPATIBLE_API_KEY"
base_url = "https://your-gateway.example/v1"
```

Do not invent a custom provider name; `provider` must be one of the known
providers listed above. Put the endpoint under `[providers.openai]`, not the root
`base_url` (the root key only feeds the `deepseek` provider), so the
OpenAI-compatible provider receives it.
`default_text_model` is the model ID sent to the gateway; if you keep several
provider tables in one config, `[providers.openai].model` can be used as the
OpenAI-provider-specific override.

Two optional keys describe a gateway whose backend differs from what the model
name suggests — an alias the static tables cannot see through:

```toml
[providers.openai]
display_model = "GLM-4.6 (BigModel)"   # the name the REPL prints verbatim
context_window = 131072                # tokens the backend really accepts
```

`display_model` is presentation only: the banner, status line, `/status`, and
`/model` print that string, while the request payload, session metadata, and
logs keep the real model id. `context_window` is the one effective window: it
drives the `🧭` denominator, `/context`, `/tokens`, `doctor --json`'s
`capability.context_window`, the auto-compaction trigger, and the engine's
capacity preflight and compaction limits. Without it the window resolves in
order from the provider's capability (Anthropic 200,000, Ollama 8,192, …),
the static model-name table (any `claude-*` id, for instance, resolves to
200,000), then the 128K floor. Both keys belong to the provider, so a `/model`
switch to another id on it keeps them.

#### Custom provider registry (`[[providers.custom]]`)

When a gateway needs its own provider identity rather than borrowing
`openai`, declare it under `[[providers.custom]]` and select it with the
top-level `custom_provider` selector:

```toml
custom_provider = "my-gateway"

[[providers.custom]]
id = "my-gateway"
api_key = "YOUR_GATEWAY_KEY"
base_url = "https://gw.internal.example/v1"
model = "glm-5"
# auth_mode = "bearer"                    # optional
# http_headers = { "X-Gateway-Route" = "dev" }
# vision = true                           # optional; default false
# display_model = "GLM-4.6 (BigModel)"    # optional; printed verbatim by the REPL
# context_window = 131072                 # optional; tokens the backend really accepts
```

Rules: `id` is required and must be unique; it must not collide with a
builtin provider name — the builtin selector stays authoritative. Each
entry is self-contained (own credentials, endpoint, model, headers), and
setting `custom_provider` overrides `provider` for that process. Custom
gateways have no entry in the static vision matrix, so inline images need
an explicit `vision = true`. Individual fields can be written with
`codesmith config set providers.custom.<id>.<field> <value>`; whole-table
rewrites are not supported.

Local HTTP endpoints such as Ollama, SGLang, and vLLM are allowed by default
when they use localhost or loopback addresses. Non-local `http://` base URLs
are also accepted as-is for self-hosted or LAN runtimes (for example a vLLM
box at `http://192.168.0.110:8000/v1`) — there is no opt-in env var for
insecure HTTP. Use `https://` for internet-facing gateways.

#### Turn-executor selection (`turn_executor`)

One loop implementation drives every agent (the main turn and every
in-process sub-agent): at every turn the engine resolves the selected
factory from the turn-executor registry
(`crates/agent-runtime/src/engine/executor_composition.rs`). The top-level
selector is

```toml
turn_executor = "builtin"   # default; the production HostAgentExecutor loop
turn_executor = "rhai"      # run a mod's loop script (register_loop)
```

Sub-agents can override the loop per agent type (keys are type names, values
are the same id space):

```toml
[subagents.executors]
explore = "rhai"   # explore children run the script loop
# types without an entry run the session's turn_executor
```

The main turn always runs the session's `turn_executor` (it has no agent
type). An override applies at the CLI spawn path; a script loop's own
`spawn_child` children stay on the script loop regardless. Unknown ids fail
at the child's turn assembly with the same loud resolution error as an
unknown `turn_executor` — never at config load, because a dylib-contributed
id only becomes resolvable once its extension is loaded.

Only ids registered in the process are valid — the always-present `builtin`
and `rhai`, plus any host-registered or dylib-contributed id; the registry
exists so an alternate loop can land as a registry entry instead of a
forked engine or a second sub-agent loop. An unknown id fails loud at turn
assembly (`turn_executor: no turn executor registered for '…'` with the
registered ids and the remedy) — for a bad config value that is the first
turn, never config load, because a dylib-contributed id resolves only once
its extension is loaded; a registration that disappears mid-session fails
the same way, and a child's turn fails through its normal failed-agent
contract (nothing runs).

`"rhai"` is the script-driven loop: the turn runs the entry a mod declared
with `register_loop("main")` (see MODS.md "Writing a loop script"); every
capability call the script makes executes the host's step services, so
streaming, approval, sandbox and the event waterfalls are inherited. Its
settings live in the `[rhai_loop]` table:

```toml
[rhai_loop]
mod = "react-min"   # pin the loop-hosting mod id (default: first register_loop mod)
timeout_secs = 3600 # wall-clock budget for one turn's script execution
```

Selecting `"rhai"` with no loop mod loaded fails loud at turn assembly.
Wrapping the run from a Rust extension is the composition half,
`register_around_turn` (`docs/EXTENSIONS.md`) — wrapped around the
main turn and every sub-agent turn alike.

#### Compaction strategy selection (`[compaction] strategy`)

Auto-compaction decisions are pluggable: `"builtin"` (the default — the
compiled algorithm) or the name a mod registered with
`register_compaction_strategy` (see MODS.md "Writing a compaction
strategy"). The mod owns the pure decisions (trigger formula, how much
survives, summary directives); the host owns the effects and the immune
zone (pairing invariant, append-only storage, the summary LLM call, the
circuit breaker).

```toml
[mods]
builtin = ["compact-pi"]   # load the opt-in builtin strategy mod (by id)

[compaction]
strategy = "compact-pi"    # select it (default "builtin")
```

#### Summary model (`[compaction] summary_model`)

The summary LLM call may ride a dedicated (typically cheaper) model while
the session model drives the conversation — dsh's `summarizationModel`
posture. Unset by default (the session model summarizes). The summary
input limits are budgeted from the summary model's own context window
when it differs.

```toml
[compaction]
summary_model = "deepseek-v3.2-128k"
```

The name resolves against loaded mods at compaction time — the strategy
set is session state (mods load and reload around config), so unlike
`turn_executor` this cannot be validated at config-load time. An unknown
name is a loud per-attempt error that falls back to the builtin
algorithm: compaction is a safety mechanism; a config typo must not wedge
it. Opt-in builtin mods (behavior-changing ports: strategies,
replacements, loops) load only when `[mods] builtin` names them — an id
matching no opt-in builtin fails the startup audit loudly.


Third-party OpenAI-compatible gateways that need extra request headers can set
`http_headers = { "X-Model-Provider-Id" = "your-model-provider" }` at the top
level or under a provider table such as `[providers.deepseek]`. When configured,
codesmith sends those custom headers on model API requests. The equivalent
environment override is `CODESMITH_HTTP_HEADERS`, using comma-separated
`name=value` pairs such as
`X-Model-Provider-Id=your-model-provider,X-Gateway-Route=dev`. `Authorization`
and `Content-Type` are managed by the client and are not overridden by this
setting.

### Vision Model

CodeSmith's chat provider and `image_analyze` tool are configured separately.
The main chat path remains the selected text/tool provider; image analysis runs
through `[vision_model]` when the `vision_model` feature is enabled.

Xiaomi's current image-understanding docs include `mimo-v2.5` for image input.
To use MiMo for `image_analyze`, configure the vision model explicitly:

```toml
[features]
vision_model = true

[vision_model]
model = "mimo-v2.5"
api_key = "YOUR_XIAOMI_KEY"
base_url = "https://api.xiaomimimo.com/v1"
```

### Utility Model

`[utility_model]` designates a cheap/fast secondary LLM for background
assists so the main model's budget is spent on the actual conversation:

- Workshop large-output synthesis: tool results above the
  `large_output_threshold_tokens` threshold are condensed by this model;
  only the synthesis enters the parent context — the raw text is not kept,
  so a caller that needs it re-runs the call with `raw = true` (which
  bypasses routing)
- Auto-route classification (`/model auto` and sub-agent routing)
- Flash seam default (`[context] seam_model`, when that key is unset)

When the table is absent every assist uses the main model — behaviour is
unchanged for single-model setups.

```toml
[utility_model]
model = "deepseek-v4-flash"        # required: setting the table enables it
# provider = "openai"              # optional: defaults to the main provider
# api_key = "YOUR_API_KEY"         # optional: defaults to the main api_key
# base_url = "https://..."         # optional: defaults to the main base_url
```

Same-provider setups reuse the main client with a per-request model
override; a different `provider` builds a dedicated second client (for
example main = anthropic, utility = deepseek) and then needs its own
`api_key` — one vendor's key is never sent to another. The model id can
also be set with the `CODESMITH_UTILITY_MODEL` environment variable.

### Code Index

`[index]` configures the persistent per-workspace code index that backs the
`symbol_search` and `find_references` tools (see `docs/INDEX.md`). The
table is optional — absent means enabled with the built-in `tree-sitter`
backend for rust/python/js/ts/go, SQLite storage under
`~/.codesmith/index/<workspace>/`, and lazy incremental refresh on every
query (no file watcher):

```toml
[index]
enabled = true              # master switch (CODESMITH_INDEX_ENABLED)
refresh_budget_ms = 2000    # per-query incremental refresh budget

[index.symbols]
backend = "tree-sitter"     # backend id (CODESMITH_INDEX_SYMBOLS_BACKEND)
[index.symbols.languages]   # per-language switches, absent = enabled
python = false              # e.g. skip python
```

Setting `enabled = false` (or `[index.symbols] enabled = false`) removes
the two tools from the session catalog entirely. `[index.semantic]` exists
as a reserved seam for embedding-based search but has no built-in backend
yet — leave it disabled.

To bootstrap MCP and skills directories at their resolved paths, run `codesmith setup`.
To only scaffold MCP, run `codesmith mcp init`.

Note: setup, doctor, mcp, features, sessions, resume/fork, exec, review, eval,
auth, config, model, thread, sandbox, app-server, mcp-server, and completion
are all subcommands of the single `codesmith` binary; running `codesmith` with
no subcommand (optionally with `--prompt`) starts the interactive REPL.

### Updates

CodeSmith does not check for new releases on its own; run `codesmith update`
(or `codesmith update --check`) when you want one. `CODESMITH_RELEASE_BASE_URL`
points that command at a release mirror (see the environment variable list
below).

## Profiles

You can define multiple profiles in the same file:

```toml
api_key = "PERSONAL_KEY"
default_text_model = "deepseek-v4-pro"

[profiles.work]
api_key = "WORK_KEY"
base_url = "https://api.deepseek.com/beta"

[profiles.nvidia-nim]
provider = "nvidia-nim"
api_key = "NVIDIA_KEY"
base_url = "https://integrate.api.nvidia.com/v1"
default_text_model = "deepseek-ai/deepseek-v4-pro"

[profiles.fireworks]
provider = "fireworks"
default_text_model = "accounts/fireworks/models/deepseek-v4-pro"

[profiles.siliconflow]
provider = "siliconflow"
default_text_model = "deepseek-ai/DeepSeek-V4-Pro"

[profiles.siliconflow.providers.siliconflow]
base_url = "https://api.siliconflow.com/v1"

[profiles.openai-compatible]
provider = "openai"

[profiles.openai-compatible.providers.openai]
base_url = "https://openai-compatible.example/v4"
model = "glm-5"

[profiles.atlascloud]
provider = "atlascloud"

[profiles.atlascloud.providers.atlascloud]
base_url = "https://api.atlascloud.ai/v1"
model = "deepseek-ai/deepseek-v4-flash"

[profiles.sglang]
provider = "sglang"
base_url = "http://localhost:30000/v1"
default_text_model = "deepseek-ai/DeepSeek-V4-Pro"

[profiles.vllm]
provider = "vllm"
base_url = "http://localhost:8000/v1"
default_text_model = "deepseek-ai/DeepSeek-V4-Pro"

[profiles.ollama]
provider = "ollama"
base_url = "http://localhost:11434/v1"
default_text_model = "codesmith-coder:1.3b"
```

Select a profile with:

- CLI: `codesmith --profile work`
- Env: `CODESMITH_PROFILE=work`

If a profile is selected but missing, codesmith exits with an error listing available profiles.

## Environment Variables

Most runtime environment variables override config values. API-key variables are
fallbacks after saved config values — and so is a provider's `<PROVIDER>_BASE_URL`,
with `CODESMITH_BASE_URL` as the exception (see the resolution order above).
Runtime client construction consults the API-key variables before the credential
store (`config -> env -> store`); `auth status` and the library resolver probe the
store before the environment.

App-level variables all use the `CODESMITH_*` prefix:

- `CODESMITH_PROVIDER` —
  `deepseek|nvidia-nim|openai|atlascloud|wanjie-ark|volcengine|openrouter|xiaomi-mimo|novita|fireworks|siliconflow|moonshot|sglang|vllm|ollama|anthropic`
- `CODESMITH_MODEL` — default model for the active provider
- `CODESMITH_BASE_URL` — base URL for the active provider; read before
  config.toml (it forwards the top-level `--base-url`)

Remaining app-level variables:

- `CODESMITH_API_KEY`
- `CODESMITH_CUSTOM_PROVIDER` (selects a `[[providers.custom]]` entry by id; overrides `CODESMITH_PROVIDER`)
- `CODESMITH_AUTH_MODE` (`api_key` | `bearer` | `none` | `off` | `kimi_oauth`; mirrors the `auth_mode` config key, including its alternate spellings)
- `CODESMITH_PROFILE` (selects a `[profiles.<name>]` entry)
- `CODESMITH_PRESET` (selects a configuration preset tier; same values as the `preset` key)
- `CODESMITH_OUTPUT_MODE`
- `CODESMITH_TELEMETRY` (`1`/`true` enables local-only telemetry)
- `CODESMITH_YOLO` (`1`/`true` auto-approves every tool call)
- `CODESMITH_HTTP_HEADERS` (custom model request headers, comma-separated `name=value` pairs)
- `NVIDIA_API_KEY` or `NVIDIA_NIM_API_KEY` (preferred when provider is `nvidia-nim`; falls back to `CODESMITH_API_KEY`. `DEEPSEEK_API_KEY` is deliberately not reused — a DeepSeek-issued credential must not be sent to NVIDIA endpoints)
- `NVIDIA_NIM_BASE_URL`, `NIM_BASE_URL`, or `NVIDIA_BASE_URL`
- `NVIDIA_NIM_MODEL`
- `OPENAI_API_KEY`
- `OPENAI_BASE_URL`
- `OPENAI_MODEL`
- `ATLASCLOUD_API_KEY`
- `ATLASCLOUD_BASE_URL`
- `ATLASCLOUD_MODEL`
- `WANJIE_ARK_API_KEY`, `WANJIE_API_KEY`, or `WANJIE_MAAS_API_KEY`
- `WANJIE_ARK_BASE_URL`, `WANJIE_BASE_URL`, or `WANJIE_MAAS_BASE_URL`
- `WANJIE_ARK_MODEL`, `WANJIE_MODEL`, or `WANJIE_MAAS_MODEL`
- `VOLCENGINE_API_KEY`, `VOLCENGINE_ARK_API_KEY`, or `ARK_API_KEY`
- `VOLCENGINE_BASE_URL`, `VOLCENGINE_ARK_BASE_URL`, or `ARK_BASE_URL`
- `VOLCENGINE_MODEL` or `VOLCENGINE_ARK_MODEL`
- `OPENROUTER_API_KEY`
- `OPENROUTER_BASE_URL`
- `XIAOMI_MIMO_API_KEY`, `XIAOMI_API_KEY`, or `MIMO_API_KEY`
- `XIAOMI_MIMO_BASE_URL` or `MIMO_BASE_URL`
- `XIAOMI_MIMO_MODEL` or `MIMO_MODEL`
- `NOVITA_API_KEY`
- `NOVITA_BASE_URL`
- `FIREWORKS_API_KEY`
- `FIREWORKS_BASE_URL`
- `SILICONFLOW_API_KEY`
- `SILICONFLOW_BASE_URL`
- `SILICONFLOW_MODEL`
- `MOONSHOT_API_KEY` or `KIMI_API_KEY`
- `MOONSHOT_BASE_URL` or `KIMI_BASE_URL`
- `MOONSHOT_MODEL`, `KIMI_MODEL_NAME`, or `KIMI_MODEL`
- `SGLANG_BASE_URL`
- `SGLANG_MODEL`
- `SGLANG_API_KEY` (optional; many localhost SGLang servers do not require auth)
- `VLLM_BASE_URL`
- `VLLM_MODEL`
- `VLLM_API_KEY` (optional; many localhost vLLM servers do not require auth)
- `OLLAMA_BASE_URL`
- `OLLAMA_MODEL`
- `OLLAMA_API_KEY` (optional; many localhost Ollama servers do not require auth)
- `ANTHROPIC_API_KEY` (alias `CLAUDE_API_KEY`)
- `ANTHROPIC_BASE_URL`
- `CODESMITH_LOG_LEVEL` (`info`/`debug`/`trace` enables lightweight verbose console lines; the value is also the level of the file log under `~/.codesmith/logs/` — RUST_LOG-style directives, `info` by default, and `--verbose` raises it to `debug`. `RUST_LOG` shapes that file log only while `CODESMITH_LOG_LEVEL` is unset; `CODESMITH_FILE_LOG=off` turns it off. See `docs/OPERATIONS_RUNBOOK.md`.)
- `CODESMITH_SKILLS_DIR`
- `CODESMITH_MCP_CONFIG`
- `CODESMITH_NOTES_PATH`
- `CODESMITH_MEMORY` (`1|on|true|yes|y|enabled` turns user memory on)
- `CODESMITH_MEMORY_PATH`
- `CODESMITH_DISABLE_AUTO_MEMORY` (`1`/`true` opts out of the on-by-default user memory; highest-priority step of the memory cascade)
- `CODESMITH_SIMPLE` (`1`/`true` bare/simple mode — trims features and closes memory)
- `CODESMITH_REMOTE` / `CODESMITH_REMOTE_MEMORY_DIR` (remote mode; memory stays on only when an explicit memory dir is set)
- `CODESMITH_ALLOW_SHELL` (`1`/`true` enables)
- `CODESMITH_APPROVAL_POLICY` (`on-request|untrusted|never|auto|suggest`)
- `CODESMITH_SANDBOX_MODE` (`read-only|workspace-write|danger-full-access|external-sandbox`)
- `CODESMITH_SANDBOX_BACKEND` / `CODESMITH_SANDBOX_URL` / `CODESMITH_SANDBOX_API_KEY`
  (external sandbox backend: `none` | `opensandbox`; URL defaults to
  `http://localhost:8080`, key is sent as a Bearer token)
- `CODESMITH_SANDBOX_ENABLED`, `CODESMITH_SANDBOX_FAIL_IF_UNAVAILABLE`,
  `CODESMITH_SANDBOX_ENABLED_PLATFORMS`, `CODESMITH_SANDBOX_EXCLUDED_COMMANDS`,
  `CODESMITH_AUTO_ALLOW_BASH_IF_SANDBOXED`, `CODESMITH_PREFER_BWRAP`
  (field-level overrides of the `[sandbox]` table; see [SANDBOX.md](SANDBOX.md))
- `CODESMITH_SEARCH_PROVIDER` / `CODESMITH_SEARCH_API_KEY` (override the
  `[search]` table)
- `CODESMITH_CORS_ORIGINS` (comma-separated extra CORS origins for
  `serve --http`; between `--cors-origin` and `[runtime_api].cors_origins`)
- `CODESMITH_PROVIDERS_MANIFEST` (override the bundled `providers.toml`
  manifest path)
- `CODESMITH_MANAGED_CONFIG_PATH`
- `CODESMITH_REQUIREMENTS_PATH`
- `CODESMITH_MAX_SUBAGENTS` (clamped to `1..=20`)
- `CODESMITH_TASKS_DIR` (runtime task queue/artifact storage, default
  `~/.codesmith/tasks`; state written under `~/.codesmith/.codesmith/` by
  v0.10–v0.12 (`snapshots/`, `tasks/`, `clipboard-images/`) moves up to
  `~/.codesmith/` at the next start — to the default location;
  `CODESMITH_TASKS_DIR` is not consulted)
- `CODESMITH_HOME` (override the base data directory; defaults to `~/.codesmith`)
- `CODESMITH_RELEASE_BASE_URL` (release asset mirror used by `codesmith update`)
- `CODESMITH_AUTOMATIONS_DIR` (override the automations storage directory; uses
  `~/.codesmith/automations` by default)
- `CODESMITH_CAPACITY_ENABLED`
- `CODESMITH_CAPACITY_LOW_RISK_MAX`
- `CODESMITH_CAPACITY_MEDIUM_RISK_MAX`
- `CODESMITH_CAPACITY_SEVERE_MIN_SLACK`
- `CODESMITH_CAPACITY_SEVERE_VIOLATION_RATIO`
- `CODESMITH_CAPACITY_REFRESH_COOLDOWN_TURNS`
- `CODESMITH_CAPACITY_REPLAN_COOLDOWN_TURNS`
- `CODESMITH_CAPACITY_MAX_REPLAY_PER_TURN`
- `CODESMITH_CAPACITY_MIN_TURNS_BEFORE_GUARDRAIL`
- `CODESMITH_CAPACITY_PROFILE_WINDOW`
- `CODESMITH_CAPACITY_PRIOR_CHAT`
- `CODESMITH_CAPACITY_PRIOR_REASONER`
- `CODESMITH_CAPACITY_PRIOR_V4_PRO`
- `CODESMITH_CAPACITY_PRIOR_V4_FLASH`
- `CODESMITH_CAPACITY_PRIOR_FALLBACK`
- `SSL_CERT_FILE` — corporate-proxy / TLS-inspecting MITM users
  point this at a PEM bundle (or single DER cert) and the cert(s)
  get added alongside the platform's system trust store. Failures
  log a warning and continue — the existing system roots still
  apply.

### Instruction sources (`instructions = [...]`)

Add a list of additional system-prompt sources that get
concatenated, in declared order, alongside the auto-loaded
`AGENTS.md`:

```toml
instructions = [
    "./AGENTS.md",
    "~/.codesmith/global.md",
    "~/team/agents-shared.md",
]
```

Rules:

- Paths run through `expand_path` so `~` and env vars work.
- Each file is capped at 100 KiB; oversized files are
  truncated with a `[…elided]` marker rather than skipped.
- Missing files are skipped with a tracing warning so a stale
  entry doesn't fail the launch.
- Project config (`<workspace>/.codesmith/config.toml`)
  **replaces** the user array wholesale rather than merging.
  If you want both, list `~/global.md` inside the project
  array. Set `instructions = []` in the project to clear the
  user list for that repo.

### System prompt customization

The system prompt is assembled from composable layers: tool
taxonomy → the CodeSmith constitution (`base.md`) → a
personality overlay → mode delta → approval policy, plus
runtime sections (project context, skills, environment,
instructions, memory). Three of those layers are user-tunable
from `config.toml`, ordered here from safest to most invasive:

```toml
# Voice and tone overlay: "calm" (default) or "playful".
# Presentation-only — it changes how the agent speaks, never
# what it does. Case-insensitive; invalid values fail startup
# validation. Project config may override it.
personality = "calm"

# Additional prompt sections appended after the assembled
# prompt. Entries are file paths (~ and env vars expanded),
# rendered in declared order.
append_system_prompt = ["~/.codesmith/extra-prompt.md"]

# Full system prompt override. Inline `system_prompt` wins over
# `system_prompt_file`. Replaces the built-in prompt entirely —
# append sections are still rendered after it.
# system_prompt = "You are a release engineering assistant..."
# system_prompt_file = "~/.codesmith/prompt.md"
```

Prefer `instructions = [...]` and `append_system_prompt` over
the full override: they keep the constitution (truthfulness,
verification discipline, tool-use mandate), the tool taxonomy,
and the mode/approval layers intact. Setting `system_prompt` /
`system_prompt_file` discards all of that, so the model loses
its grounding — only use it when you truly need a from-scratch
persona. Run `/system` (or `/xitong`) inside the REPL to inspect
the final assembled prompt and confirm your layers took
effect.

The exec-mode CLI also accepts one-shot equivalents:
`--system-prompt` / `--system-prompt-file` and
`--append-system-prompt` / `--append-system-prompt-file`. CLI
inline values win over file values, which win over config.

### `/hooks` listing

Run `/hooks` (or `/hooks list`) inside the REPL to see every
configured lifecycle hook grouped by event, including each
hook's name, command preview, timeout, and condition. The
`[hooks].enabled` flag's state is shown at the top so it's
obvious when hooks are globally suppressed. Hooks are
configured under `[[hooks.hooks]]` entries — see
[docs/HOOKS.md](HOOKS.md) for the full schema, event list,
conditions, and I/O contracts.

### Mutable `message_submit` hooks

`message_submit` hooks run before a submitted message is added to
history or sent to the model. Unlike observer-only lifecycle hooks,
non-background `message_submit` hooks can replace or block the
submitted text.

```toml
[[hooks.hooks]]
event = "message_submit"
command = "~/.codesmith/hooks/inject-context.sh"
timeout_secs = 2
continue_on_error = true
```

The hook receives JSON on stdin:

```json
{
  "event": "message_submit",
  "text": "original user text",
  "session_id": "sess_12345678",
  "workspace": "/path/to/workspace",
  "mode": "agent",
  "model": "deepseek-chat",
  "total_tokens": 1234
}
```

If the hook exits `0` and prints JSON with a non-empty string `text` field,
that value replaces the submitted text:

```json
{ "text": "replacement user text" }
```

Exit `0` with empty stdout, or stdout JSON without `text`, leaves
the current text unchanged. A JSON `text` field must not be empty;
`{"text":""}` is treated as invalid stdout and ignored. Exit `2`
blocks the submission before the turn starts; a `reason` field,
stderr, or stdout can provide the status message shown in the REPL.
Other non-zero exits follow the hook's `continue_on_error` setting.
Timeouts and spawn failures are also surfaced as transient REPL status
messages when `continue_on_error = true` lets submission continue.

Multiple `message_submit` hooks run in config order, and each hook
receives the text produced by the previous hook. Hooks marked
`background = true` are observer-only and cannot transform or block
the message. Existing environment variables remain available.
`shell_env` hooks keep their existing `KEY=VALUE` stdout contract;
the JSON stdout contract applies only to `message_submit`.

The `session_id` field (and the `CODESMITH_SESSION_ID` env var) carries an
**ephemeral** per-construction telemetry id — it changes on every session
start and does not correlate across restarts. For cross-restart correlation
(resume, capacity-memory continuity), use `CODESMITH_THREAD_ID`, which carries
the persistent thread id and is also provided as a `thread_id` field in
structured hook payloads.

### Composer stash (`/stash`)

The composer stash (Ctrl+S parking to
`~/.codesmith/composer_stash.jsonl`, `/stash list`/`pop`/`clear`) was a
ratatui-composer feature and was removed with the TUI in v0.9.0. In the
line-based REPL, `/stash` prints a notice that there is no line-mode
equivalent yet.

## Settings File (Persistent UI Preferences)

codesmith also stores user preferences in:

- `~/.config/deepseek/settings.toml`

Notable settings include `auto_compact` (default `true`, provider-neutral):
near the active model limit the transcript is replacement-compacted
automatically. The trigger is derived from the one effective context window
and is capped below what the engine's capacity preflight lets through — the
window minus the reserved turn output, the headroom and a 13K-token buffer,
divided by the conservative estimator's 3/2 — so clean auto-compaction
fires before the forced emergency path on every window size (a 1M window
triggers at 482,554 tokens and 500K at 149,221; 128K keeps its tightened
63,333). Set `auto_compact = off`
for cache-first workflows that need the stable message prefix preserved;
manual `/compact` always remains available. You can inspect or update these
from the REPL with `/settings` and `/config` (interactive editor).

Common settings keys:

The line-based REPL renders with your terminal's own colors; `theme` and
`prompt_color` only pick the accent, and `[status_icons]` picks the four
segment glyphs.

- `theme` (`terminal`, `system`, `dark`, `light`, `grayscale`,
  `catppuccin-mocha`, `tokyo-night`, `dracula`, `gruvbox-dark`, `claude`,
  `matrix`, `solarized-light`; default `terminal`): `terminal` paints no
  background of its own — surfaces use the terminal's default colors and
  accents are ANSI named colors, so the UI inherits whatever palette the
  terminal is running (Solarized, Nord, custom schemes, …) just like CLI
  output. `system` follows terminal background detection (`COLORFGBG`, then
  macOS appearance), `dark`/`light` use the built-in
  palettes, `grayscale` is the low-opinion black/white theme, and the named
  community presets apply across the UI. Aliases such as `mono`,
  `black-white`, `tokyonight`, and `gruvbox` are accepted.
- `[status_icons]` (table; defaults are the built-in emoji): the glyph
  prefixed to four status-line segments — `context` (`🧭`, the context-window
  percent), `mode` (`🚥`, the run mode), `agents` (`🤖`, the running sub-agent
  count), and `effort` (`🧠`, the reasoning tier). Any short string works
  (e.g. `ctx` or `[ctx]` on a terminal without emoji), and an empty string
  hides the glyph. The rest of the line — state dot, labels, `│` separators,
  `v` version, and `❯` prompt — is fixed. Set live with
  `/config status_icons.<slot> <value>` (add `--save` to persist; `off`
  hides), or edit the file and restart.
- `[sandbox] auto_allow` (array of shell command prefixes, default empty):
  commands that never prompt for approval. Read at startup and applied as
  approval grants for the session, so editing the list takes effect on the
  next start; `/permissions` shows what is in force and `/permissions allow`
  writes a grant into `~/.codesmith/approvals.toml` instead. Entries match
  by the arity dictionary (`"git status"` covers `git status -s`, not
  `git push`).
- `auto_compact` (on/off, default on)
- `mention_menu_limit` (integer, default `128`): maximum number of
  `@`-mention completion candidates kept from the workspace index. The `Tab`
  candidate list pages through them by terminal height.
- `mention_walk_depth` (integer, default `6`): maximum workspace depth for
  the `@`-mention completion walk. Set to `0` for unlimited depth in deeply
  nested workspaces; keep the default in very large repos unless needed. The
  walk respects `.gitignore`, skips hidden files, and is cached for 10 s, so
  a file created a moment ago completes after the next rebuild.
- `show_thinking` (on/off)
- `is_simple` (on/off, default off): answer in maximum-compression "simple"
  (caveman) conversation style — short sentences, no filler or pleasantries —
  while code, commands, and error messages stay byte-exact and the user's
  language is preserved. Security warnings and destructive-operation notices
  automatically switch back to full clarity. Toggle via `/config is_simple on`;
  applies from the next turn.
- `locale` (`auto`, `en`, `zh-Hans`, `zh-Hant`, `hi`, `es-419`; default `auto`): UI chrome
  locale. `auto` checks `LC_ALL`, `LC_MESSAGES`, then `LANG`; unsupported or
  missing locales fall back to English. The runtime also exposes the resolved
  locale in the system prompt as the fallback natural language for V4 reasoning
  and replies when the latest user message is ambiguous. Clear user language
  still takes priority; Chinese turns should produce Chinese `reasoning_content`
  and Chinese final replies even when the resolved locale is English.
- `default_mode` (agent, plan, yolo; legacy `normal` is accepted and normalized to `agent`)
- `max_input_history` (number of submitted input history entries to save,
  default `500`). History is kept **per workspace**
  (`~/.codesmith/history/<workspace>`); while that file has no entry, the
  three older `$HOME/history` layouts are read as a fallback — the
  per-workspace file from before the move, the pre-FNV key, then the single
  shared file `~/history` from before per-workspace history — and those old
  files are never moved or deleted.
- `respond_to_shell_commands` (on/off, default on): whether a `!command` line
  (shell mode) starts a turn that answers from the command's output. `off`
  records the run in the transcript without asking the model about it.
- `prompt_color` (one of `red`, `blue`, `green`, `yellow`, `purple`,
  `orange`, `pink`, `cyan`; unset by default): the prompt bar's color,
  overriding the theme accent. Set with `/color <name>`, cleared with
  `/color default`.
- `statusline_command` (shell command, unset by default): its first stdout
  line is appended to the status line, refreshed at most once every 5
  seconds, killed after 1.5 s. It runs **unsandboxed and unasked**, because
  it is your own command — the same rule shell mode follows. Set with
  `/statusline <command>`, cleared with `/statusline off`.
- `composer_vim_mode` (`normal`, `vim`; default `normal`): `vim` switches the
  prompt to vi keys. Set with `/config editor_mode vim`; the switch applies at
  the next prompt (the prompt is rebuilt).
- `default_model` (model name override)

### Companion files

- `providers.toml` — the bundled builtin-provider manifest (one entry per
  provider: id, backend, base URL, default model), read once per
  process. Override its path with `CODESMITH_PROVIDERS_MANIFEST` to test
  an alternate registry.

Only `agent`, `plan`, and `yolo` are visible modes in the UI. Switch between
them with `/mode` (or the `/yolo` shortcut). For compatibility, older
settings files with `default_mode = "normal"` still load as `agent`.

Localization scope is tracked in [LOCALIZATION.md](LOCALIZATION.md). The v0.7.6
core pack covers high-visibility UI chrome only; provider/tool schemas,
personality prompts, and full documentation remain English unless explicitly
translated later.

### Token Quantities and Drivers

DeepSeek V4 prefix caching makes token labels matter. These quantities are kept
separate:

| Quantity | Meaning | Allowed to drive |
|---|---|---|
| Active request input estimate | Conservative estimate of the next request's live system prompt and transcript payload. | Header/footer context percent, hard-cycle trigger, opt-in Flash seam trigger, and emergency overflow preflight. |
| Reserved response headroom | The internal turn budget plus safety headroom. v0.8.16 keeps normal turns at `262144` reserved output tokens and adds `1024` safety tokens for context-window checks, even though V4 capability metadata reports the official `384000` max output. | Hard-cycle and emergency overflow budget checks only, as one term of the per-model input budget described below. |
| Cumulative API usage | Provider-reported input plus output tokens summed across completed API calls; multi-tool turns may count the same stable prefix more than once. | Session usage and approximate cost telemetry only. |
| Prompt cache hit/miss | Provider cache telemetry for the most recent call when available. | Cache-hit display and cost estimation only; never compaction, seam, or cycle triggers. |
| Context percent | Active request input estimate divided by the model context window. | Display only; it mirrors the active-input basis used by context safeguards. |
| Cost estimate | Approximate spend from provider usage and configured DeepSeek rates. | Display only. |

For the default V4 path, hard cycles fire when active input reaches the smaller
of the configured cycle threshold (`768000`) and the model's input budget. That
budget — `context_input_budget_for_provider`, shared with the emergency overflow
preflight — is the context window minus the response reserve: the full `262144`
plus `1024` headroom on windows at or above 500K, and the model's effective
output cap plus headroom on smaller windows, where reserving the full V4-class
budget would leave nothing (or a zero floor that fires every turn). Replacement
compaction is on by default (`auto_compact = true`,
provider-neutral), the Flash seam manager remains opt-in (`[context].enabled = false`),
and the capacity controller remains disabled unless configured.

## Key Reference

### Core keys (used by the REPL/engine)

- `provider` (string, optional): `deepseek` (default), `nvidia-nim`, `openai`, `atlascloud`, `wanjie-ark`, `openrouter`, `xiaomi-mimo`, `novita`, `fireworks`, `siliconflow`, `moonshot`, `sglang`, `vllm`, `ollama`, `volcengine`, or `anthropic`. `volcengine` targets Volcengine Ark's OpenAI-compatible endpoint (env aliases `VOLCENGINE_API_KEY` / `VOLCENGINE_ARK_API_KEY` / `ARK_API_KEY`); `anthropic` targets the Anthropic Messages API (env aliases `ANTHROPIC_API_KEY` / `CLAUDE_API_KEY`). Legacy `deepseek-cn` configs are still accepted as an alias for `deepseek`; DeepSeek uses the same official host [`https://api.deepseek.com`](https://api-docs.deepseek.com/) worldwide. `nvidia-nim` targets NVIDIA's NIM-hosted DeepSeek endpoints through `https://integrate.api.nvidia.com/v1`; `openai` targets a generic OpenAI-compatible endpoint, defaulting to `https://api.openai.com/v1`; `atlascloud` targets AtlasCloud's OpenAI-compatible endpoint at `https://api.atlascloud.ai/v1`; `wanjie-ark` targets Wanjie Ark's OpenAI-compatible endpoint at `https://maas-openapi.wanjiedata.com/api/v1`; `openrouter` targets `https://openrouter.ai/api/v1`; `xiaomi-mimo` targets Xiaomi MiMo's OpenAI-compatible endpoint at `https://api.xiaomimimo.com/v1`; `novita` targets `https://api.novita.ai/v1`; `fireworks` targets `https://api.fireworks.ai/inference/v1`; `siliconflow` targets SiliconFlow, defaulting to `https://api.siliconflow.com/v1`; `moonshot` targets Moonshot/Kimi, defaulting to `https://api.moonshot.ai/v1`; `sglang` targets a self-hosted OpenAI-compatible endpoint, defaulting to `http://localhost:30000/v1`; `vllm` targets a self-hosted vLLM OpenAI-compatible endpoint, defaulting to `http://localhost:8000/v1`; `ollama` targets Ollama's OpenAI-compatible endpoint, defaulting to `http://localhost:11434/v1`.
- `custom_provider` (string, optional): id of a `[[providers.custom]]`
  entry. When set, it overrides `provider` and routes the session through
  that self-contained gateway definition — see
  [Custom provider registry](#custom-provider-registry-providerscustom).
- `api_key` (string, required for hosted providers): must be non-empty for DeepSeek/hosted providers (or set the provider API key env var). Self-hosted SGLang, vLLM, and Ollama can omit it.
- `auth_mode` (string, optional): authentication style for the active
  provider. `api_key` / `api-key` / `apikey` / `bearer` / `bearer-token`
  forces key-bearing auth even for loopback endpoints; `none` / `off` /
  `disabled` / `no_auth` / `anonymous` disables it; `kimi` / `kimi_oauth` /
  `kimi_cli` / `oauth` switches Moonshot/Kimi to OAuth instead of a static key.
  Unset keeps the provider default — self-hosted and loopback endpoints
  skip the secret store unless a key is explicitly requested. Per-provider
  tables (`[providers.<name>].auth_mode`) accept the same values, and
  `CODESMITH_AUTH_MODE` overrides from the environment.
- `base_url` (string, optional): defaults to `https://api.deepseek.com/beta` for DeepSeek's OpenAI-compatible Chat Completions API, including legacy `provider = "deepseek-cn"` configs. Other defaults are `https://integrate.api.nvidia.com/v1` for `nvidia-nim`, `https://api.openai.com/v1` for `openai`, `https://api.atlascloud.ai/v1` for `atlascloud`, `https://maas-openapi.wanjiedata.com/api/v1` for `wanjie-ark`, `https://openrouter.ai/api/v1` for `openrouter`, `https://api.xiaomimimo.com/v1` for `xiaomi-mimo`, `https://api.novita.ai/v1` for `novita`, `https://api.fireworks.ai/inference/v1` for `fireworks`, `https://api.siliconflow.com/v1` for `siliconflow`, `https://api.moonshot.ai/v1` for `moonshot`, `http://localhost:30000/v1` for `sglang`, `http://localhost:8000/v1` for `vllm`, and `http://localhost:11434/v1` for `ollama`. Set `https://api.deepseek.com` or `https://api.deepseek.com/v1` explicitly to opt out of DeepSeek beta features.
- `default_text_model` (string, optional): defaults to `deepseek-v4-pro` for DeepSeek, `gpt-5` for `openai`, and `deepseek-v4-pro` as the generic fallback for `[[providers.custom]]` entries (an `openai` provider with a custom `base_url` and no explicit model fails startup instead), `deepseek-ai/deepseek-v4-pro` for NVIDIA NIM, `deepseek-ai/deepseek-v4-flash` for AtlasCloud, `deepseek-reasoner` for Wanjie Ark, `deepseek/deepseek-v4-pro` for OpenRouter and Novita, `mimo-v2.5-pro` for Xiaomi MiMo, `accounts/fireworks/models/deepseek-v4-pro` for Fireworks, `deepseek-ai/DeepSeek-V4-Pro` for SiliconFlow, `kimi-k2.6` for Moonshot, `deepseek-ai/DeepSeek-V4-Pro` for SGLang/vLLM, and `deepseek-coder:1.3b` for Ollama. Current public DeepSeek IDs are `deepseek-v4-pro` and `deepseek-v4-flash`, both with 1M context windows, 384K max output, and thinking mode enabled by default. `deepseek-chat` and `deepseek-reasoner` are compatibility aliases for `deepseek-v4-flash`; SiliconFlow maps `deepseek-reasoner` and `deepseek-r1` to its Pro model while `deepseek-chat` and `deepseek-v3` map to Flash. Provider-specific mappings translate `deepseek-v4-pro` / `deepseek-v4-flash` to each provider's model ID where supported. OpenRouter also recognizes recent large IDs such as `arcee-ai/trinity-large-thinking`, `qwen/qwen3.7-max`, `xiaomi/mimo-v2.5-pro`, `qwen/qwen3.6-35b-a3b`, `google/gemma-4-31b-it`, and `moonshotai/kimi-k2.6`. Generic `openai`, `atlascloud`, `wanjie-ark`, `xiaomi-mimo`, and Ollama model IDs are passed through unchanged. OpenRouter and SiliconFlow provider configs with a custom `base_url` also preserve explicit model values, which lets OpenAI-compatible gateways accept bare model IDs. Use `/models` or `codesmith models` to discover live IDs from your configured endpoint. `CODESMITH_MODEL` overrides this for a single process.
- `model` (string, optional): generic model override slot consumed by the
  project overlay; its environment equivalent is `CODESMITH_MODEL`. Prefer
  the explicit
  `default_text_model` or `[providers.<name>].model` slots in hand-written
  configs.
- `output_mode` / `log_level` (string, optional): output and
  logging knobs stored in the same file; the runtime reads them from the
  environment (`CODESMITH_OUTPUT_MODE`, `CODESMITH_LOG_LEVEL`).
  Both are project-overlay-safe (a repo may set them).
- `strict_tool_mode` (bool, optional): when `true`, sends
  `tool_choice: "required"` and opts compatible function schemas into the
  DeepSeek beta strict mode. Schemas with root alternatives stay
  non-strict so optional/one-of tool semantics are unchanged.
- `reasoning_effort` (string, optional): `off`, `low`, `medium`, `high`, `max`, or `auto`; defaults to the configured UI tier. DeepSeek Platform receives top-level `thinking` / `reasoning_effort` fields. NVIDIA NIM receives equivalent settings through `chat_template_kwargs`.
- `allow_shell` (bool, optional): defaults to `false` — shell execution must
  be opted into explicitly.
- `telemetry` (bool, optional, default `false`): opt-in **local-only** telemetry. When `true`, capacity-decision analytics events are written to `~/.codesmith/telemetry/events.jsonl` after the workspace trust boundary passes. Never networked; the sink queues in-memory pre-trust and attaches (writes) only post-trust, so no workspace-controlled data reaches disk before consent. Events carry an ephemeral per-session id, not the durable thread id.
- `telemetry_otlp` (table, optional): opt-in OTLP/HTTP export — the networked
  counterpart of the local sink. Absent table (or empty `url`) means the
  exporter is never constructed: zero network while off is a tested contract.

  ```toml
  [telemetry_otlp]
  url = "https://collector.example.com:4318"  # collector base; required
  events = true       # events channel (capacity decisions…); default true
  session_log = false # byte-capped per-turn session summaries; default false
  ```

  Records are OTLP/HTTP-JSON logs (`<url>/v1/logs`), one POST per record,
  fire-and-forget (failed exports are dropped, never retried). The
  session-log channel is byte-capped (256 KiB per process); records past the
  budget are dropped whole. Exports start only after the workspace trust
  boundary passes — pre-trust records queue bounded in memory. Every record
  carries a stable **anonymous install id** (`~/.codesmith/anonymous-id`, a
  random UUID minted once): it groups records per install at the collector,
  is read only by the exporter, and never enters a model request, session
  file, or prompt. See `docs/OPERATIONS_RUNBOOK.md` for collector-side
  expectations.
- `approval_policy` (string, optional): `on-request`, `untrusted`, `never`, `auto`, or `suggest`. Runtime `approval_mode` editing in `/config` also accepts `on-request` and `untrusted` aliases.
- `yolo` (bool, optional, default `false`): YOLO mode — auto-approve every
  tool call for the session. Equivalent to `--yolo` on the CLI or
  `CODESMITH_YOLO=1` in the environment.
- `preset` (string, optional): configuration preset tier activated at
  startup (`simple`, `full`, `experiment`, or a custom
  preset from `~/.codesmith/presets/*.toml`; `all` selects the same
  switches as `full`, and `middle` — the tier's name until 2026-12-07 —
  still resolves to it). Defaults to `full` when
  unset. Preset values are baselines — explicit keys always win; deviations
  report the effective preset as `diy`. The `--preset` CLI flag (or
  `CODESMITH_PRESET`) wins over this key. A preset bundles an app mode,
  reasoning effort, memory level, tool include/exclude lists, feature
  overrides, and resource-switch baselines — see [PRESETS.md](PRESETS.md).
  The legacy `mode` key is still accepted as a deprecated alias (and
  `minimal`/`balanced`/`maximal` map to `simple`/`full`/`all`).
- `sandbox_mode` (string, optional): `read-only`, `workspace-write`, `danger-full-access`, `external-sandbox`.
  Platform support is not identical. macOS uses Seatbelt for policy
  enforcement. Linux selects bubblewrap whenever the `bubblewrap`
  package is installed (the `prefer_bwrap` key is deprecated and
  ignored), falling back to the enforcing Landlock backend otherwise
  (kernel 5.13+, filesystem-only — see [SANDBOX.md](SANDBOX.md)). Windows does
  not currently advertise an OS
  sandbox; the planned Windows helper contract starts with process-tree
  containment only and must not be described as read-only filesystem isolation,
  workspace-write enforcement, network blocking, registry isolation, or
  AppContainer isolation until those are implemented — until then a
  sandbox-demanding policy on Windows is refused (`SANDBOX_UNAVAILABLE`)
  under the default fail-closed posture. Advanced sandbox controls
  can be set under `[sandbox]`: `enabled`, `fail_if_unavailable`
  (default `true` — refuse when a sandbox-demanding policy cannot be
  enforced; `false` runs unconfined as a degraded, explicitly-opted-out
  fallback),
  `enabled_platforms`, `excluded_commands`, `auto_allow_bash_if_sandboxed`,
  plus `[sandbox.filesystem]` and `[sandbox.network]` tables
  (`prefer_bwrap` is deprecated and ignored).
  Shell results report both requested and effective sandbox metadata so fallback
  behavior is explicit.
- `sandbox_backend` / `sandbox_url` / `sandbox_api_key` (optional):
  replaced-world sandbox backend — replaces local execution entirely.
  `sandbox_backend` is `none` (default), `docker`, `gvisor` (alias
  `runsc`), `firecracker` (alias `kata-fc`), `gondolin` (QEMU
  microVMs, host-allowlist egress), or `opensandbox`. The
  container family (`docker`/`gvisor`/`firecracker`) runs every command
  through the docker CLI with policy-compiled mounts and supports
  background tasks; `opensandbox` routes commands through
  `POST {sandbox_url}/v1/sandbox/run` (default `http://localhost:8080`)
  with `sandbox_api_key` as the Bearer token (one-shot, no background
  tasks). The backend's startup probe (daemon, runtime, image) runs at
  engine build and fails loud. Container image override:
  `[sandbox.docker] image` (default `ubuntu:24.04`; must exist locally
  and contain `bash` — never auto-pulled). Environment equivalents:
  `CODESMITH_SANDBOX_BACKEND` / `CODESMITH_SANDBOX_URL` /
  `CODESMITH_SANDBOX_API_KEY`. See [SANDBOX.md](SANDBOX.md).
- `managed_config_path` (string, optional): managed config file loaded after user/env config.
- `requirements_path` (string, optional): requirements file used to enforce allowed approval/sandbox values.
  A path set here that names no file fails startup with `requirements file not found: …`
  (`managed config file not found: …` for `managed_config_path`): a configured file is
  never silently skipped. The built-in default being absent enforces nothing.
- `max_subagents` (int, optional): defaults to `10` and is clamped to `1..=20`.
- `stream_idle_timeout_secs` (int, optional, default `120`): streaming idle
  watchdog — the maximum silence between two consecutive stream events
  before the stream is declared silently stalled and aborted into the
  transparent-retry path. `0` disables the watchdog; other values are
  clamped to `10..=3600`.
- `stream_idle_retry_increment_secs` (int, optional, default `30`): per-retry
  widening of the watchdog window, so a provider silence gap longer than
  the base window does not kill every retry in the same silent stretch.
  `0` keeps the window fixed; values are clamped to `0..=600`.
- `[verification] result_claims` (bool, optional, default `true`): result
  claim verifier (P3-8) — when a completed turn's final assistant message
  asserts "tests pass" / "build succeeds" (Chinese or English), the engine
  re-runs the verification-class command the model itself executed during
  that turn (foreground `exec_shell` calls starting with a known test/build
  prefix — `cargo test`, `npm test`, `pytest`, `cargo build`, … — and
  `run_tests` calls) and compares the claim against the exit code. The
  four-element verdict (verdict / dimension / evidence / failure_type) is
  appended to the conversation as an internal runtime event before the
  next request, so the model must reconcile a mismatch, and surfaced as a
  status toast. A claim with no verification command behind it is reported
  as `unsubstantiated`. The re-run replays the verification command the
  model already sent through the same sandbox/network policy —
  `exec_shell` calls verbatim (same command, cwd, timeout), `run_tests`
  claims as the equivalent reconstructed `cargo test` invocation — and it
  grants no authority the turn did not already have: the replay input is
  re-checked against the approval policy (skipped as a `verify-error`
  when it no longer classifies as auto-approved), bracketed with the
  same tool start/end events, and aborts with the session cancel token.
  The replay is also duration-bounded: when the original execution ran
  longer than two minutes, the re-run is skipped as a `verify-error`
  (re-running a slow suite would double its wall-clock before the next
  request). `false` restores the pre-P3-8 behavior of trusting the claim.
- `[doctor] llm_fallback` (bool, optional, default `false`): the
  `codesmith doctor` LLM fallback layer (P3-8 step 2). `doctor` is a
  local diagnostics command, so the advisory network send (and its
  token cost) is opt-in: set `true` to enable it. When enabled, after
  the deterministic checks complete, any collected warnings/errors are
  handed to one advisory LLM call — the `[utility_model]` when
  configured, else the main client — together with environment context
  (OS, provider, base_url, and model of the configured API target).
  Doctor prints an explicit notice naming the endpoint before sending,
  and finding details are redacted (`~` replaces home-directory
  prefixes). The call proposes root causes (preferring explanations
  that connect multiple findings) and one concrete next action per
  finding, skipping findings whose built-in hint already covers them.
  The section renders after "All checks complete!", is explicitly
  advisory (deterministic results take precedence), and the model never
  executes anything. Skip conditions (no resolvable client, empty
  response, transport error, 30s timeout) degrade to a quiet `·` line;
  `--json` mode adds no live calls. `false` (or unset) keeps doctor
  fully deterministic.
- `subagents.*` (optional): per-role/type model defaults for `agent_open` and
  related persistent sub-agent sessions. Explicit tool `model` values win, then role/type
  overrides, then the parent runtime model. Supported convenience keys are
  `default_model`, `worker_model`, `explorer_model`, `awaiter_model`,
  `review_model`, `custom_model`, `max_concurrent`, `api_timeout_secs`,
  `inherit_full_registry`, and `external_provider`. The
  `[subagents] max_concurrent` value overrides top-level `max_subagents` and is
  also clamped to `1..=20`; `[subagents] api_timeout_secs` is the idle
  watchdog window for a sub-agent's model streams (a stream silent this long
  is retried, then fails the child) and is clamped to `1..=1800`, with `0` or
  unset keeping the 120 second default.
  `[subagents] inherit_full_registry` (bool, optional, default `false`)
  controls child-permission narrowing (`restrictToSubset`): when `false`, a
  sub-agent's tool surface is a subset of its parent's effective tools —
  children can never call a tool the parent lacks, and a narrowed parent's
  grandchildren inherit the narrow set rather than re-expanding to the full
  surface. Top-level General children still get the full surface (their parent
  is unrestricted), so recursive spawning is preserved. Set `true` to restore
  the legacy v0.6.6 behavior where every child inherits the full agent surface
  regardless of the parent's effective set.
  `[subagents] external_provider` (string, optional, default unset) runs
  sub-agents out of process. Unset keeps children in-process. `"headless"`
  runs each non-team child as a `codesmith exec --json` subprocess of the
  same binary: the role instruction rides `--append-system-prompt`, the
  parent's model and workspace are forwarded, `--auto` is passed only when
  the parent itself is auto-approved, and the remaining spawn-depth budget is
  inherited through `CODESMITH_SUBAGENT_DEPTH` / `CODESMITH_MAX_SPAWN_DEPTH`
  so recursion stays bounded across processes. Capacity (`max_concurrent`)
  applies unchanged. Not supported out of process and therefore rejected or
  kept in-process: `fork_context` (rejected at spawn), `agent_send_input`
  (fails — the child cannot take follow-up input), and `team` /
  `coordinator_worker` children (always in-process; they share in-process
  state). Unknown provider names are rejected at config load. The run
  timeout for one headless child is fixed at 30 minutes.
  `"acp"` delegates each non-team child run to an external
  Agent-Client-Protocol stdio agent configured under `[subagents.acp]`:
  `command` (string, required) is the executable to spawn, `args`
  (array, optional) its static arguments, `env` (table, optional) extra
  environment variables layered over the parent's, and `timeout_secs`
  (integer, optional, default 1800) the per-run timeout. The child runs in
  the assignment's workspace; the role instruction is folded into the
  prompt (ACP baseline has no system-prompt field), mid-run progress does
  not stream back, and the child's step count is unobservable (reported as
  0 steps). Its model is reported only as the child itself announces it in
  `session/new` (`models.currentModelId`); otherwise `agent_list` /
  `agent_eval` show it as unknown (`null`), never as the parent's model.
  When the child asks permission for a gated tool call
  (`session/request_permission`), this provider auto-answers from the
  parent's posture: `--auto` selects an allow option, everything else
  selects a reject one — there is no human on this side to ask.
  `[subagents.models]` accepts lower-case role or type keys such as `worker`,
  `explorer`, `general`, `explore`, `plan`, and `review`. On the DeepSeek
  provider a value must normalize to a supported DeepSeek model id before an
  agent is spawned; every other provider takes the id as its endpoint names
  it (the same rule as `agent_open`'s `model` input).
  `[subagents.executors]` accepts agent-type keys (`general`, `explore`,
  `plan`, `review`, `implementer`, `verifier`, `tool-agent`, `custom`,
  `team`, `coordinator-worker`) with `turn_executor` registry-id values —
  see "Turn-executor selection".
- `runtime.*` (optional): engine recursion limits. `runtime.max_spawn_depth`
  (integer, optional, default 3) caps the sub-agent spawn tree — a spawn is
  rejected when `spawn_depth + 1 > max_spawn_depth`, and the rejection
  message the CLI prints points at this key. `0` disables sub-agent spawning
  entirely. The cap applies to the REPL, `exec`, and automation threads;
  headless children (`[subagents] external_provider = "headless"`) inherit
  the *remaining* budget via `CODESMITH_SUBAGENT_DEPTH` /
  `CODESMITH_MAX_SPAWN_DEPTH`, which takes precedence over this value inside
  the child.
- `workflow.*` (optional): bounds for the model-writable `workflow` tool
  (see [TOOL_SURFACE.md](TOOL_SURFACE.md)). `workflow.timeout_secs`
  (integer, optional, default 600) is the wall-clock bound for one workflow
  run, kernel spawn to shutdown; values of `0` or above `1800` are rejected
  at config load — never silently clamped. `workflow.max_agents` (integer,
  optional) is the per-run cap on sub-agents a workflow may spawn
  (concurrent + total); unset falls back to the sub-agent default (10), and
  values of `0` or above `20` are rejected at load. Unknown keys inside the
  `[workflow]` table fail at load (`deny_unknown_fields`).
- `skills_dir` (string, optional): defaults to `~/.codesmith/skills` (each skill is
  a directory containing `SKILL.md`). Workspace-local `.agents/skills` or
  `./skills` are preferred when present; the runtime also discovers global
  agentskills.io-compatible `~/.agents/skills` and the broader Claude-ecosystem
  `~/.claude/skills`. First launch installs versioned bundled skills for common
  workflows including skill creation, delegation, MCP/plugin scaffolding,
  documents, presentations, spreadsheets, PDFs, and Feishu/Lark.
- `mcp_config_path` (string, optional): defaults to `~/.codesmith/mcp.json`.
  It is visible in `/config` and can be changed from the REPL. The new path is
  used immediately by `/mcp`, but rebuilding the model-visible MCP tool pool
  requires restarting the session.
- `notes_path` (string, optional): defaults to `~/.codesmith/notes.txt`, and
  is used by the model-visible `note` tool.
- `personality` (string, optional): `calm` (default) or `playful` — the
  voice-and-tone overlay in the system prompt. Case-insensitive; anything else
  fails startup validation. Presentation-only: it cannot change what the agent
  does, only how it speaks. See
  [System prompt customization](#system-prompt-customization).
- `append_system_prompt` (array of strings, optional): file paths rendered as
  extra prompt sections after the assembled system prompt, in declared order.
  `~` and env vars are expanded; unreadable files are skipped with a warning.
- `system_prompt` / `system_prompt_file` (string, optional): full system prompt
  override — inline text or a file path, inline wins when both are set.
  Replaces the built-in prompt (constitution, tool taxonomy, mode/approval
  layers); `append_system_prompt` sections still render after it. Prefer
  `instructions` + `append_system_prompt` unless you need a from-scratch
  persona. See [System prompt customization](#system-prompt-customization).
- `[memory].enabled` (bool, optional): unset means **on** — the memory
  file is read/written and `# foo` quick-capture works out of the box.
  The effective value follows a priority cascade (highest first):
  `CODESMITH_DISABLE_AUTO_MEMORY` env, bare/simple mode, remote mode
  without `CODESMITH_REMOTE_MEMORY_DIR`, this setting (or
  `CODESMITH_MEMORY=on`), then default on. When enabled, the runtime loads
  the user memory file into a `<user_memory>` prompt block, enables
  `# foo` quick-capture in the composer, surfaces the `/memory` slash
  command, and registers the `remember` tool.
  - `[memory].kod_enabled` (bool, default `false`): evolve memory from a
    single file to a directory-based Knowledge On Demand system
    (frontmatter-parsed `.md` files and a `MEMORY.md` entrypoint block in
    the system prompt; `remember` writes and `knowledge_recall` searches —
    there is no automatic per-turn surfacing). Requires `enabled = true`
    and the
    `knowledge_on_demand` feature flag.
  - `[memory].directory` (string, optional): memory directory override;
    defaults to the parent of `memory_path` with `/memory/` appended. A
    leading `~` is expanded.
  - `[memory].excludes` (array, optional): paths dropped from the
    four-tier CLAUDE.md memory merge. Entries are `~`-expanded and
    canonicalized (`$VAR` is not expanded); the engine publishes the
    list to every load site at startup, and `CODESMITH_MEMORY_EXCLUDES`
    (`:`-separated) adds to it from the shell.
- `memory_path` (string, optional): defaults to `~/.codesmith/memory.md`.
  Used by the user-memory feature when enabled — see
  [`MEMORY.md`](MEMORY.md) for the full feature surface (`# foo`
  composer prefix, `/memory` slash command, `remember` tool, opt-in
  toggle).
- `snapshots.*` (optional): side-git workspace snapshots for file rollback:
  - `[snapshots].enabled` (bool, default `true`)
  - `[snapshots].max_age_days` (int, default `7`)
  - `[snapshots].max_workspace_gb` (int, default `2`): the snapshot feature
    self-disables on first use when the non-excluded workspace size exceeds
    this cap; `0` disables the cap. The size walk honours `.gitignore` and
    the module's built-in excludes (`node_modules/`, `target/`, …).
  - snapshots live under
    `~/.codesmith/snapshots/<project_hash>/<worktree_hash>/.git`
    (`$CODESMITH_HOME/snapshots/…` when that variable is set) and never use
    the workspace's own `.git` directory
- `edit.*` (optional): pre-write parse gate for the file-editing tools
  (`write_file`, `edit_file`, `apply_patch`, `fim_edit`):
  - `[edit].parse_gate` (bool, default `true`): writes to `.rs` / `.toml` /
    `.json` files are syntax-checked before anything touches disk. The gate is
    **regression-only** — a write is rejected only when the file parsed
    successfully before the edit and the new content does not; already-broken
    files (and new files) are never locked by the gate, so repairs still go
    through. Rejections report the offending line and leave the file
    unmodified. `Cargo.lock` is exempt.
  - Rust files that were rustfmt-clean before the edit are re-normalized with
    `rustfmt` after the gate passes, so subsequent patch anchors stay stable;
    the tool result discloses the re-normalization. rustfmt failures (missing
    binary, timeout) silently skip normalization — they never block a write.
  - Set `parse_gate = false` to restore write-through behavior. The gate is
    also compiled out entirely in builds of `codesmith-agent-runtime` without
    the `parse-gate` cargo feature (the `syn` dependency).
- `context.*` (optional): append-only Fin seam manager, currently opt-in.
  Fin is the fast `deepseek-v4-flash` path with thinking off used for
  coordination work such as routing, summaries, and context maintenance.
  Thresholds use the active request input estimate, not lifetime summed API
  usage:
  - `[context].enabled` (bool, default `false`)
  - `[context].project_pack` (bool, default `true`): include the deterministic
    project context pack in the stable prompt prefix
  - `[context].verbatim_window_turns` (int, default `16`)
  - `[context].l1_threshold` (int, default `192000`)
  - `[context].l2_threshold` (int, default `384000`)
  - `[context].l3_threshold` (int, default `576000`)
  - `[context].cycle_threshold` (int, default `768000`)
  - `[context].seam_model` (string, default: the configured `[utility_model]`
    model id, else `deepseek-v4-flash`)
  - `[context].tokenizer_path` (string, optional): path to a HuggingFace
    `tokenizer.json` (BPE/Unigram). When set and loadable, every token budget
    in the engine (compaction triggers, capacity preflight, large-output
    routing, truncation thresholds) switches from the chars÷3 heuristic to
    exact counts — noticeably more accurate for CJK-heavy text and JSON tool
    output. A failed load logs a warning and keeps the heuristic. Obtain a
    tokenizer with e.g.
    `huggingface-cli download deepseek-ai/DeepSeek-V3 tokenizer.json --local-dir ~/.codesmith/tokenizers`
    and point `tokenizer_path` at the downloaded file.
- `retry.*` (optional): retry/backoff settings for API requests. Applies to
  non-streaming model calls (compaction summaries, utility assists) via the
  retrying client decorator; streaming retries — every agent turn, sub-agents
  included — are owned by the engine's transparent stream retry with their
  own fixed budget:
  - `[retry].enabled` (bool, default `true`)
  - `[retry].max_retries` (int, default `3`)
  - `[retry].initial_delay` (float seconds, default `1.0`)
  - `[retry].max_delay` (float seconds, default `60.0`)
  - `[retry].exponential_base` (float, default `2.0`)
  - `[retry].total_timeout` (float seconds; default `0.0`, or `inf`, = no cap):
    wall-clock cap on one call's whole retry process, in-flight request
    included; a negative or NaN value fails at load
- `capacity.*` (optional): runtime context-capacity controller. This is opt-in
  because its active interventions can rewrite the live transcript.
  - `[capacity].enabled` (bool, default `false`)
  - `[capacity].low_risk_max` (float, default `0.50`)
  - `[capacity].medium_risk_max` (float, default `0.62`)
  - `[capacity].severe_min_slack` (float, default `-0.25`)
  - `[capacity].severe_violation_ratio` (float, default `0.40`)
  - `[capacity].refresh_cooldown_turns` (int, default `6`)
  - `[capacity].replan_cooldown_turns` (int, default `5`)
  - `[capacity].max_replay_per_turn` (int, default `1`)
  - `[capacity].min_turns_before_guardrail` (int, default `4`)
  - `[capacity].profile_window` (int, default `8`)
  - `[capacity].deepseek_v3_2_chat_prior` (float, default `3.9`)
  - `[capacity].deepseek_v3_2_reasoner_prior` (float, default `4.1`)
  - `[capacity].deepseek_v4_pro_prior` (float, default `3.5`)
  - `[capacity].deepseek_v4_flash_prior` (float, default `4.2`)
  - `[capacity].fallback_default_prior` (float, default `3.8`)
- Notifications: the `[notifications]` table and every `tui.*` key were
  removed in v0.9.0 together with the ratatui TUI. Desktop notifications now
  happen only via the model-callable `notify` tool, which auto-detects the
  terminal's protocol (OSC 9, Kitty OSC 99, Ghostty OSC 777, or BEL); there
  is no turn-completion notification configuration anymore.
- `network.*` (optional): per-domain outbound network policy
  governing `fetch_url`, `web_search`, and MCP HTTP calls:
  - `[network].default` (`"allow"` | `"deny"` | `"prompt"`, default
    `prompt`) — decision for hosts not in the allow/deny lists
  - `[network].allow` / `[network].deny` — host lists; a leading dot
    (`.example.com`) matches subdomains but not the apex; deny wins
  - `[network].proxy` — hostnames whose DNS may resolve to fake-IP or
    private ranges in an explicitly trusted proxy setup; literal IP URLs
    stay blocked
  - `[network].audit` (bool, default `true`) — append one line per
    outbound call to `~/.codesmith/audit.log`
  When the table is absent the runtime applies the same `prompt` default
  (the first call to an unapproved host raises the standard approval
  prompt) instead of silently allowing every host; YOLO sessions
  auto-approve as usual. `/network` edits this table in the user config
  (`~/.codesmith/config.toml` by default); the running session keeps the
  policy it loaded, so a change applies at the next session start.
- `skills.*` (optional): community skill installer:
  - `[skills].registry_url` — curated registry index consulted by
    `/skill install <name>`; defaults to the bundled registry
  - `[skills].max_install_size_bytes` — per-skill maximum uncompressed
    size (default 5 MiB); larger tarballs are rejected during validation
- `lsp.*` (optional): post-edit LSP diagnostics injection. When
  the table is absent: enabled, 5 s poll, 20 diagnostics per file,
  errors only:
  - `[lsp].enabled` (bool, default `true`)
  - `[lsp].poll_after_edit_ms` (int, default `5000`) — how long to wait
    for the server to publish diagnostics after a `didOpen`/`didChange`
  - `[lsp].max_diagnostics_per_file` (int, default `20`)
  - `[lsp].include_warnings` (bool, default `false`)
  - `[lsp].servers` — map of language slug → command array (e.g.
    `rust = ["rust-analyzer"]`) overriding the built-in server commands
    (rust → rust-analyzer, go → gopls, python → pyright, ts →
    typescript-language-server, java → jdtls, …)
- `auto.*` (optional): `--model auto` router tuning:
  - `[auto].cost_saving` (bool, default `false`) — full cheap-routing
    opt-in: the router classifier runs on the `[utility_model]` cheap brain
    and ambiguous requests resolve to the light tier. Default (`false`)
    keeps the strong brain routing: the provider's heavy tier classifies,
    ambiguous requests resolve to heavy.
  - `[auto].heavy_model` / `[auto].light_model` (string, optional) —
    explicit tier overrides. On pass-through providers (OpenAI-compatible
    gateways, Ollama, custom endpoints) the router cannot infer your
    catalogue and falls back to your main model; pin these to route
    between two concrete models you actually serve.
  - `[auto].router_model` (string, optional) — override the routing
    classifier itself. Default: the heavy tier under quality-first
    routing, the `[utility_model]` under cost saving.
- `mods.*` (optional): script-mod (Rhai) layer controls — see
  [MODS.md](MODS.md):
  - `[mods].enabled` (bool, default `true`): gates the whole script-mod layer
    (discovery, the `manage_mods` tool)
  - `[mods].builtin` (string list, default empty) — opt-in builtin mods to
    load, by id (the behavior-changing builtin tier: strategies,
    replacements, loops). Unknown ids fail the startup audit loudly
- `commands.*` (optional): built-in slash-command controls:
  - `[commands].disabled` (string list, default empty) — canonical names
    (or aliases) of built-in REPL commands to hide. Dispatch, `/help`, and
    Tab completion all skip them; user commands
    (`.codesmith/commands/*.md`) and mod commands of the same name still
    work — the disable targets the built-in layer only. An unknown name
    fails REPL startup loudly.
- `automations.*` (optional): bounds for scheduled automation runs
  (`/automations`). Scheduled runs are unattended — nobody is watching to
  interrupt a runaway loop — so they are capped below the interactive
  engine default:
  - `[automations].max_steps` (int, default `100`) — step cap per turn for
    scheduled runs. The interactive engine default is effectively
    unlimited; raise this only if an automation legitimately needs longer
    turns.
  - `[automations].max_run_record_bytes` (int, default `10737418240`, i.e.
    10 GiB) — ceiling in bytes on the run records kept per automation (the
    summed size of its run-record files under `automations/runs/<id>/`).
    Once a record is written past the ceiling, that automation's oldest
    finished records are deleted until it fits; queued or running records
    are never deleted, and each automation gets the full ceiling. `0` keeps
    every record.
- `workshop.*` (optional): large-tool-output routing. Tool results
  above the threshold are condensed by the `[utility_model]` model; only
  the synthesis enters the parent context and the raw text is not kept
  anywhere — re-run the call with `raw = true` for the full text (`raw =
  true` bypasses routing). Output that is not routed and too large for the
  transcript is spilled to disk instead and read back with
  `retrieve_tool_result`:
  - `[workshop].large_output_threshold_tokens` (int, default `4096`)
  - `[workshop].per_tool_thresholds` — map of tool name → threshold
    overriding the global value for that tool. Explicit values here sit
    above the scriptable `large-output-route` policy tier (see
    `docs/MODS.md`); the policy supplies the default when TOML is silent.
- `runtime_api.*` (optional): `serve --http` tuning. Currently only
  `[runtime_api].cors_origins` — additional allowed origins on top of the
  built-in `localhost:3000` / `localhost:1420` and `tauri://localhost`
  dev defaults. Resolution order: `--cors-origin` CLI flag, then
  `CODESMITH_CORS_ORIGINS` env var, then this field.
- `hook_sinks.*` (optional): app-server event sinks.
  `[hook_sinks].unix_socket_path` registers a Unix-domain socket sink for
  structured events. There is deliberately no shared `/tmp` default —
  socket ownership must be explicit.
- `hooks` (optional): lifecycle hooks configuration (see `config.example.toml`).
- `features.*` (optional): feature flag overrides (see below).

### Workspace notes

`/note` manages a simple notes file in the current workspace at
`.codesmith/notes.md`. Existing `/note <text>` usage still appends a note.
The management forms are:

| Command | Action |
|---|---|
| `/note <text>` | Append a note (legacy shorthand) |
| `/note add <text>` | Append a note explicitly |
| `/note list` | List notes with temporary 1-based numbers |
| `/note show <n>` | Show the full note at number `n` |
| `/note edit <n> <text>` | Replace note `n` with new text |
| `/note remove <n>` | Delete note `n`; `rm` and `delete` are aliases |
| `/note clear` | Empty the workspace notes file |
| `/note path` | Show the resolved workspace notes path |

The numbers shown by `/note list` are not stored in the file; they are derived
from the current order each time notes are read. This keeps the file format
compatible with the existing `---`-separated notes.

### User memory

User memory is split across one top-level path setting and one toggle
table (the feature is on by default):

```toml
memory_path = "~/.codesmith/memory.md"

[memory]
enabled = true
```

Notes:

- `memory_path` stays at the top level beside `notes_path` and
  `skills_dir`; it is not nested under `[memory]`.
- `CODESMITH_MEMORY_PATH` overrides the file path from the environment.
- `CODESMITH_MEMORY=on` (also `1`, `true`, `yes`, `y`, or `enabled`)
  flips the feature on without editing `config.toml`;
  `CODESMITH_DISABLE_AUTO_MEMORY=1` (or `enabled = false`) opts out.
- Bare/simple sessions and storage-less remote sessions disable memory
  automatically.
- The feature is inert when disabled: no file is injected, `# foo`
  falls through to normal message submission, and the model does not
  see the `remember` tool.
- See [`MEMORY.md`](MEMORY.md) for examples and the full `/memory`
  command surface.

### Notifications

The `[notifications]` table was removed in v0.9.0 with the ratatui TUI.
Notifications now happen only via the model-callable `notify` tool — the
model sends a desktop notification when it decides one is warranted (for
example when a long task finishes), and the tool auto-detects the
terminal's protocol (OSC 9, Kitty OSC 99, Ghostty OSC 777, or BEL). There
is nothing to configure; if your terminal shows no notification, that is a
terminal capability question, not a config one.

### Parsed but currently unused (reserved for future versions)

These keys are accepted by the config loader but not currently used by the interactive REPL or built-in tools:

- `tools_file`

## Tool Catalog

The model receives the whole registered tool surface, minus whatever a preset's
`tools.include`/`exclude` masks out. A tool is withheld only when its own
definition declares deferral, and whether those declared-deferred tools are
withheld is a preset dial: every factory tier except `simple` ships
**progressive disclosure on**, so their request carries the resident core and
offers the declared-deferred long tail on demand through the `tool_search`
control tool — a search (or a direct first call) returns the schema, and the
tool is callable from the next step on. Set `[tools].progressive_disclosure`
explicitly to override the tier (an explicit value that differs from the tier
also reports the effective preset as `diy`), and `[tools].always_load` to keep
specific native tools resident regardless:

```toml
[tools]
progressive_disclosure = false          # explicit override; unset inherits the tier
always_load = ["git_show", "notify"]    # wins over both policies
# plugin_dir = "~/.codesmith/tools"   # default; scripts carrying a
#                                     # `# name:` / `# description:` /
#                                     # `# schema:` frontmatter header are
#                                     # auto-discovered and registered as tools

# Replace a built-in tool (keyed by built-in tool name; *disabling* moved
# to ~/.codesmith/capabilities.toml — see "Capability Manifest"):
[tools.overrides]
# web_search = { type = "command", command = "my-search-wrapper", args = ["--json"] }
# read_file = { type = "script", path = "~/.codesmith/tools/rr.sh" }
# read_file = { type = "disabled" }   # deprecated — still honored, but list
#                                     # the name in capabilities.toml instead
```

`[tools.overrides]` entries come in two active shapes. `script` runs a local
script file (`path`, absolute or relative to the plugin dir) with the
tool's JSON input on stdin and expects a JSON `ToolResult` on stdout;
`command` runs an external binary the same way. Any static `args` are
prepended before the tool's JSON input. A third shape, `disabled`, still
parses but is deprecated: it removes the tool from the model-visible
catalog (it cannot be called) and now rides the capability manifest's
enforcement point — prefer listing the name in `capabilities.toml`
`[tools] disabled`.

## Capability Manifest

`~/.codesmith/capabilities.toml` is the declarative capability-selection
file — the session-level baseline for what the model-visible tool catalog
may contain (selection only; implementation replacement stays in
`[tools].overrides`):

```toml
[tools]
disabled = ["edit_file", "apply_patch"]   # any origin: builtin, plugin,
                                          # mod-contributed, or MCP tool name
```

A disabled tool is removed at the turn-dispatch composition point — from
the registry itself, not just the catalog — so it is neither visible nor
executable, and turn-scoped masks (preset `tools.include`/`exclude`,
slash-command frontmatter) cannot resurrect it on the main turn.
Sub-agent toolsets apply the same baseline: every sub-agent registry
(`agent_spawn`/`agent_open` descendants, at any spawn depth) removes the
disabled names, and a custom sub-agent whose `allowed_tools` explicitly
lists one fails at spawn with the `capabilities.toml` attribution.
Unknown names are no-ops (tool names come and go); a
malformed file fails startup with the offending field path. The
`CODESMITH_CAPABILITIES_MANIFEST` env var overrides the file path
(ops/tests); a path set this way must exist — a missing file fails startup
instead of loading an empty manifest that re-enables every tool. `/tools` renders the current catalog grouped by origin plus
the disabled names. The file is read once per process — restart after
edits.

## Keybindings File

`~/.codesmith/keybindings.toml` remaps the REPL's keyboard actions. It is a
flat TOML mapping of `app.*` action id to one chord string or an array of
them; an empty array disables the action:

```toml
app.tools.expand = "Ctrl+O"
app.thinking.cycle = ["Alt+Shift+T", "Ctrl+X Ctrl+T"]
app.tasks.toggle = []          # disable
```

The action table, the chord notation, and what each layer can decode live
in [KEYBINDINGS.md](./KEYBINDINGS.md) (the owning guide). A missing file
means the compiled-in defaults. A malformed file — unknown action id,
unparsable chord, one chord claimed by two actions in the same layer —
fails REPL startup with the file's path; chords a layer cannot decode load
with a stderr warning instead. `CODESMITH_KEYBINDINGS_FILE` overrides the
file path (ops/tests). The file is read once per process — restart after
edits. `/keybindings` (alias `/hotkeys`) prints the active table with
remapped rows marked `*`.

## Feature Flags

Feature flags live under the `[features]` table and are merged across profiles.
Defaults are enabled for built-in tooling, so you only need to set entries you
want to force on or off.

```toml
[features]
shell_tool = true
subagents = true
web_search = true # enables canonical web.run plus the compatibility web_search alias
apply_patch = true
mcp = true
exec_policy = true
# file_freshness = true # read-before-edit validation for edit_file/write_file/fim_edit/apply_patch
```

The full registry: `shell_tool`, `subagents`, `web_search`, `apply_patch`,
`mcp`, `exec_policy`, and `file_freshness` default to on. Four flags
default to off and gate preview functionality: `vision_model` (the
`[vision_model]` image-analysis path), `knowledge_on_demand`
(directory-based memory via `[memory].kod_enabled`), `agent_teams`, and
`coordinator_mode`.

`file_freshness` (default on) makes editing tools reject files that were
never read in the session or that changed on disk since their last read —
the error tells the model to `read_file` first. It is a correctness guard,
not a security control, and applies in every mode including Yolo.

You can also override features for a single run:

- `codesmith --enable web_search`
- `codesmith --disable subagents`

Use `codesmith features list` to inspect known flags and their effective state.

## Coordinator Mode (Router/Worker)

`coordinator_mode` (default off; on in the `experiment` preset) adds the
coordinator mode to the Shift+Tab ring. Sessions still start in Agent —
enter the Router stance explicitly with `/mode coordinator`. The mode's
ticket board is always available once inside it; see
[`SUBAGENTS.md`](SUBAGENTS.md) "Coordinator mode" for the workflow.

The `[coordinator.trigger]` table (default off) enables the experimental
GitHub-notification trigger source for interactive sessions:

```toml
[coordinator.trigger]
enabled = true            # default false — enabling authorizes action
interval_minutes = 15     # clamp 1..=1440
reasons = ["mention", "review_requested"]  # fast-path admission
# repos = ["owner/name"]  # optional allow-list; empty = every repository
```

Polls `gh api notifications` (the `gh` CLI must be installed) on the
interval while the session is in coordinator mode, admits notifications
through the deterministic filter (reason allow-list, optional repo
allow-list, dedup by notification id — persisted in
`.codesmith/state/triggers.v1.json`), and delivers the admitted candidates
to the session as `[github trigger]` user-role cards. There is no
observe-only tier: enabling polling authorizes the coordinator to act on
triggers. Known limitation: interactive sessions only — runtime-API and
desktop threads run no poller.

## Web Search Provider

`web_search` uses DuckDuckGo by default and does not require an API key. The
DuckDuckGo path keeps a Bing fallback when DDG returns a bot challenge or no
parseable results. Bing remains selectable for users who explicitly want it,
and Tavily, Bocha, Metaso, or Baidu can be selected when an API-backed provider
is preferred.

The `[search]` table selects the provider for the unified web service that
backs every web tool: `web_search` and `web.run`'s text search both follow it
(switching backends is config-only — `web.run` no longer has a hardwired
engine), while `fetch_url` rides the same service's anonymous HTTP fetch.
Requests share one timeout/cancellation/error-classification path and the
per-domain network policy (`[network]`) applies per host, including each
redirect hop.

`fetch_url` accepts an optional `prompt`: the page is fetched, stripped, and
then answered against that question by the session assist model, returning a
concise `answer` grounded only in the page instead of the whole body. The
assist model is the configured `[utility_model]` when present, otherwise the
session model. Without either (an injected or failed client), the tool still
succeeds and returns the page text with a note that extraction was
unavailable.

**Metaso** ([metaso.cn](https://metaso.cn)) offers a 100 searches/day free
quota with your own key; set `METASO_API_KEY` or `[search] api_key`. The
built-in community key that earlier versions fell back to was removed — one
shared key across every install exhausted its quota collectively.

**Baidu** uses Baidu AI Search at
`https://qianfan.baidubce.com/v2/ai_search/web_search`. Set
`BAIDU_SEARCH_API_KEY` or `[search] api_key`. This is a search-tool backend
only; it does not add a Baidu model provider.

**Volcengine** uses Volcengine Ark's search backend. Set `[search] api_key`
or one of the `VOLCENGINE_API_KEY` / `VOLCENGINE_ARK_API_KEY` / `ARK_API_KEY`
environment variables.

**`provider_native`** uses the active model provider's own server-side web
search tool (Anthropic-compatible `web_search`) instead of a separate search
backend. It needs no `[search] api_key`: the provider's `base_url`, `api_key`,
and model are reused, so an Anthropic-compatible gateway that offers
server-side search — for example BigModel's `/api/anthropic` endpoint — works
with the key you already have. This is the path that keeps working when search
engines bot-block plain HTML scraping. The active provider must be
Anthropic-compatible (`provider = "anthropic"`); any other provider fails loud
at startup instead of silently scraping.

```toml
[search]
provider = "provider_native"
```

```toml
[search]
provider = "baidu" # duckduckgo | bing | tavily | bocha | metaso | baidu | volcengine | provider_native
# api_key = "YOUR_KEY" # required for tavily, bocha, metaso, and baidu
```

## Local Media Attachments

Use `@path/to/file` in the composer to add local text file or directory context
to the next message. Use `/attach <path>` to attach any local file (not just
images), or `Ctrl+V` to attach an image from the clipboard. Audio/video files
are refused at intake — nothing in this build can transcribe or view them.

When the active provider+model supports vision, attached images are sent as
**native image content blocks** (OpenAI-compatible `image_url` payloads) with
the message — no tool round-trip needed. Vision support is resolved from a
static model-name matrix (deepseek-vl*, Qwen-VL, GLM-V, gpt-4o and later,
claude-*, xiaomi mimo-v2.5, …) and can be overridden per provider:

```toml
[providers.openai]        # or any [providers.*] table / [[providers.custom]] entry
vision = true             # gateway fronts a vision model the matrix cannot see
```

Custom `[[providers.custom]]` gateways default to `false` (no matrix entry
exists) — set `vision = true` explicitly to enable inline images. When vision
is not supported, attachments degrade to the text-reference mode: the
`[Attached image: … at <path>]` placeholder lines plus a note pointing the
model at the `image_analyze` tool (when `[vision_model]` is configured) or
`read_file`'s OCR extraction.

Non-image attachments dispatch by type. Text files (`md`, source code, `json`,
`csv`, …) have their content **inlined into the message** — up to 64 KiB per
file; a larger text file, like every other binary (`zip`, `pdf`, `bin`, …),
attaches as a **durable path reference**: one line in the message naming the
store path, byte size, and media type, which the model reads with `read_file`
or shell tools on demand. PDFs are path references by choice — `read_file`
already extracts their text, so the attachment path does not duplicate that.

Every file that reaches a message is first copied into the content-addressed
store `~/.codesmith/attachments/<sha256>.<ext>` (identical content is stored
once), and the transcript references the store path rather than your original
file — so a resumed session still carries its attachments and can re-send them
even if the original was moved or deleted. Intake limits are fixed: at most
10 MiB per file and 8 attachments per message; any file type is admitted
except audio/video. An attachment over a limit is refused out loud — at
`/attach` time for type, size and count, and again at send time for `@path`
images — and the refusal is written into the session file alongside the
admitted ones (`context_references`, with the reason), never dropped silently.
After a context compaction summarizes the message that carried an image, the
most recent images (up to four) are re-sent to the model as native blocks
through the same post-compaction re-inject hook that restores plans and todos
— inline text and path references are plain message text and compact with it.

Attachment rows appear above the composer before submit; move to the start of
the composer, press `↑` to select an attachment row, then press `Backspace` or
`Delete` to remove it without editing the placeholder text by hand.

## Managed Configuration and Requirements

codesmith supports a policy layering model:

1. user config + profile + env overrides
2. managed config (if present)
3. requirements validation (if present)

By default on Unix:
- managed config: `/etc/codesmith/managed_config.toml`
- requirements: `/etc/codesmith/requirements.toml`

Requirements file shape:

```toml
allowed_approval_policies = ["on-request", "untrusted", "never"]
allowed_sandbox_modes = ["read-only", "workspace-write"]
```

If configured values violate requirements, startup fails with a descriptive error.

See `docs/capacity_controller.md` for formulas, intervention behavior, and telemetry.

## Notes On `codesmith doctor`

`codesmith doctor` follows the same config resolution rules as the rest of the
binary. That means `--config` and `CODESMITH_CONFIG_PATH` are respected, and
MCP/skills checks use the resolved `mcp_config_path` / `skills_dir`
(including env overrides).

To bootstrap missing MCP/skills paths, run `codesmith setup --all`. You can
also run `codesmith setup --skills --local` to create a workspace-local
`./skills` dir.

`codesmith doctor --json` prints a machine-readable report that skips the
live API connectivity probe. Top-level keys: `version`, `config_path`,
`config_present`, `workspace`, `api_key.source`, `base_url`,
`default_text_model`, `mcp`, `skills`, `tools`, `plugins`, `sandbox`,
`platform`, `api_connectivity`, `capability`. CI consumers should rely on `api_key.source`
(`env`/`config`/`missing`) rather than parsing the human-readable `doctor`
text.

The `capability` key contains per-provider capability info derived from
static knowledge (release docs, API guides) rather than live API probes.
Top-level sub-keys: `resolved_provider`, `resolved_model`, `context_window`,
`max_output`, `thinking_supported`, `cache_telemetry_supported`,
and `request_payload_mode`. An explicit `[providers.<id>] context_window`
(or `[[providers.custom]]`) override replaces `context_window`; without one
the static value stands, including the deprecated-alias mappings (DeepSeek
`deepseek-chat` → V4's window).

Use `capability.context_window` and `capability.max_output` for model-limit
checks in CI scripts; do not treat `capability.max_output` as the per-turn
request budget. Use `capability.thinking_supported` to decide whether to
configure reasoning effort.

## Setup status, clean, and extension dirs

`codesmith setup` accepts a few flags beyond the existing `--mcp`,
`--skills`, `--local`, `--all`, and `--force`:

- `--status` — print a compact one-screen status (api key, base URL, model,
  MCP/skills/tools/plugins counts, sandbox, `.env` presence). Read-only and
  network-free; safe to run in CI. If `.env` is missing and `.env.example` is
  present in the workspace, the status output points at `cp .env.example .env`.
- `--tools` — scaffold `~/.codesmith/tools/` with a `README.md` describing the
  self-describing frontmatter convention (`# name:` / `# description:` /
  `# usage:`) and an `example.sh` that follows it. The directory is
  intentionally not auto-loaded; wire individual scripts into the agent via
  MCP, hooks, or skills.
- `--plugins` — scaffold `~/.codesmith/plugins/` with a `README.md` and an
  `example/PLUGIN.md` placeholder using the same frontmatter shape as
  `SKILL.md`. Plugins are not loaded automatically either; reference them
  from a skill, hook, or MCP wrapper when you want them active.
- `--all` now scaffolds MCP + skills + tools + plugins together.
- `--clean` — list `~/.codesmith/sessions/checkpoints/latest.json` and
  `offline_queue.json` if they exist. Legacy
  `~/.codesmith/sessions/checkpoints/` files are not scanned automatically; set
  `CODESMITH_HOME=~/.codesmith` for a one-off legacy cleanup. Pass `--force` to
  actually remove matched files. This never touches real session history or the
  task queue.

`--status` and `--clean` are mutually exclusive with the scaffold flags.

## Why the engine strips XML/`[TOOL_CALL]` text

codesmith sends and receives tool calls only over the API tool channel
(structured `tool_use` / `tool_call` items). The streaming loop in
`crates/agent-runtime/src/engine/turn/stream.rs` recognizes a fixed set of fake-wrapper start
markers — `[TOOL_CALL]`, `<codesmith:tool_call`, `<tool_call`, `<invoke `,
`<function_calls>` — and scrubs them from visible assistant text without ever
turning them into structured tool calls. When a wrapper is stripped, the loop
emits one compact `status` notice per turn so the user can see why their
visible text shrank. Treat any change that re-enables text-based tool
execution as a regression; the protocol-recovery tests in
`crates/agent-runtime/tests/protocol_recovery.rs` lock the contract.
