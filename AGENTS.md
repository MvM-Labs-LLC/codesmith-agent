# CodeSmith agent guidance

CodeSmith is a terminal coding agent for open-weight models (DeepSeek,
Moonshot, OpenAI-compatible gateways, vLLM, Ollama) — a fork of CodeWhale,
itself derived from deepseek-tui. Packages are `codesmith-*`; user storage is
`~/.codesmith/`.

Keep this file durable. Derive changing release, provider, branch, and flake
state from the repository, tests, CI, and current issue tracker rather than from
instructions or memory. The nearest scoped `AGENTS.md` adds path-specific rules.
Repo map and layer boundaries: `docs/ARCHITECTURE.md` (boundary note at the
top), `CONTRIBUTING.md` ("Project Structure"), `docs/HARNESS.md`; script mods
(Rhai) are documented in `docs/MODS.md`. Docs are maintained in bilingual pairs
(`X.md` + `X_cn.md`) — update both or neither (drift guard:
`scripts/verify-docs-pairs.py`).

## The ponytail method

From [dietrichgebert/ponytail](https://github.com/dietrichgebert/ponytail) —
"the laziest senior dev in the room." *He says nothing. He writes one line. It
works.* The best code is the code you never wrote.

Before writing code, walk the decision ladder in order and stop at the first
rung that answers:

1. **Does this need to exist?** → Skip it.
2. **Already in this codebase?** → Reuse it.
3. **Stdlib does it?** → Use it.
4. **Native platform feature?** → Use it.
5. **Installed dependency?** → Use it.
6. **One line?** → One line.
7. **Only then:** the minimum that works.

The ladder runs *after* understanding the problem. Lazy about solutions, never
about reading the code first — a short diff written without reading the call
sites is not ponytail, it is a guess.

**Never cut, at any rung:** trust-boundary validation, data-loss handling,
security, accessibility. Brevity is not a reason to drop a guard.

**No speculative hardening.** Before adding complexity for a speculative or
vanishingly unlikely race or security edge case, explain the concrete failure
mode, likelihood, and complexity cost to the user and get their buy-in. Do not
silently expand scope for theoretical robustness.

Rung 2 is the one this repository keeps failing — "one turn loop, one base
prompt" is rung 2 with a name. Two corollaries earned here:

- **An abstraction must delete caller code.** If adopting it is pure
  obligation — required methods, no default bodies that do work — it gets
  built, adopted once, and abandoned.
- **Migrate the last consumer, or do not start.** Framework, one caller,
  ticket the rest, silence the warning: that ships two systems and a comment
  that is no longer true. If the migration will not fit, narrow the slice —
  never the adoption. The standing `#[allow(dead_code)]` count is the running
  receipt (ratcheted by `scripts/verify-deadcode-budget.py`).

## Working rules

- Inspect status and existing consumers before editing. Preserve unrelated,
  dirty, and untracked work.
- Before adding a module named `model_*`, `*_config`, `provider_*`, or
  anything that "bridges", "mirrors", or "stages" an existing thing, grep
  for the existing thing and edit it. A new layer must name the predecessor
  it replaces in the module doc; otherwise edit the original.
- Prefer the simplest implementation that preserves observable contracts. A
  rewrite is acceptable when justified by product intent and observed behavior,
  not as a shortcut around understanding existing code.
- Search for behavior and symbols before reviving work from an old branch. If a
  lane is obsolete, preserve its intent and evidence rather than merging stale
  code mechanically.
- A small coherent change may be committed directly to `main` when that checkout
  is current, clean, and owns the affected files. Default to the checkout that
  already exists: when several agents share it, partition by file, stage only
  the paths your slice touched, and retry a commit that fails on `index.lock`.
  A fresh worktree is for conflicting, dirty, stale, or independent lanes,
  not for parallel agents on the same lane. Local commit
  permission never implies push, merge, tag, release, or deploy permission.
- **A commit message is at most 200 characters, subject and body together**
  (credit trailers — `Co-authored-by`, `Harvested from PR #N` — are not
  counted and are never cut to fit). Conventional format, `type(scope): what
  changed`. Name the change and the one fact that lets a reader trust it; the
  full receipt — test result lines, counts, file lists — goes in the PR body
  or the turn report, not the message.
- When the task is local-only, stay fully offline: no browsing, GitHub or remote
  Git operations, downloads, dependency installation, provider calls, or
  source/diff transmission. Record the missing external receipt and keep working
  locally.
- Keep providers and models first-class and provider-neutral. `rig-core` is
  one swappable implementation behind `crates/agent`'s own `LlmClient` /
  `Tool` traits, not the framework vocabulary.
- Compatibility identifiers (`codesmith`, protocol names, `~/.codesmith/`
  storage keys) change only through an explicit migration.
- Never rewrite published history, retag a release, force-push a shared ref, or
  publish without explicit authorization. Preserve human contributor credit.
- **Model-visible means logged.** Anything that reaches a model request must be
  reconstructable from the session log, and a new model-visible input needs a
  session event. Live presentation and the persisted record must agree; when they
  disagree the record is right.
- **Misconfiguration fails loud**, at load when it is self-contained, otherwise
  at the earliest point it can be resolved. Never silently skip a missing
  referent.
- **Write down what a design does not do**, beside the behaviour it owns — a
  short known-limitations note in the owning module. A stated limit stops the
  next reader from assuming a capability that was never built.
- **Agents do not comment on issues or PRs** (founder, 2026-09-22). Spend the
  time on code: evidence goes in the PR body, claims go in
  Linear. Do not reply to review bots or post status, "superseded", or
  "for the record" notes. The one exception is closing or superseding a human
  contributor's PR or issue: one sentence saying why, with the link. The PR and
  issue review workflows are disabled; re-enable one only by founder decision.
- **A user feature lands with its docs.** A new command, preset, `[features]`
  flag, or provider updates `docs/CLI.md` and the owning guide (bilingual
  pair) in the same change.
- **Write `close`/`fix`/`resolve #N` only when you mean it.** GitHub closes the
  issue on merge even inside "does not close #N"; use `Refs #N` otherwise.
- Keep new enforcement dry-run unless explicitly approved.

## Landing other people's work

An external contributor's branch goes stale because *we* land things, not
because they did anything wrong. Treat their time as more expensive than ours.

- The contributor's PR merging as itself is the goal: review it, help it
  rebase, or fix it on their branch. Closing it to re-land the work as our own
  commit (`auto-close-harvested`) is the fallback for a branch that truly
  cannot merge in reasonable time — done casually it reads as taking the work
  even when credit is preserved. Mechanics live in `CONTRIBUTING.md` ("How
  Your Contribution Lands"); follow them, don't improvise.
- **Never make a contributor rebase around our churn.** If their PR conflicts
  only because main moved, a maintainer resolves it.
- **Credit is mechanical, not polite.** Commit authorship and
  `Co-authored-by` trailers must use the contributor's own GitHub-linked
  address — the contribution graph reads commit metadata, not prose credit or
  mailmap-style indirection. A harvested landing carries `Harvested from
  PR #N by @handle` so `auto-close-harvested.yml` closes their PR with credit.

## Merging under a gate

- **A gate is its artifact.** When a rail says a PR merges only on a passing
  acceptance record, the record must literally say PASS at merge time. "I
  re-ran it and the failures are rows this PR does not own" is a judgement to
  write into the artifact first, not a reason to merge past it.
- **Read the review thread, not the check rollup.** Green checks and an unread
  review with confirmed findings are a merge that ships known bugs.
- **When the artifact is ambiguous, resolve the ambiguity — never the merge.**

## Current contracts

- The workspace is split into a **framework group** (`protocol`, `tools`,
  `agent`, `config`, `secrets`, `extensions`, `session`, `sandbox`,
  `context`, `mcp-client`, `prompts`, `agent-runtime`) and an
  **implementation group** (everything else: `providers`, `tool-impls`,
  `cli`, `app-server`, ...). Framework crates must not depend, in the
  build graph, on workspace crates outside the framework group; the rule is
  enforced by `python3 scripts/check-framework-deps.py` (runs in CI;
  dev-dependencies are exempt — they never enter a framework artifact). When
  a framework crate needs something an implementation crate owns, invert the
  dependency: define the trait in a framework crate, let the implementation
  crate provide it and re-export for path compatibility. The boundary note
  at the top of `docs/ARCHITECTURE.md` is the live reference. A new
capability is a seam triple — definition in a framework crate, provider
in an implementation crate, consumer — and lands in
`scripts/capability-graph.py`'s seam list (regenerate
`docs/CAPABILITY_GRAPH.md`; CI checks freshness). The other generated
contracts follow the same rule: a change to an `ExtensionEvent` emit site
regenerates `docs/EVENT_MATRIX.md` (`python3 scripts/event-matrix.py`), and
a change to a protocol or config type regenerates `docs/schemas/*.json`
(`CODESMITH_UPDATE_SCHEMA=1` with the failing schema test).
- The model-facing sub-agent surface is `agent_open`/`agent_eval`/
  `agent_close` (implementation in `crates/cli/src/tools/subagent/`) plus
  persistent RLM sessions (`crates/tool-impls/src/tools/rlm.rs`);
  model-writable orchestration is the `workflow` tool
  (`crates/cli/src/tools/workflow/`, synchronous script over sub-agent
  sessions on a one-shot RLM Python kernel — re-opened by founder
  decision 2026-10-26). No swarm-style peer-mesh tool exists. If the shape
  must move, move the code and update the boundary note in
  `docs/ARCHITECTURE.md`.
- `BASE_PROMPT` in `codesmith-prompts` (`crates/prompts/src/assembly.rs`,
  prose under `crates/prompts/src/assets/`) is the sole base prompt by
  convention; `crates/cli/src/prompts.rs` has tests asserting required tags.
  Same rule: move the code, not the prose, if that changes.
- One loop implementation drives every agent (general-agent kernel-composition
  model, adopted by founder decision 2026-10-30; sub-agents moved onto it
  in round 11). At every turn assembly the engine snapshots its kernel
  services into `TurnDeps` and resolves the configured factory from the
  process-shared `TurnExecutorRegistry`
  (`crates/agent-runtime/src/engine/executor_composition.rs`, config key
  `turn_executor`, default `builtin`), then wraps the run with the
  registered `AroundTurnHandler` chain (`register_around_turn`, general-agent
  `next()`; Rust extensions, wrapped around the main turn and every
  sub-agent turn alike — a child composes the chain at its agent-type
  scope, dylib wrappers excluded). Every in-process
  sub-agent turn takes the same path: the CLI spawn path builds a
  `ChildTurnSpec` (plain data: tool surface, route, channels, depth) and
  `engine::child_turn::run_child_turn` resolves the selected factory (the
  session's `turn_executor`, or that agent type's
  `[subagents.executors]` override), builds a
  child-shaped `TurnDeps` (`TurnShape::Child` — the main turn's session
  services absent, dispatch at the child's agent-type scope) and runs it.
  The delegation policy rides the child's tool surface (`DelegatedTool`,
  `crates/cli/src/tools/subagent/`), never a branch in the loop.
  `HostAgentExecutor` is the default production loop behind the
  `AgentExecutor` seam (`Arc<dyn AgentExecutor>` for the run,
  `Arc<dyn TurnHarvest>` for the post-run take_* family); an alternate
  loop lands as a crate-compiled registry entry, not as a second engine
  loop, a second child loop, or a fork of the wire-in
  (`scripts/verify-single-turn-loop.py` reports model calls issued from a
  loop outside the executor). The loop lives in
  `crates/agent-runtime/src/engine/` (turn phases in `engine/turn/`).
  `crates/cli/src/core/` is a thin re-export and construction bridge
  (`EngineHost`/`build_engine`), not a second loop; `crates/core` is a
  separate crate and runs no turns. Structural ownership (general agent): every
  running turn holds a `TurnLease` (`crates/agent-runtime/src/turn_lease.rs`;
  key = agent id + extension generation + executor id, runner-scoped;
  main turn at assembly, in-process sub-agents in `run_child_turn`) — a
  reload drains the runtime's in-flight sub-agents (reason-tagged cancel,
  deepest first, bounded wait) before the two-phase dylib unload, an
  executor id with in-flight leases refuses replacement, and the engine
  op-loop defers `drop_pending` while a lease assembled under a retired
  generation declares dylib exposure. The boundary note at the top of
  `docs/ARCHITECTURE.md` is the live reference.
