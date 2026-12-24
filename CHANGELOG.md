# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.5](https://github.com/KarpelesLab/atelier/compare/v0.1.4...v0.1.5) - 2026-12-24

### Other

- Print the refusal of the stand-in Codex with printf, so that a shell whose echo reads escapes does not cut it in three
- Start no turn of its own in a background session that has agreed to close, and wait in the order-history test for the agent's row to say it is running
- Give each thing atelier manager agent stop waits for its own time, from when it was first in the way
- Format the Manager agent's tests
- Print both of a command's output streams where the Manager agent's new tests check how it ended
- Have atelier manager agent stop wait for a client that is leaving and for an agent that is slow to answer or to end, and say why it did not close
- Wait in the Manager agent's tests for its row to say it is running before opening its conversation from the dashboard
- Say more exactly what atelier manager agent prints when the last turn failed, and when its stop gives up waiting
- Format the Manager agent's new code and tests, and keep a constant of its stop command out of the build without the terminal interface
- Say in the Manager docs what ends a background session, what /restart does to one, and what an older session answers to a stop
- Add a live check of the Manager agent on a signed-in Claude Code or Codex, and say how to run it
- Give the dashboard's order line a history of its own, and show on the dashboard when a session will end by itself
- Open a Codex thread with a role without Codex's question to the user, its own agents and its list of skills
- Test [manager] wake_max from the operator's file to the turns the Manager agent starts
- Obey [manager] approvals and wake_max at once, in the Manager agent and the MCP server that are running
- Add atelier manager agent, which says from a shell what the Manager agent is doing and what it last said, and closes or stops it
- Say in the keys guide what the input line now does on each terminal, and which terminals it was tried on
- Test the input line in GNU screen, and on terminals that report keys apart, mark no paste, answer nothing or have a row or two
- Ask the terminal to tell Shift-Enter from Enter as soon as it says it can, not at the next key
- Clear the input area without making GNU screen keep a copy of the window at every key
- Redraw the input area after a resize from what the terminal says, not from a guess at what kind it is, with the status strip under the input line
- Say only what is known of a CLI backend's own reading, and how a command leaves the sandbox
- Document what a `read` rule covers, which file it names, and what it cannot keep a file from
- Refuse to attach a picture a `read` deny rule names
- List the `[plan] reads` entries in force in `/permissions`
- Say in `permissions check` that a `read` deny rule does not keep a command from the file
- Refuse a Claude or Codex backend's own edit of a file `read` may not open
- Test through the binary what a subagent, a picture and the repository's own summary show of a file `read` may not open
- Keep the `skill` tool and the skills list from showing a file `read` may not open
- Keep what the read-rule tests create in the tests' one directory
- Leave a diagnostic located in a file `read` may not open out of a turn's context
- Keep the crate name and edition of a `Cargo.toml` `read` may not open out of a turn's context
- Load no instruction file `read` may not open: not as an import, by the settings, or with a tool result
- Keep the open-TODOs list of a turn from quoting a file `read` may not open
- Leave a file `read` may not open out of `semantic_search`, and send none of it to the embedding model
- Refuse a media tool a file `read` may not open
- Keep a `node` script from reading a file `read` may not open
- Keep `symbols` from quoting a file `read` may not open
- Hold a deny or an ask rule against the file a symlink leads to, not only the path a call spells
- Test through the binary what a listing, an edit and a hard link show of a file `read` may not open
- Mark an answer as cut, and drop its unfinished tool calls, whatever the endpoint calls its output limit
- Offer the model as an ACP configuration option, among the models known without asking anybody
- List over ACP only the saved conversations a session there can load, and point the configuration page at what the MCP page now says
- Say in the serve, --print and ACP pages what stop_reason holds and where it comes from
- Carry why a model stopped from the provider to the end of the turn, and say it in ACP, serve and --print results
- Renew an MCP server's token once when its stream and a call are refused together, and say what keeps HTTP connections from being reused
- Take in the tools, resources and prompts an MCP server says changed, between turns, and deal with a stdio server's pings, notifications and exit as they happen
- Wait for the branch to move, and not for a file, where three session tests look at a checkout after a merge
- Give a turn the message a remote was told is queued for it, at the step that ends next
- Bring the test helpers that landed since into the tests' one directory
- Give the saved-output tests a project directory with a short name
- Keep a sandboxed command's status file out of its project
- Keep the live Claude test's state and relay socket in the test's directory
- Fall back to the state directory before the temp dir for a session's short-lived files
- Remove the token files of serve listeners that are gone when a listener starts
- Shorten the directories the coordinator's unit tests bind sockets in
- Fail the CI test step when a run leaves anything in the temp dir, and test the removal itself
- Document where a session's short-lived files are, and what removes them
- Enable regular expressions in node tool scripts
- Keep a session's short-lived files out of the temp dir, and sweep what a killed session left
- Bind the socket of the serve test in the test's own directory instead of /tmp
- Keep everything the tests create in one directory of the temp dir, removed when the test process exits
- Say at each answer of the two late-verdict mocks what it waits for
- Say what a background agent still does when a headless run stops it
- Order the shutdown-verdict session by its mock instead of by the clock
- Order the late-verdict run by its mock and a hook instead of by the clock
- Compare a subagent's search results whatever order the filesystem lists them in
- End what a failed session test left running in its directory, and have the stand-in CLIs of two tests stop once their atelier is gone
- Have a background session reached again after a logout that removed the directory of its socket, and say which login managers do what at a logout
- Have the session and serve tests remove what a killed atelier with a Claude or Codex backend left in the temp directory
- Start a background session's process in a session of its own, with no controlling terminal, and say in full what a logout does to it and how to have one spared
- Finish at every front end what a backend says by itself between two turns, so the next report does not go on from its last line
- Leave nothing of a draft under the shell prompt when a session in its own terminal is made to exit where it is, and test a paste into the answer to a question asked between turns
- Name the ask rule in an approval request for a search that runs with paths left out, in serve and ACP
- Tell every terminal of a session when the atelier on disk is no longer the one it runs, and add /restart to start a background session again on it in the same conversation, with its terminals coming back by themselves
- Give a terminal that attaches what the session said with nobody looking before anything it says next
- Let a background session end by itself once it has been left alone for as long as [session] idle_exit says, and say when it will
- Remove every temp directory the session, serve and local-model tests make when the test ends, failed or not, and keep the serve socket test inside TMPDIR
- Test /stop told to a terminal, Manager and a program at once, /workers at a terminal of a background session, and the --local download asked at the launching terminal
- Say in initialize which of the newer methods a session answers, and answer workers/list, workers/view and turn/unsteer in serve
- Show every terminal what the session holds after /resume, /fork, /rewind or /new
- Serve the remotes of a session while its own terminal shows /config or /workers
- Never run text a remote steered into a turn as a command, so /quit or /stop sent that way ends nothing
- Count a trusted project's [plan] reads for a background subagent too
- Run a subagent's search without the paths a deny rule names instead of refusing it
- Report an agent whose effort names no variant in atelier doctor, and leave it out of the task tool's list
- Launch Claude and Codex for a session with a role to speak from the role, without tools of their own
- Have the new subagent, verdict and idle-turn tests remove their temporary directories
- Start a turn when a background job ends while a Claude or Codex session is idle
- Show a background agent's late reviewer verdicts before a headless run or a served session ends
- Hold path rules for a worktree subagent where it works and in the project
- End a subagent that crashes as a failed one, with its subagent_stop and a result for its parent
- Keep session/delete from removing a conversation that any session of the connection holds
- Document saved sessions, closing, the mode option and the new stop reasons of atelier acp
- List, load, resume, close and delete saved conversations from an editor over ACP
- Document what the Streamable HTTP transport now does and what it still does not
- Test a streamed MCP answer end to end and remove the test projects afterwards
- Listen to an MCP HTTP server's stream, resume broken streams and end its session
- Answer an MCP server's ping over stdio and stop taking its requests for the answer
- Let the user vouch for commands that only read, for plan mode to run
- Remove the scratch directory of a redirect or search test when it fails too
- Test web_fetch redirects end to end through the binary
- Follow a redirect to the same resource under the approval the fetch has
- Run pre_tool hooks for each web_fetch redirect instead of stopping at it
- Ask about a web_fetch redirect inside the call that met it
- Run a search a deny rule reaches into without the paths it names
- Describe the input line as it now is in the terminal interface's own documentation
- Name what the test terminal keeps of its main screen behind the alternate one
- Take a paste into the answer to a question asked between turns, and complete no command name into an answer
- Document the input line's keys, its history and where it is kept, pasting and completion
- Test the dashboard's prompt line and the Manager agent's own history, and remove a failed test's directories too
- Take what is pasted into the dashboard's prompt line, and edit it with the keys of a session's prompt
- Test the input line's history, pastes, completion and keys on pseudo-terminals at both front ends
- Add a pseudo-terminal with a screen to the test support, for tests of what the interface draws
- Give the input line history, completion, drafts of several lines and bracketed paste at both terminal front ends
- Add a per-project history of what was entered and the completion of command names and paths
- Let the input line's editor hold a draft of several lines, long pastes folded, and a kill buffer
- Call only the background session of its directory the Manager agent
- Say what the sessions the Manager agent starts inherit, and use a model of the docs' own in the example
- Give an order that is on its way before the dashboard closes
- Test that the Manager agent resumes its conversation and runs on [manager] model
- Document the Manager agent: its orders, its row on the dashboard, its settings
- Test the Manager agent end to end, and that reading a request attaches to nothing
- Have an order wait out a Manager agent that is between two turns
- List manager order and manager mcp in atelier --help
- Show the Manager agent on the dashboard, and give it an order with o
- Add the Manager agent, a background session that directs the others, and atelier manager order
- Let a session be opened with a role of its own: its prompt, its tools, news while idle
- List what a session asks in its owner's status, so reading it attaches to nothing
- Move nixvm to 0.0.17 and see a guest waiting for input on the thread that reads for it
- Update the lockfile to the latest compatible versions
- Move rsurl to 0.1.23, which takes compcol 0.8 and purecrypto 0.10.9
- Say that a timed-out script's worker is stopped, not left spinning
- Move kataan to 0.0.11 and tell it how much stack a script's thread has
- Move oxideav-pdf to 0.3 and tell PDF lines apart by the size text is drawn at
- Move purecrypto to 0.10 so the lockfile holds one copy of it
- Remove the bootstrap work-split document and describe what regex, ignore and globset are for
- Say the ChatGPT sign-in link at every terminal of the session
- Document session/stop and keep what a background session said while no terminal was looking
- Point the protocol's typing note at the section on when a loop runs
- Show the next terminal what a session with no terminal said while nobody was attached
- Tell every terminal when what waited for a turn is dropped
- Give a remote terminal the settings and review screens and the owner's keys
- Let a remote read the workers screen, drop the queue, stop loops and say it is typing
- Document session_stop, the kinds of session and background sessions in the Manager tools
- Test stopping a background session at work, and end what a failed test leaves running
- Stop a background session at work with session_stop, and call background sessions that
- State only what the board holds and what a build without the terminal interface lacks
- Wait for a test session to take remotes before acting on it
- Test a managed session from a cold start and resumed by its id
- Count one session, one turn and one saved conversation in the singular
- Document the Manager tools and the [manager] approvals key
- Tell an agent only about the Manager tools it has and the approvals it may answer
- Test the Manager tools over MCP against running sessions
- Say what steering, interrupting and "always" do in the Manager tools' own words
- Serve Atelier Manager's controls to an agent with atelier manager mcp
- Read a [manager] table from the user's own atelier.toml only
- Say in the permissions guide which redirect addresses end a fetch with an error
- Follow a redirect only where every approval its fetch may be under allows it
- Say in the permissions guide that an agent's own rules join the session's
- Check every web_fetch redirect against the permission rules before following it
- Show risk signals for MCP tool calls at the approval prompt
- Refuse writing bash commands in plan mode even when an allow rule covers them
- Match grep, glob, ls and tree rules on the path a call starts from
- Give every subagent a hook let start its subagent_stop
- Hold an isolated agent's own deny rules in its worktree as in the project
- Report the approval reviewer's verdicts on a background subagent's calls as approval events
- Fire subagent_start and subagent_stop hooks around every subagent
- Let an agent file hold permission rules of its agent's own
- Let an agent file set the reasoning effort of its agent
- List /stop among the commands in the quickstart
- Say when a session could not be stopped, and test that one outlives a terminal that hangs up
- Document sessions in the background, /stop and --foreground
- Stop what a session started when /stop ends it, and wait for a stopping session instead of joining it
- Test a background session's start: what it says, a coordinator that cannot be had, a terminal gone early
- Run a terminal's session in a background process it attaches to, and end it with /stop
- Accept --foreground and hand a session's flags on to the process that runs it

