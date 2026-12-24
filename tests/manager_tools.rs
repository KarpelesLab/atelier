//! Atelier Manager's tools (`docs/manager-tools.md`), end to end: `atelier
//! manager mcp` driven over stdio as an MCP client drives it, acting on real
//! sessions whose model is a scripted stand-in.
//!
//! What is checked each time is what an agent is told and what happened to
//! the sessions: the prompt the model received, the file a tool call wrote
//! or did not, the process that is gone. A refusal is checked twice: by its
//! words, and by nothing having happened.
//!
//! Every session a test starts is ended by it: a process on the test's own
//! pipes is killed with the test, one in the background — detached by
//! design — is closed or stopped through the tools, and whatever a failed
//! test left in its directories is killed with its [`Project`], whose
//! coordinator ends there too.

#![cfg(all(target_os = "linux", feature = "tui"))]
#![allow(dead_code)]

#[path = "support/sessions.rs"]
mod sessions;

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};
use sessions::*;

// ------------------------------------------------------------ the server

/// `atelier manager mcp` on pipes, after the handshake.
struct Tools {
    client: Client,
    /// What the server said about itself and its tools.
    instructions: String,
}

impl Tools {
    /// The server as an MCP client starts it, in `home`.
    fn start(mock: &Mock, home: &Path, args: &[&str]) -> Tools {
        Tools::spawn(Tools::command(mock, home, home, args))
    }

    fn command(mock: &Mock, home: &Path, cwd: &Path, args: &[&str]) -> Command {
        let mut all = vec!["manager", "mcp"];
        all.extend_from_slice(args);
        atelier(mock, home, cwd, &all)
    }

    fn spawn(cmd: Command) -> Tools {
        let mut client = Client::over(Piped::spawn(cmd));
        let hello = client.result(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0" },
            }),
        );
        assert_eq!(hello["protocolVersion"], "2025-06-18", "{hello}");
        client.notify("notifications/initialized", json!({}));
        let instructions = hello["instructions"].as_str().unwrap_or_default();
        Tools {
            instructions: instructions.to_string(),
            client,
        }
    }

    /// The server with `user` as the operator's own `atelier.toml`, started
    /// in `cwd`.
    fn configured(mock: &Mock, home: &Path, cwd: &Path, name: &str, user: &str) -> Tools {
        let mut cmd = Tools::command(mock, home, cwd, &[]);
        cmd.env("XDG_CONFIG_HOME", user_config(home, name, user));
        Tools::spawn(cmd)
    }

    /// The tools the server lists, by name.
    fn listed(&mut self) -> Vec<Value> {
        let listed = self.client.result("tools/list", json!({}));
        listed["tools"].as_array().cloned().unwrap()
    }

    fn spec(&mut self, name: &str) -> Value {
        let found = self.listed().into_iter().find(|t| t["name"] == name);
        found.unwrap_or_else(|| panic!("no tool {name}"))
    }

    /// Send a call without waiting for its result.
    fn send(&mut self, tool: &str, arguments: Value) -> u64 {
        let params = json!({ "name": tool, "arguments": arguments });
        self.client.send("tools/call", params)
    }

    /// The result of the call `id`: whether it succeeded, and its text.
    fn result(&mut self, id: u64) -> (bool, String) {
        let answer = self.client.answer_to(id);
        assert!(answer.get("error").is_none(), "protocol error: {answer}");
        let result = &answer["result"];
        let text = result["content"][0]["text"].as_str();
        let text = text.unwrap_or_else(|| panic!("no text in {answer}"));
        (result["isError"] != true, text.to_string())
    }

    /// A call that is expected to succeed: its text.
    fn ok(&mut self, tool: &str, arguments: Value) -> String {
        let id = self.send(tool, arguments.clone());
        let (ok, text) = self.result(id);
        assert!(ok, "{tool} {arguments} failed: {text}");
        text
    }

    /// A call that is expected to be refused: what it said.
    fn refused(&mut self, tool: &str, arguments: Value) -> String {
        let id = self.send(tool, arguments.clone());
        let (ok, text) = self.result(id);
        assert!(!ok, "{tool} {arguments} was not refused: {text}");
        assert!(text.starts_with("error: "), "{text}");
        text
    }

    /// Wait for `session` to finish its turn or ask something.
    fn wait(&mut self, session: &str) -> String {
        self.ok("session_wait", json!({ "sessions": [session] }))
    }

    /// Whether the server has answered the request `id`.
    fn answered(&self, id: u64) -> bool {
        let out = self.client.piped.stdout();
        let mut messages = out
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok());
        messages.any(|m| m["id"] == id)
    }

    /// The client closes the stream, and the server ends.
    fn finish(mut self) {
        let code = self.client.piped.finish();
        assert_eq!(code, 0, "{}", self.client.piped.stderr());
    }
}

/// A configuration directory of the operator's (an `XDG_CONFIG_HOME`),
/// beside `home`, whose `atelier.toml` is `user`.
fn user_config(home: &Path, name: &str, user: &str) -> PathBuf {
    let config = home.with_extension("config").join(name);
    std::fs::create_dir_all(config.join("atelier")).unwrap();
    std::fs::write(config.join("atelier").join("atelier.toml"), user).unwrap();
    config
}

/// The id of the request a result shows.
fn request_id(text: &str) -> u64 {
    let rest = text.split("(request ").nth(1);
    let rest = rest.unwrap_or_else(|| panic!("no request in: {text}"));
    rest.split(')').next().unwrap().parse().unwrap()
}

#[track_caller]
fn has(text: &str, needle: &str) {
    assert!(text.contains(needle), "{needle:?} is not in:\n{text}");
}

#[track_caller]
fn lacks(text: &str, needle: &str) {
    assert!(!text.contains(needle), "{needle:?} is in:\n{text}");
}

/// A model that does what the last word it was told says: `hold` runs a
/// command that waits for the test, `choose` asks a question, `run` and
/// `touch` call a tool that needs approval; anything else is echoed (`re:`).
/// After a tool's result it says `done:` and that word — unless a steering
/// message came in meanwhile, which is then the last thing it was told.
fn model() -> Mock {
    Mock::scripted(|n, body| {
        let said = last_user(body);
        let word = said.split_whitespace().last().unwrap_or("");
        if after_tool(body) {
            return answer(&format!("done: {word}"));
        }
        let id = format!("call_{n}");
        match word {
            "hold" => gated_bash(&id),
            "choose" => tool_call(
                &id,
                "ask",
                json!({
                    "question": "Which database?",
                    "options": [
                        { "label": "SQLite", "description": "one file" },
                        { "label": "Postgres" },
                    ],
                }),
            ),
            "run" => tool_call(
                &id,
                "bash",
                json!({ "command": "echo ran >> decision && chmod u+r decision" }),
            ),
            "touch" => tool_call(&id, "bash", json!({ "command": "touch touched" })),
            _ => answer(&format!("re: {word}")),
        }
    })
}

/// A REPL that asks before it runs a tool, as a session does by default.
fn asking_repl(mock: &Mock, home: &Path, dir: &Path) -> Piped {
    let mut cmd = atelier(mock, home, dir, &[]);
    cmd.env_remove("ATELIER_APPROVE");
    Piped::owner(cmd, home, dir)
}

fn path(dir: &Path) -> &str {
    dir.to_str().unwrap()
}

// ---------------------------------------------------------------- listing

