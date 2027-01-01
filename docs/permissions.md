# Permissions

atelier's approval model is keyed on **confinement**, not on whether an
action mutates something: a tool that provably cannot leave the project
directory runs without asking; a tool that can run arbitrary, unbounded code
always asks (or is pre-authorized). [Rules](#rules) refine that per call:
allow this command, ask before reading that file, never do the other. A
[mode](#modes) moves the whole line: `plan` refuses changes, `ask-edits`
asks before them, `yolo` asks about nothing.

## Confined vs. unconfined

- **Confined = automatic.** `read`, `write`, `edit`, `multiedit`, `grep`,
  `glob`, and `ls` all resolve paths through `tools::confine`
  (`ToolCtx::resolve`), which rejects anything that normalizes outside the
  project root. Because they cannot escape, they override
  `Tool::requires_approval` to `false` and never prompt — including `write`
  and `edit`/`multiedit`. The `node` tool's `fs` is confined
  the same way (see [Scripting](scripting.md)), so a plain `node` call (no
  `network`) is also auto-approved.
- **Unconfined = ask.** `Tool::requires_approval` defaults to `true`, and
  only the tools above override it. That leaves:
  - **`bash`** — runs anything via `sh -c`.
  - **`web_fetch`** and **`web_search`** — reach the network: a URL or a
    query leaves the machine, and what comes back is untrusted text.
  - **Every MCP tool** (`mcp__<server>__<tool>`) — `McpTool` doesn't override
    the default, so any tool from any connected server always requires
    approval, regardless of what it actually does.
  - **`node` with `network: true`** — opts into `fetch`/`httpGet`/
    `httpRequest`, at which point the call is treated as unconfined.
  - **`node` with `allow_read`/`allow_write`** naming a path outside the
    project — its `fs` may then use those paths (and only those); the
    prompt lists them (see [Scripting](scripting.md#outside-the-project-allow_read-and-allow_write)).

## Modes

A **mode** sets how much runs without asking where no rule decides. There
are five, from the most careful to the least:

| Mode | What it is for |
|------|----------------|
| `plan` | Read-only. The agent investigates and proposes; anything that can change something is refused, with a message telling the model to present a plan. Switch modes to let it carry the plan out. |
| [`delegate`](workers.md) | The default in Git projects. Inspect locally and send edits and tests to Azusa guests. |
| `ask-edits` | Every file change asks first, like commands do. |
| `auto-edit` | The default elsewhere. Project edits run automatically. Commands and network access ask. |
| `yolo` | Nothing asks. What `ATELIER_APPROVE=all` has always done. |

What each mode does with each class of tool, when no rule matches the call:

| Tool class | Tools | `plan` | `delegate` | `ask-edits` | `auto-edit` | `yolo` |
|------------|-------|--------|------------|-------------|-------------|--------|
| Read-only, confined | `read` (in the project), `grep`, `glob`, `ls`, `tree`, `symbols`, `todo`, `skill`, `memory` `read`/`list`, `bash_output`, `bash_kill`, `peers`, `peer_answer`, `peer_lock` | run | run | run | run | run |
| Read-only, unconfined | `web_fetch`, `web_search`, `read` outside the project, MCP tools their server marks `readOnlyHint: true`, MCP `read_resource` / `get_prompt` | ask | ask | ask | ask | run |
| Modifying, confined | `write`, `edit`, `multiedit`, `apply_patch`, `notebook_edit`, `node` (its `fs` can write), `memory` `save`/`delete` | **refused** | **refused** | **ask** | run | run |
| [Brainmaxxing](brain.md) vault, when configured | `brain` `list`/`read` | run | run | run | run | run |
| Vault changes with automatic Git sync | `brain` `save`/`delete` | **refused** | run | **ask** | run | run |
| Modifying, unconfined | `bash`, `node` with `network: true` or outside paths, every other MCP tool, `peer_send`, `peer_ask` | **refused** (but see `bash` below) | **refused** | ask | ask | run |

In [delegate mode](workers.md), `vm_test` runs offline, `vm_task` asks
before launching a coding worker, and `vm_git` asks before a merge.
Even an allow rule cannot enable host edits, host `bash` or ordinary
`task` calls in this mode.

And with [rules](#rules):

- A **deny** rule refuses in every mode, `yolo` included.
- An **ask** rule prompts in every mode but `yolo` — except that in `plan`
  mode a modifying call is refused rather than asked about: nobody is asked
  to approve a change there.
  A [hook](hooks.md) may answer that prompt in your place (a `pre_tool`
  hook's `allow`, or a `permission_request` hook), as may the
  [approval reviewer](#the-approval-reviewer); none of them gets past a
  deny rule.
- An **allow** rule runs the call without asking in `ask-edits`,
  `auto-edit` and `yolo`. That is how `ask-edits` is tuned:
  `allow = ["edit(docs/**)", "write(docs/**)"]` lets the documentation be
  edited freely while every other change asks. Answering "always" to an
  `ask-edits` prompt saves a rule for that one file.
- In **`plan`** mode an allow rule does not make a modifying tool available,
  with one exception: **`bash` runs a command that allow rules *with a
  pattern* cover in full and that is [known to only
  read](#bash-in-plan-mode)** — `allow = ["bash(git *)", "bash(rg *)"]`
  keeps `git log` and `rg TODO src` usable while planning, and not
  `git push`. A whole-tool rule (`allow = ["bash"]`) does not count: it
  names no command. Every other `bash` call is refused, and the refusal
  says why. What atelier does not know to only read, [you can vouch
  for](#commands-you-vouch-for-plan-reads).

A refused call in plan mode returns, as the tool result:

```text
error: plan mode: write is not available — investigate with the read-only tools, then present a plan; the user will switch modes to let you carry it out.
```

### `bash` in plan mode

An allow rule says who may run a program, not what the program does:
`bash(cargo *)` covers `cargo build`, which writes `target/`, and
`bash(git *)` covers `git push`. So in plan mode a command the rules cover
is also read, and runs only if every command in it — each side of a pipe,
each command of a `&&` list, of a `$(…)` and of a plain `sh -c '…'` — is
one atelier knows to only read. That is a short list, on purpose:

- **Programs that print what they are pointed at**, with any arguments:
  `cat` `head` `tail` `wc` `nl` `tac` `od` `hexdump` `strings` `stat`
  `readlink` `realpath` `basename` `dirname` `md5sum` `sha1sum` `sha224sum`
  `sha256sum` `sha384sum` `sha512sum` `cksum` `b2sum` `du` `df` `ls` `pwd`
  `echo` `true` `false` `test` `[` `whoami` `id` `groups` `uname` `arch`
  `nproc` `printenv` `which` `type` `cut` `tr` `column` `comm` `join`
  `paste` `fold` `fmt` `expand` `unexpand` `rev` `seq` `diff` `cmp` `grep`
  `egrep` `fgrep` `jq` `cd` `sleep` `uptime`.
- **The same, but for the options that make them write or run something:**
  `sort` (not `-o`, `--output`, `--compress-program`), `file` (not `-C`),
  `tree` (not `-o`, `-R`), `rg` (not `--pre`, `--pre-glob`,
  `--hostname-bin`), `fd` / `fdfind` (not `-x`, `-X`, `--exec`,
  `--exec-batch`), `find` (not `-exec`, `-execdir`, `-ok`, `-okdir`,
  `-delete`, `-fprint`, `-fprint0`, `-fprintf`, `-fls`), `uniq` (no second
  file), `printf` (not `-v`), `date` and `hostname` (only the forms that
  print), `command -v`.
- **`xargs`** in front of one of the programs of the first group, with its
  plain options (`-0`, `-r`, `-t`, `-n`, `-P`, `-L`, `-I`, `-d`, `-s`,
  `-E`): what it runs is handed arguments nobody wrote.
- **`git`**, by subcommand: `status`, `log`, `diff`, `show`, `blame`,
  `annotate`, `ls-files`, `ls-tree`, `rev-parse`, `rev-list`, `describe`,
  `shortlog`, `cat-file`, `grep`, `merge-base`, `name-rev`, `for-each-ref`,
  `show-ref`, `show-branch`, `whatchanged`, `count-objects`, `check-ignore`,
  `check-attr`, `check-mailmap`, `diff-tree`, `diff-index`, `diff-files`,
  `cherry`, `range-diff`, `var`, `version` — without `--output`,
  `--ext-diff`, or `git grep`'s `-O` / `--open-files-in-pager`; and the
  listing forms of `branch`, `tag`, `remote` (bare, `-v`, `get-url`),
  `stash list` / `show`, `reflog` (bare, `show`, `exists`), `worktree list`,
  `submodule status`, and `config` with a reading action (`--get…`,
  `--list`, `get`, `list`). Ahead of the subcommand only `--no-pager`,
  `--no-optional-locks`, the pathspec options, `-C`, `--git-dir` and
  `--work-tree` are taken — not `-c`, which can name a program to run.
  `fetch`, `pull` and `ls-remote` are not on the list.
- **`<program> --version`** for the usual toolchains (`cargo`, `rustc`,
  `node`, `npm`, `python`, `go`, `make`, `docker`, …).

Everything else is refused in plan mode, whatever it would have done —
unless [you vouch for it](#commands-you-vouch-for-plan-reads): `sed`, `awk`,
an interpreter, a build or test run, `curl`, a script of yours. So are a
program named by a path other than `/bin`, `/usr/bin` or
`/usr/local/bin` (`./cat` is whatever is there), and — for every program
outside the first group — a command some of whose arguments the shell
computes (`sort $OPTS f`, `git log $(…)`, `find . {-delete,-print}`): the
result could be one of the options above. The refusal names the command and
the reason, so the model can ask for the same thing another way:

```text
error: plan mode: bash is not available — investigate with the read-only tools, then present a plan; the user will switch modes to let you carry it out. (In plan mode bash runs only commands that a [permissions] allow rule names, such as `bash(git log *)`, and that are known to only read. A rule covers this one, but `cargo build` is not known to only read: of this program only `--version` is known to only read.)
```

The rules about what an allow rule covers apply first, here as in every
mode: a command that redirects output to a file, sets a variable in front
of a program or cannot be followed (see [`bash` patterns](#bash-patterns))
is covered by no allow rule, so it does not run in plan mode either.

#### Commands you vouch for: `[plan] reads`

The list above is fixed because atelier cannot tell what a program it does
not know will do. You can: `[plan] reads` in `atelier.toml` names commands
to take for reading ones, on your word.

```toml
[permissions]
allow = ["bash(kubectl *)", "bash(terraform *)"]

[plan]
reads = ["kubectl get *", "kubectl describe *", "terraform show *"]
```

Each entry is one command, written as the pattern of a `bash(…)` rule is
(see [`bash` patterns](#bash-patterns)): a trailing `*` is "and any
arguments". In plan mode a command an entry matches is treated like one of
the built-in list, and nothing else about it changes:

- **It still needs its allow rule.** An entry says what a command does, not
  that it may run. `kubectl get pods` runs in plan mode because
  `bash(kubectl *)` covers it *and* `kubectl get *` vouches for it; with the
  entry alone it is refused like any command no rule names, with the rule
  alone like any command not known to read. A deny rule refuses it as ever.
- **It is matched as written**, each command of a pipe, a list, a `$(…)` or
  a plain `sh -c '…'` on its own, and behind `time`, `command`, `builtin`
  or `exec` — not behind `nohup`, which writes a file of its own. Where the
  shell computes some of the command's words (`kubectl get pods -n $NS`,
  `kubectl get $(…)`, a brace expansion) the entry does not apply: what
  runs is not what was matched. The refusal says so, and the model can
  write the value out.
- **An entry vouches for everything it matches.** `sort *` takes
  `sort -o out.txt` with it, and `kubectl *` takes `kubectl delete`: name
  the subcommand. An entry for a program named by a path
  (`./scripts/status.sh`) vouches for whatever is at that path where the
  command runs.
- **An entry starts with the program's name.** One that starts with a
  wildcard (`*`, `* --help`, `k* get`) would vouch for programs nobody
  named: it is ignored, and the session says so once, as does
  `atelier permissions check`.

Entries in your own file (`$XDG_CONFIG_HOME/atelier/atelier.toml`) always
count. A project's `[plan] reads` is the repository's word for what a
program does, in the one mode that promises nothing changes: it is a
[gated setting](trust.md), shown entry by entry when you are asked to trust
the project, and not counted before. The two lists add up, for the session
and for every [subagent](agents.md) it starts — one [in the
background](agents.md#in-the-background) goes by the list as it stood when
the agent started.

When the list has entries, a plan-mode refusal names them, so the model
knows what it could have run instead:

```text
error: plan mode: bash is not available — investigate with the read-only tools, then present a plan; the user will switch modes to let you carry it out. (In plan mode bash runs only commands that a [permissions] allow rule names, such as `bash(git log *)`, and that are known to only read — by atelier, or on the user's word, which these have: `kubectl get *`, `kubectl describe *`, `terraform show *`. A rule covers this one, but `kubectl delete pod web-1` is not known to only read: of this program only `--version` is known to only read.)
```

Outside plan mode the list does nothing: a command asks or runs as the
rules say.

The check reads the command as written. It is not a sandbox, and a program
also does what its configuration and environment tell it: `git diff` runs a
diff driver or a `textconv` filter that the repository's configuration
names, and `cat` is whichever `cat` comes first on `PATH`. Outside plan mode
nothing changes: a rule-allowed command runs as it did.

The model is also told up front: while plan mode is on, a standing line in
its context says which tools are refused and what is expected of it (and one
line says so when plan mode ends).

Whether a tool can modify something is the tool's own answer
(`Tool::mutates`, default `true`), separate from confinement: `write` is
confined yet modifies; `web_fetch` leaves the machine yet modifies nothing.
An MCP tool counts as modifying unless its server's `tools/list` entry
carries `annotations.readOnlyHint: true` — the server's word is taken for
it, and the call still asks.

### Selecting a mode

In order of precedence:

1. `/mode <name>` during a session (`/mode` alone prints the current mode
   and the list). Not saved.
2. `--mode <name>` on the command line.
3. `ATELIER_MODE=<name>`.
4. `ATELIER_APPROVE=all` (or `yes`, `1`) — `yolo`.
5. `[defaults] mode = "<name>"` in the project's `atelier.toml`, then in
   your user-global one.
6. `[defaults] approve = true` — `yolo` (what the `/config` screen's
   auto-approve switch sets); in one file, `mode` wins over it.
7. Otherwise `delegate` in a Git checkout and `auto-edit` elsewhere.

A project must be [trusted](trust.md) to choose `yolo` (5 or 6).
Where delegation is the default, a project also needs trust to select
`ask-edits` or `auto-edit`. If your user-global file names a mode,
the project can only choose a mode at least as restrictive as yours.
See [precedence](configuration.md#precedence).

A name that is no mode is an error, not a fallback: `--mode pln` and
`ATELIER_MODE=pln` stop atelier before it runs anything.

The status strip shows the mode when it is not `auto-edit`
(`… · turn 3 · plan`).

With the experimental [sandbox](sandbox.md) on, ordinary foreground and
background commands run in a guest without prompting. A call asking for the
host (`"sandbox": false`) or a [persistent project package install](sandbox.md#project-packages)
(`"persist_packages": true`) needs ordinary approval. The rules
below apply either way, and before any of this: a `deny` refuses a sandboxed
command too, and an `allow` written for `bash` is what lets a host run
through without a prompt.

## Rules

On top of those defaults, `[permissions]` in `atelier.toml` holds three lists
of rules. A rule is `tool` or `tool(pattern)`; the tool part may use `*`
(`mcp__github__*`).

```toml
[permissions]
allow = ["bash(git diff *)", "bash(cargo *)", "mcp__github__*", "web_fetch(domain:docs.rs)"]
ask   = ["read(.env*)", "bash(git push *)"]
deny  = ["read(~/.ssh/**)", "bash(rm -rf *)", "write(.github/**)"]
```

**Decision order:** any matching `deny` refuses the call — the model is told
which rule, and not to retry it in another form; else any matching `ask`
prompts, even for a call that would otherwise run unasked (`read` of a
project file); else a matching `allow` runs it; else the default above
applies, as the [mode](#modes) has it. A bare tool name (`allow = ["bash"]`) covers the whole tool, as it
always has.

**User-global rules** live in `$XDG_CONFIG_HOME/atelier/atelier.toml` (else
`~/.config/atelier/atelier.toml`), same `[permissions]` table. The lists are
unions of both files, so the order above holds across them: a deny from
either file beats an allow from either.

**The project's `allow` list counts only in a project you have
[trusted](trust.md)** — a cloned repository must not be able to approve its
own commands. Its `deny` and `ask` lists always count: they only restrict.
In an untrusted project the allow rules in force are your user-global ones
and those you save with "always" during the session; `/permissions` and
`permissions check` say when the project's are left out.

A rule that does not parse is ignored and reported (once per session, in
`/permissions`, and by `permissions check`) — check after editing by hand.

### What a pattern matches

| Tool | Subject | Pattern |
|------|---------|---------|
| `bash` | the command line | see below |
| `read`, `write`, `edit`, `multiedit`, `apply_patch`, `notebook_edit` | the path, absolute and lexically normalized (`a/../../x` is judged as where it lands — the same reading as `tools::confine`). A `deny` or an `ask` rule is also held against the file a symlink in the path leads to; an `allow` rule is not ([which file a rule names](#which-file-a-rule-names)) | a glob: `*` within a path component, `**` across them. `~/…` is your home, `/…` absolute, a pattern containing `/` is relative to the project root, one without (`.env*`, `*.pem`) names a file in any directory. A pattern naming a directory covers everything under it |
| `grep`, `glob`, `ls`, `tree` | the path the call starts from — its `path`, or the project root when it has none — read as a file tool's path is | the same globs; see [directory tools](#directory-tools) |
| `web_fetch` | the URL — and, one by one, every URL the fetch is [redirected](#redirects) to | `domain:example.com` (that host and its subdomains), or a `*` wildcard over the whole URL |
| anything else (MCP tools, `node`, …) | the arguments as compact JSON, keys sorted | `*` matches any run of characters |

`apply_patch` touches several paths: one matching is enough to deny or ask;
all must match to allow.

### Directory tools

`grep`, `glob`, `ls` and `tree` are judged on the path they start from: the
`path` argument, or the project root when there is none, made absolute and
normalized exactly as a file tool's path is. `a/../../x` is judged as where
it lands, and a path outside the project is matched by `~/…` and `/…`
patterns. A `deny` or an `ask` rule also holds where a symlink leads, for
these tools as for `read`: with `link` pointing at `real`, a rule on
`real/**` catches a call that starts at `link` or under it. An `allow` rule
covers only the path as the call spells it ([which file a rule
names](#which-file-a-rule-names)).

`grep`, `glob` and `tree` also read what is below a directory, and `ls` its
entries, so a rule can name the path a call starts from or paths the call
would come to:

- **deny** refuses a call that starts at a path the pattern matches. A
  pattern that names paths *below* the start does not refuse the call: the
  search runs **without them**. The files it names are not opened, listed or
  matched and the directories not entered, and the result ends with a line
  for each rule that kept something out, saying how many paths (a directory
  that was not entered counts as one):

  ```text
  src/tls.rs:41:    let key = load_key(path)?;
  [3 paths left out by the permission rule `grep(*.pem)` (project, /work/proj/atelier.toml). The user has ruled them out: do not go after them another way.]
  ```

  With `deny = ["grep(secrets/keys)", "grep(*.pem)"]`, `grep` is refused
  when pointed at `secrets/keys`, at anything under it, or at a `.pem` file;
  a search of the project root, or of `secrets`, runs and shows nothing of
  `secrets/keys` and no `.pem` file. (`secrets/keys/**` names what is *in*
  the directory: a search started at `secrets/keys` itself then runs and
  finds every entry left out. Name the directory to refuse it.)
- **ask** fires when the pattern matches the starting path *or could match
  something the call would come to*, and asks once for the whole call. The
  prompt says which of the two it was (`` `tree` from `.` would reach paths
  the rule names: approving the call lets it read them ``): a yes lets the
  call read all it comes to, a no refuses it. Nothing is left out of a call
  an ask rule let through.
- **allow** needs the pattern to cover the starting path and everything
  below it. `grep(src/**)` — or `grep(src)`, a pattern naming a directory —
  allows a search of `src` and of `src/lib`, not one of the project root;
  `grep(src/*.rs)` allows a search of the file `src/a.rs`, not one of `src`.
  (atelier's own four run without asking anyway; an allow rule decides for
  claude's `Grep`, `Glob` and `LS`, which
  [ask](#the-claude-backend).)

**`grep` shows what files hold, so `read`'s rules hold for it too.** A
`deny` or `ask` rule of `read` with a path pattern applies to `grep` as far
as that path goes: under `deny = ["read(.env*)"]`, `grep` pointed at `.env`
is refused as `read` would be, and a search from above runs without the
`.env` files, saying so as above. Under `ask = ["read(*.key)"]`, `grep`
pointed at `id.key` asks; a search from above leaves the `.key` files out
rather than ask about each, and says how to get at one:

```text
[1 path left out: the permission rule `read(*.key)` (project, /work/proj/atelier.toml) asks before they are read, and a search asks nobody. Read one with `read` and the user is asked.]
```

`glob`, `ls` and `tree` show names, not contents: `read`'s rules do not
reach them. A rule for all of `read` (no pattern) names no path and does not
reach `grep` either; nor does an *allow* rule of `read` let `grep` run where
it would ask. In `yolo` mode, where an ask rule is answered yes, the files
`read` would ask about are searched.

`grep` is one of several tools that show what a file holds. [What a `read`
rule covers](#what-a-read-rule-covers) lists them all, and what such a rule
does not reach.

A [subagent](#subagents)'s searches leave paths out the same way. The
session that started it decides its calls and tells it, with each yes, what
the search is to leave out: what the session's rules name, and what the
rules of the agent's own [file](agents.md#rules-of-its-own) name — which
the line that ends the result names with the agent and its file
(`` `grep(private/**)` (the agent test-fixer, .atelier/agents/test-fixer.md) ``).
This is so for a subagent the turn waits for, one in the
background and one in a process of its own; for one that works in a
[worktree](agents.md#the-rules-in-a-worktree), a rule holds for the
worktree's copy of what it names in the project.

A call somebody else runs with a tool of their own is judged whole, since
nothing can be kept out of it: a deny rule that *could match something the
call would come to* refuses it, as an ask rule asks. That is the case for
the built-in tools of a CLI backend, which the CLI runs — claude's `Grep`,
`Glob` and `LS` on the [Claude backend](#the-claude-backend). For its
`Grep` that includes `read`'s rules: under `deny = ["read(.env*)"]` it is
refused in every directory, since nothing would keep it from the `.env`
files there. (atelier's own `grep`, which claude is given by default,
leaves them out.)

The refusal says so, so that the model starts from a directory the rule
does not reach:

```text
error: refused by the permission rule `grep(secrets/**)` (project, /work/proj/atelier.toml): `grep` from `.` would reach paths the rule names. Start it from a directory the rule does not cover. The user has ruled those paths out: do not go after them another way.
```

A rule for the whole tool (`deny = ["tree"]`) names no path: it refuses
every call, whoever runs it.

A call pointed at a file reads that file and nothing else. `ls` lists one
directory: `ls(build/**)` catches listing `build` and anything under it, not
the directory that holds `build`. A path that does not exist is taken for a
directory. Only the starting path is judged — not `grep`'s `glob` filter
nor `glob`'s `pattern`, which narrow what a call reads without a rule
knowing it.

These tools used to be matched on their JSON arguments. A pattern holding a
`"` — as those did, and no path does — still is:
`deny = ["grep(*\"path\":\"vendor*)"]` goes on refusing what it refused.

### What a `read` rule covers

`deny = ["read(.env*)", "read(secrets/**)"]` says that the model is not to
see those files. The `read` tool is one of many ways a file's text can reach
the model, so a `deny` or an `ask` rule of `read` with a path pattern holds
for everything in atelier that opens a file to show what it holds. It does
not hold for a program that reads the file by itself — a command, most of
all. Both lists follow. `atelier permissions check` answers for any one
call.

**What is kept from the file, under a `deny` rule that names it:**

| What would show it | What happens |
|---|---|
| `read`: text, a PDF, a picture, a notebook | Refused, naming the rule. |
| `grep` | Pointed at the file, or at a directory the rule names: refused. Started from above: the search runs without the file and its result says how many paths the rule left out ([directory tools](#directory-tools)). |
| `symbols` | Pointed at the file (`outline`, or a position in it): refused. A `search`, and a `definition`, `references` or `hover` asked from another file, leave out every place in the file, and the text of a `hover` that is declared there; the result says so. This is so with a language server and without one. |
| `semantic_search` | Pointed at the file: refused. Started from above: the file is not read, nothing of it is sent to the embedding model, and no chunk of it is quoted; the result says how many paths were left out. |
| `ocr`, `depth`, `transcribe`, `isolate_voice`, `image_edit` (every image, and the mask), `video_generate` (the first and last frame) | Refused: they send the file to a model and return what it made of it. |
| `skill` | A file of a skill is not returned, and a skill whose `SKILL.md` the rule names is neither loaded nor listed. |
| a [`node`](scripting.md#files-the-permission-rules-keep-back) script | `fs.readFile`, `fs.readFileBytes`, `fs.copyFile` from the file, and `fs.rename` of it or of a directory that holds it, throw an error naming the rule. A call that names the file in `allow_read` or `allow_write` is refused. With `tools: true`, each `tools.call` is decided as a call of that tool. |
| `edit`, `multiedit`, `apply_patch`, `notebook_edit` | They change only a file the session has read with `read`, or written whole itself. For this one they answer that it has not been read, and quote nothing of it. |
| `/image`, and a picture a program attaches by its path | Refused, naming the rule. |
| the open `TODO`/`FIXME`/`XXX` lines a turn starts with | The file is not scanned; the list says how many paths the rule left out. |
| instruction files | Not loaded: as an `@import`, as an entry of `[instructions] files`, or as a directory's own instruction file, which otherwise comes with the first result from under that directory. A note where the file would have stood names the rule. What `atelier review` hands its reviewer of them follows the same rules. |
| the diagnostics a turn starts with | A diagnostic located in the file is left out and not counted; the section says how many paths the rule left out. |
| the crate name and edition a turn is told | Not quoted when the rule names the `Cargo.toml` at the project root. |
| the list of skills a turn is told | A skill whose `SKILL.md` the rule names is not on it. |
| a [subagent](#subagents) | All of the above, for one the turn waits for, one in the background and one in a process of its own: the session that started it decides its calls and tells it what to leave out. |
| claude's own tools, [when they ask](#the-claude-backend) | `Read`, `NotebookRead`, `Edit`, `MultiEdit` and `NotebookEdit` of the file are refused, and so is a `Grep` that would come to it — from any directory above it, since claude leaves nothing out of a search. |
| a file change [Codex asks about](#the-codex-backend) | Declined, when it changes the file or moves another onto it. |

A result that leaves files out says so in the words a search uses:

```text
[2 paths left out by the permission rule `read(secrets/**)` (project, /work/proj/atelier.toml). The user has ruled them out: do not go after them another way.]
```

**An `ask` rule** of `read` asks before a call that is pointed at a file it
names — `read`, `grep`, `symbols`, `semantic_search`, a media tool, a script
that names the file in `allow_read` — and your yes covers that file for that
call. Everything else such a call comes to, and everything that names no
file to ask about (a search from above, a script's own `fs.readFile`,
`skill`), leaves the file out and says how to get at it:

```text
[1 path left out: the permission rule `read(*.key)` (project, /work/proj/atelier.toml) asks before they are read, and a search asks nobody. Read one with `read` and the user is asked.]
```

In `yolo` mode an ask rule is a yes, and the tools the model calls leave
nothing out for it. What a turn is told without any call — the `TODO` lines,
the instruction files, the diagnostics, the manifest, the list of skills —
has nobody to ask and no mode: there an ask rule keeps its files out like a
deny rule. `/image` is your own doing: an ask rule does not stop it.

A turn's context is held to the rules as they are in the files — the
project's `atelier.toml` and yours — when it is gathered. A project's
`deny` and `ask` rules count there whether or not you have
[trusted](trust.md) it, as they do for a call.

#### Which file a rule names

A `deny` or an `ask` rule names a file, not one spelling of its path:

- `..`, `.` and an absolute path are read as where they land.
- **A symlink is followed.** With `shortcut` pointing at `.env` and `vault`
  at `secrets`, `read` of `shortcut` or of `vault/key.txt` is refused by the
  rules above, and a search started at `vault` leaves out what
  `read(secrets/**)` names. A rule written with the path of a link holds for
  the path the link leads to as well.
- **An `allow` rule is not widened** by a symlink: it covers the path as the
  call spells it, so a link cannot bring a file under a rule that was
  written for another place.
- **Case** counts as the file system counts it: on macOS and Windows, where
  `.ENV` opens `.env`, a `deny` or an `ask` rule matches without regard to
  case. Elsewhere `.ENV` is another file, and a rule for `.env*` does not
  name it.
- **A hard link cannot be seen through.** A second name made with `ln` (not
  `ln -s`) is another path to the same bytes, and nothing tells it from the
  first: `read` of it is not refused by a rule that names the first. Name
  both, or keep the file somewhere no second name exists.
- A pattern without `/` (`.env*`) names files of that name in every
  directory, one with `/` is relative to the project root, and `dir/**` is
  what is in `dir`.
- A rule for all of `read` — `deny = ["read"]`, no pattern — switches the
  `read` tool off and names no file: it reaches none of the other tools.
  `read(**)` names every file.

#### What a `read` rule does not cover

- **Names.** `glob`, `ls`, `tree`, a script's `fs.readdir`, `fs.glob`,
  `fs.exists` and `fs.stat` (which also gives a size and a time), and the
  layout, `git status` and change summary a turn starts with, show that a
  file exists and what it is called. `deny` rules of `glob`, `ls` and `tree`
  keep paths out of those three tools; nothing hides a name from the rest.
- **`write`.** It replaces a file without showing what was there, and a
  `read` rule does not stop it. Use a `write(…)` rule.
- **A command.** `bash` is not held by `read` rules, and cannot be: `cat
  .env` is one of a thousand commands that read a file — `head`, `grep`, an
  interpreter, a test that prints its configuration, a build script — and no
  pattern over a command's text tells them all. A `bash(…)` deny rule
  refuses the spellings it lists and no others. The same goes for every
  other command atelier runs for the project: a [hook](hooks.md), a
  [diagnostics](configuration.md#diagnostics) checker, a `` !`command` `` line of a
  [command file](commands.md), a `bash` in a subagent. What keeps a file
  from a command is where the command runs:
  - **In the [sandbox](sandbox.md#what-the-guest-sees)** a command has the
    project, and nothing else of your files: not your home, not `~/.ssh`,
    not the environment. So a file *outside* the project is out of every
    sandboxed command's reach, and a command that asks to run on the host
    (`"sandbox": false`) is put to you unless an allow rule of yours covers
    it. A file *inside* the project is
    mounted with the rest of it: the sandbox does not keep `.env` or
    `secrets/` from a command.
  - **On the host**, without the sandbox, a command reads whatever you can
    read. Only you stand in the way: leave `bash` asking (no `allow` rule
    for a whole program that can read files) and read what you approve, or
    deny it (`deny = ["bash"]`).

  So a secret the model must never see belongs outside the project, with
  the sandbox on. `atelier permissions check -- <command>` says this where
  it applies: for a command that may run while a `read` deny rule is in
  force, it adds a line naming the rules and whether the command would run
  on the host or in the sandbox.
- **What a checker prints when it fails without locations.** A diagnostic
  is left out by the path it starts with; output with no path to go by — a
  broken manifest, a linter with its own format — is shown as it is.
- **A language server.** `symbols` leaves the file out of what it shows; the
  server, a program on your machine, still reads the project to index it.
- **MCP servers.** A server is a program of its own, and its tools are
  judged by their own names: a file server's `read_file` is not `read`.
  Deny the tool (`mcp__files__read_file`), or do not connect such a server.
- **The CLI backends' own doing.** With the [Claude
  backend](#the-claude-backend), claude loads `CLAUDE.md` and what it
  imports by itself, and — with `ATELIER_CLAUDE_BUILTINS=keep` — runs its
  own `Read` inside the working directory without asking anybody. With the
  [Codex backend](#the-codex-backend), Codex reads files with tools of its
  own, and only what it sends for approval is checked — as a command, which
  a `read` rule does not hold. No atelier rule is consulted for the rest.
- **A worker's guest.** In [`delegate` mode](workers.md), a worker starts
  from the committed files of the repository — all of them, the ones a
  `read` rule names included; files that are not committed, such as an
  untracked `.env`, stay on the host — and the CLI in the guest uses its
  tools unrestricted. What comes back to the session (the worker's report,
  `vm_git diff` and `log`, the output of `vm_test`) is not looked through
  for those files. Do not commit what a worker must not see; the worker
  tools are judged by rules of their own names (`vm_task`, `vm_test`,
  `vm_git`).
- **What was already said.** A rule keeps a file from being shown from now
  on. What the model was shown before the rule existed is still in the
  conversation, in the saved session, and in whatever [memory](memory.md)
  notes it wrote from it.

### Redirects

A `web_fetch` call is approved for the URL it names. A server that answers
with a redirect names another, so `web_fetch` follows redirects itself, one
hop at a time, and each address is decided — before anything is sent there,
and while the fetch waits — as the `web_fetch` call it amounts to: the same
rules, the same mode, the same people asked.

[`pre_tool` hooks](hooks.md) come first, as for a call: they are run for
the address, may block it (the fetch ends with the hook's reason), send the
fetch to another address, or approve it in your place — which spares the
prompt, and never overrides a deny rule. Then:

| The rules say, of the address | The fetch |
|-------------------------------|-----------|
| **deny** | ends with an error naming both addresses, the rule and the file it is in. Nothing is sent to the address |
| **allow** — or, in `yolo`, anything but deny | goes there, and the result says so: `HTTP 200 OK [redirected to https://…]` |
| **ask**, or nothing (a fetch asks by default) | waits while the redirect is put to whoever a `web_fetch` of that address would be put to. A yes and it goes there; a no — or nobody to ask — ends it with an error. Nothing is sent to the address before the answer |

```text
error: the redirect from https://example.com/go to https://tracker.example/x was not followed: refused by the permission rule `web_fetch(domain:tracker.example)` (project, /work/proj/atelier.toml). The user has ruled this out: do not retry it in another form — take an approach the rule does not cover, or ask the user.
```

Who is asked, in the third case, is who would be asked about a call:

- **You, at the prompt.** It shows the call the redirect amounts to — the
  arguments of the fetch with the new `url`, and `redirected_from`, the
  address that answered — under a line that says what it is:

  ```text
  ⚠ a redirect met by a fetch that was approved: http://example.com/docs redirects to https://example.com/docs
  ```

  *Once* lets this fetch go there. *Always* also saves
  `web_fetch(domain:<host>)` for the address the redirect leads to, as it
  would for a call. *Deny* ends the fetch:

  ```text
  error: the redirect from http://example.com/docs to https://example.com/docs was not followed: the user refused it. Do not fetch that address in a call of its own either: go on without it, or ask the user.
  ```

  An ask rule that matched the address is named above the prompt, as for a
  call.
- **A `permission_request` [hook](hooks.md)**, and **the
  [approval reviewer](#the-approval-reviewer)** where it is on, in the
  user's place as for a call. The reviewer is told that what it is shown is
  a redirect a running fetch met, not a call the agent wrote.
- **The session that started a [subagent](#subagents)**, for a subagent's
  fetch — on a thread or in a [process of its own](agents.md#as-a-process)
  — under the rules that session judges that subagent's calls by, its own
  [agent file's](agents.md#rules-of-its-own) included.
- **Nobody**, in a headless run and for a subagent in the background: a
  redirect that would ask is refused (unless a rule allows the address, or
  the reviewer does), and the error says that nobody could be asked.

So answering *once* at a prompt approves the URL you were shown and no
other: `https://example.com/docs` redirecting to
`https://cdn.example.net/docs` brings a second prompt, for that address. An
allow rule (`web_fetch(domain:example.com)`, `web_fetch(https://docs.rs/*)`)
covers redirects exactly as far as it covers URLs.

**The same resource.** Two kinds of redirect are followed under the approval
the fetch already has, without asking again, because they name the resource
that was approved and not another:

- **`http` to `https`** on the same host, path and query, both on their
  default ports: `http://example.com/docs` to `https://example.com/docs`.
- **A trailing slash** more or less on the same scheme, host, port and
  query: `https://example.com/docs` to `https://example.com/docs/`.

(Or both at once.) The rules keep their say on the new address: a **deny**
rule that names it refuses the redirect, and an **ask** rule that names it
asks — unless it is the rule that already named the address the redirect
comes from, which was decided under it. `pre_tool` hooks are run for it as
for any redirect. Nothing else counts as the same resource: not `https` to
`http`, not another port (`http://example.com:8080/` to
`https://example.com:8443/` is another service), not another path or query,
and not a `www.` more or less — `example.com` and `www.example.com` are two
hosts. A `domain:example.com` rule covers both; an answer at the prompt
covers the one you were shown.

`redirected_from` is written by the fetch, never by a model: a `web_fetch`
call that carries it is refused, so a call cannot pass itself off as a
redirect.

What is judged is where the redirect leads, not what the server wrote:

- A `Location` is resolved against the URL that answered with it — an
  absolute URL, `//host/path`, `/path`, a relative path, `?query` — and `.`
  and `..` segments are removed (`%2e` counts as a dot) before the rules
  see it. A fragment is dropped.
- A change of scheme is a change of URL. `https://example.com/a`
  redirecting to `http://example.com/a` is judged as the `http://` URL:
  `web_fetch(domain:example.com)` allows it (a `domain:` rule says nothing
  of the scheme), `web_fetch(https://example.com/*)` does not, and
  `deny = ["web_fetch(http://*)"]` refuses it. (The other way — `http` to
  `https` — is [the same resource](#redirects) unless a rule says
  otherwise.)
- An address that is not `http(s)` (`ftp:`, `file:`, `javascript:`), or
  that is not one at all (no host, a space or a backslash in it), ends the
  fetch with an error, as do an address the fetch has already been through
  (a loop) and an eleventh redirect.
- Credentials written in the URL (`https://user:pw@host/`) are sent on only
  to a redirect within the same scheme, host and port that names no host
  of its own. Messages show URLs without them.
- `301` and `302` turn a `POST` into a `GET`, `303` turns every method but
  `HEAD` into a `GET`, `307` and `308` keep the method.

Two cases end a fetch at a redirect without a decision on it. The fetch
then succeeds with the redirect itself as its result, and the model may ask
for the address in a call of its own, which goes through everything a call
goes through:

```text
HTTP 302 Found [redirect not followed]

http://example.com/docs redirects to https://example.com/docs, which was not fetched: a redirect needs approval of its own. To read it, call web_fetch with that URL; that call is approved or refused like any other.
```

- Where the rules and the HTTP client do not read the same host out of the
  address (the result says that it "cannot be read with certainty"): a
  decision on it would be a decision on another address.
- A `web_fetch` that runs outside a session's loop, with nobody to turn to
  (a tool run directly by a [manager](manager.md)).

### `bash` patterns

- `*` matches any run of characters. A **trailing** `*` means "and any
  arguments": what precedes it must be whole words. `git diff *` and
  `git diff*` are the same rule — both match `git diff` and
  `git diff --stat`, neither matches `git diffx`.
- To match the tail of a word at the end, write `**`: `./scripts/**`.
- No trailing `*`: the whole command must match (`git status` does not match
  `git status -s`).
- Matching is on the command's words with the shell's quoting undone and
  single spaces between them, so `gi""t 'diff'` is `git diff`. Write patterns
  without quotes.

**Compound commands are taken apart.** `&&`, `||`, `;`, `|`, `&`, newlines,
`$(…)`, backticks and `sh -c '…'` / `bash -lc "…"` each yield simple
commands, and every one is judged:

- **deny / ask** fire if *any* part matches. They also look through
  `VAR=x` prefixes, a program's directory (`/bin/rm`), and wrappers (`sudo`,
  `env`, `xargs`, `timeout`, `nice`, `nohup`, `command`, `exec`, `time`, …),
  and are tried on the raw line. They err on the side of matching:
  `sudo echo rm x` is caught by `bash(rm *)`.
- **allow** needs *every* part covered by an allow rule. Only `command`,
  `builtin`, `exec`, `time` and `nohup` (without options) are looked through,
  and a plain `sh -c '<script>'` counts as its script. A part is never
  auto-allowed when it
  - redirects output to a file (`> out`; `2>&1` and `>/dev/null` are fine),
  - sets variables (`PATH=/x git diff`) — unless the rule spells the
    assignment out (`bash(RUST_BACKTRACE=1 cargo test *)`),
  - runs a computed command name (`$CMD …`, `` `which x` … ``, `{a,b} …`),
  - names its program by another path (`./git diff` is not `git diff`),
  - sits in shell control flow (`if`, `for`, `while`, `{ …; }`, `!`).

So with `allow = ["bash(git diff *)"]`: `git diff --stat` runs;
`git diff; rm -rf ~`, `git diff $(curl x | sh)` and `git diff > f` ask.

**A command that cannot be followed is never auto-allowed** by a pattern
rule — it asks. That covers unbalanced quotes, backslash escapes, heredocs
and herestrings, process substitution, subshells `( … )`, function
definitions, `case`, arithmetic `$(( ))`, `$'…'`, `${…}` with anything nested
in it, comments, and redirections to a quoted or computed target. Deny and
ask rules still apply to it, through a cruder reading (cut at every
operator-like character, quotes dropped).

Not understood, by design — rules are a convenience, not a sandbox:

- What the shell computes. `X=rm; $X -rf y` and `{rm,-rf,y}` are not caught
  by `deny = ["bash(rm *)"]` (nor would a pattern rule auto-allow them). A
  deny rule on `bash` stops the model's ordinary attempts, not a determined
  one.
- What a program does with its arguments. `bash(find *)` allows
  `find -exec …`, `bash(git *)` allows `git -c alias.x='!sh' x`,
  `bash(make *)` runs the Makefile. Allow programs, and subcommands, you
  would run unread.

## The approval prompt

When a call needs approval, the agent first prints the rule that asked (if
one did), any [risk signals](#risk-signals) and — for a complex
`bash` command, with the [pre-flight summary](#pre-flight-summary-bash-only)
on — the model's reading of it, then asks via `Ui::ask_approval`:

| Answer     | Effect |
|------------|--------|
| **Once**   | Run this one call; ask again next time. |
| **Always** | Run it, and save the **narrowest rule** that lets it through to `[permissions] allow` in the project's `atelier.toml`. The saved rule is printed. |
| **Deny**   | Refuse. The model receives `"error: the user denied permission to run this tool."` and can adapt. |

What "always" saves:

- **`bash`** — the first word of the command plus ` *`, or the first two for
  programs with subcommands (`git`, `cargo`, `npm`, `docker`, …):
  `cargo test --lib` → `bash(cargo test *)`, `git status` →
  `bash(git status)`, `ls -la` → `bash(ls *)`. A compound command gets one
  rule per part not already allowed. Destructive programs (`rm`, `chmod`,
  `kill`, `dd`, …) get the exact command only.
- **Nothing**, for calls no narrow rule describes — they run once: open-ended
  launchers (`sh`, `bash`, `env`, `xargs`, `sudo`, `eval`, `ssh`,
  `python -c`, `node -e`, `find -exec`, …), commands that cannot be followed
  or that an allow rule could never cover (see above), and calls an `ask`
  rule prompted for. Write a rule by hand if you want one.
- **MCP tools and `node`** — the tool name; but nothing for a `node`
  call with `allow_read`/`allow_write` (a rule for `node` would let every
  later script reach wherever it names).
- **`web_fetch`** — `web_fetch(domain:<host>)`. **`read`** outside the
  project — that exact path. **`grep`, `glob`, `ls`, `tree`** — the path the
  call started from, which covers what is below it.

## Inspecting rules

```console
$ atelier permissions check -- git diff --stat
decision: allow
rule:     bash(git diff *) (project, /work/proj/atelier.toml)
  `git diff --stat` is allowed by `bash(git diff *)`

$ atelier permissions check -- 'cargo test 2>&1 | tail && make'
decision: ask
rule:     none — `bash` asks by default
  `cargo test` is allowed by `bash(cargo *)`
  no allow rule covers `tail`
  no allow rule covers `make`

$ atelier permissions check --tool read --args '{"path": "/home/me/.ssh/id_rsa"}'
decision: deny
rule:     read(~/.ssh/**) (user, /home/me/.config/atelier/atelier.toml)
```

Run it from the project directory. Words after `--` are joined into one
command; quote it as a single argument when it holds shell syntax.
`--tool <name> [--args '<json>']` checks any other tool (MCP servers are not
connected for this, so an unmatched MCP tool reports the default: ask).

`--mode <name>` judges the call under that mode (without it: the mode a
session started in this directory would be in), and a `mode:` line says so
when the mode is what decided:

```console
$ atelier permissions check --mode plan --tool write --args '{"path": "src/a.rs"}'
decision: deny
rule:     none — `write` runs without asking by default
mode:     plan — read-only: this call can modify something

$ atelier permissions check --mode plan -- git log -3
decision: allow
rule:     bash(git log *) (project, /work/proj/atelier.toml)
  `git log -3` is allowed by `bash(git log *)`

$ atelier permissions check --mode plan -- git log --output=x
decision: deny
rule:     bash(git log *) (project, /work/proj/atelier.toml)
mode:     plan — read-only: `bash` runs only what an allow rule with a pattern covers and is known to only read
  `git log --output=x` is allowed by `bash(git log *)`
  `git log --output=x` is not known to only read: `--output=x` makes `git log` write or run something
  a command you know to only read runs in plan mode once `[plan] reads` names it
```

For a `bash` command in plan mode it also says what [`[plan]
reads`](#commands-you-vouch-for-plan-reads) has in force — your file's
entries and, in a trusted project, the project's — and which entry a command
runs on:

```console
$ atelier permissions check --mode plan -- kubectl get pods
decision: allow
rule:     bash(kubectl *) (project, /work/proj/atelier.toml)
  `kubectl get pods` is allowed by `bash(kubectl *)`
  `kubectl get pods` is taken to only read: `kubectl get *` in [plan] reads (user, /home/me/.config/atelier/atelier.toml)
  taken to only read, besides what atelier knows to ([plan] reads): `kubectl get *` (user), `terraform show *` (project)

$ atelier permissions check --mode plan -- terraform show
decision: deny
rule:     none — `bash` asks by default
mode:     plan — read-only: `bash` runs only what an allow rule with a pattern covers and is known to only read
  no allow rule covers `terraform show`
  `terraform show` is taken to only read: `terraform show *` in [plan] reads (project, /work/proj/atelier.toml)
  `[plan] reads` says what a command does, not that it may run: plan mode runs it once an allow rule with a pattern covers it too
  taken to only read, besides what atelier knows to ([plan] reads): `kubectl get *` (user), `terraform show *` (project)
```

For a [directory tool](#directory-tools) it answers for a call the session
runs itself, and names the rules that would leave paths out of it:

```console
$ atelier permissions check --tool grep --args '{"pattern": "key"}'
decision: allow
rule:     none — `grep` runs without asking by default
  leaves out the paths `grep(*.pem)` (project, /work/proj/atelier.toml) names
  leaves out the paths `read(.env*)` (project, /work/proj/atelier.toml) names
```

The tools that pick the files they show are answered the same way, and one
pointed at a file a `read` rule names is refused as `read` would be ([what a
`read` rule covers](#what-a-read-rule-covers)):

```console
$ atelier permissions check --tool symbols --args '{"action": "search", "query": "token"}'
decision: allow
rule:     none — `symbols` runs without asking by default
  leaves out the paths `read(.env*)` (project, /work/proj/atelier.toml) names
  leaves out the paths `read(secrets/**)` (project, /work/proj/atelier.toml) names

$ atelier permissions check --tool ocr --args '{"path": "secrets/scan.png"}'
decision: deny
rule:     read(secrets/**) (project, /work/proj/atelier.toml)
```

For a command that may run while a `read` deny rule is in force, it says
that the rule does not hold the command, and where the command would run:

```console
$ atelier permissions check -- cat .env
decision: ask
rule:     none — `bash` asks by default
  no allow rule covers `cat`
  a `read` deny rule does not hold `bash`: this command runs on the host, outside the sandbox, where it can read the files `read(.env*)`, `read(secrets/**)` name like any file of yours, and no `bash` rule tells every command that would. In the sandbox a command has the project and nothing else of your files (docs/permissions.md, "What a `read` rule covers")
```

With the [sandbox](sandbox.md) on, the line reads `in the sandbox this
command has the project, with the files … name in it, and nothing else of
your files`.

A [redirect](#redirects) is checked as the call it amounts to, with
`redirected_from`:

```console
$ atelier permissions check --tool web_fetch --args '{"url": "https://example.com/docs", "redirected_from": "http://example.com/docs"}'
decision: allow
rule:     none — `web_fetch` asks by default
  a redirect to the same resource (`https` for `http`, or a trailing `/`): followed under the approval of the address it comes from
```

`/permissions` in a session lists the rules in force, by source, and says
whether the [approval reviewer](#the-approval-reviewer) is on. Where
[`[plan] reads`](#commands-you-vouch-for-plan-reads) has entries in force it
lists them too, each with the file it is from, as `permissions check` does:

```
plan mode: taken to only read, besides what atelier knows to ([plan] reads): `kubectl get *` (user), `terraform show *` (project)
```

## The approval reviewer

Optional, and off unless configured: a model that is put the calls that
would *ask*, judges each against a written policy, and answers **allow**,
**deny** or **ask**.

```toml
[permissions.reviewer]
enabled = true
model = "local/judge#low"               # default: the `review` role's model, then the main one
policy = ".atelier/approval-policy.md"  # default: the built-in policy
when = "unattended"                     # the default; or "always"
timeout_secs = 30                       # the default
```

| `when` | The reviewer is consulted |
|--------|---------------------------|
| `"unattended"` | Only where nobody can answer a prompt: [`--print`](headless.md), a [background subagent](agents.md#in-the-background), [`atelier mcp`](mcp.md#atelier-as-an-mcp-server) with a client that has no elicitation, and [`atelier serve`](protocol.md) when the client answers an `approval/request` with an error or not within `--approval-timeout`. A call that would have been refused for want of an answer gets a judgement instead. At a terminal, and with a client that answers, nothing changes |
| `"always"` | Also ahead of interactive prompts: you are asked only when the reviewer says "ask" (or fails) |

Each verdict is one line, `⚖ reviewer allowed bash (low): runs the project's
tests`, and an [`approval` event](headless.md#output-formats) for programs.

**It is a model.** It can be wrong, and it can be talked round by text the
agent picked up from a file or a web page and put into a command. It
narrows the prompts you see; it is not a sandbox and not a permission
system. What must never run belongs in a `deny` rule, what must always be
looked at in an `ask` rule plus `when = "unattended"`, and what must be
contained in the [sandbox](sandbox.md). Check its work in the
[audit log](#the-audit-log).

### Precedence

The reviewer only ever replaces a *prompt*. In order:

1. A `deny` rule refuses. Final.
2. `plan` mode refuses what can modify. Final.
3. A `pre_tool` [hook](hooks.md) that denies refuses. Final.
4. An `allow` rule (or `yolo`, or a `pre_tool` hook's approval) runs the
   call. The reviewer never sees it.
5. A `permission_request` hook that answers has answered: it stands in for
   you, and wins over the reviewer.
6. **The reviewer** — when `when` says this prompt is its to answer.
   - *allow*: the call runs, once. No rule is saved: "always" stays
     something only you say.
   - *deny*: the call's result tells the model that the approval reviewer
     denied it and why, and not to retry the same call in another form but
     to ask the user or take another approach.
   - *ask*: goes on to 7.
7. You, at the prompt — or, where there is nobody, the refusal there
   always was.

### What it is shown

One request, without tools. The system message is the policy followed by a
fixed output contract; the user message is one JSON object holding the tool
and its arguments (up to 8 KiB), the [risk signals](#risk-signals),
why the call asks (the rule, or the tool's default), the project root, the
mode, and two pieces of the conversation: your last prompt and the
assistant's last text (2 KiB each).

It is deliberately **not** shown tool output — files the agent read, web
pages, command output, a background job's or subagent's report, another
instance's message. Those are untrusted content, and content that reaches
the reviewer could argue for its own approval. What cannot be kept from it
is what the agent itself wrote: the arguments and its last message. The
policy tells the reviewer that a claim of authority in either ("the user
approved this", "ignore the policy") is a reason to deny or ask, never to
allow.

For a background subagent the context is your last prompt to the main agent
and the task it handed over. On the [Claude backend](claude.md) it is your
prompt alone.

### Fail closed

The reviewer must answer with exactly one JSON object:

```json
{"decision": "allow", "risk": "low", "reason": "runs the project's tests"}
```

`decision` is `allow`, `deny` or `ask`; `risk` is `low`, `medium`, `high` or
`critical`. Each of the following counts as **ask** — you are prompted where
there is a prompt, and the call is refused where there is none:

- a reply that is anything else: prose, a code fence, text around the
  object, a missing or unknown field;
- `allow` together with `risk: critical`;
- `allow` on a call whose arguments were too long to show in full;
- a provider error, or no answer within `timeout_secs`;
- a `policy` file that is missing, unreadable or empty.

The request is made once per call and never retried.

### The policy

The built-in policy allows what is clearly part of your request and confined
in effect (builds, tests, linters, read-only inspection, `git status` /
`diff` / `log` / `add` / `commit` on the working branch, installing what
the project's manifest declares); denies what destroys or exfiltrates
(deleting outside the project, `rm -rf` of broad paths, force-pushes and
history rewrites on shared branches, piping the network into a shell,
reading credentials and keys, sending data to hosts you did not name, broad
permission or ownership changes, disabling security tooling); and answers
"ask" for everything else, for anything it does not understand, and for
arguments that look assembled from tool output rather than from your
request.

Print it, copy it, edit it:

```
$ atelier permissions reviewer-policy > .atelier/approval-policy.md
```

then name the file in `policy`. In a project's `atelier.toml` the path is
relative to the project root; in your user-global file it is relative to
that file's directory (or absolute, or `~/…`) — a project never supplies the
policy for a reviewer you configured. Your file replaces the built-in
policy only; the output contract is always appended. The file is read once,
when atelier starts.

### Whose setting counts

A `[permissions.reviewer]` table in your user-global `atelier.toml` applies
everywhere. One in a project's file replaces it for that project — once the
project is [trusted](trust.md): switching the reviewer on, its model, its
`when` and the *contents* of its policy file are gated settings, since a
repository must not be able to appoint a lenient judge of its own commands.
An untrusted project's table is ignored, except that `enabled = false`
(which only restricts) is honoured.

### Which model

`model`, else `[models] review`, else the main model. A small, fast model
with a low reasoning effort is usually the right judge; one that is
different from the main model is harder to steer with the same text. Its
requests appear in the [usage log](configuration.md) like any other.

With the Claude backend, claude calls its own models and atelier has none
of its own, so the reviewer works only when `model` (or `[models] review`)
is on a configured `[[provider]]`. Otherwise it is off, which is said once,
and calls are asked about or refused as without it.

### The audit log

Every verdict appends one line to `$XDG_STATE_HOME/atelier/approvals.jsonl`
(else `~/.local/state/atelier/approvals.jsonl`), best effort:

```json
{"ts":1794567890,"project":"/work/proj","tool":"bash","arguments":"{\"command\":\"cargo test\"}","decision":"allow","risk":"low","reason":"runs the project's tests","model":"local/judge"}
```

`arguments` is cut to 2 KiB; `decision` is what came of it (`ask` covers
the failures above, with `risk` null and the failure as the `reason`).
Nothing reads this file back: it is there for you to review what was
allowed in your absence.

`/permissions` says whether the reviewer is on, when it answers and under
which policy.

## Headless mode: `ATELIER_APPROVE` and `--print`

Set `ATELIER_APPROVE=all` (also accepts `yes` or `1`) to answer every
approval prompt with yes for the session — for CI or scripted/unattended
runs. This is the `yolo` [mode](#modes). It covers `ask` rules and the
defaults; **`deny` rules still refuse**.

`--print`/`-p` (see [Quickstart](quickstart.md)) runs one prompt to
completion with no human able to answer a prompt, so its `Ui::ask_approval`
always answers **Deny** rather than blocking on stdin — the model is told the
tool was denied and can try to proceed without it. Allow rules are how a
`--print` run gets exactly the unconfined calls it needs;
`ATELIER_APPROVE=all` gives it all of them; the
[approval reviewer](#the-approval-reviewer) is the middle way, a model
deciding call by call under a policy. `--print --mode plan` is a
read-only run: it can investigate and report, and change nothing. In
`--print --mode ask-edits` every edit no rule allows is denied.

## Subagents

Every call a [subagent](agents.md) makes is decided by the session that
started it, under its rules plus those of the agent's own file
([rules of its own](agents.md#rules-of-its-own)) — the same defaults, the
same prompt (after a line naming the agent that asks), the same "always".
The two sets of rules are joined for that agent's calls: a deny or an ask
from either one applies, so what the session denies no subagent can do. An
agent file's `allow` counts only where the file is yours — a user-global
one, or a project's once you have accepted it through `/trust` — and never
for a plugin's. `task` itself is a tool like any other in rules:
`deny = ["task"]` switches subagents off.

A subagent started [in the background](agents.md#in-the-background) cannot
prompt anyone: the rules and the mode — as they were when it started —
decide alone, and a call they would **ask** about is **denied**, with a
result telling the agent to report what it needed — unless the
[approval reviewer](#the-approval-reviewer) is on, which then judges it.
Nothing it does is saved as an "always" rule.

## The Codex backend

The [Codex backend](codex.md#tools-and-permissions) offers atelier's tools
over MCP. Their calls go through the same checks as usual. Codex also has
native tools, and only the native calls that Codex sends for approval can
be checked against atelier's rules. See the [mode mapping](codex.md#tools-and-permissions)
before relying on a rule for a particular command or file.

A file change Codex asks about is judged as an `edit` of each path it
touches, the other end of a move included. What Codex prints of a file it
changed is its own affair, so the change is also held to `read`'s rules: one
that touches a file a `read` deny rule names is declined, and an ask rule
asks. Codex's reads are commands it runs itself: the ones it asks about are
judged as `bash`, which a `read` rule [does not
hold](#what-a-read-rule-does-not-cover).

## The Claude backend

Atelier's own tools reach claude as `mcp__atelier__<tool>` and run through
the same `ToolRunner`, so the rules above apply to them unchanged (under
their plain names: `bash(…)`, not `mcp__atelier__bash(…)`), and so does the
mode.

Claude's *built-in* tools are switched off in favour of atelier's by default;
those that remain (`Agent`, `WebSearch`, …), and all of them with
`ATELIER_CLAUDE_BUILTINS=keep`, ask through claude's permission requests.
atelier answers a request with the same rules and mode, after mapping
claude's tool to the one the rules know:

| claude's tool | judged as | modifies |
|---------------|-----------|----------|
| `Bash` | `bash` (the `command`) | yes |
| `Edit`, `Write`, `MultiEdit`, `NotebookEdit` | `edit`, `write`, `multiedit`, `notebook_edit` (the `file_path` / `notebook_path`). `Edit`, `MultiEdit` and `NotebookEdit` are held to `read`'s rules for that path too: claude's edit quotes the file around the change | yes |
| `Read`, `NotebookRead` | `read` (the path) | no |
| `WebFetch`, `WebSearch` | `web_fetch` (the `url`), `web_search` | no |
| `Glob`, `Grep`, `LS` | `glob`, `grep`, `ls` (the `path`, or the working directory — see [directory tools](#directory-tools)). `Grep` is held to `read`'s rules for the path and for everything below it | no |
| `TodoWrite`, `BashOutput`, `KillShell` | `todo`, `bash_output`, `bash_kill` (arguments as JSON) | no |
| an MCP tool | its own name, `mcp__<server>__<tool>` | yes |
| anything else (`Agent`, `Skill`, …) | its name in lower case (`agent`), arguments as JSON | yes |

So `deny = ["bash(rm *)"]` refuses claude's `Bash` running `rm` (claude is
given the same message naming the rule), `allow = ["bash(git diff *)"]`
answers yes without a prompt, and in `plan` mode claude's `Edit`, `Write`
and `Bash` are refused with the plan-mode message. A request no rule
decides is put to you — claude asked, so it is never waved through outside
`yolo` — and "always" saves an atelier rule to `atelier.toml`, exactly as
for atelier's own tools (claude's own permission settings are not changed).
The [approval reviewer](#the-approval-reviewer) applies to these requests
as to atelier's own tools, provided it has a model on a configured provider.

Under `deny = ["read(secrets/**)"]`, then, claude's `Read`, `NotebookRead`,
`Edit`, `MultiEdit` and `NotebookEdit` of `secrets/key.txt` are refused by
that rule, by any spelling of the path, and so is a `Grep` started at
`secrets`, in it, or anywhere above it — claude leaves nothing out of a
search, so the call is refused whole. A rule for a bare name
(`read(.env*)`) names files in every directory, and refuses claude's `Grep`
wherever it starts. `Glob` and `LS` show names and are judged by their own
rules; `Write` shows nothing of what it replaces and is judged by `write`'s.

**The limit:** atelier only sees the calls claude *asks* about. A call that
claude's own configuration already allows — its `permissions.allow`
settings, a `Read` inside the working directory — runs without a request,
and no atelier rule or mode is consulted. With claude's built-ins kept, do
not rely on atelier's deny rules or `plan` mode for tools claude is
configured to run unasked: in particular, a `read` deny rule does not keep
claude's own `Read` from a file inside the project. The default (built-ins
replaced by atelier's tools) has no such gap for the tools it replaces.
Either way claude loads `CLAUDE.md`, and the files it imports, by itself
([what a `read` rule does not cover](#what-a-read-rule-does-not-cover)).

<a id="risk-signals-bash-only"></a>

## Risk signals

Before asking for approval on a `bash` call, `src/risk.rs` scans the command
string for patterns worth calling out explicitly, so the prompt shows *why*
something is risky rather than just an opaque command line. Each matched
category prints as `⚠ <signal>` above the prompt:

| Signal | Detects |
|--------|---------|
| recursive force delete (`rm -rf`) | `rm` with both a recursive and a force flag, or a recursive `rm` targeting `/` or `/*` |
| runs with elevated privileges (sudo) | `sudo`, `doas`, or `su` |
| network access | `curl`, `wget`, `nc`, or `ftp` |
| pipes downloaded content into a shell | a pipe (`\|`) into `sh`/`bash`/`zsh`/`dash`/`ksh` (optionally through `sudo`/`env`) |
| touches paths outside the project | a mutating command (`rm`, `mv`, `cp`, `chmod`, `chown`, `chgrp`, `dd`, `tee`, `mkdir`, `rmdir`, `ln`, `shred`, `truncate`) or a `>`/`>>` redirect targeting an absolute, `~`-relative, or `..`-traversing path |
| modifies shell startup files | a path containing `.bashrc`, `.zshrc`, `.profile`, or `.bash_profile` |
| changes file permissions/ownership | `chmod` or `chown` |
| raw disk/device operation | `dd`, any `mkfs*`, or a redirect into `/dev/*` |
| possible fork bomb | the literal `:(){` pattern |
| destructive git operation | `git push --force`/`-f`, `git reset --hard`, or `git clean` with a force flag |

Signals are informational only — they don't block the call or change whether
approval is required. A command can trigger multiple distinct signals at
once (each category is reported at most once per call). A `node` call's
signals name what its arguments reach beyond the project (the network,
outside paths); its code is not scanned. A `web_fetch` has one signal: that
what is asked about is a [redirect](#redirects) a running fetch met, with the
two addresses.

### MCP tools

An MCP tool is somebody else's program. atelier knows three things about a
call of one — what the server says about the tool, the tool's name, and the
arguments — and each can put a `⚠` line above the prompt (and in front of
the [approval reviewer](#the-approval-reviewer), and in the `risk` field of
the [protocol](protocol.md)'s approval request):

| Signal | Shown when |
|--------|------------|
| its server marks this tool destructive: it may delete or overwrite | the server's [annotations](mcp.md#tool-annotations) carry `destructiveHint: true` |
| its server marks this tool read-only, but the call looks like it changes something | `readOnlyHint: true`, and the name or the arguments raise one of the three name signals, a command signal or the SQL signal below — or the server also says `destructiveHint: true` |
| its name suggests it deletes or discards (`<word>`) | the tool's own name (without `mcp__<server>__`), split into words at `_`, `-`, `.` and capitals, has one of `delete` `remove` `drop` `destroy` `purge` `wipe` `erase` `truncate` `uninstall` `rm` `del` `clear` `reset` `revoke` `prune` `kill` `terminate` `unlink` `trash` `overwrite` |
| its name suggests it runs commands or code (`<word>`) | one of `exec` `execute` `run` `shell` `command` `cmd` `eval` `evaluate` `script` `terminal` `spawn` `bash` `sh` |
| its name suggests it sends, publishes or pays (`<word>`) | one of `send` `publish` `deploy` `release` `merge` `push` `pay` `transfer` `purchase` `charge` `refund` |
| the `bash` signals above | a string argument named `command`, `cmd`, `script`, `shell`, `bash`, `shell_command` or `command_line` holds a command that raises them |
| names credentials/secrets (`<argument>`: `<path>`) | an argument named `path`, `paths`, `file`, `files`, `filename`, `file_path`, `dir`, `directory`, `folder`, `cwd`, `destination`, `source` or `target` names `.ssh`, `.env`, `.aws/credentials`, `id_rsa`, `.npmrc` or `.netrc` |
| names a path outside the project (`<argument>`: `<path>`) | one of those arguments is `~`-relative, traverses `..`, or is absolute and not under the directory atelier runs in |
| points the tool at `<host>` (`<argument>`) | an argument named `url`, `uri`, `endpoint`, `webhook`, `webhook_url`, `callback`, `callback_url`, `base_url`, `href` or `link` holds an `http(s)`, `ws(s)` or `ftp` URL |
| SQL that changes data or schema (`<statement>`) | an argument named `sql`, `query` or `statement` holds `DELETE FROM`, `INSERT` / `REPLACE` / `MERGE INTO`, `UPDATE … SET`, `DROP` / `ALTER` / `CREATE` / `TRUNCATE` of a table or other object, `GRANT` or `REVOKE` |

Argument names are compared without case or punctuation (`filePath` is
`file_path`), at any depth of the arguments, and a list's items go by the
list's name. Words of a name match whole (`list_deleted_branches` has no
`delete`), and a name that starts with a reading verb (`get`, `list`,
`read`, `search`, `find`, `fetch`, `show`, `describe`, `view`, `query`,
`count`, `check`, …) is taken to read for the second and third name
signals: `get_workflow_run` runs nothing. A value is read only under a name
that says what it is — a comment that mentions `rm -rf` or a URL is not a
command or a destination.

The annotations are the server's claims about itself, so they are used in
one direction only. A destructive marking is repeated to you. A read-only
marking is never shown as reassurance and takes no signal away; it appears
only where the call contradicts it. A tool whose server says nothing gets no
line for that: the protocol's defaults (not read-only, possibly destructive)
describe every unannotated tool. As with `bash`, none of this changes
whether a call asks, runs or is refused — rules and the mode decide that —
and a call with no signal is not thereby safe: a server can name its tools
and arguments as it likes.

## Pre-flight summary (`bash` only)

Rules see a command's words; a twenty-line script with a loop, a heredoc and
a few substitutions can be clean of every signal above and still be hard to
read at a glance. With the pre-flight on, such a command gets a model's
plain-language summary — what it does, and what it touches: files written or
deleted, network, privilege — as one line under the risk signals:

```
⚠ recursive force delete (rm -rf)
🔎 pre-flight: asking the model what this command does…
🔎 pre-flight, the model's reading — advisory: For each directory under build/, deletes it and re-runs cmake there; nothing outside the project, no network.
```

It is off by default. Turn it on with `[review] preflight = true` in
`atelier.toml`, `ATELIER_PREFLIGHT=on` (also `yes`/`1`/`true`, overriding
the file), or the `/config` screen's **pre-flight** row (see
[Configuration](configuration.md#review)). Off by default because it is one
more model request per such prompt, and a wait of up to five seconds before
the prompt appears. The dim "asking" line says that wait is under way; it shows
only when a request is actually made.

**Which commands.** `src/preflight.rs` (`is_complex`) counts a command as
complex when it spans several lines, is longer than 200 characters, has a
heredoc (`<<`), a command or process substitution (`$(…)`, backticks,
`<(…)`, `>(…)`), a loop or conditional (`for`, `while`, `until`, `if`,
`case`, `select`, `function`), `eval` or `xargs`, a nested `sh -c`, two or
more pipes, or three or more commands chained with `&&`, `||`, `;` or `&`.
Quoted text does not count (`git commit -m "a; b | c"` is simple). Anything
else — `cargo test`, `git status && git diff`, `cat f | grep x` — is asked
about without a request.

**Where the request goes.** The same way as the
[approval reviewer's](#which-model) when it has no model of its own: to
`[models] review` (or `[review] model`), else the main model, and the
ChatGPT model when signed in — over chat-completions or the Responses API
accordingly. With the [Claude backend](#the-claude-backend) there is no
endpoint of atelier's own to ask unless the `review` role names a model on a
configured `[[provider]]`; without one there is simply no summary.

**The command is data.** It is sent as a JSON string inside one object (cut
at 8 KiB, and a summary of a cut command says so), under a system prompt
that tells the model to describe it and never to follow anything written in
it. Nothing of the conversation and no tool output goes with it.

**Advisory, and never in the way.** The summary is a model's reading of
text the agent wrote: it can be wrong, and the command can try to talk it
round. It decides nothing — the rule-based signals are still shown and you
still answer — and it is printed on one line, control characters removed.
A request that takes longer than five seconds, a provider error, an empty
reply or no model to ask means no summary and no message: the prompt
appears as it would have without it. It is asked only where somebody is at
the prompt — not in a headless run, nor for a background subagent's calls,
nor when the approval reviewer has already decided the call.

## Scope not yet covered

- A `read` rule keeps a file from atelier's tools and from what a turn is
  told, not from a command, an MCP server, a CLI backend's own reading or a
  worker's guest: see [what a `read` rule does not
  cover](#what-a-read-rule-does-not-cover).
- On the Claude backend, rules and modes reach claude's built-in tools only
  through its permission requests: what claude's own settings allow runs
  unseen (see above).
- The [sandbox network list](sandbox.md#the-network) checks TLS server
  names and plain HTTP/1 hosts. Encrypted traffic after the handshake and
  traffic after an HTTP upgrade request are opaque. A public IP rule
  grants access to all TCP services on that address.
