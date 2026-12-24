# Atelier Manager

Run `atelier manager` in a terminal to see the sessions connected to your
[coordinator](coordinator.md). You can run it from any directory. It keeps
the selected session in focus as the list refreshes. Sessions with questions
or tool approvals appear first.

To start work, press **n**, enter a project directory and press Enter. A blank
line uses the current directory. Relative paths and `~/` work too. When the
session is ready, press **m**, type your request and press Enter. You can
leave with **q** while it runs. Reopen Manager and press **w** to find the
next session that needs you.

To have an agent do this for you, press **o** and give the
[Manager agent](#the-manager-agent) an order: it directs the sessions and
reports. Another agent — Claude Code, Codex, a session of your own — gets
the same controls as [MCP tools](manager-tools.md) with `atelier manager
mcp`.

| Key | In the dashboard |
|---|---|
| ↑ / ↓ or k / j | Select a session and see its project, backend, permissions, jobs and latest exchange. The Manager agent's row is above the first session |
| w | Jump to the next question or approval |
| Enter | Open the selected session as a [remote](sessions.md#one-session-one-owner) |
| m | Send a literal prompt, or steer the turn currently in progress |
| o | Give the [Manager agent](#the-manager-agent) an order, starting it if it is not running. ↑ and ↓ on its line bring back [the orders given before](#the-order-lines-history) |
| n | Start a background session in a project directory |
| h | Browse saved conversations for a directory, then press Enter to resume or f to fork |
| x then y | Close the selected background session if idle |
| r | Refresh now |
| q or Esc | Leave the dashboard and keep the sessions running |

In the prompt or directory field, Enter submits and Esc cancels; the field
is edited with the [keys of a session's prompt](keys.md#the-managers-prompt-line)
and takes a paste as text. Manager
keeps the target of a message fixed while you type. If the turn you were
steering ends, delivery fails. Check the session before resending.

A background session that is [set to end by itself](sessions.md#when-it-ends-by-itself)
(`[session] idle_exit`) is shown with the time it has left, while that
time is running: the top line names the soonest (`next idle exit in 7h
12m`), and the selected session has a line of its own —

```text
 Ends in   7h 12m if nobody attaches and nothing starts ([session] idle_exit)
```

— as `atelier manager list` prints it. The dashboard does not attach to a
session to show it, so looking does not start the time again; opening the
session with Enter does. A session that is working, has a terminal on it or
waits for an answer is not counting, and shows no time.

## The Manager agent

The Manager agent is an agent that runs your sessions on your orders. Tell
it what you want — "have the API project fix its failing test, and tell me
what the other two are waiting on" — and it carries that out with the
[Manager tools](manager-tools.md): it lists the sessions, starts one where
none runs, sends each its work, waits, reads what was answered, answers the
questions and tool approvals they stop on, and reports to you. It does none
of the work itself. It has no tool that reads or changes a file or runs a
command.

There are three ways to give it an order, and each starts it if it is not
running:

- In the dashboard, press **o**, type the order and press Enter. The
  dashboard says `Order given to the Manager agent` and goes on showing the
  sessions while it works. If you leave with **q** before it says so, it
  gives the order first and then closes.
- From a shell, [`atelier manager order`](#atelier-manager-order).
  [`atelier manager agent`](#atelier-manager-agent) says what it is doing
  and what it last said, and closes it.
- In its own conversation: select its row and press Enter. What you type
  there is an order like the others, and you see everything it does.

An order given while it is in the middle of a turn is added to that turn,
as steering a session is: it reads the order at its next step.

### The order line's history

On the dashboard's order line, **↑** and **↓** (or Ctrl-P and Ctrl-N) go
through the orders given from a dashboard, newest first, as they go through
what you entered at [a session's prompt](keys.md#history). An order that
was brought back can be edited before it is sent, and ↓ past the newest
returns to what you were typing. Esc leaves the line and keeps nothing of
it.

The history is the Manager agent's, not a project's. It is the same
whichever directory a dashboard was started in, every dashboard reads and
appends it, and it is apart from what you type in the Manager agent's own
conversation, which has [a history of its own](keys.md#where-it-is-kept).
It is kept as a project's is, in a state directory named after `orders` in
the [Manager agent's directory](#what-it-is):

```
~/.local/state/atelier/projects/-home-me-.local-state-atelier-manager-orders/input-history.jsonl
```

for a user whose home is `/home/me`; `$XDG_STATE_HOME` and
`ATELIER_STATE_DIR` move it with the rest. The file has the format and the
limits of [a project's](keys.md#where-it-is-kept): the last 1000 entries,
one line of JSON each, and removing the file clears it. A line that starts
with a space is not kept, nor the same order twice in a row.

Orders given with `atelier manager order` or typed in the Manager agent's
conversation are not in it. The dashboard's other lines — a message for one
session (**m**), a directory (**n**, **h**) — have no history.

### Its row on the dashboard

The row above the sessions is the Manager agent's, whether or not it is
running: its state, its model, and the start of what it last said — or of
what it asks you. Select it with ↑ from the first session.

- **Enter** opens its conversation, like any session's. **Ctrl-D** on an
  empty prompt returns to Manager.
- **m** on its row is **o**.
- What it asks you — a question of its own, or a tool call that one of
  [your rules](#what-it-may-do) says to ask about — is counted among the
  sessions that wait, and **w** finds it. Press Enter and answer. While it
  waits for your answer it takes no order.
- **x** then **y** closes it when it is idle, like any background session.
  The next order starts it again, with the conversation it had. From a
  shell that is [`atelier manager agent stop`](#atelier-manager-agent).

### `atelier manager order`

```sh
atelier manager order "have ~/src/api fix the failing test, then report"
atelier manager order --no-wait -- run the linters in all three projects
git log --oneline -5 | atelier manager order
```

The order is the arguments, joined with spaces, or standard input when
there are none. The command gives the order to the Manager agent, starting
it if it is not running, waits for the turn to end and prints the agent's
reply — its last message of the turn — on standard output. Everything else
it says goes to standard error. It can be run from any directory.

| Option | |
|---|---|
| `--no-wait` | Return as soon as the order is given. The agent works on in the background, and the dashboard shows it |
| `--` | What follows is the order, even if it starts with a dash |

| Exit status | |
|---|---|
| 0 | The turn completed. With `--no-wait`: the order was given |
| 1 | The order was not given, the turn failed or was interrupted, or the agent stopped to ask you something |
| 2 | A usage error: no order, or an option the command does not know |

When the agent stops to ask you something, the command does not wait for
your answer: it prints what is asked on standard error and exits 1. The
turn waits. Answer in the dashboard — Enter on the Manager agent's row — and
the turn goes on. Until then another order is refused, and the command says
what is waiting.

An order given during a turn is added to it, and the command waits for the
end of the turn that takes it up.

### `atelier manager agent`

```sh
atelier manager agent               # what it is doing, and what it last said
atelier manager agent stop          # close it, if it is idle
atelier manager agent stop --force  # end it now, whatever it is doing
```

**`atelier manager agent`** (or `atelier manager agent status`) says what
the Manager agent is doing, on standard error, and prints what it last said
on standard output: the reply of its last turn when it is idle, or what the
turn in progress has said so far. It gives no order and starts nothing: when
the Manager agent is not running, it says so. The exit status is the state,
for a script:

```text
$ atelier manager agent
atelier: the Manager agent is idle (pid 4127, model qwen3-coder:30b, backend openai)
The API project's test passes again; the other two are waiting on nothing.
```

| Exit status | |
|---|---|
| 0 | It is idle. Its last reply is on standard output, when it has one; standard error says so when it has said nothing yet, and says how its last turn failed when it did |
| 3 | It is not running |
| 4 | A turn is in progress. Standard error has its number and the start of the order; standard output has what the turn has said so far |
| 5 | It waits for your answer: a question of its own, or a tool call one of [your rules](#what-it-may-do) says to ask about. Standard error has what it asks. Answer in the dashboard — Enter on its row |
| 1 | It could not be asked: it is starting or ending, or its session did not answer |
| 2 | A usage error |

To read the whole reply the command attaches to the Manager agent's
session for a moment, as a terminal that only looks does. With
[`[session] idle_exit`](sessions.md#when-it-ends-by-itself) set, that
starts its time again from zero.

**`atelier manager agent stop`** closes the Manager agent if it is idle,
as **x** on its row does: no turn in progress, nothing asked of you, no
terminal on its conversation. Otherwise it is left exactly as it is, and
the command says why: the turn that is in progress, what it waits for you
to answer, or the client that is attached to it. **`--force`** ends it now,
whatever it is doing, as `/stop` in its conversation does: its turn is cut
short, what it asked you is dropped unanswered, and every terminal on its
conversation is told. A session that cannot let go within two seconds ends
where it is.

What passes by itself is waited for, and the command says on standard error
what it is waiting for:

- **A client that is attached to the idle agent** has five seconds to
  leave. The `atelier manager order` or `atelier manager agent` that ended
  a moment ago can still be one: the agent counts a client until it has
  seen it go, which on a machine with much to do is a moment after the
  command returned. A stop that follows such a command at once is not
  refused on its account. A terminal that stays on the agent's conversation
  keeps it: after the five seconds the command says that a client is still
  attached, and leaves the agent as it is.
- **An agent that does not answer** — its process is held up, or it is
  starting — is asked again for up to thirty seconds. A request it did not
  answer in time it may have taken all the same: it then closes when it
  gets to it, and the command says it was closed.
- **An agent that agreed to close** has thirty seconds for its process to
  end.

Either way its conversation is saved, the sessions it directs go on, and
the next order starts it again with the conversation it had — not with the
turn that was cut. What it was waiting to hear of those sessions is not
kept: it is told of a session it sends work to after that.

| Exit status | |
|---|---|
| 0 | The Manager agent is not running any more: it was closed or stopped and its process has ended, or it was not running |
| 1 | It is still running, or is not known to have ended: it was not idle and `--force` was not given, a client stayed attached to it, it refused, it did not answer for thirty seconds, or its process was still there thirty seconds after it should have ended |
| 2 | A usage error |

### What it is

A [background session](#background-sessions) of your own, on the same
machinery as any project's: a process that keeps running when the dashboard
is closed, a conversation that is saved and resumed, terminals that attach
and leave. It runs until you close it — **x** on its row,
[`atelier manager agent stop`](#atelier-manager-agent), or `/stop` in its
conversation — and what ends any background session
[ends it too](#background-sessions): a logout on a machine set up to end
your processes then, a reboot, and, if you set
[`[session] idle_exit`](sessions.md#when-it-ends-by-itself), being left
alone that long. It is not left alone while a session it sent work to is
still at it, or while it has news of one that it has not acted on. Nothing
starts it again but an order: the next one does, with the conversation it
had.

[`/restart`](sessions.md#when-atelier-is-updated-under-it) in its
conversation starts it again on the atelier that is installed now, in the
same conversation, and what comes back is the Manager agent: on its row,
with its tools, and the one the next order goes to. What it was waiting to
hear of the sessions it sent work to is not carried over.

Its directory is atelier's, not a project: `manager` in atelier's
[state directory](sessions.md#where-atelier-keeps-a-projects-state)
(`~/.local/state/atelier/manager`, or under `$XDG_STATE_HOME` or
`ATELIER_STATE_DIR` when set). A directory has one session, so there is one
Manager agent per user, whichever dashboard or shell gave the order. Orders
given at the same moment reach the same one.

It runs on your normal [backend and model](configuration.md), from your
user-global `atelier.toml` and the environment of the command that started
it — which the sessions it starts inherit.
[`[manager] model`](configuration.md#manager) gives it a model of its own.
No project's file is read. Your MCP servers are not connected, it
starts no subagents, and it takes no messages from other sessions' agents:
the only orders it follows are yours. Your instruction files and
[memory](memory.md) notes are in its context as in any session.

Its tools are the eleven [Manager tools](manager-tools.md), and `ask`,
`todo` and `memory`. With a CLI backend (Claude Code, Codex) the CLI is
given them through atelier's relay, as a session's tools are, and is
launched to speak from the agent's role and without tools of its own:
[Claude Code](claude.md#a-session-with-a-role) with none of its built-in
tools, [Codex](codex.md#a-session-with-a-role) with its native tools
switched off, in a read-only sandbox that grants no escalation. A tool of
the CLI's own that asks leave to run all the same is refused.

Its own session is on the list it sees, marked as its own, and is not one
it can send to, interrupt, close or stop.

### What it may do

Giving it an order is the authorization: its calls to the Manager tools
run without an approval prompt, in a session whose permission mode is
`auto-edit` whatever your default is. Three things are still yours to set,
all in your user-global `atelier.toml`:

- **Tool approvals.** By default it decides the tool approvals your
  sessions ask for, as the order calls for. With
  [`[manager] approvals = false`](manager-tools.md#keeping-approvals-to-yourself)
  each request is shown to it as yours, its `session_approve` decides
  nothing, and the requests wait for you.
- **[Permission rules](permissions.md).** Your `[permissions]` rules apply
  to the Manager tools by name. `ask = ["session_stop"]` has it ask you
  before it stops a session; `deny = ["session_start"]` keeps it to the
  sessions that are running.
- **How often it acts unasked.** See below.

`[manager] approvals` and `[manager] wake_max` are obeyed at once, by the
Manager agent that is running: the first is read every time it is about to
decide a tool approval or is shown one, the second every time there is news
of a session. Take approvals back in the middle of an order and its next
`session_approve` decides nothing; hand them over and the request that was
waiting is its to decide. While your file cannot be read — a syntax error
halfway through an edit — approvals stay with you and news starts no turn,
and the refusal and its conversation say what could not be read.

[`[manager] model`](configuration.md#manager) and your permission rules are
read when the Manager agent starts. To apply a change to those, close it
([`atelier manager agent stop`](#atelier-manager-agent), or **x** on its
row) and give an order.

A session's own permissions are unchanged by any of this: the work a
session does is judged by that session's mode and rules, and what it asks
about is asked — of the Manager agent, or of you.

### Following up by itself

The Manager agent's turn usually ends before the work it handed out does.
When a session it sent work to then finishes its turn, stops on a question
or a tool approval, or ends, the Manager agent is told, and starts a turn
nobody typed: it reads the answer, answers what it can, passes on what you
already asked for, and reports. Its conversation shows the turn with a
prompt that begins `[Atelier Manager]`.

It is told of each such event once, and only of sessions it sent work to
since they last finished: what it already saw while waiting is not news.
[`[manager] wake_max`](configuration.md#manager) bounds how many turns it
starts this way in a row, 20 by default; an order, or anything typed in its
conversation, starts the count again. `wake_max = 0` has it act on orders
only.

Its conversation says where the count stands. Each turn it starts this way
is announced with its place in the count, and the last one says that it is
the last:

```text
⏰ [Atelier Manager] Nobody typed this. You were idle, and this is news of a session you sent work to: (3 of 3 without you: what comes next waits for your word)
```

News that comes after that starts no turn, and the conversation says so
once, when it comes:

```text
⏰ news is waiting and starts no turn: 3 turns were started without you, which is as many as may be ([manager] wake_max = 3). It is told after your next word
```

It is kept, and the Manager agent is told it after your next order. The
key is read each time there is news, and once a second while news waits:
raising it has what waits told within a second, and lowering it holds back
the next. These lines are said to the terminals that are on its
conversation at that moment.

### Checking it on your own CLI

The tests drive the Manager agent with scripted models. One check runs it
for real, on Claude Code or Codex as you are signed in to it. The Manager
agent, on that CLI, is given one order: start a session in a scratch
project, send it a one-line prompt, wait, approve the one tool call the
session asks about, read its reply, close it, and report. The session it
starts runs on the same CLI. From a checkout of atelier:

```sh
ATELIER_LIVE_MANAGER=claude cargo test --test manager_agent live_order_on_a_signed_in_cli -- --ignored --nocapture
ATELIER_LIVE_MANAGER=codex cargo test --test manager_agent live_order_on_a_signed_in_cli -- --ignored --nocapture
```

**It spends model quota**: one order of about eight tool calls for the
agent and one short turn for the session, some ten small requests in all.
With Claude Code both run on `haiku`; with Codex, on Codex's default model.
`ATELIER_LIVE_MANAGER_MODEL=<model>` names another for both. Without
`ATELIER_LIVE_MANAGER` the test says that it is skipped, and does nothing;
it is never part of an ordinary `cargo test`.

`--nocapture` shows what the check prints as it goes: the order as given,
the tool the session asks leave for, how long the order took, the agent's
state and its report, and what the run spent — requests, prompt, cached
and completion tokens, in total and per model, with the cost where the CLI
reports one. The figures are from atelier's
[usage log](configuration.md#usage-and-cost-price-atelier-stats-usage) of
the run.

The check passes when the session stopped on a tool approval, the file its
command writes is there — in a session that asks, it is written only once
somebody said yes — the session is closed, and the Manager agent is idle
with a report. How the models worded anything is not checked. It gives the
order up to ten minutes.

It keeps atelier's state, settings and coordinator in a temporary directory
of its own and removes it: your `atelier.toml` is not read, and your
sessions and your own Manager agent are not touched. The CLI is yours — it
is found on your `PATH` and finds your sign-in from your home directory —
and keeps its own transcript of the check, as of any conversation.

## Answering a request

Press Enter on a waiting session to read the full question or tool request.
Answer as you would at the owner's terminal. Other clients can see the same
request, and the first answer settles it. Opening the dashboard alone never
answers a request or attaches a client. In a remote, use slash commands or
type a follow-up as usual. **Ctrl-D** on an empty prompt returns to Manager.

Terminal, background and line REPL sessions accept remotes in terminal
builds. With a piped REPL, requests for work sent from Manager are
answered remotely. Local input stays queued for the owner. Closing
the input pipe ends the REPL. A disconnected owner can be temporarily
unavailable. Manager never takes over a project.

## Programs and editors

By default, a program or editor handles its own requests and Manager
shows the session as **view only**. To answer questions and approvals
in Manager, start the program with `--manager-requests`.

```sh
atelier --print --manager-requests --approval-timeout 120 "Investigate the failing test"
atelier serve --manager-requests
atelier acp --manager-requests
```

In this mode the program still provides prompts and receives results.
Manager receives requests for human decisions. Use **w** then **Enter**
to answer. An attached client can only inspect status and answer requests.
It receives no program transcript. It cannot send work, steer, interrupt
or change settings. The first valid
answer settles the request. A disconnect from Manager leaves the request
pending. Use `--approval-timeout SECONDS` to bound the wait. Without a
timeout a request can wait indefinitely. A timeout declines the request.
This option needs a Unix coordinator and applies to stdio sessions.
A print run using the option claims the project while it runs.

## Background sessions

A background session runs in its own local process, with no terminal of
its own: every terminal on it is a remote. The process is in a session of
its own in the system's sense, with no controlling terminal, so the
terminal or the dashboard that started it can close or hang up without
ending it. It is the session plain
`atelier` starts at a terminal
([A session in the background](sessions.md#a-session-in-the-background)),
and the one Manager starts with **n** or **h**. Manager lists both, opens
both and closes both, and `atelier` in the project's directory comes back
to either. Its kind is shown as `background`; JSON snapshots name it
`managed`.

One that Manager starts uses the project's
normal [backend selection](configuration.md), trust and permissions, and
Manager's environment. It
resumes the current conversation if one exists. What it has to say as it
starts — project settings waiting to be trusted, what `session_start`
hooks report, the conversation it resumed — is shown to the first terminal
that opens it. It cannot ask anything while it starts: a
[local model](local.md) that needs a download is started from a terminal,
or with `ATELIER_LOCAL_ACCEPT=1`. For a particular saved
conversation use **h**, enter its directory, select a row with the arrow
keys, then press **Enter** or **f**. In an open session use
[`/resume`, `/fork` or `/rewind`](sessions.md). Use `/new` in a remote to
start a fresh conversation. If a process already owns the project, select
that session instead.

Leaving the dashboard keeps the process and its [workers](workers.md)
running. A pending question or approval waits for an answer. To stop a
background session from Manager, detach all remotes and let turns and jobs
finish, then press **x** and confirm with **y**: a session that is busy, or
has a terminal on it, is left alone (`Cannot close · session is busy or has
attached clients`). From a terminal on the session, `/stop` ends it at
once, whatever it is doing. Manager cannot close a session that runs in a
terminal's own process (`atelier --foreground`), or a program's.

Three things end a background session without you asking, or keep it from
coming back:

- **A logout**, on a machine set up to end a user's processes then: it
  ends the session as it ends everything else of yours.
  [Troubleshooting](troubleshooting.md#it-ended-when-i-logged-out) has how
  to tell, and how to start a session that is spared.
- **[`[session] idle_exit`](sessions.md#when-it-ends-by-itself)**, if you
  set it: the session ends by itself once nobody has been attached to it
  and nothing has run in it for that long. The dashboard shows the time
  left, and looking at the dashboard does not count as attaching.
- **A reboot.** Sessions do not restart automatically after the host
  reboots.

[`/restart`](sessions.md#when-atelier-is-updated-under-it), typed at a
terminal on the session — the one Enter opens from the dashboard is one —
starts it again on the atelier that is installed now, in the same
conversation. The terminal comes back to it by itself, and the dashboard
lists it under its new process ID.

Claude and Codex keep their own transcripts. For these backends a
background session keeps up to 64 KiB of the latest reply in memory for clients
joining after the turn. This excerpt is replaced when the next turn begins.
Detached replies, dashboard reopening and remote transcripts have been
verified with signed-in Codex and Claude Code. To repeat with local mock
model servers, run `cargo test --test own manager_installed_clis_detached_replies -- --ignored`.
The live check spends model quota. Run it with
`ATELIER_LIVE_MANAGER=codex cargo test --test own manager_live_cli_detached_reply -- --ignored`
or set `ATELIER_LIVE_MANAGER=claude`.

## Snapshots

```sh
atelier manager list
atelier manager --json
```

Piping `atelier manager` also gives a text snapshot. JSON contains
`connected` and a `sessions` array. Each row has the process ID, project,
state, saved `conversation_id` when available, `remote` and `request_only`
flags, running job counts, `ends_in` — the seconds before a background
session that is [set to](sessions.md#when-it-ends-by-itself) ends by
itself, while that time is running — and any
available previews. A row that waits on a question or a tool approval has
it in full as `request` (`id`, `kind` and `params`, each text cut at 2000
characters); the text snapshot shows its options, or the tool's arguments
and risk signals. The Manager agent's row has `"agent": true`. Treat
snapshots as private. They can contain prompts, replies, questions, tool
arguments, errors and local paths.

Manager reads the same per-user coordinator directory as your sessions.
If you use `ATELIER_COORDINATOR_DIR`, use the same value in each terminal.
A snapshot with no daemon has `connected: false` and an empty list.
Starting a project starts the coordinator if necessary.
