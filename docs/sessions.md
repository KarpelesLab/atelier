# Saved conversations, checkpoints and compaction

## Choosing a conversation

Each project can hold multiple saved conversations. List them in the
project directory, then substitute one of the printed IDs for `ID`.

```sh
atelier sessions
atelier sessions --json
atelier --resume ID
atelier --fork ID -p "Try the other approach"
atelier serve --resume ID
```

`--continue` opens the current conversation for the selected backend.
`--resume ID` opens a particular conversation and selects its backend.
`--fork ID` creates a separate conversation from the same point. Both
commands make the selected conversation current. A fork shares the
working directory and project memory with its source. Use
[Azusa workers](workers.md) for isolated code changes.

From any terminal on the session, `/sessions` and `/resume` list the
IDs, backend, turn count and title. An asterisk marks the current entry.
Use `/rename Parser cleanup`, `/resume ID`, `/fork ID` or just `/fork`
to branch the current conversation. To change backends, open the saved
ID from the command line. Switching clears the active goal, loops,
staged images and file read tracking. Finish background agents first.
In [Manager](manager.md), press **h** to open a saved conversation.

When the conversation the session holds is replaced — by `/resume`,
`/fork`, a confirmed `/rewind`, or `/new` — every terminal on the session
shows what it holds now, as a terminal that attaches is shown it:

```text
› /resume 6f2c41d09e7a5b13
resumed session (14 message(s)) · 6f2c41d09e7a5b13
── the conversation the session holds now ──
› now fix the off-by-one
⚙ edit {"path":"src/parser.rs","old_string":"depth > 8","new_string":"depth >= 8"}
✓ replaced 1 occurrence(s) in src/parser.rs
Fixed the off-by-one in `parser::nested`.
── now ──
```

The last 200 items are shown, and the first line says so when there are
more (`(the last 200 of 512 items)`). After `/new` the line is `── a new
conversation ──`; a conversation in which nothing has been said yet (a
rewind to before the first prompt) and one whose transcript a CLI backend
keeps for itself (`claude`, `codex`) are each said in one line instead.
What stands above the line on the terminal is what the session held
before.

## Restoring a checkpoint

Run `/rewind` or `/undo` to list prompts. The number selects the state
**before** that prompt. Preview with `/rewind 3 both`. After checking
the paths, use `/rewind 3 both --confirm` to restore on a new branch.
The original conversation stays in `/sessions`.

| Choice | What gets restored |
|---|---|
| `chat` | Conversation context only |
| `files` | Tracked file contents only, keeping the conversation |
| `both` (default) | Conversation context and tracked file contents |

Atelier records changes reported by its file tools, including calls through
the CLI relay. It also compares project files before and after approved
shell commands, Node and MCP calls, and worker merges. An editable Codex
or Claude Code session gets one comparison around the whole prompt so
native tools are covered too. A manual `/workers merge` gets a separate
checkpoint. Changes made later by background jobs can fall outside the
comparison.

The preview marks paths found by comparison as **observed**. Another
editor can change files during the same operation. Review these paths
before confirming. Use `/rewind 3 files --tools-only` to leave every
observed path alone, including paths also changed by a file tool. Append
`--confirm` to apply the selection. Set `ATELIER_FILE_CHECKPOINTS=tools`
before launch to turn off comparisons entirely.

Only UTF-8 text up to 1 MiB per side can be restored. A comparison scans
up to 16,384 entries and 32 MiB per side, and records up to 64 MiB of
observed changes per prompt. A partial scan is marked in `/rewind`. The
comparison skips hidden and ignored files, nested Git repositories,
Atelier state and configuration, `node_modules`, `target`, symlinks, hard
links, common key and credential filenames, and paths whose read rules
require approval or deny access. It skips plan mode and directories at
or above your home. Only changes are saved. Keep private files ignored
or use read-deny rules.

File restore checks every affected file against the recorded content
before writing. It refuses later edits, symlinks, Git metadata, denied
paths and writes in `plan` or `delegate` mode. It recreates missing parent
directories as needed. Permissions of deleted files, empty directories
and other metadata are outside the checkpoint. After a worker merge,
file restore changes the working tree only. The merged commit, Git index
and VM state stay unchanged.

Codex and Claude keep their own conversations. A fork or chat rewind
uses the provider's fork operation at the next prompt. Leave the original
provider transcript in place. A rewind into a CLI transcript requires the
provider's corresponding turn or message ID. Earlier versions may lack
that information.

## On-disk format

The `conversations/` directory holds a manifest for each saved ID,
the current ID per backend and a shared store of messages and tracked
file contents keyed by SHA-256. It also holds prompt excerpts and CLI
session and turn identifiers. Treat this directory as private. It can
contain earlier versions of deleted data. Saved conversations and
checkpoints remain on disk until removed.

