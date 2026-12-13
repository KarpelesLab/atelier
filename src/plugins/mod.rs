//! Plugin management runs as a user command, outside any session. The CLI
//! backends own their catalogs, installation paths, prompts and credentials.
//! No plugin command is registered as a tool or delegated to a shell.

mod bundle;
mod native;
mod runtime;

pub(super) use native::{agent_dirs, command_dirs, skill_dirs};
pub(super) use runtime::{plugin_hooks, runtime_user};

use std::process::Command;

use anyhow::{Context, Result, bail, ensure};

use crate::config::{Backend, Config, cli_bin};
use crate::{Settings, headless, trust};

const HELP: &str = "\
usage: atelier plugin [--backend codex|claude|atelier] [--json] COMMAND

  list [--available]           list plugins (default), include available ones as JSON
  install NAME@MARKET          install from a registered marketplace
  update NAME@MARKET           install the current version from that marketplace
  remove NAME@MARKET           uninstall a plugin
  enable NAME@MARKET           allow the installed native plugin to run code
  disable NAME@MARKET          revoke that permission for new sessions
  marketplace list             show registered marketplaces
  marketplace add SOURCE       register a directory or a provider-supported Git source
  marketplace update [MARKET]  refresh a marketplace, or all when omitted
  marketplace remove MARKET    unregister a marketplace

The configured main AI selects the backend unless you pass --backend.
The atelier backend installs local bundles. Hooks, servers and shell templates
need explicit enablement for each installed version. These can run host code.
Only install plugins you trust. Restart the session to pick up changes.
Use --json for the selected backend's own output format.";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Manager {
    Codex,
    Claude,
    Atelier,
}

impl Manager {
    /// Reuse normal auto-detection and project trust without the side effects
    /// of starting a session (hooks, MCP connections and coordinator).
    fn default_for_project() -> Result<Self> {
        let root = std::env::current_dir()?;
        let project = Settings::load(&root)?;
        let trust = trust::Trust::load(&root, &project, trust::Store::from_env());
        let (cfg, _) = Config::startup(
            None,
            trust.active().then_some(&project),
            &Settings::load_user()?,
            false,
        )?;
        match cfg.backend {
            Backend::Codex { .. } => Ok(Self::Codex),
            Backend::Claude { .. } => Ok(Self::Claude),
            Backend::OpenAi => Ok(Self::Atelier),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action<'a> {
    List { available: bool },
    Install(&'a str),
    Update(&'a str),
    Remove(&'a str),
    Enable(&'a str),
    Disable(&'a str),
    Markets,
    AddMarket(&'a str),
    UpdateMarket(Option<&'a str>),
    RemoveMarket(&'a str),
}

#[derive(Debug)]
struct Request<'a> {
    backend: Option<Manager>,
    action: Action<'a>,
    json: bool,
}

fn parse(args: &[String]) -> Result<Request<'_>> {
    let (mut backend, mut available, mut json) = (None, false, false);
    let mut words = Vec::new();
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--json" => json = true,
            "--available" => available = true,
            _ if arg == "--backend" || arg.starts_with("--backend=") => {
                ensure!(backend.is_none(), "pass --backend only once");
                let name = arg.strip_prefix("--backend=").or_else(|| args.next());
                backend = Some(match name {
                    Some("codex") => Manager::Codex,
                    Some("claude") => Manager::Claude,
                    Some("atelier") => Manager::Atelier,
                    _ => bail!("--backend requires codex, claude or atelier"),
                });
            }
            _ if arg.starts_with('-') => bail!("unknown option {arg:?}"),
            _ if arg.trim().is_empty() => bail!("empty argument"),
            _ => words.push(arg),
        }
    }
    use Action::*;
    let action = match words.as_slice() {
        [] | ["list"] => List { available },
        ["install" | "add", id] => Install(id),
        ["update" | "upgrade", id] => Update(id),
        ["remove" | "uninstall", id] => Remove(id),
        ["enable", id] => Enable(id),
        ["disable", id] => Disable(id),
        ["marketplace"] | ["marketplace", "list"] => Markets,
        ["marketplace", "add", src] => AddMarket(src),
        ["marketplace", "update" | "upgrade"] => UpdateMarket(None),
        ["marketplace", "update" | "upgrade", name] => UpdateMarket(Some(name)),
        ["marketplace", "remove", name] => RemoveMarket(name),
        _ => bail!("unknown plugin command or wrong argument count"),
    };
    ensure!(
        !available || matches!(action, List { .. }),
        "--available requires list"
    );
    Ok(Request {
        backend,
        action,
        json: json || available,
    })
}

/// Translate only the common operations. In particular, the user cannot
/// unintentionally pass the native CLI a flag that skips a confirmation.
fn provider_args(manager: Manager, action: Action<'_>, json: bool) -> Vec<&str> {
    use Action::*;
    let claude = manager == Manager::Claude;
    let mut args = vec!["plugin"];
    match action {
        List { available } => {
            args.push("list");
            if available {
                args.push("--available");
            }
        }
        Install(id) if claude => args.extend(["install", id, "--scope", "user"]),
        Update(id) if claude => args.extend(["update", id, "--scope", "user"]),
        Remove(id) if claude => args.extend(["uninstall", id, "--scope", "user", "--keep-data"]),
        // Codex add also refreshes an existing plugin from the current catalog.
        Install(id) | Update(id) => args.extend(["add", id]),
        Remove(id) => args.extend(["remove", id]),
        Enable(_) | Disable(_) => unreachable!("native plugin code permissions"),
        Markets => args.extend(["marketplace", "list"]),
        AddMarket(src) => args.extend(["marketplace", "add", src]),
        UpdateMarket(name) => {
            args.extend(["marketplace", if claude { "update" } else { "upgrade" }]);
            args.extend(name);
        }
        RemoveMarket(name) => {
            args.extend(["marketplace", "remove", name]);
            // Without a scope Claude removes declarations from every scope.
            if claude {
                args.extend(["--scope", "user"]);
            }
        }
    }
    if json {
        args.push("--json");
    }
    args
}

pub(super) fn run_command(args: &[String]) -> Result<u8> {
    if args.iter().any(|s| s == "--help" || s == "-h") {
        println!("{HELP}");
        return Ok(0);
    }
    let request = match parse(args) {
        Ok(request) => request,
        Err(e) => {
            eprintln!("atelier plugin: {e}\n\n{HELP}");
            return Ok(headless::EXIT_USAGE);
        }
    };
    let manager = match request.backend {
        Some(manager) => manager,
        None => Manager::default_for_project()?,
    };
    let name = match manager {
        Manager::Codex => "codex",
        Manager::Claude => "claude",
        Manager::Atelier => return native::run(request.action, request.json),
    };
    ensure!(
        !matches!(request.action, Action::Enable(_) | Action::Disable(_)),
        "enable and disable require --backend atelier"
    );
    let bin = cli_bin(name);
    let status = Command::new(&bin)
        .args(provider_args(manager, request.action, request.json))
        .status()
        .with_context(|| format!("starting {bin:?} for {name} plugin management"))?;
    Ok(status
        .code()
        .and_then(|c| c.try_into().ok())
        .unwrap_or(headless::EXIT_ERROR))
}
