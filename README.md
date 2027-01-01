# atelier

A minimal-TUI AI coding harness written in Rust. An agent loop that talks to
OpenAI-compatible model APIs, runs tools inside a project directory, speaks
MCP, and continuously feeds itself fresh context (git status, diagnostics,
project layout) — from a deliberately small terminal interface.

## Design in one breath

- **Start with the AI you have.** Run `atelier` to detect
  [Codex](docs/codex.md) or [Claude Code](docs/claude.md). Both use their
  own sign-in. Pick a main AI in [`/config`](docs/configuration.md#main-ai)
  and let it choose either installed CLI for each [Azusa task](docs/workers.md).
- **Bring your own API.** Atelier also runs its own agent loop against
  OpenAI-compatible endpoints using [`rsurl`](https://crates.io/crates/rsurl).
  To [sign in with ChatGPT](docs/chatgpt.md), set `backend = "openai"`
  under `[defaults]` and run `/login`.
- **Minimal, append-only interface.** One input line plus a status strip;
  everything else prints to the terminal scrollback and is never redrawn.
- **Project-scoped.** Launched inside a project directory; tools, context, and
  permissions are anchored there.
- **The agent is fed, not just prompted.** Per-turn context providers inject
  the current repo state (git status, diff, layout, and what the project's
  own lint/typecheck commands say after each edit) so the model reasons
  about now, not a stale snapshot.
- **Your rules, where you already keep them.** `AGENTS.md` (or `CLAUDE.md`,
  `.cursorrules`) is read from your user config and every directory from the
  repository root down, with `@path` imports; a subdirectory's file applies
  once the agent works there. See
  [Configuration](docs/configuration.md#instruction-files).
- **Navigation by symbol.** A `symbols` tool answers "where is this defined,
  who calls it, what is in this file" from the project's language server
  when one is installed (rust-analyzer, gopls, …) and from the text when
  not — saying which. See [Tools](docs/tools.md#symbols).
- **Optional [Brainmaxxing vault](docs/brain.md).** Set `[brain] repo` in
  your user settings to share Markdown notes across projects and machines.
  Atelier pulls the vault, shows the agent its index, and pushes note
  changes. Use `/brain reflect` to capture lessons from a conversation.
- **Delegate edits in Git projects.** Atelier defaults to
  [Azusa workers](docs/workers.md) in Git checkouts. Inspect locally,
  run independent jobs in parallel, and test in offline guests. Open
  [`/workers`](docs/worker-review.md) to see progress and review changes
  before merging.
  Use `--mode auto-edit` to edit directly.
- **Confinement over coarse yes/no.** Every file tool and the `node`
  scripting tool are sandboxed to the project root and run without
  prompting; only genuinely unconfined execution (`bash`, MCP tools,
  networked scripts) asks for approval.
- **Nothing is written in your project.** What atelier keeps for a project
  — the session, memory, the todo list, long tool output, subagents'
  worktrees — lives in a per-user directory named after the project's path
  (`~/.local/state/atelier/projects/-home-me-proj/`).
- **Sessions persist and compact themselves.** Conversations are saved
  there. Use `atelier sessions` to find earlier conversations, `--resume ID`
  to switch, `--fork ID` to branch, and `/rewind` to preview and restore
  a checkpoint. Once a
  conversation grows past a token threshold, old tool output is pruned and,
  if needed, older turns become a structured hand-off summary (`/compact` on
  demand, `/context` to see where the window goes). Requests are
  laid out so
  each is a prefix of the next, which keeps the inference server's prompt
  cache warm from turn to turn.
- **A session outlives its terminal.** At a terminal, `atelier` runs the
  directory's session in a background process and shows it: Ctrl-D or
  `/quit` leaves and the session keeps working, `atelier` in the same
  directory comes back to it — from any terminal, several at once — and
  `/stop` ends it. One session runs per directory; `--foreground` keeps it
  in the terminal's own process instead. An atelier that finds the session
  in another kind of run says who has it and offers to join it as a remote
  control, or to take it over ([docs/sessions.md](docs/sessions.md#one-session-one-owner)).
- **[Atelier Manager](docs/manager.md)** shows live sessions across projects.
  Run `atelier manager` to answer questions, review approvals, and open or
  close background sessions from one dashboard. Its **Manager agent** does
  that on your orders: press `o` there, or run `atelier manager order "have
  the API project fix its failing test, then report"`, and an agent of your
  own directs the sessions — starts them, sends them work, answers what
  they ask — and tells you how it went. It keeps going when the dashboard
  is closed.
- **A parallel reviewer, opt-in.** Turn on the "subconscious" (`/review on`)
  and a second, read-only model pass watches the exchange and edits,
  posting short 💭 notes into the dialog — it can comment but never act.
- **One binary, organized by module** — not an internal crate workspace.

## Install

Linux (x86_64 or aarch64) — a static binary from the latest
[release](https://github.com/KarpelesLab/atelier/releases):

```sh
(
  set -e
  base=https://github.com/KarpelesLab/atelier/releases/latest/download
  asset="atelier-$(uname -m)-linux.gz"
  tmp=$(mktemp)
  trap 'rm -f "$tmp"' EXIT
  curl -fsSL "$base/$asset" | gunzip > "$tmp"
  install -Dm755 "$tmp" ~/.local/bin/atelier
)
```

Both `atelier-x86_64-linux.gz` and `atelier-aarch64-linux.gz` contain static
binaries built with [fullrust](https://github.com/KarpelesLab/fullrust).
Both include the optional [command sandbox](docs/sandbox.md).

Release binaries **keep themselves up to date**: at most once a day, at
startup, atelier checks for a newer release in the background, verifies the
download against the release's `SHA256SUMS`, and swaps it in for the next launch
(with a one-line notice). `atelier update` does it on demand;
`ATELIER_NO_UPDATE=1` turns the background check off. Builds from source
never update themselves.

Publishing a release: [release-plz](https://release-plz.dev) keeps a release
PR open on master (version bump + `CHANGELOG.md`, from the commit messages).
Merging it tags `vX.Y.Z` and creates the release;
`.github/workflows/release-binaries.yml` then builds the binaries, attaches
them with their checksums, and publishes it.

## Quickstart

```sh
cargo build --release   # edition 2024, MSRV 1.95
cargo run                # launches in the current directory as project root
```

Run `atelier doctor --offline` to check the main AI and available workers.
Auto selection keeps your existing endpoint or Atelier sign-in. On a fresh
setup it tries Codex first, then Claude Code.

Type a message, or `/help` for commands. Set `ATELIER_BASE_URL` /
`ATELIER_MODEL` / `ATELIER_API_KEY` to point at your own endpoint. Add
`--continue`/`-c` to resume a saved session, `--foreground` to run it in
the terminal's own process, or `--print`/`-p "..."` for a
non-interactive, scriptable run (JSON output, step limits, schema-checked
answers: [docs/headless.md](docs/headless.md)). See
[docs/quickstart.md](docs/quickstart.md) for the full walkthrough (env vars,
first conversation, the REPL/TUI fallback).

## Documentation

| Doc | Covers |
|-----|--------|
| [Quickstart](docs/quickstart.md) | Build/run, first conversation, env vars, `--print`, `/image`, REPL vs. inline TUI |
| [Keys](docs/keys.md) | The input line: drafts of several lines, the editing keys, the per-project history (Up, Ctrl-R) and where it is kept, pasting, Tab completion of commands and paths |
| [Headless runs](docs/headless.md) | `--print` for scripts and CI: `--output-format json\|stream-json` and its events, `--input-format stream-json`, `--max-turns`, `--output-schema`, `--goal`, exit codes; `atelier review` (a read-only review of a change, for you or CI) |
| [Troubleshooting](docs/troubleshooting.md) | `atelier doctor`: a checklist of the setup (config files, endpoint, model, instruction files, hooks, MCP, …); `atelier debug prompt`: the exact first request a prompt would make, without sending it |
| [GitHub Action](docs/github-action.md) | `uses: KarpelesLab/atelier@v0`: review pull requests with inline comments, run a prompt on a schedule, answer `@atelier` in issue and pull request comments — inputs, example workflows, the safety model |
| [As a library](docs/library.md) | atelier is a Rust library its own program consumes: depend on it, implement `Ui`, open a `Session` and run turns in your own process — `examples/embed.rs` |
| [Embedding protocol](docs/protocol.md) | `atelier serve`: the session as JSON-RPC 2.0 over stdio, for editors and other front ends — start, steer and interrupt turns, answer approvals and questions, run commands; events, error codes, how ACP maps onto it; `--listen`: the same on a Unix socket or on loopback (lines or WebSocket, behind a token), a session per connection |
| [Editors (ACP)](docs/acp.md) | `atelier acp`: atelier as an [Agent Client Protocol](https://agentclientprotocol.com) agent for Zed and other ACP editors — setup, tool calls and diffs, permission requests, modes, slash commands, files through the editor; what is and isn't supported |
| [Atelier Manager](docs/manager.md) | Live dashboard, pending questions and approvals, follow-ups, background sessions and JSON snapshots; the Manager agent, which directs your sessions on your orders (`o`, `atelier manager order`) |
| [Manager tools](docs/manager-tools.md) | `atelier manager mcp`: the dashboard's controls as MCP tools, for an agent that runs your sessions — list, start, send, wait, read, answer questions and tool approvals, close or stop; setup for Claude Code, Codex and atelier; `--no-approvals` |
| [Sessions](docs/sessions.md) | Saved conversations, forks, checkpoint restore, one owner per project: the session in the background, `/stop`, `--foreground`, remote control, take over, `--attach`/`--take-over`/`--cancel`; automatic compaction |
| [Configuration](docs/configuration.md) | Env vars reference + `atelier.toml` (`[[mcp]]`, `[[mcp_http]]`, `[permissions]`, `[defaults]`, `[review]`, `[[diagnostics]]`, `[search]`, `[[hooks]]`, `[goals]`, `[sandbox]`, `[instructions]`), named providers, a model per role, effort/sampling variants, the usage log, [session budgets](docs/configuration.md#session-spending-limit) and `atelier stats`, instruction files (`AGENTS.md`), the `/config` settings screen |
| [Tools](docs/tools.md) | Every built-in tool's parameters and behavior |
| [Memory](docs/memory.md) | What the agent remembers between sessions: the `memory` tool, where notes are kept, `/memory` |
| [Brainmaxxing](docs/brain.md) | Connect a private Git vault, sync notes and use `/brain` workflows |
| [Custom commands](docs/commands.md) | Your own slash commands as Markdown files: `.atelier/commands/`, `$ARGUMENTS`/`$1`, `` !`command` `` output |
| [Plugins](docs/plugins.md) | Manage Codex and Claude Code marketplaces, install native skills, commands and agents, and enable plugin hooks and MCP servers |
| [Skills](docs/skills.md) | `SKILL.md` directories the agent loads on demand: `.atelier/skills/` (also `.claude/skills/`, `.agents/skills/`), the `skill` tool, `/skills` |
| [Loops](docs/loops.md) | `/loop <interval> <prompt>`: re-send a prompt every 30s, 5m, 1h… while the session is idle; how loops stop; cron + `--print` for real schedules |
| [Goals](docs/goals.md) | `/goal <condition>` and `--goal`: keep the agent working until a condition holds, checked by a judge at each turn's end; `[goals]` bounds |
| [Hooks](docs/hooks.md) | Commands run on events (before/after a tool call, on a prompt, at turn end) that can observe or decide: `[[hooks]]`, the stdin/stdout contract, trust, `/hooks`, examples |
| [Subagents](docs/agents.md) | The `task` tool: `explore` and `general`, your own agents as Markdown files in `.atelier/agents/` (also `.claude/agents/`), the step cap, parallel runs, background agents that report when done, worktree isolation, agents as processes that message each other through the coordinator, `/agents` |
| [Project trust](docs/trust.md) | What a project's `atelier.toml` may not do until you accept it (start MCP servers, run checkers and hooks, add providers, allow commands): `/trust`, `atelier trust`, `ATELIER_TRUST_PROJECT`, what is gated and why |
| [Permissions](docs/permissions.md) | The confinement/approval model, rules, modes (`plan`, `delegate`, `ask-edits`, `auto-edit`, `yolo`), risk signals |
| [Azusa workers](docs/workers.md) | Standalone Codex or Claude Code in nixvm, offline tests and local Git handoff |
| [Sandboxed `bash`](docs/sandbox.md) | Experimental (`--features sandbox`): commands in a nixvm guest that sees only the project — setup, what works there, measurements, what is missing |
| [Scripting](docs/scripting.md) | The `node` tool: sandboxed JS, `fs`, optional network, calling other tools from a script (code mode) |
| [MCP](docs/mcp.md) | Connecting MCP servers (stdio + HTTP), tool namespacing, deferred tools and code mode; [`atelier mcp`](docs/mcp.md#atelier-as-an-mcp-server): atelier's own tools as an MCP server for another agent |
| [Review](docs/review.md) | The parallel "subconscious" reviewer: `/review`, `[review]`, `ATELIER_REVIEW` — and how it differs from `atelier review` |
| [Sign in with ChatGPT](docs/chatgpt.md) | `/login`/`/logout`, the Responses API backend, token storage |
| [A model on this machine](docs/local.md) | `atelier --local`: no key, no subscription — oxinfer fetched and run for you by the coordinator, one server for all your sessions, each with its model: Qwen3.8 27B at the precision the machine can hold (text and images); `/local`, `atelier local` |
| [oxinfer servers](docs/oxinfer.md) | An oxinfer server among the providers, recognized at startup: its cluster's members, models and catalog, loading and downloading (`/oxinfer`, `atelier oxinfer`, the `oxinfer/*` queries), and what it does before the first token shown as progress |
| [Codex backend](docs/codex.md) | Codex app-server JSON-RPC, headless JSON, sessions and tool permissions |
| [Claude backend](docs/claude.md) | Driving your Claude Code CLI from atelier |
| [Coordinator](docs/coordinator.md) | How running ateliers find and message each other: `/peers`, `/send`, topics, asking another agent and getting its answer, advisory locks on paths, the `peer*` tools |

## Layout

```
src/
├─ lib.rs         the library: every module, and what the crate root re-exports
├─ main.rs        the program: calls app::main
├─ app.rs         the program as functions: arguments, opening a session, exit status
├─ cli.rs         command-line flags (--continue, --print and its options)
├─ config.rs      env-based runtime config
├─ settings.rs    atelier.toml (MCP servers, permissions)
├─ manager.rs     live session inventory, and the background process a session runs in
├─ session.rs     on-disk session persistence (session.json in the state directory)
├─ state.rs       where a project's state is kept: a per-user directory, never the project
├─ headless.rs    --print: non-interactive runs, JSON output, exit codes
├─ serve.rs       serve: the embedding protocol (JSON-RPC 2.0 over stdio)
├─ listen.rs      serve --listen: the protocol on a Unix socket or loopback TCP, a session per connection
├─ listen/ws.rs   WebSocket frames and handshake, for a browser to connect
├─ acp.rs, acp/   acp: the Agent Client Protocol agent, for editors
├─ rpc.rs         JSON-RPC lines over stdio, under serve and acp
├─ events.rs      the event payloads --print's stream-json and serve share
├─ schema.rs      the JSON Schema subset behind --output-schema
├─ provider/      OpenAI-compatible client: streaming chat, tool-calls, vision
├─ claude/        Claude Code CLI over stream-json
├─ codex/         Codex app-server over stdio JSON-RPC
├─ cli_bridge.rs, cli_bridge/   child processes and the MCP tool relay for both CLIs
├─ agent/         agent loop, conversation state, turn orchestration, compaction
├─ tools/         built-in tools + registry (read/write/edit/multiedit/bash/…)
├─ js/            the `node` tool: mediated JS runtime (fs, console, network)
├─ mcp/           MCP client (stdio + HTTP transports); `atelier mcp`, the server
├─ context/       per-turn context helpers
├─ risk.rs        risk-signal detection for bash approval prompts
├─ sandbox.rs     bash commands in a nixvm guest                [feature = "sandbox", off]
├─ trust.rs       project trust: which atelier.toml settings wait for /trust
└─ tui/           minimal inline interface, mid-turn steering  [feature = "tui", default on]
```

## License

MIT — see [LICENSE](LICENSE).