/// The board is what an agent starts from: every session, named by a pid
/// and a directory either of which names it to the other tools — and a
/// name that fits no session, or several, does nothing.
#[test]
fn sessions_are_listed_and_named_by_directory_or_pid() {
    let mock = model();
    let home = project("list");
    let mut tools = Tools::start(&mock, &home, &[]);
    has(&tools.instructions, "session_wait");
    has(&tools.instructions, "session_approve a tool approval");
    let names: Vec<String> = (tools.listed().iter())
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        names,
        [
            "sessions_list",
            "saved_conversations",
            "session_start",
            "session_send",
            "session_interrupt",
            "session_read",
            "session_wait",
            "session_answer",
            "session_approve",
            "session_close",
            "session_stop",
        ]
    );

    // Looking starts nothing: no coordinator, no session.
    let none = tools.ok("sessions_list", json!({}));
    has(&none, "No Atelier session is running");
    assert!(coordinator_pid(&home).is_none());
    let none = tools.ok("session_wait", json!({}));
    has(&none, "nothing to wait for");

    let other = project("list-b");
    let mut a = Piped::repl(&mock, &home, &home);
    let mut b = Piped::repl(&mock, &home, &other);
    let board = tools.ok("sessions_list", json!({}));
    has(&board, "2 sessions · 0 waiting for an answer · 0 working");
    has(&board, &format!("· pid {} · {}", a.pid(), home.display()));
    has(&board, &format!("· pid {} · {}", b.pid(), other.display()));
    assert_eq!(
        board
            .matches("state: idle · kind: repl · access: full")
            .count(),
        2,
        "{board}"
    );
    has(&board, "model: mock");

    // By pid — a number or its digits — and by directory.
    let read = tools.ok("session_read", json!({ "session": a.pid() }));
    has(&read, &format!("· pid {} · {}", a.pid(), home.display()));
    has(&read, "No reply yet.");
    let read = tools.ok("session_read", json!({ "session": b.pid().to_string() }));
    has(&read, &format!("· pid {} · {}", b.pid(), other.display()));
    let read = tools.ok("session_read", json!({ "session": path(&other) }));
    has(&read, &format!("· pid {} · {}", b.pid(), other.display()));

    // A name that fits nothing: said, with what there is.
    let send = |session: Value| json!({ "session": session, "text": "say stray" });
    let err = tools.refused("session_send", send(json!("4194999")));
    has(&err, "no running session matches pid 4194999");
    has(&err, &format!("pid {} (repl, {})", a.pid(), home.display()));
    has(
        &err,
        &format!("pid {} (repl, {})", b.pid(), other.display()),
    );
    let err = tools.refused("session_send", send(json!(home.join("nowhere"))));
    has(&err, "is not a directory that can be opened");
    let empty = project("list-empty");
    let err = tools.refused("session_send", send(json!(path(&empty))));
    has(
        &err,
        &format!("no running session matches {}", empty.display()),
    );
    let err = tools.refused("session_send", json!({ "text": "say stray" }));
    has(&err, "missing required argument 'session'");
    let err = tools.refused(
        "session_send",
        json!({ "session": path(&home), "text": "say stray", "stear": true }),
    );
    has(&err, "unknown argument 'stear'");
    assert_eq!(mock.requests(), 0, "{:?}", mock.prompts());

    assert_eq!(a.finish(), 0);
    assert_eq!(b.finish(), 0);
    tools.finish();
    assert!(ateliers_in(&home).is_empty());
    assert!(ateliers_in(&other).is_empty());
}

/// Two runs at work in one directory that neither owns are two sessions:
/// the directory names neither, and each pid names one — which, having no
/// session of its own to share, is looked at only.
#[test]
fn a_directory_with_several_sessions_names_none_of_them() {
    let mock = model();
    let home = project("several");
    let shared = project("several-dir");
    let run = |prompt: &str| Piped::spawn(atelier(&mock, &home, &shared, &["-p", prompt]));
    let (mut one, mut two) = (run("one hold"), run("two hold"));
    let mut tools = Tools::start(&mock, &home, &[]);
    wait_until("both runs on the board", || {
        let board = tools.ok("sessions_list", json!({}));
        board.contains(&format!("pid {} ", one.pid()))
            && board.contains(&format!("pid {} ", two.pid()))
    });

    for (tool, arguments) in [
        ("session_read", json!({ "session": path(&shared) })),
        (
            "session_send",
            json!({ "session": path(&shared), "text": "say stray" }),
        ),
        ("session_interrupt", json!({ "session": path(&shared) })),
        ("session_close", json!({ "session": path(&shared) })),
        ("session_stop", json!({ "session": path(&shared) })),
        ("session_wait", json!({ "sessions": [path(&shared)] })),
    ] {
        let err = tools.refused(tool, arguments);
        has(&err, &format!("{} names 2 sessions", shared.display()));
        has(&err, &format!("pid {}", one.pid()));
        has(&err, &format!("pid {}", two.pid()));
        has(&err, "Name one by its pid");
    }

    // By pid it is one of them, and takes nothing.
    let read = tools.ok("session_read", json!({ "session": one.pid() }));
    has(&read, "access: view only");
    has(&read, "only what the board shows can be read");
    let err = tools.refused(
        "session_send",
        json!({ "session": one.pid(), "text": "say stray" }),
    );
    has(&err, "is view only");
    has(&err, "Nothing was done");
    let err = tools.refused("session_interrupt", json!({ "session": two.pid() }));
    has(&err, "is view only");
    for ending in ["session_close", "session_stop"] {
        let err = tools.refused(ending, json!({ "session": two.pid() }));
        has(&err, "is not a background session");
        has(&err, "Nothing was done");
    }

    // Neither was told anything, stopped or ended.
    assert!(!mock.prompts().iter().any(|p| p.contains("stray")));
    assert!(alive(one.pid()) && alive(two.pid()));
    std::fs::write(shared.join("go"), "").unwrap();
    assert_eq!(one.exit(), 0, "{}", one.stderr());
    assert_eq!(two.exit(), 0, "{}", two.stderr());
    has(&one.stdout(), "done: hold");
    has(&two.stdout(), "done: hold");
    tools.finish();
    assert!(ateliers_in(&shared).is_empty());
}

// ------------------------------------------------------------------- work

