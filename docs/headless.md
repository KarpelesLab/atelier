# Headless runs: `--print`

`atelier --print` (or `-p`) runs prompts to completion and exits instead of
opening the TUI/REPL. It is the interface for scripts, CI and programs that
drive atelier: stdout is a contract chosen with `--output-format`, and the
exit status says how the run ended.

A program that needs the other half of the conversation — answering
approval prompts, steering or interrupting a turn in progress, running slash
commands — wants [`atelier serve`](protocol.md) instead: the same events, as
JSON-RPC 2.0 over stdio.

```sh
atelier -p "summarize src/main.rs"                    # answer text on stdout
atelier -p < prompt.txt                               # no prompt words: read stdin
atelier -p --output-format json "list the TODOs"      # one JSON object at the end
atelier -p --output-format stream-json "fix the test" # JSON events as they happen
atelier --continue -p "keep going"                    # resume the saved session first
atelier -p -- "--verbose is ignored, why?"            # after --, nothing is an option
```

On Unix, add [`--manager-requests`](manager.md#programs-and-editors)
to handle tool approvals and questions in Atelier Manager. The original
client controls prompts and receives the results. The optional
`--approval-timeout SECONDS` bounds the wait for an answer.

## Flags

| Flag | Meaning |
|------|---------|
| `-p`, `--print` | Run headlessly. The prompt is the remaining words, joined with spaces, or all of stdin when there are none |
| `--output-format text\|json\|stream-json` | What stdout carries (default `text`); see below |
| `--input-format text\|stream-json` | Where prompts come from (default `text`: arguments or stdin); see [Multi-turn input](#multi-turn-input) |
| `--max-turns N` | Stop a prompt after N model requests; see [Step limit](#step-limit) |
| `--output-schema FILE` | A JSON Schema the final answer must satisfy; see [Structured answers](#structured-answers) |
| `--goal CONDITION` | Keep the agent working until the condition holds; see [Goals](#goals) |
| `-c`, `--continue` | Resume this directory's saved session before running (see [Sessions](sessions.md)) |
| `--` | End of options: everything after it is the prompt |

Options can come before or after the prompt, and take their value as
`--flag value` or `--flag=value`. An option atelier doesn't know is a usage
error (exit status 2), not part of the prompt — put `--` before a prompt
that starts with a dash. The headless flags are an error without `--print`.

Nothing can answer an approval prompt in this mode, so tool calls that need
approval are **denied** — the model is told and carries on without them —
unless the tool is allowed in `atelier.toml` or `ATELIER_APPROVE=all` is set
(see [Permissions](permissions.md)). With the
[approval reviewer](permissions.md#the-approval-reviewer) on, such a call is
put to a model first, which allows it, denies it with a reason, or leaves it
denied as before.

## Output formats

**`text`** (default). Only the model's answer goes to stdout, streamed as it
is written; reasoning, tool activity, notices and errors go to stderr.

**`json`**. stdout carries exactly one line: the [`result`](#result) object,
printed when the prompt is done. Progress still goes to stderr.

**`stream-json`**. stdout carries one JSON object per line, as things
happen, and nothing else; stderr stays quiet apart from start-up messages
(such as the `--continue` notice). The stream opens with `init` and each
prompt closes with `result`.

### Events (`stream-json`)

Every event has a `type`. Consumers should ignore types and fields they
don't know: the set will grow.

| `type` | Fields | When |
|--------|--------|------|
| `system` (`subtype: "init"`) | `version`, `model`, `cwd`, `tools` (names) | Once, first. `model` is the one requests go to (`chatgpt:<model>` when signed in with ChatGPT) |
| `reasoning` | `text` | A chunk of the model's thinking, when the endpoint streams it |
| `text` | `text` | A chunk of the model's answer. Concatenate the chunks to get the text |
| `tool_start` | `name`, `arguments` | A tool is about to run. `arguments` is the parsed JSON object (or the raw string, if the model wrote invalid JSON) |
| `tool_end` | `name`, `ok`, `output`, `truncated`? | A tool finished; `ok` is false for an error result. `output` is cut to 16 KiB, with `"truncated": true` when it was |
| `question` | `id`, `question`, `options`, `multi_select`, `allow_other` | The model asked the user something (the [`ask` tool](tools.md#ask)) and the run is waiting for an `answer` line on stdin. Only with `--input-format stream-json`; see [Questions](#questions) |
| `file_change` | `tool`, `path`, `relative_path`?, `kind`, `diff`?, `added`?, `removed`?, `truncated`?, `binary`? | A tool (`write`, `edit`, `multiedit`, `apply_patch`, `notebook_edit`) wrote, created or deleted a file — sent after the write, between that call's `tool_start` and `tool_end`, and not at all for a call that was refused or failed. `kind` is `created`, `modified` or `deleted`; `diff` is the change as a unified diff (capped at 64 KiB, `"truncated": true` when cut or when the file is too large to compare; none for a `"binary": true` file). Files changed by `bash` are not reported. The same payload as [`event/file_change`](protocol.md#eventfile_change), which has the details |
| `approval` | `tool`, `arguments`, `decision`, `by`?, `risk`?, `reason`? | A tool call needed approval. Without `by`: the run itself refused it, there being nobody to ask — `decision` is `"denied"`, and a `tool_end` with `ok: false` follows, without a `tool_start`. With `"by": "reviewer"`: the [approval reviewer](permissions.md#the-approval-reviewer)'s verdict, with its `reason` and (when it gave a valid verdict) its `risk` (`low`, `medium`, `high`, `critical`) — `decision` is `"allowed"` (the call runs: `tool_start` follows), `"denied"` (`tool_end` with `ok: false` follows) or `"escalated"` (the reviewer left the call open or gave no usable verdict; the `"denied"` event without `by` follows). The verdict on a call of a [background subagent](agents.md#nobody-is-asked) comes after an `info` event naming the agent (`⤷ the background agent general agent-1 asked to run:`), when the run next looks at its agents — between two steps, or as a turn ends — so it can trail the call it judged, and nothing of that call follows it: a subagent's calls are not streamed. Verdicts given once the last turn is over are sent [before the run ends](#background-agents-at-the-end-of-a-run) |
| `info` | `text` | Informational output, e.g. the risk signals of a call that needs approval, or the progress lines of a [subagent](agents.md) (`⤷ explore: …`, its tool calls, `⤶ explore: done (7 steps)`) between the `task` call's `tool_start` and `tool_end`. A subagent's own text, reasoning and tool results are not streamed |
| `notice` | `text` | Out-of-band status, e.g. the schema retry, or an error from background work |
| `review` | `text` | A note from the [subconscious reviewer](review.md), when it is on |
| `result` | see below | A prompt ended |

### `result`

The last event of each prompt in `stream-json`, and the whole output in
`json`:

```json
{
  "type": "result",
  "subtype": "success",
  "is_error": false,
  "result": "The tests pass now.",
  "num_steps": 3,
  "duration_ms": 8421,
  "usage": { "context_tokens": 5120, "output_tokens": 311 }
}
```

| Field | Meaning |
|-------|---------|
| `subtype` | How the prompt ended: `success`, `error`, `max_turns`, `schema_error`, `goal_unmet`, `input_error` (table below) |
| `is_error` | `true` for every subtype but `success` |
| `result` | The final answer: the text the model wrote after its last tool call (what it says before calling a tool is commentary; the `text` events carry all of it). When the agent was sent back to work after answering (a `turn_end` hook, a goal), the answer it ended on. May be empty or partial when `is_error` |
| `error` | Present when `is_error`: what went wrong |
| `stop_reason` | Why the prompt's last turn ended, when the session knows ([below](#why-a-turn-ended)); absent when it does not |
| `structured` | Present with `--output-schema`, on success: the answer as a JSON value |
| `num_steps` | Model requests the prompt took: one per batch of tool calls, plus the final answer |
| `duration_ms` | Wall-clock time of the prompt |
| `usage.context_tokens` | Prompt + completion tokens of the last request, i.e. the conversation's size |
| `usage.output_tokens` | Tokens the model generated for this prompt |
| `approvals` | Present when a tool call needed approval since the previous `result`: what was decided about each, in order — the fields of the [`approval`](#events-stream-json) events, without `type`. In `json` this is where they are; in `stream-json` they have also been sent as events |

Usage numbers are 0 when the endpoint doesn't report usage.

### Why a turn ended

`subtype` says how the prompt went; `stop_reason` says what ended its last
turn. A `success` is not always a whole answer: check `stop_reason` when
that matters.

| `stop_reason` | What ended the turn |
|---------------|---------------------|
| `end_turn` | The model finished its answer |
| `max_tokens` | The model's output limit cut the last answer short: `result` is what there was of it |
| `refusal` | The provider's content filter stopped the last answer, or the model gave a refusal for an answer (`subtype` is then `success`, and `result` what was written). Also a prompt that a `user_prompt` [hook](hooks.md) blocked (`subtype` `error`, with the hook's reason in `error`) |
| `max_turn_requests` | `--max-turns` ran out (`subtype` `max_turns`) |

It is absent when the prompt failed for any other reason, and when it
ended before a turn started (`input_error`). The reason is the finish
reason the model's provider gave for that answer, carried as it is — never
something read from the text: `length` (also `max_tokens`,
`max_output_tokens`) is `max_tokens`; `content_filter`, and an answer sent
as a refusal, are `refusal`; anything else is `end_turn`. With `--goal`,
`--output-schema` or a `turn_end` hook sending the agent back to work, it
is the reason of the turn the prompt ended on.

A turn that ends as `max_tokens`, or as `refusal` with an answer, is also
said in a line: a `notice` event in `stream-json`, standard error
otherwise.

### Background agents at the end of a run

A [background subagent](agents.md#in-the-background) that is still running
when the last prompt is answered is **stopped**: a headless run does not
wait for it, and its report is not delivered. What it leaves to be shown is
shown before the run ends — the [approval
reviewer](permissions.md#the-approval-reviewer)'s verdicts on its calls
since the last turn, each after the line naming the agent, then the line
saying how the agent ended (`⤶ general agent-1: stopped (2 steps)`):

- A one-shot run shows them **before its `result`**, which is the last
  thing it prints: `approval` and `info` events in `stream-json`, lines on
  stderr otherwise, and the verdicts in the result's `approvals`.
- With `--input-format stream-json` every `result` is printed as soon as
  its prompt is done, so they **follow the last `result`** — as events in
  `stream-json`, on stderr in the other formats.

The agents are told to stop once the last prompt is done — after its
`turn_end` hooks; with `--input-format stream-json`, when the input ends or
a prompt fails. It is what [`/agents stop`](agents.md#listing-and-stopping)
does, for all of them at once, and how far an agent had come by then
decides what it still does:

| Told to stop, an agent that | Still does this |
|---|---|
| is about to ask its model, or is waiting for the answer | Gets that one answer and acts on none of it: the tool calls in it are not run, and none is put to the approval reviewer. An answer streamed as text is cut at its next piece |
| is waiting for the reviewer's verdict on a call | Gets the verdict and acts on it — a call the reviewer allows runs — then ends like one in a tool call |
| is in a tool call | Finishes the call. The calls after it in the same answer are not run, and it asks its model nothing more |

The run then waits for the agents to end, **3 seconds at most** for all of
them together, and shows what there is: every verdict given by then, and
the line of every agent that has ended. An agent that takes longer — a long
command, a slow reviewer — is left where it is and gets no line; a verdict
that comes after that is in the [audit log](permissions.md#the-audit-log)
and nowhere else.

So a call that a background agent has not made by the time the last prompt
is done is never made, and whether it had is a matter of timing. A run that
needs an agent's work has its turn wait for it: the agent is started in the
foreground, or the model goes on until the report has arrived.

## Commands that ask for input

Nobody is there to type, so a `bash` command runs with no terminal and no
stdin, as it always has: a read gets end of file at once. When a command
fails or times out with its output ending at what reads like a prompt
(`Enter the 6 digit code:`), its result tells the model that the command
seems to have asked for input and could not be answered, so that the answer
says so instead of guessing. Run such a command in the terminal interface,
where [it can be typed to](tools.md#a-command-you-can-type-to).

## Exit status

| Status | `subtype` | Meaning |
|--------|-----------|---------|
| 0 | `success` | The prompt was answered |
| 1 | `error` | The run failed: provider or network error, unreadable stdin |
| 2 | `input_error` | Usage error: unknown option, bad value, unreadable `--output-schema` file (no output on stdout, the message and usage on stderr) — or a malformed `--input-format stream-json` line (a `result` is emitted) |
| 3 | `max_turns` | `--max-turns` ran out before the model finished |
| 4 | `schema_error` | The answer didn't satisfy `--output-schema`, even after the retry |

| 5 | — | [`atelier review --fail-on`](#atelier-review) only: the review ran and reported a finding at or above that severity |
| 6 | `goal_unmet` | [`--goal`](#goals): the condition still did not hold when the goal's bounds were reached |
| 7 | — | `--print --continue` only: another atelier [owns the session](sessions.md#one-session-one-owner) of this directory, and no flag said what to do. Nothing was run or changed; `--take-over` takes the session, `--cancel` leaves with status 8. Also an interactive start or `serve` with `--attach`, when the owner takes no remote |
| 8 | — | The same, with `--cancel`: the session was left alone |

A denied tool call is not a failure by itself: the model sees the denial
and the run ends however the model ends it.

## Step limit

`--max-turns N` caps the model requests one prompt may make. A plain answer
is one request; every round of tool calls adds one. When the model still
wants to go on after N, the turn ends there: the conversation is saved in a
consistent state (so `atelier --continue -p "go on"` picks it up), the
result's `subtype` is `max_turns`, and the exit status is 3.
The [Codex backend](codex.md#step-limits) enforces this limit on its
event stream.

```sh
atelier -p --max-turns 20 "fix the failing test" || echo "stopped: $?"
```

## Goals

`--goal CONDITION` gives the run a condition that must hold before it ends
— the headless form of [`/goal`](goals.md). Each time the model finishes, a
judge (one extra model request, no tools) is asked whether the condition
holds given the end of the transcript; if not, its reason is sent back as
the next message and the agent keeps working.

```sh
atelier -p --goal "cargo test passes" "fix the failing tests"
case $? in
  0) echo "done, and the tests pass" ;;
  6) echo "gave up with the goal unmet" ;;
  *) echo "failed" ;;
esac
```

The pursuit is bounded by `[goals]` in `atelier.toml` (`max_rounds`, default
10; `max_tokens`, default none — see [Goals](goals.md#bounds)). Reaching a
bound with the condition unmet ends the run with `subtype: "goal_unmet"`
and exit status 6; `error` names the bound and the judge's last reason, and
`result` is the agent's last answer:

```json
{"type":"result","subtype":"goal_unmet","is_error":true,"result":"I fixed two of them.","error":"the goal is not met after 10 round(s): 1 test still fails","num_steps":37,"duration_ms":412000,"usage":{"context_tokens":7100,"output_tokens":9800}}
```

- Progress shows as `info` events (`↻ goal not yet met: …`, `✓ goal met:
  …`), on stderr in the `text` and `json` formats.
- `--max-turns` still caps the agent's requests across all rounds (status
  3). The judge's requests are not steps and are not in `num_steps`; its
  output tokens are in `usage.output_tokens`.
- A judge reply that is not the JSON asked for is an `error` (status 1): no
  verdict is guessed.
- With `--input-format stream-json` the goal applies to the prompts in turn
  until one meets it; it is then cleared for the rest of the session.
- With `--output-schema`, the goal is pursued first, then the final answer
  is checked against the schema.

## Structured answers

`--output-schema schema.json` asks for a final answer that is a JSON value
matching the schema. The schema is appended to the prompt, the JSON is taken
from the model's final message (a ```` ```json ```` fence or a sentence
around it is tolerated) and validated. If it doesn't match, the model is
told what is wrong and gets **one** more try; if that fails too, the run
ends with `schema_error` and exit status 4.

On success the parsed value is in `result.structured` (`json`,
`stream-json`), or printed alone on stdout as one line of JSON (`text` —
the answer as the model wrote it goes to stderr).

```sh
cat > schema.json <<'EOF'
{
  "type": "object",
  "properties": {
    "summary": { "type": "string" },
    "risk": { "enum": ["low", "medium", "high"] },
    "files": { "type": "array", "items": { "type": "string" } }
  },
  "required": ["summary", "risk"],
  "additionalProperties": false
}
EOF
atelier -p --output-schema schema.json "review the last commit" | jq -r .risk
```

The validator is built in and covers the common subset: `type` (a name or a
list), `properties`, `required`, `additionalProperties` (`false` or a
schema), `items`, `enum`, `const`, nested to any depth, plus `allOf`,
`anyOf`, `oneOf`, `not` and `$ref` to a place in the same schema
(`#/$defs/Name`). Other keywords (`pattern`, `minimum`, `format`, …) are
ignored — the model still sees them in the prompt, but they are not
enforced.

The retry is a second prompt in the conversation: it gets its own
`--max-turns` budget, and its requests count in `num_steps`.

## Multi-turn input

`--input-format stream-json` makes the run a session driven over stdin: each
line is one prompt,

```json
{"type":"user","text":"what does src/agent/mod.rs do?"}
```

run in the same conversation as the ones before it and closed by its own
`result` (so with `--output-format json`, stdout is one result line per
prompt). Blank lines are skipped; end of input ends the run. A prompt may
not also be given as arguments.

The run stops at the first prompt that doesn't succeed, with that prompt's
exit status: later prompts were written expecting it to have worked. A line
that isn't a `user` object stops it the same way (`input_error`, status 2).

### Questions

The model can put a question to the user with the [`ask`
tool](tools.md#ask). In a headless run there is usually no one to ask, and
the tool tells the model so (it is asked to decide for itself and state its
assumption). The exception is `stream-json` in both directions, where the
parent process stands in for the user. The question arrives as an event,

```json
{"type":"question","id":1,"question":"Which database?","options":[{"label":"SQLite","description":"one file"},{"label":"Postgres"}],"multi_select":false,"allow_other":true}
```

and the prompt waits until stdin carries the answer with the same `id` —
labels exactly as given (one, or several when `multi_select`), or free text
when `allow_other`:

```json
{"type":"answer","id":1,"labels":["Postgres"]}
{"type":"answer","id":1,"text":"neither, keep it in memory"}
```

An `answer` that doesn't fit (wrong `id`, an unknown label, several labels
for a single choice, text where only the options are allowed) is reported
in a `notice` event and the question keeps waiting. A `user` line that
arrives meanwhile is not lost: it runs as the next prompt. If stdin ends
first, the model is told there was no one to ask. `id` counts up from 1
over the run.

A parent process can hold stdin open and send the next prompt after reading
each `result`:

```sh
printf '%s\n' \
  '{"type":"user","text":"read README.md"}' \
  '{"type":"user","text":"now list what is missing from it"}' |
  atelier -p --input-format stream-json --output-format stream-json |
  jq -r 'select(.type == "result") | .result'
```

## `atelier review`

A headless run with the prompt, the tools and the shape of the answer
decided for you: it gathers a change from git, has a model review it
**read-only**, and prints the defects found.

```sh
atelier review                              # uncommitted work, or the branch against its base
atelier review --base origin/main           # everything since the branch left origin/main
atelier review --commit 4acaa2d             # what one commit changed
atelier review "pay attention to locking"   # extra words are instructions for the reviewer
atelier review --output-format json --fail-on P1   # for CI
```

| Flag | Meaning |
|------|---------|
| `--uncommitted` | The working tree against `HEAD` — staged, unstaged and untracked files. The default when `git status` shows changes |
| `--base BRANCH` | Everything since the current branch left `BRANCH` (its merge base), uncommitted work included. The default when the tree is clean, with the branch `origin/HEAD` points to, else `main`, else `master` |
| `--commit SHA` | What one commit changed, with its message (a merge: what it brought into its first parent) |
| `--output-format text\|json` | Default `text`; see below |
| `--fail-on P0\|P1\|P2\|P3` | Exit with status 5 when a finding is at least that severe |
| `--max-turns N` | Stop after N model steps (status 3). See [Codex step limits](codex.md#step-limits) |

**What the reviewer gets.** The diff, taken by atelier itself (`git diff`,
with paths relative to the current directory and limited to it); the
project's instruction files, as every session does; and, if one of them has
a section headed `Review` or `Code review` (any heading level), that section
again as part of its instructions. A diff over 96 KiB is cut: whole files in
order while they fit, then the start of the next, and the prompt lists the
files that were cut or left out, telling the reviewer to read them itself.

**What it can do.** Only look: its tools are the built-in [`explore`
agent](agents.md)'s (`read`, `grep`, `glob`, `ls`, `tree`, `symbols`,
`web_fetch`, `web_search`) — no `bash`, no editing, no subagents. The
review leaves your saved conversations alone. Atelier approvals and
[hooks](hooks.md) apply as in any headless run.

Reviews use the usual [backend selection](configuration.md#main-ai).
Both [Claude](claude.md#permissions) and [Codex](codex.md#read-only-review)
start fresh, disable native shell tools, omit external MCP servers and
use Atelier's read-only tools through the relay. Native approval requests
are denied even when `ATELIER_MODE=yolo`. Use `ATELIER_EFFORT=high atelier
review` to request a specific reasoning level from either CLI.

**What it reports.** Defects with consequences (correctness, security, data
loss, concurrency, API misuse) that it could confirm against the code — no
style remarks, no summary of the change. An empty list is a normal result.
Each finding has a severity, `P0` (must not ship) to `P3` (minor).

`text` prints a block per finding, worst first, or `No findings.`:

```
P1 src/cache.rs:88
  The entry is inserted before the size check, so the cache can exceed its limit.
  Fails when: two inserts race at capacity; both pass the check and the map grows past `max`.
```

`json` prints one object:

```json
{
  "findings": [
    { "file": "src/cache.rs", "line": 88, "severity": "P1",
      "summary": "The entry is inserted before the size check…",
      "scenario": "Two inserts race at capacity…" }
  ],
  "reviewed": { "target": "uncommitted", "files": ["src/cache.rs"],
                "truncated": false, "omitted": [] }
}
```

`reviewed` says what was looked at: `target` (`uncommitted`, `base` with
`base` and `merge_base`, or `commit` with `commit`), every changed file, and
which of them the diff in the prompt did not show in full (`omitted`;
`truncated` is whether there are any). The findings are obtained the way
[`--output-schema`](#structured-answers) obtains any structured answer:
asked for as JSON, validated, and asked for once more when they don't fit.
Progress (the reviewer's tool calls, its answer as written) goes to stderr
in both formats.

**Exit status.** 0 means the review *ran* — with findings or without — so a
script can tell "nothing wrong" from "could not look". 1 is a failure (not a
git repository, an unknown commit, a provider error), 2 a usage error, 3
`--max-turns`, 4 findings that were not valid JSON even after the retry. Only
`--fail-on` makes findings a non-zero status: 5.

```sh
# In CI: fail the job on anything P1 or worse, keep the report.
atelier review --base origin/main --output-format json --fail-on P1 > review.json
```

When there is nothing to review (a clean tree on the default branch), no
model is asked: the output is an empty list and the status 0.

This is not the [background reviewer](review.md) that `/review on` turns on.

## Recipes with `jq`

```sh
# Just the answer, from JSON mode.
atelier -p --output-format json "explain the build" | jq -r .result

# Fail a CI step on anything but success, keeping the reason.
out=$(atelier -p --output-format json "check the changelog") ||
  { echo "$out" | jq -r '.subtype + ": " + .error' >&2; exit 1; }

# Follow a run live: tool calls as they start, then the answer.
atelier -p --output-format stream-json "fix the failing test" |
  jq -r 'if .type == "tool_start" then "> \(.name) \(.arguments | tojson)"
         elif .type == "result" then "\n\(.result)" else empty end'

# Which tools failed?
atelier -p --output-format stream-json "run the linters" |
  jq -c 'select(.type == "tool_end" and .ok == false) | {name, output}'

# Cost of a run.
atelier -p --output-format json "refactor foo" | jq '{num_steps, usage}'
```

## With the Codex backend

With [Codex selected](configuration.md#main-ai), use `atelier -p "…"` with
the usual JSON formats. The [Codex backend](codex.md) keeps the same
thread for successive `--input-format stream-json` prompts. Each prompt
gets a fresh [step limit](codex.md#step-limits) with `--max-turns`.

The initial model label is `ATELIER_MODEL` or `codex`. The result's
`num_steps` counts distinct Codex usage reports, with visible tool
rounds as a fallback on capped turns and a minimum of one per started
turn. Output token counts cover the prompt. Atelier checks
`--output-schema` itself and asks Codex to judge `--goal` in the thread.
Codex says that a turn completed and not why the model stopped, so
`stop_reason` is `end_turn` for every turn that did.

## With the Claude backend

When [Claude Code](claude.md) is selected, the same flags apply with a few differences.

- `--max-turns` is handed to claude as its own `--max-turns` when it is
  launched, so the count is claude's (its agentic turns), not atelier's; a
  turn it ends that way is reported as `max_turns` / status 3 all the same.
- `init`'s `model` is the configured name, if any: claude settles on the
  actual model when it starts, at the first prompt.
- `num_steps` counts the assistant messages claude reported, and
  `usage.context_tokens` its input tokens at the last one.
- `stop_reason` is the one claude reports for the turn (`end_turn`,
  `max_tokens`, `refusal`), absent when it reports none.
- `--output-schema` works the same way (prompt, extract, validate, retry);
  claude's own `--json-schema` is not used.
- `--goal` applies, but the judge is claude itself, asked in the
  conversation (see [Goals](goals.md#with-the-claude-backend)); those turns
  count in `num_steps`.
- A one-shot run waits for background work claude started (subagents,
  background shells) before printing the result. With `--input-format
  stream-json` each result is printed as soon as its prompt is done, so
  events from background work may follow the last result. (atelier's own
  loop does the opposite with its [background
  agents](#background-agents-at-the-end-of-a-run): those still running when
  the last prompt is answered are stopped, their reports undelivered.)
