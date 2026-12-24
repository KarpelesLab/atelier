//! Command-line flags.
//!
//! atelier has few flags and no parser dependency; this is a single pass
//! over the arguments. Options may come in any order and before or after the
//! prompt words (`atelier -p --output-format json "prompt"`), value options
//! take either `--flag value` or `--flag=value`, and a bare `--` ends option
//! parsing so a prompt can itself start with dashes. An option atelier
//! doesn't know is an error rather than part of the prompt: a script that
//! misspells `--max-turns` should find out, not run unbounded.
//!
//! Subcommands that are programs of their own (`update`, `coordinator`, `doctor`,
//! `trust`, `mcp`, `mcp-serve`) are picked off in `main` before this runs. Those that are
//! runs on a session (`review`, `debug prompt`) are recognized by [`subcommand`]; their
//! arguments are their own, parsed by the module that implements them.
//! `serve` is one more exception: it runs a session, so it takes the
//! session's flags and is parsed here. So is `acp`.

use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use crate::headless::{InputFormat, Options, OutputFormat, review};
use crate::permissions::Mode;

/// What a usage error prints after its message, and `--help` on its own.
pub const USAGE: &str = "\
usage: atelier [--continue | --resume ID | --fork ID] [--mode MODE]
               [--attach | --take-over | --cancel] [--foreground]
       atelier sessions [--json]
       atelier --print [options] [--] [prompt...]
       atelier review [--uncommitted | --base BRANCH | --commit SHA] ...
       atelier debug prompt [prompt...]
       atelier doctor [--json] [--offline] [--mcp]
       atelier serve [--continue] [--mode MODE] [--approval-timeout SECS]
                     [--listen WHERE [--allow-origin ORIGIN]... [--max-sessions N]]
       atelier acp [--mode MODE] [--max-turns N]
       atelier manager [list | --json]
       atelier manager order [--no-wait] [--] <order...>
       atelier manager agent [status | stop [--force]]
       atelier manager mcp [--no-approvals]
       atelier update | coordinator [status|stop]
       atelier local [status|download|update|stop]
       atelier oxinfer [status|models [KIND]|catalog [KIND]|requests] [--json]
       atelier permissions check [--mode MODE] -- <command...>
       atelier permissions reviewer-policy
       atelier plugin [--backend NAME] [list|install|update|remove|enable|disable|marketplace] ...
       atelier stats [--days N] [--project] [--json]
       atelier trust [status|accept|revoke] [path]
       atelier mcp [--mode MODE] [--allow-all] [--tools a,b] [--no-tools x,y]

Atelier detects the main AI automatically. Set [defaults] backend in
atelier.toml or use /config. Run atelier doctor --offline to see the
selected backend and available workers in a Git project.

At a terminal, atelier starts this directory's session in a background
process of its own and shows it here: Ctrl-D or /quit leaves the terminal and
the session keeps running, atelier in the same directory comes back to it,
and /stop ends it. One session runs per directory.

  -c, --continue             resume the saved session for this directory
      --resume ID            continue a conversation from atelier sessions
      --fork ID              branch a saved conversation without changing its original
  -p, --print                run one prompt non-interactively and exit
                             (the prompt is read from stdin when not given)
      --manager-requests     send approvals and questions to atelier manager
                             for --print, serve or acp (optional --approval-timeout)
      --local                start a model on this machine
      --mode MODE            how much runs without asking: plan (read-only),
                             delegate (default in Git projects), ask-edits, auto-edit, or yolo
      --foreground           run the session in this terminal's own process:
                             it ends when this terminal does (ATELIER_FOREGROUND=1
                             does the same)
      --attach               when a session is already running in this
                             directory: join it from here as a remote control
                             (without a flag, a terminal joins a background
                             session, is asked about any other, and anything
                             else exits with status 7)
      --take-over            ... or stop it and what it runs, and continue it
                             here
      --cancel               ... or leave it alone and exit (status 8)
  -V, --version              print the version
  -h, --help                 print this help