## [0.1.4](https://github.com/KarpelesLab/atelier/compare/v0.1.3...v0.1.4) - 2026-12-13

### Other

- Keep usage and discard truncated or over-budget tool calls
- Interrupt Claude and Azusa generation at the live usage threshold
- Enforce Codex step limits and interrupt active turns on budget exhaustion
- Observe shell, provider CLI and worker merge edits for scoped file rewind
- Document native plugin components, precedence and code activation
- Cap priced streams and stop running model workers at the session limit
- Support native plugin commands, agents and explicitly enabled hooks and MCP servers
- Keep Claude fixture JSON intact on Ubuntu and await persistence before takeover
- Isolate CLI and worker fixtures across simultaneous tests
- Publish status changes made during the coordinator handshake
- Protect saved context and reject incomplete file restores
- Restrict Manager attachments to requests for program-owned sessions
- Document saved conversations, checkpoint scope and Manager request handling
- Route opt-in print, serve and ACP decisions through Manager with deadlines and cancellation
- Browse and fork saved conversations from Atelier Manager
- Flag partial CLI dollar estimates in usage summaries and stats
- Reset Codex effort to project defaults and cover CLI effort controls
- Preserve REPL tool approval prompts for MCP and scripted clients
- Exercise CLI session forks and deferred chat rewinds through both adapters
- Apply the shared spending limit to ChatGPT Responses requests and approval reviews
- Exercise detached Manager replies through installed Codex and Claude CLIs
- Save project conversations, fork and rewind checkpoints, and connect CLI controls
- Share session budgets with Azusa workers and log their CLI usage
- Document CLI review permissions, reasoning levels and model metadata
- Share line REPL sessions with Manager while preserving piped input
- Configure CLI reasoning effort and prepare isolated read-only review sessions
- Account for distinct CLI token reports, prices and session budgets
- Install and update native skill plugins from local marketplace catalogs
- Wire plugin administration into the Atelier CLI
- Manage Codex and Claude plugin marketplaces through Atelier

