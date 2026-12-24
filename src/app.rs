//! The `atelier` program, as functions: [`main`] is all of it, and
//! [`open_session`] the part every way of running a session starts with —
//! which is also where a program that embeds atelier starts.

use std::process::ExitCode;

use anyhow::Result;

use crate::config::Config;
use crate::settings::Settings;
use crate::*;

/// The exit status is part of the headless contract (see `headless`): 0 for
/// success, 1 for a failure, 2 for a usage error, then one per way a
/// `--print` run can end short of an answer.
/// Run atelier with the process's arguments, to the exit status.
pub fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    exit_code(run(&args))
}

fn exit_code(result: Result<u8>) -> ExitCode {
    match result {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("Error: {e:?}");
            ExitCode::from(headless::EXIT_ERROR)
        }
    }
}

/// The subcommands atelier runs itself with: the coordinator daemon, the
/// relay claude launches, a sandboxed command, a subagent in a process of
/// its own.
const HELPERS: [&str; 4] = [
    "coordinator",
    "mcp-serve",
    sandbox::HELPER,
    agent::SUBAGENT_HELPER,
];

/// For a program that embeds atelier and has no `atelier` binary beside it:
/// call this first thing in `main` with the arguments (less the program's
/// name). When they are one of atelier's own helper invocations — atelier
/// starts copies of the running program for the coordinator, the local
/// model's server, the Claude relay, the sandbox, subagents that run as
/// processes and the session a terminal shows (`manager --host`) — it runs
/// it and gives
/// the exit status to leave with; otherwise `None`, and the program goes
/// on. The alternative is [`set_helper_exe`].
pub fn helper(args: &[String]) -> Option<ExitCode> {
    let first = args.first()?;
    let host = first == "manager" && args.get(1).is_some_and(|a| a == "--host");
    (host || HELPERS.contains(&first.as_str())).then(|| exit_code(run(args)))
}

static HELPER_EXE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Name the `atelier` program to start for helper processes, for a host
/// that does not call [`helper`]. Counts the first time only.
pub fn set_helper_exe(path: impl Into<std::path::PathBuf>) {
    let _ = HELPER_EXE.set(path.into());
}

/// The program atelier starts copies of: the one named with
/// [`set_helper_exe`], else the running one.
pub fn helper_exe() -> std::io::Result<std::path::PathBuf> {
    match HELPER_EXE.get() {
        Some(path) => Ok(path.clone()),
        None => std::env::current_exe(),
    }
}