with --print:
      --output-format FMT    text (default), json, or stream-json
      --input-format FMT     text (default), or stream-json: one
                             {\"type\":\"user\",\"text\":\"...\"} per line on stdin
      --max-turns N          stop a prompt after N model requests
      --output-schema FILE   JSON Schema the final answer must satisfy
      --goal CONDITION       keep working until CONDITION holds (see /goal)

serve: the session as JSON-RPC 2.0 on stdin/stdout, for a program to drive
      --approval-timeout N   seconds an approval or a question waits for the
                             client's answer before it counts as a refusal
      --listen WHERE         serve whoever connects instead, a session each:
                             unix:PATH (a socket only you can open), or
                             127.0.0.1:PORT, [::1]:PORT, localhost:PORT (0 picks
                             one) — JSON-RPC lines or WebSocket, behind a token
                             (written to a file, or taken from ATELIER_SERVE_TOKEN)
      --allow-origin ORIGIN  a web page's origin that may connect (repeatable;
                             none by default), like http://localhost:5173
      --max-sessions N       connections served at once (default 8)

acp: the Agent Client Protocol on stdin/stdout, for an editor to launch
      --max-turns N          stop a prompt after N model requests

exit status: 0 success, 1 error, 2 usage, 3 --max-turns reached,
             4 answer failed --output-schema, 6 --goal not met in its bounds,
             7 a session is already running here and no flag says what to do,
             8 a session is already running here and was left alone

`atelier review --help`, `atelier debug --help`, `atelier doctor --help` and
`atelier mcp --help` describe those commands.";

/// The parsed command line.
#[derive(Debug)]
pub struct Cli {
    /// `--claude`: the Claude Code backend.
    pub claude: bool,
    /// `--codex`: the Codex CLI backend.
    pub codex: bool,
    /// `--local`: a model on this machine (see `local`).
    pub local: bool,
    /// `--continue`/`-c`: resume the saved session first.
    pub resume: bool,
    pub saved: Option<(String, bool)>,
    pub manager_requests: bool,
    pub manager_timeout: Option<Duration>,
    /// `--foreground`: run the interactive session in this process, not in
    /// a background one this terminal attaches to (see `app`).
    pub foreground: bool,
    /// `--help`/`-h`.
    pub help: bool,
    /// `--attach`, `--take-over`, `--cancel`: what to do when another
    /// atelier owns this directory's session (see `own`). `None` asks,
    /// where it can.
    pub live: Option<crate::own::Choice>,
    /// `--mode`: the permission mode to start in.
    pub mode: Option<Mode>,
    /// `--print`/`-p`: run headlessly with these options, instead of the
    /// interactive interface.
    pub print: Option<Options>,
    /// `serve` as the first argument: speak the embedding protocol on
    /// stdin/stdout (see `serve`) instead of the interactive interface.
    pub serve: Option<crate::serve::Options>,
    /// `serve --listen`: serve connections rather than stdin/stdout (see
    /// `listen`).
    pub listen: Option<crate::listen::Options>,
    /// `serve --connection`: this `serve` is one connection's session of a
    /// `serve --listen`, which starts it so (see [`crate::listen::run`]).
    pub connection: bool,
    /// `acp` as the first argument: speak the Agent Client Protocol on
    /// stdin/stdout (see `acp`) instead of the interactive interface.
    pub acp: Option<crate::acp::Options>,
}

