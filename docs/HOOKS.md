# Hooks (Lifecycle Shell Commands)

CodeSmith can run your shell commands at well-defined points in the agent
lifecycle: REPL session start and shutdown, message submission, mode
switches, turn completion and failure, before/after each tool execution,
sub-agent start and finish, around task creation and completion,
immediately before each `exec_shell` invocation, and around context
compaction. Use hooks for audit logging, notifications, and ephemeral
credential injection.

Hooks are configured under the `[hooks]` table in `~/.codesmith/config.toml`.
A project-level
`<workspace>/.codesmith/config.toml` may carry its own `[hooks]` table — when
present it **replaces** the user-level table wholesale, it does not merge
(the same rule as `instructions`). If you want both, list the global hooks
again inside the project table.

Hooks are plain shell commands. They run with your full user privileges —
they are not sandboxed and are not a security boundary (see
[Security notes](#security-notes)).

## Quick start

Append to `~/.codesmith/config.toml`:

```toml
[[hooks.hooks]]
event = "tool_call_before"
command = "echo 'CodeSmith tool call starting'"

[[hooks.hooks]]
name = "audit-shell"
event = "tool_call_after"
command = "~/.codesmith/hooks/audit-log.sh"
condition = { type = "tool_name", name = "exec_shell" }
```

Run `/hooks` (or `/hooks list`) inside the REPL to confirm both entries are
loaded, and `/hooks events` to print the event names the REPL recognizes
(all fourteen — see [Inspecting hooks](#inspecting-hooks)).

## Configuration schema

The `[hooks]` table holds global switches; each `[[hooks.hooks]]` entry is
one hook.

```toml
[hooks]
enabled = true                # global kill-switch; false suppresses every hook
default_timeout_secs = 30     # table-level timeout; OVERRIDES per-hook values
working_dir = "/some/dir"     # hook cwd; defaults to the workspace

[[hooks.hooks]]
event = "message_submit"      # one of the events listed below (required)
command = "my-script.sh"      # shell command (required)
name = "inject-context"       # optional; shows up in hook logs
timeout_secs = 2              # per-hook timeout; ignored when
                              # default_timeout_secs is set
background = false            # fire-and-forget; stdout capture lost
                              # (still timeout-bounded)
continue_on_error = true      # what to do when the hook fails
condition = { type = "mode", mode = "agent" }   # optional; see Conditions
```

Field notes:

- `command` runs through the platform shell — `sh -c` on Unix, `cmd /C` on
  Windows — so `~` expansion, pipes, and `&&` chains work on Unix.
- Timeout precedence is table-over-hook: once `default_timeout_secs` is set
  it applies to every hook, even those with their own `timeout_secs`. A hook
  that exceeds its timeout is killed and counts as failed (descendant
  processes that inherit the pipes are not waited on, so the timeout holds).
- `continue_on_error` only affects later hooks and (for `message_submit`)
  whether a failure blocks the submission; see below. Failures are always
  reported, regardless: a structured `tracing::warn!` under the `hooks`
  target, on record in the file log (see Troubleshooting).
- Hooks run serially in config order. A failed hook with
  `continue_on_error = false` stops the remaining hooks for that event.
- `background = true` spawns the command on a detached thread and returns
  immediately: stdout capture is lost (observer-only everywhere), but the
  process is still bounded by `default_timeout_secs` when set, else the
  hook's own `timeout_secs` — it is killed at the deadline instead of
  leaking forever.

## Events

| Event | Alias | Fires when | Mutability |
|---|---|---|---|
| `session_start` | — | once when the REPL launches, before the first prompt | observer |
| `session_end` | — | once on graceful shutdown, before the process exits | observer |
| `message_submit` | — | before a submitted message reaches routing, history, or the model | **can replace or block text** |
| `tool_call_before` | `pre_tool_use` | before each tool execution | observer |
| `tool_call_after` | `post_tool_use` | after each tool execution completes | observer |
| `mode_change` | — | on every effective mode transition (`/mode`, `/yolo`, preset startup, resume) | observer |
| `on_error` | — | when a turn fails (transport / capacity / tool errors surfaced as a failed turn) | observer |
| `shell_env` | — | immediately before each `exec_shell` invocation | **stdout becomes env vars** |
| `task_created` | — | when the task manager creates a task | observer |
| `task_completed` | — | when a tracked task completes | observer |
| `pre_compact` | — | before context compaction (manual, auto, or emergency) | **stdout is preserved context** |
| `turn_end` | — | after a turn completes (completed / interrupted / failed), once state and usage are updated | observer |
| `subagent_spawn` | — | when a background sub-agent starts | observer |
| `subagent_complete` | — | when a background sub-agent finishes (terminal state recorded) | observer |

Every accepted event has a production emit site. REPL-owned events
(`session_start`, `session_end`, `message_submit`, `mode_change`,
`turn_end`, `on_error`) fire from the line REPL's startup, shutdown, submit,
mode-switch, and turn-complete paths; engine/tool-owned events
(`tool_call_before` / `tool_call_after` via the callback bridge,
`task_created` / `task_completed` via the task tool, `pre_compact` via the
compaction pass, `shell_env` via the shell tool) fire from the runtime;
`subagent_spawn` / `subagent_complete` fire from the sub-agent lifecycle
(background spawn and task epilogue). See [Known limitations](#known-limitations)
for the paths that do not emit.

Details per group:

- **Lifecycle.** `session_start` / `session_end` fire once per REPL process.
  Good for loading state, setting up logging, or emitting a notification.
  Both are awaited: start hooks finish before the first prompt, end hooks
  finish before the process exits (only graceful exits reach the shutdown
  path — a crash or input error skips `session_end`).
- **`message_submit`** is the only event that can change agent input. It
  runs at the top of the REPL submit funnel — after `@path` attachment
  extraction, but *before* auto routing and the session-history append —
  and it covers every submission path (typed input, `codesmith -p` initial
  submit, `/retry`, `/goal`, `/skill`, and user-defined commands). The
  transformed text is what the model sees and what the session log records.
  See [Hook output](#hook-output) for the stdin/stdout JSON contract and
  the exit-code-2 block semantics.
- **Mode.** `mode_change` fires on every effective transition through the
  single mode chokepoint (`/mode`, `/yolo`, preset startup, session resume);
  re-selecting the current mode fires nothing. `CODESMITH_MODE` carries the
  new mode, `CODESMITH_PREVIOUS_MODE` the old one.
- **Errors.** `on_error` fires when a turn completes with a failure status
  and an error message (`CODESMITH_ERROR`); the failure line is still
  printed in the REPL. Mid-turn stream errors that don't fail the turn do
  not fire it.
- **Tool calls.** `tool_call_before` / `tool_call_after` are read-only
  observers: they cannot veto a tool call or mutate its arguments. Gating is
  the job of the approval flow, sandbox, and execpolicy rules
  (see [docs/SANDBOX.md](SANDBOX.md)).
- **`shell_env`** runs synchronously right before every `exec_shell`. Its
  stdout is parsed as `KEY=VALUE` lines and merged into the spawned
  process's environment (later hooks override earlier ones). Use it for
  ephemeral credentials or per-skill `PATH` adjustments. Failures and
  timeouts contribute no vars — the shell call itself always proceeds.
- **Tasks.** `task_created` / `task_completed` carry `task_id`,
  `task_subject`, and `task_status` context.
- **`pre_compact`** fires before the context is summarized. Each matching
  non-background hook's stdout is concatenated (separated by `---` rules)
  and merged into the compaction summary, so material you print survives
  summarization. Failures are non-blocking: compaction always proceeds.
- **`turn_end`** fires from the REPL's turn-complete handler after app
  state, usage, cost, and persistence have been updated. The stdin payload
  carries the turn status (`completed` / `interrupted` / `failed`) and
  usage. Failures are warn-only; the hook cannot alter turn state.
  `stop_hook_active` is always `false` today.
- **Sub-agents.** `subagent_spawn` / `subagent_complete` fire when a
  background sub-agent starts or finishes, with `agent_id` and a bounded
  `summary` on stdin — never the full prompt/result. Failures are warn-only
  and never affect the sub-agent lifecycle.

## Conditions

Every hook accepts an optional `condition`. Without one (or with
`{ type = "always" }`) the hook runs unconditionally whenever its event
fires.

```toml
# Only for one tool
condition = { type = "tool_name", name = "exec_shell" }

# Only for a category of tools
condition = { type = "tool_category", category = "shell" }

# Only in one mode
condition = { type = "mode", mode = "yolo" }

# Only when the tool exited with a specific code (tool_call_after)
condition = { type = "exit_code", code = 1 }

# Combine with AND / OR
condition = { type = "all", conditions = [
  { type = "tool_name", name = "exec_shell" },
  { type = "mode", mode = "agent" },
] }
condition = { type = "any", conditions = [ ... ] }
```

The `tool_category` matcher maps tool names to categories:

| Tools | Category |
|---|---|
| `exec_shell` | `shell` |
| `write_file`, `edit_file`, `apply_patch` | `file_write` |
| `read_file`, `list_dir`, `grep_files` | `safe` |
| anything else | `other` |

`mode` matching is case-insensitive; `tool_name` is exact.

## Hook input

### Environment variables

Every hook receives a set of `CODESMITH_*` environment variables describing
the event context. Unset fields are simply absent from the environment.

| Variable | Present for | Content |
|---|---|---|
| `CODESMITH_TOOL_NAME` | tool events, `shell_env` | tool name, e.g. `exec_shell` |
| `CODESMITH_TOOL_ARGS` | tool events | tool arguments as a JSON string |
| `CODESMITH_TOOL_RESULT` | `tool_call_after` | tool output, truncated at 10,000 bytes |
| `CODESMITH_TOOL_EXIT_CODE` | `tool_call_after` | exit code when applicable |
| `CODESMITH_TOOL_SUCCESS` | `tool_call_after` | `true` / `false` |
| `CODESMITH_MODE` | most events | current mode (`plan` / `agent` / `yolo`) |
| `CODESMITH_PREVIOUS_MODE` | `mode_change` | mode before the transition |
| `CODESMITH_SESSION_ID` | most events | **ephemeral** telemetry id, see below |
| `CODESMITH_THREAD_ID` | most events | persistent thread id, see below |
| `CODESMITH_MESSAGE` | `message_submit` | current (possibly already-transformed) text, truncated at 5,000 bytes |
| `CODESMITH_ERROR` | `on_error` | error message |
| `CODESMITH_WORKSPACE` | most events | workspace path |
| `CODESMITH_MODEL` | most events | current model name |
| `CODESMITH_TOTAL_TOKENS` | most events | total tokens used so far |
| `CODESMITH_SESSION_COST` | most events | session cost in USD |
| `CODESMITH_TASK_ID` / `CODESMITH_TASK_SUBJECT` / `CODESMITH_TASK_STATUS` | task events | task metadata |

> **Session vs thread identity.** `CODESMITH_SESSION_ID` is an ephemeral id
> regenerated on every session start — it does **not** correlate across
> restarts. For correlation that survives resume (audit trails, capacity
> memory), use `CODESMITH_THREAD_ID`, which carries the persistent thread id.

### stdin

Only structured-stdin events (`message_submit`, `pre_compact`, `turn_end`,
`subagent_spawn`, `subagent_complete`) receive JSON on stdin; all other
events run with no stdin. Fields the emitting context does not carry are
`null` — the envelopes below show the full shape.

`message_submit` receives:

```json
{
  "event": "message_submit",
  "text": "original user text",
  "session_id": "sess_12345678",
  "thread_id": "thread-abc",
  "workspace": "/path/to/workspace",
  "mode": "agent",
  "model": "deepseek-chat",
  "total_tokens": 1234
}
```

`pre_compact` receives the same envelope with `hook_event_name` as the
event key and no `text` field:

```json
{
  "hook_event_name": "pre_compact",
  "session_id": "sess_12345678",
  "thread_id": "thread-abc",
  "workspace": "/path/to/workspace",
  "model": "deepseek-chat",
  "total_tokens": 1234
}
```

`turn_end` receives the same envelope plus turn status and usage:

```json
{
  "hook_event_name": "turn_end",
  "session_id": "sess_12345678",
  "thread_id": "thread-abc",
  "workspace": "/path/to/workspace",
  "mode": "agent",
  "model": "deepseek-chat",
  "status": "completed",
  "input_tokens": 120,
  "output_tokens": 80,
  "total_tokens": 1234,
  "session_cost": 0.0123,
  "duration_secs": 14.5,
  "stop_hook_active": false
}
```

`subagent_spawn` / `subagent_complete` receive the same envelope plus the
agent id and a bounded summary (truncated, never the full prompt/result):

```json
{
  "hook_event_name": "subagent_spawn",
  "session_id": "sess_12345678",
  "thread_id": "thread-abc",
  "workspace": "/path/to/workspace",
  "mode": "agent",
  "model": "deepseek-chat",
  "agent_id": "agent_7",
  "summary": "research the repo for RFC references"
}
```

## Hook output

Three events interpret hook stdout; for every other event stdout is
ignored.

### `message_submit` (transform or block)

The hooks run at the top of the REPL submit funnel, before routing and the
session-history append; a blocked submission prints the reason and never
starts the turn. The contract:

- Exit `0` + stdout JSON with a non-empty string `text` field → that value
  **replaces** the submitted text: `{"text": "replacement user text"}`
- Exit `0` + empty stdout, or JSON without `text`, or `{"text": ""}` →
  text unchanged
- Exit `0` + malformed stdout JSON → text unchanged, a warning is logged
- Exit `2` → submission **blocked** before the turn starts; a `reason`
  field, stderr, or stdout supplies the message shown in the REPL
- Any other non-zero exit, timeout, or spawn failure → governed by
  `continue_on_error`: `true` keeps the current text and continues to later
  hooks (with a status message); `false` blocks the submission

Multiple `message_submit` hooks run in config order and each receives the
text produced by the previous hook. `background = true` hooks on this event
are observer-only — they can neither transform nor block.

### `shell_env` (KEY=VALUE lines)

```text
AWS_ACCESS_KEY_ID=...
AWS_SECRET_ACCESS_KEY=...
```

One `KEY=VALUE` per line on stdout; an optional `export ` prefix is
accepted. Vars are merged into the `exec_shell` environment; later hooks
override earlier ones. Resolved KEY names (never values) are written to
`~/.codesmith/audit.log` so sessions can be reconciled without leaking
secret material.

### `pre_compact` (free text)

Everything on stdout of each matching non-background hook is concatenated
(separated by `---` rules) and merged into the compaction summary. Print
the facts you want to survive summarization.

## Execution semantics

- **Shell:** `sh -c <command>` on Unix, `cmd /C <command>` on Windows.
- **Working directory:** `[hooks].working_dir` if set, otherwise the
  current workspace.
- **Ordering:** serial, in config order, per event.
- **Detachment:** the REPL does not wait on observer events — `turn_end`,
  `on_error`, `mode_change`, `subagent_spawn`, and `subagent_complete` hook
  processes run detached. `session_start`, `session_end`, and
  `message_submit` are awaited: they gate the first prompt, process exit,
  and the submission respectively.
- **Timeout:** per-hook `timeout_secs` (default 30) unless the table-level
  `default_timeout_secs` is set, which wins. Timed-out hooks are killed and
  count as failed.
- **Failure handling:** failures emit a structured `tracing::warn!` under
  the `hooks` target, which the file log records
  (`~/.codesmith/logs/codesmith.log`). With
  `continue_on_error = true` (the default) later hooks still run; with
  `false` the remaining hooks for that event are skipped.
- **Enablement:** `[hooks].enabled = false` suppresses everything;
  `/hooks list` shows when this is the case.

## Inspecting hooks

- `/hooks` or `/hooks list` — a count and an enabled/globally-disabled
  header, then one line per hook with its event (Debug-formatted) and
  command. Names, timeouts, and conditions are not rendered, and there is
  no grouping.
- `/hooks events` — a single line listing all fourteen event names the REPL
  knows (`session_start` … `subagent_complete`); it carries no per-event
  descriptions.

## Known limitations

Paths that do **not** emit, recorded beside the behaviour the shipped
implementation owns:

- **Sub-agent coverage.** `subagent_spawn` / `subagent_complete` fire only
  on the background lifecycle (`agent_open` / `agent_spawn` /
  `subagent_run` with `run_in_background`, engine-spawned children, resumed
  agents). The synchronous `subagent_run` path, team-pane teammates, and
  cancelled/aborted agents (no epilogue) fire nothing. Sub-agent payloads
  carry `null` for `session_id` / `thread_id` / `mode` — tool contexts do
  not carry them.
- **`on_error` scope.** Only failed *turns* fire it; recoverable mid-turn
  stream errors do not.
- **`session_end` scope.** Only graceful REPL exits fire it (Ctrl+C twice,
  Ctrl+D, `/exit`); a crash or an input error returns early without
  emitting.
- **`message_submit` ordering.** The transform runs after `@path` image
  attachment extraction (attachments are split out of the line before the
  submit funnel) but before routing and the session-history append. The
  rustyline input history still stores the raw typed line, independent of
  the transform.
- **Detached observers.** A slow observer hook never delays the REPL, but
  also is not guaranteed to finish before the process exits (a race only
  at shutdown; `session_end` is awaited and normally runs last).

## Security notes

- Hook commands run **with your full user privileges** and are not
  sandboxed. Anyone who can write your `config.toml` (or a project-level
  `.codesmith/config.toml` in a repo you open) can run arbitrary commands
  as you via hooks — review project configs before working in untrusted
  repositories.
- `shell_env` values live in process environments and can appear in child
  process listings on some platforms. The audit log records key names only,
  never values.
- Tool arguments and results (exposed via `CODESMITH_TOOL_ARGS` /
  `CODESMITH_TOOL_RESULT`) may contain secrets from your repository; treat
  hook stdout/logs accordingly.

## What hooks are not

- **Not a gating mechanism.** `tool_call_before` cannot veto or rewrite a
  tool call. Approval prompts, sandboxing, and execpolicy rules are the
  enforcement layers (see [docs/SANDBOX.md](SANDBOX.md)).
- **Not `[hook_sinks]`.** The `[hook_sinks]` config table feeds an unrelated
  observability system (stdout / JSONL / webhook / Unix-socket event sinks
  for the HTTP API server). Lifecycle hooks live under `[hooks]` only.
- **Not the extension system.** For in-process Rust extensions with an
  event bus, see [docs/EXTENSIONS.md](EXTENSIONS.md).

## Recipes

### Audit-log every shell command

```toml
[[hooks.hooks]]
name = "shell-audit"
event = "tool_call_after"
command = "printf '%s\\t%s\\t%s\\n' \"$CODESMITH_THREAD_ID\" \"$CODESMITH_TOOL_NAME\" \"$CODESMITH_TOOL_EXIT_CODE\" >> ~/.codesmith/hooks/shell-audit.log"
condition = { type = "tool_name", name = "exec_shell" }
```

### Inject context before every submission

```toml
[[hooks.hooks]]
name = "inject-todo"
event = "message_submit"
command = "~/.codesmith/hooks/inject-context.sh"
timeout_secs = 2
continue_on_error = true
```

`~/.codesmith/hooks/inject-context.sh`:

```sh
#!/bin/sh
# Read the JSON payload from stdin, prepend current TODOs to the text.
input=$(cat)
text=$(printf '%s' "$input" | jq -r .text)
todos=$(cat ~/.codesmith/TODO.md 2>/dev/null || true)
if [ -n "$todos" ]; then
  jq -n --arg t "$text

<context>
$todos
</context>" '{text: $t}'
fi
# Empty stdout leaves the submission unchanged.
```

### Ephemeral credentials for every shell call

```toml
[[hooks.hooks]]
name = "aws-creds"
event = "shell_env"
command = "aws-vault export my-profile --format=env"
```

### Keep facts alive across compaction

```toml
[[hooks.hooks]]
name = "preserve-decisions"
event = "pre_compact"
command = "cat .codesmith/DECISIONS.md 2>/dev/null"
```

## Troubleshooting

- **Nothing fires.** Check `/hooks list` first: the hook must appear there,
  and the header shows whether `[hooks].enabled = false` is suppressing
  everything. A project-level `[hooks]` table silently replaces your
  user-level one.
- **Hook fails silently.** A failed hook prints nothing; it is a structured
  `WARN` event under the `hooks` target, recorded in the file log:
  `grep 'WARN hooks:' ~/.codesmith/logs/codesmith.log` shows, for every hook
  that ran, its event, name, exit code, duration, error and the first line of
  stderr. The file log runs at `info` by default — nothing to enable;
  `--verbose` or `CODESMITH_LOG_LEVEL=debug` adds the surrounding context
  (Operations Runbook, "File log").
- **`message_submit` stdout ignored.** The contract is strict: a single JSON
  object with a non-empty `text` field on exit `0`. `{"text": ""}` and
  non-JSON output are ignored with a warning. Background hooks never
  transform.
- **Timeout kills long-running hooks.** Either raise `timeout_secs` or set
  `background = true` (accepting that stdout is then ignored).
- **Condition never matches.** `tool_name` is an exact match;
  `tool_category` only knows `shell`, `file_write`, `safe`, and `other`.
  `/hooks list` does not render conditions — check `config.toml`.
