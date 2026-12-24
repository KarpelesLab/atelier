//! What a connected server says on its own, and keeping what the session
//! offers of it up to date.
//!
//! # The inbox
//!
//! Both transports hand every message a server sends on its own initiative
//! to the connection's [`Inbox`] — the stdio reader as it reads a line, the
//! HTTP transport as an event or a body arrives — once any answer that is
//! due has been sent (`jsonrpc.rs`). What becomes of each notification:
//!
//! - `notifications/tools/list_changed`, `…/resources/list_changed` and
//!   `…/prompts/list_changed` mark that list as out of date;
//! - `notifications/message`, the server's log, is kept when its level is
//!   `warning` or above — [`MAX_SAID`] lines at most between two looks of
//!   the session, each cut to one line — for the user to be shown. Lower
//!   levels are dropped. atelier never sends `logging/setLevel`, so which
//!   levels a server sends is the server's choice;
//! - `notifications/progress` is dropped: atelier sends no `progressToken`
//!   with its requests, so a server following the protocol sends none, and
//!   a request's time limit runs from its start whatever the server reports;
//! - anything else is dropped.
//!
//! The inbox is also where a stdio server that exited is recorded
//! ([`Inbox::ended`]), for the session to report once.
//!
//! # Listing again
//!
//! A thread per connection ([`watch`]) waits for a list to be marked, lets
//! the burst a server sends them in pass ([`Pace::settle`]), asks the server
//! for each marked list again — under the connection's startup timeout, not
//! a tool call's — and leaves the answer for the session when it differs
//! from the last. A list that cannot be read again stays as it was.
//!
//! However many notifications arrive, they are marks on three flags: a
//! thousand `list_changed` in a row cost one listing. And after each listing
//! the thread rests ([`Pace::rest`]) before it will make another; when a
//! mark arrived meanwhile the next rest is twice as long, up to
//! [`Pace::longest`], and back to the shortest after a rest nothing arrived
//! in. A server that never stops announcing changes is thus asked once a
//! minute, not in a loop.
//!
//! The thread holds the connection weakly, and ends with it or when the
//! session lets go of the server ([`Live`] is dropped), whichever is first.
//! A listing in flight at that moment is finished first — one request, under
//! the startup timeout — and only then is the connection closed.
//!
//! # Taking it in
//!
//! Nothing here touches the tool registry: a list read again waits in the
//! connection's [`Live`] until the session looks ([`Live::look`], through
//! [`Catalog::refresh`](super::Catalog::refresh)), which it does between
//! turns only. So the tools the model is offered never change in the middle
//! of a turn, and a tool the server withdrew while a call to it was running
//! still returns its result — the call holds the tool, and the tool the
//! connection.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use super::jsonrpc::JsonRpc;
use super::{Connection, Discovered, Prompt, ServerOptions};

/// The most log lines of one server kept between two looks.
const MAX_SAID: usize = 5;
/// The most characters of one log line shown.
const MAX_SAID_CHARS: usize = 300;
/// The most names listed for one kind of change.
const MAX_NAMES: usize = 6;
/// The most characters of one name shown.
const MAX_NAME_CHARS: usize = 60;
/// How long the end of a server's output waits for the process's exit
/// status before reporting without it.
pub(crate) const EXIT_WAIT: Duration = Duration::from_millis(500);

fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Nothing done under these locks can leave what they guard half-written.
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Which of a server's lists it said have changed.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(crate) struct Stale {
    pub(crate) tools: bool,
    pub(crate) resources: bool,
    pub(crate) prompts: bool,
}

impl Stale {
    const ALL: Stale = Stale {
        tools: true,
        resources: true,
        prompts: true,
    };

    fn any(self) -> bool {
        self.tools || self.resources || self.prompts
    }
}

/// What a connection's server sent on its own initiative and nobody has
/// looked at yet (see the module docs).
#[derive(Default)]
pub(crate) struct Inbox {
    mail: Mutex<Mail>,
    wake: Condvar,
}

#[derive(Default)]
struct Mail {
    stale: Stale,
    /// Log lines kept for the user: level and text.
    said: Vec<(String, String)>,
    /// Log lines that arrived once `said` was full.
    unsaid: usize,
    /// The server went away, and how.
    ended: Option<String>,
    /// The session has been told that it did.
    told: bool,
    /// The connection was dropped: nothing more is of interest.
    closed: bool,
}

