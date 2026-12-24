//! Who owns a project's session: one atelier at a time.
//!
//! A project has one active session and can save multiple conversations.
//! The owner writes the active conversation to `session.json` in the
//! project's state directory ([`crate::state`]). To prevent concurrent
//! writes, the first process keeps ownership until it exits. A newcomer
//! can join as a remote, take over or leave (see [`start`]).
//!
//! # Remote control
//!
//! Joining is being a second front end of the owner's live session, over
//! the owner's socket (see [`hub`] for the owner's side, and
//! `docs/protocol.md`). The newcomer opens no session of its own — it
//! reads no configuration, joins no coordinator, runs no hook — and is
//! either the terminal interface as a client (`tui::remote`) or, for
//! `serve`, a pipe between its own client and the owner ([`relay`]).
//! A program using `--manager-requests` shares its status and pending
//! requests. It leaves the remote history empty.
//!
//! # The claim
//!
//! Who owns the session of a directory is the coordinator's to say (see
//! [`crate::coord::claims`]): a run that would own it *claims* the
//! directory, by its real path, on a connection it then keeps open, and is
//! told that the session is its own or whose it is. The coordinator answers
//! one request at a time, so of two that start together one is the owner.
//! The claim ends with the connection, however the process went, and
//! nothing is written anywhere — not in the project, not beside the
//! coordinator — so a crash leaves nothing to clean up.
//!
//! With the claim goes the [`Record`]: the owner's pid and when that
//! process started, when the session did, what kind of run it is, the
//! terminal it is on, and the socket it listens on. A newcomer told the
//! session is somebody's is handed that record. Before every signal it
//! checks that the pid is still the process the record describes (its start
//! time).
//!
//! Without a coordinator there is nobody to say, and every run starts as
//! if it were alone: when it is switched off (`ATELIER_NO_COORDINATOR`)
//! nothing is asked at all, and when none can be reached or started the
//! run says so, starts, and claims the session once one answers (see
//! `keep`, which also holds the claim across coordinators).
//!
//! # The socket
//!
//! The owner listens on a Unix socket of its own, `session-<pid>.sock` in
//! the directory the coordinator's is in (see [`crate::coord::runtime_dir`]),
//! protected as `serve --listen`'s: a directory only the user can enter,
//! mode 0600, no TCP. Whoever can open it is the same user on the same
//! machine, and that is the only gate. It answers [`hub`]'s methods: what
//! the session is doing, and the request to yield it.
//!
//! # Taking over
//!
//! See [`takeover`]: the newcomer takes the place behind the owner in the
//! coordinator's table, and the owner is asked to stop, save and exit; if
//! it has not a few seconds later it is signalled (TERM, then KILL), and
//! what it had started is stopped with it. The claim passes from the one to
//! the other with nobody in between.
//!
//! # A session in the background
//!
//! At a terminal the session is not the terminal's process's: plain
//! `atelier` starts it in a process of its own ([`Kind::Managed`], see
//! `manager::host`) and attaches as a remote, so that it outlives the
//! terminal and every terminal is one of its front ends. [`front`] is what
//! such a terminal asks first: whether there is a session to join, one to
//! start, or one of another kind to ask about. The process that hosts the
//! session claims it as any owner does ([`start`]).
//!
//! Unix only (`cfg(unixlike)`), like the sockets and the coordinator it is
//! made of: elsewhere [`start`] always says go, and nothing is recorded.

#[cfg(unixlike)]
mod hub;
#[cfg(unixlike)]
pub(crate) mod proc;
#[cfg(unixlike)]
mod prompt;
#[cfg(unixlike)]
pub(crate) mod remote;
#[cfg(unixlike)]
mod takeover;

use std::path::Path;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Exit status: a session is live in this directory and nothing said what
/// to do about it (a start that cannot ask, without `--attach`,
/// `--take-over` or `--cancel`). Nothing was touched.
pub const EXIT_IN_USE: u8 = 7;
/// Exit status: a session is live in this directory and the answer was to
/// leave it (the prompt's "cancel", or `--cancel`). Nothing was touched.
pub const EXIT_CANCELLED: u8 = 8;

/// How long an owner asked to yield has to stop by itself before it ends
/// regardless (and, a little later, before the newcomer signals it).
pub const YIELD_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Who ended a session that ended by itself, nobody having used it for as
/// long as `[session] idle_exit` allows: where a front end's name is
/// otherwise (`session/closed`'s `by`).
pub(crate) const IDLE: &str = "idle";

/// The file, in a project's state directory, that says its session in the
/// background ended by itself: when (seconds since the epoch), and after
/// how long unattended (seconds).
const IDLE_EXIT_FILE: &str = "idle-exit";

