# Atelier Manager

Run `atelier manager` in a terminal to see the sessions connected to your
[coordinator](coordinator.md). You can run it from any directory. It keeps
the selected session in focus as the list refreshes. Sessions with questions
or tool approvals appear first.

To start work, press **n**, enter a project directory and press Enter. A blank
line uses the current directory. Relative paths and `~/` work too. When the
session is ready, press **m**, type your request and press Enter. You can
leave with **q** while it runs. Reopen Manager and press **w** to find the
next session that needs you. To have an agent do this for you, give it the
same controls as [MCP tools](manager-tools.md): `atelier manager mcp`.

| Key | In the dashboard |
|---|---|
| ↑ / ↓ or k / j | Select a session and see its project, backend, permissions, jobs and latest exchange |
| w | Jump to the next question or approval |
| Enter | Open the selected session as a [remote](sessions.md#one-session-one-owner) |
| m | Send a literal prompt, or steer the turn currently in progress |
| n | Start a background session in a project directory |
| h | Browse saved conversations for a directory, then press Enter to resume or f to fork |
| x then y | Close the selected background session if idle |
| r | Refresh now |
| q or Esc | Leave the dashboard and keep the sessions running |

In the prompt or directory field, Enter submits and Esc cancels. Manager
keeps the target of a message fixed while you type. If the turn you were
steering ends, delivery fails. Check the session before resending.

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
its own: every terminal on it is a remote. It is the session plain
`atelier` starts at a terminal
([A session in the background](sessions.md#a-session-in-the-background)),
and the one Manager starts with **n** or **h**. Manager lists both, opens
both and closes both, and `atelier` in the project's directory comes back
to either. Snapshots name the kind `managed`.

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
Sessions do not restart automatically after the host reboots.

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
flags, running job counts and any
available previews. Treat snapshots as private. They can contain prompts,
replies, questions, errors and local paths.

Manager reads the same per-user coordinator directory as your sessions.
If you use `ATELIER_COORDINATOR_DIR`, use the same value in each terminal.
A snapshot with no daemon has `connected: false` and an empty list.
Starting a project starts the coordinator if necessary.