/// The program, given its arguments (less its name).
pub fn run(args: &[String]) -> Result<u8> {
    // `atelier sandbox-exec …`: one command in a nixvm guest, started by the
    // `bash` tool (see `sandbox`). Before anything reads the other arguments:
    // one of them is the command.
    if args.first().map(String::as_str) == Some(sandbox::HELPER) {
        return Ok(sandbox::helper_main(&args[1..]));
    }
    // Which program this is, before an update can replace it on disk.
    update::note_started();
    // Anywhere among the options (what follows a bare `--` is a prompt).
    if args
        .iter()
        .take_while(|a| *a != "--")
        .any(|a| a == "--version" || a == "-V")
    {
        println!("{}", update::version_line());
        return Ok(0);
    }
    // `atelier update`: install the latest release now (see `update`).
    if args.first().map(String::as_str) == Some("update") {
        return update::run_command().map(|()| 0);
    }
    // Manage extensions without opening a session or running project hooks.
    if matches!(args.first().map(String::as_str), Some("plugin" | "plugins")) {
        return plugins::run_command(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("sessions") {
        return session::archive::list_command(&args[1..]);
    }
    // The manager observes existing owners without opening a session here.
    if args.first().map(String::as_str) == Some("manager") {
        #[cfg(unixlike)]
        return manager::run(&args[1..]);
        #[cfg(not(unixlike))]
        anyhow::bail!("Atelier Manager needs the Unix coordinator");
    }
    // `atelier coordinator [status|stop]`: the daemon that connects atelier
    // instances (they launch it themselves), or a word with it (see `coord`).
    if args.first().map(String::as_str) == Some("coordinator") {
        return coord::run_command(&args[1..]).map(|()| 0);
    }
    // `atelier subagent …`: the child of one `task` call, as a process of
    // its own; started by the session that made the call (see
    // `agent::subagent`).
    if args.first().map(String::as_str) == Some(agent::SUBAGENT_HELPER) {
        return finish(agent::subagent_main(&args[1..]));
    }
    // `atelier permissions check …`: what the permission rules decide for a
    // call, and which rule decided (see `permissions`).
    if args.first().map(String::as_str) == Some("permissions") {
        return permissions::run_command(&args[1..]).map(|()| 0);
    }
    // `atelier sandbox status|run …`: what the sandbox would do here, or a
    // command run in it by hand (see `sandbox`).
    if args.first().map(String::as_str) == Some("sandbox") {
        return sandbox::run_command(&args[1..]);
    }
    // `atelier local [status|download|update|stop]`: the model on this
    // machine (see `local`; its server is the coordinator's to run).
    if args.first().map(String::as_str) == Some("local") {
        return local::run_command(&args[1..]).map(|()| 0);
    }
    // `atelier oxinfer [status|models|catalog|requests]`: the oxinfer
    // server among the providers, from a shell (see `oxinfer::command`).
    if args.first().map(String::as_str) == Some("oxinfer") {
        return crate::oxinfer::command::run_command(&args[1..]);
    }
    // `atelier doctor`: check the setup a session here would run with,
    // without starting one (see `doctor`).
    if args.first().map(String::as_str) == Some("doctor") {
        return Ok(doctor::run_command(&args[1..]));
    }
    // `atelier stats …`: totals of the usage log (see `usage`).
    if args.first().map(String::as_str) == Some("stats") {
        return usage::run_command(&args[1..]).map(|()| 0);
    }
    // `atelier trust [status|accept|revoke] [path]`: whether a project's
    // `atelier.toml` may run commands and grant access (see `trust`).
    if args.first().map(String::as_str) == Some("trust") {
        return trust::run_command(&args[1..]);
    }
    // `atelier mcp-serve <socket>`: the MCP server the CLI backends
    // launch — a relay back to the atelier process that owns the
    // session (see `claude::relay`). Nothing else runs in that mode.
    #[cfg(unixlike)]
    if args.first().map(String::as_str) == Some("mcp-serve") {
        let socket = args
            .get(1)
            .ok_or_else(|| anyhow::anyhow!("usage: atelier mcp-serve <socket>"))?;
        return claude::relay(socket).map(|()| 0);
    }
    // `atelier mcp …`: atelier's tools as an MCP server on stdio, for another
    // program's agent (see `mcp::server`). No model, no interface.
    if args.first().map(String::as_str) == Some("mcp") {
        return mcp::server::run_command(&args[1..]);
    }
    // `atelier review …` and `atelier debug prompt …`: runs of their own, on
    // the session set up below like any other. Their arguments are their
    // own (see `cli::subcommand`).
    let sub = match cli::subcommand(args) {
        Ok(sub) => sub,
        Err(cli::Early::Help(text)) => {
            println!("{text}");
            return Ok(0);
        }
        Err(cli::Early::Usage(msg)) => {
            eprintln!("atelier: {msg}");
            return Ok(headless::EXIT_USAGE);
        }
    };
    // Everything else is flags (see `cli`): `--continue`/`-c` resumes the
    // saved session; `--print`/`-p` runs non-interactively and exits (see
    // `headless::run`). The two combine (`--continue --print ...`) to resume
    // history and then run a prompt against it.
    let cli = match cli::parse(if sub.is_some() { &[] } else { args }) {
        Ok(cli) => cli,
        Err(msg) => {
            eprintln!("atelier: {msg}\n\n{}", cli::USAGE);
            return Ok(headless::EXIT_USAGE);
        }
    };
    if cli.help {
        println!("{}", cli::USAGE);
        return Ok(0);
    }
    // `--mode`, else `ATELIER_MODE`. A value that names no mode stops the
    // run: `plan` misspelt must not quietly become a mode that edits.
    let mode = match cli
        .mode
        .map_or_else(permissions::Mode::from_env, |m| Ok(Some(m)))
    {
        Ok(mode) => mode,
        Err(msg) => {
            eprintln!("atelier: {msg}");
            return Ok(headless::EXIT_USAGE);
        }
    };
    // `settings/get` tells a mode chosen here from one chosen later.
    if let Some(mode) = cli.mode {
        settings_api::mode_from_flag(mode);
    }
    // Daily check for a newer release, in the background (official builds)
    // — but not from a terminal that only shows a session: the process
    // the session runs in checks, and has front ends to tell.
    let at_terminal = {
        use std::io::IsTerminal;
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
    };
    #[cfg(all(unixlike, tui))]
    let front_end = at_terminal
        && sub.is_none()
        && cli.print.is_none()
        && cli.serve.is_none()
        && cli.acp.is_none()
        && cli.listen.is_none()
        && !(cli.foreground || foreground_from_env());
    #[cfg(not(all(unixlike, tui)))]
    let front_end = false;
    if !front_end {
        update::spawn_background_check();
    }
    // `atelier serve --listen …`: sessions for whoever connects, each an
    // `atelier serve` of its own (see `listen`). No session is opened here.
    if let Some(opts) = cli.listen {
        let mut session_args = listen::child_args(args);
        session_args.push("--connection".to_string());
        return listen::run(opts, session_args);
    }
    let backend = if cli.codex {
        Some("codex")
    } else if cli.claude {
        Some("claude")
    } else {
        cli.local.then_some("local")
    };
    // `atelier acp`: the Agent Client Protocol on stdin/stdout, for an editor
    // to drive (see `acp`). The session is opened when the editor asks for
    // one, in the directory it names — so not here.
    if let Some(opts) = cli.acp {
        let (local, live) = (cli.local, cli.live);
        // Whether the directory's session is free is found out there too:
        // an editor cannot be asked, so one that is not stops the session
        // from opening unless the agent was started with `--take-over`.
        let open = move || {
            let root = std::env::current_dir()?;
            let took_over = match own::start(&root, own::Kind::Acp, live, false)? {
                own::Start::Go { took_over } => took_over,
                own::Start::InUse(live) => anyhow::bail!(
                    "{}\n(start the agent as `atelier acp --take-over` to take it over)",
                    own::in_use_message(&live)
                ),
                own::Start::Exit(_) | own::Start::Attach(_) => {
                    anyhow::bail!("a session is already running in this directory; left alone")
                }
            };
            let mut session = with_local(open(backend, mode, None, false)?, local)?;
            if took_over {
                eprintln!("{}", session.try_resume()?);
            }
            #[cfg(unixlike)]
            if cli.manager_requests {
                manager::requests::enable(&session, cli.manager_timeout)?;
            }
            Ok(session)
        };
        // The agent again, for a session in another directory.
        let program = helper_exe()?;
        return Ok(finish(acp::run(
            open,
            backend,
            opts,
            program,
            args.to_vec(),
        )));
    }
    // Who owns this directory's saved session (see `own`): the runs that
    // work on it — the interface, `--print --continue`, `serve` — and not
    // those with a conversation of their own (`review`, `debug prompt`, a
    // one-shot `--print`, a connection of `serve --listen` that does not
    // `--continue`: a listener gives every connection a session, several
    // at once).
    let root = std::env::current_dir()?;
    let owning = match (&sub, &cli.print, &cli.serve) {
        (Some(_), ..) => None,
        (None, Some(_), _) => (cli.resume || cli.manager_requests).then_some(own::Kind::Print),
        (None, None, Some(_)) if cli.connection && !cli.resume => None,
        (None, None, Some(_)) => Some(own::Kind::Serve),
        (None, None, None) if cfg!(tui) && at_terminal => Some(own::Kind::Terminal),
        (None, None, None) => Some(own::Kind::Repl),
    };
    // At a terminal the session runs in a process of its own, and this one
    // is a front end of it (see `background`) — unless it is to run here.
    #[cfg(all(unixlike, tui))]
    if front_end {
        if let Some(code) = background(&root, &cli)? {
            return Ok(code);
        }
        // The session is this process's after all.
        update::spawn_background_check();
    }
    let mut resume = cli.resume;
    if let Some(kind) = owning {
        let interactive = at_terminal && matches!(kind, own::Kind::Terminal | own::Kind::Repl);
        let start = match own::start(&root, kind, cli.live, interactive)? {
            // A program drives `serve`, and can be told and asked.
            own::Start::InUse(live) if kind == own::Kind::Serve => {
                serve::in_use(&live, |choice| own::start(&root, kind, Some(choice), false))
            }
            start => start,
        };
        match start {
            own::Start::Go { took_over } => resume |= took_over,
            // A remote of the session that is running: none is opened here.
            own::Start::Attach(live) if kind == own::Kind::Serve => return own::relay(&live),
            own::Start::Attach(live) => return attach(&live),
            own::Start::InUse(live) => {
                eprintln!("atelier: {}", own::in_use_message(&live));
                return Ok(own::EXIT_IN_USE);
            }
            own::Start::Exit(code) => return Ok(code),
        }
    }
    let mut session = open_selected(
        backend,
        mode,
        cli.local,
        cli.saved.as_ref().map(|(id, _)| id.as_str()),
    )?;
    // The saved session is its owner's: a run that is not, next to one
    // that is, leaves the file as it finds it.
    if owning.is_none() && own::live_elsewhere(&root) {
        session.leave_saved_session();
    }
    if let Some((id, fork)) = cli.saved {
        eprintln!("{}", session.select_saved(&id, fork)?);
    } else if resume {
        eprintln!("{}", session.try_resume()?);
    }
    #[cfg(unixlike)]
    if cli.manager_requests {
        manager::requests::enable(&session, cli.manager_timeout)?;
    }
    // Say which of the project's settings are waiting to be trusted (a
    // headless run can't ask, so it skips them), then run the
    // `session_start` hooks.
    for line in session.start_hooks(cli.print.is_none() && sub.is_none()) {
        eprintln!("{line}");
    }

    match sub {
        Some(cli::Sub::Review(opts)) => {
            return Ok(finish(headless::review::run(session, opts)));
        }
        Some(cli::Sub::DebugPrompt(prompt)) => {
            return Ok(finish(headless::debug_prompt(session, prompt)));
        }
        None => {}
    }

    // Handled before the interactive TUI/REPL branch below, and unconditional
    // on the `tui` feature, so `--print` works in both build configs.
    if let Some(opts) = cli.print {
        return Ok(finish(headless::run(session, opts)));
    }
    // `atelier serve`: the session over JSON-RPC on stdin/stdout, for a
    // program to drive (see `serve`). Its stdout is the protocol's alone.
    if let Some(opts) = cli.serve {
        return Ok(finish(serve::run(session, opts)));
    }

    #[cfg(tui)]
    let result = tui::run(session);
    #[cfg(not(tui))]
    let result = agent::repl(session);
    finish(result).map(|()| 0)
}

/// `ATELIER_FOREGROUND` set to a yes: every interactive session of this
/// environment runs in its terminal's own process, as `--foreground` has
/// one run.
#[cfg(all(unixlike, tui))]
fn foreground_from_env() -> bool {
    std::env::var(ENV_FOREGROUND).is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// The environment's `--foreground`.
#[cfg(all(unixlike, tui))]
const ENV_FOREGROUND: &str = "ATELIER_FOREGROUND";

/// The interactive interface at a terminal, when the session is not this
/// process's to run: the directory's session lives in a background process
/// of its own (see `manager::host`), which outlives this terminal, and
/// this is one of its front ends. One that is running is joined; with none
/// the host is started — with the flags that shape a session — and then
/// joined. Returns the exit status, or `None` when no background session
/// can be had here and the session is to run in this process after all.
#[cfg(all(unixlike, tui))]
fn background(root: &std::path::Path, cli: &cli::Cli) -> Result<Option<u8>> {
    let flags = cli.session_args();
    loop {
        match own::front(root, cli.live, cli.saved.is_some())? {
            own::Front::Foreground => return Ok(None),
            own::Front::Exit(code) => return Ok(Some(code)),
            own::Front::Attach(live) => {
                // A session that is running is what it is: said, so that
                // `--mode plan` is not believed to be in force.
                let shaping: Vec<&str> = flags
                    .iter()
                    .map(String::as_str)
                    .filter(|flag| *flag != "--continue")
                    .collect();
                if !shaping.is_empty() {
                    eprintln!(
                        "atelier: joining the session already running here (pid {}): `{}` \
                         applies to a session that starts, not to this one. /mode, /model and \
                         /resume change it from inside; /stop ends it.",
                        live.record.pid,
                        shaping.join(" ")
                    );
                }
                return attach(&live).map(Some);
            }
            own::Front::Host { take_over } => {
                let mut args = flags.clone();
                if take_over {
                    args.push("--take-over".to_string());
                    // "Continue its session here", even if the owner ends
                    // by itself before it is stopped.
                    if cli.saved.is_none() && !cli.resume {
                        args.push("--continue".to_string());
                    }
                }
                match manager::start(root, &args)? {
                    manager::Started::Ready(pid) => match own::find(root)? {
                        Some(live) if live.record.pid == pid => {
                            return attach(&live).map(Some);
                        }
                        // It ended, or was taken, in the moment between:
                        // looked at again.
                        _ => {}
                    },
                    manager::Started::InUse => {}
                    manager::Started::Exit(code) => return Ok(Some(code)),
                    manager::Started::Unavailable(why) => {
                        eprintln!(
                            "atelier: no background session can be started here ({why}): the \
                             session runs in this terminal, and ends with it."
                        );
                        return Ok(None);
                    }
                }
            }
        }
    }
}

/// Start a local model if requested by a flag or the resolved backend.
/// An unattended download needs prior consent.
pub fn with_local(session: agent::Session, flag: bool) -> Result<agent::Session> {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        // Someone is there to say yes to a download.
        with_local_asking(session, flag, &mut agent::StdoutUi::new())
    } else {
        with_local_asking(session, flag, &mut Quiet)
    }
}

/// [`with_local`], with what it has to say and ask put to `ui`.
pub(crate) fn with_local_asking(
    mut session: agent::Session,
    flag: bool,
    ui: &mut dyn agent::Ui,
) -> Result<agent::Session> {
    if flag || session.config().start_local {
        session.use_local(ui)?;
    }
    Ok(session)
}

/// What starting the local model has to say when nobody is at a terminal:
/// on stderr, since stdout may be a `--print` answer or a protocol.
pub(crate) struct Quiet;

impl agent::Ui for Quiet {
    fn reasoning(&mut self, _: &str) {}
    fn content(&mut self, _: &str) {}
    fn tool_start(&mut self, _: &str, _: &str) {}
    fn tool_end(&mut self, _: &str, _: &str, _: bool) {}
    fn info(&mut self, text: &str) {
        eprintln!("{text}");
    }
    fn ask_approval(&mut self, _: &str, _: &str) -> agent::Approval {
        agent::Approval::Deny
    }
    fn notice(&mut self, text: &str) {
        eprintln!("{text}");
    }
}

/// Choose the backend associated with a saved conversation before starting
/// any CLI, local model or project tools.
pub(crate) fn open_selected(
    backend: Option<&str>,
    mode: Option<permissions::Mode>,
    local: bool,
    saved: Option<&str>,
) -> Result<agent::Session> {
    let backend = selected_backend(backend, saved)?;
    with_local(open(backend, mode, None, false)?, local)
}

/// [`open_selected`], with what starting the local model has to say and
/// ask put to `ui`: for a session whose terminal is another process's.
#[cfg(all(unixlike, tui))]
pub(crate) fn open_selected_asking(
    backend: Option<&str>,
    mode: Option<permissions::Mode>,
    local: bool,
    saved: Option<&str>,
    ui: &mut dyn agent::Ui,
) -> Result<agent::Session> {
    let backend = selected_backend(backend, saved)?;
    with_local_asking(open(backend, mode, None, false)?, local, ui)
}

/// The backend asked for, else the one of the saved conversation `saved`.
fn selected_backend(backend: Option<&str>, saved: Option<&str>) -> Result<Option<&'static str>> {
    let saved_backend = saved
        .map(|id| {
            session::archive::Archive::at(&std::env::current_dir()?)?
                .load(id)
                .map(|book| book.info.backend)
        })
        .transpose()?;
    let named = |name: &str| match name {
        "codex" => "codex",
        "claude" => "claude",
        "local" => "local",
        _ => "openai",
    };
    Ok(backend
        .map(named)
        .or_else(|| saved_backend.as_deref().map(named)))
}

/// Open a session with automatic backend selection unless Claude is requested.
pub fn open_session(claude: bool, mode: Option<permissions::Mode>) -> Result<agent::Session> {
    open(claude.then_some("claude"), mode, None, false)
}

/// [`open_session`] for a subagent that runs as a process of its own (see
/// `agent::subagent`): working in the current directory, but with the
/// settings — and the trust — of `project`, its parent's directory, which
/// is another one when the child works in a worktree; and joined to the
/// coordinator as `name`, the subagent of the instance named `parent`.
pub(crate) fn open_child(
    project: &std::path::Path,
    name: &str,
    parent: &str,
) -> Result<agent::Session> {
    open(None, None, Some((project, name, parent)), true)
}

/// A subagent's process: the project it belongs to, its name among the
/// instances, its parent's.
type ChildOf<'a> = (&'a std::path::Path, &'a str, &'a str);

