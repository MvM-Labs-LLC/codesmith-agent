# Sub-Agents

Sub-agents are persistent background instances of the agent loop. The parent
opens one with a focused task, gets back an `agent_id` and session name
immediately, and continues working while the sub-agent runs to completion.
Sub-agents inherit the parent's tool surface by default. `agent_open`
launches them as detached background work: cancelling the parent turn stops the
parent wait/eval path, but it does not kill already-opened child sessions. Use
`agent_close` to cancel a running child explicitly.

This doc covers the role taxonomy. The active orchestration surface is
`agent_open`, `agent_eval`, and `agent_close`; the registry also
registers `tool_agent` and `agent_run` alongside them. See
`prompts/base.md` "Sub-Agent Strategy" and the in-line tool
descriptions.

The three session tools stay resident: they declare no deferral, so
`agent_open` → `agent_eval` → `agent_close` ride the request's tool list — even
when `[tools].progressive_disclosure` withholds the declared-deferred tail, a
model following the prompt never pays a discovery round trip for them. Deferral
is decided per tool (`ToolSpec::defer_loading`, declared beside the tool's own
definition), never inferred from a central eager list.

## Role taxonomy

The `type` field on `agent_open` selects a system-prompt posture for the child
(`agent_type` is accepted as a compatibility alias). Each role is a distinct
stance toward the work — not just a different label.

| Role          | Stance                                 | Writes? | Shell posture | Typical use                                  |
|---------------|----------------------------------------|---------|---------------|----------------------------------------------|
| `general`     | flexible; do whatever the parent says  | yes     | yes           | the default; multi-step tasks                |
| `explore`     | read-only; map the relevant code fast  | no      | read-only     | "find every call site of `Foo`"              |
| `plan`        | analyse and produce a strategy         | minimal | minimal       | "design the migration; don't execute"        |
| `review`      | read-and-grade with severity scores    | no      | read-only     | "audit this PR for bugs"                     |
| `implementer` | land a specific change with min edit   | yes     | yes           | "rewrite `bar.rs::Foo::bar` to do X"         |
| `verifier`    | run tests / validation, report outcome | no      | test-focused  | "run cargo test --workspace, report"         |
| `tool_agent`  | fast-lane execution on the light tier, thinking off | yes | yes  | simple tool-bound work: OCR, file/search lookups, fetches, command probes |
| `team`        | shares a task list; communicates via file-based mailbox | yes | yes | agent-teams teammates |
| `coordinator_worker` | execute the assigned task independently; full tools minus team management | yes | yes | workers spawned by a coordinator |
| `custom`      | explicit narrow tool allowlist         | depends | depends       | locked-down dispatch with hand-picked tools  |

Each role's full system prompt lives in
`crates/agent-runtime/src/subagent.rs` (`SubAgentType::system_prompt()`;
the composed per-child prompt is built by
`build_subagent_system_prompt` in `crates/cli/src/tools/subagent/mod.rs`).
The prompt prefix loads automatically when the
child agent boots; the parent's assignment prompt becomes the first
turn's user message.

A teammate the lead spawns into a tmux / iTerm2 pane runs as a headless
main agent (`codesmith team-teammate --agent-type <role>`), so it keeps the
full base prompt — team-tool instructions included — and the role's prompt
(`SubAgentType::system_prompt()`) is appended after it. The default `team`
appends nothing. Only the prompt follows the role: the tool surface stays the
headless set, narrowed by `--allowed-tools` alone.

## Read-only roles and Plan mode

`explore` is enforced read-only, not merely prompted that way: the child's tool
list is intersected with the read-only names of its own registry (a tool is
read-only when it declares `ToolCapability::ReadOnly`), so the type cannot
write, patch, or run a shell however it was opened. Asking for a write tool in
`allowed_tools` fails the spawn with the refused names rather than running with
a silently narrowed set. The narrowing also drops the spawn family, so an
explorer is a leaf — open 2–3 in parallel instead of nesting them.

Plan mode registers the same sub-agent family (its mode prompt asks for
read-only investigation) and marks **every** child read-only whatever its type:
the mode can neither write nor execute, so its investigators cannot either.
Plan-mode children are leaves for the same reason.

## Coordinator mode (Router/Worker)

Coordinator mode (`/mode coordinator`; the `coordinator_mode` feature flag —
on in the `experiment` preset — adds it to the Shift+Tab ring) turns the
session into a Router: it spawns and synthesizes but holds no direct action
tools, and every background worker it opens gets a **ticket** — the durable
identity for that piece of delegated work, keyed by the worker's agent id.
The design follows the DSH super-agent prototype's split: routing is a
structural constraint, not a prompt suggestion.

