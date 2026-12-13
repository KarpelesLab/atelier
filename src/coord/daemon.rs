//! The coordinator daemon (`atelier coordinator`).
//!
//! One thread accepts connections; each connection gets a reader thread
//! (which also handles its requests) and a writer thread fed by a channel,
//! so routing never blocks on a slow peer. All routing state sits behind a
//! single mutex and is lost when the daemon ends — instances bring it back
//! when they reconnect (identity, topic subscriptions, the advisory locks
//! they hold — see [`super::locks`] — and the sessions they own, see
//! [`super::claims`]). The one thing that outlives it is the local model's
//! server, which the next daemon finds again ([`super::infer`]).
//!
//! The daemon ends on its own when:
//! - an instance newer than it says hello (`superseded`): the instance then
//!   starts its own, newer coordinator;
//! - its executable changes on disk (a self-update or a rebuild), so the
//!   next one runs the new code;
//! - no instance has been connected, and no session owned, for
//!   [`Config::idle`] — and the local model's server, which it stops once
//!   nobody has used it for [`Config::local_idle`], is not running;
//! - it is asked to (`shutdown`, i.e. `atelier coordinator stop`).
//!
//! Exclusivity comes from an advisory lock on `coordinator.lock`, held for
//! the daemon's lifetime and released by the kernel however it dies, so a
//! stale socket file can be replaced without racing another daemon.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

use super::infer::{self, Phase};
use super::{ERR_GONE, ERR_INCOMPATIBLE, ERR_SUPERSEDED, ERR_TIMEOUT, PROTO, socket_path};
use crate::update::{VERSION, parse_version};

/// How long the daemon outlives its last instance.
const IDLE: Duration = Duration::from_secs(60);
/// How long the local model's server outlives its last user.
const LOCAL_IDLE: Duration = Duration::from_secs(60);
/// How long a starting daemon waits for a dying one to release the lock.
const LOCK_WAIT: Duration = Duration::from_secs(2);
/// How often the accept loop looks for a connection, and at whether to stop.
const ACCEPT_POLL: Duration = Duration::from_millis(10);

/// Housekeeping period: call deadlines, idleness.
const TICK: Duration = Duration::from_millis(250);
/// How often the executable is checked for replacement.
const EXE_CHECK: Duration = Duration::from_secs(2);
/// A peer that doesn't take a line within this is dropped.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// `call`: default and longest time the target gets to answer. The longest
/// is what a question to another instance's agent may wait (see
/// [`super::ask`]): an answer that takes a model's turn, not a function's.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const CALL_TIMEOUT_MAX: Duration = super::ask::MAX_TIMEOUT;
/// How long a coordinator that replaces another puts new claims off, for
/// the owners the other one knew to come back first (see [`Config::settle`]).
const SETTLE: Duration = Duration::from_secs(1);

pub struct Config {
    pub dir: PathBuf,
    pub idle: Duration,
    /// End when the daemon's executable is replaced on disk.
    pub watch_exe: bool,
    /// When this coordinator follows one that may have had sessions claimed
    /// (it finds that one's socket still there), how long a session nobody
    /// has claimed again yet is kept from a newcomer.
    pub settle: Duration,
    /// How long the local model's server is kept with nobody using it —
    /// from its start, from the end of the last lease, or from when this
    /// coordinator found it running, which is the time those that used it
    /// under the coordinator before have to say so again.
    pub local_idle: Duration,
}

impl Config {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            idle: IDLE,
            watch_exe: true,
            settle: SETTLE,
            local_idle: std::env::var(crate::local::ENV_IDLE)
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .map_or(LOCAL_IDLE, Duration::from_secs),
        }
    }
}

/// What goes to a connection's writer thread.
enum Out {
    Line(String),
    /// Close the connection (after everything queued before it).
    Close,
}

/// A registered instance.
struct Peer {
    id: String,
    name: String,
    /// What it told us about itself (`pid`, `cwd`, `model`, `status`,
    /// `version`, and `parent` when it is another instance's subagent).
    info: Map<String, Value>,
    topics: BTreeSet<String>,
    /// Unix seconds when it (last) said hello.
    since: u64,
}

impl Peer {
    /// How the peer appears in `list`, and as the `from` of what it sends.
    fn describe(&self) -> Value {
        let mut v = self.info.clone();
        v.insert("id".into(), self.id.as_str().into());
        v.insert("name".into(), self.name.as_str().into());
        v.insert("since".into(), self.since.into());
        v.insert("topics".into(), json!(self.topics));
        Value::Object(v)
    }

    fn from(&self) -> Value {
        json!({ "id": self.id, "name": self.name, "cwd": self.info.get("cwd") })
    }
}

/// An advisory lock (see [`super::locks`]).
struct Held {
    /// The holder's connection.
    conn: u64,
    path: PathBuf,
    note: String,
    /// Unix seconds when it was first acquired.
    since: u64,
}

/// A session that is owned (see [`super::claims`]).
struct Claim {
    /// The owner's connection: the claim lasts as long as it does.
    conn: u64,
    /// The owner, as it described itself.
    record: Value,
    /// Who gets the claim when the owner's connection ends (a take-over):
    /// its connection and its record.
    heir: Option<(u64, Value)>,
}

