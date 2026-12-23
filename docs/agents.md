# Subagents

In [delegate mode](workers.md), the main agent uses `vm_task` to launch
standalone CLI workers in Azusa. It can [choose Codex or Claude](workers.md#choosing-a-worker)
per task, independently of its own backend. The ordinary `task` tool described below
is available in the other modes on Atelier's own model loop.

A subagent is a second conversation the agent starts for one piece of work:
"find every place the config is read", "fix the flaky test in `net/`". It runs
in a **fresh context** — it sees only the task it was given — uses its own
tools, and hands back one final report. The main conversation pays a
paragraph for what would otherwise have been forty file reads.

The model starts one with the [`task` tool](tools.md#task), naming an
**agent**: a system prompt plus limits (which tools, how many steps, which
model and how hard it thinks). Two are built in; you define more as Markdown
files.

## Built-in agents

| Agent | Tools | For |
|-------|-------|-----|
| `explore` | `read`, `grep`, `glob`, `ls`, `tree`, `symbols`, `web_fetch`, `web_search` | Read-only search: where things are and how they work, reported with `file:line` references. Cannot modify anything |
| `general` | every tool the session has, except `task` | A self-contained multi-step task: research, an isolated change, running and fixing something |

`/agents` lists every agent available, where each is defined, its tools,
its step cap and how many [rules of its own](#rules-of-its-own) it has — and,
below them, the agents [running in the background](#in-the-background).

## Agents as files

An agent is one Markdown file, `<name>.md`, directly in one of:

| Scope | Directory |
|-------|-----------|
| project | `<project>/.atelier/agents/`, then `<project>/.claude/agents/` |
| user-global | `$XDG_CONFIG_HOME/atelier/agents/` (else `~/.config/atelier/agents/`) |

When two agents have the same name the first found in that order is used.
Both scopes take precedence over built-ins, so a project can replace
`explore` by defining `.atelier/agents/explore.md`. [Native plugins](plugins.md#native-plugins)
can supply additional agents in `agents/`. Atelier checks those last, in
plugin ID order. The directories are re-read at every step, so a file you
add or edit applies at once.

### A complete example

`.atelier/agents/test-fixer.md`:

```markdown
---
name: test-fixer
description: Runs the test suite, finds why a test fails and fixes the code (not the test). Use when a test is failing and the cause is not yet known.
model: qwen3-coder:30b
effort: high
tools: read, grep, glob, edit, multiedit, bash, bash_output
max_steps: 30
---

You fix failing tests in this repository.

1. Run the failing test alone first (`cargo test <name> -- --nocapture`) and
   read the whole failure before opening any file.
2. Find the cause in the code under test. Change the test itself only when it
   is the test that is wrong, and say so explicitly.
3. Re-run the test, then the whole suite, before you finish.

End with a report: the cause in one sentence, the files you changed and why,
and the result of the final test run. If you could not fix it, say what you
ruled out.
```

The front matter sits between two `---` lines at the very top (`key: value`
lines, not full YAML); the text after it is the agent's **system prompt**.

| Key | Required | Meaning |
|-----|----------|---------|
| `description` | yes | What the agent does **and when to use it**. It is all the calling model knows about the agent, so it decides whether the agent is ever used |
| `name` | no | One word, at most 64 characters. Default: the file's name without `.md` |
| `model` | no | The model that serves this agent's requests — a model of your endpoint (or of your ChatGPT plan when signed in). Default: the session's model. `inherit` means the same |
| `effort` | no | The [reasoning effort](#reasoning-effort) of this agent's requests, as `/effort` takes it: `off`, `low`, `medium`, `high`, or the name of a `[variant.<name>]` of yours. Default: as its model is addressed. Any other value makes the file invalid |
| `tools` | no | The tools it may call: names, with `*` as a wildcard (`mcp__docs__*`). A comma list, a bracketed one (`[read, grep]`), or `- item` lines. Default: every tool the session has |
| `allow`, `ask`, `deny` | no | [Permission rules of the agent's own](#rules-of-its-own), in the syntax of `[permissions]`, written as lists like `tools`. They are added to the session's rules for the calls this agent makes. A rule that does not parse makes the file invalid |
| `max_steps` | no | Model requests it may make before it is told to wrap up (see below). Default 40 |
| `isolation` | no | `worktree`: every run of this agent works in a [git worktree of its own](#worktree-isolation) instead of the project directory. Default: none. Any other value makes the file invalid |
| `process` | no | `true`: every run of this agent is an [atelier process of its own](#as-a-process), an instance on the coordinator. Default `false`. Any other value makes the file invalid |

Other keys are ignored. A file without a `description` or without a prompt is
skipped; `/agents` says which and why.

**No agent gets `task`**, whatever `tools` says: subagents do not start
subagents.

### Reasoning effort

`effort` names the [variant](configuration.md#variantname--reasoning-effort-and-sampling)
the agent's model is addressed with — the value `/effort` takes in a
session. `low`, `medium` and `high` send `reasoning_effort` with that word;
the name of a `[variant.<name>]` table sends that table's options; `off`
(or `none`) sends none.

It applies to whichever model serves the agent: its own `model`, else
`[models] subagent`, else the session's. A variant that model's address
already carries is replaced, so `model: big#low` with `effort: high` runs
as `big#high`, and an agent on the session's model does not follow
`/effort` once it has an `effort` of its own. Without the key nothing
changes: the model is addressed as written, and an agent on the session's
model thinks as hard as the session does at the moment it starts.

A name that is no variant of your configuration makes the file invalid like
any other mistake in it: `/agents` lists it under `skipped:` with the names
it could have used, [`atelier doctor`](troubleshooting.md) reports it the
same way, the `task` tool does not offer the agent to the model, and a
`task` call that names it all the same is an error result saying why.

Whether a name is a variant depends on your `atelier.toml`, so this is
checked against the configuration, not when the file is read. The `task`
tool goes by the variants the session started with: when you `/trust` a
project during a session and its file defines the variant an agent names,
that agent can be run from then on, and is offered to the model from the
next session.

### `.claude/agents`

Claude Code's agent files are read as they are. Their `tools` name Claude's
tools (`Read`, `WebFetch`, `NotebookEdit`); these are matched to atelier's
(`read`, `web_fetch`, `notebook_edit`) ignoring case and underscores — a name
with no counterpart simply grants nothing. Their `model` (`sonnet`, `opus`,
`inherit`) is ignored: it does not name a model of atelier's endpoint. So is
their `effort`, whose levels are Claude's.

## What a subagent has

| | |
|---|---|
| Conversation | Its own, starting at the task's prompt. Nothing of the parent's conversation, and the parent gets nothing of the child's but the final message |
| System prompt | The agent's, plus the project's instruction files (`AGENTS.md`) — the project's rules apply to it too. Not the per-turn snapshot (git status, diagnostics, layout): what matters of it belongs in the task's prompt |
| Tools | The parent's, filtered to the agent's `tools`. MCP servers are shared, not reconnected (a child that runs [as a process](#as-a-process) connects its own) |
| Files | The same project directory — unless it is [isolated in a worktree](#worktree-isolation) — with its own read tracking: it must read a file before editing it, whatever the parent has read |
| Model | The agent's `model`, else `[models] subagent`, else the session's — addressed with the agent's [`effort`](#reasoning-effort), if it has one |
| Persistence | None. A subagent is never saved or resumed, and the [reviewer](review.md) does not watch it |

Some state is the project's, not the conversation's, and is therefore shared:
the `todo` list, the memory notes, and `bash` background jobs.

## Permissions

A subagent cannot do what its parent could not. Every call it wants to make
is decided by the parent session, under the same [permission
rules](permissions.md) and the same mode — a `deny` holds, an `allow` lets
it through, and anything that would ask you asks you, in the same prompt,
after a line naming the agent:

```
⤷ the subagent general asks to run:
⚠ allow tool 'bash'?  {"command":"cargo test"}
```

"Always" saves the rule for the session and the project as usual. In headless
runs nobody can answer, so such calls are refused unless auto-approve is on —
exactly as for the main agent.

A rule can also govern `task` itself: `deny = ["task"]` switches subagents
off, `ask = ["task"]` asks before each one starts.

An agent started [in the background](#in-the-background) is the exception to
"asks you": nobody is asked on its behalf, and what would ask is denied.

### Rules of its own

An agent's file can hold permission rules for that agent alone, in the
[syntax of `[permissions]`](permissions.md#rules):

```markdown
---
description: Runs the test suite and fixes what fails.
tools: read, grep, glob, edit, bash
allow: bash(cargo test *), bash(cargo check *)
ask: edit(Cargo.toml)
deny:
  - bash(git push *)
  - write(.github/**)
---
```

Each key takes a comma list, a bracketed one or `- item` lines; a comma
inside a rule's parentheses belongs to its pattern. A rule that does not
parse makes the whole file invalid (`/agents` says which rule and why): a
`deny` that cannot be read is never dropped quietly.

**The layering.** The agent's rules are *added* to the session's for the
calls that agent makes, the way a project's rules are added to yours: the
lists are unions. The session's rules stay as they are, and the [usual
order](permissions.md#rules) holds across all of them:

1. A `deny` — the session's or the agent's — refuses the call, in every
   mode, `yolo` included.
2. `plan` and `delegate` mode refuse what they refuse.
3. An `ask` — the session's or the agent's — asks you, even for a call
   that would otherwise run unasked; in `yolo` it runs. In the background,
   where nobody can be asked, it is denied, or judged by the approval
   reviewer when that is on.
4. An `allow` — the session's or the agent's — runs the call.
5. Otherwise the mode's default applies.

So an agent's `deny` and `ask` narrow it below what its parent may do, and
its `allow` spares the prompt for a call the session would have asked about
— which is what lets an agent run its one command [in the
background](#nobody-is-asked). It does nothing else: an agent's `allow`
lifts no `deny` and no `ask` of the session's, and it does not change the
mode. (In `plan` mode a `bash` command runs when an allow rule names it; an
agent's allow rule counts for that as the session's do.)

A call the agent's own `deny` refuses is told so in the agent's name:

```
error: refused by the permission rule `bash(git push *)` of the agent test-fixer (.atelier/agents/test-fixer.md). This agent is not given that: do not retry it in another form — take an approach the rule does not cover, or say in your report what you needed.
```

A search is not refused for what a deny rule names below the directory it
starts from: `grep`, `glob`, `ls` and `tree` [run without those
paths](permissions.md#directory-tools), for an agent as for the session,
and the result says how many were left out and by which rule — the
session's, or the agent's own, named with its file
(`` `grep(private/**)` (the agent test-fixer, .atelier/agents/test-fixer.md) ``).

For an agent [isolated in a worktree](#worktree-isolation), a path pattern
in a rule — one of the agent's own or one of the session's
(`write(.github/**)`) — names that file in its worktree and in the project
directory alike: see [the rules in a worktree](#the-rules-in-a-worktree).

"Always" at a prompt for a subagent's call saves its rule where it always
does, in the project's `atelier.toml`: nothing is ever written to an agent's
file.

**Whose `allow` counts.** `deny` and `ask` always apply, whoever wrote the
file: they only restrict. An `allow` hands out authority, so it counts only
from a file that has it to give:

| The agent's file is | Its `allow` rules |
|---|---|
| yours — the user-global directory | Count, like the allow rules of your own `atelier.toml` |
| the project's — `.atelier/agents/`, `.claude/agents/` | Count once you have [trusted the project](trust.md) with them: each is a gated setting, listed for you to accept like a `[permissions] allow` rule of the project's `atelier.toml`. In an untrusted project they grant nothing |
| a plugin's | Never count. Installing a plugin makes its agents available; it does not let them approve their own calls |

Agent files are re-read at every step, and the agent's own file tools can
write them. So in a trusted project the allow rules that count are the ones
its agent files held when the session started, or when you last ran
`/trust` — not what a file says by now. A rule a file gained since, from a
`git pull` or from the agent editing it, grants nothing until you accept
it: no agent can allow itself a call. (Its `deny` and `ask` rules, and
everything else in the file, do apply at once.)

When some of an agent's allow rules are not in effect, `/agents` says so
under the agent, and so does a line under the agent's start:

```
⤷ test-fixer: fix the parser test
  ⤷ ! 2 allow rules of its file are not in effect: this project is not trusted — /trust
```

## The step cap

Each model request a subagent makes is a step. When it has used `max_steps`
of them without finishing, it gets **one more request with no tools** and the
instruction to stop and report what is done, what is not, and how to
continue. That report is the result — marked as a wrap-up in its footer — so
a task that was too big comes back as a partial answer the parent can act on,
not as an error.

## Several at once

`task` calls that follow one another in a single model step run **at the
same time**, and their results come back in the order they were called.
Calls of other tools stay sequential. Approval prompts from concurrent
subagents are asked one at a time.

Parallel subagents work in the same directory. Reading in parallel is always
safe; two subagents editing the same files will trip over each other (the
stale-edit check catches a file that changed since it was read, it does not
merge). Give parallel writers disjoint files, or a [worktree
each](#worktree-isolation).

## What you see

Scrollback only, no panes. One line when a subagent starts, its tool calls as
dim one-liners while it runs, one line when it ends — never its text or
reasoning, which the main agent summarizes for you:

```
⚙ task {"agent":"explore","prompt":"…","description":"find config readers"}
⤷ explore: find config readers
  ⤷ grep ATELIER_
  ⤷ read src/config.rs
⤶ explore: done (3 steps)
✓ The environment is read in two places: …
```

When several run together they are numbered (`explore#1`, `explore#2`) and
every line says whose it is. Ctrl-C stops the turn and the subagents with it
— the ones the turn is waiting for, not those in the background.

In [headless](headless.md) `stream-json` output these lines are ordinary
`info` events between the `task` call's `tool_start` and `tool_end`.

The tool result the main agent gets is the subagent's final message and a
footer: `[explore: 3 steps · 412 output tokens]`. A subagent's output tokens
are added to the session's count.

A subagent that **crashes** — a fault in atelier itself, not an error from
the model's endpoint — ends as a failed one like any other, and takes
nothing else down with it: you see `⤶ explore: crashed after 2 steps: …`
with what went wrong, the `task` call fails with a result that says so and
that whatever the agent had changed by then stays changed, a worktree of its
own is settled as [when any agent ends](#when-the-agent-ends), and
[`subagent_stop`](#hooks) fires with `status` `failed`. The turn goes on with
that result. In the background the same is the agent's notice.

## In the background

With `background: true`, `task` does not wait. The call returns at once with
an id, and the agent works on while the main agent does — and after its turn
has ended:

```
⚙ task {"agent":"explore","prompt":"…","description":"map the parser","background":true}
⤷ explore agent-1: map the parser (in the background)
✓ started background agent agent-1 (explore). It works on its own from here: …
```

When it ends, its report comes back **as a notification**, the way a finished
[`bash` background job](tools.md#bash) does:

- You see one line: `⤶ explore agent-1: done (7 steps)`.
- The model gets the report in a marked block, followed by a line saying it
  is the harness speaking and not you:

  ```
  <subagent id="agent-1" agent="explore" status="done" steps="7">
  The parser is in src/parse/ …

  [explore agent-1: 7 steps · 412 output tokens]
  </subagent>
  ```

  During a turn it arrives between two steps, like a message you typed
  mid-turn. If the agent ends while the session is idle, **the model is not
  woken**: the block leads your next prompt. Each report is delivered once.

`status` is `done`, `wrapped-up` (it reached its [step cap](#the-step-cap)),
`failed` (the endpoint errored, or the agent crashed) or `stopped`.

### Nobody is asked

A foreground subagent's call that needs approval is put to you while the main
agent waits for it. A background agent has no such moment — a prompt popping
up in the middle of whatever you are typing would be answered by accident —
so **nobody is asked on its behalf**. Its calls are decided by the
[permission rules](permissions.md) and the mode alone:

| The rules and the mode say | In the background |
|---|---|
| run (an `allow` rule, a confined tool, `yolo`) | runs |
| refuse (a `deny` rule, plan mode) | refused, as everywhere |
| **ask** | **denied** — the agent is told it runs in the background with no user to ask, not to retry, and to say in its report what it needed. With the [approval reviewer](permissions.md#the-approval-reviewer) on, its model judges the call first, and only what it leaves open is denied this way |

So a background agent is useful for what your rules already permit: read-only
agents such as `explore`, edits inside the project in the default mode,
commands covered by `allow` rules (`bash(cargo test*)`), or anything in
`yolo`. Without such rules `bash` and MCP tools are simply unavailable to it
— start the agent in the foreground when it needs them. The rules and the
mode are the ones in force **when the agent starts**; `/mode` afterwards does
not reach an agent already running (`/agents stop` does). `permission_request`
hooks are not consulted either: they answer a prompt, and there is none.

**The reviewer's verdicts** on a background agent's calls are reported like
those on the main agent's: the `⚖ reviewer …` line in the terminal, an
[`approval` event](headless.md#events-stream-json) (`event/approval` for a
[protocol](protocol.md) client) where events are read — after a line saying
whose call it was, since no prompt did:

```
⤷ the background agent general agent-1 asked to run:
⚖ reviewer allowed bash (low): runs the project's own test suite
```

The agent does not wait for that. The verdict is given, and acted on, on
the agent's own thread; you are shown it when the session next looks at its
agents — between two steps of a running turn, when a turn ends, at the idle
prompt, or with your next prompt. So it can trail the call it judged, but
it comes before the line that says the agent ended; in `/agents` it is the
agent's activity until its next call. The [audit
log](permissions.md#the-audit-log) has every verdict the moment it is
given. A [headless run](headless.md#background-agents-at-the-end-of-a-run)
that ends with an agent still running stops that agent, and shows what is
left to show before it ends: the verdicts given since its last turn, then
the line saying the agent was stopped. So does a [served
session](protocol.md#shutdown) whose client sends `shutdown`. A client that
just closes its end is not there to be told, and the audit log is where
those verdicts are.

### Listing and stopping

```
› /agents
…
in the background (/agents stop <id> stops one):
  agent-1  explore — map the parser · running 42s · grep fn parse
› /agents stop agent-1
stopping agent-1 (explore) — it ends at its next step and reports where it got to
```

- `/agents stop <id>` is cooperative: the agent finishes the tool call it is
  in, makes no further request, and comes back with `status="stopped"` and
  the last thing it said instead of a report.
- **Ctrl-C** stops the turn in the foreground and never a background agent
  (the same rule as for [claude's background work](claude.md#stopping-a-turn-and-background-agents)).
- **Ending the session** stops them. Leaving a session that runs
  [in the background](sessions.md#a-session-in-the-background) (`/quit`,
  Ctrl-D) does not: they go on with it, and `/stop` ends it and them at
  once, an agent's running command included. Where the session runs in
  the terminal's own process (`--foreground`), quitting is ending: with
  agents running, the first `/quit` (or Ctrl-D) only warns; the second
  goes ahead. atelier then waits a few
  seconds for them to wind down; an agent deep in a long command is left
  behind, and that command is not killed. A [headless](headless.md) run
  ends when its last prompt is answered, and stops what is still running
  then: an agent's report has nobody to go to once the conversation is
  over.
- `/new` does not stop them: a report that arrives afterwards lands in the
  new conversation.

At most 4 background agents run at once (`[agents] max_background` in
[`atelier.toml`](configuration.md#agents)); a `task` call past that is an
error result telling the model to wait or to run the task in the foreground.
Background agents cannot start agents either.

### Two conversations, one directory

A background agent works in the same project directory as the main agent,
at the same time. Each has its own read tracking, so the stale-edit check
does catch the collision: if the agent changes a file after the main agent
read it, the main agent's `edit` (and `multiedit`, `apply_patch`,
`notebook_edit`) of that file is rejected with *"has changed on disk since
it was last read; re-read it before editing"*, and the other way round. It
catches, it does not merge — and it does not cover everything: `write`
replaces a whole file whatever is there, and `bash` does what it does. Use
background agents to read and investigate; **a background agent that writes
belongs in a [worktree](#worktree-isolation)**.

A background agent's output tokens are added to the session's count when
its end is noticed; `/usage` and the usage log count its requests like any
others.

## Worktree isolation

An agent that writes while someone else works in the same directory is a
collision waiting to happen. With isolation, the agent gets a directory of
its own: a fresh **git worktree** of the repository, checked out (detached)
at the commit `HEAD` is at, under `worktrees/<id>/` in the project's [state
directory](sessions.md#where-atelier-keeps-a-projects-state) — outside the
project, like everything atelier writes. Ask for it in
the agent's file (`isolation: worktree`, for every run of that agent) or in
the call (`"isolation": "worktree"`); it works in the foreground and in the
background.

That directory is the agent's project root: its file tools are confined to
it, its `bash` runs in it, and its instruction files (`AGENTS.md`) are read
from it.

**Uncommitted changes are not carried over.** The worktree is what is
committed. An edit you have not committed, a file you have not added, a
changed `AGENTS.md` — the agent sees none of it. Commit first what it must
see.

It needs a git repository with at least one commit. Without one, the `task`
call is an error result saying so, and the agent does not run — not in the
shared directory either: isolation that was asked for is not quietly
dropped.

### When the agent ends

- **It changed nothing** (`git status` is clean and `HEAD` has not moved):
  the worktree is removed, and the report says so.
- **It changed something**: the worktree stays, the line you see says where
  (`⤶ general: done (9 steps) — changes left in
  /home/me/.local/state/atelier/projects/-home-me-proj/worktrees/agent-2`),
  and the agent's report ends with what the main agent needs to take the
  changes:

  ```
  [worktree: /home/me/.local/state/atelier/projects/-home-me-proj/worktrees/agent-2 — the agent worked in a git worktree of its own, created at commit 8e7d16db4fdf. Its changes are there, NOT in your working tree, and nothing is merged automatically.]
  commits it made:
    4451d55 parse: accept trailing commas
  changes against 8e7d16db4fdf (its commits and its uncommitted changes):
   src/parse.rs       | 14 +++++++++-----
   tests/parse_test.rs |  9 +++++++++
   2 files changed, 18 insertions(+), 5 deletions(-)
  To bring all of it into your working tree, run from the project directory:
    git -C /home/me/.local/state/atelier/projects/-home-me-proj/worktrees/agent-2 diff --binary 8e7d16db4fdf | git apply
  or take its commits as commits (without what it left uncommitted):
    git cherry-pick 8e7d16db4fdf..4451d55
  ```

**atelier does not merge.** The main agent decides: apply the patch, pick the
commits, take part of it, or leave it. New files the agent did not `git add`
are part of the summary and of the patch. What atelier keeps for the agent
while it works — spilled tool output, the `todo` list — is not in the
worktree, so it is never part of a change.

### What is different in a worktree

- The worktree has a state directory of its own, named after its path: the
  agent's `todo` list and spilled tool output are kept there, apart from
  the project's, and are removed with the worktree. [Memory
  notes](memory.md) are the exception: the agent reads and writes the
  project's own.
- Project [hooks](hooks.md) are approved per project path, so they do not
  run in the worktree; your user-global hooks do.
- Approvals are as for any subagent: in the foreground the parent decides
  (and asks you); in the background the rules decide alone. Rules about
  paths hold where the agent works — [below](#the-rules-in-a-worktree).
- A `bash` background job the agent leaves running keeps its working
  directory in the worktree.

### The rules in a worktree

A worktree is a checkout of the project in another directory, and your path
rules were written for the project. They hold for the agent all the same.
Each of its calls is read twice: as it was made, against the worktree, and
as the same call reads in the project — every path under the worktree being
the same path under the project directory. A rule holds where it matches
either reading:

| The rule | Holds for |
|---|---|
| `write(.github/**)` — a pattern relative to the project | `.github/…` in the worktree, however the agent spells it (`.github/ci.yml`, or the worktree's path in full), and `.github/…` of the project itself |
| `read(/home/me/proj/secrets/**)` — the project named in full | the project's `secrets/`, and the worktree's copy of it |
| `bash(git push *)`, `web_fetch(domain:example.com)` — no path | the command or the address, as anywhere |

This is so for `deny`, `ask` and `allow` rules, for the session's and for
[an agent's own](#rules-of-its-own), and for every kind of subagent: one the
turn waits for, one [in the background](#in-the-background), one [in a
process of its own](#as-a-process). The [usual order](permissions.md#rules)
holds across the two readings: a `deny` under either refuses the call, else
an `ask` under either asks, else an `allow` under either runs it.

- **A search leaves out what a rule names under either reading**: under
  `deny = ["grep(/home/me/proj/secrets/**)"]` a `grep` of the worktree runs
  without the worktree's `secrets/`.
- **The tool's own default is the worktree's.** The file tools are confined
  to the worktree, and `read` asks before it reads outside of it — the
  project's own copy of a file included, unless an allow rule covers that
  file.
- **A prompt shows the call as the agent made it**, whichever reading asks.
- **"Always" saves the rule for the project's file**
  (`edit(/home/me/proj/src/a.rs)`), not for the copy in a worktree that is
  gone when the agent is. The saved rule then covers that file in every
  worktree, and in the project.
- **A refusal by a deny rule** names the project's `atelier.toml`, where the
  rule is written.
- **A `bash` rule matches the command's text**, as always: `cat .env` run in
  the worktree is `cat .env`. A command — or a patch — that names the
  worktree by its full path is also read with the project's path in its
  place, so `bash(cat /home/me/proj/.env)` covers `cat` of the worktree's
  copy spelled out.
- When only the project's reading of a call asks — an `ask` rule naming the
  project in full, met by the worktree's copy — that reading, with the
  project's path, is what the [`permission_request`
  hooks](hooks.md#events) and the [approval
  reviewer](permissions.md#the-approval-reviewer) are given. In every other
  case they get the call as it was made.

### Cleaning up

Worktrees that stay are yours to remove — also the ones an earlier session
left:

```
› /agents clean
agent-2: kept — 2 changed files. /agents clean agent-2 removes it anyway
agent-3: unchanged — removed
› /agents clean agent-2
agent-2: removed, with its changes
```

`/agents clean` removes every worktree that holds nothing that would be
lost: no uncommitted or untracked change, and a `HEAD` that some branch or
tag still reaches. `/agents clean <id>` removes that one whatever it holds
— naming it is the confirmation. Neither touches a worktree an agent is
working in: one of this session (stop it first), or another atelier's (a
worktree in use is locked with `git worktree lock`, naming the process; a
lock whose process is gone does not count). `git worktree remove --force
<path>` does the same by hand.

The worktrees are outside the project, so the copies show neither in your
`git status` nor in the project's own searches and listings. Agent ids are
not reused for a directory that exists: a new agent skips to the next free
one.

Earlier versions kept worktrees in the project, under `.atelier/worktrees/`.
None is made there any more, but `/agents clean` still lists and removes the
ones left there, and searches of the project still leave that directory
out.

## As a process

A subagent normally runs inside the atelier that started it. With
`process: true` — in the agent's file, for every run of that agent, or in
the call — it runs as **an atelier process of its own**, which joins the
[coordinator](coordinator.md) as an instance like the ones you start in
other terminals:

```
› /peers
connected to coordinator 0.1.2 as 'proj'
proj (you) — working, qwen3-coder:30b, in /home/you/proj
proj.reviewer — working, qwen3-coder:30b, in /home/you/proj, subagent of proj
```

It is named after its parent and its agent (`proj.reviewer`, then
`proj.reviewer-2`), and what an instance can do, it can do — given the
[`peer*` tools](tools.md#peers-peer_send) in its `tools`:

- **Talk to its siblings.** Agents started in one step can `peer_send` and
  `peer_ask` each other by name, and each is shown what arrives at its next
  step, the way any working instance is. Your other instances can write to
  it as well, and it to them.
- **Hold locks of its own.** A `peer_lock` it takes is in its name, not its
  parent's, and ends with it. Its edits are checked against the [lock
  table](coordinator.md#saying-what-you-are-working-on) — a child inside the
  parent's process edits without that check.

Use it for agents that work at the same time and need to coordinate. For
everything else it buys nothing: the default costs no process.

### What stays the same

Everything the `task` call promises. The parent hands over the same task,
gets the same report with the same footer, and shows the same lines; the
step cap, `background: true`, `/agents`, `/agents stop`, Ctrl-C and
[`isolation: worktree`](#worktree-isolation) work as they do for any
subagent. The task, the child's activity lines, its approval requests and
its report travel through the coordinator.

**Permissions are the parent's**, as for every subagent. The process decides
nothing: each call it wants to make is sent to the parent, which first
checks that the tool is one the agent was given, then applies its own rules
and mode and — in the foreground — asks you, in the parent's prompt, after
the usual `⤷ the subagent … asks to run:` line. In the background the rules
decide alone and what would ask is denied, as [above](#nobody-is-asked). The
process never has a tool its parent does not have, and it runs under the
parent's mode whatever `ATELIER_MODE` or `atelier.toml` would give a session
started by hand. If the parent cannot be reached, nothing is approved and
the child stops. (An approval prompt left unanswered for 30 minutes is a
refusal: the coordinator holds no call open longer.)

### What differs

| | |
|---|---|
| Configuration | Read again by the new process, from the parent's project directory and environment — the same endpoint, providers and hooks, unless a file changed in between. The model, the mode, the step cap and the tool list are the parent's as they are at the call |
| MCP servers | Connected again by the child (only when its agent may use an MCP tool, and only in a trusted project), not shared with the parent: a server that keeps state per connection starts fresh |
| `peer*` tools | Act as the child's own instance, not as the parent's |
| Startup | A process and a connection: a fraction of a second per agent |

### When there is no process to be had

A child that could not be started as a process **runs inside the parent
instead**, after a line saying why:

```
⤷ explore: find config readers
  ⤷ ! not in a process of its own, but in this one: this atelier runs without the coordinator
```

That is the case when the session has no coordinator
(`ATELIER_NO_COORDINATOR`, or a system without one) or has lost it and not
found it again within a few seconds, when the executable cannot be started,
and when the new process does not come for its task within 20 seconds. The
task has not begun at that point, and where it runs changes nothing about
its result — unlike a worktree, which is never dropped quietly.

A process that **dies after it took the task** is another matter: it may
have written files. The `task` call fails (`⤶ explore: failed — its process
ended before it reported (signal: 9 (SIGKILL))`), the result tells the model
that whatever the agent did stays done and nothing was reported, and the
task is not run again.

### Stopping, and a parent that goes away

The child is the parent's process and lives no longer than it. Stopping —
Ctrl-C in the foreground, `/agents stop` or quitting for a background agent
— reaches it at once and is cooperative as always: it ends at its next
step and reports where it got to. One that has not wound down after 10
seconds is killed, with the commands it started. If the parent itself dies,
however it dies, the child notices and stops the same way. The coordinator
may restart at any time without costing the child: the two find each other
again through the new one.

### An instance you opened yourself

Handing work to an atelier already running in another terminal needs no
`task`: it is [`peer_ask`](coordinator.md#asking-another-agent). The
question is the task and the answer is the report, and whether an idle
instance takes it up without you is that instance's own setting
([`[coordinator] wake`](coordinator.md#waking-an-idle-instance)) — nothing
on the asking side can make another instance act. It works under its own
mode and rules, and its prompts are answered in its own terminal.

## Hooks

Two [hook events](hooks.md#subagent-events) are about subagents.
`subagent_start` fires when a `task` call is about to start one: a hook can
refuse it — the call fails with the hook's reason — or add context to its
task. `subagent_stop` fires when it has ended, with how it ended, and what
the hook says is appended to the report. Both are told the agent's name,
the task's description, whether it runs in the background (and its id), in
a worktree, or as a process; `match` selects by the agent's name. They are
the hooks of the session that started the subagent, for every kind of
subagent.

The `task` call itself fires no `pre_tool` or `post_tool`. A subagent's own
tool calls fire the tool events like the main agent's.

## With the Claude backend

`task` and these agents belong to Atelier's own loop. Claude Code uses its
own `Agent` tool and `.claude/agents` outside delegate mode. In delegate
mode the host uses Atelier's `vm_task` to launch Azusa workers. `/agents`
still lists what Atelier would run.