- **Default worker type**: a spawn from coordinator mode without an explicit
  type becomes `coordinator_worker` (team/messaging tools excluded, worker
  intro emphasizing the mandate). Explicit role picks stay as given.
- **Worker sandbox**: workers get the Agent-mode sandbox policy
  (workspace-write + network) — the coordinator's own read-only stance
  applies to the Router only, never to its workers.
- **Structured reporting**: a coordinator worker's surface carries
  `ticket_report` (`progress | waiting | ready | blocked | failed | dropped`
  plus an optional `question`). A `blocked` report or a question wakes the
  coordinator immediately (work continues); other states ride the worker's
  natural completion card.
- **The board**: the coordinator reads `ticket_list` (person-first:
  awaiting-answer → awaiting-review → blocked → failed → working → idle) and
  `ticket_read` (full scope, reports, attention, inputs); the first request
  of each turn also carries a one-line digest of open tickets as a
  `ticket_board` runtime event. Stages derive from reports — never from free
  text.
- **Attention**: a worker's question is relayed verbatim; the user's answer
  goes back through `agent_eval`'s `message` parameter, which records it as
  the ticket's input and resolves the attention.
- **Mandate guard**: `ticket_close` ends the ticket and the worker's further
  tool calls are refused ("Ticket ended; new work needs a new ticket").
  Failed runs auto-end the ticket; `agent_close`/cancellations end it as
  stopped; a `dropped` report ends it silently. A `ready` report waits for
  review — the coordinator synthesizes for the user, then closes.
- **Triggers** (experimental, off by default): `[coordinator.trigger]` polls
  GitHub notifications on an interval, filters them in code (reason
  allow-list, optional repo allow-list, dedup), and delivers admitted
  candidates to the coordinator session as `[github trigger]` cards. The
  coordinator itself is the slow path: attach, open work, or ignore.

Known limitations: one ticket per worker (no grouping of several workers
under one request); workers are not resumable across restarts, so tickets
from a previous session show `idle` until closed or re-dispatched; the
ticket scope is prompt-enforced, not machine-checked (code enforces only the
ended-ticket tool guard); trigger polling runs in interactive sessions only.

### Working across repositories

An `agent_open` `cwd` may be inside the parent workspace **or** under a
directory you trusted with `/trust add <path>`. The child's workspace root
becomes that directory, so its own path checks are scoped there. To sweep two
repositories at once, trust the second one and open one explorer per repository
in a single message:

```text
/trust add ../other-repo
agent_open {name: "repo-a", cwd: "/abs/repo-a",     agent_type: "Explore", prompt: "…"}
agent_open {name: "repo-b", cwd: "/abs/other-repo", agent_type: "Explore", prompt: "…"}
```

A cwd outside the workspace that was never trusted is refused with the exact
`/trust add <path>` line to run, so a mistyped path cannot become a silent read
of an unrelated tree. The two spawns are approval-gated one at a time; answer
the first with `[a]` and it covers every later `agent_open` in the run, so the
second asks nothing. Each returns immediately, so both children then run
concurrently.

A child's own file tools are scoped the same way, and a path it cannot reach
becomes a question rather than a dead end: the child emits the path-access
prompt into the session that spawned it, so you answer it once and the approval
lands in the trust list both the child and its parent read. `[a]` remembers the
path for the workspace (the same record `/trust add <path>` writes), which is
the durable way to enable a two-repository sweep. A child asking while the REPL
sits idle at its prompt — no turn running — times out after five minutes and
keeps the path untrusted rather than hanging.

## Context forking

`agent_open` starts fresh by default: the child gets its role prompt plus the
task you pass. Use `fork_context: true` when the child should continue from
the parent's current request prefix instead. In fork mode the runtime keeps the
parent prefill/prompt prefix byte-identical where available, appends a
structured state snapshot, then adds the sub-agent role instructions and task
at the tail. That preserves DeepSeek prefix-cache reuse while giving the child
the context needed for continuation, review, summarization, or compaction work.

Use fresh sessions for independent exploration. Use forked sessions when the
task depends on decisions, files, todos, or plan state already in the parent
transcript.

### When to pick which role

- **`general`** — when the task is "do this whole thing", not "go
  look", "design", or "verify". This is the right default; reach for
  a more specific role only when the posture matters.
- **`explore`** — when the parent needs evidence before deciding what
  to do next. Explorers are cheap and fast; open 2–3 in parallel
  for independent regions.
  They should orient first: confirm the project root, read relevant
  `AGENTS.md`/`README.md` guidance in unfamiliar trees, search only the
  likely scope, and return `path:line-range` evidence instead of a narrative
  tour. The role name to use is `explore` or `explorer`.
