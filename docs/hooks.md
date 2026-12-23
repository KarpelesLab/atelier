# Hooks

A hook is a shell command atelier runs when something happens in a session:
before a tool call, after one, when you submit a prompt, when the agent
stops, when a subagent starts or ends. A hook can just watch (log, notify),
and for some events it can decide: refuse a tool call, rewrite its
arguments, answer an approval prompt, add context for the model, send the
agent back to work, or keep a subagent from starting.

Formatting after an edit, protecting a path, and a notification when a turn
ends are not features of atelier — they are hooks, [shown below](#examples).

## Configuring

Hooks are `[[hooks]]` tables in `atelier.toml`:

```toml
[[hooks]]
event = "post_tool"            # which event (see the table below)
match = "edit|write|multiedit" # optional: regex on the tool name
command = "rustfmt --edition 2024 \"$ATELIER_FILE\""
timeout_secs = 30              # optional, default 60
```

| Field | Type | Meaning |
|-------|------|---------|
| `event` | string | One of the [events](#events) |
| `match` | string | A regex the **whole** tool name must match (`edit` does not match `multiedit`; write `edit\|multiedit` or `.*edit`). For the tool events (`pre_tool`, `post_tool`, `permission_request`); without it the hook runs for every tool. On `subagent_start` and `subagent_stop` it is tried on the agent's name instead (`explore`, `general\|test-fixer`). Ignored on the other events |
| `command` | string | Run with `sh -c`, in the project root — on your machine, except a project's hook while the [sandbox](sandbox.md#project-hooks) is on, which runs in its guest |
| `timeout_secs` | integer | The command — and everything it started — is killed after this long (default 60) |

Hooks can come from these files.

| File | Hooks in it |
|------|-------------|
| `<project>/atelier.toml` | the project's: run only once [you have trusted the project](#trust) |
| `$XDG_CONFIG_HOME/atelier/atelier.toml`, else `~/.config/atelier/atelier.toml` | yours, for every project: always run |
| [Native plugin](plugins.md#enabling-code) `atelier.toml` | run on the host for every project once you enable that installation |

Several hooks on one event run in order, yours first, then enabled plugins
in plugin ID order, then the project's. Each file keeps the order written.
Hooks are read when atelier starts. Edits take effect at the next start.

An entry atelier can't use — an unknown event, a `match` that isn't a valid
regex — is skipped with a warning at startup; the others still load.

**With the [sandbox](sandbox.md) on, the project's hooks run in its guest**
and yours on the host. A project hook then has the image's programs and
environment rather than your machine's, the project and nothing else of your
files, and no network beyond `[sandbox] network`; it is told about the event
and answers the same way. A hook that needs your machine — a notifier, a
formatter only you have installed — belongs in your own file. If the sandbox
is on but cannot run, project hooks do not run at all, with a notice saying
so. [Project hooks in the sandbox](sandbox.md#project-hooks) has the
details.

## Trust

Hooks are arbitrary commands, and a project's `atelier.toml` can arrive with
a repository you just cloned. So **project hooks do not run until you have
trusted the project** — one decision that covers its hooks together with
everything else in the file that runs commands or grants access (MCP
servers, checkers, providers, allow rules). [Project trust](trust.md) has
the whole of it; for hooks it means:

- When an interactive session starts in a project you haven't trusted — or
  whose gated settings changed since you did — atelier lists them, hooks
  included, and runs none of the project's hooks. Read them, then type
  `/trust`.
- The decision is a SHA-256 over those settings (for a hook: event, `match`,
  command and timeout, in order), stored per project path in
  `$XDG_STATE_HOME/atelier/trust.json` (else `~/.local/state/atelier/`) —
  outside the project, so neither the repository nor the agent (whose file
  tools are confined to the project) can approve anything.
- Any change to the set — a `git pull` that edits a command, the agent
  editing `atelier.toml` — makes the project untrusted again at the next
  start.
- A headless run (`--print`) never asks. In an untrusted project the hooks
  are skipped, with one notice on stderr, unless `ATELIER_TRUST_PROJECT=1`
  (the project's settings, all of them) or `ATELIER_TRUST_HOOKS=1` (its hooks
  alone) is set — either runs them whatever they are, so set it only where
  you control the checkout (CI on your own repository).
- Hooks you approved with `/hooks trust` before the rest was gated keep
  running as long as they are unchanged; if the project configures other
  gated settings, those wait for `/trust`.

Hooks in your user-global file are yours and need no approval.

| Command | Does |
|---------|------|
| `/hooks` | lists every hook, where it comes from (`user`, `project`), and whether the project's are trusted |
| `/hooks trust` | the same as `/trust`: shows what the project's file asks for and accepts it as it is now. Hooks run from then on (`session_start` hooks: from the next session) |

## What a hook receives

**stdin** — one JSON object:

```json
{
  "event": "pre_tool",
  "cwd": "/home/you/project",
  "session": { "backend": "openai", "model": "qwen3-coder:30b" },
  "tool": "write",
  "arguments": { "path": "src/main.rs", "content": "…" }
}
```

`event`, `cwd` (the project root) and `session` (`backend` is `openai`,
`chatgpt` or `claude`) are always there; the rest depends on the event.

**Environment**, for hooks that don't want to parse JSON:

| Variable | Set to |
|----------|--------|
| `ATELIER_EVENT` | the event name |
| `ATELIER_PROJECT` | the project root |
| `ATELIER_TOOL` | the tool's name (tool events) |
| `ATELIER_AGENT` | the agent's name (`subagent_start`, `subagent_stop`) |
| `ATELIER_FILE` | the file the tool call names — its `path` argument — as an absolute path with `.`/`..` resolved. Unset for tools that take no path (`bash`, `apply_patch`, …) |

## How a hook answers

| Exit status | stdout | Meaning |
|-------------|--------|---------|
| 0 | empty | carry on |
| 0 | a JSON object | a decision — see the fields below |
| 0 | other text | context, for the events that take context; ignored by the others |
| 2 | — | **block**, with stderr as the reason (what "block" means per event is in the table below) |
| anything else | — | the hook failed: one notice line for you, and the run continues as if the hook weren't there |

A hook that times out, or exits 0 with stdout that starts with `{` but isn't
valid JSON, or names an unknown `decision`, also counts as failed. A failed
hook never blocks anything: to refuse, exit 2 or say `deny`.

The JSON object may have:

| Field | Meaning |
|-------|---------|
| `decision` | `"deny"` (or `"block"`, the same thing), `"allow"`, or `"continue"` |
| `reason` | why — shown to the model for `deny` and `continue` |
| `context` | text to put in front of the model |
| `arguments` | `pre_tool` only: an object replacing the call's arguments |

An `allow` from a hook spares you the approval prompt; it never overrides a
`deny` [permission rule](permissions.md).

Fields an event doesn't use are ignored. Context reaches the model wrapped in
`<hook-context>…</hook-context>`, so it isn't mistaken for your words or the
tool's own output; it is cut at 16 KiB.

When several hooks answer: contexts are all kept; the first `deny` (or
`continue`, for `turn_end`) ends the chain; a later `deny` overrides an
earlier `allow`; a rewrite of the arguments is what the next hook sees.

## Events

| Event | When | Extra stdin fields | What the hook may do |
|-------|------|--------------------|----------------------|
| `session_start` | atelier has started, before the first prompt | — | add **context** (stdout text or `context`), sent with the first prompt |
| `session_end` | atelier is exiting | — | watch |
| `user_prompt` | you submitted a prompt (headless: each prompt) | `prompt` | **block** it (`deny` or exit 2: the prompt is not sent, the reason is shown as an error); add **context** for this turn |
| `pre_tool` | the model asked for a tool call, before the approval prompt | `tool`, `arguments` | **deny** it (the model gets a tool error with the reason); **`allow`** it, skipping the approval prompt; rewrite its **`arguments`** |
| `post_tool` | a tool call finished | `tool`, `arguments`, `ok`, `output` (cut at 16 KiB) | add **context**, appended to the result the model sees. The call already happened, so exit 2 or `deny` can't undo it: the reason is appended the same way |
| `permission_request` | atelier is about to ask you to approve a call | `tool`, `arguments` | answer for you: **`allow`** or **`deny`** (or exit 2). No decision: you are asked as usual |
| `pre_compact` | older history is about to be summarized | `messages` (how many) | watch |
| `post_compact` | the summary replaced them | `messages` | watch |
| `turn_end` | the model gave its final answer for a prompt | `answer` (cut at 16 KiB), `continues` | **`continue`** (or exit 2): the agent is sent back to work, with the reason as a new user message marked `[turn_end hook]` |
| `subagent_start` | a `task` call is about to start a [subagent](agents.md): the call is well-formed and approved, and nothing has been made for it yet | `agent`, `description`, `prompt` (cut at 16 KiB), `background`, `id`, `isolation`, `process` — see [below](#subagent-events) | **block** it (`deny` or exit 2: the subagent does not start, and the `task` call's result is an error with the reason); add **context**, appended to the subagent's task |
| `subagent_stop` | a subagent has ended: it answered, wrapped up at its step cap, failed, or was stopped | the same, and `status`, `steps`, `report` (cut at 16 KiB), `worktree` | add **context**, appended to the report its parent gets. It has ended, so exit 2 or `deny` can't undo that, and `continue` does not send it back to work: the reason is appended the same way |

Notes on the details:

- **A [command file](commands.md)'s `` !`command` `` lines fire `pre_tool`**
  too, as `bash`, before they run (deny or allow; no `post_tool`).
- **`pre_tool` runs before the approval prompt**, on what the model sent. If
  it rewrites the arguments, the rewritten ones are what you are asked to
  approve and what runs. `allow` skips the whole approval step for that one
  call.
- **A `web_fetch` redirect fires `pre_tool` too**, for each address the
  fetch is sent on to, before it goes there: as `web_fetch`, with the
  arguments of the fetch, `url` the address the redirect names, and
  `redirected_from` the address that answered. A hook that guards fetches
  by address therefore sees every address a fetch reaches, not only the
  first. `deny` ends the fetch with the reason; `allow` spares the prompt
  the redirect would have brought; rewritten `arguments` send it to another
  `url` (`redirected_from` stays what it was). `permission_request` fires
  for a redirect that asks. `post_tool` fires once, for the fetch. See
  [redirects](permissions.md#redirects).
- **`permission_request` only fires when atelier would have asked.** With
  approvals off (`ATELIER_APPROVE=all`, which `--print` implies) or for a
  tool you always allow, there is no request and no hook.
- **`turn_end` can loop**, so it is capped: after 3 continues in a row for
  one prompt, a fourth is refused with a notice and the turn ends. `continues`
  tells the hook how many it has used, so it can give up by itself first. It
  does not fire for a turn you stopped (Ctrl-C), or one that ended in an
  error or at `--max-turns`. In atelier's own loop, model requests made
  after a continue count toward the same `--max-turns`.
- **`session_end`** runs when the session ends normally (`/stop`; `/quit`
  or Ctrl-D where the session runs in the terminal's own process; the end
  of a `--print` run). It does not run when a terminal leaves a session
  that [keeps running in the
  background](sessions.md#a-session-in-the-background), nor if the process
  is killed or could not stop in time.
- A hook runs synchronously: the agent waits for it. Keep hooks fast, or
  start slow work in the background (`… &`) — atelier doesn't wait for
  background processes that outlive the hook.

### Subagent events

`subagent_start` and `subagent_stop` are about one run of a
[subagent](agents.md), and are told what the `task` call said of it:

| Field | Events | Value |
|-------|--------|-------|
| `agent` | both | The agent's name (`explore`, `general`, one of yours). Also in `$ATELIER_AGENT`, and what `match` is tried on |
| `description` | both | The task's description: the few words the transcript shows |
| `prompt` | both | The task as the model wrote it, cut at 16 KiB — without what a `subagent_start` hook added |
| `background` | both | `true` for an agent started [in the background](agents.md#in-the-background), `false` for one the turn waits for |
| `id` | both | A background agent's id (`agent-1`), as `/agents` shows it. Absent in the foreground |
| `isolation` | both | `"worktree"` when it works in a [git worktree of its own](agents.md#worktree-isolation), else `"none"` |
| `process` | both | `true` when it runs [as a process of its own](agents.md#as-a-process) |
| `status` | stop | `done` — it answered; `wrapped-up` — it used up its steps and its answer is the wrap-up report; `failed` — its conversation failed, it crashed, its process died, or it could not be started after all (see below); `stopped` — a background agent that was stopped before it answered |
| `steps` | stop | Model requests it made |
| `report` | stop | What the session that started it is given, cut at 16 KiB: its final message with the footer and, after a worktree, what is in it — or the error |
| `worktree` | stop | The path of its worktree, when it left changes in one. Absent when it had none, or changed nothing and the worktree was removed |

```json
{
  "event": "subagent_stop",
  "cwd": "/home/you/project",
  "session": { "backend": "openai", "model": "qwen3-coder:30b" },
  "agent": "explore",
  "description": "map the parser",
  "prompt": "Find where the parser is and how it is called.",
  "background": true,
  "id": "agent-1",
  "isolation": "none",
  "process": false,
  "status": "done",
  "steps": 6,
  "report": "The parser is in src/syntax.rs …\n\n[explore agent-1: 6 steps · 412 output tokens]"
}
```

- **They are the session's hooks**, fired by the session whose model
  called `task`, in the project root — whatever the subagent is: on a
  thread or in a process of its own (which fires neither itself), in the
  project directory or in a worktree. A subagent's conversation gets no
  `user_prompt` or `turn_end`; its own tool calls do fire `pre_tool`,
  `permission_request` and `post_tool`, like the agent's.
- **The `task` call fires no `pre_tool` or `post_tool`.** These two events
  stand in their place: `subagent_start` after the [permission
  rules](permissions.md) have let `task` through (so `allow` has nothing
  left to decide, and is ignored), `subagent_stop` when there is a report.
  A call that never comes to `subagent_start` — refused by a rule or by
  you, malformed, past a limit — or that a `subagent_start` hook refuses,
  fires no `subagent_stop`.
- **Every start the hooks let through has its stop.** A subagent that
  then cannot be started — there is no worktree to give it, say — fails
  the `task` call, and `subagent_stop` fires for it with `status`
  `failed`, `steps` 0 and the error as `report`. One that crashes midway —
  a fault in atelier, on the subagent's thread — has its stop as well:
  `status` `failed`, the steps it had taken, and a `report` that opens
  `error: the subagent crashed`.
- **Several `task` calls in one step** fire `subagent_start` one after the
  other, in call order. Their `subagent_stop` hooks run as each subagent
  ends, possibly at the same time.
- **Context from `subagent_start`** is added to the end of the subagent's
  task, in a `<hook-context>` block; the transcript and the approval
  reviewer still see the task as the model wrote it.
- **`subagent_stop` fires when the subagent ends**, not when its report is
  read: for a background agent that can be while you are typing, or
  several turns later. Its context is part of the report, wherever that
  goes — the `task` call's result, or the background agent's notice. The
  project's hooks run if the project is trusted at that moment.
- A notice about a `subagent_stop` hook (it failed, it timed out) is a line
  of the subagent's activity; one about a `subagent_start` hook is shown
  like any other hook's.

### With the Claude backend

With [`--claude`](claude.md) the Claude Code CLI runs the loop, and atelier
sees only part of it:

| Event | Claude backend |
|-------|----------------|
| `session_start`, `session_end`, `user_prompt`, `turn_end` | fire as above (`turn_end` gets the text of claude's final result; a `continue` is sent to claude as the next user message) |
| `pre_tool`, `post_tool`, `permission_request` | fire for **atelier's tools** called by claude (the default setup, where they replace claude's own). Not for claude's built-in tools (`ATELIER_CLAUDE_BUILTINS=keep`), subagents' internals, or the MCP servers claude connects itself — use Claude Code's own hooks for those |
| `pre_compact`, `post_compact` | never: claude compacts its own context |
| `subagent_start`, `subagent_stop` | never: `task` belongs to atelier's own loop, and claude starts its subagents itself — use Claude Code's own hooks for those |

## Examples

### Format after an edit

```toml
[[hooks]]
event = "post_tool"
match = "edit|write|multiedit"
timeout_secs = 30
command = '''
case "$ATELIER_FILE" in *.rs) ;; *) exit 0 ;; esac
before=$(cksum < "$ATELIER_FILE")
out=$(rustfmt --edition 2024 "$ATELIER_FILE" 2>&1) || { echo "rustfmt failed: $out"; exit 0; }
[ "$before" = "$(cksum < "$ATELIER_FILE")" ] ||
  echo "rustfmt reformatted this file; read it again before editing it further"
'''
```

Silent when there was nothing to do. When the formatter changed the file the
model is told — atelier's edit tools refuse to edit a file that changed
since the model last read it, so it needs to know to re-read. A formatter
error is reported to the model as plain-text context rather than failing the
hook, because the model is the one who can fix the syntax error.

### Block edits to a protected path

```toml
[[hooks]]
event = "pre_tool"
match = "edit|write|multiedit|notebook_edit"
command = '''
case "$ATELIER_FILE" in
  "$ATELIER_PROJECT"/migrations/*|*/.env|*/.env.*)
    echo "$ATELIER_FILE is protected: applied migrations are never edited, and .env is the user's" >&2
    exit 2 ;;
esac
'''
```

Exit 2 denies the call; the model receives
`error: blocked by a pre_tool hook: …/migrations/001.sql is protected: …` as
the tool's result and can change course. This guards the file tools, which
name their target in `path`. `bash` and `apply_patch` can write files too and
set no `ATELIER_FILE`: to cover them, match them as well and inspect
`arguments` on stdin (`jq -r .arguments.command`, `.arguments.patch`) — a
text match on a shell command is a speed bump for an honest model, not a
sandbox.

### Notify when a turn ends

Put this one in your own `~/.config/atelier/atelier.toml`, so it applies
everywhere and needs no approval:

```toml
[[hooks]]
event = "turn_end"
command = "notify-send atelier \"finished in $(basename \"$ATELIER_PROJECT\")\" >/dev/null 2>&1 || true"
```

(On macOS: `osascript -e 'display notification "finished" with title "atelier"'`.)
It prints nothing and exits 0, so it only watches.

### Keep an agent out of the background

```toml
[[hooks]]
event = "subagent_start"
match = "test-fixer"
command = '''
[ "$(jq -r .background)" = true ] || exit 0
echo "test-fixer asks before it edits: start it in the foreground" >&2
exit 2
'''
```

The `task` call fails with
`error: blocked by a subagent_start hook: test-fixer asks before …`, and the
model can start the agent again without `background`.

### Log what subagents did

In your own file, so it covers every project:

```toml
[[hooks]]
event = "subagent_stop"
command = "jq -c '{agent, description, status, steps, worktree}' >> ~/.local/state/atelier-subagents.jsonl"
```

`jq` writes to the file, not to stdout, so the hook adds nothing to the
report.

### Don't stop while the tests fail

```toml
[[hooks]]
event = "turn_end"
timeout_secs = 300
command = '''
[ "$(jq -r .continues)" -ge 2 ] && exit 0      # give up after two rounds
out=$(cargo test --quiet 2>&1) && exit 0
printf '%s' "$out" | tail -n 40 | jq -Rs '{decision: "continue", reason: ("the tests fail:\n" + .)}'
'''
```

The JSON is built with `jq` so the test output is escaped properly; a
hand-assembled string with a stray quote would be invalid JSON, which is a
failed hook, not a `continue`.