/// Note that the session of `root` ended by itself after `after` with
/// nobody on it, for the next one that starts there ([`idle_exit_taken`]).
#[cfg_attr(not(tui), allow(dead_code))]
pub(crate) fn idle_exit_noted(root: &std::path::Path, after: std::time::Duration) {
    let Some(dir) = crate::state::dir(root) else {
        return;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(
        dir.join(IDLE_EXIT_FILE),
        format!("{now} {}\n", after.as_secs()),
    );
}

/// What [`idle_exit_noted`] left for the session of `root`, taken away:
/// how long ago the session before this one ended by itself, and after how
/// long unattended. Taken by every session that starts in the directory,
/// so that it is said once, and of the session just before.
pub(crate) fn idle_exit_taken(
    root: &std::path::Path,
) -> Option<(std::time::Duration, std::time::Duration)> {
    let path = crate::state::dir(root)?.join(IDLE_EXIT_FILE);
    let text = std::fs::read_to_string(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    let mut numbers = text.split_whitespace().map(str::parse::<u64>);
    let (at, after) = (numbers.next()?.ok()?, numbers.next()?.ok()?);
    let ago = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH + std::time::Duration::from_secs(at))
        .unwrap_or_default();
    Some((ago, std::time::Duration::from_secs(after)))
}

/// A length of time to the precision a glance needs, in its two largest
/// units: `45s`, `12m`, `7h 30m`, `2d 3h`.
pub(crate) fn span(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    let (unit, name, below, lower) = match secs {
        0..60 => return format!("{secs}s"),
        60..3600 => (60, "m", 1, "s"),
        3600..86400 => (3600, "h", 60, "m"),
        _ => (86400, "d", 3600, "h"),
    };
    let (whole, rest) = (secs / unit, (secs % unit) / below);
    // (Seconds are noise beside minutes, once there are a few.)
    if rest == 0 || (unit == 60 && whole >= 5) {
        format!("{whole}{name}")
    } else {
        format!("{whole}{name} {rest}{lower}")
    }
}

/// The kind of run that owns a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// The terminal interface.
    Terminal,
    /// A session in a background process of its own, with no terminal:
    /// the ones that attach to it are its front ends. What plain `atelier`
    /// starts at a terminal, and Atelier Manager for a directory. (`managed`
    /// on the wire, from when only Manager started them.)
    Managed,
    /// The line REPL: input that is not a terminal, or a build without the
    /// interface.
    Repl,
    /// A `--print` run that claims the project.
    Print,
    /// `atelier serve`: a program drives it.
    Serve,
    /// `atelier acp`: an editor drives it.
    Acp,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Terminal => "terminal",
            Kind::Managed => "managed",
            Kind::Repl => "repl",
            Kind::Print => "print",
            Kind::Serve => "serve",
            Kind::Acp => "acp",
        }
    }

    /// Whether another program is driving the session, whose own session a
    /// take-over breaks.
    pub fn driven(self) -> bool {
        matches!(self, Kind::Serve | Kind::Acp)
    }
}

/// What the coordinator holds of a session's owner: the owner, as it
/// described itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub pid: u32,
    /// What tells that process from a later one with the same pid: when it
    /// started, as the system counts it.
    pub started: String,
    /// When the session started, in seconds since the Unix epoch.
    pub since: u64,
    pub kind: Kind,
    /// The terminal it is on, when its input is one.
    #[serde(default)]
    pub tty: Option<String>,
    /// The socket it answers on, when it could open one.
    #[serde(default)]
    pub socket: Option<String>,
    /// The atelier it is.
    #[serde(default)]
    pub version: String,
}

#[cfg(unixlike)]
impl Record {
    /// A dashboard entry may have outlived its process. Older owners
    /// report only the wall-clock start time.
    pub(crate) fn matches(&self, status: &Value) -> bool {
        status["pid"] == self.pid
            && status["since"] == self.since
            && status.get("started").is_none_or(|s| s == &self.started)
    }
}

/// A session found live in the project: its owner's record, and what the
/// owner said it is doing when asked (`None` when it did not answer).
#[derive(Debug, Clone)]
pub struct Live {
    pub record: Record,
    pub status: Option<Value>,
}

#[cfg(unixlike)]
impl Live {
    fn requests_only(&self) -> bool {
        self.status
            .as_ref()
            .is_some_and(|s| s["request_only"] == true)
    }
}

/// What to do about a live session, as chosen on the command line or at
/// the prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// Be a second front end of the owner's session (remote control).
    Attach,
    /// Stop the owner and what it runs, and continue its session here.
    TakeOver,
    /// Leave it alone and exit.
    Cancel,
}

impl Choice {
    /// The flag that picks it.
    pub fn flag(self) -> &'static str {
        match self {
            Choice::Attach => "--attach",
            Choice::TakeOver => "--take-over",
            Choice::Cancel => "--cancel",
        }
    }
}

/// How a prompt put to the user ended (see `prompt`).
pub enum Picked {
    /// The option at this index.
    Option(usize),
    /// Ctrl-C, Ctrl-D, the end of input: no answer.
    Dismissed,
    /// What was asked about is no longer there.
    Gone,
}

/// What a terminal does about the session of its directory, when sessions
/// run in the background (see [`front`]).
pub enum Front {
    /// Start the session's host: nobody owns the session, or — with
    /// `take_over` — its owner is to be stopped first.
    Host { take_over: bool },
    /// Be a remote of this live session.
    Attach(Live),
    /// Leave, with this exit status. What there was to say has been said.
    Exit(u8),
    /// No background session can be had here (there is no coordinator to
    /// claim one with): the session runs in this process, as [`start`] has
    /// it.
    Foreground,
}

/// Why a background session cannot be had here, from the process that
/// would have hosted it: whoever started it runs the session itself.
#[derive(Debug)]
pub struct Unavailable(pub String);

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no background session can be started here: {}", self.0)
    }
}

impl std::error::Error for Unavailable {}