- **`plan`** — when the parent has an objective but no executable
  decomposition. Planners write artifacts (`update_plan` rows,
  `checklist_write` entries) but don't carry them out.
- **`review`** — when there's already a change and the parent wants
  it graded. Reviewers don't patch — they describe the fix in the
  finding so the parent can dispatch an Implementer if the verdict
  is "fix it".
- **`implementer`** — when the change is already specified and just
  needs to land. Implementers stay tightly scoped: minimum edit, no
  drive-by refactoring, run a quick verification before handing back.
- **`verifier`** — when the parent needs an authoritative pass/fail
  on the test suite or other validation. Verifiers don't fix
  failures; they capture the failing assertion + stack and put fix
  candidates under RISKS.
- **`custom`** — only when the parent needs to constrain the tool
  set explicitly. Pass the allowlist via the `allowed_tools` field
  on `agent_open`.

### Aliases

The model can spell each role multiple ways:

| Canonical     | Aliases                                                          |
|---------------|------------------------------------------------------------------|
| `general`     | `worker`, `default`, `general-purpose`                           |
| `explore`     | `explorer`, `exploration`                                        |
| `plan`        | `planning`, `awaiter`                                            |
| `review`      | `reviewer`, `code-review`                                        |
| `implementer` | `implement`, `implementation`, `builder`                         |
| `verifier`    | `verify`, `verification`, `validator`, `tester`                  |
| `tool_agent`  | `tool-agent`, `toolagent`, `executor`, `execution`, `fin`        |
| `team`        | `teammate`, `swarm`                                              |
| `coordinator_worker` | `coordinator-worker`, `coord_worker`                      |
| `custom`      | (none; explicit `allowed_tools` array required)                  |

All matching is case-insensitive. Unknown values produce a typed
error listing the accepted set, so the model can self-correct on
the next turn.

## Tool inheritance and permission narrowing

A sub-agent's tool surface is a **subset of its parent's effective tools** —
children can never call a tool the parent does not expose (the CodeSmith analog
of Claude Code's `restrictToSubset(parentContext.toolPermissionContext)`). This
holds at every spawn depth:

- A top-level parent (the engine) exposes the full agent surface, so its
  direct children inherit the full surface too — including `agent_spawn`, so
  recursive spawning is preserved.
- A **narrowed** sub-agent (a `custom` role with an explicit `allowed_tools`
  list) exposes only that list. Its grandchildren inherit the narrow set
  rather than re-expanding to the full surface, so a locked-down dispatch
  cannot escalate by spawning a child with broader tools.
- A child's explicit `allowed_tools` request is intersected with the parent's
  effective set before it takes effect — requesting a tool the parent lacks is
  silently dropped, not granted.

The registry execution guard still blocks approval-gated tools (`write_file`,
`exec_shell`, …) unless the parent runtime is auto-approved or the role is
explicitly write-capable (`implementer`, `custom`), so narrowing is layered on
top of — not a replacement for — the approval gate.

### `[subagents].inherit_full_registry` escape hatch

Set `[subagents] inherit_full_registry = true` in `~/.codesmith/config.toml`
(default `false`) to make every child inherit the full agent surface
regardless of the parent's effective set. Use this only for flows that
need the unrestricted surface; the default posture is the subset.

## Concurrency cap

The dispatcher caps concurrent sub-agents at 10 by default
(configurable via `[subagents].max_concurrent` in `~/.codesmith/config.toml`,
hard ceiling 20). When the parent hits the cap, `agent_open` returns
an error with the cap value; the parent should use `agent_eval` to wait for a
running agent to complete, or `agent_close` to cancel a running agent, before
retrying.

The cap counts only **running** agents — completed / failed /
cancelled records persist for inspection but don't occupy a slot.
Agents that lost their `task_handle` (e.g. across a process
restart) also don't count against the cap.

## Stream idle watchdog

A sub-agent runs on the same turn loop as the main turn (the configured
`turn_executor`): its model calls stream, and a stream that produces no
event for the watchdog window is retried, then fails the child, so a
stuck connection can't pin the parent's completion wakeup channel
indefinitely. A long but steadily streaming answer never trips it —
only silence does. The window defaults to `120` seconds; widen it in
`~/.codesmith/config.toml` for providers with long silent gaps:

```toml
[subagents]
api_timeout_secs = 900  # 15 minutes; clamped to 1..=1800
```

Values are clamped to `1..=1800`; `0` and `unset` keep the `120` second
default. Each retry widens the window by the session's
`stream_idle_retry_increment_secs`, as on the main turn.

Known limitations of a child's turn (by design): it carries no
compaction or capacity gate, no approval prompt (its delegated tool
surface refuses or asks path questions through the parent's UI
instead), and no completion delivery for its own children. Execution
limits are the main turn's: a delegated tool call has no blanket cap
(`exec_shell` bounds itself via `timeout_ms`, 120s default / 600s max;
cancelling the child stops a long call), and each response's
`max_tokens` is derived from the provider and model the same way the
main turn derives it (up to 65 536; the `CODESMITH_MAX_OUTPUT_TOKENS`
override applies too). `agent_send_input` messages are delivered in
order at the child's next step boundary (`interrupt` is accepted for
compatibility and no longer discards earlier queued input).

