# Codex backend

Atelier detects your installed Codex CLI. To always use it as the
[main AI](configuration.md#main-ai), choose `codex` in `/config` or set
`backend = "codex"` under `[defaults]`. Codex handles authentication,
model requests, the agent loop and conversation storage. Sign in with `codex login` if needed. Atelier's `/login` belongs to
the separate [ChatGPT backend](chatgpt.md).

```sh
atelier doctor --offline
atelier
atelier --continue
atelier --mode plan -p "Explain the build" --output-format json
atelier -p "Summarize the changes" --output-format stream-json
```

Atelier looks for `codex` on `PATH`, then checks `~/.npm-global/bin/codex`. Set
`ATELIER_CODEX_BIN` to override both. Run `atelier doctor --offline` to see
which executable Atelier found. A Codex session can launch
[Claude workers](workers.md#choosing-a-worker) with `"agent":"claude"`.

## Conversations and models

- Codex chooses its default model unless you set `ATELIER_MODEL`. Use
  `/models` to list models and `/model <name>` to change the next turn's
  model. Provider prefixes, variants, per-command model overrides and
  `/effort` are unavailable on this backend.
- Atelier sends project context and instructions inside an
  `<atelier-context>` block when they change. Codex also loads its own
  instructions. `/image` attaches images to the next message.
- `--continue` resumes the thread whose ID is in `codex-thread` in the
  [project state directory](sessions.md#where-atelier-keeps-a-projects-state).
  `/new` starts fresh. Codex stores and compacts the transcript.
- During tool calls, atelier can send queued messages to the active turn.
  Ctrl-C requests an interrupt. Closing the session ends the app-server
  process, including any work it still has running.

## Tools and permissions

On Unix, atelier registers its tools as the `atelier` MCP server using the
same private [relay](claude.md#how-ateliers-tools-reach-claude) as the
Claude backend. Reserve that server name in your Codex configuration. A
request to use this relay passes through to atelier, which checks the actual
tool call against its [permissions](permissions.md) and hooks. The relay
also exposes tools from MCP servers connected to the session. Codex runs
its own subagents.

**Codex's built-in tools remain enabled.** Codex controls which native
calls need approval. Atelier can only apply rules to the ones Codex asks
about. For example, Codex can run a sandboxed command without consulting
atelier's `bash` rules. Codex's own MCP servers and project trust settings
also apply independently.

| Atelier mode | Sandbox requested from Codex | Approval policy |
|---|---|---|
| `plan`, [`delegate`](workers.md) | Read-only | No escalation |
| `ask-edits` | Read-only | Ask for untrusted actions |
| `auto-edit`, `yolo` | Workspace write | Ask for untrusted actions |

Atelier handles native command requests as `bash` and file requests as
`edit` for each named path. Unattended requests require permission under
atelier's policy. Broader permission grants and unsupported forms are
declined. Even in `yolo`, atelier requests a Codex sandbox. A tool call
that runs through the relay always goes through atelier's own checks.

## JSON integration

Atelier starts [Codex App Server](https://learn.chatgpt.com/docs/app-server)
over stdio. It exchanges one JSON-RPC message per line, omitting the
`jsonrpc` field. After `initialize` and `initialized`, it opens a thread with
`thread/start` or `thread/resume` and sends each prompt with `turn/start`.
It handles server requests, streams text and reasoning, and waits for the
matching `turn/completed`. See [the bridge](../src/codex/mod.rs) and
[event handling](../src/codex/events.rs).

Programs driving atelier use the usual [headless JSON](headless.md),
[`atelier serve`](protocol.md) or [`atelier acp`](acp.md).
The output uses atelier's event format. For scripts that want the raw Codex
event stream directly, Codex also offers
[`codex exec --json`](https://developers.openai.com/codex/noninteractive/).

Codex app-server has no equivalent of atelier's per-prompt request cap.
A prompt with `--max-turns` or `max_turns` fails before the turn starts.
`atelier review` and `atelier debug prompt` require atelier's own loop.

## Verification

`cargo test --test codex` drives a scripted app-server through the real
atelier binary. The bridge was also checked on Linux with Codex CLI 0.177.4
and a local mock Responses API, including a read through the relay,
streaming, token usage and immediate resume. That check used no account.
