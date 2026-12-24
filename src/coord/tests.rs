//! Coordinator and clients together, over a real socket in a temp dir. The
//! daemon runs on a thread here; launching it as a process is covered by
//! `tests/coordinator.rs`.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::ask::Outcome;
use super::claims::{self, Answer, How, Link};
use super::client::{self, Client, Options};
use super::infer;
use super::{Message, daemon, socket_path};

/// A private directory for one test, removed on drop.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        // Short: the coordinator's socket is bound in it, by its path.
        let dir = crate::testdir::root().join(format!("coord-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn spawn_daemon(dir: &Path, idle: Duration) -> JoinHandle<()> {
    spawn_settling(dir, idle, Duration::ZERO)
}

/// A daemon that, if it follows another, keeps unclaimed sessions from
/// newcomers for `settle`.
fn spawn_settling(dir: &Path, idle: Duration, settle: Duration) -> JoinHandle<()> {
    let cfg = daemon::Config {
        dir: dir.to_path_buf(),
        idle,
        watch_exe: false,
        settle,
        local_idle: Duration::from_secs(60),
    };
    let handle = std::thread::spawn(move || daemon::run(cfg).expect("daemon"));
    wait_for("the socket", || super::connect(dir).is_ok());
    handle
}

fn client(dir: &Path, name: &str) -> Arc<Client> {
    Client::start(Options {
        dir: dir.to_path_buf(),
        exe: None,
        name: name.into(),
        cwd: format!("/work/{name}"),
        model: "mock".into(),
        parent: None,
    })
}

#[test]
fn a_turn_started_during_hello_is_announced_on_connect() {
    let dir = Dir::new("during-hello");
    std::fs::create_dir_all(&dir.0).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(socket_path(&dir.0)).unwrap();
    let parent = client(&dir.0, "proj");
    let (stream, _) = listener.accept().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut lines = BufReader::new(&stream).lines();
    let mut next = || serde_json::from_str::<Value>(&lines.next().unwrap().unwrap()).unwrap();
    let hello = next();
    assert_eq!(hello["method"], "hello");
    assert_eq!(hello["params"]["status"], "idle");

    // Neither change can reach the coordinator until it acknowledges hello.
    parent.update("working", "mock");
    parent.update("working", "other");
    let reply = json!({"jsonrpc": "2.0", "id": hello["id"], "result": {}});
    writeln!(&stream, "{reply}").unwrap();
    assert!(parent.connected());
    let update = next();
    assert_eq!(update["method"], "update");
    assert_eq!(
        update["params"],
        json!({"status": "working", "model": "other"})
    );
    parent.stop();
}

/// An instance that is the subagent of another says so, and `list` — the
/// `peers` tool, `/peers` — shows it.
#[test]
fn a_subagents_instance_is_listed_under_its_parent() {
    let dir = Dir::new("parent");
    let _daemon = spawn_daemon(&dir.0, Duration::from_secs(60));
    let parent = client(&dir.0, "proj");
    wait_for("the parent", || parent.list().is_ok());
    let child = Client::start(Options {
        dir: dir.0.clone(),
        exe: None,
        name: "proj.explore".into(),
        cwd: "/work/proj".into(),
        model: "mock".into(),
        parent: Some("proj".into()),
    });
    wait_for("the child", || child.list().is_ok());
    assert!(parent.connected() && child.dir() == dir.0);

    let list = parent.list().unwrap();
    let lines = super::tools::render_instances(&list);
    assert!(
        lines.contains(&"proj (you) — idle, mock, in /work/proj".to_string()),
        "{lines:?}"
    );
    assert!(
        lines.contains(&"proj.explore — idle, mock, in /work/proj, subagent of proj".to_string()),
        "{lines:?}"
    );
    // It is reached by its id as well as by its name.
    assert_eq!(
        parent
            .call(&child.id(), "ping", json!({}), Duration::from_secs(5))
            .unwrap(),
        json!("pong")
    );
    client::control(&dir.0, "shutdown").unwrap();
}

fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The next message `c` receives.
fn next_message(c: &Client) -> Message {
    let mut got = Vec::new();
    wait_for("a message", || {
        got = c.take_messages();
        !got.is_empty()
    });
    assert_eq!(got.len(), 1, "{got:?}");
    got.remove(0)
}

fn names(c: &Client) -> Vec<String> {
    let list = c.list().expect("list");
    list["instances"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["name"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn instances_see_and_message_each_other() {
    let dir = Dir::new("msg");
    let daemon = spawn_daemon(&dir.0, Duration::from_secs(60));
    let (a, b, c) = (
        client(&dir.0, "proj"),
        client(&dir.0, "proj"),
        client(&dir.0, "o ther"),
    );
    wait_for("three instances", || names(&a).len() == 3);
    // Listed is not yet "has read its own name": wait for each to be linked.
    wait_for("b and c linked", || b.list().is_ok() && c.list().is_ok());

    // Names are made unique and typeable; each instance knows its own.
    let mut all = names(&a);
    all.sort();
    assert_eq!(all, ["o-ther", "proj", "proj-2"]);
    assert_ne!(a.name(), b.name());
    let list = a.list().unwrap();
    let me: Vec<&Value> = list["instances"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["you"] == true)
        .collect();
    assert_eq!(me.len(), 1);
    assert_eq!(me[0]["name"], a.name().as_str());
    assert_eq!(me[0]["cwd"], "/work/proj");
    assert_eq!(me[0]["status"], "idle");

    // Direct.
    assert_eq!(a.send(&b.name(), "hello b").unwrap(), 1);
    let m = next_message(&b);
    assert_eq!(
        (m.from.as_str(), m.body.as_str()),
        (a.name().as_str(), "hello b")
    );
    assert!(!m.broadcast && m.topic.is_none());
    assert!(
        a.send("nobody", "x")
            .unwrap_err()
            .to_string()
            .contains("no instance named")
    );

    // Broadcast reaches everyone but the sender.
    assert_eq!(c.send("*", "to all").unwrap(), 2);
    assert!(next_message(&a).broadcast);
    assert_eq!(next_message(&b).body, "to all");
    assert!(c.take_messages().is_empty());

    // Topics reach subscribers only, and not the publisher.
    a.subscribe("build", true).unwrap();
    c.subscribe("#build", true).unwrap();
    assert_eq!(c.send("#build", "green").unwrap(), 1);
    let m = next_message(&a);
    assert_eq!(m.topic.as_deref(), Some("build"));
    assert_eq!(m.scope(), " (#build)");
    assert!(b.take_messages().is_empty());
    a.subscribe("build", false).unwrap();
    assert_eq!(c.send("#build", "red").unwrap(), 0);

    // Status changes show up for the others.
    b.update("working", "big-model");
    wait_for("b's status", || {
        let list = a.list().unwrap();
        list["instances"].as_array().unwrap().iter().any(|i| {
            i["name"] == b.name().as_str() && i["status"] == "working" && i["model"] == "big-model"
        })
    });

    // An instance that leaves is gone from the list.
    c.stop();
    wait_for("c to leave", || names(&a).len() == 2);

    client::control(&dir.0, "shutdown").unwrap();
    daemon.join().unwrap();
    assert!(!socket_path(&dir.0).exists());
}

#[test]
fn instances_call_each_other() {
    let dir = Dir::new("call");
    let _daemon = spawn_daemon(&dir.0, Duration::from_secs(60));
    let (a, b) = (client(&dir.0, "a"), client(&dir.0, "b"));
    wait_for("both", || names(&a).len() == 2);
    b.handle("add", |p| match (p["x"].as_i64(), p["y"].as_i64()) {
        (Some(x), Some(y)) => Ok(json!(x + y)),
        _ => Err("x and y, please".into()),
    });
    b.handle("sleep", |_| {
        std::thread::sleep(Duration::from_millis(600));
        Ok(json!(null))
    });
    let t = Duration::from_secs(5);

    assert_eq!(a.call("b", "ping", json!({}), t).unwrap(), "pong");
    assert_eq!(a.call("b", "info", json!({}), t).unwrap()["cwd"], "/work/b");
    assert_eq!(a.call("b", "add", json!({"x": 2, "y": 3}), t).unwrap(), 5);
    let err = |r: anyhow::Result<Value>| r.unwrap_err().to_string();
    assert!(err(a.call("b", "add", json!({}), t)).contains("x and y"));
    assert!(err(a.call("b", "nope", json!({}), t)).contains("not something"));
    assert!(err(a.call("z", "ping", json!({}), t)).contains("no instance named"));
    // The coordinator gives up on a target that takes too long.
    let slow = a.call("b", "sleep", json!({}), Duration::from_millis(100));
    assert!(err(slow).contains("timed out"));

    // A target that goes away mid-call fails the call rather than hanging it.
    let (a2, b2) = (Arc::clone(&a), Arc::clone(&b));
    b.handle("vanish", move |_| {
        b2.stop();
        std::thread::sleep(Duration::from_millis(300));
        Ok(json!(null))
    });
    assert!(err(a2.call("b", "vanish", json!({}), t)).contains("disconnected"));
    client::control(&dir.0, "shutdown").unwrap();
}

#[test]
fn instances_rejoin_a_new_coordinator() {
    let dir = Dir::new("rejoin");
    let first = spawn_daemon(&dir.0, Duration::from_secs(60));
    let (a, b) = (client(&dir.0, "same"), client(&dir.0, "same"));
    wait_for("both", || names(&a).len() == 2);
    // The coordinator lists an instance a moment before the instance itself
    // has read which name it was given.
    wait_for("b to know its name", || b.list().is_ok());
    let (a_name, b_name) = (a.name(), b.name());
    assert_ne!(a_name, b_name);
    b.subscribe("news", true).unwrap();

    // The coordinator goes away: requests fail, saying why.
    client::control(&dir.0, "shutdown").unwrap();
    first.join().unwrap();
    wait_for("a to notice", || a.link_status().contains("not connected"));
    assert!(a.list().unwrap_err().to_string().contains("not connected"));

    // A new one appears: both come back as who they were, subscriptions
    // included, without being told.
    let second = spawn_daemon(&dir.0, Duration::from_secs(60));
    wait_for("both again", || {
        a.list()
            .is_ok_and(|l| l["instances"].as_array().unwrap().len() == 2)
    });
    wait_for("b linked again", || b.list().is_ok());
    assert_eq!((a.name(), b.name()), (a_name, b_name.clone()));
    assert_eq!(a.send("#news", "back").unwrap(), 1);
    assert_eq!(next_message(&b).body, "back");
    assert_eq!(a.send(&b_name, "direct").unwrap(), 1);
    assert_eq!(next_message(&b).body, "direct");

    client::control(&dir.0, "shutdown").unwrap();
    second.join().unwrap();
}

/// The question `c` was just asked.
fn next_question(c: &Client) -> (String, Message) {
    let m = next_message(c);
    (m.question.clone().expect("a question"), m)
}

#[test]
fn a_question_is_answered_later_by_whoever_holds_it() {
    let dir = Dir::new("ask");
    let _daemon = spawn_daemon(&dir.0, Duration::from_secs(60));
    let (a, b) = (client(&dir.0, "a"), client(&dir.0, "b"));
    wait_for("both linked", || a.list().is_ok() && b.list().is_ok());
    let t = Duration::from_secs(30);

    // The asker blocks; the question sits in the target's inbox, and the
    // target's reader thread is free meanwhile (it answers a `ping`).
    let asker = {
        let a = Arc::clone(&a);
        std::thread::spawn(move || a.ask("b", "which port does it listen on?", t))
    };
    let (id, m) = next_question(&b);
    assert_eq!(
        (m.from.as_str(), m.cwd.as_str(), m.body.as_str()),
        ("a", "/work/a", "which port does it listen on?")
    );
    assert_eq!(id, "q1");
    assert!(b.question_open(&id));
    assert_eq!(a.call("b", "ping", json!({}), t).unwrap(), "pong");
    assert!(!asker.is_finished());

    assert_eq!(b.answer_question(&id, "8080").unwrap(), "a");
    assert_eq!(
        asker.join().unwrap().unwrap(),
        Outcome::Answered("8080".into())
    );
    // Once only.
    assert!(!b.question_open(&id));
    let again = b.answer_question(&id, "8081").unwrap_err().to_string();
    assert!(again.contains("no open question 'q1'"), "{again}");

    // Nobody by that name: the question could not be asked at all.
    let nobody = a.ask("z", "hello?", t).unwrap_err().to_string();
    assert!(nobody.contains("no instance named"), "{nobody}");
    client::control(&dir.0, "shutdown").unwrap();
}

#[test]
fn an_unanswered_question_says_why() {
    let dir = Dir::new("noanswer");
    let _daemon = spawn_daemon(&dir.0, Duration::from_secs(60));
    let (a, b) = (client(&dir.0, "a"), client(&dir.0, "b"));
    wait_for("both linked", || a.list().is_ok() && b.list().is_ok());
    let unanswered = |r: anyhow::Result<Outcome>| match r {
        Ok(Outcome::Unanswered(why)) => why,
        other => panic!("expected no answer, got {other:?}"),
    };

    // Nobody answers in time: the coordinator gives up at the deadline, and
    // the target forgets the question.
    let why = unanswered(a.ask("b", "anyone?", Duration::from_millis(100)));
    assert!(why.contains("b did not answer within"), "{why}");
    let (id, _) = next_question(&b);
    wait_for("the question to expire", || !b.question_open(&id));
    assert!(b.answer_question(&id, "too late").is_err());

    // The turn it was handed to ends without an answer. A question that is
    // still in the inbox, or that the session holds for its next prompt,
    // was not handed to that turn and stays open.
    let ask = |q: &'static str| {
        let a = Arc::clone(&a);
        std::thread::spawn(move || a.ask("b", q, Duration::from_secs(30)))
    };
    let (first, second, third) = (ask("one"), ask("two"), ask("three"));
    let mut got = Vec::new();
    wait_for("three questions", || {
        got.extend(b.take_messages());
        got.len() == 3
    });
    let id_of = |body: &str| {
        let m = got.iter().find(|m| m.body == body).expect("asked");
        m.question.clone().unwrap()
    };
    let (one, two, three) = (id_of("one"), id_of("two"), id_of("three"));
    let fourth = ask("four");
    wait_for("the fourth to be admitted", || b.question_open("q5"));
    let closed = b.close_questions(&[two.as_str()], "b ended its turn without answering");
    let mut expected = vec![(one.clone(), "a".to_string()), (three, "a".to_string())];
    expected.sort();
    assert_eq!(closed, expected);
    assert_eq!(
        unanswered(first.join().unwrap()),
        "b ended its turn without answering"
    );
    assert_eq!(
        unanswered(third.join().unwrap()),
        "b ended its turn without answering"
    );
    assert!(b.question_open(&two));
    b.answer_question(&two, "2").unwrap();
    assert_eq!(
        second.join().unwrap().unwrap(),
        Outcome::Answered("2".into())
    );
    let (four, _) = next_question(&b);
    b.answer_question(&four, "4").unwrap();
    assert_eq!(
        fourth.join().unwrap().unwrap(),
        Outcome::Answered("4".into())
    );

    // The target leaves with the question open.
    let last = ask("five");
    next_question(&b);
    b.stop();
    let why = unanswered(last.join().unwrap());
    assert!(why.contains("b disconnected before answering"), "{why}");
    client::control(&dir.0, "shutdown").unwrap();
}

#[test]
fn two_instances_asking_each_other_do_not_wait_each_other_out() {
    let dir = Dir::new("mutual");
    let _daemon = spawn_daemon(&dir.0, Duration::from_secs(60));
    let (a, b) = (client(&dir.0, "a"), client(&dir.0, "b"));
    wait_for("both linked", || a.list().is_ok() && b.list().is_ok());
    let t = Duration::from_secs(30);

    let asker = {
        let a = Arc::clone(&a);
        std::thread::spawn(move || a.ask("b", "what do you need?", t))
    };
    let (id, _) = next_question(&b);
    // b's agent, instead of answering, asks a — whose agent is blocked on b.
    match b.ask("a", "what do *you* need?", t).unwrap() {
        Outcome::Unanswered(why) => {
            assert!(
                why.contains("a is itself waiting for an answer from b"),
                "{why}"
            )
        }
        other => panic!("{other:?}"),
    }
    assert!(a.take_messages().is_empty());
    b.answer_question(&id, "nothing").unwrap();
    assert_eq!(
        asker.join().unwrap().unwrap(),
        Outcome::Answered("nothing".into())
    );
    client::control(&dir.0, "shutdown").unwrap();
}

#[test]
fn a_deferred_handler_answers_from_another_thread_or_not_at_all() {
    let dir = Dir::new("deferred");
    let _daemon = spawn_daemon(&dir.0, Duration::from_secs(60));
    let (a, b) = (client(&dir.0, "a"), client(&dir.0, "b"));
    wait_for("both linked", || a.list().is_ok() && b.list().is_ok());
    let t = Duration::from_secs(30);

    let (tx, rx) = std::sync::mpsc::channel::<client::Incoming>();
    let tx = std::sync::Mutex::new(tx);
    b.handle_deferred("later", move |call| {
        tx.lock().unwrap().send(call).unwrap();
    });
    let caller = {
        let a = Arc::clone(&a);
        std::thread::spawn(move || a.call("b", "later", json!({"n": 20}), t))
    };
    let call = rx.recv_timeout(Duration::from_secs(10)).expect("the call");
    assert_eq!((call.from.as_str(), call.cwd.as_str()), ("a", "/work/a"));
    assert!(!caller.is_finished());
    let n = call.params["n"].as_i64().unwrap();
    call.reply.answer(Ok(json!(n + 1))).unwrap();
    assert_eq!(caller.join().unwrap().unwrap(), 21);

    // A responder that is dropped fails the call instead of leaving the
    // caller to its timeout.
    let caller = {
        let a = Arc::clone(&a);
        std::thread::spawn(move || a.call("b", "later", json!({}), t))
    };
    drop(rx.recv_timeout(Duration::from_secs(10)).expect("the call"));
    let err = caller.join().unwrap().unwrap_err().to_string();
    assert!(err.contains("left unanswered"), "{err}");
    client::control(&dir.0, "shutdown").unwrap();
}

#[test]
fn the_ask_tools_are_gated_like_what_they_do() {
    use crate::tools::{FileState, ToolCtx, ToolRegistry};
    let dir = Dir::new("asktools");
    let _daemon = spawn_daemon(&dir.0, Duration::from_secs(60));
    let (a, b) = (client(&dir.0, "a"), client(&dir.0, "b"));
    wait_for("both linked", || a.list().is_ok() && b.list().is_ok());
    let (mut for_a, mut for_b) = (ToolRegistry::new(), ToolRegistry::new());
    super::tools::register(&mut for_a, &a);
    super::tools::register(&mut for_b, &b);

    // Asking sets another agent to work: approved by the user, and not for
    // plan mode. Answering only completes what was already admitted.
    let (ask, answer) = (
        for_a.get("peer_ask").unwrap(),
        for_b.get("peer_answer").unwrap(),
    );
    assert!(ask.requires_approval(&json!({})) && ask.mutates(&json!({})));
    assert!(!answer.requires_approval(&json!({})) && !answer.mutates(&json!({})));

    let root = dir.0.clone();
    let call = move |tools: &ToolRegistry, name: &str, args: Value| {
        let mut fstate = FileState::new();
        let mut ctx = ToolCtx {
            project_root: &root,
            fstate: &mut fstate,
            approved: true,
        };
        tools.get(name).unwrap().call(&mut ctx, args)
    };
    let asker = {
        let call = call.clone();
        std::thread::spawn(move || {
            call(&for_a, "peer_ask", json!({"to": "b", "question": "ready?"}))
        })
    };
    let (id, _) = next_question(&b);
    let sent = call(&for_b, "peer_answer", json!({"id": id, "answer": "yes"})).unwrap();
    assert_eq!(sent, "answer sent to a");
    assert_eq!(asker.join().unwrap().unwrap(), "yes");

    // No answer is a result the asking model reads, not an error.
    let mut for_a = ToolRegistry::new();
    super::tools::register(&mut for_a, &a);
    let asker = std::thread::spawn(move || {
        call(
            &for_a,
            "peer_ask",
            json!({"to": "b", "question": "and now?"}),
        )
    });
    next_question(&b);
    b.close_questions(&[], "b ended its turn without answering");
    assert_eq!(
        asker.join().unwrap().unwrap(),
        "no answer: b ended its turn without answering"
    );
    client::control(&dir.0, "shutdown").unwrap();
}

/// `(holder, path, note, yours)` of each lock `c` knows of, sorted.
fn locks_of(c: &Client) -> Vec<(String, String, String, bool)> {
    let mut all: Vec<_> = c
        .locks()
        .into_iter()
        .map(|l| (l.holder, l.path.display().to_string(), l.note, l.yours))
        .collect();
    all.sort();
    all
}

#[test]
fn locks_say_who_works_where_and_leave_with_their_holder() {
    let dir = Dir::new("locks");
    let _daemon = spawn_daemon(&dir.0, Duration::from_secs(60));
    let (a, b) = (client(&dir.0, "a"), client(&dir.0, "b"));
    wait_for("both linked", || a.list().is_ok() && b.list().is_ok());
    let src = Path::new("/w/proj/src");
    let entry = |yours| {
        vec![(
            "a".to_string(),
            "/w/proj/src".to_string(),
            "renaming".to_string(),
            yours,
        )]
    };

    // Acquired: the holder's copy of the table is current at once, the
    // others' as soon as the coordinator's notice reaches them.
    assert!(a.lock_acquire(src, "renaming").unwrap().is_empty());
    assert_eq!(locks_of(&a), entry(true));
    wait_for("b to hear of it", || !b.locks().is_empty());
    assert_eq!(locks_of(&b), entry(false));
    let since = a.locks()[0].since;
    assert!(since > 0);

    // Somebody else's lock on the path, around it, or inside it: not
    // granted, and the answer says whose it is.
    for path in ["/w/proj/src", "/w/proj/src/main.rs", "/w/proj", "/"] {
        let held = b.lock_acquire(Path::new(path), "me too").unwrap();
        assert_eq!(held.len(), 1, "{path}");
        let l = &held[0];
        assert_eq!(
            (
                l.holder.as_str(),
                l.path.as_path(),
                l.note.as_str(),
                l.since,
                l.yours
            ),
            ("a", src, "renaming", since, false),
            "{path}"
        );
    }
    assert_eq!(locks_of(&b), entry(false));
    // Elsewhere is free, a sibling whose name merely starts the same too.
    assert!(
        b.lock_acquire(Path::new("/w/proj/docs"), "")
            .unwrap()
            .is_empty()
    );
    assert!(
        b.lock_acquire(Path::new("/w/proj/src2"), "")
            .unwrap()
            .is_empty()
    );
    // A path the coordinator cannot place is refused outright.
    assert!(b.lock_acquire(Path::new("src"), "").is_err());

    // Acquiring one's own lock again changes its note, not its age.
    assert!(a.lock_acquire(src, "nearly done").unwrap().is_empty());
    let mine: Vec<_> = a.locks().into_iter().filter(|l| l.yours).collect();
    assert_eq!(mine.len(), 1);
    assert_eq!(
        (mine[0].note.as_str(), mine[0].since),
        ("nearly done", since)
    );

    // Released: by path (once), or all at once.
    assert_eq!(a.lock_release(Some(src)).unwrap(), 1);
    assert_eq!(a.lock_release(Some(src)).unwrap(), 0);
    assert!(b.lock_acquire(&src.join("main.rs"), "").unwrap().is_empty());
    assert_eq!(a.lock_acquire(src, "").unwrap().len(), 1);
    assert_eq!(b.lock_release(None).unwrap(), 3);
    assert!(b.locks().is_empty());
    wait_for("a to hear of it", || a.locks().is_empty());

    // A holder that leaves takes its locks with it.
    assert!(a.lock_acquire(src, "renaming").unwrap().is_empty());
    wait_for("b to hear of it", || !b.locks().is_empty());
    a.stop();
    wait_for("a's lock to go", || b.locks().is_empty());
    assert!(b.lock_acquire(src, "").unwrap().is_empty());
    client::control(&dir.0, "shutdown").unwrap();
}

#[test]
fn held_locks_are_announced_again_to_a_new_coordinator() {
    let dir = Dir::new("relock");
    let first = spawn_daemon(&dir.0, Duration::from_secs(60));
    let (a, b) = (client(&dir.0, "a"), client(&dir.0, "b"));
    wait_for("both linked", || a.list().is_ok() && b.list().is_ok());
    assert!(a.lock_acquire(Path::new("/w/a"), "a's").unwrap().is_empty());
    assert!(b.lock_acquire(Path::new("/w/b"), "b's").unwrap().is_empty());
    wait_for("both tables", || {
        a.locks().len() == 2 && b.locks().len() == 2
    });
    let before = locks_of(&a);
    let since: Vec<u64> = a.locks().iter().map(|l| l.since).collect();

    // The coordinator goes, and its table with it: each instance is left
    // with what it holds itself.
    client::control(&dir.0, "shutdown").unwrap();
    first.join().unwrap();
    wait_for("a to be on its own", || a.locks().len() == 1);
    assert_eq!(
        locks_of(&a),
        [("a".into(), "/w/a".into(), "a's".into(), true)]
    );

    // A new one is told by each instance what it holds: the table is back,
    // ages included, and it still stands in the way.
    let second = spawn_daemon(&dir.0, Duration::from_secs(60));
    wait_for("the table to be whole again", || {
        a.locks().len() == 2 && b.locks().len() == 2
    });
    assert_eq!(locks_of(&a), before);
    let mut again: Vec<u64> = a.locks().iter().map(|l| l.since).collect();
    again.sort();
    let mut since = since;
    since.sort();
    assert_eq!(again, since);
    let held = a.lock_acquire(Path::new("/w/b/file"), "").unwrap();
    assert_eq!((held.len(), held[0].holder.as_str()), (1, "b"));
    // …and a release reaches the new coordinator.
    assert_eq!(b.lock_release(None).unwrap(), 1);
    wait_for("a to hear of it", || a.locks().len() == 1);

    client::control(&dir.0, "shutdown").unwrap();
    second.join().unwrap();
}

#[test]
fn the_lock_tool_announces_and_the_edit_note_warns() {
    use crate::tools::{FileState, ToolCtx, ToolRegistry};
    let dir = Dir::new("locktool");
    let _daemon = spawn_daemon(&dir.0, Duration::from_secs(60));
    let (a, b) = (client(&dir.0, "a"), client(&dir.0, "b"));
    wait_for("both linked", || a.list().is_ok() && b.list().is_ok());
    let root = Path::new("/w/proj");
    let (mut for_a, mut for_b) = (ToolRegistry::new(), ToolRegistry::new());
    super::tools::register(&mut for_a, &a);
    super::tools::register(&mut for_b, &b);
    let call = |tools: &ToolRegistry, name: &str, args: Value| {
        let mut fstate = FileState::new();
        let mut ctx = ToolCtx {
            project_root: root,
            fstate: &mut fstate,
            approved: true,
        };
        tools.get(name).unwrap().call(&mut ctx, args).unwrap()
    };
    // It only tells the user's other instances something: no prompt, and
    // fine in plan mode.
    let tool = for_a.get("peer_lock").unwrap();
    assert!(!tool.requires_approval(&json!({})) && !tool.mutates(&json!({})));

    assert_eq!(
        call(&for_a, "peer_lock", json!({"action": "list"})),
        "no locks"
    );
    // A relative path is the project's; `.`/`..` are resolved.
    let got = call(
        &for_a,
        "peer_lock",
        json!({"action": "acquire", "path": "src/./api/../api", "note": "new routes"}),
    );
    assert_eq!(got, "locked /w/proj/src/api");
    wait_for("b to hear of it", || !b.locks().is_empty());

    let refused = call(
        &for_b,
        "peer_lock",
        json!({"action": "acquire", "path": "/w/proj/src/api/mod.rs"}),
    );
    assert!(
        refused.starts_with("not acquired — /w/proj/src/api/mod.rs is being worked on")
            && refused.contains("\n  /w/proj/src/api — a, for ")
            && refused.ends_with(": new routes"),
        "{refused}"
    );
    let listed = call(&for_b, "peers", json!({}));
    assert!(
        listed.contains("paths being worked on (advisory locks):\n  /w/proj/src/api — a, for "),
        "{listed}"
    );
    assert!(call(&for_a, "peer_lock", json!({"action": "list"})).contains("a (you)"));

    // What an edit by b is told, and when.
    let note = |tool: &str, args: Value| super::locks::edit_note(&b, tool, &args, root);
    assert_eq!(
        note("edit", json!({"path": "src/api/mod.rs"})).as_deref(),
        Some("\nnote: a says it is working on /w/proj/src/api: new routes")
    );
    let patch = "--- a/README.md\n+++ b/README.md\n@@ -1 +1 @@\n-a\n+b\n\
                 --- a/src/api/mod.rs\n+++ b/src/api/mod.rs\n@@ -1 +1 @@\n-a\n+b\n";
    assert!(note("apply_patch", json!({"patch": patch})).is_some());
    assert_eq!(
        note("write", json!({"path": "src/main.rs", "content": ""})),
        None
    );
    // Reading is nobody's business, and one's own lock is no news.
    assert_eq!(note("read", json!({"path": "src/api/mod.rs"})), None);
    assert_eq!(
        super::locks::edit_note(&a, "edit", &json!({"path": "src/api/mod.rs"}), root),
        None
    );
    // A lock on the very file edited is "this path".
    call(&for_a, "peer_lock", json!({"action": "release"}));
    call(
        &for_a,
        "peer_lock",
        json!({"action": "acquire", "path": "Cargo.toml"}),
    );
    wait_for("b to hear of it", || {
        b.locks().iter().any(|l| l.path.ends_with("Cargo.toml"))
    });
    assert_eq!(
        note("write", json!({"path": "Cargo.toml", "content": ""})).as_deref(),
        Some("\nnote: a says it is working on this path")
    );

    assert_eq!(
        call(
            &for_a,
            "peer_lock",
            json!({"action": "release", "path": "Cargo.toml"})
        ),
        "released 1 lock(s)"
    );
    assert_eq!(
        call(
            &for_a,
            "peer_lock",
            json!({"action": "release", "path": "Cargo.toml"})
        ),
        "you hold no lock on /w/proj/Cargo.toml"
    );
    wait_for("b to hear of it", || b.locks().is_empty());
    assert_eq!(
        note("write", json!({"path": "Cargo.toml", "content": ""})),
        None
    );
    client::control(&dir.0, "shutdown").unwrap();
}

/// One raw JSON-RPC exchange.
fn raw(dir: &Path, request: Value) -> Value {
    let mut s = super::connect(dir).unwrap();
    writeln!(s, "{request}").unwrap();
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

#[test]
fn steps_down_for_a_newer_atelier_and_refuses_an_older_protocol() {
    let dir = Dir::new("ver");
    let daemon = spawn_daemon(&dir.0, Duration::from_secs(60));
    let hello = |version: &str, proto: u64| {
        json!({"jsonrpc": "2.0", "id": 1, "method": "hello",
               "params": {"id": "x", "name": "x", "version": version, "proto": proto}})
    };

    // Unregistered connections can ask for status, nothing else.
    let r = raw(
        &dir.0,
        json!({"jsonrpc": "2.0", "id": 1, "method": "status"}),
    );
    assert_eq!(r["result"]["instances"], 0);
    let r = raw(
        &dir.0,
        json!({"jsonrpc": "2.0", "id": 1, "method": "send", "params": {"to": "*", "body": "x"}}),
    );
    assert!(r["error"]["message"].as_str().unwrap().contains("hello"));

    // An older protocol is refused; the coordinator stays.
    let r = raw(&dir.0, hello("0.0.1", 0));
    assert_eq!(r["error"]["code"], super::ERR_INCOMPATIBLE);
    // A claim is an instance's first word as much as `hello` is.
    let claim = |version: &str, proto: u64| {
        json!({"jsonrpc": "2.0", "id": 1, "method": "claim",
               "params": {"dir": "/work/x", "record": {"pid": 1},
                          "version": version, "proto": proto}})
    };
    let r = raw(&dir.0, claim("0.0.1", super::PROTO - 1));
    assert_eq!(r["error"]["code"], super::ERR_INCOMPATIBLE);
    assert_eq!(claims::owner_in(&dir.0, Path::new("/work/x")), None);
    assert!(client::control(&dir.0, "status").is_ok());

    // A newer atelier makes it step down.
    let r = raw(&dir.0, hello("999.0.0", super::PROTO));
    assert_eq!(r["error"]["code"], super::ERR_SUPERSEDED);
    daemon.join().unwrap();
    assert!(client::control(&dir.0, "status").is_err());

    // And so does one that claims a session.
    let daemon = spawn_daemon(&dir.0, Duration::from_secs(60));
    let r = raw(&dir.0, claim("0.0.1", super::PROTO + 1));
    assert_eq!(r["error"]["code"], super::ERR_SUPERSEDED);
    daemon.join().unwrap();
}

/// What a claim meets in a coordinator from before there were claims: it
/// is told to say hello first, and its hello — a newer protocol's — makes
/// that coordinator step down, as an instance's would.
#[test]
fn a_coordinator_without_claims_is_made_to_step_down() {
    let dir = Dir::new("old");
    std::fs::create_dir_all(&dir.0).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(socket_path(&dir.0)).unwrap();
    let socket = socket_path(&dir.0);
    let old = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
        let mut answer = |code: i64, message: &str| {
            let request: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
            let error = json!({ "code": code, "message": message });
            let reply = json!({"jsonrpc": "2.0", "id": request["id"], "error": error});
            writeln!(&stream, "{reply}").unwrap();
            request
        };
        let claim = answer(-32000, "claim: say hello first");
        let hello = answer(super::ERR_SUPERSEDED, "restarting");
        std::fs::remove_file(socket).unwrap();
        (claim, hello)
    });
    let mut link = claimant(&dir.0, "proj");
    // (No atelier is named to start the next coordinator from.)
    let err = link.claim(&json!({ "pid": 1 }), How::Fresh).unwrap_err();
    assert!(format!("{err:#}").contains("no coordinator"), "{err:#}");
    let (claim, hello) = old.join().unwrap();
    assert_eq!(claim["method"], "claim");
    assert_eq!(hello["method"], "hello");
    assert_eq!(hello["params"]["proto"], super::PROTO);
    assert_eq!(hello["params"]["version"], crate::update::VERSION);
}

/// A link that claims the session of `/work/<project>`.
fn claimant(dir: &Path, project: &str) -> Link {
    Link::at(dir.to_path_buf(), None, &Path::new("/work").join(project))
}

fn pid_of(answer: &Answer) -> Option<u64> {
    match answer {
        Answer::Mine => None,
        Answer::Held { owner, .. } => owner["pid"].as_u64(),
    }
}

/// The session of a directory has one owner: the first to claim it, for as
/// long as its connection lasts, and whoever claims it next is handed that
/// one's record.
#[test]
fn a_session_is_its_first_claimants_until_its_connection_ends() {
    let dir = Dir::new("claim");
    let daemon = spawn_daemon(&dir.0, Duration::from_millis(300));
    let (mut a, mut b) = (claimant(&dir.0, "proj"), claimant(&dir.0, "proj"));
    let record = |pid: u64| json!({"pid": pid, "kind": "repl", "socket": "/s"});

    assert!(matches!(
        a.claim(&record(1), How::Fresh).unwrap(),
        Answer::Mine
    ));
    let held = b.claim(&record(2), How::Fresh).unwrap();
    assert_eq!(pid_of(&held), Some(1));
    assert!(matches!(held, Answer::Held { waiting: false, .. }));
    // Another directory is another session.
    let mut other = claimant(&dir.0, "other");
    assert!(matches!(
        other.claim(&record(3), How::Fresh).unwrap(),
        Answer::Mine
    ));

    // Asked by anybody: the record as the owner gave it, and gave it last.
    let project = Path::new("/work/proj");
    assert_eq!(claims::owner_in(&dir.0, project), Some(record(1)));
    assert!(matches!(
        a.claim(&record(11), How::Fresh).unwrap(),
        Answer::Mine
    ));
    assert_eq!(claims::owner_in(&dir.0, project), Some(record(11)));
    let all = client::control(&dir.0, "claims").unwrap();
    assert_eq!(
        claims::render(&all),
        [
            "session in /work/other: pid 3 (repl)",
            "session in /work/proj: pid 11 (repl)"
        ]
    );
    let status = client::control(&dir.0, "status").unwrap();
    assert_eq!(
        (&status["sessions"], &status["instances"]),
        (&json!(2), &json!(0))
    );

    // An owner is no instance, and keeps the coordinator up all the same.
    std::thread::sleep(Duration::from_millis(700));
    assert!(
        client::control(&dir.0, "list").unwrap()["instances"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // The connection ends, however: the session is the next one's to claim.
    drop(a);
    wait_for("the session to be free", || {
        claims::owner_in(&dir.0, project).is_none()
    });
    assert!(matches!(
        b.claim(&record(2), How::Fresh).unwrap(),
        Answer::Mine
    ));
    assert_eq!(claims::owner_in(&dir.0, project), Some(record(2)));

    // With nothing claimed and nobody connected, the coordinator ends.
    drop((b, other));
    daemon.join().unwrap();
}

/// A take-over: the claim passes from the owner to the one waiting behind
/// it when the owner's connection ends, and at no time to a third.
#[test]
fn a_claim_passes_to_the_one_waiting_and_to_nobody_else() {
    let dir = Dir::new("heir");
    let daemon = spawn_daemon(&dir.0, Duration::from_secs(60));
    let record = |pid: u64| json!({ "pid": pid });
    let mut owner = claimant(&dir.0, "proj");
    let mut taker = claimant(&dir.0, "proj");
    assert!(matches!(
        owner.claim(&record(1), How::Fresh).unwrap(),
        Answer::Mine
    ));

    let queued = taker.claim(&record(2), How::Wait).unwrap();
    assert!(matches!(queued, Answer::Held { waiting: true, .. }));
    assert_eq!(pid_of(&queued), Some(1));
    assert!(!taker.granted(Duration::from_millis(50)).unwrap());
    // There is one place behind an owner.
    let mut late = claimant(&dir.0, "proj");
    match late.claim(&record(3), How::Wait).unwrap() {
        Answer::Held {
            owner,
            heir,
            waiting: false,
        } => assert_eq!((&owner["pid"], &heir["pid"]), (&json!(1), &json!(2))),
        other => panic!("{other:?}"),
    }

    // While the owner goes, a third keeps asking: it is never given it.
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let (stop, asked) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicUsize::new(0)),
    );
    let (stopping, asking, coord) = (Arc::clone(&stop), Arc::clone(&asked), dir.0.clone());
    let third = std::thread::spawn(move || {
        let mut third = claimant(&coord, "proj");
        let mut seen = Vec::new();
        while !stopping.load(Ordering::Relaxed) {
            let answer = third.claim(&record(4), How::Fresh).unwrap();
            let owner = pid_of(&answer).expect("never the third's");
            if seen.last() != Some(&owner) {
                seen.push(owner);
            }
            asking.fetch_add(1, Ordering::Relaxed);
        }
        seen
    });
    wait_for("the third to be asking", || {
        asked.load(Ordering::Relaxed) > 0
    });
    drop(owner);
    assert!(taker.granted(Duration::from_secs(10)).unwrap());
    wait_for("the claim to be the taker's", || {
        claims::owner_in(&dir.0, Path::new("/work/proj")) == Some(record(2))
    });
    let so_far = asked.load(Ordering::Relaxed);
    wait_for("the third to have asked since", || {
        asked.load(Ordering::Relaxed) > so_far + 1
    });
    stop.store(true, Ordering::Relaxed);
    assert_eq!(third.join().unwrap(), [1, 2]);
    assert_eq!(
        pid_of(&late.claim(&record(3), How::Fresh).unwrap()),
        Some(2)
    );

    // One that waited and gave up inherits nothing.
    assert!(matches!(
        late.claim(&record(3), How::Wait).unwrap(),
        Answer::Held { waiting: true, .. }
    ));
    late.let_go();
    wait_for("the place behind to be free", || {
        client::control(&dir.0, "claims").unwrap()["claims"][0]["heir"].is_null()
    });
    drop(taker);
    wait_for("the session to be free", || {
        claims::owner_in(&dir.0, Path::new("/work/proj")).is_none()
    });

    client::control(&dir.0, "shutdown").unwrap();
    daemon.join().unwrap();
}

/// A coordinator that ends with sessions claimed hands none of them over,
/// and the one that follows it keeps them for their owners: a newcomer is
/// put off until those have had the time to claim again.
#[test]
fn owners_claim_again_with_the_next_coordinator_before_newcomers_may() {
    let dir = Dir::new("reclaim");
    let record = |pid: u64| json!({ "pid": pid });
    let fresh = |pid: u64| {
        let params = json!({"dir": "/work/proj", "record": record(pid),
                            "version": crate::update::VERSION, "proto": super::PROTO});
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": "claim", "params": params});
        raw(&dir.0, request)["result"].clone()
    };
    let first = spawn_daemon(&dir.0, Duration::from_secs(60));
    // The first coordinator there ever was has nobody to wait for.
    assert_eq!(fresh(9)["claimed"], true);
    let mut owner = claimant(&dir.0, "proj");
    wait_for("the session to be free", || {
        matches!(owner.claim(&record(1), How::Fresh), Ok(Answer::Mine))
    });
    let mut taker = claimant(&dir.0, "proj");
    assert!(matches!(
        taker.claim(&record(2), How::Wait).unwrap(),
        Answer::Held { waiting: true, .. }
    ));

    client::control(&dir.0, "shutdown").unwrap();
    first.join().unwrap();
    // The owner's connection was closed, by a coordinator that was ending:
    // the one behind it is told nothing but that.
    assert!(taker.granted(Duration::from_secs(10)).is_err());
    owner.watch();
    assert!(owner.claim(&record(1), How::Again).is_err(), "none to ask");
    assert!(socket_path(&dir.0).exists(), "left for the next to find");

    let second = spawn_settling(&dir.0, Duration::from_secs(60), Duration::from_secs(3600));
    let put_off = fresh(3);
    assert_eq!(put_off["claimed"], false);
    assert!(put_off["settling_ms"].as_u64().unwrap() > 0, "{put_off}");
    assert!(matches!(
        owner.claim(&record(1), How::Again).unwrap(),
        Answer::Mine
    ));
    let told = fresh(3);
    assert_eq!(
        (&told["claimed"], &told["owner"]),
        (&json!(false), &record(1))
    );
    // The one that was taking over is behind it again.
    assert!(matches!(
        taker.claim(&record(2), How::Wait).unwrap(),
        Answer::Held { waiting: true, .. }
    ));
    // Two owners of one session, each from before: the first has it, the
    // other is told whose it is.
    let mut rival = claimant(&dir.0, "proj");
    assert_eq!(
        pid_of(&rival.claim(&record(5), How::Again).unwrap()),
        Some(1)
    );

    // A coordinator that ends with nothing claimed leaves no sign, and the
    // next one puts nobody off.
    drop((owner, taker, rival));
    wait_for("the session to be free", || {
        claims::owner_in(&dir.0, Path::new("/work/proj")).is_none()
    });
    client::control(&dir.0, "shutdown").unwrap();
    second.join().unwrap();
    assert!(!socket_path(&dir.0).exists());
    let third = spawn_settling(&dir.0, Duration::from_secs(60), Duration::from_secs(3600));
    assert_eq!(fresh(3)["claimed"], true);
    wait_for("the session to be free", || {
        claims::owner_in(&dir.0, Path::new("/work/proj")).is_none()
    });
    client::control(&dir.0, "shutdown").unwrap();
    third.join().unwrap();
}

#[test]
fn only_one_coordinator_serves_and_it_leaves_when_idle() {
    let dir = Dir::new("idle");
    let daemon = spawn_daemon(&dir.0, Duration::from_millis(300));
    // A second one sees the first and bows out at once.
    let cfg = daemon::Config {
        dir: dir.0.clone(),
        idle: Duration::from_secs(60),
        watch_exe: false,
        settle: Duration::ZERO,
        local_idle: Duration::from_secs(60),
    };
    let t0 = Instant::now();
    daemon::run(cfg).unwrap();
    assert!(t0.elapsed() < Duration::from_secs(1));

    // An instance keeps it up past the idle time; without one it ends.
    let a = client(&dir.0, "a");
    wait_for("a", || a.list().is_ok());
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(names(&a).len(), 1);
    a.stop();
    daemon.join().unwrap();
}

#[test]
fn works_when_the_socket_path_is_too_long_for_an_address() {
    let dir = Dir::new("long");
    let deep = dir.0.join("d".repeat(60)).join("e".repeat(60));
    assert!(socket_path(&deep).as_os_str().len() > 108);
    let daemon = spawn_daemon(&deep, Duration::from_secs(60));
    let (a, b) = (client(&deep, "a"), client(&deep, "b"));
    wait_for("both", || names(&a).len() == 2);
    assert_eq!(a.send("b", "hi").unwrap(), 1);
    assert_eq!(next_message(&b).body, "hi");
    client::control(&deep, "shutdown").unwrap();
    daemon.join().unwrap();
}

/// What an atelier that wants the local model's server meets in a
/// coordinator from before it ran one: told to say hello first, its hello —
/// a newer protocol's — makes that coordinator step down.
#[test]
fn a_coordinator_without_the_model_server_is_made_to_step_down() {
    let dir = Dir::new("oldlocal");
    std::fs::create_dir_all(&dir.0).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(socket_path(&dir.0)).unwrap();
    let socket = socket_path(&dir.0);
    let old = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
        let mut answer = |code: i64, message: &str| {
            let request: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
            let error = json!({ "code": code, "message": message });
            let reply = json!({"jsonrpc": "2.0", "id": request["id"], "error": error});
            writeln!(&stream, "{reply}").unwrap();
            request
        };
        let local = answer(-32000, "local: say hello first");
        let hello = answer(super::ERR_SUPERSEDED, "restarting");
        std::fs::remove_file(socket).unwrap();
        (local, hello)
    });
    let ask = infer::Ask {
        bin: "/nonexistent/oxinfer".into(),
        update: false,
    };
    // (No atelier is named to start the next coordinator from.)
    let err = infer::acquire(&dir.0, None, &ask, &mut |_| {})
        .err()
        .expect("nobody to ask");
    assert!(format!("{err:#}").contains("no coordinator"), "{err:#}");
    let (local, hello) = old.join().unwrap();
    assert_eq!(local["method"], "local");
    assert_eq!(local["params"]["bin"], "/nonexistent/oxinfer");
    assert_eq!(hello["method"], "hello");
    assert_eq!(hello["params"]["proto"], super::PROTO);
}