/// Parse the arguments after the program name. The error is the message for
/// the user (exit status 2).
pub fn parse(args: &[String]) -> Result<Cli, String> {
    let mut claude = false;
    let mut codex = false;
    let mut local = false;
    let mut resume = false;
    let mut saved = None;
    let mut manager_requests = false;
    let mut foreground = false;
    let mut help = false;
    let mut live = None;
    let mut mode = None;
    let mut print = false;
    let mut output = None;
    let mut input = None;
    let mut max_turns = None;
    let mut schema = None;
    let mut goal = None;
    let mut approval_timeout = None;
    let mut listen = None;
    let mut connection = false;
    let mut allow_origins = Vec::new();
    let mut max_sessions = None;
    let mut words: Vec<&str> = Vec::new();

    // `serve` is a mode of the session like `--print`, so it shares the
    // session's flags; as a subcommand it comes first.
    let serve = args.first().map(String::as_str) == Some("serve");
    // So is `acp`, the same session under another protocol.
    let acp = args.first().map(String::as_str) == Some("acp");
    let mut it = args[usize::from(serve || acp)..].iter().map(String::as_str);
    while let Some(arg) = it.next() {
        if arg == "--" {
            // Everything after is the prompt, dashes and all.
            words.extend(it.by_ref());
            break;
        }
        // A lone `-` is a word, as are arguments that don't start with one.
        if !arg.starts_with('-') || arg == "-" {
            words.push(arg);
            continue;
        }
        // `--flag=value` carries its value; `--flag value` takes the next
        // argument, whatever it looks like.
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v)),
            _ => (arg, None),
        };
        let mut value = || {
            inline
                .or_else(|| it.next())
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match flag {
            "--resume" | "--fork" => {
                if saved.is_some() {
                    return Err("choose one saved session".into());
                }
                saved = Some((value()?.to_string(), flag == "--fork"));
            }
            "--mode" => mode = Some(Mode::parse(value()?).map_err(|e| format!("--mode: {e}"))?),
            "--output-format" => output = Some(output_format(value()?)?),
            "--input-format" => input = Some(input_format(value()?)?),
            "--max-turns" => max_turns = Some(positive(flag, value()?)?),
            "--output-schema" => schema = Some(load_schema(Path::new(value()?))?),
            "--goal" => goal = Some(condition(value()?)?),
            "--approval-timeout" => approval_timeout = Some(positive(flag, value()?)?),
            "--listen" => listen = Some(crate::listen::Where::parse(value()?)?),
            "--allow-origin" => allow_origins.push(crate::listen::origin(value()?)?),
            "--max-sessions" => max_sessions = Some(positive(flag, value()?)?),
            _ if inline.is_some() => return Err(format!("{flag} takes no value")),
            "--claude" => claude = true,
            "--codex" => codex = true,
            "--local" => local = true,
            "--continue" | "-c" => resume = true,
            "--manager-requests" => manager_requests = true,
            "--foreground" => foreground = true,
            "--print" | "-p" => print = true,
            "--help" | "-h" => help = true,
            // Not in the usage: the listener's word to the sessions it
            // starts.
            "--connection" if serve => connection = true,
            "--attach" | "--take-over" | "--cancel" => {
                let choice = match flag {
                    "--attach" => crate::own::Choice::Attach,
                    "--take-over" => crate::own::Choice::TakeOver,
                    _ => crate::own::Choice::Cancel,
                };
                if live.is_some_and(|other| other != choice) {
                    return Err(
                        "--attach, --take-over and --cancel are three answers; pick one"
                            .to_string(),
                    );
                }
                live = Some(choice);
            }
            _ => return Err(format!("unknown option {arg}")),
        }
    }

    if (claude && codex) || (local && (claude || codex)) {
        return Err("choose one of --claude, --codex and --local".into());
    }
    if saved.is_some() {
        if resume || live == Some(crate::own::Choice::Attach) || listen.is_some() || acp {
            return Err("--resume/--fork selects one session and cannot be combined with --continue, --attach, --listen or acp".into());
        }
        resume = true;
    }
    let headless_only = [
        ("--output-format", output.is_some()),
        ("--input-format", input.is_some()),
        // A bound on a prompt, which an editor's session has too.
        ("--max-turns", max_turns.is_some() && !acp),
        ("--output-schema", schema.is_some()),
        ("--goal", goal.is_some()),
    ];
    if !print && let Some((flag, _)) = headless_only.iter().find(|(_, set)| *set) {
        return Err(format!("{flag} only applies with --print"));
    }
    if manager_requests
        && (!cfg!(unixlike)
            || !(serve || acp || print)
            || listen.is_some()
            || live == Some(crate::own::Choice::Attach))
    {
        return Err(
            "--manager-requests requires --print, serve on stdio or acp with a Unix coordinator"
                .into(),
        );
    }
    if !serve && !manager_requests && approval_timeout.is_some() {
        return Err("--approval-timeout only applies with serve".to_string());
    }
    // Only the interactive interface has a background process to do without.
    if foreground && (serve || acp || print) {
        return Err(
            "--foreground only applies to the interactive interface: --print, serve and acp \
             already run in their own process"
                .to_string(),
        );
    }
    if !serve && listen.is_some() {
        return Err("--listen only applies with serve".to_string());
    }
    if listen.is_none() && !allow_origins.is_empty() {
        return Err("--allow-origin only applies with serve --listen".to_string());
    }
    if listen.is_none() && max_sessions.is_some() {
        return Err("--max-sessions only applies with serve --listen".to_string());
    }
    if matches!(listen, Some(crate::listen::Where::Unix(_))) && !allow_origins.is_empty() {
        return Err(
            "--allow-origin only applies to a TCP --listen: a Unix socket takes no WebSocket"
                .to_string(),
        );
    }
    // What to do about a live session is a question for a run that would
    // own this directory's: a one-shot `--print` never does.
    if let Some(choice) = live
        && print
        && !manager_requests
        && !resume
    {
        return Err(format!(
            "{} only applies to a run on the saved session: --print needs --continue for it",
            choice.flag()
        ));
    }
    if let Some(choice) = live
        && listen.is_some()
        && !resume
    {
        return Err(format!(
            "{} only applies to sessions on the saved one: serve --listen needs --continue for it",
            choice.flag()
        ));
    }
    // A remote is a front end: a person's terminal, or a program's `serve`.
    if live == Some(crate::own::Choice::Attach) && (print || acp || listen.is_some()) {
        return Err(
            "--attach is for the terminal interface and for serve: a remote is a front end"
                .to_string(),
        );
    }
    if serve && print {
        return Err("serve and --print are two ways to run; pick one".to_string());
    }
    if serve && let Some(word) = words.first() {
        return Err(format!("serve takes no argument '{word}'"));
    }
    if acp && print {
        return Err("acp and --print are two ways to run; pick one".to_string());
    }
    // The editor starts sessions, each in a directory it names; there is no
    // "this directory's saved session" to resume before it has.
    if acp && resume {
        return Err(
            "--continue does not apply with acp: the editor starts the session".to_string(),
        );
    }
    if acp && let Some(word) = words.first() {
        return Err(format!("acp takes no argument '{word}'"));
    }
    let input = input.unwrap_or(InputFormat::Text);
    if print && input == InputFormat::StreamJson && !words.is_empty() {
        return Err("--input-format stream-json reads its prompts from stdin; \
             drop the prompt argument"
            .to_string());
    }

    Ok(Cli {
        claude,
        codex,
        local,
        resume,
        saved,
        manager_requests,
        manager_timeout: approval_timeout.map(|secs| Duration::from_secs(secs.into())),
        foreground,
        help,
        live,
        mode,
        // Without --print, stray words are ignored, as they always were.
        print: print.then(|| Options {
            output: output.unwrap_or(OutputFormat::Text),
            input,
            max_turns,
            schema,
            goal,
            prompt: (!words.is_empty()).then(|| words.join(" ")),
        }),
        serve: serve.then(|| crate::serve::Options {
            approval_timeout: approval_timeout.map(|secs| Duration::from_secs(secs.into())),
        }),
        connection,
        listen: listen.map(|at| crate::listen::Options {
            at,
            allow_origins,
            max_sessions: max_sessions.map_or(crate::listen::DEFAULT_MAX_SESSIONS, |n| n as usize),
        }),
        acp: acp.then_some(crate::acp::Options { max_turns }),
    })
}