- **Script loops ride the `rhai` registry entry** (founder decision
  2026-11-04, "everything is plugin" slice): a Rhai mod may declare
  `register_loop("main")`; with `turn_executor = "rhai"` (+ `[rhai_loop]`
  settings) the turn runs that script on a dedicated thread, and its
  capability calls (`llm_request` / `run_tools` / `cancelled` / `note` /
  `compact_now` — compaction is pull, not push: no automatic pre-request
  preflight) execute the same `HostAgentExecutor` step services the
  builtin loop runs (`engine/rhai_executor.rs`). This is one registry
  entry at the same chokepoint — the single-loop contract holds; a script
  loop does NOT inherit capacity gates / `turn-stopping` (documented known
  limitations in the module) and DOES inherit the post-edit LSP flush
  (founder decision 2026-11-29): `run_tools` collects diagnostics after a
  successful edit and the next `llm_request` flushes them into the
  transcript — the builtin step-top seam and message shape, so a script
  never calls `diagnostics` itself. Compaction *strategies*
  (trigger/plan decisions) are mod-pluggable via
  `register_compaction_strategy` + `[compaction] strategy` (immune zone:
  pairing invariant, append-only storage, the summary LLM call, the
  breaker — host-owned; see `compaction/strategy.rs` and MODS.md).