Atelier also mirrors the current native conversation to `session.json`
in the project's [state
directory](#where-atelier-keeps-a-projects-state) (`session::SESSION_FILE`)
— not in the project — written after **every completed turn**
(`Session::persist`, called once a model response arrives with no further
tool calls):

```json
{
  "summary": "…or null if nothing has been compacted yet",
  "messages": [ /* the recent Message history, verbatim */ ]
}
```

A user message may carry a `context` string next to its `content`: the
project context that was gathered for that turn (see [the shape of a
request](#the-shape-of-a-request)), stored apart from what you typed.

`summary` and `messages` both `#[serde(default)]`, so a partial or
older file still loads; so does one whose messages have no `context`. A
pre-compaction file — a bare JSON array of messages with no wrapping object —
also still loads (`summary` comes back `None`); atelier has always stored
some form of this file, so old sessions aren't invalidated by newer versions.

## Where atelier keeps a project's state

**atelier never creates a file in the project it works on.** What it writes
for a project goes to a directory of yours, one per project, named after the
project's path:

```
$XDG_STATE_HOME/atelier/projects/<project>/     (else ~/.local/state/atelier/projects/<project>/)
├─ conversations/    saved IDs, checkpoints, messages and file contents
├─ session.json      current native conversation
├─ claude-session    the Claude backend's session id
├─ codex-thread      the Codex backend's thread id
├─ todos.json        the todo tool's list
├─ input-history.jsonl  the lines entered at the prompt (see keys.md)
├─ memory/           the project's memory notes
├─ tool-output/      output a tool cut short, kept whole
├─ embeddings/       semantic_search's vectors, one file per model (see oxinfer.md)
└─ worktrees/<id>/   isolated subagents' git worktrees
```

`<project>` is the project's absolute path (symlinks resolved) with every
`/` replaced by `-`: for `/home/me/proj` it is `-home-me-proj`. A path too
long for a file name (over 200 bytes) is cut and ends in a hash of the whole
path. Two paths that differ only in `/` against `-` (`/a/b-c` and `/a-b/c`)
share a directory.

`ATELIER_STATE_DIR` names the directory that holds `projects/` instead
(an absolute path). With none of `ATELIER_STATE_DIR`, `XDG_STATE_HOME` and
`HOME` set there is nowhere to keep anything: the session is not saved, and
the tools that keep something say so in their result.

### Short-lived files

What a running session needs on disk for a moment is not in the project
either, and **not in the temporary directory**: atelier adds nothing to
`/tmp`. It goes to two directories that are already yours — the runtime
directory, where the [coordinator](coordinator.md)'s socket is, and the
directory that holds `projects/`:

```
$XDG_RUNTIME_DIR/atelier/                     (else ~/.local/state/atelier/; ATELIER_COORDINATOR_DIR names it)
├─ coordinator.sock, .lock, .log              the coordinator
├─ session-<pid>.sock                         a session's owner (see "How it is recorded")
├─ host-<pid>-<n>.log                         what a background session printed while it started
├─ serve-<port>.token                         `serve --listen`'s token
├─ oxinfer-server.json, oxinfer.log           the local model's server (see local.md)
└─ tmp/
   ├─ relay-<pid>-<random>/mcp.sock           the socket the Claude or Codex CLI's relay connects to
   └─ sandbox-<pid>-<random>/status           how a sandboxed command ended

$XDG_STATE_HOME/atelier/                      (else ~/.local/state/atelier/; ATELIER_STATE_DIR names it)
└─ tmp/
   └─ worker-<pid>-<random>/                  a VM worker's staged Git bundle, task and credentials
```

Each is removed when its job is done, and what a process that was killed
could not remove is removed by the next one that comes:

| | Removed | After a kill |
|---|---|---|
| `tmp/relay-…/` | when the backend's process stops, at the latest when the session ends | by the next session to start, in any directory |
| `tmp/sandbox-…/` | when the command returns | the same |
| `tmp/worker-…/` | when the job ends | the same |
| `session-<pid>.sock` | when the session ends | by the next session to start |
| `host-<pid>-<n>.log` | once the terminal that started the session has shown it | by the next background session to start |
| `serve-<port>.token` | never by its listener, which runs until it is killed | by the next `serve --listen` that writes a token, once nothing listens on that port |
| `coordinator.sock` | when the coordinator leaves, a minute after its last instance | replaced by the next coordinator; the log is cut back when it grows |

The directories under `tmp/` are private (mode `0700`). One in use is locked
by its process for as long as it lives, and a session that starts removes
those that are not locked — whatever pid a name carries, and whether or not
that pid is running again.

A runtime directory that cannot be written (an `XDG_RUNTIME_DIR` that is
another user's, after `su`) sends the relay's and the sandbox's directories
to the state directory's `tmp/`. So does, for the sandbox's status, a
project that holds the runtime directory (a session started in your home
directory): the command in the guest can write to its project, and must not
be the one to say how it ended. Only an account with neither — no usable
`HOME`, no `XDG_RUNTIME_DIR` — gets a directory in the temporary directory,
and then exactly one: `$TMPDIR/atelier-<uid>/`, with the same `tmp/` in it.
atelier uses it only if it is yours and closed to everyone else (mode
`0700`), since `/tmp` is shared.

There is nothing to add to a project's `.gitignore`. What a project can
still hold under `.atelier/` is what *you* put there for atelier to read —
[commands](commands.md), [skills](skills.md), [agents](agents.md),
`instructions.md` — and atelier does not create any of it.

**Coming from an earlier version**, which kept all this in the project's
`.atelier/`: the first time atelier runs in a project that has no state
directory yet, it **copies** `.atelier/session.json`, `claude-session`,
`todos.json` and `memory/` there. Nothing in the project is moved or
deleted, and from then on only the copy is read — the old files can be
removed. `.atelier/tool-output/` and `.atelier/worktrees/` are not carried
over (`/agents clean` still finds the worktrees left there).

## Resuming: `--continue` / `-c`

```sh
atelier --continue          # or -c
atelier --continue --print "keep going"   # resume, then run one prompt headlessly
```

Atelier loads the indexed conversation, falling back to the older
`session.json`, `claude-session` or `codex-thread` if needed. Without a
selection, a run starts with empty history and saves a new conversation
after a prompt.

A program driving the session (`atelier serve --continue`) has seen none of
the resumed conversation's events; it asks for it with
[`session/history`](protocol.md#sessionhistory).

## One session, one owner

Run [`atelier manager`](manager.md) from any directory to see running
sessions, answer pending requests or open a project in the background.

One process at a time owns a project’s active conversation. The
first to start **owns** it for as long as it runs. (Which atelier that is,
the [coordinator](coordinator.md) knows; nothing is written in the project
for it — see [How it is recorded](#how-it-is-recorded) and [Without the
coordinator](#without-the-coordinator).)

### A session in the background

At a terminal, the owner is not the terminal's own process. `atelier`
starts the directory's session in a **background process** and attaches
this terminal to it as a [remote](#remote-control): the session belongs to
the directory, and every terminal on it is a front end.

```text
$ atelier
atelier — remote control of the session of pid 4021
/help for commands · Ctrl-D leaves, and the session goes on · /stop ends it
```

- **Leaving ends nothing.** Ctrl-D, `/quit`, `/exit`, `/detach`, a closed
  terminal, a dropped SSH connection: the session, the turn in progress,
  its background jobs and its subagents go on. The last line on the
  terminal says so, and how to come back and how to end it:
  `atelier: left. The session keeps running in the background (pid 4021):
  `atelier` in this directory comes back to it, and `/stop` there ends it
  (or x in `atelier manager`, once it is idle).`
- **`atelier` in the same directory comes back to it**, from this terminal
  or another, without a question: it shows the conversation so far, then
  what happens. Several terminals may be on it at once. `atelier manager`
  lists it from any directory, and **Enter** there opens it.
- **`/stop` ends it**, from any terminal on it and at once, in the middle
  of a turn too. The turn, the command it is running, its background jobs,
  its subagents and its servers stop; the session is saved as on a quit;
  the process exits; and every terminal on it says who stopped it and
  exits (`the session was stopped at remote 2: it has ended, with what it
  was running`). A session that cannot stop within two seconds — a model
  that has not answered, a command that will not end — ends where it is,
  and the saved session is the one of its last finished turn. `atelier
  --continue` carries the saved conversation on in a new session. `/stop`
  does not ask twice, whatever is running: leaving is what `/quit` is for.
- **Only one runs per directory.** Two terminals started in a directory at
  the same moment end up on one session.
- **The session is shaped by the terminal that starts it.** `--claude`,
  `--codex`, `--local`, `--mode`, `--continue`, `--resume ID` and `--fork
  ID` are handed to the background process, which also has that
  terminal's environment and working directory. A terminal that joins a
  session already running changes nothing of it, and says so when it was
  given such a flag (`joining the session already running here (pid 4021):
  `--mode plan` applies to a session that starts, not to this one`):
  `/mode`, `/model` and `/resume` change it from inside. Given `--resume
  ID` or `--fork ID`, a terminal is not joined to a conversation it did not
  ask for: it is [asked](#a-session-another-run-owns) instead.
- **What a session has to say as it starts is said at the terminal that
  started it**, before the interface comes up, as it would have been by a
  session in that terminal: the project settings that wait to be
  [trusted](trust.md), what `session_start` [hooks](hooks.md) report, the
  conversation that was resumed, a server that would not connect, the
  [local model](local.md)'s progress — and its question before a download,
  which is answered there. A session that cannot start says why there, in
  its own words, and nothing is left running. A terminal that is closed or
  interrupted before its session is up takes the starting session with it.
- **Nothing ends it but you**, unless you set it to end by itself. It
  does not exit when the last terminal leaves: its process is in a session
  of its own, with no controlling terminal, and a terminal closing or
  hanging up is not signalled to it. A machine set up to end a user's
  processes at logout ends it then, as it ends everything else of yours
  ([Troubleshooting](troubleshooting.md#it-ended-when-i-logged-out) has
  how to tell, and how to start a session that is spared). It does not
  come back after a reboot. An idle one costs a process, its language and
  MCP servers, and the CLI of a Claude or Codex backend: [`[session]
  idle_exit`](#when-it-ends-by-itself) has it end once it has been left
  alone for a time you choose.

#### When atelier is updated under it

A session that is running goes on as the program it was started as: an
update — atelier's own, or one you install — replaces the file on disk,
not the process. The session notices, between two turns and within a few
seconds, and says so at every terminal on it, once, and at each terminal
that attaches later:

```text
! atelier 0.9.0 is installed, and this session runs 0.8.2: /restart starts this session again on it, in the conversation it holds (/restart --force when something is running)
```

When the version is the same — a build from source, say — it is `another
build of atelier 0.8.2 has been installed since this session started`.
What is watched is the file the session's process was started from: an
installation that puts the new program somewhere else is not seen, and
`/restart` then starts the one it was started from again.

**`/restart`**, at any terminal on the session, starts it again, update or
no update:

- **The session is saved and ends as `/stop` ends one** — its servers,
  background jobs and subagents stop — and the process that hosted it
  starts a new one in its place: the program that is on disk now, in the
  same directory and environment, with the backend it was started with
  (`--claude`, `--codex`, `--local`), in the conversation the session
  holds and the mode it is in — the ones `/resume`, `/new` or `/mode` left
  it with, not the ones it started with.
- **Every terminal on it comes back to it by itself.** Each says `the
  session is restarting: this terminal comes back to it by itself · Ctrl-C
  leaves instead`, keeps what it shows, and attaches to the new process as
  soon as its session is up: `── the session is back: atelier 0.9.0, pid
  5120 ──`. That takes as long as a start takes. A terminal gives up when
  no process has taken the session ten seconds after the old one is gone,
  or when the session is not up within a minute; it then says what the new
  process had to say for itself, and that `atelier --continue` starts the
  session in the conversation it held. A program attached to the session
  is told it is restarting ([`session/closed`](protocol.md#sessionclosed))
  and finds it again where it found it.
- **It does nothing while something would be interrupted, and says what**:
  `not restarted: it would interrupt turn 4, 1 background job. `/restart
  --force` restarts all the same; otherwise ask again once that is over`.
  A turn, a command, a background job, a subagent, a
  [worker](worker-review.md), a background task of a Claude or Codex
  backend, and a question or an approval that waits for its answer all
  count.
- **`/restart --force` restarts all the same.** The turn is stopped as
  `/stop` stops one, and so is everything else; a session that cannot let
  go within two seconds ends where it is, and the new one holds the
  conversation as it was last saved. A message sent to the turn that the
  turn had not taken is lost with it; a command typed behind the turn at a
  terminal waits there, and runs in the session that comes back.

The [Manager agent](manager.md) restarts the same way, and what comes back
is the Manager agent. A session that runs [in a terminal's own
process](#in-the-terminals-own-process---foreground) is not restarted from
inside: it is told of the newer atelier with what to do instead (`quit and
start `atelier --continue` to go on with this conversation on it`), and
`/restart` there says the same.

#### When it ends by itself

Off unless you set it. With

```toml
[session]
idle_exit = "8h"
```

in your user-global `atelier.toml` (or in a [trusted](trust.md) project's),
a background session ends itself once it has been left alone for that
long: saved, and with its servers stopped, exactly as `/stop` leaves it.
"Left alone" means all of this, for the whole time:

- no terminal and no program is attached to it — one that only looks
  counts as attached;
- no turn and no command is running;
- no background job, subagent or [worker](worker-review.md) it started is
  running, and a Claude or Codex backend reports no background task;
- nothing it asked is waiting for an answer, and nothing was sent to it
  that it has not taken;
- no [`/loop`](loops.md) is set, and no [wake](coordinator.md#waking-an-idle-instance)
  is due.

Anything of that starts the time again from zero. The session looks once a
second, so it ends within a second of the time you set; the time is counted
on the machine's monotonic clock, which on Linux and macOS does not run
while the machine is suspended.

**Before**: `atelier manager list` says when a session that is counting
will end, and the JSON snapshot and `owner/status` have it in seconds
(`ends_in`; `idle_exit` is the setting):

```text
   4021  idle          api · managed · qwen3-coder · /home/me/api
         Reply   The migration is in place.
         Ends    in 7h 12m if nobody attaches and nothing starts ([session] idle_exit)
```

**After**: the next `atelier` in the directory starts a session of its
own, as after `/stop`, and is told what became of the last one, once:

```text
$ atelier
the session that ran here in the background ended by itself 2d 3h ago: nobody had been attached to it, and nothing had run in it, for 8h ([session] idle_exit). `atelier --continue` picks its conversation up.
```

The [Manager agent](manager.md) is a background session, and your setting
is its too — but it is not left alone while a session it sent work to is
still at it, or while it has news of one that it has not acted on: it is
waiting. The next order starts it again, in the conversation it had.

### In the terminal's own process: `--foreground`

`atelier --foreground` runs the session in the terminal's own process:
quitting it (`/quit`, Ctrl-D, `/stop`) or closing the terminal ends the
session, and its first line is `atelier — /help for commands, /quit to
exit`. `ATELIER_FOREGROUND=1` does the same for every start in that
environment. Other terminals can still join it, when they are told to:
[Remote control](#remote-control).

The session also runs in the terminal's process, without being asked to,
where a background one cannot be had:

| | |
|---|---|
| `ATELIER_NO_COORDINATOR` is set, or there is no directory for the coordinator | Nothing is said: there is nobody to say whose a session is, and nowhere to find one ([Without the coordinator](#without-the-coordinator)) |
| The coordinator cannot be reached or started | The terminal says so (`no background session can be started here (…): the session runs in this terminal, and ends with it.`) |
| A build without the terminal interface, or not on Unix | The session runs where it is started, as before |
| Input or output is not a terminal | The line REPL, which owns the session in its own process |

`--print`, `serve`, `acp`, `review`, `mcp` and `debug` are processes of
their own already, and are not affected.

### A session another run owns

A background session is joined. Any other owner — a terminal with
`--foreground`, the line REPL, `serve`, `acp`, a `--print --continue` run,
or a background session when `--resume ID` or `--fork ID` was given — is
somebody else's: an atelier started in the same directory is told so, and
chooses.

```text
A session is already running in this directory:
  pid 4021 · the terminal interface on /dev/pts/3 · started 37 min ago
  now: a turn in progress · 1 background job · 2 subagents
? What do you want to do?
  1. Remote control — this terminal becomes a second front end of that session; it keeps running there
  2. Take over — stop that atelier and everything it is running, and continue its session here
  3. Cancel — leave it alone and exit
  (answer with a number)
```

The question is answered on the input line, like one the
[`ask` tool](tools.md#ask) puts: a number, or the option's name. Ctrl-C and
Ctrl-D are "cancel". If the other atelier ends while the question is up,
there is nothing left to ask, and this one starts as on any other day
(`the other atelier (pid 4021) has ended: starting normally`).

### Remote control

This terminal becomes a second front end of the session that is running.
Nothing is started here — no session, no instance among the
[coordinator](coordinator.md)'s (the session keeps its one name in
`/peers`), no hook — and nothing is stopped there. It is what every
terminal on a [background session](#a-session-in-the-background) is, and
what the first choice at the question makes of this one. "The owner's
terminal" below is the terminal of an owner that has one; a background
session has none, and every terminal on it is a remote.

```text
atelier — remote control of the session of pid 4021 on /dev/pts/3
/help for commands · Ctrl-D leaves, and the session goes on · /stop ends it
── the conversation so far ──
› now fix the off-by-one
⚙ edit {"path":"src/parser.rs","old_string":"depth > 8","new_string":"depth >= 8"}
✓ replaced 1 occurrence(s) in src/parser.rs
Fixed the off-by-one in `parser::nested`.
── now ──
```

- **It shows the conversation so far** (the last 200 items), then
  everything as it happens: the turn in progress from its start, and from
  there what the model says and does, whoever asked.
- **Both terminals work, on one session.** A prompt typed at either is a
  turn of the same conversation, and each shows what the other typed,
  marked: `› run the tests  ← remote 2` at the owner's,
  `› run the tests  ← the owner's terminal` at the remote.
- **During a turn** a line typed at the remote joins it, as at the owner's
  (`(queued)`, then delivered at the turn's next step); a slash command
  waits for the turn's end, with what is typed behind it. (A program that
  sends a message to the turn sends text: one that begins with a slash is
  given to the model like any other and runs no command, so `/quit` or
  `/stop` sent that way ends nothing.) Ctrl-C on an
  empty line drops what is waiting — what the other terminal sent to the
  turn included, which that terminal says — or else stops the turn, from
  either terminal; between turns it ends the [`/loop`s](loops.md), from
  either too. And nothing starts under the fingers of either: a loop waits
  while a line is under way at the remote, as it does for the owner's
  input line.
- **An approval or a question** (`⚠ allow tool 'bash'?`, the
  [`ask` tool](tools.md#ask)) is put to both. Whoever answers first has
  answered; the other terminal takes its prompt down with a line saying so
  (`↳ allowed once at remote 2`, `↳ denied at the owner's terminal`).
- **A command that waits for input** says so at both, and Ctrl-T hands it
  the keyboard of the terminal it is pressed at (see [A command you can
  type to](tools.md#a-command-you-can-type-to)). What is typed goes to the
  command and nowhere else: not to the model, as always, and not to the
  other terminal — which sees what the command's terminal prints only if it
  took the keyboard too (the echo of the keys with it, where the program
  leaves echo on; a password is read without).
- **Slash commands run in the owner**, where the session and its settings
  live: `/model`, `/mode`, `/compact`, `/new`, `/mcp add`, `/agents`, a
  custom command — each changes the one session, for both terminals. Five
  are the terminal's own: `/quit` (also `/exit`, `/detach`, Ctrl-D) leaves
  the remote and nothing else; `/stop` ends the session; `/restart` has a
  session in the background [started again](#when-atelier-is-updated-under-it);
  `/config` is the
  settings screen on the remote's own terminal, showing the owner's
  settings and saving where the owner's screen saves (its auto-approve row
  switches the session's mode, as `/mode yolo` does, and writes no file);
  and `/workers` is the [review screen](worker-review.md) there, the same
  way. The session goes on behind either screen, whose title says when a
  turn runs or an answer is waited for.
- **A conversation replaced at one terminal is replaced at both**:
  `/new`, `/resume`, `/fork` and `/rewind` change what the one session
  holds, and each terminal then shows what that is (see [Choosing a
  conversation](#choosing-a-conversation)).
- **A screen at the owner's terminal holds nothing up either.** While
  `/config` or `/workers` is up there, what a remote asks is answered and
  a turn it starts runs, as at any other time; the screen's title says so
  (`a turn is running`, `⚠ the session waits for your answer: leave this
  screen to give it`), and the transcript of what happened behind it is on
  the terminal when the screen is left. What the screen itself needs of
  the session waits for a turn that is running to end: settings changed on
  a screen that was left during one are saved then (`· the settings are
  saved when the turn ends`), and a list or a report asked for with `r` or
  Enter is read then, the screen staying up until it is. No
  [loop](loops.md) fires and no [wake](coordinator.md) starts a turn
  while a screen is up, at the owner's terminal or at a remote.
- **Leaving ends nothing**: quit, Ctrl-D, a closed terminal, a killed
  remote — the session, the turn in progress and everything it runs go on,
  and the owner's transcript notes `· remote 2 detached`. The last line on
  the terminal that left says where the session runs and how to come back.
- **`/stop` ends the session for everybody**, whoever owns it: what
  quitting at the owner's own terminal does, from any terminal on it and
  in the middle of a turn too (see [A session in the
  background](#a-session-in-the-background)). An owner with a terminal of
  its own is left a line there: `this session was stopped (/stop at remote
  2); it has ended.`
- **When the owner ends, the remote says how and exits**: it quit, it was
  stopped (at which terminal), it was taken over (by whom), or it is gone
  without a word (killed). It does not carry the session on by itself;
  `atelier --continue` in the same directory does, from what was saved.

Several remotes may be attached at once; each is numbered, and they see
one another's lines as they see the owner's.

Terminal, background and line REPL sessions accept remotes in a build
with the terminal interface. On a piped REPL, prompts started by a remote
receive answers through remotes. EOF on the owning pipe ends the REPL.
Programs can route approvals and questions through
[Manager](manager.md#programs-and-editors) with `--manager-requests`.
The remote is the same user on the same machine —
the owner's socket is the only gate (see [How it is
recorded](#how-it-is-recorded)) — so it may do what the owner's terminal
may.

A program attaches the same way, through `atelier serve --attach`: see
[A session shared with its terminal](protocol.md#a-session-shared-with-its-terminal).

### Take over

**Take over** stops the other process and everything it has going — the
turn in progress, the command it is running, its background jobs, its
subagents (those on threads and those that are processes of their own, with
what they run), its language and MCP servers — and then continues its
session here, from what was saved, as `--continue` does. At a terminal,
"here" is a [background session](#a-session-in-the-background) this
terminal is then on (the new owner's line names that process, which has no
terminal: `another atelier (pid 4188) took this session over`); with
`--foreground` it is the terminal's own process. In order:

1. The owner is **asked** to stop, save and exit, over its own socket. It
   interrupts its turn, saves the session and leaves as on a quit, with a
   last line on its terminal:
   `another atelier (pid 4188 on /dev/pts/5) took this session over; this
   one has stopped.` An owner that cannot stop within two seconds — a model
   that has not answered, a command that will not end — gives its terminal
   back, says the same and ends where it is; the session file is then the
   one of its last finished turn (it is always replaced whole, never
   written in place).
2. If the session is not free two seconds after that, the owner is
   **signalled**: TERM, then KILL. Never before checking that the process
   with that pid is still the one the owner's record describes (by its
   start time): a recycled pid is not signalled. Nor is anything done to a
   session that is no longer that owner's, or that another atelier is
   already taking over: the newcomer says so and leaves it (status 7 when
   it was started with `--take-over`; at a terminal, the question is asked
   again about the session as it now is).
3. What the owner **left running** is stopped: every process it had started,
   directly or not, noted before it was asked and stopped now if still
   there (TERM, then KILL). The [coordinator](coordinator.md) and the
   [local model](local.md)'s server serve other instances too and are not
   touched; the model's server ends on its own once nobody uses it.

The new owner then says what was done (`took over the session of pid 4021
(it stopped when asked); stopped 3 process(es) it left running.`), and
takes the old one's place among the instances of the
[coordinator](coordinator.md): same name, no trace of the old one or of the
locks it held. A subagent's worktree is left as a stop leaves it when the
owner could stop by itself in time. An owner that was cut short — it ended
where it was, or was signalled — leaves the worktree behind, locked for a
process that no longer exists; `/agents clean` removes it as it does any
other.

If the owner is an `atelier serve` or `atelier acp` — a session an editor
or another program drives — the question says so: taking it over ends that
program's session with it (a `serve` client is sent
[`session/closed`](protocol.md#sessionclosed) first; an ACP editor sees its
agent exit). A `--print --continue` run that is taken over ends with status
1, its last line on stderr saying why.

A remote attached to the session that is taken is told, and exits.

### Cancel

**Cancel** exits with status 8. Nothing was read, written or started: no
session opened, no instance joined, no hook run.

### Starts that cannot ask

A start with nobody at a terminal — `--print --continue`, `serve`, `acp`,
input from a pipe — does not guess: it prints who has the session and
exits with **status 7**, having changed nothing. Say beforehand what to do:

| Flag | When a session is already running here |
|------|------------------------------------------|
| `--attach` | Join it as a remote, as above: for the terminal interface, and for `serve` (whose client then speaks to the owner). With an owner that takes no remote, exit with status 7 |
| `--take-over` | Take it over, as above, and continue it |
| `--cancel` | Leave it alone and exit (status 8) |

The flags also answer the question beforehand at a terminal: `atelier
--attach` joins without asking (a background session is joined without the
flag), `atelier --take-over` replaces whatever session is running — a
background one included — with a new one that continues it, and `atelier
--cancel` leaves even a background session alone. With no session running
they change nothing: the run starts as it would without them (`--take-over`
does not by itself resume a saved session; `--continue` does). `atelier serve` puts the
question to its client instead of exiting ([A session that is in
use](protocol.md#a-session-that-is-in-use)); `atelier acp` refuses the
editor's `session/new` with the same message unless it was started with
`--take-over`.

### Which runs own the session

Those that work on the project's saved session:

| Run | Owns the session |
|-----|------------------|
| `atelier` at a terminal | the background process it starts, or joins — itself only with `--foreground`, or where [no background session can be had](#in-the-terminals-own-process---foreground) |
| `atelier` when input or output is not a terminal (the line REPL) | yes |
| A session [Manager](manager.md) opens (**n**, **h**) | the background process Manager starts: the same kind of session as a terminal's |
| `atelier --print` with `--continue`, `--resume`, `--fork` or `--manager-requests` | yes, for as long as it runs |
| `atelier serve`, and a connection of `serve --listen --continue` | yes |
| `atelier acp` | yes, from each of the editor's `session/new`, in the directory it names — one in another directory than the first is run, and owned, by an `atelier acp` of its own ([acp](acp.md#sessions-and-directories)) |
| Other `atelier --print` runs | no |
| A connection of `serve --listen` without `--continue` | no: the listener gives every connection a conversation of its own, several at once |
| `atelier review`, `debug prompt`, `doctor`, `mcp`, `stats`, `trust`, … and atelier's own helper processes (subagents, the coordinator) | no |

A run that does not own the session is never asked and never refused. Next
to an atelier that does, it leaves the saved session alone: a one-shot
`--print` there is answered as always and its conversation is not saved
(without an owner it is, as before).

### How it is recorded

Nowhere on disk. Who owns the session of a directory is the
[coordinator](coordinator.md)'s to say — the background process every
atelier on the machine is connected to. A run that would own a session
connects to it (starting it if it is the first) and **claims** the
directory, by its real path; the coordinator answers that the session is
its own, or whose it is. It answers one request at a time, so of two that
start together one is the owner and the other is told about it.

The claim lasts as long as the connection it was made on, which the owner
keeps open until its process ends — a quit, a crash, a `kill -9`: the
connection is closed with it and the session is free, without a word from
the next start. No lock file, nothing written in the project, nothing to
clean up.

With its claim the owner gives its record, which the coordinator hands to
whoever finds the directory claimed:

```json
{"pid":4021,"started":"8812345","since":1767225600,"kind":"terminal",
 "tty":"/dev/pts/3","socket":"/run/user/1000/atelier/session-4021.sock","version":"0.1.2"}
```

`started` is when that process started as the system counts it, which tells
it from a later process with the same pid; `kind` is `terminal`, `repl`,
`print`, `serve`, `acp` or `managed`. `managed` is a [background
session](#a-session-in-the-background), whoever started it — the name is
from when only [Manager](manager.md) did — and has no `tty`. The pid is
checked against `started` before anything is done to it. `atelier coordinator status` lists the sessions
that are owned, after the instances.

`socket` is where the owner answers: what it is doing (for the question),
the request to yield, and — when the owner is the terminal interface, the
line REPL or a background session — the
[session itself, shared](protocol.md#a-session-shared-with-its-terminal)
with the front ends that attach to it. It is a Unix socket in the directory
the coordinator's is in (`$ATELIER_COORDINATOR_DIR`, else
`$XDG_RUNTIME_DIR/atelier`, else `~/.local/state/atelier`), protected as
[`serve --listen`'s](protocol.md#who-may-connect): a directory only you can
enter, mode `0600`, no TCP. Whoever can open it is you, on this machine;
that is the only gate, and it is the one your files have. Without such a
directory the session is owned all the same, and can be taken over by
signal only.

A take-over is settled there too: the newcomer takes the one place behind
the owner in the coordinator's table, and the claim passes to it the moment
the owner's connection ends. A third atelier started in between finds the
session owned throughout — by the old owner, then by the new one.

### Without the coordinator

The coordinator is what makes the owner the only one, so where there is
none, nothing is detected:

| | What happens |
|---|---|
| `ATELIER_NO_COORDINATOR` is set | Nobody is asked. Every start proceeds as it did before sessions had owners — no question, no refusal, `--attach`, `--take-over` and `--cancel` change nothing — and two ateliers in one directory both write the saved session, the last to finish a turn winning. No session runs in the background: each runs in the process it was started in, and ends with its terminal. This is the one switch: there is no setting that keeps the detection and drops the rest |
| No coordinator can be reached or started (its directory cannot be written, the socket path is too long, the one running is of a newer atelier than this one) | The run says so (`the coordinator cannot be reached (…): whether another atelier is running in this directory is not known. Starting.`) and starts. It keeps looking, and claims its session when a coordinator answers. At a terminal the session runs in the terminal's own process, which says that too: a background session is found through the coordinator, so none is started without one |
| The coordinator ends while sessions are owned (it was killed, stopped, or replaced by a newer one) | Nothing changes for the owners: each finds the next coordinator — starting it if nobody has — and claims its session again, within a fraction of a second. The new coordinator knows it follows another, and for its first second gives a session nobody has claimed again only to an owner coming back, so a newcomer arriving in that moment waits for it and is then told of the owner as usual |
| Two owners of one directory meet at a coordinator — both started while none could be reached, or one slipped in during a restart the other was slow to notice | The first to claim has the session; a newcomer is told of that one. The other is **not stopped** and nothing is taken from it: it says, at its next prompt, `another atelier (pid …) has a session open in this directory too: … Both go on, and both write the saved session — quit one of them.`, and becomes the owner when the first one ends |
| Ateliers with different `ATELIER_COORDINATOR_DIR`s (or different users, or one inside a container that does not share the directory) | Different coordinators, which know nothing of each other: each has its own owner for the directory |
| An atelier from before sessions were claimed this way is still running | It claims nothing (and its coordinator is replaced by the first newer atelier to start): it is not seen. Quit it |

It is not on Windows either, where atelier has neither the coordinator nor
the process table: there every start proceeds as it always did.

The same switch turns the [model on this machine](local.md) off: its server
is the coordinator's to run, and `--local` fails with
`ATELIER_NO_COORDINATOR` set.

The claim is made on a connection of its own, before the session is opened:
it is not the [instance](coordinator.md#using-it) the same atelier is among
its peers, has no name and receives no message.

## Starting over: `/new`

`/new` clears the current conversation from the interface and resets its
`--continue` selection. Earlier prompts and checkpoints remain available in
`/sessions`. A fresh run without a session flag also starts with empty
history.

## The shape of a request

An inference server keeps the prompt it has already evaluated — llama.cpp's
KV cache, a hosted provider's prompt cache — and reuses it up to the first
byte that differs in the next request. On a local model that is most of the
latency of a turn, so atelier's own loop builds every request as the previous
one plus new messages at the end (`agent::prompt`):

```text
system     system prompt
           standing context: instruction files, memory index
           summary of earlier conversation (after a compaction)
user       <context> git status, diff, layout, … </context>   your 1st message
assistant  (tool calls)
tool       (results)
assistant  answer
user       <context> only what changed since </context>       your 2nd message
…
```

- **The system message is constant for the session.** It holds the system
  prompt and the *standing* context — the
  [instruction files](configuration.md#instruction-files) and the
  [memory index](memory.md). It changes only when one of those does (you edit
  `AGENTS.md`, the agent saves a memory), from the next message on, and the
  cache is rebuilt from there.
- **Everything volatile travels with the turn it was gathered for**: git
  status, the diff, diagnostics, the layout, TODOs, the environment go in a
  `<context>` block in front of your message, in the same user message
  (strict chat templates accept neither a second system message nor two user
  messages in a row). A block is never rewritten afterwards. The next turn's
  block holds only the items that changed, then names the rest — `(unchanged
  since last shown: layout, environment)`, `(no longer applies:
  diagnostics)` — so the model knows which older blocks still hold; a turn
  where nothing changed has no block at all. Each block is cut to about 2,000
  tokens, most important items first.
- **The tool list** is sent in registration order and only changes when an
  MCP server is added or removed.

What does rewrite the request, once: a [compaction](#compaction) (the summary
sits at the end of the system message, so the prompt and instructions before
it stay cached), `/new`, and a change to the standing context.

The [Claude backend](claude.md) is not concerned: claude assembles and caches
its own prompt, and atelier only prefixes an `<atelier-context>` block to
your message.

### What the cache is worth

Measured on 2026-11-17 against the development server: `qwen3.8-unc:q4` (a
27B at 4 bits) behind an Ollama-compatible endpoint on the local network. It
evaluates a prompt at roughly 3,000–4,000 tokens/s and reports what it
reused (`usage.prompt_tokens_details.cached_tokens`); its hardware was not
recorded. One scripted session, run through the `atelier` binary of a debug
build: five prompts that make the model read a 360-line file, edit it,
search it, write a note and read the note back. That is ten or eleven
requests, and the prompt grows from 7,450 tokens (the system message and the
22 built-in tools) to 16,000. Three sessions per arm, the arms taking turns;
the figures are for the requests after each session's first (27 to 29 per
arm), which meets whatever the server evaluated last.

| Requests | Prompt tokens from the cache | First token after: median (mean) | Waiting for first tokens, per session |
|---|---|---|---|
| as atelier sends them, each a prefix of the next | 93.7% | 0.71 s (1.05 s) | 10 s |
| the system message changes with every request | 49.1% | 2.65 s (2.81 s) | 25 s |
| the tool list changes as well: nothing to reuse | 0% | 4.51 s (4.57 s) | 44 s |

- **The first row** is atelier. What the server still evaluates there is
  what is new: after the model read the file, 5,469 of 12,912 tokens (first
  token after 1.9 s); on the next request, 109 of 13,017 (1.05 s).
- **The second row** is what a prompt that carries per-turn context in its
  system message costs — atelier's before requests were laid out this way.
  Here it loses half rather than everything, because the Qwen chat template
  renders the tool list *before* the system message: the tools stay cached
  (6,947 to 7,286 tokens, as the server reported), and all that follows
  them, the whole conversation, is evaluated again on every request. A template that puts the system message
  first loses the tools too, which is the third row.
- **"First token"** is the first streamed piece of any kind, reasoning
  included, counted from the request being sent. This server delivers a
  tool call in one piece, so on a step that only calls a tool the figure
  includes generating the call — in every row alike.
- **The saving is the prompt not evaluated**: 13,000 to 16,000 tokens a
  request here, about 4 s of every request on this server, and 34 s of a
  44 s session's waiting. It grows with the conversation and with a slower
  machine. At a tenth of this speed — a 27B on a CPU or a small GPU — the
  same arithmetic gives some 40 s a request; that was not measured.
- **The same session before the threshold followed the window** (a default
  of 8,000 tokens, of which the fixed part took 7,450; on a six-line file):
  two compactions in five prompts, each a summary request of its own and a
  rewritten prompt. With the present default there was none.
- **The cache is the server's**, and one prompt deep on this one: a session
  whose predecessor on the server was something else starts cold (2.5 s for
  the 7,450 tokens), and so would a request made in between by anything
  else that uses the same model — the [reviewer](review.md), another
  session.

To repeat it, against the endpoint and model of `ATELIER_BASE_URL` and
`ATELIER_MODEL`:

```sh
cargo test --test cache_live -- --ignored --nocapture
```

`tests/cache_live.rs` puts a recorder between atelier and the endpoint. It
times each response, reads the endpoint's usage figures, and in the two
control arms writes a different tag at the start of the system message (and
of the first tool's description) of every request. It also checks on the
real traffic that each request starts with the bytes of the one before and
carries the same tool list, as `tests/e2e.rs` does against the mock; that
held in every session.

## Compaction

As a conversation grows, the request sent to the model on every turn (system
message + full history) grows with it. atelier compacts automatically instead
of asking you to manage this by hand.

**When it runs** (`agent::compact`):

- **after a turn**, when the last request's total token usage (the
  provider's reported `usage.total_tokens`) exceeded the threshold;
- **when you ask**: `/compact [instructions]`;
- **when the endpoint refuses a request as too long** (HTTP 413, or a 400
  whose body speaks of the context length): the conversation is compacted and
  the request sent again, once per turn, instead of the turn failing. This is
  what happens when the threshold is above the model's real window, or the
  endpoint reports no usage.

**Threshold.** What you set is the threshold, as it is:
`ATELIER_CONTEXT_LIMIT` (a positive integer; anything else is ignored),
`[defaults] context_limit` in `atelier.toml`, or `/config`. Set nothing and
it follows the model's context window (`agent::limit`):

- **80% of the window**, where atelier knows it. The threshold is compared
  with the last request's prompt and answer together; the rest is room for
  what the next request adds to that — the results of the tools just called,
  and its own answer.
- **24,000 tokens** while it does not: inside the 32k window that is the
  least a model fit for this work is served with.
- **Never less than twice the fixed part of a request** — the system message
  and the tool list, which every request carries before the conversation
  starts. With the built-in tools alone that is about 7,500 tokens (7,485 as
  the server counted them for `qwen3.8`, 2026-11-17: 22 tools, 28 kB of
  JSON), and each MCP server adds to it; with 20,000 tokens of tools the
  threshold is 40,000. A threshold close to the fixed part compacts after
  nearly every turn — which is what the former fixed default of 8,000 did
  ([measured](#what-the-cache-is-worth)) — and each compaction is a model
  request and a prompt the server evaluates again. A known window caps the
  floor: a window too small for twice the
  fixed part is too small for the work.

atelier keeps no table of models and their windows. It learns one from, the
most telling first:

1. **a refusal.** An endpoint that refuses a request as too long often says
   how large its window is (`maximum context length is 8192 tokens`, `the
   available context size (8192 tokens)`). That figure — or, when it gives
   none, the estimated size of the request it refused — is the window from
   then on, so the next compaction comes before the next refusal.
2. **the provider's table**: `context_window` on a
   [`[[provider]]`](configuration.md#provider--named-endpoints), for a
   server you started with a size of your choosing.
3. **the endpoint**: the model's entry in `GET /models`, where it has one of
   `context_length`, `context_window`, `max_model_len`, `max_context_length`
   or `max_input_tokens` (OpenRouter, Groq, vLLM and others; not OpenAI or
   Ollama, whose lists hold only names, and not llama.cpp's `n_ctx_train`,
   which is what the model was trained with rather than what the server was
   started with). It is asked once per model, and only when it matters: the
   first time a request passes the 24,000 tokens, before compacting there.

What was learned is about one model, and is forgotten when `/model` picks
another. The last line of [`/context`](#where-the-window-goes-context) says
which of these the threshold comes from.

**The recent tail stays verbatim.** The most recent part of the conversation
is never touched: about 40% of the threshold, measured in estimated tokens
rather than in messages (a message may be one line or a whole file) — less
when the system message and tool list are large, so that a compaction leaves
room for a few turns before the next. Half of that when the endpoint refused
the request.

**Stage 1 — prune tool output.** Most of a coding session's bulk is file
contents and command output the model has already acted on. In everything
older than the tail, the body of each tool result is replaced with one line
saying what it was:

```text
[output of read src/agent/mod.rs — 412 lines, pruned]
[output of bash cargo test — 96 lines, pruned]
```

The calls, their arguments, and the pairing of each call with its result
stay, so the model still knows what it did and can run a call again. Images
that tools returned there are dropped too. If this brings the conversation
back under the threshold, compaction stops here — nothing was summarized.

**Stage 2 — a hand-off summary.** Otherwise (and always for `/compact` and a
refused request), everything before the tail is summarized and dropped. The
boundary only ever falls on one of your messages, so a tool result is never
cut from its call; if the tail holds none of your messages — one long turn —
the boundary is the start of that turn, and the turn in progress is never
summarized. The summary is written by the model in a dedicated, tools-free
request — to the main model unless `[models]` names another for `summary`
or `small` (see [a model per role](configuration.md#models--a-model-per-role))
— that asks for fixed sections:

- **Goal** — what you want, with the constraints you set
- **Decisions** — each one, and why
- **Current state** — done, half done, broken
- **Files touched** — and what was done to each
- **Tried and failed** — so it isn't tried again
- **Next steps**
- **From the user** — what you said that must not be forgotten, verbatim
  where short

The transcript it is given includes the previous summary, which it carries
forward; long tool results are clipped in it. `/compact`'s instructions are
added to the request (`/compact keep the list of failing tests`). `/compact`
summarizes all but the last turn even when the conversation is small.

**What you see:** one line with the estimated size before and after —

```text
compacted: pruned 7 old tool result(s), summarized 31 earlier message(s) — ~9,412 → ~3,180 tokens (estimated)
```

If the summary request fails, a `compaction: summary failed: …` notice is
shown, the pruning stands, the messages stay, and it is tried again the next
time the threshold is passed. After a compaction the next request's real
usage decides whether another is needed. Token counts are estimates (about
four characters per token), calibrated against the endpoint's reported usage
when deciding whether pruning was enough.

**What is not lost:** the agent's [memory](memory.md) and its todo list live
outside the conversation; instruction files stay in the system message; a
subdirectory's `AGENTS.md` is delivered again the next time the agent works
there.

**The cache:** either stage rewrites the conversation, so the inference
server evaluates the prompt again from the first changed message — once.
That is why pruning is done in one batch when the threshold is passed rather
than a little every turn.

The [Claude backend](claude.md) compacts its own conversation; `/compact`
does nothing there.

**How it's used afterward:** the summary closes the system message, under
`Summary of earlier conversation:` (see [the shape of a
request](#the-shape-of-a-request)). The model always sees the summary, never
the raw messages it was built from. The context blocks of the summarized
turns went with them, so the next turn's block carries every item again.

## Where the window goes: `/context`

`/context` prints what the next request is made of, one part per line, with
an estimated token count and its share of the compaction threshold:

```text
context window — estimated tokens, and their share of the compaction threshold (24,000)
  system prompt                               80    0.3%
  standing: project instructions             412    1.7%
  standing: memory                            96    0.4%
  summary of earlier turns                   211    0.9%
  tool list (22 tool(s))                   6,430   26.8%
  turn context (3 block(s))                  640    2.7%
    git status (×3)                          118    0.5%
    project layout                           402    1.7%
    environment                                9    0.0%
  history: user (4)                           61    0.3%
  history: assistant (9)                     350    1.5%
  history: tool results (6)                1,204    5.0%
  total                                    9,484   39.5%
last request: 10,655 tokens as counted by the endpoint (prompt + completion)
compaction threshold: 24,000 — the default while the model's context window is not known (set context_limit, or context_window on its provider)
```

- **standing** rows are the items of the system message besides the prompt;
  **summary** appears after a compaction.
- **turn context** is what the `<context>` blocks attached to your messages
  cost together, then by item (`×3`: three blocks carry it — it changed
  twice).
- **history** is the conversation by role; tool calls count with the
  assistant, their output under tool results — usually the first thing worth
  pruning (`/compact`).
- The counts are estimates of about four characters per token; the last line
  is the endpoint's own count for the last request, when it reports usage (it
  is cleared by a compaction until the next request). If the two differ a
  lot, trust the endpoint — it is what triggers compaction.
- The **compaction threshold** line says where the threshold comes from:
  your setting, the model's context window and how atelier knows it, or the
  default (see [Compaction](#compaction)).

A large tool list is a fixed cost on every request; removing an MCP server
you don't use (`/mcp remove`) is how to shrink it. Before the first message
of a session the standing and turn context rows are missing: project context
is gathered when you send one.

## See also

- [Configuration](configuration.md) — the full environment-variable reference
- [Quickstart](quickstart.md) — `--continue`, `--print`, and `/image` in the
  bigger picture of running atelier
