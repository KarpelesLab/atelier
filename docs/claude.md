# Claude backend

Atelier detects Claude Code on `PATH` or at `~/.local/bin/claude`. Set
`ATELIER_CLAUDE_BIN` to use another path. Choose `claude` in `/config` or
set `backend = "claude"` under `[defaults]` to make it the
[main AI](configuration.md#main-ai) when both CLIs are installed.

```sh
atelier doctor --offline
atelier
ATELIER_MODEL=sonnet atelier
atelier --continue
atelier -p "explain src/main.rs"
```

Claude Code uses its own login and calls its own models. It can launch
[Codex workers](workers.md#choosing-a-worker) with `"agent":"codex"`.

## How it works

atelier launches the unmodified `claude` binary in headless stream-json mode
(`src/claude/mod.rs`):

```
claude -p --input-format stream-json --output-format stream-json --verbose \
       --include-partial-messages --permission-prompt-tool stdio \
       --append-system-prompt <...> [--model M] [--resume ID] [--mcp-config JSON]
```

One process serves the whole conversation. Each turn is written to its stdin
as a JSON line (tagged with a `uuid`, whose `command_lifecycle` events mark
when that turn is done), and its events are rendered through the normal
interface:

| CLI event | atelier |
|-----------|---------|
| `stream_event` text / thinking deltas | streamed answer / dimmed reasoning |
| `assistant` message `tool_use` blocks | `⚙ tool args` |
| `user` message `tool_result` blocks | `✓` / `✗ result` |
| the same from inside a subagent (`parent_tool_use_id` set) | dimmed `  ⤷ tool args` / `  ⤷ ✗ tool: error` lines (see [Subagents](#subagents)) |
| `control_request` `can_use_tool` | the usual approval prompt (`⚠` risk signals for `Bash`) |
| `result` | end of turn, token usage |

**What Claude Code owns:** authentication, the model, the agent loop, its
built-in tools, its permission rules (`~/.claude/settings.json`, project
`.claude/`), compaction, and the conversation itself (stored by Claude Code;
Atelier keeps identifiers and checkpoint metadata in the project’s
[state directory](sessions.md#where-atelier-keeps-a-projects-state)).

**What atelier adds:**

- **The interface.** Same TUI/REPL/`--print` as the OpenAI backend.
- **Its own tools, in place of claude's.** atelier's built-in tools
  (project-confined file tools with read-before-edit tracking,
  `apply_patch`, the sandboxed `node` runtime, `bash`, …) are offered to
  claude as the `mcp__atelier__*` MCP server, and **claude's overlapping
  built-ins are switched off** (see [Tools](#tools)). They run *in the atelier process*, with its
  approval policy: confined tools run without asking, `bash` and other
  unconfined tools ask through atelier's prompt (claude is told to allow the
  server wholesale, so nothing is asked twice). They show under their atelier
  names (`⚙ read …`). See [How atelier's tools reach claude](#how-ateliers-tools-reach-claude).
- **MCP servers.** Everything in `atelier.toml` (`[[mcp]]`, `[[mcp_http]]`)
  is passed via `--mcp-config` instead of being connected by atelier.
  `/mcp add`/`remove` relaunch claude on the next message, resuming the same
  session.
- **Per-turn context.** atelier's context providers (git status, diff,
  layout, diagnostics) are prepended to each message in an
  `<atelier-context>` block, deduplicated across turns.
- **Instruction files.** atelier's own
  [instruction files](configuration.md#instruction-files) travel the same
  way: sent with the first message and again only when one changes. A
  subdirectory's file comes with the result of the first atelier tool call
  under it. (claude also loads `CLAUDE.md` by itself, as it always does.)

## Tools

If you're using atelier you expect atelier's tools, so by default claude's
own versions are switched off (`--disallowedTools`) and atelier's replace
them; the system prompt tells claude which is which:

| claude built-in | atelier replacement |
|---|---|
| `Read` | `read` — text, images, PDFs (text via `oxideav-pdf`), notebooks; outside the project with approval |
| `Write`, `Edit`, `MultiEdit` | `write`, `edit`, `multiedit`, `apply_patch` |
| `NotebookEdit` | `notebook_edit` |
| `Bash` | `bash` (`background: true` for long-running commands) |
| `Monitor`, `BashOutput`, `KillShell` | `bash_output` (`wait_ms`, `until`), `bash_kill` |
| `Glob`, `Grep`, `LS` | `glob`, `grep`, `ls`, `tree`; and `symbols` for code navigation, which replaces nothing of claude's |
| `WebFetch` | `web_fetch` (HTML → text, paged) |
| `TodoWrite` | `todo` |
| `AskUserQuestion` | `ask` (printed as numbered lines, answered on the input line) |

atelier's own [`task` tool](agents.md) is not offered: claude runs the loop
and brings its own subagents.

Everything without an atelier counterpart stays: subagents (`Agent`/`Task`),
`WebSearch`, `LSP`, plan mode, skills, worktrees, cron, …
Subagents get the same set (atelier's tools included). atelier's tools are
marked to load up front (`anthropic/alwaysLoad`), not deferred behind
`ToolSearch`.

`ATELIER_CLAUDE_BUILTINS=keep` leaves claude's built-ins on, next to
atelier's. If atelier's tools can't be offered (no Unix sockets, or an MCP
server already named `atelier`), claude's are never switched off.

### A session with a role

A session that is not a coding session — the
[Manager agent](manager.md#the-manager-agent) is the one there is — has a
system prompt and a tool set of its own, and claude is launched for it
accordingly:

- Its role is claude's system prompt (`--system-prompt`), in place of
  claude's own and of what atelier adds for a coding session, which names
  tools this session does not have. The role is followed by a note that its
  tools are those of the `atelier` server and what the
  `<atelier-context>` block is.
- None of claude's built-in tools are offered (`--tools ""`), whatever
  `ATELIER_CLAUDE_BUILTINS` says, and no MCP server but atelier's relay is
  loaded (`--strict-mcp-config`): the session works with the tools of its
  role and no others. Where atelier's tools cannot be offered, it has no
  tools.
- A tool of claude's own that asks leave to run all the same is refused.

Its conversation is kept and resumed like any other.

## How atelier's tools reach claude

claude can only use extra tools from MCP servers it launches itself, while
atelier's tools need the live session (project root, read tracking, approval
prompt, "always allow" list). So the server claude launches is a relay:

```
claude ──stdio MCP──▶ atelier mcp-serve <socket> ──Unix socket──▶ atelier (your session)
```

atelier listens on a socket in a private (0700) directory of its own, in
your [runtime directory](sessions.md#short-lived-files), and
passes the relay a random token through the `--mcp-config` entry's
environment; connections without it are dropped. The relay only pipes bytes.
The session answers `initialize`/`tools/list` itself and runs each
`tools/call` in its event loop — during a turn, or while idle (a background
subagent using atelier's tools) — prompting through the normal interface.

The server is named `atelier`; if `atelier.toml` already configures an MCP
server by that name, atelier's tools aren't offered. Unix only.

## Typing while claude works

A message typed while a turn runs joins that turn: claude takes it at its
next step, after the running tool calls return (as in its own TUI), and the
transcript shows it there. atelier holds it until a tool call is running,
since that is when claude can take it; until then Ctrl-C can still drop it.
Once claude has it, a Ctrl-C stop delivers it along with the stop message.
A message typed after the last tool call runs as the next turn. Slash
commands always wait for the turn to end.

## Subagents

What claude's subagents (`Agent`/`Task`) do shows under the call that
started them, as dimmed activity lines, the way atelier's own
[subagents](agents.md) show:

```
⚙ Agent {"description":"probe", …}
  ⤷ bash echo one
  ⤷ ✗ read: error: failed to read "/nope": No such file or directory
✓ Agent: …
```

Each tool call the subagent makes is a line, and so is each call that
failed (with the first line of its error); what it writes and thinks is
not streamed into the answer — its final report comes back as the `Agent`
call's result, as usual. When several subagents run at once, or the one
reporting runs in the background (its call returned long ago), each line
starts with the `description` its `Agent` call gave: `  ⤷ later · bash
sleep 2`. A background subagent's lines arrive whenever it works, at the
prompt too; one that reports while the answer is streaming waits for the
end of the current line rather than cutting it in two.

## Models

`/models` lists the models claude offers, as claude itself reports them
(its `initialize` control request — launching claude first if no message
has been sent yet): its aliases (`default`, `opus`, `sonnet`, `haiku`) and
whatever else your account has, each with claude's description, the one in
use marked `*`, and, once a turn has run, the model actually serving
(`serving: claude-sonnet-5-5`). If claude can't be asked, the aliases every
version takes are listed instead.

`/model <name>` (anything `claude --model` takes) relaunches claude with
`--model <name>` before the next message, resuming the same conversation —
or, while background tasks run, once they finish. `ATELIER_MODEL` sets the
model to start with.

`/effort high` changes the reasoning level using Claude Code's
[`--effort` option](https://code.claude.com/docs/en/cli-reference).
It follows the same restart rules as a model change. Use `/effort` to
show the current override and `/effort off` to leave the choice to Claude.
The CLI accepts `low`, `medium`, `high`, `xhigh` and `max`. Available levels
depend on the model. Use `/model sonnet#high` to change both settings
together. `ATELIER_EFFORT` sets the starting level and takes precedence over
a suffix in `ATELIER_MODEL`.

## When a background job ends

claude's own background shells are switched off with its `Bash`. atelier's
`bash` with `background: true` stands in for them, and a job that ends
tells claude, as one of its own would:

- **During a turn** the [notice](tools.md#bash) is handed to claude the way
  a message you type mid-turn is — while a tool is running, for delivery at
  the turn's next step. (atelier's tools can't push a notification into
  claude's turn any other way.)
- **While the session is idle**, atelier starts a turn for it. You see the
  job's line and the reason the turn starts,

  ```
  ⚙ job 3 finished (exit 0, 42s): cargo test
  ⏰ a turn for what ended in the background (1 of 5 without you)
  ```

  and claude is sent the notice, followed by a line saying that nobody
  typed this prompt and that it should carry on with whatever was waiting
  for the job, then stop.

That turn is an ordinary one: it runs under the session's
[mode](permissions.md#modes) and permission rules, your `user_prompt` and
`turn_end` [hooks](hooks.md) apply to it, and a [goal](goals.md) that is
set is pursued in it. **Nothing is approved because the turn started by
itself**: a call you have not allowed waits at the approval prompt for
you.

What bounds it is what bounds an instance [woken by
another](coordinator.md#waking-an-idle-instance), with which it shares its
count:

- **Never under your fingers.** With text on the input line, the turn
  waits until the line is empty. If you send the line instead, your prompt
  carries the notice and no turn of atelier's follows. (The line REPL —
  what atelier is when its input is not a terminal — cannot see a
  half-typed line, and does not wait.)
- **One turn at a time.** A wake or a [`/loop`](loops.md) run that is due
  at the same moment goes first and carries the notice; no second turn is
  started for it.
- **A cap.** A turn started for a job may start the job whose end starts
  the next, so at most `wake_max` turns
  ([`[coordinator]`](configuration.md#coordinator), default 5) start
  without you typing anything. Past that a line says so (`⏰ 5 turns
  started without you: what ended is told with your next prompt`) and the
  notice waits for your prompt, as it always does under atelier's own
  loop. Typing anything — a prompt, a command — resets the count.

Where nothing sits at a prompt, nothing starts: `--print` runs its prompt
and exits, and under [`atelier serve`](protocol.md) the client is told of
the end (`event/idle`) and the notice goes with its next prompt.

## Stopping a turn, and background agents

**Background work is never killed unless you explicitly ask.** Background
subagents and shells live inside the `claude` process, and claude's own
`interrupt` request stops them along with the turn (as its TUI does on
Ctrl-C). So atelier never sends a plain interrupt:

- **Ctrl-C** (on an empty input with nothing queued) *preempts* the turn: it
  queues a short stop message and asks claude to deliver it now
  (`interrupt` with `send_now`). The running turn ends the way it would for
  a newly typed message, claude replies with one line, and background work
  carries on.
- When background work finishes, claude reports back in a turn of its own;
  atelier shows it as it arrives, even while idle at the prompt.
- Anything that would end the `claude` process waits for, or asks about,
  running background tasks: `/new` needs `/new force`; quitting a session
  that runs in the terminal's own process (`/quit`, Ctrl-D with
  `--foreground`) has to be repeated — leaving one that runs in the
  background ends nothing, and `/stop` ends it without asking twice; an `/mcp` change applies once they finish;
  `--print` and piped input wait for them before exiting. The process is
  only relaunched after an error if it actually died.

`cargo test live_ -- --ignored` checks the Ctrl-C property, mid-turn
messages, subagent activity (in the turn and from the background) and
`/models` against the real CLI, and `cargo test --test claude_live -- --ignored` checks atelier's
tools through the relay and as replacements — reading, images, background
jobs, approval policy (both run a few cheap Haiku turns on your account).

Both were last run on 2026-11-18, against Claude Code 2.1.326 on Linux:
their eight tests passed. A separate check with Claude Code 2.1.346 and a
local mock Messages API verified the reasoning effort and read-only
review tool list without a login.

## Permissions

In [delegate mode](workers.md), Atelier disables the main Claude process's
native tools and limits it to the Atelier relay. This also applies when
`ATELIER_CLAUDE_BUILTINS=keep` is set. A Claude worker launched by
`vm_task` runs with its own native tools inside Azusa.

[`atelier review`](headless.md#atelier-review) starts a fresh Claude Code
process with `--restricted`, `--tools ""`, `--strict-mcp-config`,
`--disable-slash-commands` and `--no-session-persistence`. Only the
read-only Atelier relay is supplied. Claude's restricted mode omits
ordinary user and project settings. Use a CLI version that supports
these flags.

atelier's own tools run under atelier's [permission rules and
mode](permissions.md) on this backend as on the other.

For claude's built-in tools, claude only asks when its own permission rules
say a call needs approval. Those requests are answered by the same rules
and mode: claude's tool is mapped to the atelier tool that does the same
thing (`Bash` → `bash`, `Edit` → `edit`, `Read` → `read`, `WebFetch` →
`web_fetch`, …; anything else goes by its lower-cased name — see the
[table](permissions.md#the-claude-backend)), a `deny` rule refuses it, an
`allow` rule lets it run without a prompt, `plan` mode refuses what can
modify, and only what is left comes to atelier's prompt. "Always" saves an
atelier rule in `atelier.toml`; claude's own settings are left alone.
`ATELIER_APPROVE=all` (the `yolo` mode) allows every request no `deny` rule
refuses. In `--print` mode without it, requests no rule allows are denied
(nobody is there to answer).

The [approval reviewer](permissions.md#the-approval-reviewer) works on this
backend for both kinds of tools, with one condition: claude calls its own
models and atelier has no endpoint of its own here, so the reviewer needs a
model on a configured `[[provider]]` (`[permissions.reviewer] model =
"provider/model"`, or `[models] review`). Without one it is off, and says so
once. It is told your prompt, not claude's last message.

Calls that claude's own configuration already allows never become a
request, so atelier's rules and modes do not see them — this matters with
`ATELIER_CLAUDE_BUILTINS=keep`.

## Limitations (for now)

- atelier's tools can't push notifications into claude's turn. The notice of
  a finished `bash` background job is therefore [handed to claude as a
  message](#when-a-background-job-ends): in the running turn, at its next
  step, or in a turn atelier starts for it. Under `atelier serve` no such
  turn is started, and the notice waits for the client's next prompt.
- Ctrl-C while claude is still on a *queued* message (behind a turn it
  started itself) stops that turn, and the queued message then runs.
- Providers, `[models]` roles and custom request variants don't apply to
  Claude's model requests. See [usage and cost](configuration.md#usage-and-cost-price-atelier-stats-usage)
  for how Atelier records Claude's reports.

## Terms of use

atelier never handles Claude credentials or offers a sign-in: `claude`
authenticates however you configured it, and requests go from your `claude`
process to Anthropic. Using an API key (`ANTHROPIC_API_KEY`) with Claude Code
is unambiguous. For use with a Claude subscription, review Anthropic's
current terms ([Claude Code legal and compliance](https://code.claude.com/docs/en/legal-and-compliance))
for your situation.