/// How a start that would own the session may go on.
pub enum Start {
    /// This process owns the session. `took_over` when it was taken from
    /// another: the saved conversation is then resumed, as `--continue`
    /// does.
    Go { took_over: bool },
    /// Be a remote of this live session: no session is opened here.
    Attach(Live),
    /// Leave, with this exit status. What there was to say has been said.
    Exit(u8),
    /// Another atelier owns the session, nothing chose what to do about it
    /// and nobody is here to ask: for the caller to refuse the start (see
    /// [`in_use_message`], [`EXIT_IN_USE`]), or to ask whoever drives it.
    InUse(Live),
}

/// The line an owner leaves behind when its session is taken — or, when
/// it was asked to end instead (`/stop` at one of its front ends), when it
/// has.
pub fn taken_over_line(by: &str) -> String {
    if restarting() {
        let by = by.replace("remote-", "remote ");
        return format!("this session is restarting (/restart at {by}).");
    }
    if stopped() && by == IDLE {
        return "this session ended by itself: nobody was attached to it and nothing ran in it \
                for as long as `[session] idle_exit` allows."
            .to_string();
    }
    if stopped() {
        // Remotes are named `remote-2` on the wire.
        let by = by.replace("remote-", "remote ");
        return format!("this session was stopped (/stop at {by}); it has ended.");
    }
    format!("another atelier ({by}) took this session over; this one has stopped.")
}

#[cfg(unixlike)]
pub use imp::*;

#[cfg(unixlike)]
mod imp {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::{Duration, Instant, SystemTime};

    use crate::coord::claims::{self, Answer, How};

    /// The one-line description of a live session: who, since when, doing what.
    pub fn describe(live: &Live) -> Vec<String> {
        prompt::describe(live)
    }

    /// What a start that cannot ask says when it finds a session live.
    pub fn in_use_message(live: &Live) -> String {
        let mut lines = vec!["a session is already running in this directory:".to_string()];
        lines.extend(describe(live).into_iter().map(|l| format!("  {l}")));
        let attach = if live.requests_only() {
            "answer questions and approvals only"
        } else {
            "join it from here, as a remote control"
        };
        lines.push(format!(
            "say what to do about it: --attach ({attach}), \
             --take-over (stop it and what it runs, and continue its session here) or --cancel \
             (leave it and exit)."
        ));
        lines.push(format!("nothing was changed (exit status {EXIT_IN_USE})."));
        lines.join("\n")
    }

    /// Whether the owner of `live` accepts any attachments, including
    /// those limited to answering requests.
    pub fn takes_remotes(live: &Live) -> bool {
        live.status.as_ref().is_some_and(|s| s["remote"] == true)
    }

