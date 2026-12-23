# Quickstart

## Build

Requires a recent Rust toolchain (edition 2024, MSRV 1.95).

```sh
cargo build --release
```

The `tui` feature (the inline terminal interface) is on by default; it is
available on Linux and macOS, and other platforms get the line REPL. To build
a headless binary without it:

```sh
cargo build --release --no-default-features
```

## Run

```sh
cargo run
```

Run `atelier doctor --offline` to see which AI Atelier selected. On a
fresh setup it looks for Codex, then Claude Code. Existing endpoint
settings and Atelier sign-ins take priority. Choose a [main AI](configuration.md#main-ai)
in `/config` to pin one. In Git projects the main AI can choose a
[different worker](workers.md#choosing-a-worker) for each task.

atelier treats the current working directory as the **project root**: every
file tool, `bash`, and the `node` scripting tool are confined to it (see
[permissions](permissions.md)). Launch it from inside the project you want to
work on.

On startup it connects any MCP servers configured in `atelier.toml` (see
[MCP](mcp.md)), then either opens the inline TUI or, if not attached to a real
terminal, falls back to a plain line-based REPL (see below).

At a terminal the session runs in a **background process** of its own, and
the terminal shows it. Ctrl-D or `/quit` leaves the terminal and the session
keeps running; `atelier` in the same directory comes back to it; `/stop`
ends it. One session runs per directory. `atelier --foreground` keeps the
session in the terminal's own process instead, where quitting ends it. See
[A session in the background](sessions.md#a-session-in-the-background).

## First conversation

```
atelier — model qwen3.8-unc:q4 @ http://192.168.0.50:11400/v1
type a message, or /help for commands.

› read main.rs and tell me what the entry point does
⚙ read {"path":"main.rs"}
✓ 1  fn main() { ...
The entry point ...
```

Type `/help` to see the available slash commands (`/models`, `/model`, `/effort`, `/providers`,
`/login`, `/logout`, `/tools`, `/mcp`, `/review`, `/config`, `/new`,
`/compact`, `/context`, `/usage`, `/image`, `/memory`, `/clear`, `/quit`, `/stop`, …) — see [tools](tools.md) and [MCP](mcp.md) for what the
agent itself can do, [permissions](permissions.md) for how tool approval
works, [review mode](review.md) for the parallel "subconscious" reviewer
behind `/review`, and [Sign in with ChatGPT](chatgpt.md) for `/login`/`/logout`.

## Vision: `/image`

```
› /image screenshot.png
attached image (1 staged) — it will be sent with your next message
› what's wrong with this layout?
```

`/image <path>` reads a local image file, base64-encodes it as a `data:`
URL, and stages it (the MIME type is guessed from the extension — jpg/jpeg,
gif, webp, bmp, else PNG). Staged images are attached to your **next**
message (as OpenAI multimodal `image_url` content parts) and then cleared;
call `/image` more than once before sending to attach several at once. The
path is your own — unlike file tools, it isn't confined to the project root —
and Tab [completes](keys.md#completion) it in the terminal interface.
Vision support depends on the model behind your endpoint.

## Review mode: `/review`

```
› /review on
review mode on
```

`/review [on|off]` toggles the parallel "subconscious" reviewer — a
read-only pass that watches the exchange and posts short 💭 notes into the
dialog after tool calls. With no argument it reports the current state.
`ATELIER_REVIEW` and `[review] enabled` in `atelier.toml` do the same; see
[Review mode](review.md) for the full picture.

## Settings screen: `/config`

The terminal editor shows the active AI. Select **backend**, press Space
to cycle through the options and save with `s`. Your choice applies to
new sessions. The other rows edit the project settings. In the plain REPL,
`/config` prints a read-only summary. See [Configuration](configuration.md#config).

## Sign in with ChatGPT: `/login`

If a CLI is active, start Atelier with `ATELIER_BACKEND=openai atelier`
to use Atelier's own login.

```
› /login
opening your browser to sign in with ChatGPT…
signed in — requests now use your ChatGPT plan (Responses API)
```

`/login` lets you run atelier on your own ChatGPT plan instead of an API
key, via OpenAI's own OAuth flow; `/logout` signs out. This switches to a
separate backend (the Responses API) with its own model choice (`/model`,
default `gpt-5`), and the sign-in is remembered across runs. See [Sign in
with ChatGPT](chatgpt.md) for the full picture.

## Flags: `--continue` and `--print`

```sh
atelier --continue                       # or -c: resume the saved session
atelier --print "summarize src/main.rs"  # or -p: one-shot, non-interactive
atelier -p < prompt.txt                  # -p with no trailing args reads stdin
atelier --continue --print "keep going"  # resume, then run one prompt headlessly
atelier -p --output-format json "..."    # machine-readable result (see below)
```

`--print`/`-p` runs a single prompt to completion and exits instead of
opening the TUI/REPL — for scripts and CI. Only the model's final answer
goes to stdout (clean for piping); reasoning, tool activity, and
informational output all go to stderr. Because nothing can answer an
approval prompt in this mode, tool calls that need approval are denied
automatically unless `ATELIER_APPROVE=all` is set (see
[Permissions](permissions.md)). See [Sessions](sessions.md) for what
`--continue` restores and how compaction keeps long conversations bounded.

For programs rather than people, `--print` takes more flags —
`--output-format json|stream-json` (a result object, or a stream of JSON
events), `--input-format stream-json` (several prompts over stdin),
`--max-turns N`, `--output-schema FILE` — and its exit status tells success
(0) from failure (1), a usage error (2), the step limit (3) and a schema
mismatch (4). Flags may come before or after the prompt; a prompt that
starts with a dash goes after `--`. [Headless runs](headless.md) has the
event reference and examples.

## The REPL vs. the inline TUI

atelier has two front ends over the same [`Session`](../src/agent/mod.rs)
agent loop:

- **Inline TUI** (`src/tui`, feature `tui`, on by default) — a single input
  line plus a reverse-video status strip (model · project dir · git branch ·
  turn count · token usage). Everything else — assistant text, reasoning,
  tool activity — is printed once to the terminal scrollback and never
  redrawn. Ctrl-C clears the current input; Ctrl-D on an empty line leaves
  (the session [keeps running](sessions.md#a-session-in-the-background)
  unless it was started with `--foreground`; `/stop` ends it).
  The input line edits like a shell's: Up brings back what you entered
  before in this project and Ctrl-R searches it, Ctrl-J or Alt-Enter starts
  a new line in the draft, a paste is taken as text and never sent by its
  own newlines, and Tab completes command names and file paths.
  [Keys](keys.md) lists every key.
  While the model is working the strip shows a spinner and elapsed time
  (`⠋ working 12s`) and the input line stays live: press Enter to **queue**
  a message (echoed as `(queued)`, counted in the strip) instead of sending
  it — this is mid-turn steering: you can react to what the model is doing
  without waiting for the turn to end. Queued messages are handed to the
  model at its next step — between tool calls — or, if the turn has already
  ended, sent as the next turn; queued slash commands run once the turn is
  over, in order, exactly as if just typed. While working, each Ctrl-C does
  one thing: clear the input if it has text, else drop queued messages if
  any, else **stop the turn** (at the next streamed chunk or between tool
  calls; with the [Claude backend](claude.md), background agents keep
  running). While a `bash` command runs, **Ctrl-T** hands it your keyboard —
  to type a password or a 2FA code it asks for — and **Ctrl-]** takes it
  back; a command that seems to be waiting for input says so. See
  [A command you can type to](tools.md#a-command-you-can-type-to).
- **Plain REPL** (`src/agent::repl`) — reads lines from stdin with a `›`
  prompt and prints straight to stdout, no raw mode, no redraw. Used for
  headless/scripted runs.

The TUI is only used when both stdin *and* stdout are a real terminal
(`IsTerminal`); **if either is redirected — piped input, captured output, a
CI job — atelier automatically falls back to the plain REPL**, which reads
stdin to EOF. You don't need to select this explicitly.

## Environment variables

| Variable                  | Default                          | Meaning |
|----------------------------|-----------------------------------|---------|
| `ATELIER_BACKEND` | `auto` | Main AI for new sessions. Accepts `auto`, `codex`, `claude`, `openai` and `local` |
| `ATELIER_BASE_URL`        | `http://192.168.0.50:11400/v1`   | OpenAI-compatible endpoint base URL |
| `ATELIER_MODEL`           | `qwen3.8-unc:q4`                 | Model id to request |
| `ATELIER_API_KEY`         | *(unset)*                        | Optional bearer token sent as `Authorization: Bearer <key>` |
| `ATELIER_APPROVE`         | *(unset)*                        | Set to `all`, `yes`, or `1` to auto-approve every tool call (headless/CI runs, or `--print` with unconfined tools) |
| `ATELIER_CONTEXT_LIMIT`   | *(unset)*                        | Token threshold past which older history is compacted into a summary. Unset, it follows the model's context window, or is 24,000 where that is not known (see [Sessions](sessions.md#compaction)) |
| `ATELIER_REVIEW`          | *(unset)*                        | Set to `on`, `yes`, `1`, or `true` to turn on the parallel "subconscious" reviewer (see [Review mode](review.md)) |
| `ATELIER_HTTP_TIMEOUT_MS` | *(unset)*                        | Overrides the HTTP connect timeout (ms) for both chat streaming (default 60000ms) and `GET /models` (default 15000ms). Ignored if not a positive integer |
| `ATELIER_DEBUG`           | *(unset)*                        | If set (to anything), prints the raw outgoing chat-completion request JSON to stderr |
| `ATELIER_TRACE`           | *(unset)*                        | File path; appends one JSONL line per model request (messages + response) for after-the-fact inspection |

See [configuration](configuration.md) for the full picture including
`atelier.toml`.

## Sessions

The conversation is saved after each turn — to `session.json` in a
directory of yours named after the project
(`~/.local/state/atelier/projects/…`), not in the project. Resume it in a later run with `--continue`/`-c` (you'll see
`resumed session (N message(s))`); start fresh at any time with `/new`, which
clears the in-memory history and deletes the saved file. Long conversations
are compacted automatically — once the context grows past a threshold, old
tool output is pruned and, if that isn't enough, older turns are summarized —
so you don't need to manage this by hand (`/compact` does it on demand).
One atelier at a time works on a project's session. At a terminal that is
a background process, and a second `atelier` in the same directory is a
second terminal on the same live session. When another kind of run has the
session — a `--foreground` terminal, `serve`, an editor — the second one
tells you who has it and asks whether to join it as a remote control, take
it over, or leave ([One session, one
owner](sessions.md#one-session-one-owner)).
atelier writes nothing in the project directory, so there is nothing to
git-ignore: see [where a project's state is
kept](sessions.md#where-atelier-keeps-a-projects-state), and
[Sessions](sessions.md) for the full picture.

## Next steps

- [Troubleshooting](troubleshooting.md) — something not working? `atelier doctor` checks
  the setup, `atelier debug prompt` shows what the model is sent
- [Configuration](configuration.md) — env vars + `atelier.toml`
- [Sessions](sessions.md) — persistence, `--continue`, compaction
- [Tools](tools.md) — the built-in tool set
- [Permissions](permissions.md) — the approval model
- [Scripting](scripting.md) — the `node` tool
- [MCP](mcp.md) — connecting external tool servers
- [Review mode](review.md) — the parallel "subconscious" reviewer
- [Sign in with ChatGPT](chatgpt.md) — `/login`/`/logout`, the Responses API backend