/// The round an agent makes: send, wait, read. A session that is busy
/// takes no second prompt; it takes a message for the turn in progress
/// only when told that this is what it is; and it is stopped only by name.
#[test]
fn work_is_sent_waited_for_read_steered_and_stopped() {
    let mock = model();
    let home = project("work");
    let mut repl = Piped::repl(&mock, &home, &home);
    let mut tools = Tools::start(&mock, &home, &[]);
    let dir = path(&home);

    let sent = tools.ok(
        "session_send",
        json!({ "session": dir, "text": "say alpha" }),
    );
    has(&sent, "turn 1 started");
    let over = tools.wait(dir);
    assert!(over.starts_with("Turn over:"), "{over}");
    has(&over, "last prompt: say alpha");
    has(&over, "last reply, its start: re: alpha");
    let read = tools.ok("session_read", json!({ "session": dir, "history": 10 }));
    has(&read, "Last prompt:\nsay alpha");
    has(&read, "Last reply:\nre: alpha");
    has(&read, "Recent history: the last 2 of 2 items.");
    has(&read, "user: say alpha");
    has(&read, "assistant: re: alpha");
    // The reply is bounded, from its end.
    let read = tools.ok("session_read", json!({ "session": dir, "max_chars": 500 }));
    has(&read, "Last reply:\nre: alpha");
    let err = tools.refused("session_read", json!({ "session": dir, "max_chars": 3 }));
    has(&err, "'max_chars' must be between 500 and 50000");

    // A turn that runs until the test lets it go.
    let sent = tools.ok(
        "session_send",
        json!({ "session": dir, "text": "please hold" }),
    );
    has(&sent, "turn 2 started");
    wait_until("the command to start", || home.join("started").exists());
    // A second prompt is refused: not queued, and not made a steering
    // message behind the caller's back.
    let busy = tools.refused(
        "session_send",
        json!({ "session": dir, "text": "say beta" }),
    );
    has(&busy, "turn 2 is running");
    has(&busy, "the prompt was not sent");
    has(&busy, "`steer`");
    let waited = tools.ok(
        "session_wait",
        json!({ "sessions": [dir], "timeout_seconds": 1 }),
    );
    assert!(waited.starts_with("Timed out after 1 s."), "{waited}");
    has(&waited, &format!("(pid {}): working", repl.pid()));
    let board = tools.ok("sessions_list", json!({}));
    has(&board, "1 session · 0 waiting for an answer · 1 working");
    has(&board, "turn 2 running");
    has(&board, "prompt: please hold");
    let read = tools.ok("session_read", json!({ "session": dir }));
    has(&read, "Turn 2 is in progress.");

    // Steering names the turn it is for: one that has ended takes nothing.
    let steer = |text: &str, turn: Option<u64>| {
        let mut arguments = json!({ "session": dir, "text": text, "steer": true });
        if let Some(turn) = turn {
            arguments["turn"] = json!(turn);
        }
        arguments
    };
    let stale = tools.refused("session_send", steer("say gamma", Some(1)));
    has(&stale, "the message was not delivered");
    let err = tools.refused(
        "session_send",
        json!({ "session": dir, "text": "say gamma", "turn": 2 }),
    );
    has(&err, "`turn` goes with `steer`");
    let steered = tools.ok("session_send", steer("and then lemons", Some(2)));
    has(&steered, "Added to turn 2");
    // The session has it, for the model's next step.
    repl.wait_for("and then lemons  (queued");
    std::fs::write(home.join("go"), "").unwrap();
    let over = tools.wait(dir);
    assert!(over.starts_with("Turn over:"), "{over}");
    has(&over, "last reply, its start: re: lemons");

    // Stopped. A REPL runs its commands without a terminal and lets the
    // one in progress finish: the turn ends there, without the model.
    std::fs::remove_file(home.join("go")).unwrap();
    std::fs::remove_file(home.join("started")).unwrap();
    let sent = tools.ok(
        "session_send",
        json!({ "session": dir, "text": "again hold" }),
    );
    has(&sent, "turn 3 started");
    wait_until("the command to start", || home.join("started").exists());
    let asked = mock.requests();
    let stopped = tools.ok("session_interrupt", json!({ "session": dir }));
    has(&stopped, "Asked turn 3");
    repl.wait_for("! stopping…");
    std::fs::write(home.join("go"), "").unwrap();
    let over = tools.wait(dir);
    assert!(over.starts_with("Turn over:"), "{over}");
    assert_eq!(mock.requests(), asked, "{:?}", mock.prompts());
    // With no turn there is nothing to stop or to steer.
    let err = tools.refused("session_interrupt", json!({ "session": dir }));
    has(&err, "no turn is running");
    let err = tools.refused("session_send", steer("say delta", None));
    has(&err, "there is nothing to steer");
    has(&err, "Nothing was sent");

    // What was refused never reached the model.
    let prompts = mock.prompts();
    for refused in ["beta", "gamma", "delta"] {
        assert!(!prompts.iter().any(|p| p.contains(refused)), "{prompts:?}");
    }
    assert!(alive(repl.pid()));
    assert_eq!(repl.finish(), 0, "{}", repl.stderr());
    tools.finish();
    assert!(ateliers_in(&home).is_empty());
}

/// Waiting on several sessions ends with the first that is done and says
/// who is still at it; a client that cancels the call, or goes away, is
/// not kept waiting; and a session that ends is said to have ended.
#[test]
fn a_wait_ends_with_the_first_session_that_is_done() {
    let mock = model();
    let home = project("wait");
    let other = project("wait-b");
    let mut slow = Piped::repl(&mock, &home, &home);
    let mut quick = Piped::repl(&mock, &home, &other);
    let mut tools = Tools::start(&mock, &home, &[]);
    let (a, b) = (path(&home), path(&other));

    tools.ok(
        "session_send",
        json!({ "session": a, "text": "please hold" }),
    );
    wait_until("the command to start", || home.join("started").exists());
    tools.ok("session_send", json!({ "session": b, "text": "say quick" }));
    let first = tools.ok("session_wait", json!({ "sessions": [a, b] }));
    assert!(first.starts_with("Turn over:"), "{first}");
    has(&first, &format!("· pid {} · {b}", quick.pid()));
    has(&first, "re: quick");
    has(&first, "Still working:");
    has(&first, &format!("(pid {}): working", slow.pid()));

    // Without names: whoever is working. The idle one is not news.
    let all = tools.ok("session_wait", json!({ "timeout_seconds": 1 }));
    assert!(all.starts_with("Timed out after 1 s."), "{all}");
    has(&all, &format!("(pid {}): working", slow.pid()));
    lacks(&all, &quick.pid().to_string());

    // A call the client cancels gets no answer, and the next is served.
    let waiting = tools.send(
        "session_wait",
        json!({ "sessions": [a], "timeout_seconds": 600 }),
    );
    let ping = tools.client.send("ping", json!({}));
    assert_eq!(tools.client.answer_to(ping)["result"], json!({}));
    tools.client.notify(
        "notifications/cancelled",
        json!({ "requestId": waiting, "reason": "the test moved on" }),
    );
    let board = tools.ok("sessions_list", json!({}));
    has(&board, "1 working");
    assert!(!tools.answered(waiting), "{}", tools.client.piped.stdout());

    // The session ends while it is waited for.
    let waiting = tools.send(
        "session_wait",
        json!({ "sessions": [b, a], "timeout_seconds": 600 }),
    );
    // (b is idle: that alone ends this wait.)
    let (ok, text) = tools.result(waiting);
    assert!(ok && text.starts_with("Turn over:"), "{text}");
    let waiting = tools.send(
        "session_wait",
        json!({ "sessions": [a], "timeout_seconds": 600 }),
    );
    let ping = tools.client.send("ping", json!({}));
    tools.client.answer_to(ping);
    slow.kill();
    let (ok, text) = tools.result(waiting);
    assert!(ok, "{text}");
    has(&text, "Ended:");
    has(
        &text,
        &format!("(pid {}) in {a} is no longer running", slow.pid()),
    );
    // The command it was running is not the session's to end any more.
    std::fs::write(home.join("go"), "").unwrap();

    // A client that goes away in the middle of a wait ends the server.
    tools.ok("session_send", json!({ "session": b, "text": "now hold" }));
    wait_until("the command to start", || other.join("started").exists());
    tools.send(
        "session_wait",
        json!({ "sessions": [b], "timeout_seconds": 600 }),
    );
    let ping = tools.client.send("ping", json!({}));
    tools.client.answer_to(ping);
    tools.finish();
    // The session it waited on goes on.
    assert!(alive(quick.pid()));
    std::fs::write(other.join("go"), "").unwrap();
    quick.wait_for("done: hold");
    assert_eq!(quick.finish(), 0, "{}", quick.stderr());
    assert!(ateliers_in(&home).is_empty());
    assert!(ateliers_in(&other).is_empty());
}