/// A `call` forwarded to its target, awaiting the answer.
struct Call {
    caller: u64,
    caller_id: Value,
    target: u64,
    deadline: Instant,
}

#[derive(Default)]
struct State {
    /// Every open connection's writer, by connection number.
    conns: HashMap<u64, Sender<Out>>,
    /// The connections that said hello.
    peers: HashMap<u64, Peer>,
    calls: HashMap<u64, Call>,
    next_call: u64,
    /// The advisory locks, oldest first.
    locks: Vec<Held>,
    /// The sessions that are owned, by project directory.
    claims: BTreeMap<String, Claim>,
    /// Until when a session nobody holds is kept for the owner it had under
    /// the coordinator before this one.
    settling: Option<Instant>,
    /// The local model's server and who uses it (see [`super::infer`]).
    local: infer::Table,
    /// Connections still polling for a server that has already stopped.
    retired_leases: BTreeSet<u64>,
    /// When the last instance or owner left (or the daemon started).
    last_active: Option<Instant>,
    /// Why the daemon is ending, once it is.
    stopping: Option<String>,
}

impl State {
    fn send(&self, conn: u64, line: String) -> bool {
        self.conns
            .get(&conn)
            .is_some_and(|tx| tx.send(Out::Line(line)).is_ok())
    }

    /// Forget a connection: close it, unregister its instance, and settle
    /// the calls it was part of.
    fn drop_conn(&mut self, conn: u64) {
        if let Some(tx) = self.conns.remove(&conn) {
            let _ = tx.send(Out::Close);
        }
        // Its locks go with it — while its name is still known, for the
        // entries of the table the others are sent.
        let held = self.locks.len();
        self.locks.retain(|l| l.conn != conn);
        if self.locks.len() != held {
            self.announce_locks(Some(conn));
        }
        if let Some(peer) = self.peers.remove(&conn) {
            self.last_active = Some(Instant::now());
            let gone: Vec<u64> = self
                .calls
                .iter()
                .filter(|(_, c)| c.target == conn)
                .map(|(k, _)| *k)
                .collect();
            for k in gone {
                if let Some(c) = self.calls.remove(&k) {
                    let msg = format!("{} disconnected before answering", peer.name);
                    self.send(c.caller, error(&c.caller_id, ERR_GONE, &msg));
                }
            }
        }
        self.calls.retain(|_, c| c.caller != conn);
        // Its use of the local model's server ends here too.
        self.retired_leases.remove(&conn);
        if self.local.release(conn) {
            self.last_active = Some(Instant::now());
        }
        self.drop_claims(conn, None);
    }

    /// A session talking to the old port and key cannot use a replacement
    /// server. Retire its lease and notify only those affected.
    fn local_ended(&mut self, unexpected: bool) {
        let event = notification("local-ended", json!({ "unexpected": unexpected }));
        for conn in self.local.leases.keys() {
            self.retired_leases.insert(*conn);
            self.send(*conn, event.clone());
        }
        self.local = infer::Table::default();
        self.last_active = Some(Instant::now());
    }

    /// The connection `conn` is gone, or lets go of `only` (of everything
    /// without one): a session it owned is its heir's if it has one, and
    /// nobody's otherwise; one it was waiting for is no longer waited for.
    /// Returns how many claims and waits that ended.
    fn drop_claims(&mut self, conn: u64, only: Option<&str>) -> usize {
        let mut dropped = 0;
        let mut inherited = Vec::new();
        // A coordinator that is ending hands nothing over: the owners it is
        // closing the connections of are still running.
        let ending = self.stopping.is_some();
        self.claims.retain(|dir, claim| {
            if only.is_some_and(|o| o != dir) {
                return true;
            }
            if claim.heir.as_ref().is_some_and(|(heir, _)| *heir == conn) {
                claim.heir = None;
                dropped += 1;
            }
            if claim.conn != conn {
                return true;
            }
            dropped += 1;
            match claim.heir.take().filter(|_| !ending) {
                Some((heir, record)) => {
                    claim.conn = heir;
                    claim.record = record;
                    inherited.push((heir, dir.clone()));
                    true
                }
                None => false,
            }
        });
        for (heir, dir) in inherited {
            self.send(heir, notification("claimed", json!({ "dir": dir })));
        }
        if dropped > 0 {
            self.last_active = Some(Instant::now());
        }
        dropped
    }

    /// The claims as `claims` lists them: all, or the one on `dir`.
    fn claim_table(&self, dir: Option<&str>) -> Value {
        self.claims
            .iter()
            .filter(|(d, _)| dir.is_none_or(|only| only == d.as_str()))
            .map(|(d, c)| {
                json!({
                    "dir": d,
                    "owner": c.record,
                    "heir": c.heir.as_ref().map(|(_, record)| record),
                })
            })
            .collect()
    }

    /// The connection of the instance called `to` (a name or an id).
    fn resolve(&self, to: &str) -> Option<u64> {
        self.peers
            .iter()
            .find(|(_, p)| p.name == to || p.id == to)
            .map(|(c, _)| *c)
    }