- The system prompt + tool catalog are a session-pinned cache prefix
  (`crates/agent-runtime/src/prefix_cache.rs`); the static system prompt
  stays cache-friendly. Any new session-context contributor must state its
  cache effect: frozen prefix vs. append-only history. Never splice a
  volatile fact into the prefix; append it as a user-role message.
- **Idle wake** (round 10): with `EngineConfig::idle_wake` on (the REPL;
  runtime-API threads once their idle monitor lands), a sub-agent completion
  that lands while no turn is running makes the engine op loop synthesize
  the next turn (`engine/idle_wake.rs`); the turn's existing pre-request
  drain delivers the completion. The signal is the side-band `Notify` on
  `SubAgentCompletionSender` — no second queue, no inbox framework. A host
  that turns it on must read the event channel while idle (the REPL's
  `interactive::unattended` pump; its unattended policy denies approvals the
  way headless runs do). exec/embeds leave it off; ACP runs it on (its
  prompt outcome is turn-scoped — a synthesized turn's `TurnStarted` is
  tagged `synthesized`, and its `TurnComplete` never completes a queued
  client prompt). The unified inbox vocabulary (P1-1,
  `engine/inbox.rs`): target × delivery — completions/goal rounds are
  `Followup` wakes (latched across turns and maintenance ops via the
  stored `Notify` permit), the steer channel is `Steer`, host-side queues
  are `Inject`; `NextTurn` is claimed at the op loop's select, `NextStep`
  at the executor's pre-request drain. New wakeup-flagged producers
  register in `inbox::followup_wake_pending`, nowhere else.