fn open(
    backend: Option<&str>,
    mode: Option<permissions::Mode>,
    child: Option<ChildOf>,
    native_default: bool,
) -> Result<agent::Session> {
    let root = std::env::current_dir()?;
    // What sessions that were killed left of their short-lived files.
    crate::scratch::sweep();
    let project = child.map_or(root.as_path(), |(project, ..)| project);
    let settings = Settings::load(project).unwrap_or_else(|e| {
        eprintln!("warning: {e:#}; using empty settings");
        Settings::default()
    });

    // The model tables of `atelier.toml` — providers, a model per role
    // (`[defaults] model` among them, when ATELIER_MODEL isn't set),
    // variants — from the project's file over the user-global one. They
    // describe endpoints atelier calls, so none applies to a CLI
    // backend (where the CLI picks unless ATELIER_MODEL says). A user file
    // that can't be read is reported with the permission rules it also
    // holds. The project's file gets a say in where requests go, what runs
    // and what is allowed only once the user has trusted the project (see
    // `trust`); until then its gated parts are left out here and wherever
    // else they would be acted on.
    let trust = trust::Trust::load(project, &settings, trust::Store::from_env());
    let user_settings = crate::plugins::runtime_user();
    let (mut cfg, _) = Config::startup(
        backend,
        trust.active().then_some(&settings),
        &user_settings,
        native_default,
    )?;
    let cli = cfg.backend.is_cli();
    for warning in cfg.apply_settings(&trust.effective(&settings), &user_settings) {
        eprintln!("warning: {warning}");
    }

    // An oxinfer server among the providers brings tools of its own; look
    // for one while the rest starts.
    let oxinfer = crate::oxinfer::spawn_detect(trust.layered(&settings, &user_settings).oxinfer);
    let mut tools = tools::builtin_registry();
    // Join the other atelier instances on this machine, starting the
    // coordinator that connects them if this is the first one up.
    let coordinator = match child {
        None => coord::start(&root, &cfg.model),
        Some((_, name, parent)) => coord::start_child(&root, name, parent, &cfg.model),
    };
    if let Some(c) = &coordinator {
        coord::tools::register(&mut tools, c);
    }
    // Subagents run on atelier's own loop; the CLIs have their own (see
    // `tools::task`). A subagent starts none.
    if !cli && child.is_none() {
        tools.register(Box::new(
            tools::task::TaskTool::new(root.clone(), agents::global_dir())
                .knowing(&cfg.variant_names()),
        ));
    }
    let context = context::default_providers(
        settings.diagnostics.clone(),
        context::InstructionFiles::new(&settings, &user_settings),
        &trust,
    );
    if oxinfer.join().unwrap_or(false) {
        crate::oxinfer::tools::register(&mut tools);
    }
    let mut session =
        agent::Session::with_user(cfg, root, tools, context, settings, user_settings, trust);
    if child.is_none() {
        own::watch_agents(session.agents_counter());
        session.start_project_tools(mode);
    } else if let Some(mode) = mode {
        session.set_mode(mode);
    }
    if let Some(c) = coordinator {
        session.attach_coordinator(c);
    }
    // Restore a prior Sign-in-with-ChatGPT session, if any (it routes
    // atelier's own loop, which the CLI backends don't use).
    if !cli && let Some(tokens) = auth::load() {
        session.use_chatgpt(tokens, None);
    }
    Ok(session)
}