    /// The session live in `root`, as a running coordinator has it: who
    /// owns it and what the owner says it is doing. Asked without claiming
    /// anything, and without starting a coordinator to ask: `None` when
    /// nobody owns the session, or nobody can say.
    pub fn find(root: &Path) -> Result<Option<Live>> {
        // An owner that has just died is still the owner until the
        // coordinator has seen its connection close: asked again.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let Some(owner) = claims::owner_of(root) else {
                return Ok(None);
            };
            let record: Record = serde_json::from_value(owner).map_err(|e| {
                anyhow::anyhow!(
                    "a session is already running in this directory, and what the \
                     coordinator says of its owner cannot be read ({e}). Nothing was changed"
                )
            })?;
            if genuine(&record) || Instant::now() >= deadline {
                let status = hub::ask(&record, "owner/status", Value::Null).ok();
                return Ok(Some(Live { record, status }));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// How long a background session that is starting, or stopping, is
    /// waited for before its terminal is asked what to do about it.
    const SETTLE: Duration = Duration::from_secs(30);

    /// What became of a background session that was not taking remotes.
    enum Settled {
        /// It takes them now.
        Ready(Live),
        /// It has ended.
        Gone,
        /// It is still there and still does not, or the session is now
        /// another kind of run's: to ask about.
        Stuck(Live),
    }

    /// Wait for the background session `live` to take remotes: one that is
    /// starting does in a moment, one that is stopping is gone in a moment.
    fn settled(root: &Path, mut live: Live) -> Result<Settled> {
        let since = Instant::now();
        let mut said = false;
        loop {
            if live.record.kind != Kind::Managed {
                return Ok(Settled::Stuck(live));
            }
            if takes_remotes(&live) {
                return Ok(Settled::Ready(live));
            }
            if since.elapsed() >= SETTLE {
                return Ok(Settled::Stuck(live));
            }
            if !said && since.elapsed() >= Duration::from_secs(1) {
                said = true;
                eprintln!(
                    "atelier: waiting for the session in this directory (pid {}), which is \
                     starting or stopping…",
                    live.record.pid
                );
            }
            std::thread::sleep(Duration::from_millis(50));
            match find(root)? {
                Some(now) => live = now,
                None => return Ok(Settled::Gone),
            }
        }
    }

    /// What a terminal that would show the session of `root` is to do: the
    /// session runs in a background process, and the terminal is a front
    /// end of it. With nobody owning it, a host is to be started; a
    /// background session that is live is joined, without a question; and
    /// about a session some other kind of run owns the terminal is asked,
    /// as [`start`] asks — unless `choice` answered beforehand. `selected`:
    /// the terminal asked for a particular saved conversation, which a
    /// session that is live does not have open: it is asked then too.
    ///
    /// Nothing is claimed here. The host claims the session when it starts,
    /// and if another got there first says so: the terminal looks again.
    pub fn front(root: &Path, choice: Option<Choice>, selected: bool) -> Result<Front> {
        if crate::coord::disabled() || crate::coord::runtime_dir().is_none() {
            return Ok(Front::Foreground);
        }
        loop {
            let Some(live) = find(root)? else {
                return Ok(Front::Host { take_over: false });
            };
            // A background session is what this terminal would have
            // started: it is its front end like any other.
            let joins = matches!(choice, None | Some(Choice::Attach)) && !selected;
            let live = if live.record.kind == Kind::Managed && joins {
                match settled(root, live)? {
                    Settled::Ready(live) => return Ok(Front::Attach(live)),
                    Settled::Gone => continue,
                    Settled::Stuck(live) => live,
                }
            } else {
                live
            };
            let choice = match choice {
                Some(choice) => choice,
                None => {
                    let note = (selected && takes_remotes(&live)).then_some(
                        "(--resume and --fork open a conversation in a new session: joining \
                         this one leaves it on its own; /resume and /fork switch it from inside)",
                    );
                    let same = |owner: Value| {
                        owner["pid"] == live.record.pid && owner["started"] == live.record.started
                    };
                    let mut gone = || !claims::owner_of(root).is_some_and(same);
                    match prompt::ask(&live, note, &mut gone)? {
                        prompt::Asked::Choice(choice) => choice,
                        prompt::Asked::Gone => {
                            eprintln!(
                                "the other atelier (pid {}) has ended: starting normally.",
                                live.record.pid
                            );
                            continue;
                        }
                    }
                }
            };
            return Ok(match choice {
                Choice::Attach if takes_remotes(&live) => {
                    // It may have ended since it was described.
                    let still = |now: Live| {
                        now.record.pid == live.record.pid
                            && now.record.started == live.record.started
                    };
                    if !find(root)?.is_some_and(still) {
                        eprintln!(
                            "the other atelier (pid {}) has ended: starting normally.",
                            live.record.pid
                        );
                        continue;
                    }
                    Front::Attach(live)
                }
                Choice::Attach => {
                    eprintln!("atelier: {}", no_remote(&live, NO_REMOTE));
                    Front::Exit(EXIT_IN_USE)
                }
                Choice::Cancel => Front::Exit(EXIT_CANCELLED),
                Choice::TakeOver => Front::Host { take_over: true },
            });
        }
    }

    /// Why an owner cannot be attached to, for [`no_remote`].
    const NO_REMOTE: &str = "it takes no remote. Attach to a terminal, REPL or background session";

    /// What `--attach` says about a session it cannot join, and `why`.
    fn no_remote(live: &Live, why: &str) -> String {
        format!(
            "a session is already running in this directory:\n  {}\n{why}. \
             Nothing was changed (--take-over takes it, --cancel leaves it).",
            describe(live).join("\n  ")
        )
    }

    /// Whether the process `pid` is running.
    #[cfg_attr(not(tui), allow(dead_code))]
    pub(crate) fn alive(pid: u32) -> bool {
        proc::start_token(pid).is_some()
    }

    /// Whether this process's session was asked to end (`/stop`), rather
    /// than taken over: [`yielding`] says by whom either way.
    pub(crate) fn stopped() -> bool {
        owner().is_some_and(|hub| hub.stopped())
    }

    /// Whether this process's session is on its way out to be started
    /// again (`/restart`): it was asked to end, and [`restarted`] starts
    /// the next one.
    pub(crate) fn restarting() -> bool {
        owner().is_some_and(|hub| hub.restarting())
    }

    /// Have `hook` start this process's session again when it is asked to
    /// restart: for the process that hosts a session in the background.
    /// Without one, a session cannot be restarted from a front end.
    #[cfg_attr(not(tui), allow(dead_code))]
    pub(crate) fn on_restart(hook: impl Fn() + Send + Sync + 'static) {
        if let Some(hub) = owner() {
            hub.on_restart(Box::new(hook));
        }
    }

    /// The session has let go: start it again if that is why it did
    /// ([`on_restart`]).
    #[cfg_attr(not(tui), allow(dead_code))]
    pub(crate) fn restarted() {
        if let Some(hub) = owner() {
            hub.restarted();
        }
    }

    /// Where a session that is started again goes on from: the
    /// conversation this one holds, if it has one, and the mode it is in,
    /// as it last said them.
    #[cfg_attr(not(tui), allow(dead_code))]
    pub(crate) fn resume_point() -> (Option<String>, Option<String>) {
        owner().map_or((None, None), |hub| hub.resume_point())
    }

    /// A lightweight probe without attaching or receiving history.
    pub(crate) fn inspect(record: &Record) -> Option<Value> {
        let path = socket_of(record)?;
        if path.file_name()?.to_str()? != format!("session-{}.sock", record.pid) {
            return None;
        }
        let status = hub::ask(record, "owner/status", Value::Null).ok()?;
        record.matches(&status).then_some(status)
    }

    #[cfg(tui)]
    pub(crate) fn close_managed(record: &Record) -> Result<()> {
        // The owner also checks the complete record and refuses a busy session.
        anyhow::ensure!(
            record.kind == Kind::Managed,
            "only background sessions can be closed"
        );
        hub::ask(record, "managed/close", serde_json::to_value(record)?)?;
        Ok(())
    }

    /// A connection to the socket of the owner `record` describes.
    pub fn connect(record: &Record) -> Result<std::os::unix::net::UnixStream> {
        hub::connect(record)
    }

    /// `atelier serve` as a remote: carry the lines between this process's
    /// client (stdin, stdout) and the owner's socket, until either end
    /// closes. The client speaks to the owner from its `initialize` on (see
    /// "A session shared with its terminal" in `docs/protocol.md`).
    pub fn relay(live: &Live) -> Result<u8> {
        use std::io::{BufRead, BufReader, Write};
        let stream = connect(&live.record)?;
        let mut to_owner = stream.try_clone()?;
        let closing = stream.try_clone()?;
        std::thread::spawn(move || {
            let mut line = Vec::new();
            loop {
                line.clear();
                match std::io::stdin().lock().read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                if to_owner.write_all(&line).is_err() {
                    break;
                }
            }
            // The client is gone: so is this remote, and nothing else.
            let _ = closing.shutdown(std::net::Shutdown::Both);
        });
        for line in BufReader::new(stream).lines() {
            let Ok(line) = line else { break };
            let mut out = std::io::stdout().lock();
            if writeln!(out, "{line}").and_then(|()| out.flush()).is_err() {
                break;
            }
        }
        Ok(0)
    }

    /// This process's ownership, once it has one.
    static OWNER: OnceLock<Arc<hub::Hub>> = OnceLock::new();

    pub(super) fn owner() -> Option<&'static Arc<hub::Hub>> {
        OWNER.get()
    }