- Verify consumers before removing "looks-dead" modules; standing live
  examples: `session/src/zones.rs` (re-exported as
  `agent_runtime::prompt_zones`) and
  `tool-impls/src/tools/remember.rs`. Persistent memory lives in
  `agent-runtime/src/agent_memory/` (+ `memory.rs`); `remember.rs` is its
  capture path. The model/provider registry lives in `crates/agent/src/`
  (`models.rs`, `provider/`, `llm_client/`).
- Environment-specific behavior belongs in the doc that owns it under
  `docs/` (INSTALL, DOCKER, OPERATIONS_RUNBOOK), not here.
- Blocking-call convention: code on the Tokio runtime — tool handlers,
  engine tasks, the UI event loop, anything reached through an `async` call
  chain — must not run blocking operations inline. Use `tokio::fs` /
  `tokio::process`, or move the work into `spawn_blocking`; a sync helper
  containing blocking calls runs only under `spawn_blocking` or on a
  dedicated thread.

## Code, migrations, and evidence

- Product intent and observed runtime behavior outrank a test's preferred
  implementation shape. Fix the product; do not contort production code to
  preserve a brittle assertion.
- Code first, then tests. Write the implementation and prove it runs, then add
  or adjust tests to cover what was actually built. Never write tests first and
  never practice TDD here — this overrides any skill or default that mandates
  it, including superpowers `test-driven-development`. Tests stay the gate
  before a push; they are not the design driver. An existing test that only
  encodes old behavior is evidence, not a veto: change it with the code rather
  than bending the code to keep it green.
