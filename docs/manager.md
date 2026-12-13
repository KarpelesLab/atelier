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

| Key | In the dashboard |
|---|---|
| ↑ / ↓ or k / j | Select a session and see its project, backend, permissions, jobs and latest exchange |
| w | Jump to the next question or approval |
| Enter | Open the selected session as a [remote](sessions.md#one-session-one-owner) |
| m | Send a literal prompt, or steer the turn currently in progress |
| n | Start a managed session in a project directory |
| x then y | Close the selected managed session if idle |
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

Terminal and managed sessions accept remotes. Entries marked **view only**
include sessions controlled by an editor, a program or a line REPL, as well
as coordinator peers without a remote interface. A disconnected owner can
also be temporarily unavailable. Manager never takes over a project.

## Managed sessions

A managed session runs in its own local process. It uses the project's
normal [backend selection](configuration.md), trust and permissions. It
resumes the saved conversation if one exists. Use `/new` in a remote to
start a fresh conversation. If a process already owns the project, select
that session instead.

Leaving the dashboard keeps the process and its [workers](workers.md)
running. A pending question or approval waits for an answer. To stop a managed
session, detach all remotes and let turns and jobs finish, then press **x**
and confirm with **y**. Manager cannot close another terminal's session.
Sessions do not restart automatically after the host reboots.

Claude and Codex keep their own transcripts. For these backends a managed
session keeps up to 64 KiB of the latest reply in memory for clients
joining after the turn. This excerpt is replaced when the next turn begins.
Detached replies have been tested with a scripted Codex server. The
end-to-end check with signed-in Claude and Codex CLIs is still pending.

## Snapshots

```sh
atelier manager list
atelier manager --json
```

Piping `atelier manager` also gives a text snapshot. JSON contains
`connected` and a `sessions` array. Each row has the process ID, project,
state, whether remote control is available, running job counts and any
available previews. Treat snapshots as private. They can contain prompts,
replies, questions, errors and local paths.

Manager reads the same per-user coordinator directory as your sessions.
If you use `ATELIER_COORDINATOR_DIR`, use the same value in each terminal.
A snapshot with no daemon has `connected: false` and an empty list.
Starting a project starts the coordinator if necessary.