## Lifecycle

Each opened session produces a record whose status is one of:

```
Running → (Completed | Failed(reason) | Cancelled | Interrupted(reason))
```

`Interrupted` fires when the manager detects a `Running` agent whose task
handle is gone — typically after a process restart that loaded the workspace's
persisted state from `.codesmith/state/subagents.v1.json`. The parent can open a
replacement session with the same assignment or treat it as a terminal state.

### Session boundaries

Each `SubAgentManager` instance assigns itself a fresh `session_boot_id` on
construction. Every new session stamps the agent with that id; the workspace
state file records it for restart recovery.

`agent_eval` and the sidebar/status projections focus on current-session
agents by default. Prior-session agents that are not still running are treated
as archived records so the model does not mistake stale work for live work.

Records that loaded from a pre-#405 persisted state file (no
`session_boot_id` field) classify as prior-session because the
manager can't match them to the current boot.

## Output contract

Every sub-agent's final assistant message ends with five sections, in
order, using the exact section headings as Markdown H3s:

```
### SUMMARY    one paragraph; what you did and the headline conclusion
### EVIDENCE   path:line-range citations, commands + exit codes, key findings; one bullet each
### CHANGES    files written or edited, with one-line descriptions; "None." if read-only
### RISKS      what could go wrong / what the parent should double-check
### BLOCKERS   what stopped you; "None." if you finished cleanly
```

The exact format lives in `crates/agent-runtime/src/prompts/subagent_output_format.md`.
The parent reads `EVIDENCE` as a working set for the next turn, so
explorers and reviewers should be precise here.

## Inline results and report recovery

A foreground `agent_run` returns the child's final assistant text. A child can
end on a tool call instead, leaving no final text; `agent_run` then recovers the
child's last assistant text (or, failing that, its last tool result) from the
stored transcript and says where the text came from. If the transcript has
neither, the tool returns the status line plus the `agent_id` and an explicit
`agent_eval` / `handle_read` pointer instead of a bare "completed" line.

The result metadata carries `report_available` (the child produced a final
report), `report_source` (`child_final_text`, `recovered_last_assistant_text`,
`recovered_last_tool_result`, or `none`), and `transcript_handle`. Reports over
50,000 characters are truncated with the `agent_id` in the notice. The
successful completion sentinel carries `report_available`, plus
`transcript_handle` when the child ran in-process and a transcript was stored,
so a summary line shortened by the bounded completion tails still leaves a
recovery path. Foreground children are registered in the manager for the rest
of the process, so `agent_eval` resolves the same id; the record is memory-only
(its transcript handle dies with the process, so it is not persisted).
Background children keep their persisted lifecycle. The transcript payload
records where the child's own messages start so recovery never mistakes the
forked parent prefix for the child's output.

## Scoped agent memory

Sub-agents do not inherit the parent's memory file and do not get the
`remember` tool — it is registered only on the parent's registry.
Instead, a child gets its own opt-in scoped Agent Memory: pass the
`memory` parameter on `agent_open` (`user`, `project`, or `local`
scope, or `{"scope": ..., "snapshot": "none" | "initialize" |
"prompt-update"}`). The child can then maintain a `MEMORY.md` index
and topic files through the `agent_memory_read` / `agent_memory_write`
/ `agent_memory_edit` tools, which are constrained to that sub-agent's
memory directory — no general workspace write privileges, and no
standard write-approval flow.

## Implementation notes

- Source: `crates/cli/src/tools/subagent/mod.rs`.
- Persisted state: `<workspace>/.codesmith/state/subagents.v1.json`. Schema
  version `1` (forward-compatible — new optional fields use
  `#[serde(default)]`).
- `SubAgentRuntime::background_runtime()` starts from `child_runtime()` but
  replaces the turn-scoped child token with a fresh cancellation token, so
  parent turn cancellation does not stop detached background sessions.
- The `is_running` check ignores agents whose `task_handle` is
  `None`; this avoids counting persisted-but-detached records
  toward the concurrency cap.
- `SharedSubAgentManager` is `Arc<RwLock<...>>` — read paths use
  read locks so `/agents` and the sidebar projection don't block
  the main loop during multi-agent fan-out.