impl Inbox {
    /// Take in `msg`, a notification from the server. Anything else — a
    /// request of the server's, a response — is ignored here.
    pub(crate) fn note(&self, msg: &Value) {
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            return;
        };
        let mut mail = lock(&self.mail);
        match method {
            "notifications/tools/list_changed" => mail.stale.tools = true,
            "notifications/resources/list_changed" => mail.stale.resources = true,
            "notifications/prompts/list_changed" => mail.stale.prompts = true,
            "notifications/message" => {
                if let Some(said) = said(&msg["params"]) {
                    match mail.said.len() < MAX_SAID {
                        true => mail.said.push(said),
                        false => mail.unsaid += 1,
                    }
                }
                return;
            }
            _ => return,
        }
        drop(mail);
        self.wake.notify_all();
    }

    /// Mark every list: the server may offer something else than it did
    /// (the HTTP session was started over).
    pub(crate) fn mark_all(&self) {
        lock(&self.mail).stale = Stale::ALL;
        self.wake.notify_all();
    }

    /// The server went away, `how` saying what is known of it. Only the
    /// first report counts.
    pub(crate) fn ended(&self, how: String) {
        lock(&self.mail).ended.get_or_insert(how);
        self.wake.notify_all();
    }

    /// How the server went away, if it did.
    pub(crate) fn how_ended(&self) -> Option<String> {
        lock(&self.mail).ended.clone()
    }

    /// Nobody is watching the connection any more: it is being dropped, or
    /// the session let go of the server. Whatever arrives from here on is
    /// news to no one — a server we stopped did not leave.
    pub(crate) fn close(&self) {
        lock(&self.mail).closed = true;
        self.wake.notify_all();
    }

    fn over(mail: &Mail) -> bool {
        mail.closed || mail.ended.is_some()
    }

    /// Wait until a list is marked; `false` if the connection ends first.
    pub(crate) fn wait_stale(&self) -> bool {
        let waiting = |mail: &mut Mail| !mail.stale.any() && !Self::over(mail);
        let mail = self.wake.wait_while(lock(&self.mail), waiting);
        !Self::over(&mail.unwrap_or_else(|e| e.into_inner()))
    }

    /// Wait for `time`; `false` if the connection ends before or meanwhile.
    fn rest(&self, time: Duration) -> bool {
        let waiting = |mail: &mut Mail| !Self::over(mail);
        let mail = self
            .wake
            .wait_timeout_while(lock(&self.mail), time, waiting);
        !Self::over(&mail.unwrap_or_else(|e| e.into_inner()).0)
    }

    fn is_stale(&self) -> bool {
        lock(&self.mail).stale.any()
    }

    fn is_over(&self) -> bool {
        Self::over(&lock(&self.mail))
    }

    /// Which lists are marked, unmarking them.
    fn take_stale(&self) -> Stale {
        std::mem::take(&mut lock(&self.mail).stale)
    }

    /// The log lines kept since the last call, and how many more were not.
    fn take_said(&self) -> (Vec<(String, String)>, usize) {
        let mut mail = lock(&self.mail);
        (
            std::mem::take(&mut mail.said),
            std::mem::take(&mut mail.unsaid),
        )
    }

    /// How the server went away — the first time this is asked after it
    /// did, and `None` ever after.
    pub(crate) fn take_ended(&self) -> Option<String> {
        let mut mail = lock(&self.mail);
        if mail.told || mail.closed {
            return None;
        }
        let ended = mail.ended.clone()?;
        mail.told = true;
        Some(ended)
    }
}

/// A `notifications/message` worth showing: its level, and its text on one
/// line. `None` below `warning`.
fn said(params: &Value) -> Option<(String, String)> {
    let level = params.get("level").and_then(Value::as_str)?;
    if !matches!(
        level,
        "warning" | "error" | "critical" | "alert" | "emergency"
    ) {
        return None;
    }
    let text = match &params["data"] {
        Value::String(text) => text.clone(),
        Value::Null => return None,
        other => other.to_string(),
    };
    let text = one_line(&text, MAX_SAID_CHARS);
    (!text.is_empty()).then(|| (level.to_string(), text))
}

/// `text` as part of one line of the interface: runs of whitespace and
/// control characters become one space, and at most `max` characters stay.
fn one_line(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut gap = false;
    for (n, c) in text.trim().chars().enumerate() {
        if n >= max {
            out.push('…');
            break;
        }
        if c.is_whitespace() || c.is_control() {
            gap = true;
            continue;
        }
        if gap && !out.is_empty() {
            out.push(' ');
        }
        gap = false;
        out.push(c);
    }
    out
}

/// What a server lists, as it sent it.
#[derive(Clone, Default, PartialEq)]
struct Lists {
    tools: Vec<Value>,
    resources: Vec<Value>,
    prompts: Vec<Value>,
}