    /// One lock as instances are told of it.
    fn lock_entry(&self, l: &Held) -> Value {
        let holder = self.peers.get(&l.conn);
        json!({
            "holder": holder.map(|p| p.name.as_str()),
            "holder_id": holder.map(|p| p.id.as_str()),
            "path": l.path.to_string_lossy(),
            "note": l.note,
            "since": l.since,
        })
    }

    /// The whole lock table.
    fn lock_table(&self) -> Value {
        self.locks.iter().map(|l| self.lock_entry(l)).collect()
    }

    /// Tell every instance (but `except`) that the lock table changed: each
    /// keeps a copy, so that checking it costs no request.
    fn announce_locks(&self, except: Option<u64>) {
        let line = notification("locks", json!({ "locks": self.lock_table() }));
        for conn in self.peers.keys().filter(|c| Some(**c) != except) {
            self.send(*conn, line.clone());
        }
    }

    /// `wanted`, or `wanted-2`, `wanted-3`, … if other instances hold it.
    fn unique_name(&self, wanted: &str, conn: u64) -> String {
        let taken = |n: &str| self.peers.iter().any(|(c, p)| *c != conn && p.name == n);
        if !taken(wanted) {
            return wanted.to_string();
        }
        (2..)
            .map(|i| format!("{wanted}-{i}"))
            .find(|n| !taken(n))
            .expect("some suffix is free")
    }
}

/// What a request gets back.
enum Reply {
    Now(Result<Value, (i64, String)>),
    /// Answer, then end the daemon for the given reason.
    ThenStop(Result<Value, (i64, String)>, String),
    /// Answered later (a forwarded `call`).
    Later,
}

fn fail(msg: impl Into<String>) -> Reply {
    Reply::Now(Err((-32000, msg.into())))
}

struct Daemon {
    /// Itself, for the threads it starts.
    me: Weak<Daemon>,
    state: Mutex<State>,
    dir: PathBuf,
    started: Instant,
    local_idle: Duration,
}

/// How the local model's server is brought up.
enum Bring {
    /// Find the one a coordinator before this one left running.
    Adopt,
    /// Start one from this program, brought up to date first if allowed.
    Start { bin: PathBuf, update: bool },
}

/// Be the coordinator for `cfg.dir` until it ends. Returns `Ok` at once if
/// another coordinator already serves the directory.
pub fn run(cfg: Config) -> Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&cfg.dir)
        .with_context(|| format!("creating {}", cfg.dir.display()))?;
    let socket = socket_path(&cfg.dir);

    // The lock makes us the only coordinator; it's released when `lock`
    // drops, or by the kernel if we die.
    let lock_path = cfg.dir.join("coordinator.lock");
    let lock = std::fs::File::create(&lock_path)
        .with_context(|| format!("opening {}", lock_path.display()))?;
    let waiting = Instant::now();
    while lock.try_lock().is_err() {
        if super::connect(&cfg.dir).is_ok() {
            return Ok(()); // someone else is serving
        }
        // Held but not serving: a coordinator on its way out (or in).
        if waiting.elapsed() > LOCK_WAIT {
            bail!("another coordinator holds {}", lock_path.display());
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    // Stale, since we hold the lock — and the sign of a coordinator that
    // ended with sessions claimed (or was killed): their owners are on
    // their way back, and are given a moment to say so.
    let follows = std::fs::remove_file(&socket).is_ok();
    let listener = {
        let (path, _handle) = super::reachable_socket(&cfg.dir)?;
        UnixListener::bind(path).with_context(|| format!("binding {}", socket.display()))?
    };
    let _ = std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600));
    log(&format!(
        "coordinator {VERSION} serving {}",
        socket.display()
    ));

    // A server the coordinator before this one left running is looked for
    // (it may still be starting): until that is settled, who asks waits.
    let adopting = infer::is_recorded(&cfg.dir);
    let daemon = Arc::new_cyclic(|me| Daemon {
        me: me.clone(),
        state: Mutex::new(State {
            last_active: Some(Instant::now()),
            settling: follows.then(|| Instant::now() + cfg.settle),
            local: infer::Table {
                phase: if adopting {
                    Phase::Starting
                } else {
                    Phase::Down
                },
                ..infer::Table::default()
            },
            ..State::default()
        }),
        dir: cfg.dir.clone(),
        started: Instant::now(),
        local_idle: cfg.local_idle,
    });
    if adopting {
        let d = Arc::clone(&daemon);
        std::thread::spawn(move || d.bring_up(Bring::Adopt));
    }

    let ticker = Arc::clone(&daemon);
    let (idle, watch) = (cfg.idle, cfg.watch_exe.then(ExeWatch::new).flatten());
    std::thread::spawn(move || ticker.housekeeping(idle, watch));

    let mut next_conn = 0u64;
    // Looked at between connections rather than woken by one: a daemon whose
    // socket file is gone (its directory removed) cannot be connected to,
    // and would otherwise wait here for good.
    let _ = listener.set_nonblocking(true);
    loop {
        if daemon.lock().stopping.is_some() {
            break;
        }
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(ACCEPT_POLL);
                continue;
            }
            Err(_) => continue,
        };
        // Where a connection takes after its listener.
        let _ = stream.set_nonblocking(false);
        next_conn += 1;
        let (d, conn) = (Arc::clone(&daemon), next_conn);
        std::thread::spawn(move || d.serve(conn, stream));
    }
    // Nobody is answered from here on: better refused than kept waiting.
    drop(listener);

    // Tell everyone, close every connection, and give the writers a moment
    // to get that out before the process ends. The socket is left behind
    // when sessions are claimed, for the next coordinator to know of them.
    let unused = {
        let mut st = daemon.lock();
        if st.claims.is_empty() {
            let _ = std::fs::remove_file(&socket);
        }
        let reason = st.stopping.clone().unwrap_or_default();
        log(&format!("coordinator stopping: {reason}"));
        // The local model's server stays for those that use it, who will
        // bring the next coordinator to it. With nobody using it there may
        // be no next coordinator: it is stopped here.
        let unused = match &st.local.phase {
            Phase::Up(server) if st.local.leases.is_empty() => Some(server.clone()),
            _ => None,
        };
        let bye = notification("shutdown", json!({ "reason": reason }));
        let conns: Vec<u64> = st.conns.keys().copied().collect();
        for conn in conns {
            st.send(conn, bye.clone());
            st.drop_conn(conn);
        }
        unused
    };
    std::thread::sleep(Duration::from_millis(100));
    if let Some(server) = unused {
        log("stopping the local model's server: nobody is using it");
        infer::end(&cfg.dir, &server);
    }
    drop(lock);
    Ok(())
}