    /// What the owner has to tell its user, when its interface next looks.
    static NOTICES: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn notice(line: String) {
        NOTICES.lock().unwrap_or_else(|p| p.into_inner()).push(line);
    }

    /// Something about the ownership of this session that its user should
    /// read (see [`keep`]), once: for the interfaces to show where they
    /// wait.
    pub fn take_notice() -> Option<String> {
        let mut notices = NOTICES.lock().unwrap_or_else(|p| p.into_inner());
        (!notices.is_empty()).then(|| notices.remove(0))
    }

    /// The record's process is the one that wrote it, and is still there.
    /// (An owner on a system that could not tell it when it started wrote
    /// no start time: there the process being there has to do, next to the
    /// claim it is seen to hold.)
    pub(super) fn genuine(record: &Record) -> bool {
        match (proc::start_token(record.pid), record.started.as_str()) {
            (Some(now), then) if !then.is_empty() => now == then,
            (_, "") => proc::exists(record.pid),
            _ => false,
        }
    }

    /// The socket a record names, if it is where an owner's socket goes:
    /// the only file a record is allowed to have removed.
    fn socket_of(record: &Record) -> Option<PathBuf> {
        let path = PathBuf::from(record.socket.as_deref()?);
        let name = path.file_name()?.to_str()?;
        let ours = name.starts_with("session-") && name.ends_with(".sock");
        (ours && path.parent() == crate::coord::runtime_dir().as_deref()).then_some(path)
    }