/// How often a server is listed again (see the module docs).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Pace {
    /// The wait after the first mark, for the marks that come with it.
    pub(crate) settle: Duration,
    /// The shortest wait after a listing before the next.
    pub(crate) rest: Duration,
    /// The longest, for a server that keeps announcing changes.
    pub(crate) longest: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            settle: Duration::from_millis(200),
            rest: Duration::from_secs(1),
            longest: Duration::from_secs(60),
        }
    }
}

impl Pace {
    /// The rest after the next listing, given the one just had and whether
    /// a mark arrived during it.
    fn after(&self, rest: Duration, marked: bool) -> Duration {
        match marked {
            true => rest.saturating_mul(2).min(self.longest).max(self.rest),
            false => self.rest,
        }
    }
}

/// The part of a connected server that changes while it is connected: held
/// by the session's [`Catalog`](super::Catalog) for as long as the server is
/// connected, and with it the connection.
#[derive(Clone)]
pub struct Live(Arc<Inner>);

struct Inner {
    server: String,
    options: ServerOptions,
    conn: Arc<Mutex<dyn JsonRpc>>,
    inbox: Arc<Inbox>,
    instructions: Option<String>,
    /// What the session offers now.
    shown: Mutex<Lists>,
    /// What the server listed since, when that differs.
    fresh: Arc<Mutex<Option<Lists>>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        // The session let go of the server: there is nobody to list it for.
        self.inbox.close();
    }
}

/// What [`Live::look`] found.
pub(crate) struct Look {
    /// The server's log lines since the last look: level and text.
    pub(crate) said: Vec<(String, String)>,
    /// How many more there were than are kept.
    pub(crate) unsaid: usize,
    /// How the server went away, the first look after it did.
    pub(crate) ended: Option<String>,
    /// What the server offers now, and what changed in words, when
    /// something the session offers did.
    pub(crate) update: Option<(Connection, String)>,
}

impl Live {
    /// Start keeping `server`'s lists up to date, `found` being what it
    /// lists now. `None` for a connection nothing arrives on unasked.
    pub(crate) fn start(
        conn: &Arc<Mutex<dyn JsonRpc>>,
        server: &str,
        options: &ServerOptions,
        found: &Discovered,
        pace: Pace,
    ) -> Option<Live> {
        let inbox = lock(conn).inbox()?;
        let lists = Lists {
            tools: found.tools.clone(),
            resources: found.resources.clone(),
            prompts: found.prompts.clone(),
        };
        let fresh: Arc<Mutex<Option<Lists>>> = Arc::default();
        let watcher = Watcher {
            conn: Arc::downgrade(conn),
            inbox: inbox.clone(),
            fresh: fresh.clone(),
            last: lists.clone(),
            patience: options.startup_timeout,
            pace,
        };
        thread::spawn(move || watcher.run());
        Some(Live(Arc::new(Inner {
            server: server.to_string(),
            options: options.clone(),
            conn: conn.clone(),
            inbox,
            instructions: found.instructions.clone(),
            shown: Mutex::new(lists),
            fresh,
        })))
    }

    /// What happened on the connection since the last look (see the module
    /// docs). Asks the server nothing.
    pub(crate) fn look(&self) -> Look {
        let inner = &self.0;
        let (said, unsaid) = inner.inbox.take_said();
        let ended = inner.inbox.take_ended();
        let mut update = None;
        if let Some(lists) = lock(&inner.fresh).take() {
            let mut shown = lock(&inner.shown);
            let what = differences(inner, &shown, &lists);
            *shown = lists.clone();
            if let Some(what) = what {
                let found = Discovered {
                    instructions: inner.instructions.clone(),
                    tools: lists.tools,
                    resources: lists.resources,
                    prompts: lists.prompts,
                };
                let connection =
                    super::offer(inner.conn.clone(), &inner.server, &inner.options, found);
                update = Some((connection, what));
            }
        }
        Look {
            said,
            unsaid,
            ended,
            update,
        }
    }
}

/// The thread that lists a server again (see the module docs).
struct Watcher {
    conn: Weak<Mutex<dyn JsonRpc>>,
    inbox: Arc<Inbox>,
    fresh: Arc<Mutex<Option<Lists>>>,
    /// What the server last listed.
    last: Lists,
    /// How long one listing may take.
    patience: Duration,
    pace: Pace,
}