impl Daemon {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Begin ending the daemon (idempotent).
    fn stop(&self, reason: &str) {
        {
            let mut st = self.lock();
            if st.stopping.is_some() {
                return;
            }
            st.stopping = Some(reason.to_string());
        }
    }

    /// Bring the local model's server up, on a thread of its own: starting
    /// one takes seconds, and minutes when oxinfer is updated first.
    fn bring_up(&self, how: Bring) {
        let found = match how {
            Bring::Adopt => Ok(infer::adopt(&self.dir)),
            Bring::Start { bin, update } => {
                infer::start(&self.dir, &bin, update, &|line| log(line)).map(Some)
            }
        };
        let mut st = self.lock();
        st.local.unused_since = Instant::now();
        st.last_active = Some(Instant::now());
        st.local.phase = match found {
            Ok(Some(server)) => {
                log(&format!(
                    "local model server: oxinfer {} (pid {}) on 127.0.0.1:{}",
                    server.version, server.pid, server.port
                ));
                Phase::Up(server)
            }
            Ok(None) => Phase::Down,
            Err(e) => {
                log(&format!("local model server: {e:#}"));
                Phase::Failed(format!("{e:#}"), Instant::now())
            }
        };
    }

    /// `local`: the server, for a connection that uses it from now on.
    fn local(&self, st: &mut State, conn: u64, p: &Value) -> Reply {
        if let Some(refusal) = admit(p) {
            return refusal;
        }
        // A stop can arrive between a "starting" reply and the poll
        // that would have seen "up". That poll must not restart the server.
        // An explicit /local gets a fresh connection.
        if st.retired_leases.contains(&conn) {
            return fail(
                "the local model server stopped while connecting. Run /local to reconnect",
            );
        }
        match &st.local.phase {
            Phase::Failed(why, at) if at.elapsed() < infer::FAILED_KEEP => {
                return fail(why.clone());
            }
            _ => {}
        }
        if p["lease"] != false {
            // The management API can cancel a load. Don't start another
            // lease between deciding a model is unused and unloading it.
            if st.local.unloading {
                return Reply::Now(Ok(json!({ "state": "starting" })));
            }
            st.local.leases.entry(conn).or_default();
            st.local.unused_since = Instant::now();
        }
        if matches!(st.local.phase, Phase::Down | Phase::Failed(..)) && p["start"] != false {
            let Some(bin) = p["bin"]
                .as_str()
                .map(PathBuf::from)
                .filter(|b| b.is_absolute())
            else {
                st.local.leases.remove(&conn);
                return fail("local: 'bin' must be an absolute path");
            };
            let Some(me) = self.me.upgrade() else {
                return fail("the coordinator is ending");
            };
            st.local.phase = Phase::Starting;
            let update = p["update"] == true;
            std::thread::spawn(move || me.bring_up(Bring::Start { bin, update }));
        }
        Reply::Now(Ok(st.local.describe(true)))
    }