## [0.1.3](https://github.com/KarpelesLab/atelier/compare/v0.1.2...v0.1.3) - 2026-12-13

### Added

- keep approved guest package installs in a locked per-project layer
- enforce sandbox hostname rules with nixvm TLS and HTTP checks
- warn and stop priced chat requests at a user-defined session budget
- report local inference exits and release unused models between sessions
- start and resume background sessions from Atelier Manager
- run project MCP and language servers and interactive commands in the sandbox
- manage live Atelier sessions and answer pending requests from a terminal dashboard
- detect the main AI and let it choose Codex or Claude per Azusa task
- combine worker results with an offline rebase before touching the host branch
- run Azusa jobs in parallel and review their results in /workers
- select Azusa tools from manifests and persist isolated project caches and memories
- run both Azusa CLIs without tool prompts and report worker discovery in doctor
- delegate Git project edits to standalone Codex or Claude workers in Azusa
- drive Codex through app-server with --codex, streamed turns and resumable threads
- oxinfer draws, edits, reads and measures images for the agent
- --local uses an oxinfer that is already running rather than start another
- /oxinfer shows the server's cluster and manages its models, and its progress is shown before the first token
- semantic_search ranks the project's files against a question with oxinfer's embeddings
- oxinfer video jobs are started, waited for and downloaded into the project
- oxinfer speaks text into a WAV, transcribes recordings and isolates voices
- oxinfer's tools are offered when a server is found at startup
- oxinfer servers among the providers are recognized, with a model per kind
- the coordinator runs the local model's server, each atelier loads its own model, and oxinfer updates itself
- the sandbox fetches its root image, keeps installed packages, and gives a guest a stdin and an environment
- the user-global atelier.toml lies under the project's, table by table
- acp runs a session in another directory beside the first, and claims it
- the local model is chosen by what the machine can run, and oxinfer keeps itself up to date
- node's fs answers to Node's Sync names and callbacks
- the pre-flight says it is asking before the prompt waits on it
- tool calls a model writes as text are run, not shown
- claude's subagents show what they do, and /models lists what claude offers
- the sandbox shows the guest what is kept for the project outside it, read-only
- atelier writes nothing in the project — its state moves to a per-user directory
- node gets fs.promises, top-level await, and outside paths by approval
- a complex bash command's prompt carries the model's reading of it
- with the sandbox on, diagnostics checkers run in the guest
- with the sandbox on, the project's hooks run in the guest
- a command in the sandbox's guest can be given an environment and an input
- the coordinator says who owns a session — no lock file, nothing in the project
- remote control — a second terminal on the session that is running
- the terminal interface shares its live session with remotes on its socket
- one owner per project session — a second atelier is told, and may take it over
- bash — a command the user can type to, on a terminal of its own
- bash — tail, head and grep as parameters, and kept output to look at again
- the compaction threshold follows the model's context window
- subagents as coordinator instances — task's process: true
- the sandbox reaches the hosts it is allowed — [sandbox] network, by name
- git works in a linked worktree and in a submodule in the sandbox
- background jobs and command-file shell lines run in the sandbox
- the sandbox on nixvm 0.0.7 — git commit, cargo and make -j work in the guest
- atelier is a library its program consumes
- serve --listen — the protocol on a Unix socket or loopback, a session per connection
- serve — queries that answer with data where a slash command prints
- settings over the protocol — settings/get and settings/set
- serve — session/history and edits as diffs (event/file_change)
- a model on this machine — atelier --local runs oxinfer
- pre_tool hooks see a command file's shell lines before they run