// ---------------------------------------------------------------- answers

/// A question is shown whole, answered by its id with what it offers, and
/// answered once: what does not fit it is refused and leaves it standing.
#[test]
fn a_question_is_answered_by_its_id() {
    let mock = model();
    let home = project("question");
    let mut repl = Piped::repl(&mock, &home, &home);
    let mut tools = Tools::start(&mock, &home, &[]);
    let dir = path(&home);

    tools.ok(
        "session_send",
        json!({ "session": dir, "text": "please choose" }),
    );
    let asked = tools.wait(dir);
    assert!(asked.starts_with("Needs attention:"), "{asked}");
    has(&asked, "state: question — needs attention");
    has(&asked, "): Which database?");
    has(&asked, "1. \"SQLite\" — one file");
    has(&asked, "2. \"Postgres\"");
    has(&asked, "answer with session_answer");
    let id = request_id(&asked);
    let board = tools.ok("sessions_list", json!({}));
    has(&board, "1 session · 1 waiting for an answer · 0 working");
    has(&board, &format!("question (request {id}): Which database?"));
    let read = tools.ok("session_read", json!({ "session": dir }));
    has(&read, &format!("question (request {id}): Which database?"));

    // What does not fit the question is not sent, and it stays up.
    let answer = |request: u64, with: Value| {
        let mut arguments = json!({ "session": dir, "request": request });
        for (key, value) in with.as_object().unwrap() {
            arguments[key] = value.clone();
        }
        arguments
    };
    let err = tools.refused("session_answer", answer(id, json!({ "labels": ["MySQL"] })));
    has(&err, "\"MySQL\" is not an option of this question");
    has(&err, "Nothing was answered");
    has(&err, "2. \"Postgres\"");
    let err = tools.refused(
        "session_answer",
        answer(id, json!({ "labels": ["SQLite", "Postgres"] })),
    );
    has(&err, "Nothing was answered");
    let err = tools.refused(
        "session_answer",
        answer(id, json!({ "labels": ["SQLite"], "text": "or files" })),
    );
    has(&err, "exactly one of `labels`, `text` or `decline`");
    let err = tools.refused("session_answer", answer(id, json!({})));
    has(&err, "exactly one of `labels`, `text` or `decline`");
    let err = tools.refused(
        "session_answer",
        json!({ "session": dir, "labels": ["SQLite"] }),
    );
    has(&err, "missing required argument 'request'");
    // An answer for another request does not land on this one.
    let err = tools.refused(
        "session_answer",
        answer(id + 1, json!({ "labels": ["SQLite"] })),
    );
    has(
        &err,
        &format!("request {} is not a question waiting", id + 1),
    );
    has(&err, &format!("question (request {id})"));
    has(&err, "Nothing was done");
    // Nor a decision meant for a tool call.
    let err = tools.refused(
        "session_approve",
        json!({ "session": dir, "request": id, "decision": "once" }),
    );
    has(
        &err,
        &format!("request {id} is not a tool approval waiting"),
    );
    // It is still the one thing the session waits for, and is not news to
    // a wait that was told of it.
    let waited = tools.ok(
        "session_wait",
        json!({ "sessions": [dir], "skip_pending": true, "timeout_seconds": 1 }),
    );
    assert!(waited.starts_with("Timed out after 1 s."), "{waited}");
    has(
        &waited,
        &format!("still waiting for the answer to request {id}"),
    );
    assert_eq!(mock.requests(), 1);

    let done = tools.ok(
        "session_answer",
        answer(id, json!({ "labels": ["postgres"] })),
    );
    has(&done, &format!("Answered request {id}"));
    has(&done, ": Postgres.");
    let over = tools.wait(dir);
    assert!(over.starts_with("Turn over:"), "{over}");
    has(&over, "done: choose");
    has(&mock.bodies()[1], "Postgres");
    let err = tools.refused(
        "session_answer",
        answer(id, json!({ "labels": ["SQLite"] })),
    );
    has(&err, "no request is waiting");

    // An answer of one's own, and none at all.
    tools.ok(
        "session_send",
        json!({ "session": dir, "text": "again choose" }),
    );
    let id = request_id(&tools.wait(dir));
    let done = tools.ok(
        "session_answer",
        answer(id, json!({ "text": "plain files" })),
    );
    has(&done, ": plain files.");
    assert!(tools.wait(dir).starts_with("Turn over:"));
    has(&mock.bodies()[3], "plain files");
    tools.ok(
        "session_send",
        json!({ "session": dir, "text": "now choose" }),
    );
    let id = request_id(&tools.wait(dir));
    let done = tools.ok("session_answer", answer(id, json!({ "decline": true })));
    has(&done, ": declined.");
    assert!(tools.wait(dir).starts_with("Turn over:"));
    assert_eq!(mock.requests(), 6);

    assert_eq!(repl.finish(), 0, "{}", repl.stderr());
    tools.finish();
    assert!(ateliers_in(&home).is_empty());
}