impl Watcher {
    fn run(mut self) {
        let mut rest = self.pace.rest;
        loop {
            if !self.inbox.wait_stale() || !self.inbox.rest(self.pace.settle) {
                return;
            }
            let Some(conn) = self.conn.upgrade() else {
                return;
            };
            {
                // Waits for a call in flight: one request at a time.
                let mut conn = lock(&conn);
                let stale = self.inbox.take_stale();
                let listed = self.list(&mut *conn, stale);
                if listed != self.last {
                    self.last = listed.clone();
                    // Left before the connection is let go, so whoever uses
                    // the connection next finds it there.
                    *lock(&self.fresh) = Some(listed);
                }
            }
            drop(conn);
            if !self.inbox.rest(rest) {
                return;
            }
            rest = self.pace.after(rest, self.inbox.is_stale());
        }
    }

    /// The lists as the server gives them now for those in `stale`, and as
    /// they were for the others and for any it would not give.
    fn list(&self, conn: &mut dyn JsonRpc, stale: Stale) -> Lists {
        let mut lists = self.last.clone();
        let mut ask = |wanted: bool, kind: &str, into: &mut Vec<Value>| {
            // Not for a connection that ended while the last was asked.
            if !wanted || self.inbox.is_over() {
                return;
            }
            let answer = conn.request_within(&format!("{kind}/list"), json!({}), self.patience);
            if let Ok(answer) = answer
                && let Some(listed) = answer.get(kind).and_then(Value::as_array)
            {
                *into = listed.clone();
            }
        };
        ask(stale.tools, "tools", &mut lists.tools);
        ask(stale.resources, "resources", &mut lists.resources);
        ask(stale.prompts, "prompts", &mut lists.prompts);
        lists
    }
}

/// What differs between `old` and `new` in what the session offers of the
/// server, in words — `None` when nothing does (a tool its filters leave
/// out changed, say).
fn differences(live: &Inner, old: &Lists, new: &Lists) -> Option<String> {
    let mut parts = Vec::new();

    let offered = |list: &[Value]| -> Vec<(String, Value)> {
        let named = |tool: &Value| Some((tool.get("name")?.as_str()?.to_string(), tool.clone()));
        let all = list.iter().filter_map(named);
        all.filter(|(name, _)| live.options.allows(name)).collect()
    };
    if let Some(tools) = compare(&offered(&old.tools), &offered(&new.tools)) {
        parts.push(format!("tools {tools}"));
    }

    if live.options.allows("read_resource") && old.resources != new.resources {
        parts.push(match (old.resources.len(), new.resources.len()) {
            (was, now) if was == now => format!("resources updated ({now})"),
            (was, now) => format!("resources {now} (were {was})"),
        });
    }

    let prompts = |list: &[Value]| -> Vec<(String, Prompt)> {
        let valid = Prompt::advertised(&live.conn, list);
        valid.into_iter().map(|p| (p.name.clone(), p)).collect()
    };
    let same =
        |a: &Prompt, b: &Prompt| a.description == b.description && a.arguments == b.arguments;
    if let Some(prompts) = compare_by(&prompts(&old.prompts), &prompts(&new.prompts), same) {
        parts.push(format!("prompts {prompts}"));
    }

    (!parts.is_empty()).then(|| parts.join("; "))
}

fn compare<T: PartialEq>(old: &[(String, T)], new: &[(String, T)]) -> Option<String> {
    compare_by(old, new, |a, b| a == b)
}