### Fixed

- return session not found when an ACP child has already exited
- distinguish sessions sharing a process and clear Manager previews on new conversations
- prevent a pending local session from restarting a stopped server
- release sandbox layer locks explicitly across concurrent forks
- discard stale Manager snapshots on return and verify detached Codex replies
- enforce sandbox read-only paths in the Node filesystem API
- stage the Codex tool host and test live Azusa edits with both CLIs
- use nixvm 0.0.17 --no-network for offline Azusa jobs
- use Azusa's packaged nixvm directly and default Git checkouts to delegation
- find Codex in ~/.npm-global/bin when missing from PATH
- oxinfer's probes keep their short-timeout connections to themselves
- oxinfer requests wait as long as they may, not a minute without a byte
- a coordinator whose socket is gone stops, instead of waiting for a connection that cannot come
- /agents stop reaches a process subagent at once, not at its parent's next look
- bash — the status line after the rebase, and a test that raced a job's two streams
- symbols — search with rust-analyzer finds functions, not types alone
- /mcp lists the servers the client attached to the session
- symbols — search on a server just started, the project's symbols only, references less the declaration
- symbols — a server's error without its stack trace, and time to settle after a file is opened
- a slow local model no longer times out while it reads the prompt

### Other

- retire the standalone roadmap and keep caveats with the relevant features
- keep only outstanding work and live verification on the roadmap
- isolate implicit job selection from concurrent shell jobs
- ship and probe the optional sandbox on both fullrust Linux targets
- exercise the composite action with a local release and streaming model
- explain automatic backend selection and mixed Claude and Codex workers
- use fullrust for arm64 and shorten Linux release filenames
- keep coordinator sockets outside the scratch project being cleared
- cover Azusa setup, tool permissions and the Git handoff across interfaces
- explain Codex setup, JSON integration and permission boundaries
- share CLI process handling and the MCP tool relay across backends
- oxinfer's audio, video and embedding tools, and the download they may ask for
- mock model servers say they are not oxinfer, outside their script
- the roadmap records the coordinator running the local model's server
- the local model's server is the coordinator's, with a model per session
- the roadmap records the sandbox in the release binary, on nixvm 0.0.9
- nixvm 0.0.9 from crates.io, in place of its master by revision
- the sandbox in the release binary, its fetched root image, and what nixvm's master settled
- the sandbox compiles for fullrust, and the x86-64 release binary is built with it
- the sandbox's guest is nixvm's Sandbox::execute, and its read-only paths nixvm's
- TEMPORARY — nixvm from its master by git revision, until 0.0.9 is released
- open decision 5 settled — the user-global file under the project's
- M14 acp claims, take-over tests, claim cost
- a take-over across a coordinator restart, and what the claim costs a start
- M23 model choice and oxinfer updates
- open decision 4 was settled by M20's parallel reads
- M7 text tool-call dialects; M7 done
- Claude backend subagent activity and /models
- the roadmap follows the state directory and what now runs in the guest
- where a project's state is kept, now that it is not in the project
- M8 async fs and approved outside paths
- M9 pre-flight summary
- a closure handed to map_err as itself, as clippy 1.99 asks
- what runs in the sandbox and what stays on the host, and why
- mark built milestones, record settled decisions
- the roadmap records one session per directory, held by the coordinator
- roadmap — what landed on 2026-11-17, and what is next
- the sandbox on nixvm 0.0.8
- web_search — SearXNG as run against a real instance
- claude — the live tests as run on 2026-11-17, and what they do not reach
- acp — what was tried against the protocol's own client library
- symbols against real language servers, opt-in, and what they showed
- the prompt cache's benefit, measured against a live endpoint
- roadmap — the sandbox after nixvm 0.0.7, and what is next
- the 27B at 3 bits, for machines with less memory
- roadmap — M24, a backend for other interfaces
- the local model — why the 27B, and that smaller ones do poorly
- wait for the client to read the server's status in the symbols test