impl Cli {
    /// The flags that shape an interactive session, as arguments: what a
    /// terminal hands the background process it starts the session in (see
    /// `manager::host`, which parses them with [`parse`]). What is this
    /// terminal's own business — where the session runs, what to do about
    /// one that is live — is not among them.
    pub fn session_args(&self) -> Vec<String> {
        // Every field, so that a new flag is thought about here.
        let Cli {
            claude,
            codex,
            local,
            resume,
            saved,
            manager_requests: _,
            manager_timeout: _,
            foreground: _,
            help: _,
            live: _,
            mode,
            print: _,
            serve: _,
            listen: _,
            connection: _,
            acp: _,
        } = self;
        let mut args = Vec::new();
        for (set, flag) in [(claude, "--claude"), (codex, "--codex"), (local, "--local")] {
            if *set {
                args.push(flag.to_string());
            }
        }
        if let Some(mode) = mode {
            args.extend(["--mode".to_string(), mode.name().to_string()]);
        }
        match saved {
            Some((id, fork)) => {
                let flag = if *fork { "--fork" } else { "--resume" };
                args.extend([flag.to_string(), id.clone()]);
            }
            None if *resume => args.push("--continue".to_string()),
            None => {}
        }
        args
    }
}

/// A subcommand that runs on a session, set up by `main` as for any run.
#[derive(Debug)]
pub enum Sub {
    /// `atelier review …` (see [`review`]).
    Review(review::Options),
    /// `atelier debug prompt [prompt…]`: print the first request the prompt
    /// (stdin when `None`) would make.
    DebugPrompt(Option<String>),
}

