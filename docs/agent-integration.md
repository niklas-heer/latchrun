# Agent integration

Latchrun exposes a local stdio MCP server:

```sh
latchrun --runtime-dir /absolute/private/runtime agent serve
```

It implements protocol version **2025-11-25**, with `initialize`, `ping`, `tools/list` and `tools/call`. Messages are one JSON-RPC object per line; stdout contains protocol messages only. This follows the MCP [stdio transport](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports). There is no HTTP transport, resource/prompt server, sampling or task API.

## Operator setup

Start the service and create the allowed session before connecting the agent. `session up` starts the service when needed and starts, resumes or reloads the session in one idempotent command:

```sh
latchrun session up demo --profile examples/fake.json --for 1w
latchrun inspect demo
```

The explicit form still works: `latchrun service start`, then `latchrun session start demo --profile examples/fake.json`.

For a custom runtime, use the same `--runtime-dir` in every command and the agent configuration. Its parent directory must exist; Latchrun creates/checks the private runtime itself. After service restart, explicitly resume an interrupted session with `session up demo --profile examples/fake.json` (or `session resume`) before asking the agent to execute more work.

Configure your MCP client to launch the absolute Latchrun executable with `agent serve`. Many clients use a configuration shaped like this; the enclosing configuration key and file location are client-specific:

```json
{
  "mcpServers": {
    "latchrun": {
      "command": "/absolute/path/to/latchrun",
      "args": ["--runtime-dir", "/absolute/private/runtime", "agent", "serve"]
    }
  }
}
```

Do not put provider tokens or other secrets in the client configuration. The operator's profile contains provider references, and the guardian resolves the values independently of the agent. The adapter has no tool to create/resume sessions or change profiles.

To leave agents working while you are away, start the session with [`--unattended` and `--allow`](../README.md#frictionless-sessions-and-unattended-work). The adapter cannot grant either itself.

## Tools

The adapter advertises JSON schemas through the MCP [tools interface](https://modelcontextprotocol.io/specification/2025-11-25/server/tools). Unknown arguments are rejected. Session names/IDs and operation IDs use 1–64 ASCII letters, digits, underscores or hyphens.

| Tool | Arguments | Result |
| --- | --- | --- |
| `latchrun_status` | Optional `session` | Session/operation outcomes |
| `latchrun_events` | Optional `session` | Bounded activity metadata |
| `latchrun_inspect` | Required `session` | Environment declarations, provenance and allowed non-secret values; no credential lookup |
| `latchrun_stop` | Required `session` | Stop the session and active commands |
| `latchrun_refresh` | Required `session` | Remove the session's declared references from the shared daemon cache. Other sessions that share those references fetch them again too; entries the session only inherited stay cached |
| `latchrun_extend` | Required `session` and `ttl_seconds` (1–2592000) | Restart an active session's lifetime, and its cached credentials' lifetime, from now |
| `latchrun_cache_status` | None | Shared cache metadata: environment names, providers, fetch time and expiry. No values or provider references |
| `latchrun_cache_extend` | Required `ttl_seconds` (1–2592000) | Restart every shared cached credential's lifetime from now, without contacting a provider |
| `latchrun_run` | Required `session`, `operation`, `argv`; optional `working_dir` | Execute one command the session's policy allows, with null stdin |
| `latchrun_analytics` | Optional `days`: 1, 7, 30 or 90; default 7 | Durable aggregate usage and agent/tool activity |

In `argv`, the command can be an absolute path or a bare name that Latchrun resolves on the session `PATH` (`extra_path` followed by `/usr/bin:/bin`). The session's command rules still apply to the resolved executable. `working_dir` selects a Git worktree of the session project instead of the project directory. It must be an absolute path inside one of the profile's `allowed_worktree_roots`; see [status-only runs and worktrees](../README.md#status-only-runs-and-worktrees).

`ttl_seconds` is checked in the adapter before the service is contacted; values outside 1–2592000 (30 days) return `invalid_duration`. Extending lifetimes widens how long credentials stay in daemon memory, so call the extension tools only when the task authorizes it.

A fake run request after initialization looks like this:

```json
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"latchrun_run","arguments":{"session":"demo","operation":"agent-demo-1","argv":["/usr/bin/printenv","TEST_SECRET"]}}}
```

The tool result supplies both text content and `structuredContent` containing `operation`, `exit_code`, `stdout`, `stderr` and `truncated`. Output has already passed through secret redaction. Each stream retains at most 32 KiB for the response; excess bytes are drained and discarded. Binary output is converted with UTF-8 replacement. A command's nonzero exit appears in `exit_code`; tool/protocol/provider failures set `isError: true` instead.

Each advertised tool call records safe usage metadata after completion. A valid `clientInfo.name` supplied at initialization identifies the client in analytics; otherwise its label is `mcp`. Labels follow the same bounded identifier syntax and do not authenticate the client. Names are fixed advertised labels; arguments/results are never recorded. Nonzero command exits count as failed calls. If recording fails, the original outcome is preserved and a fixed warning appears in text content and `_meta.telemetry_warning`; do not repeat the command to recover telemetry. Unknown tool names are not recorded. See [analytics and external reports](analytics.md).

There is no live output streaming, stdin, resize or TTY tool. Use the CLI's `--stdin`/`--tty` modes for interactive commands. The adapter has no `--shell` convenience tool; an approved shell can only be invoked through the same exact argv rule as another command.

## Instructions for an agent

A short integration instruction can be:

> Use only the operator-designated Latchrun session and its approved commands. Supply a new operation ID for each deliberate execution. Never request credential values or place secrets in arguments. If a response is lost, inspect session status before doing anything else; do not retry automatically. Report unknown outcomes for reconciliation. Stop, refresh or extend access only when the task authorizes that control action.

An operation ID is reserved durably before command launch and cannot be reused, including after pruning or service restart. `latchrun_status` and `session reconnect` inspect an outcome; they do not replay the command or old output. If an outcome is unknown, inspect the external effect and obtain whatever authorization the task requires before deliberately submitting a new operation ID. The journal is not a transaction with a remote API.

The adapter processes requests serially. While one run is active, use another adapter process, the CLI or dashboard for status/stop. MCP cancellation notifications are not implemented. Losing the adapter/client connection does not cancel an accepted operation; its normal deadlines and session controls remain active.

## Scope of protection

The tools expose pre-created sessions, bounded metadata and redacted results. The agent receives no provider reference or credential endpoint; `latchrun_cache_status` removes references before replying. Dashboard and CLI inspection share the same safe metadata rules; only explicitly exposed non-secret environment values are visible.

The OS user and profile author are trusted. An agent with independent unrestricted shell access can invoke the service CLI or socket itself, so this adapter is not whole-agent confinement. Optional [sandboxing](sandbox.md) restricts approved children. It cannot prevent a child from disclosing an injected credential through encoded output or permitted files/network access, and it does not reduce the credential's remote permissions.