/// A tool approval is the agent's to decide unless the operator kept it:
/// it is shown what would run and what the session thinks of it, and its
/// three choices are the operator's own.
#[test]
fn a_tool_approval_is_decided_once_always_or_denied() {
    let mock = model();
    let home = project("approval");
    let mut repl = asking_repl(&mock, &home, &home);
    let mut tools = Tools::start(&mock, &home, &[]);
    let dir = path(&home);
    let ran = || std::fs::read_to_string(home.join("decision")).unwrap_or_default();

    let spec = tools.spec("session_approve");
    assert_eq!(
        spec["inputSchema"]["properties"]["decision"]["enum"],
        json!(["once", "always", "deny"])
    );
    has(spec["description"].as_str().unwrap(), "atelier.toml");

    tools.ok(
        "session_send",
        json!({ "session": dir, "text": "please run" }),
    );
    let asked = tools.wait(dir);
    assert!(asked.starts_with("Needs attention:"), "{asked}");
    has(&asked, "state: approval — needs attention");
    has(&asked, "the session asks to run the tool `bash`");
    has(
        &asked,
        "arguments: {\"command\":\"echo ran >> decision && chmod u+r decision\"}",
    );
    has(&asked, "risk: changes file permissions/ownership");
    has(&asked, "decide with session_approve: once, always or deny");
    let id = request_id(&asked);
    assert_eq!(ran(), "");

    let decide = |request: u64, decision: &str| json!({ "session": dir, "request": request, "decision": decision });
    let err = tools.refused("session_approve", decide(id, "maybe"));
    has(&err, "'decision' must be once, always or deny");
    let err = tools.refused("session_approve", decide(id + 5, "once"));
    has(
        &err,
        &format!("request {} is not a tool approval waiting", id + 5),
    );
    has(&err, "Nothing was done");
    let err = tools.refused(
        "session_approve",
        json!({ "session": dir, "decision": "once" }),
    );
    has(&err, "missing required argument 'request'");
    let err = tools.refused(
        "session_answer",
        json!({ "session": dir, "request": id, "labels": ["yes"] }),
    );
    has(&err, &format!("request {id} is not a question waiting"));
    assert_eq!(ran(), "");

    // Denied: nothing runs, and the model is told.
    let denied = tools.ok("session_approve", decide(id, "deny"));
    has(&denied, "Denied `bash`");
    assert!(tools.wait(dir).starts_with("Turn over:"));
    assert_eq!(ran(), "");
    has(&mock.bodies()[1], "denied");
    let err = tools.refused("session_approve", decide(id, "once"));
    has(&err, "no request is waiting");

    // Once: this call runs, and the next asks again.
    tools.ok(
        "session_send",
        json!({ "session": dir, "text": "again run" }),
    );
    let id = request_id(&tools.wait(dir));
    let allowed = tools.ok("session_approve", decide(id, "once"));
    has(&allowed, "Allowed `bash` once");
    assert!(tools.wait(dir).starts_with("Turn over:"));
    assert_eq!(ran(), "ran\n");

    // Always, where no narrow rule fits the call: it runs, once.
    tools.ok(
        "session_send",
        json!({ "session": dir, "text": "third run" }),
    );
    let asked = tools.wait(dir);
    assert!(asked.starts_with("Needs attention:"), "{asked}");
    let allowed = tools.ok("session_approve", decide(request_id(&asked), "always"));
    has(&allowed, "from now on");
    has(&allowed, "where one fits");
    assert!(tools.wait(dir).starts_with("Turn over:"));
    assert_eq!(ran(), "ran\nran\n");
    assert!(!home.join("atelier.toml").exists());

    // Always, where one does: the project gains the rule, and the next
    // call like it is not asked about.
    tools.ok(
        "session_send",
        json!({ "session": dir, "text": "please touch" }),
    );
    let asked = tools.wait(dir);
    assert!(asked.starts_with("Needs attention:"), "{asked}");
    has(&asked, "arguments: {\"command\":\"touch touched\"}");
    lacks(&asked, "risk:");
    assert!(!home.join("touched").exists());
    tools.ok("session_approve", decide(request_id(&asked), "always"));
    assert!(tools.wait(dir).starts_with("Turn over:"));
    assert!(home.join("touched").exists());
    let rules = std::fs::read_to_string(home.join("atelier.toml")).unwrap_or_default();
    has(&rules, "[permissions]");
    has(&rules, "bash(touch");
    std::fs::remove_file(home.join("touched")).unwrap();
    tools.ok(
        "session_send",
        json!({ "session": dir, "text": "again touch" }),
    );
    let over = tools.wait(dir);
    assert!(over.starts_with("Turn over:"), "{over}");
    assert!(home.join("touched").exists());

    assert_eq!(repl.finish(), 0, "{}", repl.stderr());
    tools.finish();
    assert!(ateliers_in(&home).is_empty());
}

/// The operator keeps approvals to themselves with a flag or in their own
/// configuration: the agent is then told what is asked and that it is not
/// its to decide, and the request waits. A project's file changes nothing
/// either way. The flag is for as long as the server runs, and the server
/// describes itself by it; the file is read at each decision (see
/// `the_approvals_switch_is_read_at_each_decision`), so a server that
/// follows it describes both states.
#[test]
fn approvals_stay_with_the_operator_when_switched_off() {
    let mock = model();
    let home = project("kept");
    let work = project("kept-work");
    let mut repl = asking_repl(&mock, &home, &work);
    let dir = path(&work);
    let ran = || work.join("decision").exists();
    let mut tools = Tools::start(&mock, &home, &[]);
    tools.ok(
        "session_send",
        json!({ "session": dir, "text": "please run" }),
    );
    let id = request_id(&tools.wait(dir));
    let decide = json!({ "session": dir, "request": id, "decision": "once" });

    // What a server that keeps them says, however it was told to.
    let kept = |tools: &mut Tools, flag: bool| {
        let spec = tools.spec("session_approve");
        let about = spec["description"].as_str().unwrap();
        if flag {
            has(
                &tools.instructions,
                "Tool approvals are the operator's to decide",
            );
            lacks(&tools.instructions, "session_approve");
            has(about, "switched off (`--no-approvals`)");
            assert!(spec["inputSchema"]["properties"]["decision"].is_null());
        } else {
            has(&tools.instructions, "can change that while you work");
            has(
                &tools.instructions,
                "one that is the operator's is to be reported and left pending",
            );
            has(about, "`[manager] approvals = false`");
            has(about, "this tool decides nothing");
            assert!(spec["inputSchema"]["properties"]["decision"].is_object());
        }
        let board = tools.ok("sessions_list", json!({}));
        has(&board, &format!("approval (request {id})"));
        has(
            &board,
            "the operator decides this one (in Atelier Manager: w, then Enter)",
        );
        lacks(&board, "session_approve");
        for arguments in [decide.clone(), json!({ "session": dir })] {
            let err = tools.refused("session_approve", arguments);
            has(&err, "tool approvals are the operator's");
            has(&err, "nothing was decided");
            has(&err, "w, then Enter");
            has(&err, &format!("approval (request {id})"));
            has(&err, "the tool `bash`");
            has(&err, "echo ran >> decision");
            has(&err, "risk: changes file permissions/ownership");
        }
        assert!(!ran());
        let board = tools.ok("sessions_list", json!({}));
        has(&board, "1 waiting for an answer");
    };

    let mut flagged = Tools::start(&mock, &home, &["--no-approvals"]);
    kept(&mut flagged, true);
    flagged.finish();

    let off = "[manager]\napprovals = false\n";
    let mut configured = Tools::configured(&mock, &home, &home, "off", off);
    kept(&mut configured, false);
    configured.finish();

    // The flag is not undone by a file that says yes.
    let on = "[manager]\napprovals = true\n";
    let mut cmd = Tools::command(&mock, &home, &home, &["--no-approvals"]);
    cmd.env("XDG_CONFIG_HOME", user_config(&home, "flag-on", on));
    let mut flagged = Tools::spawn(cmd);
    kept(&mut flagged, true);
    flagged.finish();

    // A project's file cannot hand them over…
    let lenient = project("kept-lenient");
    std::fs::write(
        lenient.join("atelier.toml"),
        "[manager]\napprovals = true\n",
    )
    .unwrap();
    let mut configured = Tools::configured(&mock, &home, &lenient, "off-still", off);
    kept(&mut configured, false);
    configured.finish();

    // A file of the operator's that cannot be read may have said no.
    let mut broken = Tools::configured(&mock, &home, &home, "broken", "[manager\n");
    kept(&mut broken, false);
    has(
        &broken.client.piped.stderr(),
        "tool approvals stay with the operator until the file can be read",
    );
    let err = broken.refused("session_approve", decide.clone());
    has(
        &err,
        "tool approvals are the operator's until their settings can be read",
    );
    broken.finish();

    // …nor take them away: here the operator said nothing, and the
    // default stands.
    let strict = project("kept-strict");
    std::fs::write(
        strict.join("atelier.toml"),
        "[manager]\napprovals = false\n",
    )
    .unwrap();
    let mut default = Tools::configured(&mock, &home, &strict, "unset", "");
    let spec = default.spec("session_approve");
    lacks(spec["description"].as_str().unwrap(), "switched off");
    let mut deny = decide.clone();
    deny["decision"] = json!("deny");
    let denied = default.ok("session_approve", deny);
    has(&denied, "Denied `bash`");
    assert!(default.wait(dir).starts_with("Turn over:"));
    assert!(!ran());
    default.finish();

    // An explicit yes in the operator's own file is the default, said.
    let mut allowed = Tools::configured(&mock, &home, &home, "on", on);
    allowed.ok(
        "session_send",
        json!({ "session": dir, "text": "again run" }),
    );
    let id = request_id(&allowed.wait(dir));
    allowed.ok(
        "session_approve",
        json!({ "session": dir, "request": id, "decision": "once" }),
    );
    assert!(allowed.wait(dir).starts_with("Turn over:"));
    assert!(ran());
    allowed.finish();

    assert_eq!(repl.finish(), 0, "{}", repl.stderr());
    tools.finish();
    assert!(ateliers_in(&work).is_empty());
    assert!(ateliers_in(&home).is_empty());
}