/// `atelier debug --help`, and what follows a usage error there.
const DEBUG_USAGE: &str = "\
usage: atelier debug prompt [--] [prompt...]

Print, as JSON, the first request the prompt would make (the system message,
the messages, the tools) without sending it. The prompt is read from stdin
when not given.";

/// Why a subcommand's arguments end the program before anything runs.
#[derive(Debug)]
pub enum Early {
    /// `--help`: print this and exit 0.
    Help(&'static str),
    /// A usage error: the message, with the subcommand's usage (exit 2).
    Usage(String),
}

/// The subcommand `args` (after the program name) ask for, if their first
/// word names one; `None` means they are flags for [`parse`].
pub fn subcommand(args: &[String]) -> Result<Option<Sub>, Early> {
    let Some((name, rest)) = args.split_first() else {
        return Ok(None);
    };
    // As for the main flags: what follows a bare `--` is not an option.
    let wants_help = || {
        let options = rest.iter().take_while(|a| *a != "--");
        options.into_iter().any(|a| a == "--help" || a == "-h")
    };
    match name.as_str() {
        "review" if wants_help() => Err(Early::Help(review::USAGE)),
        "review" => match review::parse(rest) {
            Ok(opts) => Ok(Some(Sub::Review(opts))),
            Err(msg) => Err(Early::Usage(format!("review: {msg}\n\n{}", review::USAGE))),
        },
        "debug" if wants_help() => Err(Early::Help(DEBUG_USAGE)),
        "debug" => {
            let usage = |msg: String| Early::Usage(format!("debug: {msg}\n\n{DEBUG_USAGE}"));
            let words = match rest.split_first() {
                Some((what, words)) if what == "prompt" => words,
                Some((what, _)) => return Err(usage(format!("unknown subcommand '{what}'"))),
                None => return Err(usage("what to print is missing".to_string())),
            };
            // No options of its own: a leading `--` lets the prompt start
            // with a dash, as with `--print`.
            let words = match words.split_first() {
                Some((dashes, words)) if dashes == "--" => words,
                Some((option, _)) if option.starts_with('-') && option != "-" => {
                    return Err(usage(format!("unknown option {option}")));
                }
                _ => words,
            };
            Ok(Some(Sub::DebugPrompt(
                (!words.is_empty()).then(|| words.join(" ")),
            )))
        }
        _ => Ok(None),
    }
}

fn output_format(v: &str) -> Result<OutputFormat, String> {
    match v {
        "text" => Ok(OutputFormat::Text),
        "json" => Ok(OutputFormat::Json),
        "stream-json" => Ok(OutputFormat::StreamJson),
        _ => Err(format!(
            "--output-format: unknown format '{v}' (text, json, stream-json)"
        )),
    }
}

fn input_format(v: &str) -> Result<InputFormat, String> {
    match v {
        "text" => Ok(InputFormat::Text),
        "stream-json" => Ok(InputFormat::StreamJson),
        _ => Err(format!(
            "--input-format: unknown format '{v}' (text, stream-json)"
        )),
    }
}

/// A `--goal` condition: some text.
fn condition(v: &str) -> Result<String, String> {
    match v.trim() {
        "" => Err("--goal: the condition is empty".to_string()),
        text => Ok(text.to_string()),
    }
}

fn positive(flag: &str, v: &str) -> Result<u32, String> {
    match v.parse::<u32>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(format!("{flag}: expected a positive number, got '{v}'")),
    }
}

