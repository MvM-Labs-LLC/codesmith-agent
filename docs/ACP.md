# ACP agent

CodeSmith speaks the [Agent Client Protocol](https://agentclientprotocol.com)
over stdio. Editors and control planes that drive ACP agents — Zed, t3code,
and any custom ACP client — launch `codesmith serve --acp` and get a full
coding agent with CodeSmith's tools, sessions, and configuration.

## Quick start

```sh
codesmith serve --acp
```

The process reads newline-delimited JSON-RPC on stdin and writes
protocol-clean JSON on stdout; logs go to stderr. It loads
`~/.codesmith/config.toml` (or `CODESMITH_CONFIG_PATH`) like the REPL, so a
client can drive an already-configured CodeSmith install.

Provider credentials can also arrive through the environment:
`CODESMITH_API_KEY`, `CODESMITH_PROVIDER`, `CODESMITH_MODEL`,
`CODESMITH_BASE_URL`, `CODESMITH_AUTH_MODE`. Use `CODESMITH_HOME` or
`CODESMITH_CONFIG_PATH` to isolate a second account or profile.

### t3code

1. **Settings → Providers → Add provider → Show more → Local ACP command**
2. Executable: `codesmith`
3. Arguments, one per row: `serve`, `--acp`
4. Environment: the credentials/config variables above
5. Keep CodeSmith's own approval policy at `suggest` (do not set
   `CODESMITH_YOLO` or `approval_policy = "auto"`), so t3code's Supervised
   mode can see and answer approval requests.

The same install can be added to the ACP Registry instead; see
[Registry](#registry) below.

## Session surface

| Method | Behaviour |
| --- | --- |
| `initialize` | Reports protocol version 1, model/mode/command/elicitation capabilities. |
| `session/new` | Creates a live session for the client's `cwd`; returns `models` and `modes`. Accepts `mcpServers`. |
| `session/list` | Lists saved sessions, newest first, scoped to `cwd` when given. |
| `session/load` / `session/resume` | Reloads a saved session and replays text, reasoning, tool calls, and tool results with `_meta.isReplay`. Returns `models` and `modes`. |
| `session/prompt` | Runs one engine turn; text, reasoning, and tool calls stream as `session/update`. |
| `session/cancel` | Cancels the in-flight turn; the prompt answers `cancelled`. |
| `session/close` | Forgets the live session; the saved record stays. |
| `session/delete` | Releases the live session and removes the saved record (idempotent). |
| `session/fork` | Opens a new live session on the source session's transcript; nothing is written until the fork completes a turn. |
| `session/set_model` | Switches the conversation's model; the saved record follows. |
| `session/set_mode` | Switches between `agent` and `plan`. |
| `session/request_permission` | Server → client, for approvals, path access, and sandbox elevation. |
| `elicitation/create` | Server → client, for `request_user_input` when the client advertises form elicitation. |

**Models.** `session/new` reports the configured model plus `auto`
(per-request routing). A client may send any model id through
`session/set_model` (t3code's custom-model entry); each prompt carries the
selection, and a live engine also receives `Op::SetModel` so compaction
windows follow.

**Modes.** Only `agent` and `plan` are offered. There is deliberately no
auto-approving mode: a client that supervises approvals must stay able to
see them. `yolo` and `coordinator` remain CodeSmith configuration. Agent mode
asks for every file write here, unlike the REPL, where a write to an ordinary
workspace file runs unprompted ([GUIDE.md](GUIDE.md), "Modes") — that standing
rule is a host opt-in only the REPL turns on.

**Commands.** `available_commands_update` advertises `compact`; sending
`/compact` as a prompt runs manual compaction instead of a model turn, and
the prompt answers when compaction completes.

**Images.** `promptCapabilities.image` is advertised only when the
configured model supports vision. Image blocks are admitted through the
same durable attachment store as the REPL and HTTP turn API; an image-only
prompt carries the `[image]` text placeholder providers round-trip.

**Saved sessions are shared.** An ACP session is the same
`~/.codesmith/sessions/<uuid>.json` record the REPL writes. A conversation
started in the editor continues with `/resume` in the terminal, and the
other way round. `session/load` adopts the record's model.

## MCP servers

`session/new`, `session/load`, and `session/fork` accept ACP `mcpServers`
(`stdio`, `http`, `sse`; ACP-tunneled `acp` entries are skipped because the
server does not advertise that capability). Client servers are merged over
the user's `mcp.json` (client wins on a name collision) into a per-session
file with mode `0600`; the engine reads that file for the session, and the
file is removed when the live session is released. Changing the set requires
a new `session/new` or `session/load`.

In t3code this is what makes the T3 MCP tools available: t3code injects its
server over HTTP (CodeSmith advertises `mcpCapabilities.http` and `.sse`) or
stdio.

## Permissions

Everything gates fail closed: an error, a cancellation, a timeout, or an
unrecognized answer refuses the call.

- **Tool approval** — `session/request_permission` offers allow once / allow
  for this session / deny. "Allow for this session" remembers the approval
  grouping key for the live session; it is not persisted.
- **Path access** — a tool touching a path outside the workspace asks with
  the path in `locations` and `rawInput`. Allow once grants it for the turn;
  "allow for this session" also persists the path to the workspace trust
  list, exactly like the REPL's `/trust add`.
- **Sandbox elevation** — asks for a one-shot retry with the mode's sandbox
  policy; there is nothing to remember for later calls.
- **User input** — `request_user_input` becomes an `elicitation/create` form
  (one required string enum per question). Clients without form elicitation
  get the same cancellation `codesmith exec` reports.

## Registry

`scripts/acp-registry-manifest.py` builds the ACP Registry entry from the
release bundles:

```sh
python3 scripts/acp-registry-manifest.py \
  --bundles-dir bundles \
  --version 0.12.0 \
  --base-url https://github.com/camilesing/CodeSmith/releases/download/v0.12.0 \
  --output bundles/codesmith-acp-agent.json
```

It emits the `version` + `agents` envelope with one `distribution.binary`
target per platform (`darwin-aarch64`, `darwin-x86_64`, `linux-aarch64`,
`linux-x86_64`, `windows-x86_64`), each carrying the archive URL, the
in-archive `cmd`, and its SHA-256. The release workflow runs it after
building the bundles and attaches `codesmith-acp-agent.json` to the release,
so the entry can be submitted to the public ACP Registry (an external
repository) with the release itself.

The `linux-riscv64` bundle has no ACP Registry platform key and is
intentionally skipped.

## Known limitations

- ACP v2 is not negotiated: the server answers `protocolVersion` 1, so v2
  config options and `usage_update` are not sent. Clients use the v1
  model/mode fallback.
- `session/fork` forks the current session head; there is no fork from an
  earlier turn (`_meta` turn refs are ignored).
- Audio prompts are not supported; image prompts depend on the configured
  model's vision capability.
- ACP-tunneled MCP transport (`mcpCapabilities.acp`) is not implemented.
- One prompt is in flight per session; a second is refused. Steering is the
  client's queue, not the agent's.
- `session/list` has no paging; the store's retention cap bounds it.
- Allow-for-session grants live with the live session, except path access,
  which persists through the workspace trust list.