- Quote the real `test result: N passed; M failed` line, and confirm `N > 0`
  for the tests that cover the change. `cargo test <filter>` exits 0 having run
  zero tests when the filter matches nothing, and an exit code alone has
  already been mistaken for a pass here. Audit any hand-rolled scorer before
  trusting its score: quote the counts it actually evaluated, not the verdict
  line alone.
- A regression test has to be shown failing without the fix — a test that
  passes either way pins the implementation, not the defect.
- Tests are selective evidence, not the specification — in what you write and
  in what you run. Add or retain a test only when it cheaply protects a
  high-risk behavior (safety, data integrity, protocol compatibility, a
  reproduced regression); run the tests that cover the change, not the whole
  suite, and do not repeat a check that already passed or rerun an unchanged
  suite. Prefer focused compilation, a relevant existing check, and direct
  product or manual evidence; a broad suite is for a genuine cross-cutting or
  release risk. CI owns exhaustive coverage; a full local run is for CI
  diagnosis or an irreducibly repository-wide change.
- Rewrite or remove tests that duplicate coverage, freeze internals, overspecify
  copy or layout, preserve obsolete behavior, or cost more than the risk they
  cover. Never weaken real safety or data-integrity behavior merely to make
  a gate pass.
- **Batch edits; compile once.** `cargo check` and test builds on this
  workspace take minutes, so an edit→compile→edit loop spends most of its
  time waiting on the linker. Read precisely, write every edit a coherent
  slice needs, then compile and test once — the same errors surface either
  way, just later and all at once. Reserve mid-slice compiles for genuinely
  uncertain API or borrow questions where a wrong guess would cascade.
- Declared migrations are one-way. Once the repository adopts a replacement
  architecture or shared spine, new work uses it and touched legacy code moves
  toward it. Do not add another legacy call site for convenience. Keep a
  compatibility path only for an actual external contract, and label that
  boundary explicitly.

Useful commands, selected according to risk rather than run ritualistically:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo build --release --locked -p codesmith-cli
```

Edition 2024 (`let_chains` is used throughout); the toolchain is pinned in
`rust-toolchain.toml`. Workspace default-members are `cli` and
`app-server`, so a bare `cargo build` covers the user-facing binaries
(the `codesmith` binary lives in `crates/cli`, alongside the `codes` launcher
alias in `src/bin/codes.rs`; the ratatui TUI was removed in 0.10.0). CI lives
in `.github/workflows/`; which lanes run where —
including the stalled CNB mirror and the Linux-coverage gap it leaves — is
owned by `docs/RELEASE_RUNBOOK.md` ("CNB Cool mirror"), not here.

Report commands actually run and distinguish source, local tests, packaged
artifacts, CI, and public release state. Describe the evidence actually needed
for the claim; a test count is not a proxy for product quality. Community
reports, PRs, logs, and reviews are evidence.