## [0.1.2](https://github.com/KarpelesLab/atelier/compare/v0.1.1...v0.1.2) - 2026-11-13

### Added

- symbols — code navigation through a language server, or the text
- an approval reviewer — a model answers the prompts nobody can (M17)
- atelier acp — an Agent Client Protocol agent, for editors (M21)
- /loop — re-send a prompt at an interval while the session is idle
- advisory locks — instances say which paths they are working on
- an idle instance can be woken by its peers (opt-in)
- peer_ask — put a question to another instance's agent and get its answer
- atelier mcp — atelier's tools as an MCP server over stdio (M20)
- code mode — node scripts call the session's tools (M20)
- a GitHub Action — review pull requests, run prompts, answer @atelier
- worktree isolation for subagents — isolation: worktree (M18)
- background subagents — task with background: true (M18)
- model: in a command file's front matter, for that turn only
- MCP prompts as slash commands — /mcp:<server>:<prompt>
- [instructions] files — instruction files named in the settings
- /init — have the agent write the repository's AGENTS.md
- atelier serve — a protocol to embed atelier, JSON-RPC over stdio (M21)
- project trust — atelier.toml runs and grants nothing until accepted (M17)
- sandboxed bash on nixvm, behind an opt-in `sandbox` feature
- /goal — keep working until a stated condition holds
- atelier doctor — a checklist of the setup
- atelier debug prompt — print the first request without sending it
- atelier review — a read-only review of a change
- a finished background job announces itself (M20)
- read-only tool calls of one model step run in parallel (M20)
- OAuth sign-in for remote MCP servers — /mcp login, /mcp logout (M20)
- deferred MCP tools — mcp_search and mcp_call past a spec budget (M20)
- connect configured MCP servers concurrently (M20)
- keep MCP tool annotations and show them in /tools (M20)
- pass MCP server instructions to the model as standing context (M20)
- MCP per-server tool filters, timeouts and enabled = false (M20)
- usage log, atelier stats, /usage
- named providers, a model per role, request variants
- permission modes — plan, ask-edits, auto-edit, yolo (M17)
- subagents — the `task` tool, agents as files, the step cap (M18)
- /context — where the context window goes
- compaction in stages — prune tool output, hand-off summary, /compact, retry on overflow
- save tool output past the budget to a file, return head and tail
- ask tool, a structured question answered on the input line
- hooks — user-configured commands on lifecycle events (M19)
- skills — SKILL.md directories, the `skill` tool, `/skills` (M19)
- custom slash commands from Markdown files (M19)
- permission rules — allow / ask / deny patterns per call (M17)
- web_search tool with searxng, brave, tavily and duckduckgo providers
- diagnostics for every language, reporting only what changed
- machine-usable --print (JSON output, stream input, step limit, schema)
- load all instruction files, with imports, a byte budget and nested files on demand
- durable memory — `memory` tool, ambient index, `/memory` (M15)

