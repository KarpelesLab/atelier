# Delegating edits to Azusa workers

In a Git checkout, Atelier starts in **`delegate` mode** by default. The main
agent can investigate the project, read GitHub issues, run tests in a
disposable guest and review changes. A standalone Codex or Claude Code
process does the editing in its own AzusaOS guest. Returning a result
leaves your branch, index and working files alone.

## Getting started

Atelier launches [nixvm](https://github.com/KarpelesLab/nixvm) directly
at `/pkg/main/app-emulation.nixvm.core/bin/nixvm`. Set `ATELIER_NIXVM_BIN`
to override that path. If the launcher is unavailable, worker calls fail
and the host checkout stays read-only.

You need nixvm 0.0.17 or later with Azusa support, Git and the Linux CLI
for your worker. If building nixvm from source, enable its `apkg` feature.
The first boot can download Azusa packages into nixvm's cache. Atelier's
optional Rust `sandbox` feature is independent of this workflow.

```sh
atelier doctor --offline
atelier
```

For example, ask the main agent to “Inspect issue 42, delegate a fix, run
the regression test on the result and show me the diff before merging.”

Explicit [mode choices](permissions.md#selecting-a-mode) take precedence.
Use `--mode auto-edit` to restore ordinary local edits. A project file needs
[trust](trust.md) to switch back to host editing when delegation would
otherwise be the default.

The guest selects [development tools](worker-environments.md) from tracked
manifests, including Rust, Go, Node.js, Python and C/C++ build tools. Test
the available versions with `vm_test`. Package downloads for language
dependencies remain offline.

## Choosing a worker

The [main AI](configuration.md#main-ai) chooses a CLI for each `vm_task`.
The tool lists the available values of `agent`. A Codex session can give a
task to Claude, then ask Codex to continue from Claude's result. Each guest
gets only the selected CLI's profile and model network access.

```json
{"agent":"claude","prompt":"Fix the parser regression and commit the change"}
```

When the main AI omits `agent`, Atelier uses `ATELIER_WORKER` if set
(`codex` or `claude`). Otherwise it prefers the main CLI when available,
then Codex, then Claude. An explicit choice of an unavailable worker
fails. The main AI can still request another installed worker.

`ATELIER_CODEX_BIN` and `ATELIER_CLAUDE_BIN` override the individual
executables. Atelier finds the native Linux binary behind Codex's npm
launcher. `ATELIER_WORKER_BIN` replaces only the default worker executable.
`atelier doctor --offline` lists the paths without starting a guest or
checking credentials.

## Running and reviewing jobs

Add `"background": true` to `vm_task` or `vm_test` for [parallel work](worker-jobs.md).
Each launch returns a job ID. Use `vm_git jobs`, `wait` or `cancel` to manage
those runs. A successful edit returns a separate Git result ID for review.

Open [`/workers`](worker-review.md) in the TUI to browse running jobs,
inspect test output and review commits and diffs. Press Enter to open a
result. Use `t` to prepare a test, `b` to prepare a rebase or `m` to prepare
a merge. The merge command asks for confirmation and checks that the
reviewed result and host branch still match.

## Working with a result

The following tools are available in `delegate` mode. Normal permission
rules apply to each call. Direct host edits, host `bash`, `node`, mutating
MCP calls and ordinary `task` calls are refused even with an allow rule.

| Tool | Example arguments | Effect |
|---|---|---|
| `issues` | `{}` or `{"number":42}` | Ask to run `gh issue list` or `gh issue view 42` on the host |
| `vm_git` | `{"action":"status"}` | Inspect the host branch and working tree |
| `vm_test` | `{"command":"make test"}` | Run a shell script on a disposable offline copy of committed HEAD |
| `vm_task` | `{"prompt":"Fix the failing parser test and commit the fix"}` | Ask to start a worker with its own model access. Wait for its report and worker ID |
| `vm_git` | `{"action":"list"}` | List results, including results from earlier sessions |
| `vm_git` | `{"action":"diff","id":"<id>"}` | Review the worker's diff from the merge base. Use `log` for the commits |
| `vm_test` | `{"from":"<id>","command":"make test"}` | Test a result without touching the host checkout |
| `vm_task` | `{"agent":"codex","from":"<id>","prompt":"Cover the empty input case too"}` | Continue from that revision in a fresh guest |
| `vm_git` | `{"action":"rebase","id":"<id>"}` | Replay onto HEAD offline. Add `"onto":"<other-id>"` to combine two worker results before merging |
| `vm_git` | `{"action":"merge","id":"<id>"}` | Request a fast-forward into a clean host checkout |

A worker sees the task text and Git history. Give it all the context it
needs, including details from issues. It starts from committed files only.
Untracked files, staged edits and local build caches stay on the host. A
successful worker's remaining non-ignored edits are committed as a
checkpoint, so review generated files too. Failed runs and rebase conflicts
leave earlier results available. A worker with no changes returns its report
without creating another ref.

A merge asks by default. An allow rule for `vm_git` also authorizes merges.
For [headless runs](headless.md) allow `vm_task` explicitly if you want
workers to start unattended. This authorizes use of the worker's credentials
and model budget. The parent decides whether to launch the worker as a
whole. **Both CLIs have unrestricted tool use inside Azusa.** Atelier runs
Codex with `--dangerously-bypass-approvals-and-sandbox` and Claude with
`--dangerously-skip-permissions`. There is no worker tool allowlist.
The VM still restricts filesystem and network access. These flags apply
only to the guest processes.

Atelier reads each worker's structured CLI output, shows the answer and
adds usage reports to [session spending and statistics](configuration.md#session-spending-limit).
Use `atelier stats --project` to find the reported model names. Codex
workers can report only token counts, in which case use `codex/unknown`
in `[[price]]`. With a session budget, Atelier watches Claude's message
counts as it works. Codex workers report totals at the end of the turn.
When another job exhausts the budget, Atelier stops running AI workers.
A worker that has already reported its final result can finish packaging
its Git changes. Offline tests and rebases can continue. Usage can be
missing for cancelled runs or oversized output events (over 512 KiB).

Results are ordinary local Git refs. You can review one manually and delete
the ref when you no longer need it. Substitute the reported ID for `ID`.

```sh
git log --oneline HEAD..refs/atelier/workers/ID
git diff HEAD...refs/atelier/workers/ID
git update-ref -d refs/atelier/workers/ID
```

## What crosses the VM boundary

Atelier runs `nixvm run --azusa` once per job with a 4 GiB guest memory
budget and a one-hour timeout. The checkout lives on Azusa's temporary
filesystem at the same absolute path as on the host. Opening a session in
a subdirectory preserves that working directory. The VM's writable
`/work` share is a private staging directory, removed after the run. It
contains the input Git bundle, task text and, for coding jobs, the selected
CLI binary and a copy of just these files when present.

| Worker | Files copied | Allowed model hosts |
|---|---|---|
| Codex | `auth.json`, `config.toml` from `CODEX_HOME` or `~/.codex` | `api.openai.com`, `chatgpt.com`, `auth.openai.com` |
| Claude | `.credentials.json`, `settings.json` from `CLAUDE_CONFIG_DIR` or `~/.claude` | `api.anthropic.com`, `platform.claude.com`, `console.anthropic.com` |

The guest gets the same `HOME` path. Profile changes and refreshed tokens
are discarded. [Worker environments](worker-environments.md) keep build
caches and agent memory directories on separate per-project disks for
Codex, Claude and offline tests. Start Atelier with `ATELIER_WORKER_CACHE=0`
for a fresh environment on every run. Host keychains, SSH agents,
ambient API keys and other agents' state are unavailable. Use a dedicated
CLI profile for sensitive accounts. **Code in a coding guest can read the
copied credentials and save them to its disk.** Review the profile and the project before approving
a worker. Tests run via `vm_test` and rebases use `--no-network` and
receive no agent configuration. Projects that need external dependency
downloads may need an offline build setup.

Git is initialized afresh inside Azusa with no remote, no host config or
hooks, and Git transports disabled. nixvm limits guest network access to
the model hosts above. The only code handoff is a result bundle. Atelier
checks that its single HEAD descends from the expected base before
creating a ref. A guest cannot push to the project's remote or pull from
it. Publication stays a separate host operation.

The main agent still runs on the host. This mode governs Atelier tool calls.
Existing trusted hooks, diagnostics, language servers and external services
retain their own access. The main Codex CLI receives a read-only sandbox
with no escalation. The main Claude CLI uses Atelier's tool relay with
native tools disabled. See [Codex permissions](codex.md) and
[project trust](trust.md) before enabling additional services.

## Testing the installed CLIs

The worker tests use scripted CLIs by default. To check a real login and
tool execution, select one of the following tests explicitly. Each spends
model usage on one throwaway Git project.

```sh
ATELIER_LIVE_WORKER=codex cargo test --test workers live_model -- --ignored
ATELIER_LIVE_WORKER=claude cargo test --test workers live_model -- --ignored
```

The test uses the login file from the selected profile, without its
settings or plugins. It expects the CLI at `~/.npm-global/bin/codex` or
`~/.local/bin/claude`. Set `ATELIER_WORKER_BIN` to use another installation.
For Codex, keep the bundled `codex-code-mode-host` next to the native
executable if your distribution includes it. Atelier stages both so the
CLI can run commands. The test verifies the worker commit, advances the
fixture's branch, rebases offline and tests the result in a fresh guest.
