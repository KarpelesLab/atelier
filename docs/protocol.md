# The embedding protocol: `atelier serve`

atelier's own interface is deliberately small: an input line, a status
strip, scrollback. Anything richer — an editor integration, a web page,
another program driving an agent — lives *outside* atelier and talks to it
through this protocol.

```sh
atelier serve [--continue] [--mode MODE] [--approval-timeout SECS] [--attach | --take-over | --cancel]
atelier serve --listen WHERE [--allow-origin ORIGIN]... [--max-sessions N] [the flags above]
```

`atelier serve` runs one session in the current directory and speaks
**JSON-RPC 2.0 over stdio**: the client writes requests on atelier's stdin
and reads responses, notifications and atelier's own requests from its
stdout. It is [`--print --output-format stream-json`](headless.md) grown the
other half of the conversation: the same events, plus what a one-way stream
cannot do — answer approval prompts, steer or interrupt a running turn, run
slash commands.

On Unix, add [`--manager-requests`](manager.md#programs-and-editors)
to handle tool approvals and questions in Atelier Manager. The original
client controls prompts and receives the results. The optional
`--approval-timeout SECONDS` bounds the wait for an answer.
This option applies to stdio sessions only.

| Flag | Meaning |
|------|---------|
| `-c`, `--continue` | Resume this directory's saved session first (see [Sessions](sessions.md)) |
| `--mode MODE` | The [permission mode](permissions.md) to start in: `plan`, [`delegate`](workers.md) (default in Git projects), `ask-edits`, `auto-edit` (default elsewhere), `yolo` |
| `--approval-timeout SECS` | How long an [`approval/request`](#approvalrequest) or a [`question/request`](#questionrequest) waits for the client's answer. Without it they wait for as long as it takes |
| `--attach`, `--take-over`, `--cancel` | What to do when another atelier is already running this directory's session: join it as a [remote](#a-session-shared-with-its-terminal), take it over, or exit with status 8. Without any, the client is asked: see [A session that is in use](#a-session-that-is-in-use) |

Sessions use normal [main AI selection](configuration.md#main-ai).
`session/status` reports the active backend. Use [`settings/set`](#settingsset)
to change the preference for new sessions.

Everything else — the model, the endpoint, `atelier.toml`, instruction
files, hooks, MCP servers — is configured as for any other run (see
[Configuration](configuration.md)).

A client that cannot launch atelier and hold its stdin and stdout — a web
page, a program started separately — connects to `atelier serve --listen`
instead: the same protocol on a Unix socket or on a loopback port, a session
per connection. See [Listening on a socket](#listening-on-a-socket).

## Transport

- **One message per line**, UTF-8, each a JSON object with `"jsonrpc":
  "2.0"`. No `Content-Length` framing, no batches (a JSON array is an
  invalid request).
- **stdout carries protocol messages and nothing else**, flushed after each.
  Logs and warnings go to stderr; a client may show or drop them.
- Messages flow both ways. The client sends *requests* (answered once each,
  with `result` or `error`) and may send *notifications* (a request without
  an `id`: carried out, never answered). atelier sends responses,
  *notifications* (the events of a turn), and two *requests* of its own that
  the client must answer. Ids of the two directions are independent:
  atelier's request ids are numbers it chooses; the client's may be numbers
  or strings.
- Requests are handled in the order they arrive. Those that need the
  session idle (`turn/start`, `command/run`, `session/history`,
  `settings/get`, `settings/set`, the [queries](#queries), `shutdown`) are
  refused while it is busy rather than queued; the others are answered at
  once, even in the middle of a turn.
- **End of input is a shutdown.** When stdin closes, atelier stops what is
  running and exits (status 0).

## Lifecycle

```
client                                   atelier
  │ initialize ─────────────────────────────▶│
  │◀──────────────────────────────── result  │
  │ turn/start {text} ──────────────────────▶│
  │◀──────────────────────── result {turn:1} │
  │◀───────── event/text, event/tool_start…  │   the turn runs
  │◀──────────────────── approval/request    │   …and may ask
  │ result {decision} ──────────────────────▶│
  │ turn/steer, turn/interrupt ─────────────▶│   any time while it runs
  │◀──────────────────── turn/ended {turn:1} │
  │ command/run, session/status ────────────▶│   between turns
  │ session/history ────────────────────────▶│
  │ settings/get, settings/set ─────────────▶│
  │ models/list, mcp/list, … ───────────────▶│
  │ shutdown ───────────────────────────────▶│
  │◀──────────────────────────────── result  │   then atelier exits
```

## A session that is in use

One atelier at a time owns a directory's session (see [One session, one
owner](sessions.md#one-session-one-owner)). `atelier serve` started where
another one is running does not open a session; what to do is the user's
call, so it is put to the client, in the protocol:

```
client                                   atelier
  │ initialize ─────────────────────────────▶│
  │◀──────── error -32010 {owner, choices}   │   somebody has the session
  │ session/take_over ──────────────────────▶│   …the user chose
  │◀───────────────── result {took_over}     │   the other atelier is gone
  │ initialize ─────────────────────────────▶│   and on as usual
  │◀──────────────────────────────── result  │
```

or, to join the session rather than take it:

```
  │ session/attach ─────────────────────────▶│
  │◀────────────────── result {attached}     │   from here: the owner speaking
  │ initialize ─────────────────────────────▶│
  │◀───────────────────── result {shared}    │   a remote of its session
```

- **`initialize` fails with `-32010`**, and so does every other method,
  until a choice is made. `data` is what a client needs to ask its user:

  ```json
  {"owner":{"pid":4021,"kind":"terminal","tty":"/dev/pts/3","since":1767225600,"version":"0.1.2",
            "answers":true,"busy":true,"jobs":1,"agents":0,"client":null,"remote":true},
   "choices":["attach","take_over","cancel"]}
  ```

  | Field | Meaning |
  |-------|---------|
  | `owner.pid`, `kind`, `tty`, `since` | The process that has the session, what kind of run it is (`terminal`, `managed`, `repl`, `print`, `serve`, `acp` — `managed` is a [background session](sessions.md#a-session-in-the-background), which has no terminal: `tty` is `null`), the terminal it is on, and when it started (Unix seconds) |
  | `owner.answers` | It answered when asked what it is doing. `false`: the four fields below are `null` |
  | `owner.busy`, `jobs`, `agents` | A turn is in progress; background `bash` jobs running; background subagents running |
  | `owner.client` | For a `serve` owner, the client driving it (`name version`), which a take-over cuts off |
  | `owner.remote` | Whether this owner accepts remote controls |
  | `choices` | What can be done from here: `attach` is `session/attach` (only when `owner.remote`), `take_over` is `session/take_over`, `cancel` is `shutdown` |

- **`session/attach`** (no params) makes this process a pipe to the owner
  and answers `{"attached": true}`. Everything the client writes after it
  goes to the owner, and everything the owner says comes back: the client
  is a remote of the running session, and starts over with `initialize`
  ([A session shared with its terminal](#a-session-shared-with-its-terminal)).
  The process ends when either side closes — status 0, the session's fate
  being the owner's. It fails with `-32011` when the owner takes no remote.
  If the owner ended in the meantime there is nothing to attach to: the
  answer is `{"attached": false}`, the session is this process's own, and
  `initialize` goes on as on any other day.

- **`session/take_over`** (no params) stops the owner and what it runs, as
  [take over](sessions.md#one-session-one-owner) does from a terminal — it
  can take several seconds — and answers `{"took_over": true}`. The session
  is then this process's, with the saved conversation resumed as
  `--continue` resumes it: `initialize` now succeeds, and
  [`session/history`](#sessionhistory) has what was said. It fails with
  `-32010` again, about the owner there is now, when another atelier got to
  the session first, and with `-32603` when the owner could not be stopped.
- **`shutdown`**, or closing the input, leaves: nothing was touched. The
  process exits with status 8 after `shutdown`, 7 at the end of input.

Started with `--attach`, `--take-over` or `--cancel`, `serve` does not
ask: the client's first line is already the owner's to answer; or the
session is taken before `initialize` is answered; or the process exits with
status 8. (`--attach` with an owner that takes no remote exits with status
7.)

A served session can be taken over in its turn. Its client is then sent
[`session/closed`](#sessionclosed), and the process exits.

## Methods (client → atelier)

### `initialize`

Must be the first request; anything else before it fails with `-32002`.
Requests written right behind it are held until it is done, so a client
need not wait for the result before sending more.

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"client":{"name":"my-editor","version":"1.2"},"protocol":1}}
```

| Param | | |
|-------|-|-|
| `client` | optional | `{name, version}`: who is connecting (logged to stderr) |
| `protocol` | optional | The protocol version the client was written for |
| `terminal` | optional | `true`: the client can show a running command's terminal to somebody who can type to it. See [Typing to a command](#typing-to-a-command). Without it, commands run with no terminal and no input |

Result:

```json
{"protocol":1,
 "atelier":{"version":"0.1.1"},
 "session":{"cwd":"/home/me/project","model":"qwen3-coder","backend":"openai","mode":"auto-edit",
            "tools":["apply_patch","ask","bash","…"]},
 "capabilities":{"steer":true,"interrupt":true,"approvals":true,"questions":true,
                 "images":true,"commands":true,"history":true,"file_changes":true,
                 "command_input":true,
                 "approval_timeout":null,
                 "queries":["models/list","mcp/list","peers/list","usage/get",
                            "memory/list","commands/list","jobs/list",
                            "oxinfer/status","oxinfer/models","oxinfer/catalog"],
                 "workers":true,"unsteer":true,"loops":false,"typing":false,"stop":false}}
```

- `protocol` is the version atelier speaks — `1`. It answers with its own
  whatever the client asked for; a client that needs another should
  disconnect. Within a version, fields and methods are only ever added:
  ignore what you don't know.
- `session.backend` is `openai` (any OpenAI-compatible endpoint), `chatgpt`
  (signed in with ChatGPT), `claude` or `codex`. `session.tools` are the tools
  advertised to the model, configured MCP servers' included: they are
  connected during `initialize`, and what connecting had to report follows
  as [`event/idle`](#eventidle) notifications.
- `capabilities.approval_timeout` is `--approval-timeout` in seconds, or
  `null`. `history` and `file_changes` say this build has
  [`session/history`](#sessionhistory) and sends
  [`event/file_change`](#eventfile_change). `command_input` says this build
  can run a command on a terminal and takes
  [`command/input`](#commandinput) (false on a system without
  pseudo-terminals; absent from a server older than the method).
- `capabilities.queries` names the [queries](#queries) this build answers.
  A server from before they existed has no such field, and answers them
  with `-32601`.
- Five capabilities each say that a later method is answered here. A
  server from before the method has no such field: read a missing one as
  `false`, and do not call what is not `true` — the answer would be
  `-32601`.

  | Capability | Methods | `serve` | A [shared session](#a-session-shared-with-its-terminal) |
  |------------|---------|---------|------------------|
  | `workers` | [`workers/list`, `workers/view`](#workerslist-and-workersview) | `true` | `true` |
  | `unsteer` | [`turn/unsteer`](#turnunsteer) | `true` | `true` |
  | `loops` | [`loops/stop`](#a-terminals-keys-and-screens) | `false` | `true` |
  | `typing` | [`session/typing`](#a-terminals-keys-and-screens) | `false` | `true` |
  | `stop` | [`session/stop`](#leaving-and-the-owner-leaving) | `false` | `true` |
  | `restart` | [`session/restart`](#leaving-and-the-owner-leaving) | `false` | `true` where the session runs in the background, `false` where it runs in a terminal's own process |

  `serve` starts no turn of its own — it has no [loop](loops.md) to end
  and nobody's typing to wait for — and ending its session is
  [`shutdown`](#shutdown). On a shared session all six are `false` for a
  remote that may only answer requests.

### `turn/start`

Send a prompt. Returns at once with the turn's id; the turn runs in the
background, reports through [notifications](#notifications-atelier--client),
and closes with [`turn/ended`](#turnended).

| Param | | |
|-------|-|-|
| `text` | required | The prompt |
| `images` | optional | Images to attach: file paths or `data:` URLs |
| `max_turns` | optional | Stop the turn after this many model steps (status `max_turns`). Claude applies its own limit from launch. With [Codex](codex.md#step-limits), Atelier enforces the limit on the event stream for this prompt |

Result: `{"turn": 1}`. Turn ids count up from 1.

One turn at a time: while one runs (or a command does), `turn/start` fails
with `-32001` — use [`turn/steer`](#turnsteer) to add to the running turn.

### `turn/steer`

Queue a message into the running turn, the way typing a line mid-turn does
in the terminal interface. The model gets it at its next step — after the
tool calls in progress, before its next request — and
[`event/delivered`](#notifications-atelier--client) says when.

Params: `{"text": "…"}`. Result: `{"turn": 1, "queued": 1}` (`queued`:
messages now waiting). Fails with `-32003` when no turn is running.

A message the turn never took (it ended first) comes back in
`turn/ended`'s `undelivered`, for the client to send as a new turn or drop.

### `turn/unsteer`

Take back what waits for the running turn: every message queued with
`turn/steer` that the turn has not taken is dropped — the model never gets
it, and `turn/ended` does not hand it back. No params. Result:
`{"turn": 1, "dropped": 2}`. Fails with `-32003` when no turn is running.

What the turn has taken ([`event/delivered`](#notifications-atelier--client))
is part of the conversation and cannot be taken back: `dropped: 0` says
nothing was waiting any more. Advertised as `capabilities.unsteer`.

### `turn/interrupt`

Stop the running turn: the equivalent of Ctrl-C. Result: `{"turn": 1}` —
the stop was *requested*; the turn has ended when `turn/ended` arrives, with
status `interrupted`. Fails with `-32003` when no turn is running.

- The turn stops at its next opportunity: the next streamed chunk, or
  between tool calls. A tool that is already running finishes — except a
  `bash` command running [on a terminal](#typing-to-a-command), which is
  killed — and a model request still waiting for its first byte is not cut
  short.
- A pending `approval/request` or `question/request` is cancelled (deny /
  declined) and the client is told with
  [`request/cancelled`](#requestcancelled).
- Background work is not killed: `bash` jobs started with `background:
  true` keep running, and so do claude's background agents.
- What the model had said so far stays in the conversation, marked as
  stopped by the user.

### `command/run`

Run a slash command (`/help` lists them) — `/model x`, `/compact`,
`/mode plan`, `/mcp add …`, a [custom command](commands.md) — between turns.
Its output arrives as `event/info` notifications (without a `turn`), then
the result:

Params: `{"line": "/mode plan"}`.

| `kind` | `handled` | Meaning |
|--------|-----------|---------|
| `handled` | `true` | The command ran; nothing more to do |
| `prompt` | `false` | The line is not a command. `text` is the line: send it with `turn/start` if that is what was meant |
| `expanded` | `false` | A custom command expanded into a prompt. `text` is the expanded prompt; atelier does not start the turn itself — the client decides. `model` is the model the command file asks for (`model:` in its front matter), or `null`: `turn/start` takes no model, so a client that honours it switches with `/model` before the turn and back after |
| `quit` | `false` | `/quit`, `/exit` or `/stop`: leaving is the client's call (`shutdown`), and so is ending a [shared session](#leaving-and-the-owner-leaving) (`session/stop`) |
| `config` | `false` | `/config`: the settings screen belongs to the terminal interface; a client presents its own, with [`settings/get`](#settingsget) and [`settings/set`](#settingsset) |

Fails with `-32001` while a turn or another command runs. A command may
itself ask for approval (a custom command's `` !`shell` `` lines do).

### `command/input`

Type to the `bash` command that is running, take its keyboard or give it
back, or say what size it is shown in — for a client that asked for the
terminal in `initialize`. Answered at once, in the middle of the turn. See
[Typing to a command](#typing-to-a-command) for the whole exchange.

| Param | | |
|-------|-|-|
| `data` | optional | What was typed, as a terminal sends it: text, Enter as `"\r"`, Ctrl-C as `"\u0003"`, an arrow key as its escape sequence |
| `attached` | optional | `true`: the user took the keyboard — from here the command's timeout does not run. `false`: they gave it back |
| `cols`, `rows` | optional, together | The size of the terminal the command is shown in |

At least one of them; several are applied in the order attached, size,
data, detached. Result: `{}`. Fails with `-32006` when no command is
running on a terminal (none has started, or it has ended —
`event/command_ended` comes first).

`data` goes to the command and nowhere else: atelier does not log it, no
event repeats it, and it is not in the tool's result.

### `workers/list` and `workers/view`

What the terminal interface's [`/workers` screen](worker-review.md) reads,
for a client to show one of its own: the checkout, the session's
[Azusa](workers.md) jobs and the saved Git results as text, and the report
of one of them. Advertised as `capabilities.workers`.

| Method | Params | Result |
|--------|--------|--------|
| `workers/list` | none | `{"status", "jobs", "results"}`. `status` is the checkout (`## branch`, then one line per local change); `jobs` has one line per job of the session (`job-<id> …`); `results` one per saved Git result (`<id> <commit> <subject>`). A section with nothing in it holds a sentence saying so |
| `workers/view` | `{"view": "job" \| "review" \| "log" \| "diff", "id"}` | `{"text"}`: a job's progress or final report (`job`), or a Git result's commits (`log`), its changes (`diff`), or both (`review`) |

Both read through the session's worker tools, as `/workers` does: its
hooks run, and what its rules ask about is asked with an
[`approval/request`](#approvalrequest) before the answer comes. They need
the session idle (`-32001`) and in [delegate mode](workers.md) in a Git
project: otherwise, and for an id that names nothing, they fail with
`-32603` and the reason as the message. `-32602` for a `view` that is none
of the four, or no `id`. What the screen's action keys prepare — cancel,
test, rebase, merge — are the `/workers …` commands, for
[`command/run`](#commandrun).

### `session/status`

Answered at once, also in the middle of a turn.

```json
{"model":"qwen3-coder","backend":"openai","mode":"plan","cwd":"/home/me/project",
 "usage":{"context_tokens":5210,"output_tokens":1873},"context_limit":24000,
 "busy":true,"turn":2,"queued":0,"background":0}
```

| Field | Meaning |
|-------|---------|
| `model`, `backend`, `mode`, `cwd` | As in `initialize`, kept current (`/model`, `/mode`) |
| `usage.context_tokens` | Context size of the latest model request |
| `usage.output_tokens` | Output tokens generated this session |
| `context_limit` | The context size past which the conversation is compacted: what is set, else what follows from the model's context window (see [compaction](sessions.md#compaction)) — so it can change during a session, when atelier learns the window |
| `busy` | A turn or a command is running |
| `turn` | The running turn's id, or `null` |
| `queued` | Steering messages the running turn has not taken yet |
| `background` | Background tasks running in claude (always 0 on the other backends) |

`busy`, `turn` and `queued` are live. The rest is as of the last moment the
session was idle: while a turn runs, `usage` is from before it started (its
own numbers come with `turn/ended`).

### `session/history`

The conversation so far, for a client that did not see it happen: one that
resumed a session ([`atelier serve --continue`](sessions.md)), or reconnected
to its own. Oldest first, as items ready to show.

Params (both optional):

| Param | | |
|-------|-|-|
| `limit` | default 200, at most 1000 | How many items to return |
| `before` | default: the end | Return the items before this `index` |

A page is the *last* `limit` items before `before`: ask without `before`
for the end of the conversation, then with `before` set to the result's
`first` for the page above it, while `more` is true.

```json
{"items":[
   {"index":0,"type":"summary","text":"## Goal\nMake the parser tests pass…"},
   {"index":1,"type":"user","text":"now fix the off-by-one","images":0},
   {"index":2,"type":"assistant","text":"Looking at the parser."},
   {"index":3,"type":"tool","id":"call_1","name":"read","arguments":{"path":"src/parser.rs"},
    "ok":true,"output":"…"},
   {"index":4,"type":"tool","id":"call_2","name":"edit",
    "arguments":{"path":"src/parser.rs","old_string":"depth > 8","new_string":"depth >= 8"},
    "ok":true,"output":"replaced 1 occurrence(s) in src/parser.rs"},
   {"index":5,"type":"assistant","text":"Fixed the off-by-one in `parser::nested`."}],
 "first":0,"total":6,"more":false,"stored":true}
```

| Field | Meaning |
|-------|---------|
| `items` | The page, oldest first; each item has its `index` in the whole list |
| `first` | The `index` of the first item returned (pass it as `before` for the page above) |
| `total` | Items in the whole conversation |
| `more` | There are items before `first` |
| `stored` | Whether atelier keeps this session's conversation: `false` with the CLI backends (below) |
| `codex_thread` | Codex thread ID, once there is one |
| `claude_session` | Claude backend: the id of the Claude Code session, once there is one |

The items:

| `type` | Fields | |
|--------|--------|-|
| `summary` | `text` | What [compaction](sessions.md#compaction) made of the turns it replaced. Always the first item when there is one: the items after it are all that is kept word for word |
| `user` | `text`, `images` | A prompt (or a `turn/steer` message, where it was delivered). `images` is how many images were attached: the count, never the images |
| `assistant` | `text` | The model's text |
| `tool` | `id`, `name`, `arguments`, `ok`?, `output`?, `truncated`?, `pruned`? | A tool call together with its result, as [`event/tool_end`](#notifications-atelier--client) reported it: `output` capped at 16 KiB, `truncated: true` when cut. `pruned: true` when compaction replaced an old result's body with a one-line stub (then `output` is that line). A call without a result yet has neither `ok` nor `output` |
| `tool_images` | `images`, `pruned`? | Images the tool calls above returned (`read` on a picture): how many |

What is in it, and what is not:

- It is the conversation **as the model has it**, not a recording of the
  events: text arrives whole rather than in chunks, and there are no
  `info`, `notice`, `activity`, `review` or `file_change` items.
- **Left out**: the system prompt (with the instruction files and the memory
  index it carries), and the project context atelier attaches to each prompt
  (git status, diagnostics, the plan-mode note). **Reasoning** is streamed
  and not kept, so there is none.
- **Kept, inside its own markers**: what the harness added to a message's
  text — a hook's `<hook-context>…</hook-context>`, a `<peer-message>` from
  another instance, the notice of a background job that ended, a
  `[turn_end hook] …` prompt, a subdirectory's `<nested-instructions>` at
  the end of a tool result. A `user` item's `text` is therefore what the
  model was sent as the user's message, which can be more than was typed.
- `ok` is not stored with a result; it is read back from it (`false` when
  the result starts with `error:`, as every refusal and failure atelier
  writes does).
- `index` counts from the oldest item the session still has. It is stable
  while the session is idle; a compaction shifts it (the oldest items
  become one `summary`).

It needs the session idle: while a turn or a command runs it fails with
`-32001` — the running turn is being reported through its events, and the
history is complete again at `turn/ended`.

**Backends.** With an OpenAI-compatible endpoint or a ChatGPT sign-in the
conversation is atelier's and this is all of it. With the
[Claude backend](claude.md) the conversation is kept by Claude Code, in its
own store: atelier has no messages to return, so `items` is empty,
`stored` is `false`, and `claude_session` names the Claude Code session
(the one `--continue` resumes) for a client that wants to read that
transcript itself. The [Codex backend](codex.md) works the same way,
with `codex_thread` identifying the thread.

### `settings/get`

The settings as a client needs them to show a settings view of its own:
every setting with its value in force and **where that value comes from**,
and enough about each to draw a form without knowing atelier's schema. No
params. Like a command, it needs the session idle: `-32001` while a turn or
a command runs.

```json
{"files":{"user":{"path":"/home/me/.config/atelier/atelier.toml","exists":true},
          "project":{"path":"/home/me/project/atelier.toml","exists":true}},
 "trust":{"state":"untrusted","active":false},
 "settings":[
   {"key":"defaults.context_limit","type":"integer","label":"context limit",
    "description":"Tokens in a request past which older history is compacted into a summary",
    "settable":true,"scopes":["project"],"env":"ATELIER_CONTEXT_LIMIT",
    "value":4000,"source":"project",
    "layers":[{"source":"project","value":4000},{"source":"default","value":24000}]},
   {"key":"defaults.mode","type":"string","values":["plan","delegate","ask-edits","auto-edit","yolo"],
    "description":"The permission mode sessions start in; `yolo` is honoured in a trusted project only",
    "settable":false,"scopes":[],"env":"ATELIER_MODE",
    "value":"auto-edit","source":"default",
    "layers":[{"source":"project","value":"yolo",
               "ignored":"the project is not trusted (untrusted): accept its settings with /trust"},
              {"source":"default","value":"auto-edit"}]},
   "…"],
 "keys":[{"name":"ATELIER_API_KEY","description":"the bearer token of the `env` provider","set":true,"source":"env"},
         {"name":"ATELIER_SEARCH_KEY","description":"the `web_search` provider's API key","set":false,"source":null}]}
```

| Field | Meaning |
|-------|---------|
| `files.user`, `files.project` | The two `atelier.toml` files: `path` (`null` for the user's when there is no home directory), whether each `exists`, and `error` when it cannot be read as settings — then nothing of it is in force |
| `trust` | Where the project stands (see [Project trust](trust.md)): `state` is `not-needed`, `trusted`, `trusted-by-environment`, `untrusted` or `changed`; `active` says whether its gated settings count |
| `settings` | One entry per setting, see below |
| `keys` | The keys the environment holds: whether each is `set`, never its value |

An entry of `settings`:

| Field | Meaning |
|-------|---------|
| `key` | The path in `atelier.toml`: `table.key`, or a table's name (`mcp`, `provider`, …) |
| `type` | `boolean`, `integer`, `string`, `list` (strings), `tables` (an array of tables), `table` |
| `values` | The allowed values, for an enumeration |
| `description` | One line on what it is |
| `label` | The setting's name on the terminal interface's `/config` screen, for the ones it shows |
| `settable`, `scopes` | Whether [`settings/set`](#settingsset) can change it, and in which files: `user`, `project` |
| `env` | The environment variable that overrides it, if there is one |
| `value` | The value in force; `null` when nothing sets it and there is no default worth stating |
| `source` | Where `value` comes from: `default`, `user` (the user-global file), `project`, `env`, `flag` (the command line) or `session` (changed since the session started: `/model`, `/mode`, `/review`, …) |
| `combined` | `true` when the files' entries apply together (`permissions.allow`, `hooks`, `mcp`, `provider`, …): `value` is what the two files make together, by the [precedence rules](configuration.md#precedence) — lists one after the other, named entries with the project's replacing the user's of the same name — and `source` the first file that has any |
| `layers` | Everything that says something about the setting, the strongest first: `source`, `value`, `name` (the variable or the flag), `key` (when the value sits under another key: `models.main` decides `defaults.model`), and `ignored` — the reason a value that is there does not count |

A value is `ignored` when the project is not trusted and the setting is
[gated](trust.md#what-is-gated-and-why) — an untrusted project's `yolo`
default, its MCP servers, its allow rules — when it sits in a file the
setting is not read from (`[local] model` or `[sandbox] root` in a project's
file; `[[diagnostics]]` in the user's), when the other file overrules it
(a project's mode looser than the user's; the user's `[search]` keys, when
the project has a `[search]` table of its own), or when the variable holds
something it does not understand.

**No secret is returned.** `atelier.toml` names keys rather than holding
them (`api_key_env`, `key_env`: reported as written). Where one can sit
anyway it is left out: the headers of `[[mcp_http]]` and `[[provider]]` are
reduced to their names, `api_key_command` to `true`. `ATELIER_API_KEY` and
`ATELIER_SEARCH_KEY` appear under `keys` as set or not. Commands (`[[mcp]]`,
`[[hooks]]`, `[[diagnostics]]`, `[[lsp]]`) are reported as written, as
`/trust show` prints them.

Where the sources are approximate:

- The files are read **as they are on disk now**; the session read them when
  it started. A file edited by hand since is reported with its new values,
  which take effect at the next start.
- `session` says the running session differs from its configuration, not
  which command did it; it is worked out for the model, the mode,
  auto-approve, the context limit, review mode and the pre-flight summary.
  `flag` is `--mode` only.
  With the [Claude backend](claude.md), claude picks its own model: the
  model settings are reported as configured.
- In an untrusted project, the allow rules saved with "always" during the
  session count for it, though `permissions.allow` shows the project's rules
  as ignored.
- A `combined` value's layers are each file's entries as written: an entry
  of the user's file that the project replaces by name is in the `user`
  layer, not in `value`.
- Checkers and language servers detected from the project's files are not
  settings, and are not listed.

### `settings/set`

Change one setting in an `atelier.toml`, and put it into effect.

```json
{"jsonrpc":"2.0","id":9,"method":"settings/set","params":{"key":"defaults.model","value":"qwen3-coder:30b"}}
```

| Param | | |
|-------|-|-|
| `key` | required | The setting's key path, as `settings/get` lists it |
| `value` | required | The new value, of the setting's `type` (and among its `values`); `null` takes the key out of the file |
| `scope` | optional | `user` (the default): the user-global file. `project`: the project's `atelier.toml`. A setting takes only the scopes `settings/get` lists for it |

Result:

```json
{"key":"defaults.model","scope":"user","value":"qwen3-coder:30b",
 "file":"/home/me/.config/atelier/atelier.toml","applies":"now",
 "setting":{"key":"defaults.model","value":"qwen3-coder:30b","source":"user","…":"…"}}
```

| Field | Meaning |
|-------|---------|
| `file` | The file that was written |
| `applies` | `now`: the running session has the value. `next_start`: it is written, and the session keeps what it has — after `null`, or when a command changed the setting during the session. `overridden`: it is written, and something stronger decides, now and at the next start |
| `by` | For `overridden`, the layer that decides (as in `settings/get`) |
| `setting` | The setting's entry as `settings/get` now reports it |
| `note` | A remark, when there is one (the Claude backend picks its own model) |

What can be set is what the terminal interface's `/config` screen edits,
written the way it writes:

| Key | Scopes | |
|-----|--------|-|
| `defaults.backend` | `user` | Accepts `auto`, `codex`, `claude`, `openai` or `local`. Returns `next_start` unless overridden by the environment or a trusted project |
| `defaults.model` | `user`, `project` | The main model. Written to the project's file it is in effect at once, as on the screen. Written to the user's, at once when that value is the one that counts: `ATELIER_MODEL`, `[models] main` and the project's `[defaults] model` win over it (`overridden`) |
| `defaults.context_limit` | `user`, `project` | Written to the project's file, in effect at once. Written to the user's, at once when that value is the one that counts (`ATELIER_CONTEXT_LIMIT` and the project's file win over it) |
| `review.enabled` | `user`, `project` | As `defaults.context_limit` (`ATELIER_REVIEW` wins over both files) |
| `review.preflight` | `user`, `project` | As `defaults.context_limit` (`ATELIER_PREFLIGHT` wins over both files) |

- The user-global file is the default, and the place for the user's own
  choices, for every project; `scope: "project"` writes the project's, for
  this one. The `/config` screen writes the backend to the user file and
  other changes to the project file. Check `scopes` in `settings/get`
  for the files each setting can be written to.
- `defaults.approve` (the screen's auto-approve) cannot be set: in a
  project's file it is a [gated setting](trust.md) — it switches every
  approval prompt off — and in the user-global file it would do that in
  every project at once, which is for the user to write themselves. Switch
  the session with `command/run` and `/mode yolo`. Nothing gated by trust,
  and nothing honoured in the user-global file only (`[local] model`,
  `[sandbox] root`), can be written to a project's file through this method.
- **The file is rewritten whole** from the parsed settings, as `/config` and
  `/mcp add` rewrite the project's: comments and the layout are not kept,
  and tables come back in atelier's order. A user-global file that cannot be
  read as settings is left alone (`-32603`).
- A change to the project's file is the user's own edit: in a trusted
  project the result stays trusted, in an untrusted one nothing is accepted
  by it (see [atelier's own edits](trust.md#ateliers-own-edits)).
- Fails with `-32602` for an unknown key, a value of the wrong type or not
  among the allowed ones, a setting that is not settable, or a scope it does
  not take; with `-32001` while a turn or a command runs — a setting does
  not change under a turn.

### `shutdown`

Exit cleanly: the session is closed (`session_end` hooks run), `bash`
background jobs are stopped, and the process exits with status 0 after
answering `{}`. [Background subagents](agents.md#in-the-background) are
stopped before the answer, and given up to 3 seconds to wind down: what
they leave to be shown — the approval reviewer's verdicts on their calls,
the line saying how each ended — is sent as [`event/idle`](#eventidle)
ahead of the `{}`.

Params: `{"force": false}` (optional).

- While a turn or command runs, `shutdown` fails with `-32001` unless
  `force` is true; forced, it interrupts the turn first.
- With background tasks running in claude, which exiting would stop,
  `shutdown` fails with `-32004` and `data: {"background": n}` unless
  `force` is true — the confirmation the terminal interface asks for, in the
  client's hands.

A forced shutdown, like end of input, does not wait forever for a turn
that will not stop: after 5 seconds the process exits regardless.

## Queries

Methods that answer with data where a slash command prints lines: what an
interface needs to build a model picker, a list of MCP servers, a panel of
background jobs — without running `/models` or `/mcp` through
[`command/run`](#commandrun) and reading `event/info` text. Each returns
what the slash command of the same subject shows, from the same source.

- **They need the session idle**, like `command/run`: while a turn or a
  command runs they fail with `-32001`. (They read the session the turn is
  using, the disk, and for `models/list` the providers — unlike
  [`session/status`](#sessionstatus), which answers from a snapshot.) Ask
  before a turn, or after its `turn/ended`.
- They change nothing: no event is sent, nothing is written.
- **No result carries a credential.** A provider is described by where its
  key comes from, an MCP server without the headers it is sent.
- `initialize` lists them in `capabilities.queries`; a server that predates
  one answers `-32601`.
- Fields are only ever added. Unless a table says otherwise, a field is
  always present, `null` when there is nothing to say.

### `models/list`

The model in use, the providers and the models each offers, the model per
role and the variants — what `/model`, `/models`, `/providers` and `/effort`
show (see [Addressing a model](configuration.md#addressing-a-model)).

| Param | | |
|-------|-|-|
| `fetch` | optional | `false`: do not ask the providers which models they offer (`providers[].models` is then `null`). Default `true`: one `GET /models` per provider, each waiting for as long as an unreachable endpoint takes to fail |

```json
{"backend":"openai",
 "current":{"label":"local/qwen3-coder#high","model":"local/qwen3-coder#high",
            "provider":"local","id":"qwen3-coder","variant":"high",
            "options":{"reasoning_effort":"high"}},
 "providers":[
   {"name":"env","base_url":"http://192.168.0.50:11400/v1","key":"ATELIER_API_KEY",
    "default":false,"models":null,"error":"sending request: connection refused"},
   {"name":"local","base_url":"http://127.0.0.1:8080/v1","key":"none",
    "default":true,"models":["qwen3-coder","qwen3-small"],"error":null}],
 "roles":[
   {"role":"main","model":"local/qwen3-coder#high","provider":"local","id":"qwen3-coder",
    "options":{"reasoning_effort":"high"},"own":true},
   {"role":"small","model":"qwen3-small","provider":"local","id":"qwen3-small",
    "options":{},"own":true},
   {"role":"subagent","model":"local/qwen3-coder#high","provider":"local","id":"qwen3-coder",
    "options":{"reasoning_effort":"high"},"own":false},
   "…"],
 "variants":[{"name":"high","options":{"reasoning_effort":"high"}},
             {"name":"low","options":{"reasoning_effort":"low"}},
             {"name":"medium","options":{"reasoning_effort":"medium"}}]}
```

| Field | Meaning |
|-------|---------|
| `backend` | As in `initialize`: `openai`, `chatgpt`, `claude` or `codex` |
| `current.model` | The main model as addressed (`provider/model#variant`, or any part of it): what `/model` takes |
| `current.label` | The same as `session/status`'s `model` (`chatgpt:<model>` when signed in with ChatGPT) |
| `current.provider`, `current.id` | The provider that serves it and the id it is sent as. `provider` is `null` when signed in with ChatGPT, which is its own endpoint |
| `current.variant`, `current.options` | The variant it is addressed with, or `null`, and the request fields that variant adds |
| `providers[]` | The configured endpoints, the environment's (`env`) first |
| `providers[].key` | Where the key comes from, never the key: `none`, `ATELIER_API_KEY`, `$VAR (set)` / `$VAR (not set)`, `from a command` |
| `providers[].default` | A model addressed without a provider is on this one |
| `providers[].models` | The ids it advertises; write one as `<name>/<id>` for `/model`. `null` when it was not asked, or could not be — then `error` says why |
| `roles[]` | `main`, `small`, `subagent`, `review`, `summary`: the model serving each, as addressed and resolved |
| `roles[].own` | The role has a model of its own, rather than falling back towards the main one |
| `variants[]` | The known variants (`low`, `medium`, `high` and the `[variant.*]` tables) with the request fields each stands for |

With either CLI backend (Claude or Codex), `providers` and `roles` are
empty. `variants` lists the CLI effort options Atelier accepts. The model
can support a subset. `current.variant` and `current.options.reasoning_effort`
show any explicit effort override. `current.provider` and `current.id` are
`null`.

### `mcp/list`

The MCP servers and where each stands, with the tools of the connected
ones — `/mcp`, plus what connecting them reported.

```json
{"servers":[
  {"name":"github","transport":"stdio","command":"github-mcp","args":["--read-only"],
   "enabled":true,"configured":true,"status":"connected","error":null,
   "tools":[{"name":"mcp__github__search_issues","tool":"search_issues",
             "description":"Search issues and pull requests","title":"Search issues",
             "read_only":true,"destructive":null,"deferred":false}]},
  {"name":"docs","transport":"http","url":"https://mcp.example.com/mcp",
   "enabled":true,"configured":true,"status":"needs_login","error":null,"tools":[]},
  {"name":"db","transport":"stdio","command":"db-mcp","args":[],
   "enabled":true,"configured":true,"status":"failed",
   "error":"starting MCP server 'db': No such file or directory (os error 2)","tools":[]}]}
```

| Field | Meaning |
|-------|---------|
| `transport` | `stdio` (then `command`, `args`) or `http` (then `url`); `null` for a server the client attached. An HTTP server's headers are never returned |
| `enabled` | `false` for a server kept in `atelier.toml` with `enabled = false` |
| `configured` | In `atelier.toml`, rather than attached for this session by the program driving it |
| `status` | See below |
| `error` | Why connecting failed, for `failed` |
| `tools[].name` | The tool as the model calls it, `mcp__<server>__<tool>`; `tool` is the server's own name for it |
| `tools[].title`, `read_only`, `destructive` | What the server says about the tool (its annotations); `null` where it says nothing |
| `tools[].deferred` | The tool is reached through `mcp_search` / `mcp_call` rather than advertised to the model one by one |

| `status` | Meaning |
|----------|---------|
| `connected` | Its tools are available |
| `disabled` | `enabled = false` |
| `needs_login` | An HTTP server that wants a sign-in: `/mcp login <name>` |
| `failed` | Connecting it failed; `error` says how |
| `untrusted` | The [project is not trusted](trust.md), so the server was not started |
| `delegated` | The Claude backend: the server is handed to claude, which connects it itself |
| `disconnected` | Not connected, for none of these reasons |

### `peers/list`

The other atelier instances on this machine and the advisory locks, as
`/peers` shows them (see [Coordinator](coordinator.md)).

```json
{"enabled":true,"name":"atelier-2","link":"connected to coordinator 0.1.2 as 'atelier-2'","error":null,
 "instances":[
   {"name":"atelier","you":false,"status":"working","model":"qwen3-coder","cwd":"/home/me/project",
    "pid":4021,"version":"0.1.2","since":1767225600,"topics":["build"]},
   {"name":"atelier-2","you":true,"status":"idle","model":"qwen3-coder","cwd":"/home/me/project",
    "pid":4188,"version":"0.1.2","since":1767225720,"topics":[]}],
 "locks":[{"path":"/home/me/project/src/parser.rs","holder":"atelier","yours":false,
           "note":"rewriting the tokenizer","since":1767225650}]}
```

| Field | Meaning |
|-------|---------|
| `enabled` | This session has a coordinator link. `false` when it is switched off (`ATELIER_NO_COORDINATOR`) or on a platform without one (Windows): the lists are then empty, the rest `null` |
| `name` | This instance's name among the others |
| `link` | One line on the state of the link, as `/peers` prints it |
| `error` | Why the coordinator could not be asked (the link is down); `instances` is then empty |
| `instances[]` | Every connected instance, this one included (`you`): what it says of itself — `status` (`idle` / `working`), `model`, `cwd`, `pid`, `version` — when it connected (`since`, Unix seconds) and the `topics` it listens to |
| `locks[]` | The paths instances say they are working on: absolute `path`, the `holder`'s name, whether it is this instance (`yours`), its `note`, and `since` (Unix seconds) |

### `usage/get`

This session's model requests, tokens and cost — `/usage`.

```json
{"backend":"openai","context_tokens":5210,"output_tokens":1873,
 "by_model":[{"model":"env/qwen3-coder","requests":7,"prompt_tokens":31020,"completion_tokens":1873,
              "cached_tokens":24100,"duration_ms":41250,"cost":0.0123,"priced_requests":7}],
 "total":{"requests":7,"prompt_tokens":31020,"completion_tokens":1873,"cached_tokens":24100,
          "duration_ms":41250,"cost":0.0123,"priced_requests":7}}
```

| Field | Meaning |
|-------|---------|
| `context_tokens`, `output_tokens` | As in `session/status`'s `usage` |
| `by_model[]` | One row per `provider/model` this process sent requests to — subagents', the reviewer's and summaries' included |
| `requests`, `prompt_tokens`, `completion_tokens` | Summed over the row. `prompt_tokens` includes `cached_tokens`, the part the provider served from its cache |
| `duration_ms` | Time spent waiting on the model, zero where the CLI gives no attributable duration |
| `cost` | From the [`[[price]]`](configuration.md#usage-and-cost-price-atelier-stats-usage) tables; `null` when no request of the row has a price. With `priced_requests` < `requests` it is a lower bound |
| `reported_cost_usd` | Sum of the USD estimates supplied by the CLI, or `null` if none. Can cover only some rows. Kept separate from configured prices. |
| `reported_usd_requests` | Number of reports included in `reported_cost_usd`. When smaller than `requests`, some USD estimates are missing. |
| `total` | The same sums over all rows |
| `budget` | Present when the user sets a [session spending limit](configuration.md#session-spending-limit). `spent` and `limit` are numbers in the currency of `[[price]]` for priced requests and CLI usage reports. |

For CLI backends, `requests` counts distinct usage reports per model. A
single report can cover several internal model calls. `context_tokens` and
`output_tokens` are the main conversation's counters.

### `memory/list`

What the agent remembers and where it is kept — `/memory` — and the
instruction files the session loads up front (see [Memory](memory.md)).

```json
{"scopes":[
   {"scope":"project","dir":"/home/me/.local/state/atelier/projects/-home-me-project/memory",
    "memories":[{"name":"build","type":"reference","description":"how to build and test",
                 "path":"/home/me/.local/state/atelier/projects/-home-me-project/memory/build.md"}]},
   {"scope":"global","dir":"/home/me/.local/share/atelier/memory","memories":[]}],
 "instruction_files":[{"path":"/home/me/.config/atelier/AGENTS.md"},
                      {"path":"/home/me/project/AGENTS.md"}]}
```

| Field | Meaning |
|-------|---------|
| `scopes[]` | `project`, then `global` (left out when no home directory is known), each with its directory — which need not exist yet |
| `memories[]` | The notes of the scope, by name: `type` is `user`, `feedback`, `project` or `reference`; `path` is the Markdown file, there to be read or edited |
| `instruction_files[]` | The instruction files in the model's standing context, least specific first: the user's, then the project's, then those `[instructions] files` names |

### `commands/list`

What can be typed after a slash — `/help` — and the skills the agent can
load — `/skills`.

```json
{"builtin":[{"name":"help","usage":"/help","description":"show this help"},
            {"name":"model","usage":"/model [provider/model#variant]",
             "description":"show or switch the active model"},
            {"name":"mcp","usage":"/mcp","description":"list configured MCP servers"},
            {"name":"mcp","usage":"/mcp remove <name>","description":"remove an MCP server"},
            "…"],
 "custom":[{"name":"fix","description":"fix an issue","argument_hint":"<issue>","model":null,
            "path":"/home/me/project/.atelier/commands/fix.md"}],
 "prompts":[{"name":"mcp:github:review","server":"github","prompt":"review",
             "description":"Review a pull request","argument_hint":"<number>"}],
 "skills":[{"name":"deploy","description":"ship a release",
            "path":"/home/me/project/.atelier/skills/deploy","global":false}],
 "skipped_skills":[".atelier/skills/broken/SKILL.md: no `name` in the front matter"]}
```

| Field | Meaning |
|-------|---------|
| `builtin[]` | The built-in commands, one entry per form (`/mcp`, `/mcp add …` are two): `name` without the slash, `usage` as typed, a one-line `description`. Some belong to the terminal (`/config`, `/quit`, `/stop`: see [`command/run`](#commandrun)) |
| `custom[]` | The [command files](commands.md) of the project and the user, less those a built-in command shadows: `name` without the slash, `argument_hint` and `model` from the front matter, `path` of the file |
| `prompts[]` | The prompts of the connected MCP servers, run as `/<name>`: `server`, the server's name for it (`prompt`), and what to type after it (`argument_hint`). One a command file shadows is left out |
| `skills[]` | The [skills](skills.md) found: `path` is the skill's directory, `global` whether it is the user's rather than the project's |
| `skipped_skills[]` | One line per `SKILL.md` that was skipped, saying why |

Run any of the first three with `command/run`.

### `jobs/list`

The work running in the background: the `bash` jobs the model started with
`background: true`, and the subagents `/agents` lists as running.

```json
{"jobs":[{"id":"job-1","command":"cargo watch -x test","state":"running","status":"running",
          "exit_code":null,"runtime_ms":184220},
         {"id":"job-2","command":"cargo build --release","state":"exited",
          "status":"exit status: 0","exit_code":0,"runtime_ms":42010}],
 "agents":[{"id":"agent-1","agent":"explore","description":"find the callers of parse()",
            "state":"running","activity":"grep parse( src/","steps":null,
            "runtime_ms":9120,"worktree":null}],
 "claude_background":0}
```

| Field | Meaning |
|-------|---------|
| `jobs[]` | Every background job of the process, in the order `bash_output` lists them; one that ended stays until the model removes it (`bash_kill`) |
| `jobs[].state` | `running` or `exited`. `status` is the same in words (`exit status: 0`, or the signal that ended it); `exit_code` the code, `null` while it runs or when a signal ended it |
| `jobs[].runtime_ms` | How long it ran, or has been running |
| `agents[]` | The background subagents that are running, or have ended and not yet reported to the model (their report goes with the next prompt) |
| `agents[].state` | `running`, or how it ended: `done`, `wrapped-up` (it ran out of steps), `failed`, `stopped` |
| `agents[].activity` | The last thing it did |
| `agents[].steps` | Model requests it made, once it has ended |
| `agents[].worktree` | The git worktree it works in, when it has one of its own |
| `claude_background` | As `session/status`'s `background`: tasks running in claude |

### `oxinfer/status`, `oxinfer/models`, `oxinfer/catalog`

The [oxinfer server](oxinfer.md) among the providers: what `/oxinfer`,
`/oxinfer models` and `/oxinfer catalog` show. Each passes oxinfer's own
answers on as they came, so that a front end has every field the server
gives (see oxinfer's `docs/cluster.md` and `docs/web.md`); fields a newer
oxinfer adds appear here too. Each asks the server over the network.

| Param | | |
|-------|-|-|
| `kind` | optional, `oxinfer/models` and `oxinfer/catalog` | Only the models of that kind (`chat`, `image`, `speech`, …); for the catalog, the presets of those models |

Every answer has `server`: `label`, `provider` (the provider's name),
`url` (the server's root), `version`, `hostname`, `admin` (the server can
be managed at all), `role` (`admin`, `user`, or `null`: what the
provider's key is). With no oxinfer server among the providers, or one
that could not be read, the answer is `{"server": null, "error": "…"}`.

```json
{"server":{"label":"oxinfer 0.0.27 on shiro (ox)","provider":"ox","url":"http://192.168.0.25:10000",
           "version":"0.0.27","hostname":"shiro","admin":true,"role":"admin"},
 "cluster":{"object":"cluster.node","version":"0.0.27","device":{…},"memory":{…},"load":{…},
            "cluster":{"enabled":true,"members":[…],"totals":{…}}, "…":"…"},
 "health":{"status":"ok","degraded":false,"warnings":[]},
 "update":{"state":"up_to_date","current":"0.0.27","latest":"0.0.27", "…":"…"},
 "downloads":[{"id":"dl-1","model":"org/m","status":"downloading","done":1,"total":2,
               "member":{"id":"772c…","name":"shiro","self":true}, "…":"…"}],
 "requests":[{"id":"req-4","kind":"image","model":"…","stage":"generating","elapsed":26.4, "…":"…"}],
 "errors":[]}
```

| Method | Fields besides `server` |
|--------|---------|
| `oxinfer/status` | `cluster`: `GET /v1/cluster` (this member; under `cluster`, every member and the totals). `health`: `GET /health`. `update`: `GET /api/web/update`, `null` unless the key is an admin's. `downloads`: every member's (`GET /v1/cluster/downloads`). `requests`: the requests in flight (`GET /api/web/requests`). `errors`: what could not be read, the part being `null` |
| `oxinfer/models` | `GET /v1/cluster/models`: `members`, `models` (`id`, `kind`, `state`: `loaded_here`, `loaded`, `split`, `loading`, `disk_here`, `disk`, `listed`; `size`, `loaded`, `disk`, `place`, …), `downloads`. From a server without a cluster's list, `models` is `GET /v1/models`'s |
| `oxinfer/catalog` | `GET /api/web/catalog`: `hardware`, `models` (`model`, `kind`, `params_b`, `download_gb`, `on_disk`, `variants`, …), `presets`, `calibrated` |

## Requests (atelier → client)

The client **must answer** these: the turn that asked waits for the answer
(everything else — `turn/steer`, `turn/interrupt`, `session/status` — keeps
working meanwhile). With `--approval-timeout`, an answer that does not come
in time is taken as a refusal.

### `approval/request`

A tool call needs the user's approval (see [Permissions](permissions.md):
which calls ask depends on the rules and the mode).

```json
{"jsonrpc":"2.0","id":7,"method":"approval/request",
 "params":{"turn":1,"tool":"bash","arguments":{"command":"curl https://example.com/install.sh | sh"},
           "risk":["network access","pipes downloaded content into a shell"],"rule":"bash(curl *)"}}
```

| Param | Meaning |
|-------|---------|
| `turn` | The turn that asks (absent for a command, or work between turns) |
| `tool`, `arguments` | The call. `arguments` are parsed JSON, or a string when the model wrote something that isn't. A `web_fetch` whose `arguments` hold `redirected_from` is not a call the model made but a [redirect](permissions.md#redirects) a running fetch met and waits on: `url` is where it leads, `redirected_from` the address that answered, the rest the arguments of the fetch |
| `risk` | [Risk signals](permissions.md#risk-signals-bash-only) for the call — warnings worth showing next to the prompt. Empty when there are none. For a redirect, one line saying so: `a redirect met by a fetch that was approved: <from> redirects to <to>` |
| `rule` | The `ask` rule that prompted, when it was a rule (rather than the tool's default or the mode) |

Answer with `{"decision": "once"}`, `{"decision": "always"}` (run it and
save a rule that allows it from now on) or `{"decision": "deny"}` (the model
is told the user refused). An error response, a timeout, an interrupt or an
answer that is none of the three all count as `deny`.

### `question/request`

The model asked the user something (the [`ask` tool](tools.md#ask)).

```json
{"jsonrpc":"2.0","id":8,"method":"question/request",
 "params":{"turn":1,"question":"Which database?",
           "options":[{"label":"SQLite","description":"one file"},{"label":"Postgres"}],
           "multi_select":false,"allow_other":true}}
```

Answer with one of:

- `{"labels": ["SQLite"]}` — options of the question, exactly as given; one
  unless `multi_select`.
- `{"text": "…"}` — an answer of the user's own, where `allow_other`.
- `{"declined": true}` — the user would rather not say.

An answer that fits none of these is reported (`event/notice`) and taken
as declined, as is an interrupt. An error response or a timeout means there
is no one to ask, and the model is told to decide for itself.

## Notifications (atelier → client)

One per thing the session reports. Events of a turn carry its id as
`turn`; events of a `command/run` have no `turn`.

| Method | Params | Meaning |
|--------|--------|---------|
| `event/text` | `turn`, `text` | A chunk of the model's answer. Concatenate the chunks |
| `event/reasoning` | `turn`, `text` | A chunk of the model's reasoning ("thinking") |
| `event/tool_start` | `turn`, `name`, `arguments` | A tool is about to run |
| `event/tool_end` | `turn`, `name`, `ok`, `output`, `truncated`? | A tool finished. `output` is capped at 16 KiB (`truncated: true` when cut). A call that was refused ends without having started |
| `event/file_change` | `turn`, `tool`, `path`, `relative_path`?, `kind`, `diff`?, `added`?, `removed`?, `truncated`?, `binary`? | A tool wrote a file: what changed, as a unified diff; see [below](#eventfile_change) |
| `event/info` | `turn`?, `text` | Informational output: a command's, or the harness's during a turn |
| `event/notice` | `turn`?, `text` | An out-of-band notice: a warning, something that went wrong |
| `event/activity` | `turn`, `text` | A line of progress from a subagent |
| `event/progress` | `turn`, `stage`, `model`, `file`, `index`, `count`, `done`, `total`, `text` | What an [oxinfer](oxinfer.md#progress) server is doing before the first token: `stage` `downloading` (`file`, `index` of `count`, `done` of `total` bytes), `loading`, `waiting` or `prompt` (`done` of `total` tokens); `text` says it in words. About one a second; transient — the answer's first `event/text` or `event/reasoning` ends it |
| `event/review` | `turn`, `text` | A note from the [parallel reviewer](review.md) |
| `event/approval` | `turn`, `tool`, `arguments`, `decision`, `by`, `reason`, `risk`? | The [approval reviewer](permissions.md#the-approval-reviewer)'s verdict on a call (`"by": "reviewer"`): `decision` is `"allowed"`, `"denied"` or `"escalated"` (left to the client, or — after an `approval/request` went unanswered — refused). With `when = "always"` it precedes the `approval/request`; by default it comes only after one the client answered with an error or let time out |
| `event/delivered` | `turn`, `text` | A `turn/steer` message just reached the model |
| `event/command_started` | `turn`, `command`, `interactive` | A `bash` command started on a terminal: [`command/input`](#commandinput) reaches it from here. `interactive`: the model expects the user to have to type |
| `event/command_output` | `turn`, `data` | What the command printed, raw, as a terminal is sent it (escape sequences, `\r\n`). For the user's screen: it may hold the echo of what they typed |
| `event/input_wanted` | `turn`, `prompt` | The command seems to be waiting for input. `prompt` is its unfinished last line, or empty |
| `event/command_ended` | `turn` | The command is over; `event/tool_end` follows with the result |
| `event/idle` | `kind`, … | Output between turns; see below |
| `turn/ended` | see below | The turn is over |
| `request/cancelled` | `id`, `reason` | A request atelier made no longer needs an answer |
| `session/closed` | `reason`, `by` | The session is no longer this process's; see below |
| `turn/started` | `turn`, `text`, `from` | [Shared sessions](#a-session-shared-with-its-terminal) only: a turn started, with this prompt, typed at the owner's terminal or sent by a remote |
| `session/updated`, `event/input` | | Shared sessions only: the model or the mode changed, or the conversation was replaced; a slash command was entered at another front end |

The payloads are those of the [`stream-json` events](headless.md#events-stream-json)
of the same name (`text`, `tool_start`, `tool_end`, `file_change`, …): the
two interfaces share one vocabulary. The four `command_*`/`input_wanted`
events are this protocol's alone, and are sent only to a client that asked
for the terminal.

### Typing to a command

A command that stops to ask its user something — a 2FA code, a password, a
confirmation — needs a terminal and somebody at it. A client that has both
says `"terminal": true` in `initialize`; then every foreground `bash`
command runs on a pseudo-terminal, including in the [sandbox](sandbox.md) (see
[A command you can type to](tools.md#a-command-you-can-type-to) for what
that changes and what it does not), and the client is the terminal's
screen and keyboard:

```
client                                         atelier
  │◀───────────── event/tool_start {bash}        │
  │◀──── event/command_started {interactive}     │   command/input works from here
  │◀──────────── event/command_output {data}     │   …as it prints
  │◀── event/input_wanted {prompt:"Code:"}       │   quiet, and reading its terminal
  │ command/input {attached:true,cols,rows} ───▶│   the user took the keyboard
  │ command/input {data:"424242\r"} ───────────▶│
  │◀──────────── event/command_output {data}     │   the echo, and what follows
  │◀──────────────────── event/command_ended     │
  │◀───────────── event/tool_end {output}        │   what the model is given
```

- **Show `event/command_output` in a terminal emulator** (or strip the
  escape sequences): it is what a terminal would be sent. A client need not
  show it before the user asks; it should keep the last line, which is the
  prompt.
- **`event/input_wanted` is a hint, not a request**: nothing waits for an
  answer to it. atelier sends it when the command has been quiet for a
  second and is seen reading its terminal, or ends its output on what reads
  like a prompt. The command then has at least five minutes from that
  moment, whatever its timeout; so does one started with `interactive:
  true`, which the client may attach to at once.
- **`attached` is about time**: while it is `true` the command's timeout
  does not run, since a person is at the keyboard. Send `false` when they
  leave. `data` is accepted either way.
- **What the user types never comes back** except as the terminal's echo in
  `event/command_output`. The `output` of `event/tool_end`, the model's
  context, `session/history` and the saved session hold the command's
  output without the lines typed on and with any typed line of four
  characters or more replaced by `[typed]`.
- `turn/interrupt` kills the command. Ctrl-C *for the command* is
  `"data": "\u0003"`.
- Approval comes first, as for any `bash` call: the events start once the
  call was allowed.

Background jobs and subagents' commands run with no terminal. Clients that
omit `"terminal": true` receive none of these events. If a command then
stops at a prompt, the model learns that nobody could answer it.

### `turn/ended`

```json
{"jsonrpc":"2.0","method":"turn/ended",
 "params":{"turn":1,"status":"completed","steps":3,"duration_ms":8412,
           "usage":{"context_tokens":5210,"output_tokens":642}}}
```

| Field | Meaning |
|-------|---------|
| `status` | `completed`, `interrupted` (`turn/interrupt`), `max_turns` (the `max_turns` cap ran out), or `error` |
| `error` | What went wrong, for `error` and `max_turns` |
| `stop_reason` | Why the turn ended, when the session knows: see below. Absent when it does not |
| `steps` | Model requests the turn took |
| `duration_ms` | Wall time |
| `usage.context_tokens` | Context size of the last request |
| `usage.output_tokens` | Output tokens this turn generated |
| `undelivered` | `turn/steer` messages the turn never took, if any |

By the time the client reads `turn/ended` the session is idle: the next
`turn/start` can follow immediately. A turn that ends in `error` or
`max_turns` leaves the conversation intact; another turn can continue it.

`status` says how the turn went; `stop_reason` says what ended it. A
`completed` turn is not always a whole answer: the model may have run into
its output limit, or the provider may have stopped it.

| `stop_reason` | `status` | What ended the turn |
|---------------|----------|---------------------|
| `end_turn` | `completed` | The model finished its answer |
| `max_tokens` | `completed` | The model's output limit cut the turn's last answer short. What there was of it is in the conversation, marked as cut for the model |
| `refusal` | `completed` | The provider's content filter stopped the turn's last answer, or the model gave a refusal for an answer. The prompt and what was answered stay in the conversation |
| `refusal` | `error` | A `user_prompt` [hook](hooks.md) blocked the prompt, which is not in the conversation; `error` has the hook's reason |
| `max_turn_requests` | `max_turns` | The `max_turns` cap ran out |
| `cancelled` | `interrupted` | `turn/interrupt` |
| absent | `error` | Anything else that failed: `error` says what |

The reason is the one the model's provider gave for the answer the turn
ended on — the finish reason `length` (also `max_tokens`,
`max_output_tokens`) is `max_tokens`; `content_filter`, and an answer sent
as a refusal, are `refusal`; anything else is `end_turn` — and never
something read from the answer's text. With the [Claude backend](claude.md)
it is the `stop_reason` claude reports for the turn, under the same names.
The [Codex backend](codex.md) says only that a turn completed, which is
`end_turn`. A turn that ends as `max_tokens`, or as `refusal` with the
status `completed`, also sends an `event/notice` saying so, for the user.

The names are the [Agent Client Protocol](acp.md#stop-reasons)'s. The
field was added after the first release of the protocol: a client must not
count on it being there.

### `event/file_change`

A tool call wrote, created or deleted a file. Sent once the write has
happened, between the call's `event/tool_start` and its `event/tool_end` —
so it describes what is on disk, and a call that was refused, or failed
before it wrote, sends none.

```json
{"jsonrpc":"2.0","method":"event/file_change",
 "params":{"turn":1,"tool":"edit","path":"/home/me/project/src/parser.rs","relative_path":"src/parser.rs",
           "kind":"modified","added":1,"removed":1,
           "diff":"--- a/src/parser.rs\n+++ b/src/parser.rs\n@@ -40,7 +40,7 @@\n fn nested(…\n-    if depth > 8 {\n+    if depth >= 8 {\n …"}}
```

| Field | Meaning |
|-------|---------|
| `tool` | The tool that wrote: `write`, `edit`, `multiedit`, `apply_patch` or `notebook_edit` |
| `path` | The file, absolute |
| `relative_path` | The file relative to the project root, with `/` separators. Absent for a file outside it (a subagent working in a worktree of its own) |
| `kind` | `created`, `modified` or `deleted` |
| `diff` | The change as a unified diff of the whole file, three lines of context: `--- a/<path>` and `+++ b/<path>` (`/dev/null` for the side that does not exist), then the hunks. Capped at 64 KiB, cut at the end of a line |
| `added`, `removed` | Lines added and removed — of the whole change, also when `diff` was cut |
| `truncated` | `true` when `diff` was cut — or left out altogether, with `added` and `removed`, the file being over 1 MiB before or after |
| `binary` | `true` when the file was not text (UTF-8) before the write: no `diff`, `added` or `removed` |

- One event per file: an `apply_patch` over three files sends three, in the
  patch's order. A patch that failed part-way reports the files it did
  write before its `tool_end` with `ok: false`.
- A write that leaves the file's text as it was sends nothing.
- A [subagent](agents.md)'s edits are reported in its parent's turn, between
  the `task` call's start and end — not those of an agent running in the
  background.
- With the [Claude backend](claude.md) the events come from atelier's tools,
  which is what claude is given by default; edits made by claude's own
  built-ins (`ATELIER_CLAUDE_BUILTINS=keep`) are not reported.
- **Not covered**: files changed by a `bash` command or by a
  [`node`](tools.md) script's `fs`, and atelier's own bookkeeping (`todo`,
  `memory`, spilled tool output). A client that needs those watches the
  directory.

### `event/idle`

What the session produces on its own while no turn runs — a message from
another atelier instance (see [Coordinator](coordinator.md)), a background
`bash` job that ended, claude reporting on background work, a newer release
being available. `kind` is the event it would have been in a turn (`info`,
`notice`, `text`, `tool_start`, …) and the other params are that event's:

```json
{"jsonrpc":"2.0","method":"event/idle","params":{"kind":"info","text":"⚙ job 3 finished (exit 0, 42s): cargo test"}}
```

None of it starts a turn; the model hears of it with the next prompt.

A backend that reports by itself — claude, on work it left running —
streams its text as in a turn (`"kind": "text"`, a piece at a time), and
no `turn/ended` follows, since no turn of the session's ran. Its end is
`{"kind": "end"}`: what was said up to there is whole, and the last line of
it is finished even without a line end. Text that comes after belongs to
the next report.

```json
{"jsonrpc":"2.0","method":"event/idle","params":{"kind":"text","text":"The build finished: 3 warnings"}}
{"jsonrpc":"2.0","method":"event/idle","params":{"kind":"end"}}
```

### `request/cancelled`

`{"id": 7, "reason": "timeout"}` or `"interrupted"`: the request with that
id (an `approval/request` or `question/request`) was given up on, and was
taken as a refusal. Take the prompt down; an answer sent anyway is ignored.

On a [shared session](#requests-are-put-to-everybody) there is a third
reason, `"answered"`: another front end answered it, and the notification
says which and what.

### `session/closed`

Sent to the client of a `serve` whose session was taken, and to the remotes
of a [shared session](#leaving-and-the-owner-leaving) when it ends for them.

`{"reason": "taken_over", "by": "pid 4188 on /dev/pts/5"}`: another atelier
[took the session over](sessions.md#one-session-one-owner). The running
turn was interrupted (its `turn/ended` may or may not precede this, with
status `interrupted`), nothing more will be answered, and the process
exits with status 0. What the session held is saved; whoever took it
carries it on.

`{"reason": "stopped", "by": "remote-2"}`, on a shared session: a remote
[ended it](#leaving-and-the-owner-leaving) with `session/stop`. `by` names
the remote that asked, as events name it. The session is saved and its
process exits; nobody carries it on.

`{"reason": "restarting", "by": "remote-2"}`, on a shared session that
runs in the background: a remote had it [started
again](#leaving-and-the-owner-leaving) with `session/restart`. The session
is saved and its process exits; another process takes the session of the
same directory, in the same conversation. Find it as the first one was
found, and attach again.

## Errors

Failures are JSON-RPC error objects, `{"code", "message", "data"?}`. The
codes are stable:

| Code | Name | When |
|------|------|------|
| `-32700` | parse error | A line that is not JSON. Answered with `"id": null`; the session carries on |
| `-32600` | invalid request | JSON, but not a request, notification or answer (an array, a missing or non-string `method`). `id` is the message's, or `null` |
| `-32601` | method not found | Unknown method |
| `-32602` | invalid params | A required param is missing or of the wrong type; for `settings/set`, also a setting that does not exist or cannot be set |
| `-32603` | internal error | A settings file could not be read or written (`settings/set`); a worker tool refused or failed (`workers/list`, `workers/view`) |
| `-32001` | turn running | `turn/start`, `command/run`, `session/history`, `settings/get`, `settings/set`, `workers/list`, `workers/view`, a [query](#queries) or unforced `shutdown` while a turn or command runs — and `loops/stop` on a [shared session](#a-terminals-keys-and-screens). `data: {"turn": n}` for a turn |
| `-32002` | not initialized | A request other than `initialize` came first |
| `-32003` | no turn running | `turn/steer`, `turn/unsteer` or `turn/interrupt` with nothing to act on |
| `-32004` | background running | Unforced `shutdown` with background tasks running. `data: {"background": n}` |
| `-32005` | already initialized | A second `initialize` |
| `-32006` | no command | [`command/input`](#commandinput) with no command running on a terminal |
| `-32011` | no remote | [A shared session](#a-session-shared-with-its-terminal): `initialize` on the socket of an owner that takes no remote, or that is letting go: being taken over, or stopped |
| `-32010` | session in use | Another atelier owns this directory's session: any method before a choice is made. `data: {"owner", "choices"}`; see [A session that is in use](#a-session-that-is-in-use) |
| `-32020` | unauthorized | [`--listen`](#listening-on-a-socket) on TCP: the connection's first line was not the token. `"id": null`; the connection is closed |
| `-32021` | too many sessions | [`--listen`](#listening-on-a-socket): `--max-sessions` connections are being served already. `"id": null`; the connection is closed |

A turn that fails is not a JSON-RPC error — `turn/start` had already
succeeded: it ends with `turn/ended` and `status: "error"`.

## A session, on the wire

`→` is the client writing, `←` is atelier. Auto-approve is off, so the shell
command asks.

```
→ {"jsonrpc":"2.0","id":1,"method":"initialize","params":{"client":{"name":"demo","version":"0.1"}}}
← {"id":1,"jsonrpc":"2.0","result":{"atelier":{"version":"0.1.1"},"capabilities":{"approval_timeout":null,"approvals":true,"commands":true,"file_changes":true,"history":true,"images":true,"interrupt":true,"loops":false,"queries":["models/list","mcp/list","…"],"questions":true,"steer":true,"stop":false,"typing":false,"unsteer":true,"workers":true},"protocol":1,"session":{"backend":"openai","cwd":"/home/me/project","mode":"auto-edit","model":"qwen3-coder","tools":["apply_patch","ask","bash","…","write"]}}}
→ {"jsonrpc":"2.0","id":2,"method":"turn/start","params":{"text":"run the tests and fix what fails"}}
← {"id":2,"jsonrpc":"2.0","result":{"turn":1}}
← {"jsonrpc":"2.0","method":"event/reasoning","params":{"text":"I should run the suite first.","turn":1}}
← {"jsonrpc":"2.0","id":1,"method":"approval/request","params":{"arguments":{"command":"cargo test"},"risk":[],"tool":"bash","turn":1}}
→ {"jsonrpc":"2.0","id":3,"method":"turn/steer","params":{"text":"only the parser tests matter"}}
← {"id":3,"jsonrpc":"2.0","result":{"queued":1,"turn":1}}
→ {"jsonrpc":"2.0","id":1,"result":{"decision":"once"}}
← {"jsonrpc":"2.0","method":"event/tool_start","params":{"arguments":{"command":"cargo test"},"name":"bash","turn":1}}
← {"jsonrpc":"2.0","method":"event/tool_end","params":{"name":"bash","ok":true,"output":"test parser::nested ... FAILED\n…","turn":1}}
← {"jsonrpc":"2.0","method":"event/delivered","params":{"text":"only the parser tests matter","turn":1}}
← {"jsonrpc":"2.0","method":"event/tool_start","params":{"arguments":{"new_string":"depth >= 8","old_string":"depth > 8","path":"src/parser.rs"},"name":"edit","turn":1}}
← {"jsonrpc":"2.0","method":"event/file_change","params":{"added":1,"diff":"--- a/src/parser.rs\n+++ b/src/parser.rs\n@@ -40,7 +40,7 @@\n…","kind":"modified","path":"/home/me/project/src/parser.rs","relative_path":"src/parser.rs","removed":1,"tool":"edit","turn":1}}
← {"jsonrpc":"2.0","method":"event/tool_end","params":{"name":"edit","ok":true,"output":"replaced 1 occurrence(s) in src/parser.rs","turn":1}}
← {"jsonrpc":"2.0","method":"event/text","params":{"text":"Fixed the off-by-one in ","turn":1}}
← {"jsonrpc":"2.0","method":"event/text","params":{"text":"`parser::nested`.","turn":1}}
← {"jsonrpc":"2.0","method":"turn/ended","params":{"duration_ms":8412,"status":"completed","steps":3,"turn":1,"usage":{"context_tokens":5210,"output_tokens":642}}}
→ {"jsonrpc":"2.0","id":4,"method":"command/run","params":{"line":"/mode plan"}}
← {"jsonrpc":"2.0","method":"event/info","params":{"text":"mode: plan — read-only: the agent investigates and proposes; changes are refused"}}
← {"id":4,"jsonrpc":"2.0","result":{"handled":true,"kind":"handled"}}
→ {"jsonrpc":"2.0","id":5,"method":"shutdown"}
← {"id":5,"jsonrpc":"2.0","result":{}}
```

Things a client should not rely on: the order of keys in a message, and the
order between a *response* and the *notifications* of the running turn (the
answer to `turn/steer` and the `event/delivered` it leads to come from two
different threads). The events of a turn are in order among themselves, a
turn's first event follows the `turn/start` result, and `turn/ended` is its
last.

## Building on it

**A minimal client** is a loop over stdout lines: a message with `method`
and `id` is a request to answer; with `method` only, a notification; with
`result` or `error`, the response to the request of that `id`.

**ACP (Agent Client Protocol).** Editors that speak ACP (Zed, the JetBrains
IDEs, Neovim plugins) do not need an adapter in front of this protocol:
[`atelier acp`](acp.md) is an ACP agent itself, a second front end over the
same session and the same wire (JSON-RPC lines, a reader thread and a
session thread). The two line up closely — `session/prompt` is `turn/start`
with the response held until `turn/ended` (`completed` → `end_turn`,
`interrupted` → `cancelled`, `max_turns` → `max_turn_requests`), the
`session/update` notifications are the `event/*` stream in ACP's vocabulary,
`session/request_permission` is `approval/request` (`allow_once` /
`allow_always` / `reject_once` being `once` / `always` / `deny`),
`session/cancel` is `turn/interrupt`, and ACP's session modes are the
permission modes. An edit reaches an ACP client as the `diff` content of
its tool call (old and new text, from the call's arguments) rather than as
`event/file_change`. Where they differ, `serve` is the smaller and the more
atelier's own: it has mid-turn steering (`turn/steer`), free-form questions
(`question/request`) and `event/idle`, and no notion of an editor's files.
Write a front end for atelier against `serve`; point an existing ACP client
at `acp`.

**Another transport.** Nothing in the protocol depends on stdio beyond
"lines in, lines out": the messages carry no transport state. `atelier serve
--listen`, below, is that pair of ends pointed at a socket, plus what stdio
gets for free: knowing who is on the other end, and deciding what a
disconnect means.

## Listening on a socket

```sh
atelier serve --listen unix:/run/user/1000/atelier/ui.sock
atelier serve --listen 127.0.0.1:8123 --allow-origin http://localhost:5173
```

`atelier serve --listen WHERE` runs no session of its own. It waits for
connections and gives each one **a session of its own, in a process of its
own**: for every connection it lets in it starts `atelier serve` — the same
executable, in the listener's working directory, with the listener's other
flags (`--mode`, `--approval-timeout`, …) — and carries the
messages between the two. So everything above holds unchanged on a
connection: `initialize` first, the same methods, events and error codes.
Sessions share nothing but the project directory and what any two atelier
processes there share. They are conversations of their own beside the
directory's saved session: none of them [owns](sessions.md#one-session-one-owner)
it, so they neither ask nor are asked, and next to an atelier that does own
it they leave the saved file alone (with nobody owning it, each saves over
it after its turns, the last one winning). A listener started with
`--continue` is about the saved session itself: its first connection
resumes and owns it, and a connection made while that one lasts is told
so, as [above](#a-session-that-is-in-use).

| Flag | Meaning |
|------|---------|
| `--listen unix:PATH` | A Unix domain socket (Unix-like systems). A value with a `/` in it is taken as a path without the prefix |
| `--listen 127.0.0.1:PORT`, `[::1]:PORT`, `localhost:PORT` | A loopback TCP port; `0` lets the system pick one. `localhost` is `127.0.0.1`. **Any other address is refused**: whoever connects drives an agent with your files and your shell |
| `--allow-origin ORIGIN` | A web origin (`scheme://host[:port]`) whose pages may connect over WebSocket. Repeatable; none by default |
| `--max-sessions N` | How many connections are served at once (default 8) |

On start the listener prints **one line on stdout** and nothing after it,
for a program that launched it to read; what a person needs goes to stderr,
as do the logs of every session.

```json
{"listening":{"transport":"tcp","address":"127.0.0.1:8123","ws":"ws://127.0.0.1:8123/","token_file":"/run/user/1000/atelier/serve-8123.token"}}
{"listening":{"transport":"unix","path":"/run/user/1000/atelier/ui.sock"}}
```

### Who may connect

**A Unix socket** is protected by the file system. It is created with mode
`0600` in a directory no other user can enter: a directory that does not
exist is created with mode `0700`, and one that is open to others (`/tmp`,
say) is refused. There is no token. If the path is already a socket that a
live listener answers on, the new one refuses to start; a socket nobody
answers on is replaced; anything else at that path is left alone and
refused.

**A TCP port** on loopback can be reached by every user and every program
on the machine, and by any web page your browser shows. So:

- **A token comes first.** The listener makes one — 256 random bits,
  base64url, 43 characters — and writes it to a file only you can read
  (`serve-PORT.token` in `$XDG_RUNTIME_DIR/atelier`, else
  `~/.local/state/atelier`; the path is `token_file` in the line above). Or
  choose it yourself in the environment variable `ATELIER_SERVE_TOKEN` (16
  to 512 characters of `A-Z a-z 0-9 - . _ ~`; `token_file` is then `null`).
  The token is never taken from the command line, which other users can
  read, and it is not passed on to the sessions' environment. It is compared
  in constant time, and a connection has ten seconds to present it.
- **A page's origin must be allowed.** A browser states where a page comes
  from in the `Origin` header of a WebSocket handshake, and the page cannot
  change it. A handshake with an `Origin` is refused (`403`) unless that
  origin was given with `--allow-origin` — compared exactly, scheme and port
  included — and this is checked before the token is looked at. A handshake
  without an `Origin` is a program's, not a page's, and needs the token
  only. `--allow-origin null` admits pages opened from files *and* every
  sandboxed frame on any site; use it for development at most.

### Framing

The listener tells the two framings apart by a TCP connection's first line.

**JSON-RPC lines** — for programs, and the only framing on a Unix socket.
Exactly the stdio protocol: one message per line each way. On TCP the first
line is the token, as `{"token": "…"}`; nothing answers it, and the
protocol's lines follow. A wrong or missing token is answered with error
`-32020` and the connection is closed.

```sh
# Unix socket
socat - UNIX-CONNECT:/run/user/1000/atelier/ui.sock
{"jsonrpc":"2.0","id":1,"method":"initialize"}

# TCP: the token line first
(printf '{"token":"%s"}\n' "$(cat "$XDG_RUNTIME_DIR/atelier/serve-8123.token")"; cat) | nc 127.0.0.1 8123
{"jsonrpc":"2.0","id":1,"method":"initialize"}
```

**WebSocket** (RFC 6455, version 13) — for browsers, on the same TCP port.
The first line is an HTTP `GET` with `Upgrade: websocket`; any path will do.
Each JSON-RPC message is one **text** message, each way. The token travels
in the handshake, in one of two places a browser can put it:

- a subprotocol: offer `atelier` and `token.<TOKEN>` (the `Sec-WebSocket-Protocol`
  header). The listener answers with `atelier`, never with the token. Prefer
  this: the token stays out of URLs;
- the query: `ws://127.0.0.1:8123/?token=<TOKEN>`.

```js
const ws = new WebSocket("ws://127.0.0.1:8123/", ["atelier", "token." + token]);
ws.onopen = () =>
  ws.send(JSON.stringify({ jsonrpc: "2.0", id: 1, method: "initialize",
                           params: { client: { name: "my-ui", version: "0.1" } } }));
ws.onmessage = (e) => {
  const m = JSON.parse(e.data);
  if (m.method && m.id !== undefined) { /* a request to answer: approval/request, question/request */ }
  else if (m.method) { /* a notification: event/*, turn/ended */ }
  else { /* the response to the request with this id */ }
};
```

with the listener started as `atelier serve --listen 127.0.0.1:8123
--allow-origin http://localhost:5173` (the page's own origin). How the page
learns the token is the front end's business — its own server reads the
token file, or it starts the listener with `ATELIER_SERVE_TOKEN` set.

The details: no extensions and no compression; fragmented messages are put
back together; a ping is answered with a pong; binary messages are refused
(close code `1003`), as are frames that are not masked (`1002`), text that
is not UTF-8 (`1007`) and messages over 32 MiB (`1009`, the limit on a line
too). A handshake that fails gets an HTTP error, which a page cannot see
beyond the fact of it: `403` (the origin), `401` (the token), `426` (not a
WebSocket upgrade, or not version 13 — this port serves no pages), `400`.

### Connections and sessions

- **A connection is a session**; a second one is another session. The
  session's process starts with the connection's first message.
- **A disconnect ends the session**, as the end of stdin ends a `serve`
  launched directly: a running turn is interrupted, background work is
  stopped, and the process exits (it is killed if it has not after ten
  seconds). Nothing waits for the client to come back; a client that wants
  the conversation again starts the listener with `--continue`.
- **`shutdown` ends the connection**: after its answer the listener closes
  the connection (a WebSocket with close code `1000`). If the session's
  process ends any other way, the client is sent an error with `"id": null`
  and code `-32603` first.
- **`--max-sessions`** connections are served at once. One more is let in
  as far as the token, answered with error `-32021` (`"id": null`) and
  closed (a WebSocket with close code `1013`); it may try again later.
- **The listener runs until it is killed.** Its sessions then end as on a
  disconnect. It handles no signals, so the socket file and the token file
  stay behind; both are harmless — the token opens nothing any more — and
  the next listener on the same socket or port replaces them.

## A session shared with its terminal

Terminal, [background](sessions.md#a-session-in-the-background) and line
REPL sessions accept **remotes** in builds with the terminal interface. (A
background session is the kind `managed` on the wire.) A remote sees what
happens in the session and can send work or answer a pending question or
approval. The owner keeps its local interface, where it has one: a
background session has none, and the remotes are its only front ends. A
REPL still reads one line at a time, reserves following lines for
subsequent prompts unless asked for input, and exits on EOF.
When a remote sends work to a REPL, answer requests for that turn in
Manager or another remote. Piped input stays queued for the next local
prompt and is never handed to a command's terminal.
This is how a terminal is on a background session — plain `atelier` at a
terminal starts one and attaches to it; with `--foreground` or
`ATELIER_FOREGROUND=1` the session stays in the terminal's own process —
and how a second `atelier` in the same directory becomes a remote control
of the first (see [One session, one
owner](sessions.md#one-session-one-owner)). A program can do the same.

It is this protocol, on a socket the owner listens on, with the session
being somebody else's. What follows is where that differs from `serve`;
everything not named here is as above.

### Connecting

The simple way is not to: **`atelier serve --attach`** in the project
directory (or [`session/attach`](#a-session-that-is-in-use) after a
refused `initialize`) is a pipe to the owner, and the client it was
launched by is the remote, on stdin and stdout as ever. A program can also
open the socket itself.

The owner's record names its socket (`socket`). The record is the
[coordinator](coordinator.md#how-it-works)'s to give: `claims {"dir": "<the
project's real path>"}` on the coordinator's socket answers `{"claims":
[{"dir", "owner": {…, "socket"}, "heir"}]}` — empty when nobody owns the
session there (see [How it is recorded](sessions.md#how-it-is-recorded)).
It is a Unix socket, mode `0600`, in a directory only its user can enter:
**whoever can connect is the same user on the same machine, and that is the
only gate** — no token, and no TCP. JSON-RPC lines, as on stdio.

Two methods are answered on any owner's socket, without `initialize`:

| Method | Result |
|--------|--------|
| `owner/status` | `{"pid", "kind", "since", "tty", "version", "busy", "jobs", "agents", "client", "remote", "remotes"}`: who the owner is and what it has going, as [`-32010`'s `owner`](#a-session-that-is-in-use) reports it; `remote` says whether it takes remotes (`false` also while it is letting go: being taken over, or stopped), `remotes` how many are attached |
| `session/yield` | Params `{"by": "who asks"}`. The owner stops, saves and exits within two seconds (`{"grace_ms": 2000}`): the first step of a [take-over](sessions.md#one-session-one-owner). The session is free when the owner's claim on the directory has ended, which is when its process has |

`initialize` makes the connection a remote if `owner/status` reports
`remote: true`. Sessions owned by `serve`, `acp` or `--print` normally answer
with `-32011`. Builds without the terminal interface also answer with
`-32011` for line REPLs.

With [`--manager-requests`](manager.md#programs-and-editors),
`owner/status.request_only` and the `shared.request_only` field from
`initialize` are true. The remote can read status and answer pending
`question/request` and `approval/request` calls. The program keeps the
transcript. Other control methods such as `turn/start`, `command/run`
and `settings/set` return `-32601`. The optional `conversation_id` in
`owner/status` and `session/status` identifies the saved conversation.

A background session that is set to end by itself ([`[session]
idle_exit`](sessions.md#when-it-ends-by-itself)) says so in `owner/status`:
`idle_exit` is the setting in seconds (`null` when it is unset), and
`ends_in` the seconds left before the session ends if nobody attaches and
nothing starts — `null` whenever that time is not running, which is the case
while anything is attached, running or waiting. A session that ended this
way sent no `session/closed`: nobody was attached to hear it.

`owner/status` also lists what the session is waiting on, so that a client
can show a pending request without attaching: `requests` is an array, oldest
first, of `{"id", "kind", "params"}`, with `kind` `"question"` or
`"approval"` and `params` those of the `question/request` or
`approval/request` call a remote would receive. Each string in it is cut at
2000 characters, a tool call's `arguments` that are longer than that as JSON
are the start of that JSON in one string, and `"clipped": true` says that
something was cut. The array is empty when nothing waits. To answer, attach
and reply to the request by its `id`.

```json
{"protocol":1,"atelier":{"version":"0.1.2"},
 "session":{"cwd":"/home/me/project","model":"qwen3-coder","backend":"openai","mode":"auto-edit","tools":["…"]},
 "capabilities":{"steer":true,"interrupt":true,"approvals":true,"questions":true,"images":true,
                 "commands":true,"history":true,"file_changes":true,"command_input":true,
                 "queries":["models/list","…"],"approval_timeout":null,"shared":true,
                 "workers":true,"unsteer":true,"loops":true,"typing":true,"stop":true},
 "shared":{"remote":2,"owner":{"pid":4021,"kind":"terminal","tty":"/dev/pts/3"},
           "busy":true,"turn":7,"remotes":2}}
```

`capabilities.shared` says the session is shared; `shared.remote` is this
remote's number, by which events name it (`remote-2`) and the owner's
transcript shows it; `shared.busy` and `shared.turn` say whether a turn is
running now. `session` is as of the last time the session was idle.

The owner may be another version of atelier than the client: a session
goes on as the version it was started as, whatever is installed since. So
`capabilities` is the owner's word on what it answers — `workers`,
`unsteer`, `loops`, `typing` and `stop` among it (see
[`initialize`](#initialize)) — and a method it does not name is not to be
called. atelier's own remote terminal goes by it: at an owner that does not
answer `workers/list`, `/workers` prints the report instead of opening the
screen; where `turn/unsteer` is not answered, Ctrl-C stops the turn; and
`/stop` says that such a session cannot be stopped from there.

### Catching up

- **What was said before**: [`session/history`](#sessionhistory). On a
  shared session it is answered at any time, also in the middle of a turn —
  from the conversation as it stood when the session was last idle, which
  is everything before the running turn. For [background
  sessions](sessions.md#a-session-in-the-background) using a CLI backend,
  `stored` stays false. Between turns the response can
  include `recent` with a `prompt` excerpt and up to 64 KiB of the latest
  `reply` from that process.
- **The turn in progress** is sent again from its start, right behind the
  `initialize` result: its `turn/started`, then every event it produced so
  far, in order. (The last 2 MiB of them; when more than that was dropped,
  an `event/notice` behind `turn/started` says so.) Live events follow
  without a gap or a repeat. The one thing not kept is
  `event/command_output`: what a running command printed on its terminal
  before the remote attached was for whoever was looking then — it may
  hold the echo of what they typed.
- **What is waiting for an answer** — an `approval/request` or a
  `question/request` nobody has answered yet — is sent to a remote that
  attaches while it waits.
- **What was said with nobody looking**, by a session that has no terminal
  of its own (a [background
  session](sessions.md#a-session-in-the-background)): the lines it produced
  between turns — [`event/idle`](#eventidle) of kind `info` or `notice`: a
  background job that ended, a message from another instance — while no
  remote with `"terminal": true` was attached are kept, the last 100 of
  them, and sent to the first such remote that attaches, each with
  `ago_ms`: how long ago that was. They follow the `initialize` result,
  the turn in progress and what waits for an answer, and come before
  anything the session says from then on: the order is what happened. (A
  remote without a terminal that was attached then was sent them as they
  came, as ever.) A session with a terminal has said it there.

### Turns

| | On a shared session |
|-|---------------------|
| `turn/started` | A notification of its own, sent to every remote when a turn starts, whoever started it: `{"turn": 7, "text": "the prompt", "from": "terminal"}`. `from` is `terminal` (typed at the owner's terminal, or started by the session itself) or `remote-N` |
| `turn/start` | The prompt is served at the owner's terminal as if typed there (and shown there as the remote's). `images` as usual; `max_turns` is not supported and is ignored. Turn ids are the session's: they count every turn since the owner started, not this remote's |
| `turn/steer`, `turn/interrupt` | As usual, on the running turn whoever started it. An optional `turn` number on `turn/steer` rejects delivery to a different turn. A steering message the turn did not take is not returned in `turn/ended`: it becomes the next prompt, a turn `from` the remote that sent it. Either way it is a message for the model, as it is for `serve`, whatever it looks like: text that begins with a slash is not run as a command — `/quit` or `/stop` steered into a turn ends nothing — and does not wait behind the turn as a command typed at the owner's terminal does. A command is [`command/run`](#commandrun)'s to run |
| `turn/ended` | Sent to every remote. No `undelivered` |
| `event/dropped` | What waited for the running turn was dropped, by Ctrl-C at the owner's terminal or a remote's [`turn/unsteer`](#a-terminals-keys-and-screens): `{"count": 2, "by": "terminal"}`, `by` as `from` above. Steered messages the turn had not taken (no `event/delivered` yet) are among it, whoever sent them |
| `command/run` | The command runs **in the owner's process**, which is where the session's settings live: `/model`, `/mode`, `/mcp add`, `/compact`, `/new` change the one session for everybody. With `"start": true`, a line that is a prompt (or a command that stands for one) is sent at once, on the model the command asks for, and the result is `{"handled": true, "kind": "prompt" \| "expanded", "turn": 7}`; without it the line is handed back, as usual. `/config`, and `/quit` or `/stop`, come back as `config` and `quit`: a settings screen is each front end's own, drawn on [`settings/get`](#settingsget) and saved with [`settings/set`](#settingsset) (atelier's remote terminal does exactly that), leaving is `shutdown`, and ending the session is [`session/stop`](#leaving-and-the-owner-leaving) |
| `event/*` between turns | `event/idle`, which also carries the output of commands typed at the owner's terminal |
| `event/input` | A slash command was entered at another front end: `{"text": "/mode plan", "from": "terminal"}`, ahead of its output. (Inside `event/idle`, with `kind: "input"`, when it was typed at the owner's terminal; a prompt is announced by its `turn/started` instead) |
| `session/status` | Also `remotes`: how many are attached |
| `session/updated` | A notification: what the session is has changed — its model, its mode, its tools — at the owner's terminal or from a remote (`/model`, `/mode`, a setting, an MCP server added). The params are `session/status`'s, less `busy`, `turn` and `queued`. They also hold `"conversation"` when the conversation the session holds was replaced, at whichever front end: `"new"` after `/new` (nothing has been said in it), `"switched"` after `/resume`, `/fork` or a confirmed `/rewind`. What a client shows of the conversation is then no longer what the session holds: [`session/history`](#sessionhistory) answers with what it holds now, and atelier's remote terminal reads and shows it again. A turn replaces nothing — the first gives the conversation its `conversation_id`, without this notification — and neither does `/compact` |
| `shutdown` | **Detaches** this remote (`{}`, then the connection is closed). `force` means nothing: leaving ends nothing, and neither the session nor its turn, its jobs or its agents are touched — as when the connection just closes. Ending the session is [`session/stop`](#leaving-and-the-owner-leaving) |

A remote may start a turn while the owner's user is typing: the session
serves lines in the order it gets them, and a prompt that arrives while a
turn runs is refused with `-32001` like any other (steer instead).

### A terminal's keys and screens

What the owner's terminal does with a key or a screen of its own, a remote
can ask for. These are the methods atelier's own remote terminal uses to do
what the owner's does. Each is advertised in `initialize`'s `capabilities`
(the name in the table), and an owner from before a method existed does
not name it: ask only for what is `true` there. The first two are `serve`'s
too.

| Method | Capability | Params | Result |
|--------|------------|--------|--------|
| [`workers/list`, `workers/view`](#workerslist-and-workersview) | `workers` | as for `serve` | As for `serve`: what the [`/workers` screen](worker-review.md) lists, and the report of one entry |
| [`turn/unsteer`](#turnunsteer) | `unsteer` | none | `{"turn": 7, "dropped": 2}`: everything that waited for the running turn is dropped, whoever queued it — the first thing Ctrl-C on an empty line does at the owner's terminal, which notes it (`! dropped 2 queued message(s) (asked at remote 2)`). Every remote is told with `event/dropped` |
| `loops/stop` | `loops` | none | `{"stopped": true}`: every [`/loop`](loops.md) is ended — what Ctrl-C at an empty prompt does between turns. `false` when there was none. The line saying so (`⏰ stopped 1 loop(s)`) is an `event/info` |
| `session/typing` | `typing` | `{"typing": true}` | `{}`. Somebody has a line under way at this remote (`false`: no longer) |
| [`session/stop`](#leaving-and-the-owner-leaving) | `stop` | none | The session ends, for everybody |
| [`session/restart`](#leaving-and-the-owner-leaving) | `restart` | `{"force": false}` | The session ends for everybody, and is started again by the process that hosted it |

- **`workers/list` and `workers/view` read through the session's worker
  tools**, as `/workers` does, and what its rules ask about is put to
  everybody as an [`approval/request`](#approvalrequest) before the answer
  comes.
- **`turn/unsteer` cannot take back what the turn has taken**: a message
  reported by `event/delivered` is part of the conversation. `dropped: 0`
  says nothing was waiting any more; the terminal's key then stops the turn
  ([`turn/interrupt`](#turninterrupt)), and a client that wants the same
  does the same. `-32003` when no turn is running: what a turn left queued
  at its end is being served as prompts by then.
- **`loops/stop` needs the session idle** (`-32001`), like a command:
  during a turn Ctrl-C means the turn.
- **`session/typing` keeps the session from starting anything of its own**
  — a loop's run, a wake-up — while it is `true` for any attached remote,
  as text on the input line of the owner's own terminal does (see [When a
  loop runs](loops.md#when-a-loop-runs)). A turn somebody asks for starts
  as ever. It may be sent as a notification. A remote that detaches takes
  its word back; `-32602` when `typing` is not a boolean.

### Requests are put to everybody

An `approval/request` or a `question/request` goes to **every remote, and
to the owner's own terminal**. Whoever answers first has answered. The
others are sent [`request/cancelled`](#requestcancelled) with reason
`answered`, who it was, and what:

```json
{"jsonrpc":"2.0","method":"request/cancelled",
 "params":{"id":3,"reason":"answered","by":"remote-2","decision":"once"}}
{"jsonrpc":"2.0","method":"request/cancelled",
 "params":{"id":4,"reason":"answered","by":"terminal","answer":{"labels":["SQLite"]}}}
```

- `decision` for an approval (`once`, `always`, `deny`); `answer` for a
  question, in the form an answer is given (`labels`, `text` or
  `declined`).
- An answer that is not one — an error, a `decision` that is none of the
  three, labels the question does not have — is ignored, and the request
  stays up for everybody. (A client that is alone with its session has its
  malformed answer taken as a refusal; here somebody else may still give a
  good one.)
- There is no `--approval-timeout`: a person is at the owner's terminal.
- An interrupt answers it (`deny`, `declined`), which is reported the same
  way, as answered at the terminal.
- The [approval reviewer](permissions.md#the-approval-reviewer)'s verdicts
  arrive as `event/info` lines, as the terminal shows them, rather than as
  `event/approval`.

### A command's terminal

A remote that said `"terminal": true` is sent the
[`event/command_*` and `event/input_wanted`](#typing-to-a-command) events
of the command the owner runs, and its `command/input` reaches that
command, exactly as for `serve`. Any number of front ends may type to it.

- What is typed goes to the command and nowhere else. It is not shown at
  the owner's terminal or sent to another remote; what they see is what the
  command itself prints — its terminal's echo included, where it echoes.
  The model, `session/history` and the saved session get the output
  [without what was typed](#typing-to-a-command), as always.
- `attached` counts per front end: the command's timeout stands still
  while at least one of them holds the keyboard. A remote that disconnects
  gives it back.
- The terminal has one size, the last one anybody set.

### Leaving, and the owner leaving

A remote that disconnects — `shutdown`, a closed socket, a crash — changes
nothing in the session. A remote that means to end it says so:

| Method | Params | Result |
|--------|--------|--------|
| `session/stop` | none | `{"grace_ms": 2000}`: the session ends, for everybody — what quitting does where the session runs in a terminal's own process, and what `/stop` sends from atelier's remote terminal. Advertised as `capabilities.stop`; an owner from before the method answers `-32601`, and its session goes on |

- **It is answered at once, in the middle of a turn too**, and nothing is
  asked first. Then every remote, the one that asked included, is sent
  `session/closed` with the reason `stopped`, and its connection is closed.
- **The session stops what it runs and saves itself as on a quit**: the
  turn, the command it is running, its background jobs, its subagents and
  its servers stop, and the process exits. One that has not let go within
  `grace_ms` — a model that has not answered, a command that will not end
  — ends where it is all the same, with what it started; the saved session
  is then the one of its last finished turn.
- **Only an attached remote can ask.** `-32002` on a connection that has
  not been answered an `initialize` — that one may take the session over
  (`session/yield`), or leave it — and `-32601` for a remote that may only
  answer requests, as for an owner from before the method existed. While
  the session lets go, `owner/status` reports `remote: false`, and an
  `initialize` fails with `-32011` (`the session is stopping`).

A session that runs in the background can be started again where it is —
on the atelier that is on disk now, which may be a newer one than the
session was started as (see [When atelier is updated under
it](sessions.md#when-atelier-is-updated-under-it)):

| Method | Params | Result |
|--------|--------|--------|
| `session/restart` | `{"force": false}` | `{"grace_ms": 2000}`: the session ends as `session/stop` ends one, and the process that hosted it starts a new one in its place, with the backend it was started with, in the conversation it holds and the mode it is in. What `/restart` sends from atelier's remote terminal. Advertised as `capabilities.restart` |

- **Without `force` it is refused while something would be interrupted**:
  `-32001`, with what in `data.running`, each as a few words — `["turn 4",
  "1 background job"]`. A turn, a command, a background job, a subagent, a
  worker, a background task of a Claude or Codex backend and a request
  that waits for its answer count. With `"force": true` the session ends
  all the same, as `session/stop` ends one.
- **Every remote is sent `session/closed` with the reason `restarting`**,
  the one that asked included, and its connection is closed. The new
  process claims the session once the old one is gone: it is found as the
  first was — its owner's record has another `pid` and another socket —
  and takes remotes once `owner/status` reports `remote: true`. atelier's
  remote terminal waits for that and attaches again by itself.
- **`-32601` where nothing can start the session again**: a session that
  runs in a terminal's own process (its `capabilities.restart` is
  `false`), a remote that may only answer requests, an owner from before
  the method. `-32002` on a connection that has not attached.

A session whose program was replaced on disk says so to its terminals: an
[`event/idle`](#eventidle) of kind `notice`, sent once to every remote
that attached with `"terminal": true` and to each that attaches later,
after what it is sent to [catch up](#catching-up). `owner/status` reports
the version the session runs (`version`).

When the session ends for its remotes, they are told and the connection is
closed:

| [`session/closed`](#sessionclosed) | |
|---|---|
| `{"reason": "ended"}` | The owner quit |
| `{"reason": "stopped", "by": "remote-2"}` | A remote ended the session with `session/stop`; `by` is that remote, as events name it. It is saved, and nobody has it: `atelier --continue` carries it on in a new one |
| `{"reason": "restarting", "by": "remote-2"}` | A remote had the session started again with `session/restart`. Another process takes it, in the same directory and conversation: attach to that one |
| `{"reason": "taken_over", "by": "pid 4188 on /dev/pts/5"}` | Another atelier took the session over; attach to that one, if it takes remotes |

An owner that is killed says nothing: the connection just closes.

A remote must keep reading. One that lets what it is sent pile up for five
seconds is taken for gone and disconnected, so that it cannot hold up the
session for everybody else.