/// Open a session with a role of its own (see `agent::role`) in the
/// current directory, which is atelier's and no project: the Manager
/// agent's (`manager::agent`). It speaks from `system`, has `tools` and no
/// others, and runs in `mode`.
///
/// The backend, the providers and the model are the user's, as any session
/// of theirs has them where no project says otherwise — `model` in place
/// of the main model when one is given — and so are the permission rules,
/// the hooks, the instruction files and the memory notes. What a project
/// brings is left out: no project file is read, no MCP server is
/// connected, there are no subagents, no snapshot of a checkout, and the
/// session does not join the other instances.
#[cfg(all(unixlike, tui))]
pub(crate) fn open_role(
    system: String,
    tools: tools::ToolRegistry,
    model: Option<&str>,
    mode: permissions::Mode,
    ui: &mut dyn agent::Ui,
) -> Result<agent::Session> {
    let root = std::env::current_dir()?;
    let settings = Settings::default();
    let trust = trust::Trust::load(&root, &settings, trust::Store::from_env());
    let mut user = Settings::load_user().unwrap_or_else(|e| {
        eprintln!("warning: {e:#}; using empty settings");
        Settings::default()
    });
    // Servers are a coding session's tools.
    user.mcp.clear();
    user.mcp_http.clear();
    let (mut cfg, _) = Config::startup(None, None, &user, false)?;
    let cli = cfg.backend.is_cli();
    for warning in cfg.apply_settings(&settings, &user) {
        eprintln!("warning: {warning}");
    }
    let files = context::InstructionFiles::new(&settings, &user);
    let context = context::default_providers(Vec::new(), files, &trust)
        .into_iter()
        .filter(|provider| matches!(provider.name(), "instructions" | "memory"))
        .collect();
    let mut session = agent::Session::with_user(cfg, root, tools, context, settings, user, trust);
    session.take_role(system, mode);
    if !cli && let Some(tokens) = auth::load() {
        session.use_chatgpt(tokens, None);
    }
    if let Some(model) = model {
        session.set_model(model);
    }
    with_local_asking(session, false, ui)
}

/// The terminal interface as a remote of the live session `live`.
fn attach(live: &own::Live) -> Result<u8> {
    #[cfg(tui)]
    return tui::remote(live);
    #[cfg(not(tui))]
    {
        let _ = live;
        anyhow::bail!("this build has no terminal interface to be a remote with")
    }
}

/// On the way out: stop the `bash` tool's background jobs and the language
/// servers of the `symbols` tool, which would otherwise outlive atelier.
pub fn finish<T>(result: T) -> T {
    tools::bash::kill_all();
    crate::workers::jobs::shutdown();
    lsp::kill_all();
    own::release();
    result
}