/// A lease on the local model's server is its connection's, and keeps the
/// coordinator from leaving; a server that cannot be started is an error
/// for the one that asked, and nothing the coordinator stays for.
#[test]
fn a_lease_keeps_the_coordinator_and_a_failed_start_is_told() {
    let dir = Dir::new("lease");
    let daemon = spawn_daemon(&dir.0, Duration::from_millis(300));
    assert_eq!(infer::status(&dir.0).unwrap()["state"], "down");
    assert!(!infer::stop(&dir.0), "none to stop");

    // A lease alone (nothing is to be started): the coordinator stays past
    // its idle time, for as long as the connection does.
    let mut holder = super::connect(&dir.0).unwrap();
    let lease = json!({"jsonrpc": "2.0", "id": 1, "method": "local", "params": {
        "start": false, "pid": 1, "version": crate::update::VERSION, "proto": super::PROTO,
    }});
    writeln!(holder, "{lease}").unwrap();
    let mut line = String::new();
    BufReader::new(holder.try_clone().unwrap())
        .read_line(&mut line)
        .unwrap();
    let answer: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(answer["result"]["state"], "down");
    std::thread::sleep(Duration::from_millis(900));
    let status = client::control(&dir.0, "status").unwrap();
    assert_eq!(status["local"]["state"], "down");
    assert_eq!(status["instances"], 0);

    // A program that is no oxinfer: the one that asked is told why, on the
    // way to a server, and no server is recorded.
    let ask = infer::Ask {
        bin: "/nonexistent/oxinfer".into(),
        update: false,
    };
    let mut said = Vec::new();
    let err = infer::acquire(&dir.0, None, &ask, &mut |l| said.push(l.to_string()))
        .err()
        .expect("no such program");
    assert!(
        format!("{err:#}").contains("/nonexistent/oxinfer is oxinfer of a version"),
        "{err:#}"
    );
    assert_eq!(said, ["starting the local model's server…"]);
    assert_eq!(infer::status(&dir.0).unwrap()["state"], "down");
    assert!(!dir.0.join("oxinfer-server.json").exists());
    // An older protocol is refused here as anywhere.
    let r = raw(
        &dir.0,
        json!({"jsonrpc": "2.0", "id": 1, "method": "local",
               "params": {"version": "0.0.1", "proto": super::PROTO - 1}}),
    );
    assert_eq!(r["error"]["code"], super::ERR_INCOMPATIBLE);

    // The holder gone, nothing is left to stay for.
    drop(holder);
    daemon.join().unwrap();
}
