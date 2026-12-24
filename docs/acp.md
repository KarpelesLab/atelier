# Editors: `atelier acp` (Agent Client Protocol)

The [Agent Client Protocol](https://agentclientprotocol.com) (ACP) is how
editors — Zed, the JetBrains IDEs, Neovim plugins — drive coding agents: the
editor launches the agent as a subprocess and speaks JSON-RPC 2.0 with it
over stdio. `atelier acp` is that agent. With it an editor gets atelier —
its loop, tools, permission rules, MCP servers, hooks, configured backend —
without atelier growing a UI.

```sh
atelier acp [--mode MODE] [--max-turns N]
```

Each session uses normal [main AI selection](configuration.md#main-ai).
With [Codex](codex.md#step-limits), Atelier enforces `--max-turns`
on the event stream for each prompt.

On Unix, add [`--manager-requests`](manager.md#programs-and-editors)
to handle tool approvals and questions in Atelier Manager. The original
client controls prompts and receives the results. The optional
`--approval-timeout SECONDS` bounds the wait for an answer.

| Flag | Meaning |
|------|---------|
| `--mode MODE` | The [permission mode](permissions.md) sessions start in: `plan`, [`delegate`](workers.md) (default in Git projects), `ask-edits`, `auto-edit` (default elsewhere), `yolo`. The editor can switch it |
| `--max-turns N` | Stop a prompt after N model requests (it ends with the stop reason `max_turn_requests`). Without it there is no limit |

Everything else — the model, the endpoint, `atelier.toml`, instruction
files, hooks — is configured as for any other run (see
[Configuration](configuration.md)); the environment is the one the editor
starts the process with.

> **Status.** This implements **ACP protocol version 1**, written against
> the specification and JSON schema as published on 2026-11-13 (schema
> release 1.31.0). Every message atelier sends is checked against that
> schema by the test suite (`tests/acp.rs`), which plays the editor's part.
> It has been run against the protocol's own TypeScript client library
> ([below](#tried-against)), with a model behind it — before the saved
> sessions, `session/close` and the configuration options were added, which
> only the test suite has exercised. **It has not been run in an editor
> yet**: how Zed or another client lays out what it is sent, and when it
> lists, loads and closes sessions, is untested. Reports are welcome.

## Setting it up

### Zed

Add an agent server to Zed's `settings.json` (`zed: open settings`):

```json
{
  "agent_servers": {
    "atelier": {
      "command": "atelier",
      "args": ["acp"],
      "env": {
        "ATELIER_BASE_URL": "http://localhost:8080/v1",
        "ATELIER_MODEL": "your-model"
      }
    }
  }
}
```

`command` must be on the `PATH` Zed has, or an absolute path. `env` is where
the [environment variables](configuration.md) go when Zed is not started
from a shell that has them; leave it out otherwise. Newer Zed versions also
take `"type": "custom"` in the entry. Then open the agent panel and start a
new thread with "atelier".

### Other clients

Any ACP client that launches an agent over stdio takes the same two things:
the command `atelier` and the argument `acp`. atelier logs to stderr
(clients usually keep it in an "ACP logs" view) and writes nothing but
protocol messages to stdout.

## What is supported

| ACP | atelier |
|-----|---------|
| `initialize` | Version negotiation (always answers version 1) and capabilities — below. No authentication is asked for (`authMethods` is empty): the model backends authenticate out of band (`ATELIER_API_KEY`, `/login`, claude's own sign-in) |
| `session/new` | Opens the session in `cwd` and connects the MCP servers: the project's configured ones (if the project is [trusted](trust.md)) and the ones the client sends. Answers with the session id, the modes and the configuration options. Several on one connection, one per directory ([below](#sessions-and-directories)) |
| `session/list` | The [saved conversations](#saved-sessions) of a directory, the one changed last first |
| `session/load` | Opens a saved conversation as its directory's session: the conversation so far is sent as `session/update`s, then the request is answered, with the modes and the configuration options |
| `session/resume` | The same, without sending the conversation |
| `session/close` | Stops what the session is doing and ends it; its directory is free for the next ([below](#closing-a-session)) |
| `session/delete` | Takes a saved conversation off the list |
| `session/prompt` | A turn of the conversation, or a slash command. The response is the [stop reason](#stop-reasons): `end_turn`, `cancelled`, `max_turn_requests`, `max_tokens`, `refusal` |
| `session/cancel` | Interrupts the running turn (and prompts still queued behind it); they end as `cancelled` |
| `$/cancel_request` | For a `session/prompt` request: cancels that prompt alone |
| `session/set_mode`, `session/set_config_option` | Switch the permission mode, the older way and the newer ([below](#permissions-and-modes)); the second also switches [the model](#the-model) |
| `session/update` | `agent_message_chunk`, `agent_thought_chunk`, `tool_call`, `tool_call_update`, `plan`, `available_commands_update`, `current_mode_update`, `config_option_update`, `session_info_update`, `usage_update`, `notice`; and `user_message_chunk`, in the conversation `session/load` sends |
| `session/request_permission` | atelier's approval prompt |
| `fs/read_text_file`, `fs/write_text_file` | Used by `read`, `write`, `edit`, `multiedit` when the client offers them |
| `elicitation/create` (form) | The `ask` tool's question, when the client offers form elicitation |

Advertised agent capabilities: `loadSession`; `sessionCapabilities.list`,
`.resume`, `.close` and `.delete` (not `additionalDirectories`, not
`systemPrompt`); `promptCapabilities.image` and `.embeddedContext` (not
`audio`); `mcpCapabilities.http` (not `sse`).

### Sessions and directories

ACP lets one agent process hold several sessions, each with its own working
directory. atelier's session is a process's — its tools and the sandbox go
by the process's current directory — so `atelier acp` changes to the `cwd`
of the first request that opens a session (`session/new`, `session/load`,
`session/resume`) and opens it there, and runs each one in **another
directory** in an `atelier acp` of its own: one it starts with its own
arguments (`--take-over`, `--max-turns`, the model flags), hands the
client's `initialize` and the request, and speaks to on the client's behalf
from then on. The client sees one agent with several sessions:

- what it sends for a session goes to the process that has it, and what
  that process sends — updates, permission requests, `fs/*`, forms —
  comes back as if this one had sent it. A request made by a session's own
  process carries an id of the form `atelier-relay-<n>:<id>`; it is answered
  as any other;
- each session is its directory's session in the sense of the next
  paragraph, with its own saved conversation, coordinator instance and
  background work;
- when the client goes, every session ends.

A `session/new`, `session/load` or `session/resume` in a directory that
already has a session **on this connection** fails with error `1001`, the
open session's id as `data.sessionId`: a directory has one session, and the
client is to prompt that one, or to [close it](#closing-a-session) first.
That holds for a saved conversation too: two conversations of one directory
are open one after the other, not side by side.

The session is also the directory's: one atelier at a time
[owns a project's session](sessions.md#one-session-one-owner), and every
request that opens a session claims its directory, in whichever process
runs it, exactly as a start at a terminal does. When another atelier is
running in `cwd` — a terminal, another editor's agent — the request fails
with `-32603` and a message naming it (pid, kind, what it is doing) and the
way out, `atelier acp --take-over`; nothing there is touched, and the
connection's other sessions go on. `session/load` and `session/resume` fail
there exactly as `session/new` does; `session/list` owns nothing, and
answers. An editor cannot be asked the question a terminal is, so the
answer is given beforehand: start the agent as `atelier acp --take-over` to
have it stop the other one and continue its session instead, for every
session it opens (`--cancel` is the default spelled out). An ACP session
takes no remote, and is not attached to one: `--attach` is refused.

A claim lasts as long as the process that made it. A session that is taken
over by another atelier ends there: its process exits, what was asked of it
and not answered fails with `-32603`, and its id is unknown from then on
(`-32002`); the connection's other sessions go on — unless it was the agent
process's own, the first, whose end is the agent's.

### Closing a session

`session/close` stops what the session is doing, as `session/cancel` does —
the prompt that runs and those queued behind it end as `cancelled` — and
then ends it: the request is answered once that is done, and the id is
unknown from the moment it was received (`-32002`). Closing a session that
is not open — closed already, never opened — answers the same empty result.
The conversation stays [saved](#saved-sessions).

What becomes of the directory depends on whose process the session was:

- A session in an `atelier acp` of its own (any directory but the first)
  ends that process, which gives the directory up: `session/close` is
  answered when it has. Another session there, or another atelier, finds
  it free.
- The agent process's own session — the directory of the first session the
  connection opened — cannot give its directory up, because the claim is
  the process's: the directory stays the agent's until the client goes. On
  this connection it is free: the next `session/new`, `session/load` or
  `session/resume` there is a new conversation, or a saved one, in the
  session the directory already has, as `/new` and `/resume` are at the
  terminal. It starts in the mode the first one started in; the MCP servers
  the closed session's client named stay connected (one named again is not
  connected twice); and a `session/load` there fails while background
  agents of the closed session still run.

### Saved sessions

What ACP calls a session that can be listed and loaded is one of the
directory's [saved conversations](sessions.md#choosing-a-conversation): the
ones `atelier sessions` lists and `--resume` opens. A conversation is saved
when its first prompt ends, so a session that was never prompted is not
listed.

**Ids.** A session opened with `session/new` keeps the id it was given
(`sess_…`): that id lists its conversation and opens it again, from any
later agent. atelier's own id for a conversation (16 hex digits, as
`atelier sessions` prints) is taken wherever a session id is, so a
conversation made at the terminal can be loaded from the editor.
`session/list` names a conversation by the id it was last opened under, an
editor's or atelier's. Which conversation an editor's id stands for is kept
in `acp-sessions.json` in the project's
[state directory](sessions.md#where-atelier-keeps-a-projects-state), and
follows the session: after a `/new` or a `/resume ID` typed in it, the id
stands for the conversation the session then holds.

**`session/list`** answers with the saved conversations of `cwd`: for each
its id, `cwd`, `title` (the first prompt, or what `/rename` made of it) and
`updatedAt` (UTC, to the second), and under `_meta.atelier` atelier's own
id (`conversation`), the `backend` that made it and its `turns`. The one
changed last comes first; a page holds 100, and `nextCursor` is there when
more follow. Without `cwd` the directories this connection has named so far
are listed together (in a `session/list`, or by opening a session), and
before it has named any, the directory the agent was started in: atelier
keeps conversations per project and has no list of all projects. A cursor
this agent did not give is refused (`-32602`).

What is listed is what `session/load` would open. A conversation belongs
to the backend that made it: Claude's and Codex's are kept by those CLIs,
so only a session on the same one can take them up, and one made on the
local model is taken up by a session on the local model. (A session on an
endpoint and one signed in with ChatGPT read each other's.) A conversation
that a session in its directory could not take up is **left out** of the
list — the protocol has no way to mark an entry as one that will not load.
Which backend that session would run is worked out as it is when one is
opened — the command line, the environment, the settings of the project
if it is trusted, the user's, else the CLI that is installed — from files
alone, with no session open. `atelier sessions` lists every conversation
of a directory, whatever made it.

A session's title is also told as it becomes known — after its first
prompt, after `/rename` — in a `session_info_update`.

**`session/load`** opens the conversation as its directory's session, as
`session/new` opens a new one (the directory is claimed, the configured and
the client's MCP servers are connected), sends what was said so far, and
then answers. What is sent is what atelier keeps of the conversation, which
is what the model is given:

| Sent as | What |
|---------|------|
| `user_message_chunk` | A message of the user's, as it was sent: with what the harness added to it (a hook's context, a notice that a background job ended) |
| `agent_message_chunk` | The agent's text. Each replayed message carries a `messageId` of its own |
| `tool_call` | A tool call with its result: `completed` or `failed`, title, kind, `rawInput`, locations, and its output as content (no diff: the files have moved on) |
| `agent_message_chunk` (first) | Where the conversation was [compacted](sessions.md#compaction): the summary that stands for the turns before, introduced as such. Those turns themselves are gone |

Not sent: the model's reasoning (never kept), images (only their number is
kept), plans. With the Claude or the Codex backend atelier keeps no
transcript at all — the CLI does — so the conversation is taken up and
nothing is replayed; a note says so. A conversation made with another
backend than the session runs is refused (`-32603`), and is not in
`session/list` to begin with: the backend is the one a session in that
directory starts with.

**`session/resume`** does the same and sends nothing.

**`session/delete`** removes the conversation from the directory's list:
it can no longer be loaded, resumed or forked, at the terminal either. The
request names no directory, so the conversation is looked for where
`session/list` without a `cwd` looks. The texts of its messages stay in the
project's content store, which conversations share and which is not
collected. A
conversation that is open on this connection is not deleted (`-32600`):
close its session first. Deleting what is not there answers the same empty
result. A conversation that another atelier still has open is saved again
by it at its next prompt.

### Prompts

| Content block | Becomes |
|---------------|---------|
| `text` | The prompt's text |
| `resource_link` | A Markdown link in its place — `[name](/absolute/path)` for a `file://` URI, so the agent can `read` it; `[name](uri)` otherwise |
| `resource` (text) | The same link in its place, and the text at the end of the prompt as `<file path="…">…</file>` — it may be a buffer that is not saved, which no `read` would find |
| `image`, `resource` (an image blob) | An image attached to the prompt ([vision](quickstart.md)) |
| `audio` | Refused (`-32602`): not advertised |

A prompt whose text starts with `/` is a slash command, as at the terminal.
The built-in ones that make sense in an editor are advertised
(`available_commands_update`): `/compact`, `/context`, `/usage`, `/model`,
`/mode`, `/goal`, `/init`, `/memory`, `/skills`, `/agents`, `/tools`, `/mcp`,
`/permissions`, `/trust`, `/new`, `/help` — together with your
[command files](commands.md) and the
[prompts of MCP servers](mcp.md#prompts-as-slash-commands). A command's
output is the answer to the prompt (several lines come as one code block);
a command that stands for a prompt (`/init`, a command file, an MCP prompt)
then runs its turn. The others still run if typed, except that `/quit` and
`/config` say they are the terminal's.

Prompts sent while one runs are queued and run in order. There is no
mid-turn steering in ACP; to redirect a turn, cancel it and send another
prompt.

### Tool calls

Each tool call is reported as a `tool_call` and finished by a
`tool_call_update`:

- **Status.** A call that runs without asking starts as `in_progress`. One
  that needs approval starts as `pending`, is the subject of a
  `session/request_permission`, and goes to `in_progress` once allowed.
  Either ends as `completed` or `failed`. A call refused before it starts
  (a deny rule, plan mode, a hook) is reported once, as `failed`, with the
  reason.
- **Kind.** `read` (`read`, `skill`, `bash_output`), `edit` (`write`, `edit`,
  `multiedit`, `apply_patch`, `notebook_edit`), `search` (`grep`, `glob`,
  `ls`, `tree`, `web_search`, `mcp_search`), `execute` (`bash`, `bash_kill`,
  `node`), `fetch` (`web_fetch`), `think` (`todo`, `task`), `other`
  (everything else, MCP tools included). `delete` and `move` are never
  used: atelier has no tool for either (`bash` does both).
- **Title, name, input.** `title` is one line (`Read src/main.rs`, the
  command of a `bash` call); `name` is the tool's name; `rawInput` its
  arguments.
- **Locations.** The file a `read`, `write`, `edit`, `multiedit` or
  `notebook_edit` touches (absolute), with the line where `read` starts or
  where the text an `edit` replaces is; every file of an `apply_patch`.
- **Content.** The tool's output as text (cut at 16 KB; the model has all
  of it). For the editing tools also the change as `diff` entries, from the
  start of the call: `edit` and `multiedit` with the text replaced and its
  replacement, `apply_patch` hunk by hunk, `write` with the whole file
  against the one on disk (`oldText` is `null` for a new file). Note that
  for `edit`, `multiedit` and `apply_patch` the diff's `oldText`/`newText`
  are the lines concerned, not the whole file. A change that failed leaves
  no diff. A subagent's progress lines are the content of its `task` call
  while it runs.

The `todo` tool's list is the agent's plan: after each call that changes it
the whole list is sent as a `plan` (entries are `pending` or `completed`,
priority `medium` — atelier's list has neither "in progress" nor
priorities).

### Permissions and modes

An approval prompt is a `session/request_permission` for the pending tool
call, with what is known about the risk as content, and these options:

| Option | Kind | Effect |
|--------|------|--------|
| `allow-once` | `allow_once` | Run this call |
| `allow-always` | `allow_always` | Run it and save the narrowest [permission rule](permissions.md) that allows calls like it to `atelier.toml`, as "always" does at the terminal. Not offered when a rule of yours asks every time (the rule is named instead) |
| `reject-once` | `reject_once` | Refuse; the model is told |

Anything else — the `cancelled` outcome, an error, an option that was not
offered — is a refusal. `session/cancel` answers a pending request itself;
atelier does not wait for the client's `cancelled`.

The five permission modes have the same ids in ACP. They are `plan`, `delegate`,
`ask-edits`, `auto-edit`, `yolo`. They are offered both ways the protocol
has, and a client may use either:

- as **session modes**: `modes` in the answer that opens a session,
  `session/set_mode` to switch, `current_mode_update` when it changed;
- as a **configuration option**: `configOptions` in the same answer holds
  the option `mode` first (category `mode`, a `select` among the five),
  `session/set_config_option` sets it and answers with every option as it
  then is, `config_option_update` says when one changed.

The two are kept in step: a switch made one way is told the other way, and
a switch made with `/mode` is told both ways. A switch sent while a turn
runs takes effect, and is answered, when that turn ends.

### The model

The second configuration option is `model` (category `model`, a `select`):
the model in use, among the models atelier can name **without asking
anybody** — opening a session waits neither for a provider to list its
models nor for a CLI to start. Which those are depends on the backend:

| Backend | The models offered |
|---------|--------------------|
| An OpenAI-compatible endpoint | The model the session started with; the models [`[models]`](configuration.md#models--a-model-per-role) gives the other roles (`small`, `subagent`, `review`, `summary`), each as addressed there; and the model in use with every [variant](configuration.md#variantname--reasoning-effort-and-sampling) — `low`, `medium`, `high`, then the `[variant.*]` tables — and with none |
| Signed in with [ChatGPT](chatgpt.md) | The model in use, with every variant and with none. The configuration's other models are on its providers, which ChatGPT is not |
| [Claude](claude.md) | The aliases claude always takes (`default`, `opus`, `sonnet`, `haiku`), or what claude itself listed once `/models` has asked it; and the model in use if it is none of those |
| [Codex](codex.md) | No `model` option: only codex can say which models it has, and it is not started to be asked. `/models` lists them, `/model` switches |

Each value is a [model address](configuration.md#addressing-a-model), the
text `/model` takes; its `name` is the same text. Choosing a variant of the
model in use is how the reasoning effort is set from the option
(`/effort` does the same from the prompt).

`session/set_config_option` with `configId: "model"` switches to one of the
values offered and answers with every option; any other value is refused
(`-32602`). The switch is `/model`'s: from the next request on, and with
the Claude backend claude restarts with it before the next message.

**`/model <anything>` keeps working**, sent as a prompt: it takes any
`provider/model#variant` the providers serve, offered here or not. The
option follows it — `config_option_update` gives the list again, with that
model in it for as long as it is the one in use — and likewise follows
`/effort`, `/login` and `/logout`. A provider's own list of models is
never among the values: `/models` shows it.

### Stop reasons

| Stop reason | When |
|-------------|------|
| `end_turn` | The turn ended, or the prompt was a slash command that ran |
| `cancelled` | `session/cancel`, `$/cancel_request` or `session/close` stopped it |
| `max_turn_requests` | `--max-turns` was reached |
| `max_tokens` | The model stopped at its output limit in the middle of the turn's last answer. The answer is kept as far as it got, marked as cut for the model |
| `refusal` | Either of two things. A `user_prompt` [hook](hooks.md) blocked the prompt: it is not part of the conversation, which is what the protocol means by this reason; the hook's reason is a `notice`, or a paragraph of the answer for a client that shows no notices. Or the provider's content filter stopped the turn's last answer, or the model gave a refusal for an answer: **that turn stays in the conversation**, prompt and answer, and the next prompt is sent with it |

The reason is the one the model's provider gave for the answer the turn
ended on, carried as data — nothing in the text of an answer changes it.
The finish reason `length` (also `max_tokens`, `max_output_tokens`) is
`max_tokens`; `content_filter`, and an answer the model sent as a refusal,
are `refusal`; anything else is `end_turn`. With the [Claude
backend](claude.md) it is the `stop_reason` claude reports for the turn.
The [Codex backend](codex.md) says only that a turn completed: `end_turn`.

The protocol describes `refusal` as a turn whose prompt will not be in the
next request. That holds for a prompt a hook blocked and not for an answer
the provider or the model cut: atelier does not take a turn out of a
conversation on its own.

Any other failure — the model's endpoint, a budget that is used up — is
the request's error (`-32603`), with the reason as its message.

### Files through the editor

When the client advertises `fs.readTextFile` / `fs.writeTextFile`, the text
of files goes through it:

- `read` asks the client for the file, so the agent sees a buffer's unsaved
  text. If the client has none to give (an error: the file is outside its
  workspace, is not text, does not exist), the disk is read instead.
- `write`, `edit` and `multiedit` write through the client, so the change
  appears in the editor. A write the client refuses fails; it is not made
  on the disk behind the editor's back.
- `edit` and `multiedit` still require the file to have been read, and
  still refuse to edit one that changed since — compared against what the
  client returns now.

The rest reads and writes the disk directly: `apply_patch`,
`notebook_edit`, `grep`, `bash` and the other tools, and images and PDFs
read by `read`. A buffer that is not saved is invisible to them.

Paths are confined to the session's directory exactly as without a client
(see [Tools](tools.md)); the client's own checks come on top.

ACP's `terminal/*` methods are not used: atelier's `bash` tool runs commands
itself, with its own sandbox, background jobs and permission rules. They
would not help with a command that asks its user something either
([A command you can type to](tools.md#a-command-you-can-type-to)): a
client's terminal can be created, read, waited for and killed, but ACP has
no method to send it input. So over ACP a command runs with no terminal and
no stdin, and one that stops at a prompt is reported to the model as such.

### Questions

The `ask` tool's question is sent as a form `elicitation/create` when the
client advertises `elicitation.form`: one field `choice` with the options (a
string to pick, or an array when several may be chosen) and, where the
question allows an answer of the user's own, a text field `other`. Without
that capability there is no one to ask, and the model is told to decide for
itself, as in a [headless run](headless.md).

### MCP servers from the client

The servers in the `mcpServers` of `session/new`, `session/load` and
`session/resume` — stdio ones with their `env`, and `http` ones with their
`headers` — are connected for the session, next to the configured ones. They are not written to `atelier.toml`, and they
are connected whether or not the project is [trusted](trust.md): trust is
about what a *repository* may start, and these are your editor's. A server
whose name a configured one already has is skipped. With the Claude backend
they are not passed on (claude takes its servers from the settings). `/mcp`
lists them after the configured ones, under "for this session".

### Notices

Lines atelier would print beside the conversation — how connecting an MCP
server went, project settings waiting to be trusted, a background job that
ended — are sent as `notice` updates to a client that advertises
`session.notices`, and go to stderr for one that does not. A warning during
a turn (a hook's, a retry after compaction) is a `notice` too, or, without
the capability, a paragraph in the answer.

## What is not supported

| | Why |
|---|---|
| `additionalDirectories` on the requests that open a session | Not advertised; ignored if sent. A session's tools, its permission rules and its sandbox are confined to one directory; a path outside it is approved call by call |
| `systemPrompt` on the same | Not advertised; ignored if sent. atelier builds its system prompt for every request from the instruction files, the memory notes and the tools, and has no place for a client's addition: put the text in an [instruction file](configuration.md#instruction-files) |
| Every model a provider serves as a value of the `model` option; the model as an option with the Codex backend | The option holds what is known without a request: see [The model](#the-model). `/models` lists the rest, `/model` takes any of them |
| A reasoning level as a configuration option of its own (`thought_level`) | The variants of the model in use are values of the `model` option; `/effort` is the slash command |
| A `session/set_mode` or `session/set_config_option` that takes effect in the middle of a turn | It waits for the turn to end |
| `terminal/*` | Never used: see [Files through the editor](#files-through-the-editor) |
| Typing to a running command | No mechanism in ACP: commands are not interactive (`atelier serve` has [one](protocol.md#typing-to-a-command)) |
| `authenticate`, `logout` | No authentication methods are offered: the backends sign in outside the protocol (an API key in the environment, `/login`, the CLI's own sign-in) |
| `audio` content | Not advertised; refused. No backend is given audio |
| The `sse` MCP transport | Not advertised; refused. atelier's MCP client speaks stdio and [Streamable HTTP](mcp.md#the-streamable-http-transport-in-detail) |
| Compaction updates (`compaction_update`, `compaction_summary_chunk`) | Not sent. Compaction reports as text, and a loaded conversation gives the summary as a message |
| `messageId` on live chunks | Only the messages `session/load` replays carry one |
| Taking a refused turn out of the conversation | A turn that ends as `refusal` because of the provider's filter or the model stays in it: see [Stop reasons](#stop-reasons) |
| Giving up the first session's directory before the client goes | See [Closing a session](#closing-a-session) |
| What the schema marks unstable (`session/fork`, `session/archive`, …) and the methods newer than schema 1.31.0 (`session/options`, `session/set_title`) | Not implemented: `-32601` |

## Errors

| Code | When |
|------|------|
| `-32700` | A line that is not JSON (answered with a `null` id) |
| `-32600` | Not a JSON-RPC message; a request before `initialize`; a second `initialize`; a `session/delete` of a session that is open |
| `-32601` | A method atelier does not implement |
| `-32602` | Malformed or unsupported parameters: a relative `cwd`, an unknown mode or configuration option, a model that is not among those offered, an `audio` block, an `sse` server, a cursor that was not given |
| `-32603` | The turn failed (the model's endpoint): the message says how. A session could not be opened: its directory is another atelier's, or the saved conversation is another backend's |
| `-32002` | A `sessionId` that is not open on this connection, or, for `session/load` and `session/resume`, not saved in that directory (`data.sessionId` repeats it) |
| `1001` | A session asked for in a directory that has one on this connection (`data.sessionId` is that session's) |

## Tried against

On 2026-11-17, `atelier acp` was driven by a headless client written on
the protocol's TypeScript library (`@agentclientprotocol/sdk` 2.7.0, its
stable v1 entry point, Node 26), which checks what it receives against the
schema as it parses it; the model was a Qwen3.8 behind an OpenAI-compatible
endpoint. In sessions of several prompts each:

- `initialize`, `session/new`, a plain answer with thought and message
  chunks, `usage_update`;
- a `bash` call asked about with `session/request_permission` — allowed
  once, rejected, and answered `cancelled`; a `write` in `ask-edits` mode,
  asked about with its diff;
- `write` and `read` through the client's `fs/write_text_file` and
  `fs/read_text_file`;
- `session/cancel` in the middle of an answer and while a permission
  request was pending, and the library's own way to give up on a request
  (`$/cancel_request`, sent when its caller aborts): the prompt ended as
  `cancelled` each time, and the next prompt ran;
- `session/set_mode`, slash commands, a refused second `session/new`;
- a prompt of `text`, `resource` and `resource_link` blocks, and one with
  an `image`;
- the `ask` tool as `elicitation/create`, the `todo` list as a `plan`,
  `notice` updates with and without the capability;
- an MCP server given in `session/new`;
- the client going away — its end of the pipe closed mid-answer, and with a
  permission request pending: atelier exited at once.

The library rejected nothing, and the 775 messages atelier sent in those
sessions were also checked, one by one, against the schema file the library
ships (the same file as the one in `tests/data`). One thing was wrong, and
is fixed: `/mcp` answered "no MCP servers configured" in a session that was
using a server of the client's.

Two things a client author may want to know, neither atelier's to change.
atelier writes the last `agent_message_chunk` and `usage_update` of a turn
and then the result of `session/prompt`, in that order; the client's
handlers nevertheless saw the result first when the three arrived
together. And answers arrive in bursts when the model is fast: a
`session/cancel` sent at the first chunk still had some ninety chunks
ahead of it.

Not tried: an editor (Zed, JetBrains, Neovim); the Rust or Python client
libraries; an older client, which may not know `usage_update` or `notice`;
`--claude` as the backend of an ACP session; an `http` MCP server from the
client; the v2 draft of the protocol, which atelier does not speak. Nor,
with any client but the test suite: `session/list`, `session/load`,
`session/resume`, `session/close`, `session/delete` and
`session/set_config_option`, which were added after that run.

## See also

- [The embedding protocol](protocol.md): `atelier serve`, atelier's own
  JSON-RPC protocol — smaller, with mid-turn steering, for a front end
  written for atelier rather than for ACP.
- [Permissions](permissions.md), [Trust](trust.md), [MCP](mcp.md).