    /// What the local model's server needs looked at now and then: whether
    /// anybody still uses it, and (`look`) whether it is still there.
    fn local_upkeep(&self, look: bool) {
        let mut st = self.lock();
        let Phase::Up(server) = &st.local.phase else {
            return;
        };
        let server = server.clone();
        if !st.local.leases.is_empty() {
            st.local.unused_since = Instant::now();
        } else if st.local.unused_since.elapsed() >= self.local_idle {
            st.local.phase = Phase::Down;
            st.last_active = Some(Instant::now());
            drop(st);
            log("stopping the local model's server: nobody is using it");
            infer::end(&self.dir, &server);
            return;
        }
        let pending = !st.local.unused_models.is_empty();
        drop(st);
        if look && !server.running() {
            let mut st = self.lock();
            if matches!(&st.local.phase, Phase::Up(now) if *now == server) {
                st.local_ended(true);
                drop(st);
                log("the local model's server ended on its own");
                infer::end(&self.dir, &server);
            }
            return;
        }
        if !pending {
            return;
        }

        // Don't hold the coordinator lock or its timer while oxinfer
        // answers. On adoption give returning leases time to reconnect.
        let mut st = self.lock();
        if matches!(&st.local.phase, Phase::Up(now) if *now == server)
            && st.settling.is_none_or(|until| Instant::now() >= until)
            && let Some(me) = self.me.upgrade()
            && let Some(id) = st.local.next_unused()
        {
            std::thread::spawn(move || {
                if server.running()
                    && let Err(e) = crate::local::unload_idle(server.port, &server.key, &id)
                {
                    log(&format!("leaving local model {id} to oxinfer: {e:#}"));
                }
                let mut st = me.lock();
                if matches!(&st.local.phase, Phase::Up(now) if *now == server) {
                    st.local.unloading = false;
                }
            });
        }
    }

    fn housekeeping(&self, idle: Duration, mut watch: Option<ExeWatch>) {
        let mut last_exe_check = Instant::now();
        loop {
            std::thread::sleep(TICK);
            let now = Instant::now();
            let mut st = self.lock();
            if st.stopping.is_some() {
                return;
            }
            let late: Vec<u64> = st
                .calls
                .iter()
                .filter(|(_, c)| c.deadline <= now)
                .map(|(k, _)| *k)
                .collect();
            for k in late {
                if let Some(c) = st.calls.remove(&k) {
                    st.send(c.caller, error(&c.caller_id, ERR_TIMEOUT, "call timed out"));
                }
            }
            let idle_out = st.peers.is_empty()
                && st.claims.is_empty()
                && st.local.idle()
                && st
                    .last_active
                    .is_some_and(|t| now.duration_since(t) >= idle);
            drop(st);
            if idle_out {
                return self.stop("idle");
            }
            if !super::socket_path(&self.dir).exists() {
                return self.stop("its socket is gone");
            }
            let look = last_exe_check.elapsed() >= EXE_CHECK;
            self.local_upkeep(look);
            if look {
                last_exe_check = now;
                if watch.as_mut().is_some_and(|w| w.changed()) {
                    return self.stop("executable replaced");
                }
            }
        }
    }

    /// One connection, start to finish.
    fn serve(&self, conn: u64, stream: UnixStream) {
        let (tx, rx) = mpsc::channel::<Out>();
        let Ok(mut out) = stream.try_clone() else {
            return;
        };
        let _ = out.set_write_timeout(Some(WRITE_TIMEOUT));
        std::thread::spawn(move || {
            for item in rx {
                let Out::Line(line) = item else { break };
                if out
                    .write_all(line.as_bytes())
                    .and_then(|()| out.write_all(b"\n"))
                    .is_err()
                {
                    break;
                }
            }
            // Also wakes the reader below.
            let _ = out.shutdown(std::net::Shutdown::Both);
        });
        self.lock().conns.insert(conn, tx);

        for line in BufReader::new(stream).lines() {
            let Ok(line) = line else { break };
            if let Ok(msg) = serde_json::from_str::<Value>(&line) {
                self.incoming(conn, &msg);
            }
        }
        self.lock().drop_conn(conn);
    }

    fn incoming(&self, conn: u64, msg: &Value) {
        let id = msg.get("id").filter(|v| !v.is_null());
        let Some(method) = msg["method"].as_str() else {
            // No method: an answer to a call we forwarded to this peer.
            if let Some(k) = id.and_then(Value::as_u64) {
                let mut st = self.lock();
                if st.calls.get(&k).is_some_and(|c| c.target == conn)
                    && let Some(c) = st.calls.remove(&k)
                {
                    let mut reply = json!({ "jsonrpc": "2.0", "id": c.caller_id });
                    match msg.get("error") {
                        Some(e) => reply["error"] = e.clone(),
                        None => reply["result"] = msg["result"].clone(),
                    }
                    st.send(c.caller, reply.to_string());
                }
            }
            return;
        };
        // The answer is queued under the lock the request ran under. Were it
        // released in between, another connection's `send` could put a
        // `message` for an instance that has just registered in front of
        // its `hello` answer — and the instance, which takes the first line
        // it reads for that answer, would lose the message.
        let mut st = self.lock();
        let reply = self.request(&mut st, conn, id, method, &msg["params"]);
        let (result, stop) = match reply {
            Reply::Later => return,
            Reply::Now(r) => (r, None),
            Reply::ThenStop(r, why) => (r, Some(why)),
        };
        if let Some(id) = id {
            let line = match result {
                Ok(v) => json!({ "jsonrpc": "2.0", "id": id, "result": v }).to_string(),
                Err((code, m)) => error(id, code, &m),
            };
            st.send(conn, line);
        }
        drop(st);
        if let Some(why) = stop {
            self.stop(&why);
        }
    }

