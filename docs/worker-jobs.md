# Running Azusa jobs in parallel

Use `background: true` on [`vm_task` or `vm_test`](workers.md) to launch
independent jobs from the same session. Each call returns a **job ID**
beginning with `job-`. Without that option the call waits for the final
report. The same approval rules apply in both cases.

For example, the main agent can make these two calls while investigating
a failure. Both guests start from committed files and get independent
checkouts.

| Tool | Arguments |
|---|---|
| `vm_task` | `{"prompt":"Fix the parser regression and add a test","background":true}` |
| `vm_test` | `{"command":"cargo test --locked --offline","background":true}` |

## Follow a run

Use `/workers` in the terminal or call `vm_git` with the arguments below.
Replace `job-…` with the complete ID returned by the launch.

| Arguments | Result |
|---|---|
| `{"action":"jobs"}` | Recent runs in this project, newest first |
| `{"action":"jobs","id":"job-…"}` | Current progress or the final report |
| `{"action":"wait","id":"job-…","wait_ms":5000}` | Wait up to five seconds and return the current status |
| `{"action":"cancel","id":"job-…"}` | Request cancellation of this guest only |

A wait defaults to 10 seconds. Use zero to poll or up to 120 seconds to
wait longer. A timeout or an interrupted wait leaves the guest running.
The status starts at `running` and ends at `completed`, `failed` or
`cancelled`. After `cancel` the status can show `cancelling` while nixvm
stops. A result that finished before cancellation remains available.
Inspect the status after a wait, especially for failed tests. The report
includes failure diagnostics. Progress keeps a rolling 4 KiB of milestones
and standard output.

Atelier announces background completions to the user and main agent.
The notice contains the run status and IDs. The full report is available
through `vm_git`. MCP clients should keep one server connection open and
poll or wait for their own jobs.

## Review and integrate

A successful coding job with changes returns a separate **worker ID** of
32 hex digits. Use that ID for `vm_git diff`, `log`, `tip`, `rebase` or
`merge`, or as `from` for another task or test. Jobs that fail, tests and
workers with no changes produce no new worker ID.

Review each result independently. To try two changes together before
touching the host branch, pass both worker IDs to `vm_git`.

```json
{"action":"rebase","id":"<second-worker-id>","onto":"<first-worker-id>"}
```

An offline guest replays the second result onto the first. Both original
refs remain available, even on conflict. Review and test the combined ID
before requesting a fast-forward. Omit `onto` to rebase onto the current
host HEAD. To ensure a merge uses the revisions you reviewed, pass
`expected_head` from the complete `vm_git head` response and `expected_tip`
from `vm_git tip`.

## Limits and lifetime

The default limit is four simultaneous background Azusa jobs, including
tests. Set `[agents] max_background` in trusted settings before starting
Atelier to change it. Zero disables background launches. Foreground calls
remain available. Each guest has its own memory budget and model usage
for coding jobs is billed separately.

Reports live in memory. Atelier retains up to 64 recent jobs per worker
registry and keeps every running job. Closing the session or leaving
delegate mode stops outstanding jobs and releases the temporary staging
directories. Git results already returned remain available through
`vm_git list` across sessions.