    pub(super) fn remove_socket(record: &Record) {
        use std::os::unix::fs::FileTypeExt;
        if let Some(path) = socket_of(record)
            && std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_socket())
        {
            let _ = std::fs::remove_file(path);
        }
    }

    /// What claiming the session found.
    pub(super) enum Claimed {
        /// The claim is this process's: it owns the session.
        Owner,
        /// Another process owns it.
        Live(Live),
        /// There is no telling, and why: no coordinator answers.
        Unknown(String),
    }

    /// Whose turn it is when a take-over waits (see [`Seat::next`]).
    pub(super) enum Turn {
        /// The session is this process's.
        Mine,
        /// It is still the owner's, and this process's next.
        Waiting,
        /// It is another atelier's now, or about to be: not what this was
        /// about. In a sentence.
        Changed(String),
    }

    /// A start that would own the session, until it does or gives up: its
    /// connection to the coordinator, what it says of itself, and the
    /// socket it will answer on.
    pub(super) struct Seat {
        link: claims::Link,
        record: Record,
        socket: Bound,
        /// The coordinator said the session is this process's.
        mine: bool,
    }

    /// A socket bound and not answered on yet: taken away again if it
    /// never is (the run was not the owner after all).
    struct Bound(Option<(UnixListener, PathBuf)>);

    impl Drop for Bound {
        fn drop(&mut self) {
            if let Some((_, path)) = self.0.take() {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    impl Seat {
        fn new(link: claims::Link, kind: Kind) -> Seat {
            let pid = std::process::id();
            let socket = hub::bind(pid);
            let record = Record {
                pid,
                started: proc::start_token(pid).unwrap_or_default(),
                since: SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs()),
                kind,
                tty: proc::terminal(),
                socket: socket.as_ref().map(|(_, path)| path.display().to_string()),
                version: env!("CARGO_PKG_VERSION").to_string(),
            };
            Seat {
                link,
                record,
                socket: Bound(socket),
                mine: false,
            }
        }

        fn value(&self) -> Value {
            serde_json::to_value(&self.record).unwrap_or_default()
        }

        /// Claim the session.
        fn claim(&mut self) -> Result<Claimed> {
            // An owner that has just died is still the owner until the
            // coordinator has seen its connection close: asked again.
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let owner = match self.link.claim(&self.value(), How::Fresh) {
                    Ok(Answer::Mine) => {
                        self.mine = true;
                        return Ok(Claimed::Owner);
                    }
                    Ok(Answer::Held { owner, .. }) => owner,
                    Err(e) => return Ok(Claimed::Unknown(format!("{e:#}"))),
                };
                let record: Record = serde_json::from_value(owner).map_err(|e| {
                    anyhow::anyhow!(
                        "a session is already running in this directory, and what the \
                         coordinator says of its owner cannot be read ({e}). Nothing was changed"
                    )
                })?;
                // A process that cannot be seen from here (another pid
                // namespace) is the owner all the same: it holds the claim.
                if genuine(&record) || Instant::now() >= deadline {
                    let status = hub::ask(&record, "owner/status", Value::Null).ok();
                    return Ok(Claimed::Live(Live { record, status }));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        /// Claim the session if it is free now; `false` while it is not.
        fn try_claim(&mut self) -> bool {
            if !self.mine {
                self.mine = matches!(self.link.claim(&self.value(), How::Fresh), Ok(Answer::Mine));
            }
            self.mine
        }

        /// Take the place behind `owner`: the session is this process's
        /// when that one's claim ends, and nobody else's in between.
        pub(super) fn queue(&mut self, owner: &Record) -> Result<Turn> {
            Ok(match self.link.claim(&self.value(), How::Wait)? {
                Answer::Mine => {
                    self.mine = true;
                    Turn::Mine
                }
                Answer::Held {
                    owner: now,
                    waiting,
                    ..
                } if waiting && now["pid"] == owner.pid && now["started"] == owner.started => {
                    Turn::Waiting
                }
                // Another owner than the one this started from, or another
                // atelier already waiting behind it.
                Answer::Held {
                    owner: now, heir, ..
                } => {
                    self.link.let_go();
                    Turn::Changed(match heir["pid"].as_u64() {
                        Some(pid) if now["pid"] == owner.pid => {
                            format!(
                                "another atelier (pid {pid}) is already taking the session over"
                            )
                        }
                        _ => format!(
                            "the session was taken by another atelier (pid {}) meanwhile",
                            now["pid"]
                        ),
                    })
                }
            })
        }

        /// Where a take-over of `owner` stands, waiting up to `within` for
        /// the coordinator's word. A coordinator that was replaced
        /// meanwhile is asked anew.
        pub(super) fn next(&mut self, owner: &Record, within: Duration) -> Result<Turn> {
            if self.mine {
                return Ok(Turn::Mine);
            }
            match self.link.granted(within) {
                Ok(true) => {
                    self.mine = true;
                    Ok(Turn::Mine)
                }
                Ok(false) => Ok(Turn::Waiting),
                Err(_) => self.queue(owner),
            }
        }

        /// Give up the claim, or the place in line.
        pub(super) fn let_go(&mut self) {
            self.mine = false;
            self.link.let_go();
        }

        /// Become the owner: open the socket to whoever asks, and keep the
        /// claim for as long as the process lives.
        fn own(self) {
            let value = self.value();
            let Seat {
                link,
                record,
                mut socket,
                mine,
            } = self;
            let hub = hub::Hub::start(record, socket.0.take());
            let _ = OWNER.set(hub);
            std::thread::spawn(move || keep(link, &value, mine));
        }
    }

    /// How often an owner that found the session claimed by another asks
    /// again.
    const CONTEST: Duration = Duration::from_secs(2);
    /// The pause before looking for a coordinator again: the first, and
    /// the cap it doubles up to.
    const RETRY_MIN: Duration = Duration::from_millis(100);
    const RETRY_MAX: Duration = Duration::from_secs(5);

    /// The owner's side of the claim, for the life of the process: when the
    /// connection that holds it ends — the coordinator was replaced, or
    /// killed — find the next coordinator (starting it, as instances do)
    /// and claim again.
    ///
    /// Two owners of one directory can meet there: they started while no
    /// coordinator could be reached, or one arrived in the moment the
    /// other was between two coordinators. The first to claim has it. The
    /// other is not stopped — nothing is, without somebody asking — but
    /// says so to its user, and keeps asking, so that it is the owner once
    /// the first one ends.
    fn keep(mut link: claims::Link, record: &Value, mut claimed: bool) {
        let mut rival = None;
        let mut delay = RETRY_MIN;
        loop {
            if claimed {
                link.watch();
            }
            match link.claim(record, How::Again) {
                Ok(Answer::Mine) => {
                    claimed = true;
                    delay = RETRY_MIN;
                    if rival.take().is_some() {
                        notice(
                            "the other atelier in this directory has ended: this session is \
                             the only one here again."
                                .to_string(),
                        );
                    }
                }
                Ok(Answer::Held { owner, .. }) => {
                    claimed = false;
                    let pid = owner["pid"].as_u64();
                    if rival != Some(pid) {
                        rival = Some(pid);
                        notice(format!(
                            "another atelier (pid {}) has a session open in this directory \
                             too: the two could not see each other when they started. Both \
                             go on, and both write the saved session — quit one of them.",
                            pid.map_or_else(|| "?".to_string(), |p| p.to_string())
                        ));
                    }
                    std::thread::sleep(CONTEST);
                }
                Err(_) => {
                    claimed = false;
                    wait_to_retry(delay, crate::coord::runtime_dir().as_deref());
                    delay = (delay * 2).min(RETRY_MAX);
                }
            }
        }
    }

    /// How often an owner with nowhere to find a coordinator looks whether
    /// there is somewhere again.
    const PLACE_POLL: Duration = Duration::from_millis(200);

    /// Wait `delay` before looking for a coordinator again — or less, when
    /// the directory the coordinator's own (`dir`) goes in was not there
    /// and now is. A login manager may remove a user's runtime directory
    /// when their last login ends and make it again at their next: a
    /// session that went on in between is to be found there again before
    /// its user starts anything, not some seconds after. (Its socket comes
    /// back the same way: see `Hub::keep_socket`.)
    fn wait_to_retry(delay: Duration, dir: Option<&Path>) {
        let place = dir.and_then(Path::parent);
        let there = || place.is_none_or(Path::is_dir);
        if there() {
            return std::thread::sleep(delay);
        }
        let until = Instant::now() + delay;
        while Instant::now() < until && !there() {
            std::thread::sleep(PLACE_POLL.min(delay));
        }
    }

    /// Whether another atelier owns the session in `root` right now. For a
    /// run that does not own it and must not write it.
    pub fn live_elsewhere(root: &Path) -> bool {
        owner().is_none() && claims::owner_of(root).is_some()
    }

    /// Start a run of `kind` that owns the session in `root`: take the
    /// ownership, or — when another atelier has it — do what `choice` says,
    /// or ask where somebody can be asked (`interactive`), or refuse.
    pub fn start(
        root: &Path,
        kind: Kind,
        choice: Option<Choice>,
        interactive: bool,
    ) -> Result<Start> {
        // Already this process's: an editor's `session/new` again after
        // one that failed past the claim. A process owns one directory's
        // session, and keeps it for as long as it lives: another directory
        // is another process's (`acp` starts one for it).
        if owner().is_some() {
            let asked = claims::project_key(root);
            if let Some(owned) = CLAIMED.get().filter(|owned| **owned != asked) {
                anyhow::bail!(
                    "this atelier owns the session of {owned}, and a process owns one \
                     directory's session: {asked} is another's"
                );
            }
            return Ok(Start::Go { took_over: false });
        }
        let start = start_owning(root, kind, choice, interactive)?;
        if owner().is_some() {
            let _ = CLAIMED.set(claims::project_key(root));
        }
        // What a session in the background left for the next one there is
        // said by the next one in the background (`manager::host`), and
        // is nothing to say after any other.
        if matches!(start, Start::Go { .. }) && kind != Kind::Managed {
            let _ = idle_exit_taken(root);
        }
        Ok(start)
    }

    /// The directory whose session this process owns, by its real path
    /// (see [`start`]); set once, for the life of the process.
    static CLAIMED: OnceLock<String> = OnceLock::new();

    /// The directory whose session this process owns, if it owns one.
    pub fn claimed_dir() -> Option<String> {
        CLAIMED.get().cloned()
    }

    fn start_owning(
        root: &Path,
        kind: Kind,
        choice: Option<Choice>,
        interactive: bool,
    ) -> Result<Start> {
        // Without a coordinator nobody says whose the session is: the run
        // starts as if it were alone.
        // A background session is nothing without one: its front ends
        // find it there, and reach it on the socket it claims with.
        let unavailable = |why: String| anyhow::Error::new(Unavailable(why));
        let Some(link) = claims::Link::open(root) else {
            if kind == Kind::Managed {
                return Err(unavailable(
                    "there is no coordinator to claim the session with".into(),
                ));
            }
            return Ok(Start::Go { took_over: false });
        };
        let mut seat = Seat::new(link, kind);
        if kind == Kind::Managed && seat.record.socket.is_none() {
            return Err(unavailable(
                "the session's control socket could not be created".into(),
            ));
        }
        let mut took_over = false;
        loop {
            let live = match seat.claim()? {
                Claimed::Owner => {
                    seat.own();
                    return Ok(Start::Go { took_over });
                }
                Claimed::Unknown(why) => {
                    if kind == Kind::Managed {
                        return Err(unavailable(format!(
                            "the coordinator cannot be reached ({why})"
                        )));
                    }
                    eprintln!(
                        "atelier: the coordinator cannot be reached ({why}): whether another \
                         atelier is running in this directory is not known. Starting."
                    );
                    seat.own();
                    return Ok(Start::Go { took_over });
                }
                Claimed::Live(live) => live,
            };
            let choice = match choice {
                Some(choice) => choice,
                None if interactive => {
                    // While the question is up, the owner may end: then
                    // there is nothing to ask about.
                    let mut gone = || seat.try_claim();
                    match prompt::ask(&live, None, &mut gone)? {
                        prompt::Asked::Choice(choice) => choice,
                        prompt::Asked::Gone => {
                            eprintln!(
                                "the other atelier (pid {}) has ended: starting normally.",
                                live.record.pid
                            );
                            seat.own();
                            return Ok(Start::Go { took_over: false });
                        }
                    }
                }
                None => return Ok(Start::InUse(live)),
            };
            match choice {
                Choice::Attach => {
                    // Only what can be a front end, of an owner that
                    // takes them.
                    let unable = if !matches!(kind, Kind::Terminal | Kind::Serve) {
                        Some("--attach needs a terminal (or serve, for a program) to attach from")
                    } else if !takes_remotes(&live) {
                        Some(NO_REMOTE)
                    } else {
                        None
                    };
                    let Some(why) = unable else {
                        // It may have ended since it was described.
                        if seat.try_claim() {
                            eprintln!(
                                "the other atelier (pid {}) has ended: starting normally.",
                                live.record.pid
                            );
                            seat.own();
                            return Ok(Start::Go { took_over: false });
                        }
                        return Ok(Start::Attach(live));
                    };
                    eprintln!("atelier: {}", no_remote(&live, why));
                    return Ok(Start::Exit(EXIT_IN_USE));
                }
                Choice::Cancel => {
                    if !interactive {
                        eprintln!(
                            "atelier: a session is already running in this directory (pid {}); \
                             left alone.",
                            live.record.pid
                        );
                    }
                    return Ok(Start::Exit(EXIT_CANCELLED));
                }
                Choice::TakeOver => match takeover::run(&live, &mut seat)? {
                    takeover::Outcome::Done { notes } => {
                        for note in notes {
                            eprintln!("{note}");
                        }
                        seat.own();
                        return Ok(Start::Go { took_over: true });
                    }
                    takeover::Outcome::Changed(how) => {
                        if !interactive {
                            // A flag was about the session that was there.
                            eprintln!("atelier: {how}; nothing more was done.");
                            return Ok(Start::Exit(EXIT_IN_USE));
                        }
                        // Asked again, about the session as it is now.
                        eprintln!("atelier: {how}.");
                        took_over = true;
                    }
                },
            }
        }
    }

    /// On the way out: take the socket away. The claim goes with the
    /// process. A session that was asked to end (`/stop`) also stops what
    /// it started and a quit would have left running — an agent's process
    /// deep in a command, say: nobody takes its place to do that, and it
    /// has no terminal whose closing would.
    pub fn release() {
        if let Some(hub) = owner() {
            hub.close();
            if hub.stopped() {
                takeover::stop_own();
            }
        }
    }

    /// Who took the session over, once somebody has: the owner is to stop,
    /// save and exit.
    pub fn yielding() -> Option<String> {
        owner().and_then(|hub| hub.yielding())
    }

    /// Have `hook` called when the session is asked for (on the socket's
    /// thread): for an interface that has to be woken to notice.
    pub fn on_yield(hook: impl Fn() + Send + Sync + 'static) {
        if let Some(hub) = owner() {
            hub.on_yield(Box::new(hook));
        }
    }

    /// Have `hook` called if the process has to end without the interface
    /// having let go ([`YIELD_GRACE`] after a yield): to give a terminal
    /// back as it was found.
    pub fn on_forced_exit(hook: impl Fn() + Send + Sync + 'static) {
        if let Some(hub) = owner() {
            hub.on_forced_exit(Box::new(hook));
        }
    }

    /// A turn started (`true`) or ended, for what the owner says it is
    /// doing.
    pub fn turn(running: bool) {
        if let Some(hub) = owner() {
            hub.set_turn(running);
        }
    }

    /// How to count the session's background agents, for the same.
    pub fn watch_agents(count: impl Fn() -> usize + Send + Sync + 'static) {
        if let Some(hub) = owner() {
            hub.watch_agents(Box::new(count));
        }
    }

    /// The program driving the session (`serve`'s client), for the same.
    pub fn note_client(name: &str) {
        if let Some(hub) = owner() {
            hub.note_client(name);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// A directory removed when the test ends, passed or not.
        struct Gone(PathBuf);

        impl Drop for Gone {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        #[test]
        fn an_owner_looks_for_a_coordinator_as_soon_as_there_is_somewhere_to_find_one() {
            let home = Gone(
                crate::testdir::root().join(format!("atelier-own-place-{}", std::process::id())),
            );
            let _ = std::fs::remove_dir_all(&home.0);
            let dir = home.0.join("atelier");
            let brief = Duration::from_millis(300);

            // Nowhere, for the whole of the wait.
            let since = Instant::now();
            wait_to_retry(brief, Some(&dir));
            assert!(since.elapsed() >= brief);

            // Somewhere, a moment into a long wait: the wait ends there.
            let making = home.0.clone();
            let maker = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                std::fs::create_dir_all(making).unwrap();
            });
            let since = Instant::now();
            wait_to_retry(Duration::from_secs(60), Some(&dir));
            assert!(since.elapsed() < Duration::from_secs(30));
            maker.join().unwrap();

            // Somewhere all along, as when a coordinator is replaced: the
            // whole of the wait, as before.
            let since = Instant::now();
            wait_to_retry(brief, Some(&dir));
            assert!(since.elapsed() >= brief);
        }
    }
}

#[cfg(not(unixlike))]
mod imp {
    use super::*;

    pub fn describe(_: &Live) -> Vec<String> {
        Vec::new()
    }
    pub fn in_use_message(_: &Live) -> String {
        String::new()
    }
    pub fn takes_remotes(_: &Live) -> bool {
        false
    }
    pub(crate) fn stopped() -> bool {
        false
    }
    pub(crate) fn restarting() -> bool {
        false
    }
    pub fn relay(_: &Live) -> Result<u8> {
        anyhow::bail!("not supported on this platform")
    }

    pub fn live_elsewhere(_: &Path) -> bool {
        false
    }
    pub fn start(_: &Path, _: Kind, _: Option<Choice>, _: bool) -> Result<Start> {
        Ok(Start::Go { took_over: false })
    }
    pub fn claimed_dir() -> Option<String> {
        None
    }
    pub fn take_notice() -> Option<String> {
        None
    }
    pub fn release() {}
    pub fn yielding() -> Option<String> {
        None
    }
    pub fn on_yield(_: impl Fn() + Send + Sync + 'static) {}
    pub fn on_forced_exit(_: impl Fn() + Send + Sync + 'static) {}
    pub fn turn(_: bool) {}
    pub fn watch_agents(_: impl Fn() -> usize + Send + Sync + 'static) {}
    pub fn note_client(_: &str) {}
}

#[cfg(not(unixlike))]
pub use imp::*;