    fn request(
        &self,
        st: &mut State,
        conn: u64,
        id: Option<&Value>,
        method: &str,
        p: &Value,
    ) -> Reply {
        // Open to any connection — `atelier coordinator status|stop` never
        // registers as an instance.
        match method {
            "status" => {
                return Reply::Now(Ok(json!({
                    "version": VERSION,
                    "proto": PROTO,
                    "pid": std::process::id(),
                    "uptime_secs": self.started.elapsed().as_secs(),
                    "instances": st.peers.len(),
                    "sessions": st.claims.len(),
                    "local": st.local.describe(false),
                })));
            }
            "list" => {
                let mut all: Vec<(&u64, &Peer)> = st.peers.iter().collect();
                all.sort_by_key(|(c, _)| **c);
                let instances: Vec<Value> = all
                    .into_iter()
                    .map(|(c, p)| {
                        let mut v = p.describe();
                        v["you"] = (*c == conn).into();
                        v
                    })
                    .collect();
                let mut result = json!({ "instances": instances });
                // Manager needs both views from the same moment. A session
                // can be claimed before its owner joins as an instance.
                if p["claims"] == true {
                    result["claims"] = st.claim_table(None);
                }
                return Reply::Now(Ok(result));
            }
            "shutdown" => return Reply::ThenStop(Ok(json!({})), "requested".into()),
            "hello" => return hello(st, conn, p),
            // The sessions owned (see `super::claims`): asked for by runs
            // that are not instances, or not yet.
            "claims" => {
                let table = st.claim_table(p["dir"].as_str());
                return Reply::Now(Ok(json!({ "claims": table })));
            }
            "claim" => return claim(st, conn, p),
            // The local model's server (see `super::infer`).
            "local" => return self.local(st, conn, p),
            "local-model" => {
                let Some(model) = st.local.leases.get_mut(&conn) else {
                    return fail("local-model: no lease");
                };
                let Some(id) = p["id"].as_str().filter(|id| !id.is_empty()) else {
                    return fail("local-model: an id is required");
                };
                st.local.unused_models.remove(id);
                *model = Some(id.to_string());
                return Reply::Now(Ok(json!({})));
            }
            "local-status" => return Reply::Now(Ok(st.local.describe(true))),
            "local-stop" => {
                let Phase::Up(server) = &st.local.phase else {
                    // (One that is starting is left to: somebody waits for it.)
                    return Reply::Now(Ok(json!({ "stopped": false })));
                };
                let (dir, server) = (self.dir.clone(), server.clone());
                st.local_ended(false);
                log("stopping the local model's server: asked to");
                std::thread::spawn(move || infer::end(&dir, &server));
                return Reply::Now(Ok(json!({ "stopped": true })));
            }
            "unclaim" => {
                let released = st.drop_claims(conn, p["dir"].as_str());
                return Reply::Now(Ok(json!({ "released": released })));
            }
            _ => {}
        }

        if !st.peers.contains_key(&conn) {
            return fail(format!("{method}: say hello first"));
        }
        let text = |key: &str| p[key].as_str().filter(|s| !s.is_empty());
        match method {
            "update" => {
                let me = st.peers.get_mut(&conn).expect("checked above");
                for key in ["status", "model", "cwd"] {
                    if let Some(v) = p.get(key) {
                        me.info.insert(key.into(), v.clone());
                    }
                }
                Reply::Now(Ok(json!({})))
            }
            "send" => {
                let (Some(to), Some(body)) = (text("to"), p["body"].as_str()) else {
                    return fail("send: 'to' and 'body' are required");
                };
                let from = st.peers[&conn].from();
                let (targets, broadcast) = if to == "*" {
                    (
                        st.peers.keys().copied().filter(|c| *c != conn).collect(),
                        true,
                    )
                } else {
                    match st.resolve(to) {
                        Some(c) => (vec![c], false),
                        None => return fail(format!("no instance named '{to}'")),
                    }
                };
                let line = notification(
                    "message",
                    json!({
                        "from": from,
                        "body": body,
                        "broadcast": broadcast,
                        "wake_depth": p["wake_depth"],
                        "at": now(),
                    }),
                );
                let delivered = targets
                    .into_iter()
                    .filter(|c| st.send(*c, line.clone()))
                    .count();
                Reply::Now(Ok(json!({ "delivered": delivered })))
            }
            "subscribe" | "unsubscribe" => {
                let Some(topic) = text("topic") else {
                    return fail(format!("{method}: 'topic' is required"));
                };
                let me = st.peers.get_mut(&conn).expect("checked above");
                if method == "subscribe" {
                    me.topics.insert(topic.to_string());
                } else {
                    me.topics.remove(topic);
                }
                Reply::Now(Ok(json!({ "topics": me.topics })))
            }
            "publish" => {
                let (Some(topic), Some(body)) = (text("topic"), p["body"].as_str()) else {
                    return fail("publish: 'topic' and 'body' are required");
                };
                let line = notification(
                    "message",
                    json!({
                        "from": st.peers[&conn].from(),
                        "topic": topic,
                        "body": body,
                        "wake_depth": p["wake_depth"],
                        "at": now(),
                    }),
                );
                let targets: Vec<u64> = st
                    .peers
                    .iter()
                    .filter(|(c, peer)| **c != conn && peer.topics.contains(topic))
                    .map(|(c, _)| *c)
                    .collect();
                let delivered = targets
                    .into_iter()
                    .filter(|c| st.send(*c, line.clone()))
                    .count();
                Reply::Now(Ok(json!({ "delivered": delivered })))
            }
            "lock" => {
                let Some(path) = text("path").map(PathBuf::from).filter(|p| p.is_absolute()) else {
                    return fail("lock: 'path' must be an absolute path");
                };
                // Advisory: somebody else's lock on the path, around it or
                // inside it is reported, and that is all that happens.
                let theirs: Vec<Value> = st
                    .locks
                    .iter()
                    .filter(|l| l.conn != conn && super::locks::overlaps(&l.path, &path))
                    .map(|l| st.lock_entry(l))
                    .collect();
                if !theirs.is_empty() {
                    return Reply::Now(Ok(json!({ "acquired": false, "held_by": theirs })));
                }
                let note = p["note"].as_str().unwrap_or_default().to_string();
                let since = match st
                    .locks
                    .iter_mut()
                    .find(|l| l.conn == conn && l.path == path)
                {
                    // Acquired again: a new note for the same lock.
                    Some(mine) => {
                        mine.note = note;
                        mine.since
                    }
                    None => {
                        let since = now();
                        st.locks.push(Held {
                            conn,
                            path,
                            note,
                            since,
                        });
                        since
                    }
                };
                st.announce_locks(None);
                Reply::Now(Ok(json!({ "acquired": true, "since": since })))
            }
            "unlock" => {
                // One path, or with none, everything the caller holds.
                let path = text("path").map(PathBuf::from);
                let held = st.locks.len();
                st.locks
                    .retain(|l| l.conn != conn || path.as_ref().is_some_and(|p| *p != l.path));
                let released = held - st.locks.len();
                if released > 0 {
                    st.announce_locks(None);
                }
                Reply::Now(Ok(json!({ "released": released })))
            }
            "locks" => Reply::Now(Ok(json!({ "locks": st.lock_table() }))),
            "call" => {
                let (Some(to), Some(inner)) = (text("to"), text("method")) else {
                    return fail("call: 'to' and 'method' are required");
                };
                let Some(target) = st.resolve(to) else {
                    return fail(format!("no instance named '{to}'"));
                };
                // Without an id nobody waits for the answer; forward anyway.
                let timeout = p["timeout_ms"]
                    .as_u64()
                    .map_or(CALL_TIMEOUT, Duration::from_millis)
                    .min(CALL_TIMEOUT_MAX);
                st.next_call += 1;
                let k = st.next_call;
                let line = json!({
                    "jsonrpc": "2.0",
                    "id": k,
                    "method": "call",
                    "params": {
                        "from": st.peers[&conn].from(),
                        "method": inner,
                        "params": p["params"],
                    },
                })
                .to_string();
                if !st.send(target, line) {
                    return fail(format!("'{to}' is not reachable"));
                }
                if let Some(id) = id {
                    st.calls.insert(
                        k,
                        Call {
                            caller: conn,
                            caller_id: id.clone(),
                            target,
                            deadline: Instant::now() + timeout,
                        },
                    );
                }
                Reply::Later
            }
            other => Reply::Now(Err((-32601, format!("method not found: {other}")))),
        }
    }
}

