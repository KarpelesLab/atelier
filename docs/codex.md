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
  model. Provider prefixes, custom request variants and per-command
  model overrides are unavailable on this backend.
- `/effort high` sets reasoning effort on the next and subsequent turns.
  `/models` shows supported levels when Codex reports them. Use
  `/model name#high` to pick both at once, or set `ATELIER_EFFORT=high`
  to use the CLI's default model. The environment variable takes precedence
  over a suffix in `ATELIER_MODEL`. A bare `/model` change keeps the level.
  `/effort` shows the override. `/effort off` restores the CLI configuration
  or the model's reported default. Codex keeps effort in its own thread,
  so omitting an override on resume can keep the previous level.
- Atelier sends project context and instructions inside an
  `<atelier-context>` block when they change. Codex also loads its own
  instructions. `/image` attaches images to the next message.
- `--continue` resumes the current thread from the
  [project state directory](sessions.md#where-atelier-keeps-a-projects-state).
  `/new` starts fresh and preserves earlier [sessions](sessions.md).
  Codex stores and compacts the transcript.
- During tool calls, atelier can send queued messages to the active turn.
  Ctrl-C requests an interrupt. Closing the session ends the app-server
  process, including any work it still has running.
- A [background job](tools.md#bash) started with atelier's `bash` tells
  Codex when it ends: in the active turn, the way a queued message is
  sent, or — when the session is idle — in a turn atelier starts for it
  (`⏰ a turn for what ended in the background (1 of 5 without you)`).
  That turn never starts while you are typing, and at most `wake_max` of
  them (default 5) start before you type again. The rules are those of the
  [Claude backend](claude.md#when-a-background-job-ends).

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
In read-only modes the relay uses Codex's
[`default_tools_approval_mode`](https://learn.chatgpt.com/docs/config-file/config-reference)
to pass calls directly to those checks. Other servers keep their own policies.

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

`atelier debug prompt` requires atelier's own loop.

## Step limits

Use `--max-turns N` for print, review and ACP, or `max_turns` on
[`turn/start`](protocol.md#turnstart). The limit starts over for each
prompt. Follow-ups requested by a turn-end hook share the original limit.

Atelier counts distinct Codex usage reports. A final answer on the last
step can succeed. When a tool would require another model response, Atelier
interrupts the turn at the start of that tool on the last step. For example,
`--max-turns 1` allows a direct answer and stops a tool loop. With missing
or delayed usage, Atelier counts separate tool rounds conservatively.
Overlapping calls share a round. Serial calls can exhaust the limit early.
The result is `max_turns` (exit 3), or `max_turn_requests` in ACP.

Each usage report also counts immediately toward the
[session budget](configuration.md#session-spending-limit). Once a limit
is reached, Atelier stops relaying calls and approvals and sends
[`turn/interrupt`](https://learn.chatgpt.com/docs/app-server) if the turn
is still running. Codex controls its own requests and native tools.
Work already started can finish before cancellation arrives. Internal
requests that produce no visible tools or usage can escape the count.

## Read-only review

[`atelier review`](headless.md#atelier-review) opens a fresh ephemeral
thread with a read-only sandbox, disables native shell tools, apps, plugins
and hooks, and disables configured MCP servers for that thread. The Atelier
relay offers only inspection tools. If Codex cannot report the configured
servers or confirm the sandbox, the review stops before sending the diff.
Reserve the server name `atelier` for this relay.

## A session with a role

A session that is not a coding session — the
[Manager agent](manager.md#the-manager-agent) is the one there is — has
instructions and a tool set of its own, and works with the tools atelier
relays and none of Codex's. Whatever the session's mode, which is about
what atelier's tools may do:

- Its role is the thread's developer instructions, in place of what atelier
  tells Codex about a coding session. Codex's own base instructions are
  left as they are.
- The thread is opened, and each turn started, with a read-only sandbox, no
  network access and an approval policy that grants no escalation: what the
  sandbox refuses is refused, and Codex cannot ask for more.
- Codex's native tools are switched off: the shell, image viewing, its own
  agents and goals, apps, plugins, hooks and web search, and its question
  to the user — the session has atelier's `ask` for that. The list of
  Codex's skills is left out of what the model is told. Its configured MCP
  servers are disabled for the thread.
- A native request that reaches atelier all the same is refused.

Codex still offers the model some tools of its own, which atelier cannot
take away. With Codex CLI 0.179.0:

- **The MCP resource tools** — `list_mcp_resources`,
  `list_mcp_resource_templates`, `read_mcp_resource`. Codex adds them to
  every thread that has an MCP server, and atelier's relay is one; to a
  model of its own catalog it offers them even without a server. No
  feature, configuration key or key of a server's entry removes them, and
  a server that declares no resources is no exception. They reach only
  the servers enabled for the thread, which is the relay alone, and the
  relay has no resources: the two lists come back empty, and a read
  fails with `method not found`.
- **What the model's entry in Codex's model catalog brings.** The catalog
  decides how a model is given its tools, and that wins over the features
  atelier switches off. A model of the code-mode kind (most of the
  catalog) is given `exec`, which runs JavaScript that calls the tools —
  with no file system and no network of its own — and `wait`, with
  `apply_patch` and a clock inside `exec`, and
  `send_message_to_user_async`; the relay's tools are then called through
  `exec`. Other catalog models are given `apply_patch` and `tool_search`.
  A model the catalog does not know gets none of these. `apply_patch`
  changes nothing here: the read-only sandbox refuses the write, and the
  approval policy lets Codex ask for nothing (`patch rejected: writing is
  blocked by read-only sandbox`).

Two ways around that exist, and atelier takes neither. A replacement
catalog (`model_catalog_json`) with every model's tool settings cleared
removes the second group, but it would have to be a copy of the catalog
bundled with Codex, which lags the one a signed-in Codex fetches; a model
missing from it runs with generic settings, without its reasoning effort.
Codex's experimental `isolatedDynamicTools` offers the model exactly the
tools it is handed, but only on a thread that is not kept, without MCP,
and with Codex's base instructions replaced.

A Codex that refuses the settings for its question, its agents and its
skills — one that predates them — is opened without those three, and with
everything else above.

If Codex cannot report its configured servers, or does not confirm the
sandbox and the approval policy — its own configuration or a managed
requirement may hold it to another — the session's turn fails saying so,
and nothing is sent. Reserve the server name `atelier` here too. The thread
is kept and resumed like any other.

## Verification

`cargo test --test codex` drives a scripted app-server through the real
atelier binary. The bridge was also checked on Linux with Codex CLI 0.177.4
and a local mock Responses API, including a read through the relay,
streaming, token usage and immediate resume. A separate review check
verified the effort setting, relay reads and JSON output against a local
mock Responses API. What a [session with a role](#a-session-with-a-role)
is opened with was checked with Codex CLI 0.179.0 the same way, for a
model its catalog does not know and for two it does (one of the code-mode
kind, one not): the request to the model carried the role as developer
instructions, and offered the relay's tools, the MCP resource tools, and
for the catalog models what is listed above — no question to the user, no
agents, no skills. A patch through `apply_patch` was refused by the
sandbox in both catalog models, and the resource tools answered as said.
These checks used no account.