/// `[manager] approvals` is read at each decision, not when the server
/// starts: the operator who takes approvals back, or hands them over, while
/// an agent works is obeyed at its next `session_approve` — by the same
/// server, on the request that was already waiting. A file that stops being
/// readable keeps them with the operator until it can be read again.
#[test]
fn the_approvals_switch_is_read_at_each_decision() {
    let mock = model();
    let home = project("flip");
    let work = project("flip-work");
    let mut repl = asking_repl(&mock, &home, &work);
    let dir = path(&work);
    let ran = || std::fs::read_to_string(work.join("decision")).unwrap_or_default();
    let config = user_config(&home, "flip", "");
    let set = |user: &str| {
        std::fs::write(config.join("atelier").join("atelier.toml"), user).unwrap();
    };
    let mut cmd = Tools::command(&mock, &home, &home, &[]);
    cmd.env("XDG_CONFIG_HOME", &config);
    let mut tools = Tools::spawn(cmd);
    let pid = tools.client.piped.pid();

    // Nothing said: the agent decides, and the request is shown as its own.
    tools.ok(
        "session_send",
        json!({ "session": dir, "text": "please run" }),
    );
    let asked = tools.wait(dir);
    let id = request_id(&asked);
    has(&asked, "decide with session_approve: once, always or deny");
    let decide = json!({ "session": dir, "request": id, "decision": "once" });

    // The operator takes them back: the same request is theirs now.
    set("[manager]\napprovals = false\n");
    has(
        &tools.ok("sessions_list", json!({})),
        "the operator decides this one (in Atelier Manager: w, then Enter)",
    );
    let err = tools.refused("session_approve", decide.clone());
    has(&err, "tool approvals are the operator's: answering them");
    has(&err, "nothing was decided");
    has(&err, &format!("approval (request {id})"));
    assert_eq!(ran(), "");

    // A file that cannot be read may say so still.
    set("[manager\n");
    let err = tools.refused("session_approve", decide.clone());
    has(
        &err,
        "tool approvals are the operator's until their settings can be read",
    );
    has(&err, "nothing was decided");
    has(
        &tools.ok("sessions_list", json!({})),
        "the operator decides this one",
    );
    assert_eq!(ran(), "");

    // Handed over again: the request that waited all along is decided.
    set("[manager]\napprovals = true\n");
    has(
        &tools.ok("sessions_list", json!({})),
        "decide with session_approve: once, always or deny",
    );
    has(&tools.ok("session_approve", decide), "Allowed `bash` once");
    assert!(tools.wait(dir).starts_with("Turn over:"));
    assert_eq!(ran(), "ran\n");

    // And back, for the next one.
    set("[manager]\napprovals = false\n");
    tools.ok(
        "session_send",
        json!({ "session": dir, "text": "again run" }),
    );
    let asked = tools.wait(dir);
    has(&asked, "the operator decides this one");
    let decide = json!({ "session": dir, "request": request_id(&asked), "decision": "once" });
    has(
        &tools.refused("session_approve", decide.clone()),
        "nothing was decided",
    );
    assert_eq!(ran(), "ran\n");
    std::fs::remove_file(config.join("atelier").join("atelier.toml")).unwrap();
    has(&tools.ok("session_approve", decide), "Allowed `bash` once");
    assert!(tools.wait(dir).starts_with("Turn over:"));
    assert_eq!(ran(), "ran\nran\n");

    // One server all along.
    assert_eq!(tools.client.piped.pid(), pid);
    assert_eq!(repl.finish(), 0, "{}", repl.stderr());
    tools.finish();
    assert!(ateliers_in(&work).is_empty());
    assert!(ateliers_in(&home).is_empty());
}

/// What a session asks is read from its owner's status: listing it and
/// waiting for it attach to nothing, so a session at a terminal is not told
/// of a remote each time an agent looks. Answering is what attaches.
#[test]
fn what_a_session_asks_is_read_without_attaching() {
    let mock = model();
    let home = project("quiet");
    let mut term = Term::start(&mock, &home, &home, &["--foreground"]);
    wait_until("the terminal to own its session and take remotes", || {
        let Some(owner) = record(&home, &home).filter(|r| r["pid"] == term.pid()) else {
            return false;
        };
        owner_status(&owner).is_some_and(|status| status["remote"] == true)
    });
    term.wait_for("/help for commands");
    term.line("please choose");
    term.wait_for("Which database?");
    let dir = path(&home);

    // Its status says what it asks, whole.
    let owner = record(&home, &home).unwrap();
    let status = owner_status(&owner).unwrap();
    let asked = &status["requests"][0];
    assert_eq!(asked["kind"], "question", "{status}");
    assert_eq!(asked["id"], status["pending"]["id"], "{status}");
    assert_eq!(asked["params"]["question"], "Which database?", "{status}");
    assert_eq!(asked["params"]["options"][0]["description"], "one file");

    let mut tools = Tools::start(&mock, &home, &[]);
    for _ in 0..3 {
        let board = tools.ok("sessions_list", json!({}));
        has(&board, "): Which database?");
        has(&board, "1. \"SQLite\" — one file");
        has(&board, "2. \"Postgres\"");
        let asked = tools.wait(dir);
        assert!(asked.starts_with("Needs attention:"), "{asked}");
        has(&asked, "1. \"SQLite\" — one file");
    }
    let shown = term.text();
    lacks(&shown, "attached");
    lacks(&shown, "detached");

    // The answer goes over an attachment, which the terminal is told of.
    let id = request_id(&tools.wait(dir));
    tools.ok(
        "session_answer",
        json!({ "session": dir, "request": id, "labels": ["Postgres"] }),
    );
    term.wait_for("remote 1 attached");
    term.wait_for("done: choose");
    let status = owner_status(&owner).unwrap();
    assert_eq!(status["requests"], json!([]), "{status}");

    term.line("/quit");
    assert_eq!(term.exit(), 0);
    tools.finish();
    assert!(ateliers_in(&home).is_empty());
}

// --------------------------------------------------------- other sessions