/// Turn away a caller this coordinator cannot serve: one that is newer
/// (and then end, for a newer coordinator to start), or one that speaks an
/// older protocol.
fn admit(p: &Value) -> Option<Reply> {
    let version = p["version"].as_str().unwrap_or_default();
    let proto = p["proto"].as_u64().unwrap_or(0);
    let newer = matches!(
        (parse_version(version), parse_version(VERSION)),
        (Some(theirs), Some(ours)) if theirs > ours
    );
    if newer || proto > PROTO {
        let why = format!("superseded by atelier {version}");
        let msg = format!("coordinator {VERSION} is older than atelier {version}; restarting");
        return Some(Reply::ThenStop(Err((ERR_SUPERSEDED, msg)), why));
    }
    if proto != PROTO {
        let msg = format!(
            "atelier {version} speaks coordinator protocol {proto}, but coordinator {VERSION} \
             is running (protocol {PROTO}); update this atelier"
        );
        return Some(Reply::Now(Err((ERR_INCOMPATIBLE, msg))));
    }
    None
}

/// Claim the session of a project directory for the connection, which
/// need not be an instance's (see [`super::claims`]).
fn claim(st: &mut State, conn: u64, p: &Value) -> Reply {
    if let Some(refusal) = admit(p) {
        return refusal;
    }
    let Some(dir) = p["dir"].as_str().filter(|d| Path::new(d).is_absolute()) else {
        return fail("claim: 'dir' must be an absolute path");
    };
    if !p["record"].is_object() {
        return fail("claim: 'record' is required");
    }
    let record = p["record"].clone();
    let Some(held) = st.claims.get_mut(dir) else {
        // Nobody's — unless this coordinator has only just replaced another
        // and the owner it had is still to say so (`again`).
        let left = st
            .settling
            .and_then(|until| until.checked_duration_since(Instant::now()));
        if let Some(left) = left.filter(|_| p["again"] != true) {
            let ms = left.as_millis().max(1) as u64;
            return Reply::Now(Ok(json!({ "claimed": false, "settling_ms": ms })));
        }
        let heir = None;
        st.claims
            .insert(dir.to_string(), Claim { conn, record, heir });
        return Reply::Now(Ok(json!({ "claimed": true })));
    };
    if held.conn == conn {
        // Claimed again: the same owner, as it describes itself now.
        held.record = record;
        return Reply::Now(Ok(json!({ "claimed": true })));
    }
    // Somebody else's. One that is taking it over waits for it: it is the
    // owner the moment the owner's connection ends, and nobody gets in
    // between. There is one such place.
    if p["wait"] == true && held.heir.is_none() {
        held.heir = Some((conn, record));
    }
    let waiting = held.heir.as_ref().is_some_and(|(heir, _)| *heir == conn);
    Reply::Now(Ok(json!({
        "claimed": false,
        "owner": held.record,
        "heir": held.heir.as_ref().map(|(_, record)| record),
        "waiting": waiting,
    })))
}