/// Read the schema now, so a bad path or file fails before anything runs.
fn load_schema(path: &Path) -> Result<Value, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("--output-schema: cannot read {}: {e}", path.display()))?;
    let schema: Value = serde_json::from_str(&text)
        .map_err(|e| format!("--output-schema: {} is not JSON: {e}", path.display()))?;
    if !schema.is_object() {
        return Err(format!(
            "--output-schema: {} must hold a JSON object",
            path.display()
        ));
    }
    Ok(schema)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_ok(args: &[&str]) -> Cli {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        parse(&args).expect("parses")
    }

    fn parse_err(args: &[&str]) -> String {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        parse(&args).expect_err("is a usage error")
    }

    #[test]
    fn no_arguments_is_interactive() {
        let cli = parse_ok(&[]);
        assert!(!cli.claude && !cli.resume && !cli.help && cli.print.is_none());
    }

    #[test]
    fn mode_flag() {
        assert_eq!(parse_ok(&[]).mode, None);
        assert_eq!(parse_ok(&["--mode", "plan"]).mode, Some(Mode::Plan));
        assert_eq!(
            parse_ok(&["-p", "--mode=ask-edits", "hi"]).mode,
            Some(Mode::AskEdits)
        );
        // A misspelt mode stops the run rather than falling back to another.
        assert!(parse_err(&["--mode", "pln"]).contains("unknown mode 'pln'"));
        assert_eq!(parse_err(&["--mode"]), "--mode needs a value");
    }

    #[test]
    fn what_to_do_about_a_live_session_is_one_flag() {
        use crate::own::Choice;
        assert_eq!(parse_ok(&[]).live, None);
        assert_eq!(parse_ok(&["--take-over"]).live, Some(Choice::TakeOver));
        assert_eq!(parse_ok(&["serve", "--cancel"]).live, Some(Choice::Cancel));
        assert_eq!(
            parse_ok(&["-c", "-p", "--take-over", "go"]).live,
            Some(Choice::TakeOver)
        );
        assert_eq!(parse_ok(&["--attach"]).live, Some(Choice::Attach));
        assert_eq!(parse_ok(&["serve", "--attach"]).live, Some(Choice::Attach));
        assert!(parse_err(&["--take-over", "--cancel"]).contains("pick one"));
        assert!(parse_err(&["--attach", "--take-over"]).contains("pick one"));
        // A remote is a front end.
        for args in [
            &["-c", "-p", "--attach", "go"][..],
            &["acp", "--attach"],
            &["serve", "--listen", "unix:/run/x/a.sock", "-c", "--attach"],
        ] {
            assert!(
                parse_err(args).contains("a remote is a front end"),
                "{args:?}"
            );
        }
        // Only for a run that would own the saved session.
        assert!(parse_err(&["-p", "--take-over", "go"]).contains("--print needs --continue"));
        let listen = ["serve", "--listen", "unix:/run/x/a.sock", "--cancel"];
        assert!(parse_err(&listen).contains("serve --listen needs --continue"));
        // The listener's word to its sessions is `serve`'s alone.
        assert!(parse_ok(&["serve", "--connection"]).connection);
        assert!(parse_err(&["--connection"]).contains("unknown option"));
    }

    #[test]
    fn foreground_is_the_interactive_interfaces_flag() {
        assert!(!parse_ok(&[]).foreground);
        assert!(parse_ok(&["--foreground", "--continue"]).foreground);
        for args in [
            &["-p", "--foreground", "go"][..],
            &["serve", "--foreground"],
            &["acp", "--foreground"],
        ] {
            assert!(
                parse_err(args).contains("only applies to the interactive interface"),
                "{args:?}"
            );
        }
    }

    /// What shapes the session reaches the process it runs in, and parses
    /// there to the same; what is the terminal's own does not.
    #[test]
    fn the_session_flags_are_handed_on_as_arguments() {
        assert!(parse_ok(&[]).session_args().is_empty());
        assert!(parse_ok(&["--foreground"]).session_args().is_empty());
        assert!(parse_ok(&["--take-over"]).session_args().is_empty());
        let args = |given: &[&str]| parse_ok(given).session_args();
        assert_eq!(args(&["-c"]), ["--continue"]);
        assert_eq!(
            args(&["--codex", "--mode=plan", "--cancel"]),
            ["--codex", "--mode", "plan"]
        );
        assert_eq!(
            args(&["--fork", "ab12", "--local"]),
            ["--local", "--fork", "ab12"]
        );
        for given in [
            &["--claude", "--mode", "yolo", "--continue"][..],
            &["--local", "--resume", "id-1"],
            &["--codex", "--fork", "id-2", "--mode", "ask-edits"],
        ] {
            let first = parse_ok(given);
            let handed = first.session_args();
            let again = parse(&handed).expect("the arguments parse");
            assert_eq!(
                (again.claude, again.codex, again.local, again.resume),
                (first.claude, first.codex, first.local, first.resume),
                "{handed:?}"
            );
            assert_eq!((again.mode, &again.saved), (first.mode, &first.saved));
            assert_eq!(again.session_args(), handed);
        }
    }

    #[test]
    fn acp_is_a_subcommand_with_its_own_few_flags() {
        assert_eq!(parse_ok(&[]).acp, None);
        let cli = parse_ok(&["acp", "--mode", "plan", "--claude", "--max-turns", "5"]);
        assert!(cli.claude && cli.print.is_none() && cli.serve.is_none());
        assert_eq!(cli.mode, Some(Mode::Plan));
        assert_eq!(cli.acp.unwrap().max_turns, Some(5));
        assert_eq!(parse_ok(&["acp"]).acp.unwrap().max_turns, None);
        // Only as the first argument, and not with what belongs to the
        // other ways of running.
        assert_eq!(parse_ok(&["--claude", "acp"]).acp, None);
        assert!(parse_err(&["acp", "--continue"]).contains("--continue does not apply"));
        assert!(parse_err(&["acp", "-p", "hi"]).contains("pick one"));
        assert_eq!(parse_err(&["acp", "now"]), "acp takes no argument 'now'");
        assert!(parse_err(&["acp", "--approval-timeout", "3"]).contains("only applies with serve"));
        assert!(
            parse_err(&["acp", "--output-format", "json"]).contains("only applies with --print")
        );
    }

    #[test]
    fn serve_is_a_subcommand_with_the_session_flags() {
        assert_eq!(parse_ok(&[]).serve, None);
        let cli = parse_ok(&["serve", "--continue", "--mode", "plan", "--claude"]);
        assert!(cli.resume && cli.claude && cli.print.is_none());
        assert_eq!(cli.mode, Some(Mode::Plan));
        assert_eq!(cli.serve.unwrap().approval_timeout, None);
        assert_eq!(
            parse_ok(&["serve", "--approval-timeout=30"])
                .serve
                .unwrap()
                .approval_timeout,
            Some(Duration::from_secs(30))
        );
        // Only as the first argument: elsewhere it is a word like any other.
        assert_eq!(parse_ok(&["--continue", "serve"]).serve, None);
        assert_eq!(
            parse_err(&["--approval-timeout", "5"]),
            "--approval-timeout only applies with serve"
        );
        assert!(parse_err(&["serve", "--approval-timeout", "0"]).contains("positive number"));
        assert!(parse_err(&["serve", "-p", "hi"]).contains("pick one"));
        assert_eq!(
            parse_err(&["serve", "now"]),
            "serve takes no argument 'now'"
        );
    }

    #[test]
    fn print_joins_prompt_words() {
        let opts = parse_ok(&["-p", "hello", "there", "world"]).print.unwrap();
        assert_eq!(opts.prompt.as_deref(), Some("hello there world"));
        assert_eq!(opts.output, OutputFormat::Text);
        assert_eq!(opts.input, InputFormat::Text);
        assert_eq!(opts.max_turns, None);
    }

    #[test]
    fn listen_is_serves_and_takes_its_own_flags() {
        use crate::listen::{DEFAULT_MAX_SESSIONS, Where};
        assert!(parse_ok(&["serve"]).listen.is_none());
        let cli = parse_ok(&["serve", "--listen", "localhost:0"]);
        assert!(cli.serve.is_some());
        let opts = cli.listen.unwrap();
        assert_eq!(opts.at, Where::Tcp("127.0.0.1:0".parse().unwrap()));
        assert_eq!(opts.max_sessions, DEFAULT_MAX_SESSIONS);
        assert!(opts.allow_origins.is_empty());
        let opts = parse_ok(&[
            "serve",
            "--listen=[::1]:8123",
            "--allow-origin",
            "http://localhost:5173/",
            "--allow-origin=https://ui.example",
            "--max-sessions",
            "2",
        ])
        .listen
        .unwrap();
        assert_eq!(opts.max_sessions, 2);
        assert_eq!(
            opts.allow_origins,
            ["http://localhost:5173", "https://ui.example"]
        );
        assert!(parse_err(&["serve", "--listen", "0.0.0.0:80"]).contains("not a loopback"));
        assert!(parse_err(&["--listen", "127.0.0.1:0"]).contains("only applies with serve"));
        assert!(parse_err(&["serve", "--max-sessions", "2"]).contains("serve --listen"));
        assert!(parse_err(&["serve", "--allow-origin", "http://a"]).contains("serve --listen"));
        assert!(
            parse_err(&["serve", "--listen", "127.0.0.1:0", "--allow-origin", "*"])
                .contains("not an origin")
        );
        assert!(
            parse_err(&["serve", "--listen", "127.0.0.1:0", "--max-sessions", "0"])
                .contains("positive number")
        );
    }

    #[test]
    fn print_without_words_reads_stdin() {
        assert_eq!(parse_ok(&["--print"]).print.unwrap().prompt, None);
    }

    #[test]
    fn options_may_surround_the_prompt() {
        let cli = parse_ok(&[
            "--continue",
            "-p",
            "--output-format",
            "json",
            "fix it",
            "--max-turns=3",
        ]);
        assert!(cli.resume);
        let opts = cli.print.unwrap();
        assert_eq!(opts.output, OutputFormat::Json);
        assert_eq!(opts.max_turns, Some(3));
        assert_eq!(opts.prompt.as_deref(), Some("fix it"));
        assert_eq!(opts.goal, None);
    }

    #[test]
    fn goal_is_a_headless_option_with_a_condition() {
        let opts = parse_ok(&["-p", "--goal", " the tests pass ", "fix them"])
            .print
            .unwrap();
        assert_eq!(opts.goal.as_deref(), Some("the tests pass"));
        assert_eq!(opts.prompt.as_deref(), Some("fix them"));
        assert_eq!(
            parse_err(&["-p", "--goal="]),
            "--goal: the condition is empty"
        );
        assert_eq!(
            parse_err(&["--goal", "x"]),
            "--goal only applies with --print"
        );
    }

    #[test]
    fn double_dash_ends_options() {
        let opts = parse_ok(&["-p", "--", "--continue", "is", "-a", "flag"])
            .print
            .unwrap();
        assert_eq!(opts.prompt.as_deref(), Some("--continue is -a flag"));
        assert!(!parse_ok(&["-p", "--", "--continue"]).resume);
    }

    #[test]
    fn subcommands_take_their_own_arguments() {
        let sub = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            subcommand(&args)
        };
        assert!(matches!(sub(&[]), Ok(None)));
        assert!(matches!(sub(&["-p", "review", "this"]), Ok(None)));
        assert!(matches!(
            sub(&["review", "--uncommitted"]),
            Ok(Some(Sub::Review(_)))
        ));
        assert!(matches!(sub(&["review", "-h"]), Err(Early::Help(_))));
        // After `--` it is an instruction for the reviewer.
        assert!(matches!(
            sub(&["review", "--", "--help"]),
            Ok(Some(Sub::Review(_)))
        ));
        let Err(Early::Usage(msg)) = sub(&["review", "--frob"]) else {
            panic!("expected a usage error");
        };
        assert!(msg.starts_with("review: unknown option --frob\n\nusage: atelier review"));

        let prompt = |args: &[&str]| match sub(args) {
            Ok(Some(Sub::DebugPrompt(prompt))) => prompt,
            other => panic!("expected a debug prompt, got {other:?}"),
        };
        assert_eq!(prompt(&["debug", "prompt"]), None);
        assert_eq!(
            prompt(&["debug", "prompt", "fix", "it"]).as_deref(),
            Some("fix it")
        );
        assert_eq!(
            prompt(&["debug", "prompt", "--", "--help", "me"]).as_deref(),
            Some("--help me")
        );
        assert!(matches!(sub(&["debug", "--help"]), Err(Early::Help(_))));
        for bad in [
            &["debug"][..],
            &["debug", "tools"],
            &["debug", "prompt", "-x"],
        ] {
            assert!(matches!(sub(bad), Err(Early::Usage(_))), "{bad:?}");
        }
    }

    #[test]
    fn usage_errors() {
        assert_eq!(parse_err(&["-p", "--frob"]), "unknown option --frob");
        assert_eq!(
            parse_err(&["-p", "--max-turns"]),
            "--max-turns needs a value"
        );
        assert!(parse_err(&["-p", "--max-turns", "0"]).contains("positive number"));
        assert!(parse_err(&["-p", "--output-format", "xml"]).contains("unknown format 'xml'"));
        assert_eq!(parse_err(&["--print=yes"]), "--print takes no value");
        assert_eq!(
            parse_err(&["--output-format", "json"]),
            "--output-format only applies with --print"
        );
        assert!(parse_err(&["-p", "--input-format", "stream-json", "hi"]).contains("stdin"));
        assert!(
            parse_err(&["-p", "--output-schema", "/nonexistent/schema.json"])
                .contains("cannot read")
        );
    }
}