/// A program's session takes Manager's answers and nothing else; one with
/// a controller of its own takes nothing. Both are told, not found out.
#[test]
fn a_programs_session_takes_answers_only_and_a_view_only_one_nothing() {
    let mock = model();
    let home = project("program");
    let viewed = project("program-view");
    let mut program = Client::serve(
        &mock,
        &home,
        &home,
        &["--manager-requests", "--approval-timeout", "30"],
    );
    program.result("initialize", json!({}));
    let mut closed = Client::serve(&mock, &home, &viewed, &[]);
    closed.result("initialize", json!({}));
    let (program_pid, closed_pid) = (program.piped.pid(), closed.piped.pid());
    wait_until("both sessions owned", || {
        record(&home, &home).is_some() && record(&home, &viewed).is_some()
    });
    let mut tools = Tools::start(&mock, &home, &[]);
    let (dir, view) = (path(&home), path(&viewed));

    let board = tools.ok("sessions_list", json!({}));
    has(&board, "kind: serve · access: answers only");
    has(&board, "kind: serve · access: view only");

    // The program's session: its work is its program's.
    for (tool, arguments) in [
        (
            "session_send",
            json!({ "session": dir, "text": "say stray" }),
        ),
        (
            "session_send",
            json!({ "session": dir, "text": "say stray", "steer": true }),
        ),
        ("session_interrupt", json!({ "session": dir })),
    ] {
        let err = tools.refused(tool, arguments);
        has(&err, &format!("(pid {program_pid}) takes answers only"));
        has(&err, "Nothing was done");
    }
    for ending in ["session_close", "session_stop"] {
        let err = tools.refused(ending, json!({ "session": dir }));
        has(&err, "is not a background session (its kind is serve)");
        has(&err, "Nothing was done");
    }
    // Its requests are Manager's to answer.
    program.result("turn/start", json!({ "text": "please choose" }));
    let asked = tools.wait(dir);
    assert!(asked.starts_with("Needs attention:"), "{asked}");
    has(&asked, "access: answers only");
    let id = request_id(&asked);
    let read = tools.ok("session_read", json!({ "session": dir }));
    has(&read, &format!("question (request {id}): Which database?"));
    tools.ok(
        "session_answer",
        json!({ "session": dir, "request": id, "labels": ["SQLite"] }),
    );
    assert_eq!(program.notification("turn/ended")["status"], "completed");
    has(&mock.bodies()[1], "SQLite");
    program.result("turn/start", json!({ "text": "please run" }));
    let asked = tools.wait(dir);
    has(&asked, "the session asks to run the tool `bash`");
    let allowed = tools.ok(
        "session_approve",
        json!({ "session": dir, "request": request_id(&asked), "decision": "once" }),
    );
    has(&allowed, "Allowed `bash` once");
    assert_eq!(program.notification("turn/ended")["status"], "completed");
    assert_eq!(
        std::fs::read_to_string(home.join("decision")).unwrap(),
        "ran\n"
    );
    // None of it went to the program in the session's place.
    lacks(&program.piped.stdout(), "question/request");
    lacks(&program.piped.stdout(), "approval/request");

    // The session with its own controller: the board is all there is.
    let read = tools.ok("session_read", json!({ "session": view }));
    has(&read, "view only: only what the board shows can be read");
    for (tool, arguments) in [
        (
            "session_send",
            json!({ "session": view, "text": "say stray" }),
        ),
        ("session_interrupt", json!({ "session": view })),
        (
            "session_answer",
            json!({ "session": view, "request": 1, "labels": ["SQLite"] }),
        ),
        (
            "session_approve",
            json!({ "session": view, "request": 1, "decision": "once" }),
        ),
    ] {
        let err = tools.refused(tool, arguments);
        has(&err, &format!("(pid {closed_pid}) is view only"));
        has(&err, "Nothing was done");
    }
    for ending in ["session_close", "session_stop"] {
        let err = tools.refused(ending, json!({ "session": view }));
        has(&err, "is not a background session (its kind is serve)");
        has(&err, "Nothing was done");
    }
    assert!(alive(program_pid) && alive(closed_pid));

    assert!(!mock.prompts().iter().any(|p| p.contains("stray")));
    assert_eq!(program.piped.finish(), 0, "{}", program.piped.stderr());
    assert_eq!(closed.piped.finish(), 0, "{}", closed.piped.stderr());
    tools.finish();
    assert!(ateliers_in(&home).is_empty());
    assert!(ateliers_in(&viewed).is_empty());
}

// ------------------------------------------------------ in the background

/// A background session is started in a directory — here from a copy of a
/// saved conversation — works like any other, outlives the server that
/// started it, and is closed only when it has nothing left to do.
#[test]
fn a_background_session_is_started_used_and_closed_when_idle() {
    let mock = model();
    let home = project("background");
    let _guard = Managed(&home);
    let dir = path(&home);
    let mut tools = Tools::start(&mock, &home, &[]);

    // Nothing runs yet, not even a coordinator: starting brings one up,
    // and a new conversation where the directory has none.
    let none = tools.ok("saved_conversations", json!({ "directory": dir }));
    has(&none, "No saved conversations in");
    assert!(coordinator_pid(&home).is_none());
    let started = tools.ok("session_start", json!({ "directory": dir }));
    has(&started, "Started a background session");
    let first = record(&home, &home).expect("an owner")["pid"].clone();
    let first = first.as_u64().unwrap() as u32;
    tools.ok(
        "session_send",
        json!({ "session": dir, "text": "say savedviolet" }),
    );
    assert!(tools.wait(dir).starts_with("Turn over:"));
    tools.ok("session_close", json!({ "session": dir }));
    wait_until("the first session to be gone", || {
        !alive(first) && record(&home, &home).is_none()
    });
    let saved = tools.ok("saved_conversations", json!({ "directory": dir }));
    has(&saved, "1 saved conversation in");
    has(&saved, "savedviolet");
    let original = saved.lines().find(|l| l.contains(" · 1 turn · ")).unwrap();
    let original = original.split(" · ").next().unwrap().to_string();

    let err = tools.refused(
        "session_start",
        json!({ "directory": dir, "resume": original, "fork": original }),
    );
    has(&err, "give `resume` or `fork`, not both");
    let err = tools.refused(
        "session_start",
        json!({ "directory": home.join("nowhere") }),
    );
    has(&err, "is not a directory that can be opened");
    assert!(record(&home, &home).is_none());

    let started = tools.ok(
        "session_start",
        json!({ "directory": dir, "fork": original }),
    );
    has(&started, "Started a background session");
    has(&started, "kind: background · access: full");
    let owner = record(&home, &home).expect("an owner");
    assert_eq!(owner["kind"], "managed");
    let pid = owner["pid"].as_u64().unwrap() as u32;
    has(&started, &format!("· pid {pid} · {dir}"));
    // The directory is taken: its session is the one to use.
    let err = tools.refused("session_start", json!({ "directory": dir }));
    has(&err, "a session is already running in");
    has(&err, &format!("(pid {pid}), a background session"));
    has(&err, "Nothing was started");
    assert_eq!(record(&home, &home).unwrap(), owner);

    // It continues the copy, and the original is as it was.
    tools.ok(
        "session_send",
        json!({ "session": dir, "text": "say branchviolet" }),
    );
    let over = tools.wait(dir);
    assert!(over.starts_with("Turn over:"), "{over}");
    has(&over, "re: branchviolet");
    let read = tools.ok("session_read", json!({ "session": pid, "history": 10 }));
    has(&read, "user: say savedviolet");
    has(&read, "assistant: re: branchviolet");
    let saved = tools.ok("saved_conversations", json!({ "directory": dir }));
    has(&saved, "2 saved conversations in");
    has(&saved, &format!("forked from {original}"));
    has(&saved, &format!("{original} · "));

    // It outlives the server that started it.
    tools.finish();
    assert!(alive(pid));
    let mut tools = Tools::start(&mock, &home, &[]);
    let board = tools.ok("sessions_list", json!({}));
    has(&board, &format!("· pid {pid} · {dir}"));
    has(&board, "last reply, its start: re: branchviolet");

    // Its commands run on a terminal of its own: stopping the turn kills
    // the one in progress.
    tools.ok(
        "session_send",
        json!({ "session": dir, "text": "now hold" }),
    );
    wait_until("the command to start", || home.join("started").exists());
    let stopped = tools.ok("session_interrupt", json!({ "session": dir }));
    has(&stopped, "Asked turn");
    assert!(tools.wait(dir).starts_with("Turn over:"));
    assert!(!home.join("go").exists());
    std::fs::remove_file(home.join("started")).unwrap();

    // Busy, it is not closed.
    tools.ok(
        "session_send",
        json!({ "session": dir, "text": "please hold" }),
    );
    wait_until("the command to start", || home.join("started").exists());
    let err = tools.refused("session_close", json!({ "session": dir }));
    has(&err, "was not closed");
    has(&err, "Nothing was stopped");
    assert!(alive(pid));
    std::fs::write(home.join("go"), "").unwrap();
    assert!(tools.wait(dir).starts_with("Turn over:"));
    // Nor is it while it waits for an answer.
    tools.ok(
        "session_send",
        json!({ "session": dir, "text": "please choose" }),
    );
    let id = request_id(&tools.wait(dir));
    let err = tools.refused("session_close", json!({ "session": dir }));
    has(&err, "was not closed");
    assert!(alive(pid));
    tools.ok(
        "session_answer",
        json!({ "session": dir, "request": id, "decline": true }),
    );
    assert!(tools.wait(dir).starts_with("Turn over:"));

    let closed = tools.ok("session_close", json!({ "session": dir }));
    has(&closed, "Closed ");
    has(&closed, &format!("(pid {pid})"));
    has(&closed, "Its conversation is saved");
    wait_until("the session's process to be gone", || !alive(pid));
    wait_until("the directory to be released", || {
        record(&home, &home).is_none()
    });
    let board = tools.ok("sessions_list", json!({}));
    lacks(&board, &format!("pid {pid}"));
    let err = tools.refused("session_close", json!({ "session": dir }));
    has(&err, "no session is running");

    // The original is resumed by its id, and has not heard of the copy.
    tools.ok(
        "session_start",
        json!({ "directory": dir, "resume": original }),
    );
    let resumed = record(&home, &home).expect("an owner")["pid"].clone();
    let resumed = resumed.as_u64().unwrap() as u32;
    let read = tools.ok("session_read", json!({ "session": dir, "history": 10 }));
    has(&read, &format!("conversation: {original}"));
    has(&read, "assistant: re: savedviolet");
    lacks(&read, "branchviolet");
    tools.ok("session_close", json!({ "session": dir }));
    wait_until("the resumed session to be gone", || {
        !alive(resumed) && record(&home, &home).is_none()
    });

    // Only a background session is closed from here.
    let mut repl = Piped::repl(&mock, &home, &home);
    let err = tools.refused("session_close", json!({ "session": dir }));
    has(&err, "is not a background session (its kind is repl)");
    has(&err, "Nothing was done");
    assert!(alive(repl.pid()));
    assert_eq!(repl.finish(), 0, "{}", repl.stderr());
    tools.finish();
    assert!(ateliers_in(&home).is_empty());
}