/// `added a, b, removed c, updated d` for two lists of named things, or
/// `None` if they hold the same things (in whatever order).
fn compare_by<T>(
    old: &[(String, T)],
    new: &[(String, T)],
    same: impl Fn(&T, &T) -> bool,
) -> Option<String> {
    fn find<'a, T>(list: &'a [(String, T)], name: &str) -> Option<&'a T> {
        list.iter().find(|(n, _)| n == name).map(|(_, thing)| thing)
    }
    let mut added = Vec::new();
    let mut updated = Vec::new();
    for (name, thing) in new {
        match find(old, name) {
            None => added.push(name.as_str()),
            Some(before) if !same(before, thing) => updated.push(name.as_str()),
            Some(_) => {}
        }
    }
    let gone = |(name, _): &&(String, T)| find(new, name).is_none();
    let removed: Vec<&str> = old.iter().filter(gone).map(|(n, _)| n.as_str()).collect();

    let mut parts = Vec::new();
    for (verb, names) in [("added", added), ("removed", removed), ("updated", updated)] {
        if !names.is_empty() {
            parts.push(format!("{verb} {}", listed(&names)));
        }
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// Names for a line of the interface: the first [`MAX_NAMES`], then how
/// many more.
fn listed(names: &[&str]) -> String {
    let shown = names.iter().take(MAX_NAMES);
    let mut text: Vec<String> = shown.map(|n| one_line(n, MAX_NAME_CHARS)).collect();
    if names.len() > MAX_NAMES {
        text.push(format!("{} more", names.len() - MAX_NAMES));
    }
    text.join(", ")
}

/// Something a connected server did since the session last looked, for the
/// user to be told in a line.
#[derive(Debug, Clone, PartialEq)]
pub enum News {
    /// What the server offers changed, and the session now offers that.
    Changed { server: String, what: String },
    /// A line of the server's log at `warning` or above; `more` is how many
    /// further lines were not kept.
    Said {
        server: String,
        level: String,
        text: String,
        more: usize,
    },
    /// The server went away; its tools were withdrawn.
    Ended { server: String, how: String },
}

impl News {
    /// The line that says it.
    pub fn line(&self) -> String {
        match self {
            News::Changed { server, what } => format!("mcp: '{server}' changed: {what}"),
            News::Said {
                server,
                level,
                text,
                more: 0,
            } => format!("mcp: '{server}' {level}: {text}"),
            News::Said {
                server,
                level,
                text,
                more,
            } => format!("mcp: '{server}' {level}: {text} (and {more} more log line(s) not shown)"),
            News::Ended { server, how } => {
                format!(
                    "mcp: '{server}' is gone ({how}); its tools are no longer offered — \
                     restart atelier to connect it again"
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(inbox: &Inbox, method: &str, params: Value) {
        inbox.note(&json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    #[test]
    fn list_changed_notifications_mark_their_list_however_many_arrive() {
        let inbox = Inbox::default();
        assert!(!inbox.is_stale());
        for _ in 0..1000 {
            note(&inbox, "notifications/tools/list_changed", json!({}));
        }
        note(&inbox, "notifications/prompts/list_changed", json!({}));
        let expected = Stale {
            tools: true,
            resources: false,
            prompts: true,
        };
        assert_eq!(inbox.take_stale(), expected);
        assert!(!inbox.is_stale(), "taking the marks clears them");

        // Neither progress nor anything unknown marks a list.
        note(&inbox, "notifications/progress", json!({ "progress": 1 }));
        note(&inbox, "notifications/whatever", json!({}));
        inbox.note(&json!({ "jsonrpc": "2.0", "id": 4, "result": {} }));
        assert!(!inbox.is_stale());
    }

    #[test]
    fn log_lines_from_warning_up_are_kept_on_one_line_and_only_so_many() {
        let inbox = Inbox::default();
        let log = |level: &str, data: Value| {
            note(
                &inbox,
                "notifications/message",
                json!({ "level": level, "data": data }),
            )
        };
        for level in ["debug", "info", "notice"] {
            log(level, json!("chatter"));
        }
        log("warning", json!("disk\n  nearly\tfull\u{1b}[0m"));
        log("error", json!({ "code": 7 }));
        log("error", json!(null));
        let (said, unsaid) = inbox.take_said();
        assert_eq!(
            said,
            [
                ("warning".to_string(), "disk nearly full [0m".to_string()),
                ("error".to_string(), r#"{"code":7}"#.to_string()),
            ]
        );
        assert_eq!(unsaid, 0);

        for n in 0..MAX_SAID + 3 {
            log("critical", json!(format!("line {n}")));
        }
        let (said, unsaid) = inbox.take_said();
        assert_eq!((said.len(), unsaid), (MAX_SAID, 3));
        assert_eq!(inbox.take_said(), (Vec::new(), 0));
    }

    #[test]
    fn a_long_log_line_is_cut() {
        let line = one_line(&"x".repeat(MAX_SAID_CHARS + 50), MAX_SAID_CHARS);
        assert_eq!(line.chars().count(), MAX_SAID_CHARS + 1);
        assert!(line.ends_with('…'));
    }

    #[test]
    fn a_server_that_went_away_is_told_once_and_not_at_all_if_we_dropped_it() {
        let inbox = Inbox::default();
        inbox.ended("exit status: 1".to_string());
        inbox.ended("something later".to_string());
        assert_eq!(inbox.how_ended().as_deref(), Some("exit status: 1"));
        assert_eq!(inbox.take_ended().as_deref(), Some("exit status: 1"));
        assert_eq!(inbox.take_ended(), None);
        // Still known to whoever asks why a request failed.
        assert_eq!(inbox.how_ended().as_deref(), Some("exit status: 1"));

        let dropped = Inbox::default();
        dropped.close();
        dropped.ended("killed".to_string());
        assert_eq!(dropped.take_ended(), None);
        assert_eq!(dropped.how_ended().as_deref(), Some("killed"));
    }

    #[test]
    fn waiting_ends_with_the_connection() {
        let inbox = Inbox::default();
        assert!(inbox.rest(Duration::ZERO));
        inbox.close();
        // Neither wait blocks once the connection is over.
        assert!(!inbox.wait_stale());
        assert!(!inbox.rest(Duration::from_secs(3600)));
    }

    #[test]
    fn the_rest_doubles_while_marks_keep_arriving_and_starts_over_when_they_stop() {
        let pace = Pace {
            settle: Duration::ZERO,
            rest: Duration::from_secs(1),
            longest: Duration::from_secs(60),
        };
        let mut rest = pace.rest;
        let mut seen = Vec::new();
        for _ in 0..8 {
            rest = pace.after(rest, true);
            seen.push(rest.as_secs());
        }
        assert_eq!(seen, [2, 4, 8, 16, 32, 60, 60, 60]);
        assert_eq!(pace.after(rest, false), pace.rest);
    }

    #[test]
    fn two_lists_are_compared_by_name() {
        let list = |items: &[(&str, u8)]| -> Vec<(String, u8)> {
            items.iter().map(|(n, v)| (n.to_string(), *v)).collect()
        };
        let old = list(&[("a", 1), ("b", 1), ("c", 1)]);
        assert_eq!(compare(&old, &list(&[("c", 1), ("b", 1), ("a", 1)])), None);
        assert_eq!(
            compare(&old, &list(&[("a", 1), ("b", 2), ("d", 1), ("e", 1)])).as_deref(),
            Some("added d, e, removed c, updated b")
        );

        let many: Vec<String> = (0..MAX_NAMES + 4).map(|n| format!("t{n}")).collect();
        let many: Vec<(String, u8)> = many.into_iter().map(|n| (n, 0)).collect();
        assert_eq!(
            compare(&[], &many).as_deref(),
            Some("added t0, t1, t2, t3, t4, t5, 4 more")
        );
    }

    use crate::mcp::ServerOptions;
    use crate::mcp::testutil::{FakeStdio, quitter};
    use crate::mcp::{Catalog, assemble_paced, connect_stdio, discover};
    use crate::tools::{FileState, ToolCtx, ToolRegistry};
    use std::path::Path;

    /// No waiting at all: a marked list is read again at once.
    const AT_ONCE: Pace = Pace {
        settle: Duration::ZERO,
        rest: Duration::ZERO,
        longest: Duration::ZERO,
    };

    /// A connected stdio server whose lists are `lists` — an object with
    /// `tools`, `resources` and `prompts`, each of which the server has
    /// only if it is there — and the session's side of it.
    struct Served {
        server: FakeStdio,
        lists: Arc<Mutex<Value>>,
        catalog: Catalog,
        registry: ToolRegistry,
    }

    fn serve(pace: Pace, options: &ServerOptions, lists: Value) -> Served {
        let lists = Arc::new(Mutex::new(lists));
        let theirs = lists.clone();
        let handler = move |method: &str, params: &Value| match method {
            "initialize" => Some(json!({ "capabilities": {} })),
            "tools/call" => {
                let text = format!("called {}", params["name"].as_str().unwrap());
                Some(json!({ "content": [{ "type": "text", "text": text }] }))
            }
            _ => {
                let kind = method.strip_suffix("/list")?;
                let listed = theirs.lock().unwrap().get(kind)?.clone();
                Some(json!({ kind: listed }))
            }
        };
        let (mut conn, server) = FakeStdio::serve(Duration::from_secs(20), handler);
        let found = discover(&mut conn, "s", "2024-11-05").unwrap();
        // The handshake is behind us: what is waited for is what follows.
        server.next("prompts/list");
        server.forget();
        let conn: Arc<Mutex<dyn JsonRpc>> = Arc::new(Mutex::new(conn));
        let connection = assemble_paced(conn, "s", options, found, pace);
        let catalog = Catalog::default();
        let mut registry = ToolRegistry::new();
        catalog.insert("s", &connection);
        for tool in connection.tools {
            registry.register(tool);
        }
        Served {
            server,
            lists,
            catalog,
            registry,
        }
    }

    impl Served {
        fn set(&self, kind: &str, listed: Value) {
            self.lists.lock().unwrap()[kind] = listed;
        }

        fn changed(&self, kind: &str) {
            let method = format!("notifications/{kind}/list_changed");
            self.server.notify(&method, json!({}));
        }

        fn names(&self) -> Vec<String> {
            let names = self.registry.all().map(|t| t.name().to_string());
            names.collect()
        }

        fn refresh(&mut self) -> Vec<News> {
            self.catalog.refresh(&mut self.registry)
        }
    }

    fn call(registry: &ToolRegistry, name: &str) -> anyhow::Result<String> {
        let mut fstate = FileState::new();
        let mut ctx = ToolCtx {
            project_root: Path::new("/"),
            fstate: &mut fstate,
            approved: false,
        };
        let tool = registry.get(name).expect("a registered tool");
        tool.call(&mut ctx, json!({}))
    }

    fn tool(name: &str, description: &str) -> Value {
        json!({ "name": name, "description": description })
    }

    fn changed(what: &str) -> News {
        News::Changed {
            server: "s".into(),
            what: what.into(),
        }
    }

    #[test]
    fn tools_the_server_says_changed_are_listed_again_and_offered_from_the_next_look() {
        let options = ServerOptions::default();
        let mut s = serve(AT_ONCE, &options, json!({ "tools": [tool("a", "first")] }));
        assert_eq!(s.names(), ["mcp__s__a"]);
        assert!(s.refresh().is_empty(), "nothing has happened yet");

        s.set("tools", json!([tool("a", "second"), tool("b", "new")]));
        let warning = json!({ "level": "warning", "data": "reloading" });
        s.server.notify("notifications/message", warning);
        s.changed("tools");
        s.server.next("tools/list");
        // The connection is the listing's until what was listed is left for
        // the session: whoever uses it next finds it there.
        assert_eq!(call(&s.registry, "mcp__s__a").unwrap(), "called a");
        // Listing changes nothing by itself: the session has to look.
        assert_eq!(s.names(), ["mcp__s__a"]);

        let said = News::Said {
            server: "s".into(),
            level: "warning".into(),
            text: "reloading".into(),
            more: 0,
        };
        assert_eq!(s.refresh(), [said, changed("tools added b, updated a")]);
        assert_eq!(s.names(), ["mcp__s__a", "mcp__s__b"]);
        assert_eq!(s.catalog.tool_names(), ["mcp__s__a", "mcp__s__b"]);
        let a = s.registry.get("mcp__s__a").unwrap();
        assert_eq!(a.spec().description, "second");
        assert_eq!(call(&s.registry, "mcp__s__b").unwrap(), "called b");
        assert!(s.refresh().is_empty(), "said once");
    }

    #[test]
    fn resources_and_prompts_listed_again_change_their_tools_and_the_prompt_commands() {
        let lists = json!({
            "tools": [tool("a", "")],
            "resources": [{ "uri": "kb://one" }],
            "prompts": [{ "name": "review" }],
        });
        let mut s = serve(AT_ONCE, &ServerOptions::default(), lists);
        let commands = |s: &Served| -> Vec<String> {
            let all = s.catalog.prompt_commands();
            all.into_iter().map(|(command, _)| command).collect()
        };
        assert_eq!(commands(&s), ["mcp:s:review"]);

        s.set(
            "resources",
            json!([{ "uri": "kb://one" }, { "uri": "kb://two" }]),
        );
        s.set("prompts", json!([{ "name": "plan" }]));
        s.changed("resources");
        s.changed("prompts");
        s.server.ping();
        // One listing may have started before the second mark; the lists
        // are all read once the server has been asked for the last.
        s.server.next("prompts/list");
        call(&s.registry, "mcp__s__a").unwrap();
        let news = s.refresh();
        let what: Vec<String> = news.iter().map(News::line).collect();
        assert_eq!(
            what.join(" | ").replace("mcp: 's' changed: ", ""),
            "resources 2 (were 1); prompts added plan, removed review"
        );
        assert_eq!(commands(&s), ["mcp:s:plan"]);
        let reader = s.registry.get("mcp__s__read_resource").unwrap();
        assert!(reader.spec().description.contains("kb://two"));
        let getter = s.registry.get("mcp__s__get_prompt").unwrap();
        assert!(getter.spec().description.contains("plan"));
        // The server's tools were registered anew, in its order.
        let names = ["mcp__s__a", "mcp__s__read_resource", "mcp__s__get_prompt"];
        assert_eq!(s.names(), names);
    }

    #[test]
    fn a_change_to_what_the_filters_leave_out_is_no_news() {
        let options = ServerOptions {
            disabled_tools: vec!["secret*".into(), "read_resource".into()],
            ..ServerOptions::default()
        };
        let lists = json!({ "tools": [tool("a", "")], "resources": [{ "uri": "kb://one" }] });
        let mut s = serve(AT_ONCE, &options, lists);
        assert_eq!(s.names(), ["mcp__s__a"]);

        s.set("tools", json!([tool("a", ""), tool("secret_b", "")]));
        s.set("resources", json!([]));
        s.changed("tools");
        s.changed("resources");
        s.server.ping();
        s.server.next("resources/list");
        call(&s.registry, "mcp__s__a").unwrap();
        assert!(s.refresh().is_empty());
        assert_eq!(s.names(), ["mcp__s__a"]);
    }

    #[test]
    fn a_tool_withdrawn_while_a_call_to_it_runs_still_returns_its_result() {
        let lists = json!({ "tools": [tool("a", "")] });
        let mut s = serve(AT_ONCE, &ServerOptions::default(), lists);
        // What a subagent started earlier holds: the same tools.
        let held = s.registry.filtered(|_| true);
        s.server.hold("tools/call");
        thread::scope(|scope| {
            let calling = scope.spawn(|| call(&held, "mcp__s__a"));
            let request = s.server.next("tools/call");
            // The server withdraws the tool with the call in flight, and
            // atelier has read that it did.
            s.set("tools", json!([]));
            s.changed("tools");
            s.server.ping();
            let done = json!({ "content": [{ "type": "text", "text": "done" }] });
            s.server.answer(&request, done);
            assert_eq!(calling.join().unwrap().unwrap(), "done");
        });
        // Only now was the connection free for the listing.
        s.server.next("tools/list");
        s.server.release("tools/call");
        call(&s.registry, "mcp__s__a").unwrap();
        assert_eq!(s.refresh(), [changed("tools removed a")]);
        assert!(s.names().is_empty());
        // Whoever still holds the tool holds the connection with it.
        assert_eq!(call(&held, "mcp__s__a").unwrap(), "called a");
    }

    #[test]
    fn a_flood_of_list_changed_costs_one_more_listing_not_one_each() {
        let lists = json!({ "tools": [tool("a", "")] });
        let mut s = serve(AT_ONCE, &ServerOptions::default(), lists);
        s.server.hold("tools/list");
        s.changed("tools");
        let first = s.server.next("tools/list");
        // Five hundred more arrive while that listing is in flight, and
        // have all been read by the time the ping is answered.
        for _ in 0..500 {
            s.changed("tools");
        }
        s.server.ping();
        s.server
            .answer(&first, json!({ "tools": [tool("a", ""), tool("b", "")] }));
        let second = s.server.next("tools/list");
        let all = [tool("a", ""), tool("b", ""), tool("c", "")];
        s.server.answer(&second, json!({ "tools": all }));
        s.server.release("tools/list");
        // Once the connection is free again and atelier has read all there
        // was to read, it has asked twice — not five hundred and one times.
        call(&s.registry, "mcp__s__a").unwrap();
        s.server.ping();
        assert_eq!(s.server.count("tools/list"), 3, "the handshake's and two");
        assert_eq!(s.refresh(), [changed("tools added b, c")]);
    }

    #[test]
    fn a_server_is_not_listed_again_while_the_rest_after_a_listing_lasts() {
        let hour = Duration::from_secs(3600);
        let pace = Pace {
            settle: Duration::ZERO,
            rest: hour,
            longest: hour,
        };
        let lists = json!({ "tools": [tool("a", "")] });
        let mut s = serve(pace, &ServerOptions::default(), lists);
        s.set("tools", json!([tool("a", ""), tool("b", "")]));
        s.changed("tools");
        s.server.next("tools/list");
        call(&s.registry, "mcp__s__a").unwrap();
        // The watcher now rests for an hour, whatever arrives.
        s.set("tools", json!([]));
        for _ in 0..20 {
            s.changed("tools");
        }
        s.server.ping();
        call(&s.registry, "mcp__s__a").unwrap();
        s.server.ping();
        assert_eq!(s.server.count("tools/list"), 2, "the handshake's and one");
        assert_eq!(s.refresh(), [changed("tools added b")]);
        // Dropping the connection ends the rest: the test does not hang.
    }

    #[test]
    fn a_server_that_exits_is_news_once_and_its_tools_go() {
        let connection = connect_stdio(&quitter("q")).unwrap();
        let catalog = Catalog::default();
        let mut registry = ToolRegistry::new();
        catalog.insert("q", &connection);
        for tool in connection.tools {
            registry.register(tool);
        }
        assert!(catalog.refresh(&mut registry).is_empty());

        let err = call(&registry, "mcp__q__quit").unwrap_err();
        assert!(format!("{err:#}").contains("exit status: 7"), "{err:#}");
        let ended = News::Ended {
            server: "q".into(),
            how: "exit status: 7".into(),
        };
        assert_eq!(catalog.refresh(&mut registry), [ended]);
        assert!(registry.is_empty());
        assert!(catalog.servers().is_empty());
        assert!(catalog.refresh(&mut registry).is_empty(), "said once");
    }
}
