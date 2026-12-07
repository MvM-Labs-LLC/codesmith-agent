# Presets and Approvals

codesmith has two related concepts:

- **App mode**: what kind of visible interaction you're in (Plan/Agent/YOLO).
- **Approval mode**: how aggressively the runtime asks before executing tools.

On top of both sits the **preset layer**: one key (`preset = "full"`, one
command `/preset <name>`) that bundles every dial below — tools, thinking,
memory, approvals, sub-agents, model, and a set of resource switches (code
index, LSP diagnostics, snapshots, background checks) — into a shareable
TOML file. Three progressive tiers ship built-in; the factory default is
`full`.

Model selection is separate. `--model auto` and `/model auto` route each turn to
a concrete model and thinking level; they are not app modes and are not part of
the `/mode` cycle.

## Configuration Presets (`/preset <name>)

A *preset* is a bundle of dials in a single TOML file. Preset values are
**baselines, not overrides**: a value is only applied to a key you left
unset in `config.toml`, so `preset = "simple"` plus `[lsp] enabled = true`
keeps LSP on. When any explicit key differs from the selected tier, the
effective preset is reported as **`diy`** (a derived state — you cannot
select it) so the label never lies about what is running.

```bash
codesmith --preset simple    # Pi-style minimal: 9 tools, no index/LSP/memory
codesmith --preset full       # everything stable on (the factory default)
/preset list                 # see every preset visible to this workspace
/preset experiment           # switch mid-session (live dials; restart notes for the rest)
codesmith preset show         # tier matrix + your effective preset
```

Built-in tiers, progressive from lightest to heaviest:

| Tier | Thinking | Tools | Memory | Sub-agents | Resource switches |
|---|---|---|---|---|---|
| `simple` | medium | core file + shell only (`tools.include`), all resident | goldfish (none) | off | index/LSP/snapshots/memory/audit off |
| `full` *(default)* | inherits | full surface − declared-deferred tail (`tool_search`) | notebook (memory on, KOD off) | 20 | everything stable on (index, LSP + warnings, snapshots, sandbox runtime, strong-brain auto router); preview flags still off |
| `experiment` | inherits | full surface − declared-deferred tail (`tool_search`) | elephant + Knowledge On Demand | 20 | everything on (vision, agent teams, coordinator, context manager, capacity controller, strict tool mode) |