/// Register (or re-register) the connection as an instance.
fn hello(st: &mut State, conn: u64, p: &Value) -> Reply {
    if let Some(refusal) = admit(p) {
        return refusal;
    }
    let Some(id) = p["id"].as_str().filter(|s| !s.is_empty()) else {
        return fail("hello: 'id' is required");
    };
    // The same instance on an older connection we haven't seen close yet.
    let stale: Vec<u64> = st
        .peers
        .iter()
        .filter(|(c, peer)| **c != conn && peer.id == id)
        .map(|(c, _)| *c)
        .collect();
    for c in stale {
        st.drop_conn(c);
    }
    let name = st.unique_name(&sanitize(p["name"].as_str().unwrap_or_default()), conn);
    let mut info = Map::new();
    for key in ["pid", "cwd", "model", "status", "version", "parent"] {
        if let Some(v) = p.get(key) {
            info.insert(key.into(), v.clone());
        }
    }
    let topics = p["topics"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    st.peers.insert(
        conn,
        Peer {
            id: id.to_string(),
            name: name.clone(),
            info,
            topics,
            since: now(),
        },
    );
    // The locks it held under the coordinator before this one. They were
    // granted then, so they are taken as they are: should another instance
    // have got in first with an overlapping one, both stand — the table is
    // advice, and each of the two can see the other.
    let before = st.locks.len();
    for l in p["locks"].as_array().into_iter().flatten() {
        let Some(path) = l["path"].as_str().map(PathBuf::from) else {
            continue;
        };
        if path.is_absolute() && !st.locks.iter().any(|h| h.conn == conn && h.path == path) {
            st.locks.push(Held {
                conn,
                path,
                note: l["note"].as_str().unwrap_or_default().to_string(),
                since: l["since"].as_u64().unwrap_or_else(now),
            });
        }
    }
    if st.locks.len() != before {
        st.announce_locks(Some(conn));
    }
    Reply::Now(Ok(json!({
        "id": id,
        "name": name,
        "coordinator": { "version": VERSION, "pid": std::process::id(), "proto": PROTO },
        "locks": st.lock_table(),
    })))
}

/// A name instances can type: letters, digits, `-`, `_`, `.`; never empty,
/// and never something `send` would read as an address form (`*`, `#topic`).
fn sanitize(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .take(40)
        .collect();
    if s.is_empty() { "atelier".into() } else { s }
}

fn notification(method: &str, params: Value) -> String {
    json!({ "jsonrpc": "2.0", "method": method, "params": params }).to_string()
}

fn error(id: &Value, code: i64, message: &str) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }).to_string()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// To stderr, which whoever launched the daemon points at its log file.
fn log(msg: &str) {
    eprintln!("[{}] {msg}", now());
}

/// Notices the daemon's executable being replaced on disk.
struct ExeWatch {
    path: PathBuf,
    stamp: (u64, u64, i64),
}

impl ExeWatch {
    fn new() -> Option<Self> {
        let path = crate::app::helper_exe().ok()?;
        let stamp = Self::stamp(&path)?;
        Some(Self { path, stamp })
    }

    fn stamp(path: &Path) -> Option<(u64, u64, i64)> {
        let m = std::fs::metadata(path).ok()?;
        Some((m.ino(), m.len(), m.mtime()))
    }

    /// A missing file is a replacement in progress, not yet a change.
    fn changed(&mut self) -> bool {
        Self::stamp(&self.path).is_some_and(|s| s != self.stamp)
    }
}