### Fixed

- coordinator queues an answer under the lock its request ran under
- a subagent runs in its parent's current mode, and isn't compacted at its end
- never leave two user messages in a row in the conversation
- /trust revoke withdraws MCP instructions, prompts and deferral too
- gate a project's [sandbox] enabled behind project trust
- gate a project's [search] url — the user's search key was sent to it
- a command file's shell lines ask even while the sandbox is on
- permission rules and modes govern claude's built-in tools
- confine instruction imports to the repository; keep the memory index in every request

### Other

- roadmap — M15–M22 status after the last merges
- a newer push cancels the older run on the same branch
- bring configuration, tools, hooks and protocol in line with the code
- fix two races in the peer-message and background-job tests
- roadmap — status of M15–M22
- keep the polled background job running until it is polled
- a cache-stable prompt — constant system message, context with the user turn
- roadmap — drop M16, sandbox on nixvm
- roadmap M15–M22, from a review against Claude Code, opencode and Codex

## [0.1.1](https://github.com/KarpelesLab/atelier/compare/v0.1.0...v0.1.1) - 2026-11-13

### Other

- drive releases with release-plz
- fullrust x86_64 build, gzip-compressed assets
- atelier's own terminal layer replaces crossterm
- Build without the TUI on fullrust (libc-free static Linux)
- a daemon connecting every atelier on the machine
- Claude backend: messages typed mid-turn join the running turn
- v0.1.0 released
