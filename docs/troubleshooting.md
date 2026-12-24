# Troubleshooting

Tools for finding out why atelier does not do what you expect.

## Checking the setup: `atelier doctor`

```sh
atelier doctor              # the checklist
atelier doctor --offline    # the same, without contacting the endpoint
atelier doctor --mcp        # also start the configured MCP servers
atelier doctor --json       # one JSON object, for a script or a bug report
```

Run it in the project directory. It reads what a session there would read —
through the same code — and prints one line per check, without starting a
session: no hook runs, no coordinator is launched, nothing is written.

```
ok    version: atelier 0.1.3 (x86_64-linux), linux/x86_64
FAIL  project config: /work/app/atelier.toml does not parse, so it is ignored as a whole — at `defaults.context_limit`: invalid type: string "lots", expected u32
ok    user config: none (/home/me/.config/atelier/atelier.toml)
ok    backend: OpenAI-compatible endpoint http://localhost:8080/v1 (ATELIER_BASE_URL); no API key
ok    model: qwen3-coder:30b (ATELIER_MODEL)
ok    endpoint: GET http://localhost:8080/v1/models answered in 12 ms with 3 model(s)
ok    model offered: qwen3-coder:30b is in the endpoint's list
ok    instructions: 1 file(s), in load order: /work/app/AGENTS.md (2114 bytes)
ok    memory: 4 project note(s), 1 global
ok    skills: 2 found
ok    commands: 1 custom command(s)
warn  agents: 2 found; skipped: /work/app/.atelier/agents/lint.md: no `description` in the front matter
warn  hooks: 0 of the user's, 2 of the project's — NOT approved, so they do not run: review them and /hooks trust
ok    mcp 'docs': npx -y docs-server — not started (--mcp starts it)
ok    coordinator: not running; the first interactive or --print run starts it (/run/user/1000/atelier)
ok    git: on main, 3 changed file(s)
ok    terminal: stdin is a terminal, stdout is a terminal, TERM=xterm-256color, 120x40
```

| Status | Meaning |
|--------|---------|
| `ok` | As it should be. The line still states the fact — which file, which model and what chose it — because that is often the answer |
| `warn` | Works, but probably not as you meant: a skill or agent file that was skipped, project hooks waiting for approval, a model the endpoint does not list, no git repository |
| `FAIL` | Will not work: a settings file that does not parse, an endpoint that does not answer, a `claude` executable that is not there, an MCP server that does not start (with `--mcp`) |

The exit status is 1 when any check failed, 0 otherwise (warnings
included), 2 for a usage error. Problems are always lines of the report,
never a crash or a stack trace.

What each check looks at:

| Check | What it reports |
|-------|-----------------|
| `version` | The version, the release target (or "built from source"), and the OS/architecture |
| `project config`, `user config` | `./atelier.toml` and `~/.config/atelier/atelier.toml`: present or not, and whether they parse. A file that does not parse is **ignored as a whole** by a session (with one warning at startup); the report names the key at fault — `defaults.context_limit`, `mcp[1]`, `hooks[0].timeout_secs` — or, for a syntax error, the parser's message |
| `backend`, `model` | The [main AI](configuration.md#main-ai), how it was selected, and which model it uses. Checks the CLI path or shows the configured endpoint and whether an API key or ChatGPT sign-in is present |
| `VM worker` | In delegate mode, lists available CLI executables and the default when [`vm_task`](workers.md#choosing-a-worker) omits `agent` |
| `endpoint`, `model offered` | `GET <base>/models`: whether it answered, how long it took (connect timeout 5 s), and whether the configured model is in the list — a warning when it is not, since some servers serve one model under any name. Skipped with `--offline` |
| `instructions` | The [instruction files](configuration.md#instruction-files) that load at startup, in order, with sizes |
| `memory`, `skills`, `commands`, `agents` | How many of each a session would find; files that were skipped are named with the reason — an agent whose [`effort`](agents.md#reasoning-effort) names no variant of your configuration among them |
| `hooks` | The user's and the project's [hooks](hooks.md), and whether the project's are approved to run |
| `mcp` | Each configured [MCP server](mcp.md). They are programs, so they are only listed — unless `--mcp`, which starts each one and reports the time to connect and its number of tools |
| `coordinator` | Whether the [coordinator](coordinator.md) is running (it is asked, never started), or why it is off |
| `git` | Branch and number of changed files, or that this is not a repository |
| `terminal` | Whether stdin and stdout are terminals, `TERM`, and the window size — what the inline TUI needs; without a terminal atelier falls back to the line REPL |

`--json` prints `{"ok": bool, "checks": [{"name", "status", "detail"}, …]}`
with `status` one of `ok`, `warn`, `fail`:

```sh
atelier doctor --json | jq -r '.checks[] | select(.status != "ok") | "\(.status): \(.name): \(.detail)"'
```

## Seeing the prompt: `atelier debug prompt`

```sh
atelier debug prompt "fix the failing test"      # the request, as JSON, on stdout
atelier debug prompt < prompt.txt                # the prompt from stdin
atelier debug prompt "hi" | jq -r '.messages[0].content'   # just the system message
atelier debug prompt "hi" | jq -r '.tools[].function.name' # the tools on offer
```

Prints the body of the **first request** the prompt would make — the system
message (system prompt, instruction files, memory index), the user message
with its `<context>` block (git status, diagnostics, layout, …), the tool
definitions, the model — and sends nothing. Use it to answer "did my
`AGENTS.md` load?", "what does the model see of my project?", "why is this
tool not offered?" without paying for a turn or reading a server's logs.

It is the request `atelier --print "<the same prompt>"` would send from the
same directory, built by the code the agent loop itself runs rather than by
a description of it, so the two cannot disagree. Specifically:

- The body is in the format of the backend in use: chat completions
  (`messages`, `tools`) for an OpenAI-compatible endpoint, the Responses
  API (`instructions`, `input`, `tools`) when signed in with ChatGPT.
- [Hooks](hooks.md) that shape a prompt run as they would: `session_start`
  and `user_prompt` (their context is part of what is sent; a `user_prompt`
  hook that blocks the prompt makes the command fail with its reason).
  No tool runs, no model is called, and no session is saved.
- No credential is in the output: the API key travels in a request header,
  which this does not print.
- MCP tools are not listed, as in `--print`: headless runs do not connect
  the configured MCP servers.

It only shows the first request of a turn. Later ones are that request plus
the conversation so far; `ATELIER_DEBUG=1` prints every request body to
stderr as it is sent, when you need those.

With [Claude](claude.md) and [Codex](codex.md), the CLI assembles the
request, so `debug prompt` is unavailable.

Exit status: 0, or 1 when the request could not be built (a blocking hook,
a CLI backend), 2 for a usage error.

## A session that is still running

At a terminal, atelier runs a directory's session in a
[background process](sessions.md#a-session-in-the-background), and leaving
the terminal does not end it. That is the design, and these are the
questions it raises.

| | |
|---|---|
| Which sessions are running? | `atelier manager list` from any directory (kind `managed` is a background session), or `atelier coordinator status` |
| How do I end one? | `atelier` in its directory, then `/stop`. From [Manager](manager.md), **x** closes one that is idle with no terminal on it |
| It does not answer | `atelier` in its directory waits up to 30 seconds for a background session that takes no terminal — one that is still starting, or stopping — and then asks. **Take over** (or `atelier --take-over`) stops it, by signal if it must, with what it left running, and continues the conversation in a new session |
| I quit and my jobs are still running | `/quit` and Ctrl-D leave; the session and what it runs go on. `/stop` ends them |
| It ignores a flag or a variable I set | A session has the flags and the environment of the terminal that started it. A terminal that joins it says so when it was given `--mode`, `--claude`, `--codex` or `--local` (`applies to a session that starts, not to this one`). Change it from inside (`/mode`, `/model`), or `/stop` it and start again |
| It is an older version than the one installed | A running session goes on as the program it was started as, and says so at its terminals once the one on disk is another (`atelier 0.9.0 is installed, and this session runs 0.8.2`). `/restart` at a terminal on it starts it again on the installed one, in the same conversation, and the terminals come back to it by themselves; `/restart --force` when a turn or a job is running. See [When atelier is updated under it](sessions.md#when-atelier-is-updated-under-it) |
| `/restart` said the session is restarting, and then `the session did not come back` | The new process did not start, or could not open the conversation: the lines above say what it said. Nothing is running; `atelier --continue` starts the session in the conversation it held |
| A message printed at startup is gone | What a session says as it starts is printed at the terminal that started it, above the interface; a later terminal is shown the conversation, not the start. The exception is a session Manager started, whose start is shown to the first terminal that opens it |
| It will not start | The terminal prints the reason the session's own process gave, and nothing is left running. `atelier --foreground` runs the same session in the terminal's process, with everything it prints in front of you |
| It ended when I logged out | Not atelier's doing: a system set up to end a user's processes at logout ended it. See [It ended when I logged out](#it-ended-when-i-logged-out) for how to tell and what to do |
| I want the session to end with the terminal | `atelier --foreground`, or `ATELIER_FOREGROUND=1` in your shell's profile |
| `no background session can be started here (…)` | The [coordinator](coordinator.md) could not be reached or started, for the reason in brackets. The session runs in the terminal's own process and ends with it. `atelier doctor` has a `coordinator` line |
| A `host-….log` file in the coordinator's directory | What a session's process wrote while it started, kept until the terminal that started it has shown it. One whose terminal was killed in that moment stays until the next session starts on the machine, and can be deleted |

### It ended when I logged out

atelier does not end a background session when its terminal goes away. The
session's process is the leader of a session of its own (`setsid`), with no
controlling terminal: closing the terminal, a dropped SSH connection, the
shell exiting, a hangup sent to everything the terminal ran — none of that
reaches it, and it goes on.

What ends it is a system that ends a user's processes at logout: the login
manager (systemd's, or elogind) with `KillUserProcesses=yes`. When the
login the session was started from ends — that SSH connection, that console
login, that desktop session — every process started from it is terminated.
The rule goes by the login's control group, which a process does not leave
by putting itself in the background, in another process group or in another
session: `nohup`, `disown`, `setsid`, `tmux` and `screen` do not get around
it, and neither does atelier. The session's process is ended like the rest,
in the middle of whatever it was doing: nothing is said, what it was
running is ended with it, and the saved conversation is the one of its last
finished turn.

**How to tell**

- Whether the rule is on:

  ```sh
  busctl get-property org.freedesktop.login1 /org/freedesktop/login1 \
      org.freedesktop.login1.Manager KillUserProcesses
  ```

  `b true` means it is. It is set in `/etc/systemd/logind.conf` and the
  files of `logind.conf.d/` (`/etc/elogind/logind.conf` with elogind),
  where `KillExcludeUsers=` and `KillOnlyUsers=` spare or single out users;
  `logind.conf(5)` describes all three. The login managers' own default is
  on; many distributions build them with it off.
- Which login manager it is: the first line of `loginctl --version`
  (`systemd 255 …`, `elogind 255 …`). What to do differs.
- Whether a session that is running belongs to a login: `cat
  /proc/PID/cgroup`, with the pid `atelier manager list` shows. With
  systemd, a path ending in `session-12.scope` is a login's, and one under
  `user@1000.service` is your user manager's, which no logout ends for as
  long as the manager runs. With elogind the path is the login's number
  (`0::/12`), and there is no other place to be.
- That it happened: after logging in again, `atelier manager list` no
  longer has the session though nobody stopped it, and `atelier` in the
  directory starts a new one without a word about the last — a session that
  [ended by itself](sessions.md#when-it-ends-by-itself) is announced, one
  that was ended from outside is not.

**What to do**, any one of:

- **With systemd, start the session outside the login**, in two steps:

  ```sh
  loginctl enable-linger                # once
  systemd-run --user --scope atelier    # in the project's directory
  ```

  `systemd-run --user --scope` starts atelier, and so the background
  process it starts the session in, under your user manager
  (`user@UID.service`) instead of under the login. `enable-linger` keeps
  that manager — and `/run/user/UID`, where atelier's sockets are — after
  your last logout; without it the manager ends with your last login and
  takes the session with it. Lingering also starts your user manager at
  boot. Only the start that creates the session matters: `atelier` in the
  directory comes back to it from any login as usual, and `/restart` leaves
  it where it is. A session [Manager](manager.md) started is where Manager
  was started: start Manager the same way.
- **With elogind, `loginctl enable-linger`**, once, and nothing else:
  elogind does not end the processes of a user who lingers, and has no
  `systemd-run`.
- **Have the rule changed**, by whoever administers the machine:
  `KillUserProcesses=no`, or your name in `KillExcludeUsers=`, in
  `logind.conf`, read when the login manager starts.
- **Nothing**, if all you need is the conversation: `atelier --continue`
  picks it up from its last finished turn.

`loginctl show-user "$USER" --property=Linger` says whether you linger, and
`loginctl disable-linger` turns it off.

**With the rule off**, none of this is needed: the session goes on after
you log out, and `atelier` in its directory comes back to it at your next
login. One thing still depends on the login manager. The session's socket
and the [coordinator](coordinator.md)'s are in your runtime directory
(`$XDG_RUNTIME_DIR`: `/run/user/UID`). systemd keeps that directory for as
long as a process of one of your logins is left, the session's included.
elogind removes it some seconds after your last login has ended, whatever
is still running, unless you linger. The session then goes on, with what
it runs, and nothing can reach it — which changes little while you are
logged out. At your next login the directory is made again, and within a
couple of seconds the session has put its socket back and claimed its
directory again: `atelier` there comes back to it, in its conversation.
`loginctl enable-linger` keeps the directory, and none of this happens.

No session comes back after a reboot.

## Files atelier leaves on disk

atelier puts nothing of its own in the project and nothing in the temporary
directory. What it writes for itself is in four directories of yours;
[sessions.md](sessions.md#where-atelier-keeps-a-projects-state) has what is
in the first two.

| | |
|---|---|
| `~/.local/state/atelier/` (`$XDG_STATE_HOME/atelier`, `ATELIER_STATE_DIR`) | What it keeps: one directory per project under `projects/`, and `tmp/` for what a VM worker stages |
| `$XDG_RUNTIME_DIR/atelier/` (else the directory above; `ATELIER_COORDINATOR_DIR`) | What lives as long as a session at most: the coordinator's socket, lock and log, each session's socket, and `tmp/` for the sockets of the Claude and Codex relays and the status files of sandboxed commands |
| `~/.local/share/atelier/` (`$XDG_DATA_HOME/atelier`) | What it downloaded: the sandbox's root image, the oxinfer program |
| `~/.config/atelier/` (`$XDG_CONFIG_HOME/atelier`) | Yours: `atelier.toml`, and the credentials of the accounts you signed in to ([configuration.md](configuration.md)) |

| | |
|---|---|
| A directory under `tmp/` whose session is gone | A session removes its own when it is done with it. One that was killed, or lost power, could not: the next session that starts, in any directory, removes every one nobody holds. It can also be deleted by hand once no atelier runs |
| A `serve-<port>.token` whose listener is gone | A listener runs until it is killed, so it leaves its token file, which holds a token nothing accepts any more. The next `atelier serve --listen` that writes a token removes those whose port nothing listens on |
| Is a directory under `tmp/` in use? | Its process holds a lock on it for as long as it lives. `flock -n <directory> true` succeeds on one nobody holds, and fails on one in use |
| `atelier-<pid>-…`, `atelier-worker-…` or `atelier-sandbox-….status` in `/tmp` | Left by a version from before atelier stopped using the temporary directory, when a session was killed. No session removes them: `rm -rf /tmp/atelier-[0-9]*-???????? /tmp/atelier-worker-* /tmp/atelier-sandbox-*.status` once no such version runs |
| `/tmp/atelier-<uid>/` | Only for an account with neither a usable `HOME` nor `XDG_RUNTIME_DIR`: there is nowhere else. It holds the same `tmp/`, and is used only if it is yours and mode `0700`. When it is not, what needed a file there fails with an error that names the directory to remove |
| `/tmp/atelier-tests/` | Not the program: the test suite's directory (`cargo test`), one subdirectory per running test process, removed as each exits. One that stayed after a run was killed goes with the next run |
