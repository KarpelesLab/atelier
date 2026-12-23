# Reviewing Azusa workers

In a Git project using [delegate mode](workers.md), enter `/workers` between
turns. The terminal shows the current branch, the number of local changes,
the session’s jobs and the saved Git results. A **job** is one run, including
an offline test. A **Git result** is a commit returned by a coding worker or
a rebase. Its ref remains available across sessions.

## Terminal controls

| Key | Action |
| --- | --- |
| ↑ / ↓ or k / j | Select a job or a Git result |
| Enter | Open progress and test output for a job, or commits and a diff for a Git result |
| ↑ / ↓, Ctrl-U / Ctrl-D, Home / End | Scroll a report by line or page, or jump to the start or end |
| ← / → | Scroll horizontally across a long line |
| r | Refresh the list or the open report |
| Esc | Return to the list, or close the list |
| q or Ctrl-C | Close the screen |
| x | Prepare a cancellation for the selected job |
| t / b / m | Prepare a test, rebase or merge for the selected Git result |

The action keys put a command in the input line. Review it before you
press Enter. For a test, append the shell command to run. Refreshing is
manual because a read can trigger your approval rules and hooks.

The session goes on behind the screen, and its header says when a turn
runs there or an answer is waited for (another terminal
[attached to the session](sessions.md#remote-control) may have started
the turn). A list or a report asked for while a turn runs is read when the
turn has ended.

## Line commands

Use these in the TUI, line REPL or an attached session. `/workers list`
prints the dashboard with full IDs. The job ID starts with `job-`. The
Git result ID is a separate 32-digit hexadecimal value.

```text
/workers list
/workers job <job-id>
/workers cancel <job-id>
/workers review <id>
/workers log <id>
/workers diff <id>
/workers test <id> cargo test --locked
/workers test HEAD make test
/workers rebase <id>
/workers rebase <id> <other-worker-id>
/workers merge <id>
```

Tests start in the background. Open the returned job ID to see progress
and the final output. If your branch advanced, rebase the result in an
offline guest. Pass a second ID to replay the first worker’s commits onto
the second worker’s result. Review and test the new ID before merging.

## Confirming a merge

`/workers merge` shows the commits and diff and asks for a one-time
decision, even when an allow rule covers `vm_git`. Choose **Merge** to
fast-forward your checkout. Choosing **Cancel** or dismissing the question
leaves it unchanged. A dirty checkout, a different branch, a moved HEAD
or a changed result prevents the merge. Review the new state and retry.

The commands use the session’s worker tools. Deny rules and hooks still
apply. If a hook rewrites the requested action or arguments, Atelier stops
the command. The review screen never runs a host shell or pushes to a remote.

## From a program

A client of [`atelier serve`](protocol.md), and any front end attached to
a session, reads what the screen shows with
[`workers/list` and `workers/view`](protocol.md#workerslist-and-workersview),
and sends the `/workers …` commands above with `command/run`.