Plan is an app mode, not a preset: reach it with `/plan` or `/mode plan`
(see [App Modes](#app-modes)); `/preset plan` is not a selection.

**`middle` is `full`'s former name.** The factory default was renamed on
2026-12-07. A config that still names it — `preset = "middle"`,
`--preset middle`, `/preset middle` — starts on `full` and reports `full`
(the startup log says so once per launch). Nothing is rewritten for you:
rename the key to stop the notice. A preset file still named `middle.toml`
keeps resolving to that file, not to the tier.

**`all` selects exactly `full`'s switches** and is not a tier of its own
(it has no matrix column). It stays selectable because existing configs
name it and because it is the name that opens the desktop UI in place of
the terminal REPL (`--preset all`; see "Desktop UI" in
[docs/CLI.md](CLI.md)). Until 2026-12-07 `all` was a heavier tier on top
of a lighter default (10 sub-agents, errors-only LSP, sandbox runtime off),
which was merged into `middle` — the tier then renamed `full`; that lighter
posture is gone — an explicit config key restores any part of it, e.g.
`[sandbox] enabled = false`, and reports `diy` like any other deviation.

Governed switch matrix (`codesmith preset show` prints this with your
effective values):

| key | simple | full | experiment |
|---|---|---|---|
| `[tools].progressive_disclosure` | off | on | on |
| `[index].enabled` | off | on | on |
| `[lsp].enabled` | off | on | on |
| `[lsp].include_warnings` | off | on | on |
| `[snapshots].enabled` | off | on | on |
| `[memory].enabled` | off | on | on |
| `[memory].kod_enabled` | off | off | on |
| `[context].project_pack` | off | on | on |
| `[context].enabled` | off | off | on |
| `[capacity].enabled` | off | off | on |
| `[auto].cost_saving` | off | off | off |
| `[network].audit` | off | on | on |
| `[sandbox].enabled` | off | on | on |
| `strict_tool_mode` | off | off | on |
| features: `subagents` / `web_search` / `mcp` | off | on | on |
| features: `vision_model` / `knowledge_on_demand` / `agent_teams` / `coordinator_mode` | off | off | on |

Never governed by any tier: safety keys (`yolo`, `approval_policy`,
`sandbox_mode`), privacy opt-ins (`telemetry`), user content (prompts,
`personality`, `instructions`), provider credentials, and tool overrides.
Safety-relevant keys stay yours. (`sandbox_mode` is the approval-posture
policy; the sandbox *runtime* switch `[sandbox].enabled` above is governed
— on from `full` up, see [docs/SANDBOX.md](SANDBOX.md).)

Preset files live in two scanned directories, later layers overriding
built-ins by name (legacy `modes/` directories are still scanned, with a
one-time migration warning):

1. `~/.codesmith/presets/*.toml` — your presets, everywhere
2. `<workspace>/.codesmith/presets/*.toml` — project presets (commit these)

A preset file's full schema (every field optional):

```toml
name = "review"
description = "Read-only code review posture"
app_mode = "agent"              # agent | yolo | plan | coordinator
reasoning_effort = "high"       # off | low | medium | high | max | auto
approval_policy = "never"       # suggest | auto | never
sandbox_mode = "read-only"      # read-only | workspace-write | danger-full-access
memory_level = "notebook"       # goldfish | notebook | elephant
max_subagents = 2
model = "deepseek-v4-pro"
provider = "deepseek"           # startup-only; needs a restart to change

# Resource switch baselines (fill-if-unset, same vocabulary as config.toml)
tools_progressive_disclosure = false  # withhold declared-deferred tools (tool_search)
index_enabled = false
lsp_enabled = false
lsp_include_warnings = false
snapshots_enabled = false
memory_enabled = false
memory_kod_enabled = false
context_enabled = false
context_project_pack = false
capacity_enabled = false
auto_cost_saving = false
network_audit = false
sandbox_enabled = false        # OS sandbox runtime + replaced-world backends (on from tier `full`)
strict_tool_mode = false

[tools]
include = ["read_file", "grep_files", "list_dir"]  # allowlist when set
exclude = ["exec_shell"]                            # trimmed after include

[features]
subagents = false
web_search = false
```

**Memory dials** (`memory_level`) map onto the existing multi-layer memory
system ([docs/MEMORY.md](MEMORY.md)): `goldfish` disables cross-session
memory, `notebook` keeps only what you explicitly save (`# note`,
`/remember`), `elephant` turns on Knowledge On Demand with budget and decay.

**Hot vs. restart.** App mode, thinking, approvals, tool allow/denylists,
sub-agent cap, and model switch on the next turn. The resource switches
(index, LSP, snapshots, sandbox runtime, context/capacity seams), the tool catalog dial
(`tools_progressive_disclosure`), provider, feature flags,
and memory injection are read at engine startup — switching to a preset
that sets them prints what will apply after restart.

**Precedence for the active preset:** `--preset name` (CLI; the deprecated
`--mode` spelling still works) > `preset = "name"` in config.toml (the legacy
`mode` key still works as a deprecated alias) > the last preset picked in the REPL
(persisted in settings.toml) > the factory default `full`. To unset, stop
passing `--preset`, remove `preset` from config.toml, and run `/preset off`
(clears the persisted `active_preset` selection; current dials are kept) —
with no selection anywhere, `full` applies.

**Sharing:** `/preset export <name>` snapshots the current dials as a
user-layer preset file (`~/.codesmith/presets/<name>.toml`) — the active
definition as the base, overlaid with the live mode and tool lists — so it
shows up in `/preset list` and can be committed or copied. `/preset <name>`
then applies it like any other preset.

**Deprecated names.** The pre-rename spellings still work and map with a
warning: `minimal` → `simple`, `balanced` → `full`, `maximal` → `all`
(`all` itself is not deprecated, and `middle` is `full`'s former name, not
a deprecated spelling); `--mode` is an alias of `--preset`.

## App Modes

Switch the visible mode with `/mode <name>` — **agent | yolo | plan |
coordinator** — or the `/yolo` shortcut (`/mode` with no argument prints the
current mode). Run `/preset` to open the preset view, or switch directly
with `/preset <name>` (`/preset list` shows every preset visible to this
workspace, `/preset export <name>` snapshots current dials to a shareable
file, `/preset off` drops the preset layer and keeps the current dials).

- **Plan**: design-first prompting. Read-only investigation tools stay available; shell and patch execution stay off. Use this when you want to think out loud and produce a plan to hand to a human (yourself later, or a reviewer).
- **Agent**: multi-step tool use. Shell execution (`exec_shell`, `task_shell_start`, `task_shell_wait`) requires `allow_shell = true` in config; approval prompts gate each call. File writes are allowed without a prompt. The exception is `task_gate_run` with a command that only reads (`git diff`, `ls`, `cat`): it runs without a prompt (see `TOOL_SURFACE.md`).
- **YOLO**: enables shell + trust mode and auto-approves all tools. Use only in trusted repos.
- **Coordinator** (experimental): the Router/Worker stance — the session routes and synthesizes while background workers execute; every worker gets a ticket with a status board (see `docs/SUBAGENTS.md`). Auto-entering this mode requires the `coordinator_mode` feature (the `experiment` preset enables the flag and adds the mode to the Shift+Tab ring, but sessions still start in Agent — enter with `/mode coordinator`).

All action-capable modes have access to persistent RLM sessions through `rlm_open`, `rlm_eval`, `rlm_configure`, and `rlm_close`. Inside an RLM Python REPL, `sub_query_batch` fans out 1-16 cheap parallel child calls on the provider's light-tier model (`deepseek-v4-flash` on DeepSeek). The model reaches for it when work is too large or repetitive for the parent transcript.

The fast light-tier path (`deepseek-v4-flash` on DeepSeek endpoints) with
thinking off is called Fin in the product language. Fin is a seam for quick
tool work, summaries, and cheap child calls; it does not change approval
behavior. Model routing is the router's job, not Fin's — the router runs on
the strongest tier (see Auto Model Routing below).

`/goal` sets a session objective with an optional token budget and keeps that
objective visible as Work context. It does not change the active app mode,
approval mode, or model route. This remains distinct from `--model auto`, which
only controls model and thinking selection.

## Auto Model Routing

Use `codesmith --model auto` or `/model auto` when you want codesmith to decide how much model and reasoning power a turn needs.

Auto mode controls two settings together:

- Model tier: `light` (fast/cheap) or `heavy` (strongest) — resolved to a concrete model ID for your provider
- Thinking: `off`, `high`, or `max`

Before the real turn is sent, the app makes a small routing call **on the provider's strongest tier** with thinking off. Routing is the highest-leverage decision of the turn — a misroute wastes the whole request — so the strongest available brain makes it, on a deliberately tiny input (a few lines of recent context). The router looks at the latest request, then selects a tier and thinking level for the real request. Short/simple turns stay on the light tier with thinking off; coding, debugging, release work, architecture, security review, or ambiguous multi-step tasks move up to the heavy tier and/or higher thinking.

Tier answers resolve per provider: on DeepSeek endpoints `light`/`heavy` map to `deepseek-v4-flash`/`deepseek-v4-pro`; on OpenRouter they map to that provider's flash/pro pair; on pass-through providers (OpenAI-compatible gateways, Ollama, custom endpoints) they fall back to your configured model unless you pin them explicitly:

```toml
[auto]
# heavy_model = "your-strongest-model"
# light_model = "your-cheapest-model"
# router_model = "override the classifier brain itself"
```

`auto` is local to codesmith. The upstream API never receives `model: "auto"`; it receives the concrete model and thinking setting chosen for that turn. The REPL shows the selected route, and cost tracking is charged against the model that actually ran. If the router call fails or returns an invalid answer, the app falls back to a free local heuristic (which also short-circuits obvious cases so trivial turns never pay for routing). Sub-agent assignment routing uses the same strong-brain classifier and tier vocabulary.

`[auto] cost_saving = true` flips the whole router to the original cheap-first design: the classifier runs on the configured `[utility_model]` (cheap brain) and ambiguous requests resolve to the light tier. The factory presets ship with cost-saving off (quality-first); users who had explicitly set `auto.cost_saving` keep their value.

Use a fixed model or fixed thinking level when you want repeatable benchmarking, a strict cost ceiling, or a specific provider/model mapping.

## Compatibility Notes

- Older settings files with `default_mode = "normal"` still load as `agent`; saving rewrites the normalized value.

## Interrupt Behavior

In the line-based REPL, `Ctrl+C` is the cancel action, not a mode switch.

- Cancel the active request if a turn is running (press `Ctrl+C` again to
  quit).
- Otherwise it is a no-op.

## Approval Mode

You can override approval behavior at runtime:

```text
/config
# edit the approval_mode row to: suggest | auto | never
```

- `suggest` (default): uses the per-mode rules above.
- `auto`: auto-approves all tools (similar to YOLO approval behavior, but without forcing YOLO mode).
  It does not turn the sandbox off. A command the sandbox refuses comes back
  for one decision: a catastrophic command (`rm -rf /`, a fork bomb, shell
  `eval`, pipe-to-shell) is refused outright and never re-run, and any other
  command is re-run with a wider sandbox only with the trust / YOLO opt-in —
  otherwise the refusal stands and the model reads it. The check is reactive:
  a dangerous command the sandbox does *not* refuse still runs unreviewed,
  because under `auto` the shell tools skip their own dangerous-command block.
- `never`: blocks any tool that isn't considered safe/read-only.

## Status Line Behavior

The REPL status line is one fixed line — running state, preset tier,
context-window occupancy, mode, sub-agent count, model, reasoning-effort tier
(`reasoning_effort`), and version — so it does not adapt to terminal height. `/queue` lists the
messages a finished turn left waiting at the prompt: press `Up` on an empty prompt to take the
newest back into the composer, and the next submission sends the rest first.

## Workspace Boundary and Trust Mode

By default, file tools are restricted to the `--workspace` directory. Enable trust mode to allow file access outside the workspace:

```text
/trust
```

YOLO mode enables trust mode automatically.

## MCP Behavior

MCP tools are exposed as `mcp__<server>__<tool>` (double underscore; the old single-underscore `mcp_<server>_<tool>` spelling is still accepted as a legacy alias) and use the same approval flow as built-in tools. Read-only MCP helpers may auto-run in suggestive approval modes; MCP tools with possible side effects require approval.

See `MCP.md`.

## Desktop Exposure

The desktop app's Settings modal has a「Presets」section (see `DESKTOP.md`)
that exposes the tiers plus every `config.toml` key they govern: tier cards
switch the selection, each dial shows its effective value, source
(`baseline` / explicit config / `default`) and per-tier baselines, and edits
are written surgically into `~/.codesmith/config.toml` (`toml_edit`;
comments and unknown keys survive). The desktop writes the `preset` key in
config.toml, which outranks the REPL `/preset` command's persisted selection
in `settings.toml` — after switching tiers from the desktop, the REPL
follows the config.toml key until it is unset. Any explicit value that
deviates reports the effective tier `diy` exactly as at launch, with a
banner and one-click "reset to baseline" for file-owned overrides. Edits
apply on the next app launch; running sessions keep their startup fold.

## Related CLI Flags

Run `codesmith --help` for the canonical list. Common flags:

- `-p, --prompt <TEXT>`: one-shot prompt mode (prints and exits)
- `codesmith exec --auto --output-format stream-json <PROMPT>`: run the tool-backed non-interactive agent and emit one JSON object per line for harnesses and backend wrappers
- `codesmith exec --resume <ID|PREFIX> <PROMPT>` / `--session-id <ID|PREFIX>`: continue a saved session non-interactively
- `codesmith exec --continue <PROMPT>`: continue the most recent saved session for this workspace non-interactively
- `codesmith swebench run --instance-id <ID> --issue-file <PATH>`: run the tool-backed agent on one SWE-bench task and write/update a prediction JSONL row
- `codesmith fork <ID|PREFIX>` / `codesmith fork --last`: copy a saved session into a new sibling session; forked sessions retain additive parent-session metadata and show that lineage in session listings
- `--model <MODEL>`: model override for the session
- `--workspace <DIR>`: workspace root for file tools
- `--yolo`: start in YOLO mode
- `-r, --resume <ID|PREFIX|latest>`: resume a saved session
- `-c, --continue`: resume the most recent session in this workspace
- `--max-subagents <N>`: clamp to `1..=20`
- `--profile <NAME>`: select config profile
- `--preset <NAME>`: select a configuration preset (simple | full | experiment | custom; `all` selects the same switches as `full`, `middle` is its former name); see [Configuration Presets](#configuration-presets-preset-name). The pre-rename `--mode` spelling still works.
- `--config <PATH>`: config file path
- `-v, --verbose`: verbose logging; `--verbose` also raises this run's file log (`~/.codesmith/logs/codesmith.log`) to `debug`

## Branching and Rollback

CodeSmith has three related but intentionally separate recovery paths:

- `codesmith fork <ID>` creates a new saved session from an existing saved
  conversation and records the source session id. This is the safe way to
  explore a different answer path without overwriting the original session.
- `/undo` drops the last transcript exchange; `/retry` drops it and re-sends
  the same user message.
- The `revert_turn` tool restores workspace files from side-git snapshots.
  It does not rewrite conversation history.

A Pi-style in-file tree browser is a larger UI/data-model project. v0.8.40
ships the bounded fork/backtrack primitives and explicit lineage metadata.