/// A background session that is at work is left alone by `session_close`
/// and ended by `session_stop`, the tool that says it will: the turn, the
/// command it runs and the session's process end, and the conversation is
/// there to carry on from. Nothing else is stopped from here.
#[test]
fn a_background_session_at_work_is_ended_only_by_session_stop() {
    let mock = model();
    let home = project("stop");
    let _guard = Managed(&home);
    let dir = path(&home);
    let mut tools = Tools::start(&mock, &home, &[]);
    has(&tools.instructions, "session_stop");

    // The two ways to end a session say which is which.
    let stop = tools.spec("session_stop");
    let said = stop["description"].as_str().unwrap();
    has(said, "interrupts work in progress");
    has(
        said,
        "session_close, which only ends a session with nothing left to do, is the default",
    );
    assert_eq!(stop["annotations"]["destructiveHint"], true);
    assert_eq!(stop["inputSchema"]["required"], json!(["session"]));
    let close = tools.spec("session_close");
    has(close["description"].as_str().unwrap(), "nothing left to do");

    tools.ok("session_start", json!({ "directory": dir }));
    let owner = record(&home, &home).expect("an owner");
    assert_eq!(owner["kind"], "managed");
    let pid = owner["pid"].as_u64().unwrap() as u32;
    tools.ok(
        "session_send",
        json!({ "session": dir, "text": "say alpha" }),
    );
    assert!(tools.wait(dir).starts_with("Turn over:"));
    tools.ok(
        "session_send",
        json!({ "session": dir, "text": "please hold" }),
    );
    let shell = pid_in(&home.join("started"));
    assert!(alive(shell));

    // At work, it is not closed.
    let err = tools.refused("session_close", json!({ "session": dir }));
    has(&err, "was not closed");
    has(&err, "Nothing was stopped");
    assert!(alive(pid) && alive(shell));

    let stopped = tools.ok("session_stop", json!({ "session": dir }));
    has(&stopped, "Stopped ");
    has(&stopped, &format!("(pid {pid}): its process has ended"));
    has(&stopped, "Ended with it: turn 2, cut short");
    has(&stopped, "Its conversation is saved");
    assert!(!alive(pid));
    wait_until("the command it was running to be gone", || !alive(shell));
    wait_until("the directory to be released", || {
        record(&home, &home).is_none()
    });
    // The command was killed, not let go, and no atelier is left in the
    // directory but the server that was asked.
    assert!(!home.join("go").exists());
    assert_eq!(ateliers_in(&home), vec![tools.client.piped.pid()]);
    let board = tools.ok("sessions_list", json!({}));
    lacks(&board, &format!("pid {pid}"));
    let err = tools.refused("session_stop", json!({ "session": dir }));
    has(&err, "no session is running");
    // The turn that was cut reached the model once, and no further.
    assert_eq!(
        mock.prompts().iter().filter(|p| p.contains("hold")).count(),
        1
    );

    // The conversation carries on in a new session, from what was saved.
    tools.ok("session_start", json!({ "directory": dir }));
    let next = record(&home, &home).expect("an owner")["pid"].clone();
    let next = next.as_u64().unwrap() as u32;
    assert_ne!(next, pid);
    let read = tools.ok("session_read", json!({ "session": dir, "history": 10 }));
    has(&read, "user: say alpha");
    has(&read, "assistant: re: alpha");
    // Idle, it is stopped as well — and says there was nothing to cut.
    let stopped = tools.ok("session_stop", json!({ "session": next }));
    has(&stopped, "It was idle");
    assert!(!alive(next));
    wait_until("the directory to be released", || {
        record(&home, &home).is_none()
    });

    // Only a background session is stopped from here: not one that runs in
    // its own program's process, at work or not.
    let mut repl = Piped::repl(&mock, &home, &home);
    std::fs::remove_file(home.join("started")).unwrap();
    tools.ok(
        "session_send",
        json!({ "session": dir, "text": "again hold" }),
    );
    let shell = pid_in(&home.join("started"));
    let err = tools.refused("session_stop", json!({ "session": dir }));
    has(&err, "is not a background session (its kind is repl)");
    has(&err, "Nothing was done");
    assert!(alive(repl.pid()) && alive(shell));
    std::fs::write(home.join("go"), "").unwrap();
    let over = tools.wait(dir);
    assert!(over.starts_with("Turn over:"), "{over}");
    has(&over, "done: hold");
    assert_eq!(repl.finish(), 0, "{}", repl.stderr());
    tools.finish();
    assert!(ateliers_in(&home).is_empty());
}
