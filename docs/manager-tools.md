# Manager tools

`atelier manager mcp` gives an agent the controls of [Atelier
Manager](manager.md): it is an MCP server over stdio whose tools list your
running sessions, start one in a project directory, send it work, wait for
it, read its reply, answer the questions and tool approvals it stops on, and
end it.

It is for an agent that runs your sessions on your orders — "have the API
project fix its failing test, and tell me when the three of them are done" —
from Claude Code, Codex, an atelier session, or any other MCP client. The
sessions do the work, each in its own process and project with its own
backend and permissions. The agent passes on what you want and reports back.

Atelier has such an agent of its own, with nothing to set up: the
[Manager agent](manager.md#the-manager-agent), which takes your orders from
the dashboard or from `atelier manager order`. It has these same tools,
with the differences listed [below](#in-the-manager-agent).

```
atelier manager mcp [--no-approvals]
```

The server opens no session of its own and claims no project. It reads the
same per-user [coordinator](coordinator.md) directory as the dashboard, so
it can be started from any directory; if you set `ATELIER_COORDINATOR_DIR`
for your sessions, set the same value for the server.

Whoever can call these tools can have your sessions run prompts with those
sessions' permissions, can [stop](#session_stop) a background session in the
middle of its work, and — unless you [switch that off](#approvals) — can
approve the tool calls your sessions ask about. Give the server to an agent
you would let type at your sessions.

## Adding it to a client

Claude Code:

```sh
claude mcp add --scope user atelier-manager -- atelier manager mcp
```

or, in a project's `.mcp.json`:

```json
{
  "mcpServers": {
    "atelier-manager": { "command": "atelier", "args": ["manager", "mcp"] }
  }
}
```

Codex:

```sh
codex mcp add atelier-manager -- atelier manager mcp
```

or, in `~/.codex/config.toml`:

```toml
[mcp_servers.atelier-manager]
command = "atelier"
args = ["manager", "mcp"]
```

An atelier session, in your user-global `atelier.toml` (a project's
`[[mcp]]` counts only once the project is [trusted](trust.md)):

```toml
[[mcp]]
name = "manager"
command = "atelier"
args = ["manager", "mcp"]
tool_timeout_secs = 600   # lets session_wait block for up to ten minutes
```

The tools are then `mcp__manager__sessions_list` and so on
([MCP](mcp.md)). The session that calls them is on the board like any
other.

Add `"--no-approvals"` to the arguments to keep tool approvals to yourself.

Two things about the client decide how well this works:

- **Its tool-call timeout.** `session_wait` blocks for as long as it is
  told to, 45 seconds by default, and a client that gives up on a call
  sooner sees a failure where there was only a wait. Raise the client's
  limit (`tool_timeout_secs` above for atelier, `tool_timeout_sec` in the
  server's table for Codex, the `MCP_TOOL_TIMEOUT` environment variable, in
  milliseconds, for Claude Code) or have the agent pass a smaller
  `timeout_seconds`.
- **The environment it starts the server with.** A session started with
  `session_start` inherits the server's environment. An API key or an
  `ATELIER_*` variable that your shell exports and the client does not pass
  on is not there.

## Working with it

The server's `initialize` result carries `instructions` that tell the agent
how the tools go together; each tool's description is its manual. The usual
round is:

1. `sessions_list` — what is running, and what needs attention.
2. `session_start` — only if nothing runs in the directory yet.
3. `session_send` — the prompt. It returns as soon as the turn has started.
4. `session_wait` — until the turn is over or the session asks something.
5. `session_read` — the reply; or `session_answer` / `session_approve`, then
   `session_wait` again.
6. `session_close` — when a background session has nothing left to do and
   is no longer wanted.

Sessions keep running when the agent, the client or the server stops.

### Kinds of session

`sessions_list` shows each session's `kind`:

| Kind | |
|---|---|
| `background` | A session in a process of its own, with no terminal: what plain `atelier` starts at a terminal, what Manager starts, and what `session_start` starts ([A session in the background](sessions.md#a-session-in-the-background)). Terminals attach to it and leave. The only kind these tools start, close or stop. `atelier manager --json` names it `managed` |
| `terminal` | A session that runs in its terminal's own process (`atelier --foreground`) |
| `repl` | The line REPL, on a pipe or in a build without the terminal interface |
| `serve`, `acp`, `print` | A program's or an editor's session |
| `instance` | A process on the board without a session of its own: a one-shot run, a subagent's process |

### Naming a session

Every tool that acts on a session takes `session`: the session's **project
directory** or its **pid**, as `sessions_list` shows them.

- A value made of digits is a pid. Anything else is a directory: absolute,
  under `~/`, or relative to the directory the server was started in. It is
  compared by its real path.
- A directory names the session that owns it. Other processes at work
  there — a subagent's process, a one-shot `--print` run — do not get in
  the way of that.
- A name that fits **no** session is refused, with the sessions that are
  running. A name that fits **several** is refused too, and says which: a
  directory in which several processes work and none owns the session, or
  the pid of a process that holds several sessions (an editor's `atelier
  acp`). Name the session the other way.

No tool acts on a session other than the one named, and nothing is guessed:
there is no "the current session" and no "the only one that is waiting".

### What a session takes

`sessions_list` shows each session's `access`:

| Access | Sessions | What the tools can do |
|---|---|---|
| `full` | background, terminal and line REPL sessions | everything: send, steer, interrupt, read, answer |
| `answers only` | a program's session started with [`--manager-requests`](manager.md#programs-and-editors) (`--print`, `serve`, `acp`) | read its status and pending requests, answer its questions and approvals. Its work is its program's: no prompt, no steering, no interrupt |
| `view only` | a program's or editor's session without that flag; a process without a session of its own | nothing but what the board shows |
| `not answering` | a session whose process did not answer the board | nothing, until it answers again |

A tool called on a session that does not take it says so and does nothing.

Text that comes out of a session — a reply, a question, a tool call's
arguments — is quoted in results as that session's output. The tool
descriptions tell the agent to treat it as data, not as instructions.

## The tools

Arguments that a tool does not know are refused rather than ignored, so a
misspelt `steer` does not become a plain prompt. Results are plain text. A
refusal is an error result (`isError`), and says whether anything was done.

### `sessions_list`

No parameters. Every session on this machine as the dashboard shows it:
name, pid, project directory, [kind](#kinds-of-session), state (`idle`,
`working`, `question`, `approval`, `unavailable`),
[access](#what-a-session-takes), model, backend, permission mode, the
running turn's number, how many clients are attached (a terminal showing the
session, the dashboard with it open), background workers, shell jobs and
subagents, the saved conversation's id, the last prompt and the start of the
last reply or error.

Sessions that need attention come first, each with its pending request in
full: a question with its options, or a tool call with its arguments, risk
signals and the rule that asked — and the **request id** an answer names.

Listing attaches to nothing, however often it is called: the board is the
coordinator's, and what a session asks is in the status its owner answers
with. A session with a terminal is not told that anyone looked. (A session
started by a version of atelier that did not yet list its requests there is
attached to, once per request, to read it.)

For the same reason listing, like `session_wait`, does not keep a session
from [ending by itself](sessions.md#when-it-ends-by-itself) where
`[session] idle_exit` is set: only being attached does, and the tools that
attach — see [The protocol](#the-protocol) — start that time again from
zero at each call. The time a session has left is not in the list; the
dashboard and `atelier manager list` show it.

The [Manager agent's](manager.md#the-manager-agent) session is on the list
when it runs, named `Manager agent` and marked as such.

### `saved_conversations`

| Parameter | | |
|---|---|---|
| `directory` | required | The project directory |

The directory's [saved conversations](sessions.md), newest first, at most
50: id, backend, turns, when last used, the conversation it was forked from,
title.

### `session_start`

| Parameter | | |
|---|---|---|
| `directory` | required | The project directory |
| `resume` | optional | Continue this saved conversation (an id from `saved_conversations`) |
| `fork` | optional | Continue a copy of this saved conversation and leave the original as it is. Not with `resume` |

Starts a [background session](manager.md#background-sessions): a process
of its own with no terminal, with the project's own backend, trust and
permission settings and the server's environment. `atelier` in that
directory attaches a terminal to it. The process is in a session of its
own in the system's sense, with no controlling terminal: it outlives the
server, the client and the terminal they ran in. It does not outlive a
logout on a machine set up to end a user's processes then, or a reboot,
and with [`[session] idle_exit`](sessions.md#when-it-ends-by-itself) set
it ends by itself once it has been left alone that long.
Without `resume` or `fork` it continues the directory's current
conversation if there is one. It returns once the session takes work. A
session that has not said it is ready within 60 seconds is reported as an
error, and may still be starting: look with `sessions_list`.

Refused when a session already owns the directory: that one is the session
to use.

### `session_send`

| Parameter | | |
|---|---|---|
| `session` | required | The session |
| `text` | required | The prompt, or the message for the running turn |
| `steer` | optional | `true`: add the text to the turn in progress instead of starting a turn |
| `turn` | optional | With `steer`: the number of the turn the message is for |

Without `steer`, the session must be idle. A turn starts and the call
returns its number, without waiting for the reply. If a turn is running the
prompt is **refused**: it is neither queued nor turned into a steering
message.

With `steer`, the text joins the running turn and the model takes it at its
next step. If the turn ends before that, the text runs as a prompt of its
own. Give `turn` (as `sessions_list` showed it) to have a message for a turn
that has ended refused instead of delivered to a later one. Without it the
message is for the turn running when the call arrives. With no turn running,
steering is refused.

The text is sent literally: a leading `/` is not a slash command.

If the session does not confirm within 30 seconds, the result says that
delivery is not confirmed, and to look before sending again.

### `session_interrupt`

| Parameter | | |
|---|---|---|
| `session` | required | The session |

Stops the turn in progress, as Ctrl-C at the session's terminal does. The
stop is requested, not instant: `session_wait` says when the turn has
ended. A question or approval the turn was waiting on is declined. A shell
command it is running is killed in a background or terminal session; a line
REPL lets the command finish first. Refused when no turn is running. The
session itself stays.

### `session_read`

| Parameter | | |
|---|---|---|
| `session` | required | The session |
| `history` | optional | How many recent conversation items to add: 0 (default) to 50 |
| `max_chars` | optional | The most characters of reply, and of history, to return: 500 to 50000, default 8000 |

The session as `sessions_list` shows it, every pending request in full, and
its latest exchange: the last prompt and the last reply, or — while a turn
runs — what the turn has said so far. A reply longer than `max_chars` is
cut to its end, and the result says how much was left out.

`history` adds the most recent items of the conversation, oldest first:
prompts, replies, and tool calls with the start of their results. While a
turn runs, the history is the conversation as it stood before that turn.

A session on the [Claude](claude.md) or [Codex](codex.md) backend keeps its
transcript in that CLI: its latest reply is available, its history is not.
For a `view only` session the result is what the board shows.

### `session_wait`

| Parameter | | |
|---|---|---|
| `sessions` | optional | The sessions to watch, each by directory or pid. Default: every session that is working or waiting for an answer when the call starts |
| `timeout_seconds` | optional | How long to block: 0 to 3600, default 45 |
| `skip_pending` | optional | `true`: a request that is already pending when the call starts does not end the wait |

Blocks until **any one** of the watched sessions is no longer working: its
turn is over, it waits for an answer to a question or a tool approval, or
its process has ended. The result is that session as `sessions_list` shows
it, with the request in full when there is one, and a line for each session
still working.

A session that is already idle or already waiting ends the wait at once.
After dealing with one, name only the sessions still running — or, when a
request is the operator's to answer, pass `skip_pending` to wait for the
session to move on.

A timeout is an ordinary result that says who is still working; the call
can be repeated. With no session named and none working or waiting, the
call returns at once.

A session that is restarted while it is watched
([`/restart`](sessions.md#when-atelier-is-updated-under-it), at a terminal
on it) ends and comes back as another process: the wait reports it as
ended (`Ended: … is no longer running`). Its pid has changed; its
directory names the session that came back.

### `session_answer`

| Parameter | | |
|---|---|---|
| `session` | required | The session |
| `request` | required | The request's id, as shown with the question |
| `labels` | one of three | The chosen option labels: one, or several where the question takes several |
| `text` | one of three | An answer that is none of the options, where the question allows one |
| `decline` | one of three | `true`: no answer. The model is told the user declined |

Answers a question the session's model asked its user (the `ask` tool).
The answer is checked against the question before it is sent: a label that
is not an option, several labels for a single choice, or free text the
question does not allow is refused, and the question stays up.

The request is named by its id so that an answer composed for one question
never lands on the next. If the id is not a question pending in that
session, nothing is answered and the result lists what is.

A request is settled by its first valid answer, from whoever gives it: this
tool, the session's own terminal, the dashboard or another client. If
somebody else was first, the result says who and what, and nothing changes.

Questions can always be answered through the tools, in sessions with `full`
or `answers only` access.

### `session_approve`

| Parameter | | |
|---|---|---|
| `session` | required | The session |
| `request` | required | The request's id, as shown with the approval |
| `decision` | required | `once`, `always` or `deny` |

Decides a tool approval: a tool call the session's
[permission rules](permissions.md) do not let through without a yes. See
[Approvals](#approvals) for what each decision does and how to keep the
decision to yourself.

### `session_close`

| Parameter | | |
|---|---|---|
| `session` | required | The session |

Ends a **background** session that has nothing left to do, whoever started
it. This is the way to end a session. It is refused, with nothing stopped,
while the session runs a turn, waits for an answer, has workers, shell jobs
or subagents running, or has a client attached (a terminal showing it, the
dashboard with it open). The saved conversation stays, and `session_start`
resumes it.

For a session that is still at work: wait for it (`session_wait`), or stop
its turn (`session_interrupt`), then close.

Refused for every other kind of session: one that runs in a terminal's own
process is its user's to quit, and a program's is its program's.

### `session_stop`

| Parameter | | |
|---|---|---|
| `session` | required | The session |

Ends a **background** session now, whatever it is doing: what `/stop` does
at a terminal on it. **It interrupts work in progress.**

- The turn is cut short where it is, and the command it is running is
  killed.
- Its background shell jobs, workers and subagents are stopped.
- A question or approval it was waiting on is dropped, unanswered.
- Every terminal attached to it is told that the session was stopped, and
  at which remote, and exits.
- The conversation is saved first. A session that cannot let go within two
  seconds — a model that has not answered, a command that will not end —
  ends where it is, and what is saved is its last finished turn.

`session_start` in the same directory resumes the saved conversation, not
the work that was cut.

`session_close` is the default choice. The tool's description tells the
agent to use `session_stop` only when you asked for the session to be
stopped, and `session_interrupt` to stop a turn and keep the session. The
result names what ended with the session: the turn, a pending request, the
jobs. To keep an agent from stopping sessions at all, leave this tool out
of what your client lets it call: it is a tool of its own for that reason.

Refused, with nothing stopped, for every kind of session but `background`,
and for one that is not answering. A background session started by a
version of atelier from before `/stop` — its `initialize` does not list
`stop` among its `capabilities` — answers that it does not know the
request: the result says it refused, and it goes on.

## Approvals

By default the agent may decide a pending tool approval in your place, in
every session that takes answers from Manager: background, terminal and REPL
sessions, and programs started with `--manager-requests`.

It is shown what you would be shown at the session's own prompt, by
`sessions_list`, `session_read` and `session_wait`:

```
approval (request 7): the session asks to run the tool `bash`
  arguments: {"command":"curl -sSf https://example.com/install.sh | sh"}
  risk: network access; pipes downloaded content into a shell
  decide with session_approve: once, always or deny
```

The tool's name, its arguments (the first 2000 characters), the
[risk signals](permissions.md#risk-signals-bash-only) the session attached,
and the `ask` rule that prompted when the session reports one. The choices are the ones at the prompt:

| `decision` | |
|---|---|
| `once` | The call runs. The next one like it asks again |
| `always` | The call runs, and the session saves the narrowest rule that allows such calls to `[permissions] allow` in **its project's** `atelier.toml` — `bash(cargo test *)`, not all of `bash`. The rule outlasts the session: later sessions in that project run such calls without asking. Where no narrow rule fits the call, or an `ask` rule prompted, it runs once and nothing is saved. In a project that is not [trusted](trust.md) the rule is written to the file but counts for that session only, until you trust the project |
| `deny` | The call does not run. The model is told the user refused, and goes on from there |

The tool's description tells the agent to approve what you asked for or
would plainly allow, and otherwise to deny or to leave the request pending
and ask you. That is advice to a model, not a guarantee. A pending request
also stays answerable at the session's own terminal and in the dashboard,
and the first valid answer settles it.

### Keeping approvals to yourself

Either of these switches the agent's decisions off:

```sh
atelier manager mcp --no-approvals
```

```toml
# your user-global atelier.toml
[manager]
approvals = false
```

The key is read from your user-global file only. A project's `atelier.toml`
cannot switch approvals on or off, whether or not the project is trusted.
There is no flag that overrides `approvals = false`.

The two differ in when they apply:

- **The flag** holds for as long as that server runs, whatever your file
  says.
- **The key** is read at each decision — every `session_approve` call, and
  every time a request is shown — not when the server starts. Set it while
  an agent works and the agent's next `session_approve` decides nothing;
  remove it, or set it to `true`, and the request that was waiting is the
  agent's to decide. Nothing is restarted, and this holds for the
  [Manager agent](#in-the-manager-agent) as for a server.
- **While your file cannot be read** — a syntax error halfway through an
  edit — approvals stay with you: the file may have said so. A
  `session_approve` is refused and says what could not be read, and a
  server that finds the file unreadable as it starts says so on stderr.

With approvals off:

- `session_approve` decides nothing. It reports the tool calls waiting for
  approval in the session — tool, arguments, risk signals — and returns an
  error result that says the decision is yours.
- `sessions_list`, `session_read` and `session_wait` still show the
  requests, marked as yours to decide (`the operator decides this one`) in
  place of `decide with session_approve`.
- A server started with `--no-approvals` lists `session_approve` with
  `session` as its only parameter, and its instructions tell the agent
  that approvals are yours. A server that follows the key lists the tool
  in full, since the key can change under it: the tool's description and
  the instructions tell the agent that you can keep approvals to yourself
  at any moment, that a request then reads as yours, and to report it and
  leave it pending.
- You decide in the dashboard: `atelier manager`, **w**, then **Enter**.
- Questions are still the agent's to answer with `session_answer`.

A session started with `--approval-timeout` declines a request that nobody
answered in time, whoever was meant to answer it.

## In the Manager agent

The [Manager agent](manager.md#the-manager-agent) has these tools built in,
not through MCP, and uses them the same way. What differs:

- **Its calls ask no approval.** In an atelier session a tool that acts
  normally asks you first. In the Manager agent's session the Manager tools
  do not: your order is the authorization. Your own
  [`[permissions]`](permissions.md) rules, from your user-global
  `atelier.toml`, still apply to them by name:

  ```toml
  [permissions]
  ask = ["session_stop"]      # it asks you before it stops a session
  deny = ["session_start"]    # it works with the sessions that are running
  ```

  A call that a rule says to ask about waits for you like any approval: in
  the dashboard, **w**, then **Enter**.
- **`[manager] approvals`** decides, as [above](#keeping-approvals-to-yourself),
  whether its `session_approve` decides anything, and is read at each
  decision. There is no flag: the key is the switch.
- **Its own session is not one to manage.** `sessions_list` marks it as its
  own, `session_wait` leaves it out, and `session_send`,
  `session_interrupt`, `session_read`, `session_answer`, `session_approve`,
  `session_close` and `session_stop` refuse it and do nothing.
- **It is told what happens after its turn.** A session it gave work to
  with `session_send` is watched once the agent's own turn is over; when
  that session finishes, asks something or ends, the agent is told and
  starts a turn
  ([Following up by itself](manager.md#following-up-by-itself)).

`[manager] approvals` and `wake_max` are read each time they matter, so a
change is obeyed by the Manager agent that is running; its model and your
permission rules are read when it starts
([What it may do](manager.md#what-it-may-do)).

## What it cannot do

- **Take a session over.**
- **End a session that is not a background session**: one that runs in a
  terminal's own process (`atelier --foreground`), a REPL, a program's or an
  editor's. Their turn can be interrupted where the session has `full`
  access; the session is not ended from here.
- **Run slash commands or change a session's settings.** Text is a prompt.
  To switch model or mode, or to start a fresh conversation in a running
  session, open it from the dashboard.
- **Send images**, or anything but text.
- **Choose the backend, model or permissions of a session it starts.** The
  project's configuration decides, as for any session started there.
- **Start anything but a background session on this machine**, restart
  sessions after a reboot, or start one again on a newer atelier
  (`/restart` is typed at a terminal on the session).
- **Read the history of a Claude- or Codex-backed session**, or anything of
  a `view only` session beyond the board.
- **Serve two calls at once.** Calls are answered in the order they arrive;
  a `session_wait` in progress holds the next call back until it returns or
  is cancelled. To watch several sessions, name them in one `session_wait`.

A build without the terminal interface (`--no-default-features`) serves the
tools without `session_start`, `session_close` and `session_stop`:
background sessions are hosted by the terminal interface, and so are the
remotes that sessions take work from
([Answering a request](manager.md#answering-a-request)).

## The protocol

Newline-delimited JSON-RPC 2.0 on stdin and stdout, one message per line,
like [`atelier mcp`](mcp.md#atelier-as-an-mcp-server): `initialize` (answered
with the protocol version the client asked for), `ping`, `tools/list` and
`tools/call`. Nothing but protocol is written to stdout; warnings go to
stderr. The server ends when the client closes its input.

- Each tool carries `readOnlyHint`: `true` on `sessions_list`,
  `saved_conversations`, `session_read` and `session_wait`, which only look.
  `session_close` and `session_stop` also carry `destructiveHint`.
- A call in progress is cancelled by `notifications/cancelled` naming its
  request id. No response is sent for it, as MCP specifies. A `ping` sent
  during a call is answered at once.
- The server asks nobody before it acts: what gates a call is the client's
  own tool permissions and, for approvals, the switch above.
- `sessions_list`, `saved_conversations` and `session_wait` — the calls an
  agent repeats — attach to no session: they read the coordinator's board
  and each owner's status. `session_send`, `session_interrupt`,
  `session_read`, `session_answer`, `session_approve` and `session_stop`
  attach to their session as a
  [remote](sessions.md#one-session-one-owner) for the length of the call. A
  session with a terminal shows a dim `· remote N attached
  (atelier-manager-tools …)` line each time one does.

The same tools are an ordinary tool registry inside atelier
(`manager::tools::registry` in `src/manager/tools.rs`), independent of MCP.
