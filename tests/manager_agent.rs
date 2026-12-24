//! The Manager agent (`docs/manager.md`), end to end: a real one, started
//! by an order from the shell or from the dashboard, whose model is a
//! scripted stand-in, directing real sessions whose model is another.
//!
//! What is checked each time is what happened to the sessions — the prompt
//! one received, the file a tool call wrote or did not, the process that is
//! still there — and what the operator was told.
//!
//! The Manager agent is a background session: detached from whoever
//! started it, by design. Every test closes its own as Atelier Manager
//! does, and what a failed test left is killed with its [`Project`].

#![cfg(all(target_os = "linux", feature = "tui"))]
#![allow(dead_code)]

#[path = "support/sessions.rs"]
mod sessions;

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};
use sessions::*;

// ------------------------------------------------------------ the models

/// Whether a chat request is the Manager agent's: it is the one with the
/// Manager tools.
fn from_agent(request: &Value) -> bool {
    let tools = request["tools"].as_array();
    (tools.into_iter().flatten()).any(|t| t["function"]["name"] == "sessions_list")
}

/// The names of the tools a chat request offers the model.
fn offered(body: &str) -> Vec<String> {
    let request: Value = serde_json::from_str(body).unwrap();
    let tools = request["tools"].as_array().cloned().unwrap_or_default();
    (tools.iter())
        .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
        .collect()
}

/// The system prompt of a chat request.
fn system(body: &str) -> String {
    let request: Value = serde_json::from_str(body).unwrap();
    let messages = request["messages"].as_array().cloned().unwrap_or_default();
    let system = messages.iter().find(|m| m["role"] == "system");
    system
        .and_then(|m| m["content"].as_str())
        .unwrap_or_default()
        .to_string()
}

/// One model for everyone, told apart by the tools it is offered.
///
/// As the Manager agent it does what its order spells out: `STEPS:` and a
/// JSON list of tool calls (`{"tool": …, "arguments": …}`), made one after
/// the other, then a reply that is `report:` and every result. `"$request"`
/// in a call's arguments stands for the request id the result before it
/// showed. Any other prompt — news of a session — is answered `heard:` and
/// its first line.
///
/// As a session it does what the last word it was told says: `hold` runs a
/// command that waits for the test, `choose` asks a question, `run` calls
/// a tool that needs approval; anything else is echoed (`re:`). After a
/// tool's result it says `done:` and that word.
fn model() -> Mock {
    Mock::scripted(|n, body| {
        let request: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        let id = format!("call_{n}");
        if from_agent(&request) {
            return direct(&id, &request);
        }
        let said = last_user(body);
        let word = said.split_whitespace().last().unwrap_or("");
        if after_tool(body) {
            return answer(&format!("done: {word}"));
        }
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
            "run" => tool_call(&id, "bash", json!({ "command": "echo ran >> decision" })),
            _ => answer(&format!("re: {word}")),
        }
    })
}

/// The Manager agent's next step (see [`model`]).
fn direct(id: &str, request: &Value) -> Vec<u8> {
    let messages = request["messages"].as_array().cloned().unwrap_or_default();
    let prompt = messages.iter().rposition(|m| m["role"] == "user");
    let said = prompt
        .and_then(|at| messages[at]["content"].as_str())
        .unwrap_or_default();
    let results: Vec<&str> = (messages.iter().skip(prompt.map_or(0, |at| at + 1)))
        .filter(|m| m["role"] == "tool")
        .filter_map(|m| m["content"].as_str())
        .collect();
    let Some((_, plan)) = said.split_once("STEPS:") else {
        let line = said.lines().find(|l| l.contains("[Atelier Manager]"));
        let line = line.or(said.lines().last()).unwrap_or_default();
        return answer(&format!("heard: {line}"));
    };
    let steps: Vec<Value> = serde_json::from_str(plan.trim()).expect("the order's steps");
    let Some(step) = steps.get(results.len()) else {
        return answer(&format!("report: {}", results.join("\n---\n")));
    };
    let mut arguments = step["arguments"].to_string();
    if let Some(shown) = results.last().and_then(|r| r.split("(request ").nth(1)) {
        let request = shown.split(')').next().unwrap();
        arguments = arguments.replace("\"$request\"", request);
    }
    let arguments = serde_json::from_str(&arguments).expect("the step's arguments");
    tool_call(
        id,
        step["tool"].as_str().expect("the step's tool"),
        arguments,
    )
}

/// An order that spells out the Manager agent's tool calls.
fn steps(steps: Value) -> String {
    format!("STEPS: {steps}")
}

// ------------------------------------------------------------ the shell

/// `atelier manager order <args>` for the operator whose project is
/// `home`, to its end: its exit status, what it printed and what it said.
fn order(mock: &Mock, home: &Path, args: &[&str]) -> (i32, String, String) {
    ordered(order_command(mock, home, args))
}

fn order_command(mock: &Mock, home: &Path, args: &[&str]) -> Command {
    let mut all = vec!["manager", "order"];
    all.extend_from_slice(args);
    atelier(mock, home, home, &all)
}

fn ordered(cmd: Command) -> (i32, String, String) {
    let mut piped = Piped::spawn(cmd);
    let code = piped.finish();
    (code, piped.stdout(), piped.stderr())
}

/// The record of the Manager agent's session, when it is running.
fn agent(home: &Path) -> Option<Value> {
    record(home, &agent_dir(home))
}

/// The pid of the Manager agent, which is running.
fn agent_pid(home: &Path) -> u32 {
    let owner = agent(home).expect("the Manager agent to be running");
    owner["pid"].as_u64().unwrap() as u32
}

/// The operator's own `atelier.toml`, before anything of theirs starts.
fn configure(home: &Path, user: &str) {
    let config = home.with_extension("config").join("atelier");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("atelier.toml"), user).unwrap();
}

/// Atelier Manager's board as `atelier manager --json` prints it.
fn board(mock: &Mock, home: &Path) -> Value {
    let (code, out, err) = ordered(atelier(mock, home, home, &["manager", "--json"]));
    assert_eq!(code, 0, "{err}");
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"))
}

/// The Manager agent's row of the board.
fn agent_row(mock: &Mock, home: &Path) -> Value {
    let board = board(mock, home);
    let rows = board["sessions"].as_array().cloned().unwrap_or_default();
    let found = rows.into_iter().find(|row| row["agent"] == true);
    found.unwrap_or_else(|| panic!("no Manager agent in {board}"))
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

#[track_caller]
fn has(text: &str, needle: &str) {
    assert!(text.contains(needle), "{needle:?} is not in:\n{text}");
}

#[track_caller]
fn lacks(text: &str, needle: &str) {
    assert!(!text.contains(needle), "{needle:?} is in:\n{text}");
}

/// The Manager agent's session is closed, and nothing of the test's is
/// left running.
fn end(home: &Path) {
    close_background(home, &agent_dir(home));
    assert!(ateliers_in(&agent_dir(home)).is_empty());
    assert!(ateliers_in(home).is_empty());
}

// ------------------------------------------------------------- an order

/// An order from the shell starts the Manager agent, which carries it out
/// on another session with the Manager tools and reports; the command
/// prints that report. The agent is a background session of its own — its
/// role for a prompt, the Manager tools and nothing that does a session's
/// work — that stays for the next order.
#[test]
fn an_order_from_the_shell_is_carried_out_on_another_session() {
    let mock = model();
    let home = project("order");
    let mut repl = Piped::repl(&mock, &home, &home);
    let dir = path(&home);
    assert!(agent(&home).is_none());

    let plan = steps(json!([
        { "tool": "session_send", "arguments": { "session": dir, "text": "say hello" } },
        { "tool": "session_wait", "arguments": { "sessions": [dir] } },
    ]));
    let (code, out, err) = order(&mock, &home, &[&plan]);
    assert_eq!(code, 0, "{out}\n{err}");
    // The session was told, did it, and the agent read its answer.
    assert!(
        mock.prompts().iter().any(|p| p.ends_with("say hello")),
        "{:?}",
        mock.prompts()
    );
    assert!(out.starts_with("report: "), "{out}");
    has(&out, "turn 1 started");
    has(&out, "Turn over:");
    has(&out, "last reply, its start: re: hello");
    repl.wait_for("re: hello");

    // What it is: a background session in a directory of atelier's own.
    let owner = agent(&home).expect("the Manager agent to stay");
    assert_eq!(owner["kind"], "managed");
    let pid = owner["pid"].as_u64().unwrap() as u32;
    assert!(alive(pid));
    assert_ne!(pid, repl.pid());
    assert_eq!(ateliers_in(&agent_dir(&home)), [pid]);

    // What its model was given: its role, its tools, no others.
    let bodies = mock.bodies();
    let first = (bodies.iter())
        .find(|b| from_agent(&serde_json::from_str(b).unwrap()))
        .expect("a request of the Manager agent's");
    let prompt = system(first);
    has(&prompt, "You are the Manager agent of Atelier");
    has(&prompt, "session_wait");
    let tools = offered(first);
    for name in [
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
        "ask",
        "todo",
        "memory",
    ] {
        assert!(
            tools.iter().any(|t| t == name),
            "{name} is not in {tools:?}"
        );
    }
    assert_eq!(tools.len(), 14, "{tools:?}");

    // On the board it is named, apart from the project sessions, and its
    // kind is said in the word people are shown.
    let row = agent_row(&mock, &home);
    assert_eq!(row["name"], "Manager agent");
    assert_eq!(row["kind"], "managed");
    assert_eq!(row["pid"], pid);
    let (code, list, err) = ordered(atelier(&mock, &home, &home, &["manager", "list"]));
    assert_eq!(code, 0, "{err}");
    has(&list, "Manager agent");
    has(&list, "background");
    lacks(&list, "managed");

    // The next order goes to the same one; without waiting, the command
    // says so and returns.
    let (code, out, err) = order(&mock, &home, &["--no-wait", "--", "note", "this"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "");
    has(
        &err,
        &format!("order given to the Manager agent (pid {pid}, turn 2)"),
    );
    wait_until("the second order to reach the model", || {
        mock.prompts().iter().any(|p| p.ends_with("note this"))
    });
    wait_until("the second turn to end", || {
        agent_row(&mock, &home)["reply"]
            .as_str()
            .is_some_and(|r| r.starts_with("heard: "))
    });

    // An order on standard input.
    let mut piped = Piped::spawn(order_command(&mock, &home, &[]));
    piped.line("from a pipe");
    assert_eq!(piped.finish(), 0, "{}", piped.stderr());
    has(&piped.stdout(), "heard: ");
    assert!(mock.prompts().iter().any(|p| p.ends_with("from a pipe")));
    assert_eq!(agent_pid(&home), pid);

    // No order is a usage error, and starts nothing.
    let requests = mock.requests();
    let (code, out, err) = order(&mock, &home, &[]);
    assert_eq!(code, 2, "{out}\n{err}");
    has(&err, "no order given");
    let (code, _, err) = order(&mock, &home, &["--now", "x"]);
    assert_eq!(code, 2, "{err}");
    has(&err, "unknown argument '--now'");
    assert_eq!(mock.requests(), requests);

    // Closed and started again by the next order, it is another process
    // with the same conversation.
    close_background(&home, &agent_dir(&home));
    assert!(agent(&home).is_none());
    let (code, out, err) = order(&mock, &home, &["and", "again"]);
    assert_eq!(code, 0, "{err}");
    has(&out, "heard: ");
    assert_ne!(agent_pid(&home), pid);
    let last = mock.bodies().pop().unwrap();
    let request: Value = serde_json::from_str(&last).unwrap();
    assert!(from_agent(&request));
    let earlier: Vec<&str> = (request["messages"].as_array().unwrap().iter())
        .filter(|m| m["role"] == "user")
        .filter_map(|m| m["content"].as_str())
        .collect();
    assert!(
        earlier.iter().any(|said| said.contains("say hello")),
        "{earlier:?}"
    );
    assert!(
        earlier.iter().any(|said| said.ends_with("from a pipe")),
        "{earlier:?}"
    );
    assert!(
        earlier.last().unwrap().ends_with("and again"),
        "{earlier:?}"
    );
    has(&system(&last), "You are the Manager agent of Atelier");

    assert_eq!(repl.finish(), 0, "{}", repl.stderr());
    end(&home);
}

/// There is one Manager agent per user: two orders given at once, with
/// none running, are taken by one process.
#[test]
fn two_orders_at_once_start_one_manager_agent() {
    let mock = model();
    let home = project("one");
    let mut first = Piped::spawn(order_command(
        &mock,
        &home,
        &["--no-wait", "first", "order"],
    ));
    let mut second = Piped::spawn(order_command(
        &mock,
        &home,
        &["--no-wait", "second", "order"],
    ));
    let codes = (first.finish(), second.finish());
    assert_eq!(codes, (0, 0), "{}\n{}", first.stderr(), second.stderr());
    let pid = agent_pid(&home);
    for said in [first.stderr(), second.stderr()] {
        has(
            &said,
            &format!("order given to the Manager agent (pid {pid}, "),
        );
    }
    wait_until("both orders to reach the model", || {
        let prompts = mock.prompts().join("\n");
        prompts.contains("first order") && prompts.contains("second order")
    });
    assert_eq!(ateliers_in(&agent_dir(&home)), [pid]);

    // Its directory has one session: a second host there is refused.
    let mut host = Piped::spawn(atelier(
        &mock,
        &home,
        &agent_dir(&home),
        &["manager", "--host", "--continue"],
    ));
    host.wait_for("in_use");
    host.finish();
    assert_eq!(ateliers_in(&agent_dir(&home)), [pid]);

    wait_until("the Manager agent to be idle", || {
        agent_row(&mock, &home)["state"] == "idle"
    });
    end(&home);
}

// ------------------------------------------------------------ approvals

/// A session that asks leave to run a tool is answered by the Manager
/// agent, as the operator's order says: that is the default.
#[test]
fn it_answers_a_session_s_tool_approval() {
    let mock = model();
    let home = project("approve");
    let mut repl = asking_repl(&mock, &home, &home);
    let dir = path(&home);

    let plan = steps(json!([
        { "tool": "session_send", "arguments": { "session": dir, "text": "please run" } },
        { "tool": "session_wait", "arguments": { "sessions": [dir] } },
        {
            "tool": "session_approve",
            "arguments": { "session": dir, "request": "$request", "decision": "once" },
        },
        { "tool": "session_wait", "arguments": { "sessions": [dir] } },
    ]));
    let (code, out, err) = order(&mock, &home, &[&plan]);
    assert_eq!(code, 0, "{out}\n{err}");
    has(&out, "Needs attention:");
    has(&out, "the session asks to run the tool `bash`");
    has(&out, "Allowed `bash` once");
    has(&out, "last reply, its start: done: run");
    assert_eq!(
        std::fs::read_to_string(home.join("decision")).unwrap(),
        "ran\n"
    );

    assert_eq!(repl.finish(), 0, "{}", repl.stderr());
    end(&home);
}

/// With `[manager] approvals = false` in the operator's own file the
/// Manager agent is told that approvals are not its to decide, its
/// `session_approve` decides nothing, and the request waits for the
/// operator. `[manager] model` is the model it runs on, and no session's.
#[test]
fn approvals_are_left_to_the_operator_when_switched_off() {
    let mock = model();
    let home = project("kept");
    configure(
        &home,
        "[manager]\napprovals = false\nmodel = \"supervisor\"\n",
    );
    let mut repl = asking_repl(&mock, &home, &home);
    let dir = path(&home);

    let plan = steps(json!([
        { "tool": "session_send", "arguments": { "session": dir, "text": "please run" } },
        { "tool": "session_wait", "arguments": { "sessions": [dir] } },
        {
            "tool": "session_approve",
            "arguments": { "session": dir, "request": "$request", "decision": "once" },
        },
    ]));
    let (code, out, err) = order(&mock, &home, &[&plan]);
    assert_eq!(code, 0, "{out}\n{err}");
    has(&out, "Needs attention:");
    has(&out, "the operator decides this one");
    has(&out, "tool approvals are the operator's");
    has(&out, "nothing was decided");
    lacks(&out, "Allowed `bash`");
    assert!(!home.join("decision").exists());

    // Its prompt said that this can be so, and what to do then.
    let bodies = mock.bodies();
    let first = (bodies.iter())
        .find(|b| from_agent(&serde_json::from_str(b).unwrap()))
        .unwrap();
    has(
        &system(first),
        "The operator can keep tool approvals to themselves, and can change that while you work",
    );
    has(
        &system(first),
        "one that is the operator's is to be reported and left pending",
    );
    for body in &bodies {
        let request: Value = serde_json::from_str(body).unwrap();
        let model = match from_agent(&request) {
            true => "supervisor",
            false => "mock",
        };
        assert_eq!(request["model"], model, "{body}");
    }
    assert_eq!(agent_row(&mock, &home)["model"], "supervisor");

    // The request still waits, for the operator.
    let owner = record(&home, &home).unwrap();
    let status = owner_status(&owner).unwrap();
    assert_eq!(status["pending"]["kind"], "approval", "{status}");
    assert!(!home.join("decision").exists());

    repl.kill();
    end(&home);
}

/// `[manager] approvals` is obeyed at once, by the Manager agent that is
/// running: the operator who takes approvals back while it works is not
/// answered for at its next `session_approve`, and the one who hands them
/// over has the request that was waiting decided — in both directions,
/// with no restart. A file that stops being readable keeps them with the
/// operator. `[manager] model` is another matter: it is the model of the
/// agent that starts.
#[test]
fn the_approvals_switch_is_obeyed_by_the_agent_that_is_running() {
    let mock = model();
    let home = project("flip");
    configure(&home, "[manager]\nmodel = \"supervisor\"\n");
    let mut repl = asking_repl(&mock, &home, &home);
    let dir = path(&home);
    let ran = || std::fs::read_to_string(home.join("decision")).unwrap_or_default();
    let wait = json!({ "tool": "session_wait", "arguments": { "sessions": [dir] } });
    let approve = json!({
        "tool": "session_approve",
        "arguments": { "session": dir, "request": "$request", "decision": "once" },
    });
    // The session asks leave, and the agent answers…
    let asked = steps(json!([
        { "tool": "session_send", "arguments": { "session": dir, "text": "please run" } },
        wait,
        approve,
    ]));
    // …or answers what has been waiting.
    let waiting = steps(json!([wait, approve, wait]));

    // Nothing said about approvals: the agent decides.
    let (code, out, err) = order(&mock, &home, &[&asked]);
    assert_eq!(code, 0, "{out}\n{err}");
    has(&out, "decide with session_approve: once, always or deny");
    has(&out, "Allowed `bash` once");
    wait_until("the call to have run", || ran() == "ran\n");
    let pid = agent_pid(&home);

    // The operator takes them back, and changes the model for next time.
    configure(&home, "[manager]\napprovals = false\nmodel = \"other\"\n");
    let (code, out, err) = order(&mock, &home, &[&asked]);
    assert_eq!(code, 0, "{out}\n{err}");
    has(&out, "the operator decides this one");
    has(&out, "tool approvals are the operator's: answering them");
    has(&out, "nothing was decided");
    lacks(&out, "Allowed `bash`");
    assert_eq!(ran(), "ran\n");

    // A file that cannot be read may still say so.
    configure(&home, "[manager\n");
    let (code, out, err) = order(&mock, &home, &[&waiting]);
    assert_eq!(code, 0, "{out}\n{err}");
    has(
        &out,
        "tool approvals are the operator's until their settings can be read",
    );
    lacks(&out, "Allowed `bash`");
    assert_eq!(ran(), "ran\n");

    // Handed over again: the request that waited all along is decided.
    configure(&home, "[manager]\napprovals = true\nmodel = \"other\"\n");
    let (code, out, err) = order(&mock, &home, &[&waiting]);
    assert_eq!(code, 0, "{out}\n{err}");
    has(&out, "decide with session_approve: once, always or deny");
    has(&out, "Allowed `bash` once");
    has(&out, "last reply, its start: done: run");
    assert_eq!(ran(), "ran\nran\n");

    // One agent all along, on the model it started with.
    assert_eq!(agent_pid(&home), pid);
    assert_eq!(agent_row(&mock, &home)["model"], "supervisor");
    let models = |mock: &Mock| -> Vec<String> {
        let bodies = mock.bodies();
        let requests = bodies.iter().map(|b| serde_json::from_str(b).unwrap());
        (requests.filter(from_agent))
            .map(|r: Value| r["model"].as_str().unwrap_or_default().to_string())
            .collect()
    };
    assert!(models(&mock).iter().all(|m| m == "supervisor"));

    // The model is the next start's.
    close_background(&home, &agent_dir(&home));
    let (code, out, err) = order(&mock, &home, &["anything", "new?"]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert_eq!(models(&mock).last().unwrap(), "other");

    assert_eq!(repl.finish(), 0, "{}\n{}", repl.stdout(), repl.stderr());
    end(&home);
}

/// The Manager agent's own calls to the Manager tools ask no approval —
/// the order is the authorization — but a rule of the operator's own file
/// that says to ask is obeyed: the call waits for the operator, and the
/// order's command says what is asked.
#[test]
fn a_rule_of_the_operator_s_still_asks_before_a_manager_tool() {
    let mock = model();
    let home = project("rule");
    configure(&home, "[permissions]\nask = [\"session_stop\"]\n");
    let mut repl = Piped::repl(&mock, &home, &home);
    let dir = path(&home);

    // What no rule names runs unasked, in a session that asks by default.
    let plan = steps(json!([
        { "tool": "session_send", "arguments": { "session": dir, "text": "say first" } },
        { "tool": "session_wait", "arguments": { "sessions": [dir] } },
    ]));
    let (code, out, err) = order(&mock, &home, &[&plan]);
    assert_eq!(code, 0, "{out}\n{err}");
    has(&out, "last reply, its start: re: first");

    let plan = steps(json!([
        { "tool": "session_stop", "arguments": { "session": dir } },
    ]));
    let (code, out, err) = order(&mock, &home, &[&plan]);
    assert_eq!(code, 1, "{out}\n{err}");
    has(&err, "the Manager agent stopped to ask the operator");
    has(&err, "It asks leave to run `session_stop`");
    has(&err, "Enter on the Manager agent");
    assert!(alive(repl.pid()));

    // It is among what waits for the operator, in full, and an order is no
    // answer to it.
    let row = agent_row(&mock, &home);
    assert_eq!(row["state"], "approval", "{row}");
    assert_eq!(row["request"]["params"]["tool"], "session_stop", "{row}");
    let (_, list, _) = ordered(atelier(&mock, &home, &home, &["manager", "list"]));
    has(&list, "approval");
    has(&list, &format!("Arguments {{\"session\":\"{dir}\"}}"));
    let (code, _, err) = order(&mock, &home, &["another"]);
    assert_eq!(code, 1, "{err}");
    has(&err, "is waiting for the operator's answer");
    has(&err, "It asks leave to run `session_stop`");
    assert!(alive(repl.pid()));

    assert_eq!(repl.finish(), 0, "{}", repl.stderr());
    // (Its turn waits on the operator: the test ends it.)
    end_ateliers_in(&agent_dir(&home));
    assert!(ateliers_in(&home).is_empty());
}

// ---------------------------------------------------------------- itself

/// The Manager agent's own session is on its list, marked, and is not one
/// it can send to, interrupt, close or stop: each is refused, and nothing
/// happens.
#[test]
fn it_does_not_manage_itself() {
    let mock = model();
    let home = project("self");
    let own = agent_dir(&home);
    let own = path(&own);

    let plan = steps(json!([
        { "tool": "sessions_list", "arguments": {} },
        { "tool": "session_send", "arguments": { "session": own, "text": "say loop" } },
        { "tool": "session_interrupt", "arguments": { "session": own } },
        { "tool": "session_close", "arguments": { "session": own } },
        { "tool": "session_stop", "arguments": { "session": own } },
        { "tool": "session_wait", "arguments": {} },
    ]));
    let (code, out, err) = order(&mock, &home, &[&plan]);
    assert_eq!(code, 0, "{out}\n{err}");
    let pid = agent_pid(&home);
    let results: Vec<&str> = out.split("\n---\n").collect();
    assert_eq!(results.len(), 6, "{out}");
    has(results[0], &format!("pid {pid}"));
    has(
        results[0],
        "your own session, the Manager agent's: not one to manage",
    );
    for (result, act) in results[1..5]
        .iter()
        .zip(["send", "interrupt", "close", "stop"])
    {
        has(result, "error: ");
        has(result, "is your own session, the Manager agent's");
        has(result, "Nothing was done");
        assert!(result.contains(act), "{act}: {result}");
    }
    // With nothing else running there is nothing to wait for: not itself.
    has(results[5], "nothing to wait for");
    assert!(alive(pid));
    assert_eq!(agent_pid(&home), pid);
    assert!(!mock.prompts().iter().any(|p| p.ends_with("say loop")));

    // By its pid too.
    let plan = steps(json!([
        { "tool": "session_stop", "arguments": { "session": pid } },
    ]));
    let (code, out, err) = order(&mock, &home, &[&plan]);
    assert_eq!(code, 0, "{out}\n{err}");
    has(&out, "is your own session, the Manager agent's");
    assert!(alive(pid));

    end(&home);
}

// ------------------------------------------- the agent, from the shell

/// `atelier manager agent …` for the operator whose project is `home`, to
/// its end: its exit status, what it printed and what it said.
fn agent_command(mock: &Mock, home: &Path, args: &[&str]) -> (i32, String, String) {
    let mut all = vec!["manager", "agent"];
    all.extend_from_slice(args);
    ordered(atelier(mock, home, home, &all))
}

/// `atelier manager agent` says what the Manager agent is doing — by its
/// exit status too — and prints what it last said, without giving an order
/// or starting anything; `atelier manager agent stop` closes it when it is
/// idle and leaves it otherwise; `--force` ends it whatever it is doing.
/// The sessions it directed go on.
#[test]
fn the_shell_says_what_it_is_doing_and_ends_it() {
    let mock = model();
    let home = project("shell");
    let mut repl = Piped::repl(&mock, &home, &home);
    let dir = path(&home);

    // Not running: said, and nothing is started to say it.
    for args in [&[][..], &["status"]] {
        let (code, out, err) = agent_command(&mock, &home, args);
        assert_eq!(code, 3, "{out}\n{err}");
        assert_eq!(out, "");
        has(&err, "the Manager agent is not running");
    }
    let (code, out, err) = agent_command(&mock, &home, &["stop"]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert_eq!(out, "");
    has(&err, "the Manager agent is not running");
    assert!(agent(&home).is_none());
    assert_eq!(mock.requests(), 0);

    // Idle: its last reply, whole, on standard output.
    let (code, out, err) = order(&mock, &home, &["anything", "new?"]);
    assert_eq!(code, 0, "{out}\n{err}");
    let pid = agent_pid(&home);
    wait_until("the agent's own turn to be over", || {
        agent_row(&mock, &home)["state"] == "idle"
    });
    let requests = mock.requests();
    let (code, out, err) = agent_command(&mock, &home, &[]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert_eq!(out, "heard: anything new?\n");
    has(
        &err,
        &format!("the Manager agent is idle (pid {pid}, model mock"),
    );
    assert_eq!(mock.requests(), requests);
    assert_eq!(agent_pid(&home), pid);

    // Working: said, with its turn; closing it is refused, and it works on.
    let plan = steps(json!([
        { "tool": "session_send", "arguments": { "session": dir, "text": "please hold" } },
        { "tool": "session_wait", "arguments": { "sessions": [dir] } },
    ]));
    let (code, out, err) = order(&mock, &home, &["--no-wait", &plan]);
    assert_eq!(code, 0, "{out}\n{err}");
    wait_until("the command to start", || home.join("started").exists());
    let (code, out, err) = agent_command(&mock, &home, &["status"]);
    assert_eq!(code, 4, "{out}\n{err}");
    has(
        &err,
        &format!("the Manager agent is working, on turn 2 (pid {pid}, "),
    );
    has(&err, "STEPS: ");
    let (code, out, err) = agent_command(&mock, &home, &["stop"]);
    assert_eq!(code, 1, "{out}\n{err}");
    assert_eq!(out, "");
    has(
        &err,
        &format!("the Manager agent (pid {pid}) was not closed: its turn 2 is in progress."),
    );
    has(&err, "It was left as it is");
    has(&err, "`atelier manager agent stop --force`");
    assert!(alive(pid));
    assert_eq!(agent_row(&mock, &home)["state"], "working");

    // Forced, it ends where it is; the session it directed goes on.
    let (code, out, err) = agent_command(&mock, &home, &["stop", "--force"]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert_eq!(out, "");
    has(
        &err,
        &format!("stopped the Manager agent (pid {pid}): its turn 2 was cut short"),
    );
    has(&err, "The sessions it directed go on");
    assert!(!alive(pid));
    assert!(agent(&home).is_none());
    assert!(ateliers_in(&agent_dir(&home)).is_empty());
    assert!(alive(repl.pid()));
    std::fs::write(home.join("go"), "").unwrap();
    repl.wait_for("done: hold");

    // Waiting for the operator: said, with what it asks; and closing it
    // would drop the question, so that takes --force too.
    let plan = steps(json!([
        {
            "tool": "ask",
            "arguments": { "question": "Which project first?", "options": ["api", "site"] },
        },
    ]));
    let (code, out, err) = order(&mock, &home, &[&plan]);
    assert_eq!(code, 1, "{out}\n{err}");
    let asking = agent_pid(&home);
    assert_ne!(asking, pid);
    let (code, out, err) = agent_command(&mock, &home, &[]);
    assert_eq!(code, 5, "{out}\n{err}");
    assert_eq!(out, "");
    has(&err, "the Manager agent is waiting for your answer");
    has(&err, "It asks: Which project first?");
    has(&err, "  1. api\n  2. site");
    let (code, out, err) = agent_command(&mock, &home, &["stop"]);
    assert_eq!(code, 1, "{out}\n{err}");
    has(
        &err,
        "was not closed: it waits for your answer to its question.",
    );
    assert!(alive(asking));
    let (code, out, err) = agent_command(&mock, &home, &["stop", "--force"]);
    assert_eq!(code, 0, "{out}\n{err}");
    has(&err, "the question it was waiting on was dropped");
    assert!(!alive(asking) && agent(&home).is_none());

    // Idle, it is closed for the asking; the next order has it back with
    // the conversation it had.
    let (code, out, err) = order(&mock, &home, &["and", "now?"]);
    assert_eq!(code, 0, "{out}\n{err}");
    has(&out, "heard: and now?");
    let idle = agent_pid(&home);
    let (code, out, err) = agent_command(&mock, &home, &["stop"]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert_eq!(out, "");
    has(&err, &format!("closed the Manager agent (pid {idle})"));
    has(&err, "the next order starts it again");
    assert!(!alive(idle) && agent(&home).is_none());
    let last = mock.bodies().pop().unwrap();
    has(&last, "anything new?");
    has(&last, "Which project first?");

    // What it does not know is a usage error, and does nothing.
    for args in [&["status", "--force"][..], &["end"], &["stop", "now"]] {
        let (code, out, err) = agent_command(&mock, &home, args);
        assert_eq!(code, 2, "{args:?}: {out}\n{err}");
        has(&err, "usage: atelier manager agent [status]");
    }
    let (code, out, err) = agent_command(&mock, &home, &["--help"]);
    assert_eq!(code, 0, "{out}\n{err}");
    has(&out, "atelier manager agent stop [--force]");
    assert!(agent(&home).is_none());

    assert_eq!(repl.finish(), 0, "{}\n{}", repl.stdout(), repl.stderr());
    assert!(ateliers_in(&agent_dir(&home)).is_empty());
    assert!(ateliers_in(&home).is_empty());
}

/// `atelier manager agent stop` waits out what passes by itself, and says
/// what it waits for. A client that is leaving — the `order` that ended a
/// moment ago is one to the agent until the agent has seen it go — is
/// waited for, and the agent closes once it has left; one that stays keeps
/// the agent, and the command says so. An agent that is slow to answer is
/// not said to have been left running: it closes when it gets to it.
#[test]
fn its_stop_waits_for_a_client_that_is_leaving_and_for_an_agent_slow_to_answer() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    let mock = model();
    let home = project("leaving");
    // A front end on the agent's conversation, which only looks.
    let attach = || {
        let owner = agent(&home).expect("the Manager agent to be running");
        let mut stream = UnixStream::connect(owner["socket"].as_str().unwrap()).unwrap();
        let hello = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "client": { "name": "test", "version": "1" } },
        });
        writeln!(stream, "{hello}").unwrap();
        let mut answer = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut answer)
            .unwrap();
        has(&answer, "\"result\"");
        stream
    };
    let stop = || Piped::spawn(atelier(&mock, &home, &home, &["manager", "agent", "stop"]));

    // A client that leaves while the command waits: the agent is closed.
    let (code, out, err) = order(&mock, &home, &["anything", "new?"]);
    assert_eq!(code, 0, "{out}\n{err}");
    let pid = agent_pid(&home);
    let client = attach();
    let mut stopping = stop();
    stopping.wait_for("has not closed yet: a client is attached to it, and may be leaving");
    assert!(alive(pid));
    drop(client);
    let code = stopping.finish();
    let (out, err) = (stopping.stdout(), stopping.stderr());
    assert_eq!(code, 0, "{out}\n{err}");
    has(&err, "Waiting up to 5 s for that.");
    has(&err, &format!("closed the Manager agent (pid {pid})"));
    assert!(!alive(pid) && agent(&home).is_none());

    // One that stays: the agent is left as it is, and the command says why.
    let (code, out, err) = order(&mock, &home, &["and", "now?"]);
    assert_eq!(code, 0, "{out}\n{err}");
    let pid = agent_pid(&home);
    let client = attach();
    let (code, out, err) = agent_command(&mock, &home, &["stop"]);
    assert_eq!(code, 1, "{out}\n{err}");
    assert_eq!(out, "");
    has(
        &err,
        &format!(
            "the Manager agent (pid {pid}) was not closed: a client is still attached to it (a \
             terminal on its conversation, or a program)."
        ),
    );
    has(&err, "It was left as it is");
    assert!(alive(pid));
    assert_eq!(agent_pid(&home), pid);
    drop(client);
    wait_until("the agent to have seen the client go", || {
        agent(&home)
            .and_then(|owner| owner_status(&owner))
            .is_some_and(|status| status["remotes"] == 0)
    });

    // An agent that does not answer for a while — its process held up, as
    // on a machine with too much to do: the command waits, and the agent
    // closes when it runs again.
    let signal = |name: &str| {
        let sent = Command::new("kill").args([name, &pid.to_string()]).status();
        assert!(
            sent.is_ok_and(|status| status.success()),
            "kill {name} {pid}"
        );
    };
    signal("-STOP");
    let mut stopping = stop();
    stopping.wait_for("has not closed yet: it does not answer, or is already on its way out");
    assert!(alive(pid));
    signal("-CONT");
    let code = stopping.finish();
    let (out, err) = (stopping.stdout(), stopping.stderr());
    assert_eq!(code, 0, "{out}\n{err}");
    has(&err, "Waiting up to 30 s for that.");
    has(&err, &format!("closed the Manager agent (pid {pid})"));
    lacks(&err, "was not closed");
    assert!(!alive(pid) && agent(&home).is_none());

    assert!(ateliers_in(&agent_dir(&home)).is_empty());
    assert!(ateliers_in(&home).is_empty());
}

// ------------------------------------------------------------- the news

/// A session the Manager agent sent work to finishes, or stops to ask,
/// after the agent's own turn ended: the agent is told, and starts a turn
/// nobody typed.
#[test]
fn it_is_told_when_a_session_it_sent_work_to_is_done_or_asks() {
    let mock = model();
    let home = project("news");
    let mut repl = Piped::repl(&mock, &home, &home);
    let dir = path(&home);
    let news = |mock: &Mock, about: &str| {
        let prompts = mock.prompts();
        let found = (prompts.iter())
            .find(|p| p.contains("[Atelier Manager] Nobody typed this") && p.contains(about));
        found.cloned()
    };

    // Work that outlasts the order's turn.
    let plan = steps(json!([
        { "tool": "session_send", "arguments": { "session": dir, "text": "please hold" } },
    ]));
    let (code, out, err) = order(&mock, &home, &[&plan]);
    assert_eq!(code, 0, "{out}\n{err}");
    has(&out, "turn 1 started");
    wait_until("the command to start", || home.join("started").exists());
    assert!(news(&mock, "").is_none(), "{:?}", mock.prompts());

    // It ends: the agent hears of it, once.
    std::fs::write(home.join("go"), "").unwrap();
    wait_until("news of the turn's end", || {
        news(&mock, "Turn over:").is_some()
    });
    let told = news(&mock, "Turn over:").unwrap();
    has(&told, "news of a session you sent work to");
    has(&told, dir);
    has(&told, "last reply, its start: done: hold");
    wait_until("the turn the news started to end", || {
        let row = agent_row(&mock, &home);
        row["state"] == "idle"
            && row["reply"]
                .as_str()
                .is_some_and(|r| r.starts_with("heard: "))
    });

    // A question: the agent hears what is asked.
    let plan = steps(json!([
        { "tool": "session_send", "arguments": { "session": dir, "text": "please choose" } },
    ]));
    let (code, out, err) = order(&mock, &home, &[&plan]);
    assert_eq!(code, 0, "{out}\n{err}");
    wait_until("news of the question", || {
        news(&mock, "Needs attention:").is_some()
    });
    let told = news(&mock, "Needs attention:").unwrap();
    has(&told, "Which database?");
    has(&told, "SQLite");
    has(&told, "session_answer");
    wait_until("the turn the news started to end", || {
        agent_row(&mock, &home)["state"] == "idle"
    });
    // Each was told once.
    let prompts = mock.prompts();
    let told = |about: &str| {
        (prompts.iter())
            .filter(|p| p.contains("Nobody typed this") && p.contains(about))
            .count()
    };
    assert_eq!((told("Turn over:"), told("Needs attention:")), (1, 1));

    repl.kill();
    end(&home);
}

/// `[manager] wake_max`, from the operator's file to what the agent does:
/// news of the sessions it sent work to starts that many turns without the
/// operator and no more, and the agent's conversation says, when the next
/// news comes, that it waits and why. The key is read each time there is
/// news: raised while the agent runs, what waited is told; set to 0, the
/// next news starts no turn.
#[test]
fn news_starts_no_more_turns_than_the_operator_s_cap() {
    let mock = model();
    let home = project("cap");
    let work = project("cap-work");
    configure(&home, "[manager]\nwake_max = 1\n");
    let mut first = Piped::repl(&mock, &home, &home);
    let mut second = Piped::repl(&mock, &home, &work);
    let (one, two) = (path(&home), path(&work));
    // The turns nobody typed, as the model was given them.
    let woken = |mock: &Mock| -> Vec<String> {
        let prompts = mock.prompts();
        let news = prompts.iter().filter(|p| p.contains("Nobody typed this"));
        news.cloned().collect()
    };

    // Work that outlasts the order's turn, in two sessions.
    let plan = steps(json!([
        { "tool": "session_send", "arguments": { "session": one, "text": "please hold" } },
        { "tool": "session_send", "arguments": { "session": two, "text": "please hold" } },
    ]));
    let (code, out, err) = order(&mock, &home, &[&plan]);
    assert_eq!(code, 0, "{out}\n{err}");
    wait_until("both commands to start", || {
        home.join("started").exists() && work.join("started").exists()
    });
    let pid = agent_pid(&home);

    // The operator looks on, in the agent's conversation.
    let mut manager = Term::start(&mock, &home, &home, &["manager"]);
    manager.wait_for("Manager agent");
    manager.keys(UP);
    manager.wait_for(ON_AGENT);
    manager.keys(b"\r");
    manager.wait_for("remote control of the session");

    // The first ends: a turn nobody typed, and the last there may be.
    std::fs::write(home.join("go"), "").unwrap();
    manager.wait_for("(1 of 1 without you: what comes next waits for your word)");
    wait_until("the turn the news started to end", || {
        woken(&mock).len() == 1 && agent_row(&mock, &home)["state"] == "idle"
    });
    has(&woken(&mock)[0], one);

    // The second ends: its news waits, and the conversation says so, once.
    std::fs::write(work.join("go"), "").unwrap();
    second.wait_for("done: hold");
    manager.wait_for(
        "news is waiting and starts no turn: 1 turn was started without you, which is as many \
         as may be ([manager] wake_max = 1). It is told after your next word",
    );
    assert_eq!(woken(&mock).len(), 1, "{:?}", woken(&mock));
    assert_eq!(agent_row(&mock, &home)["state"], "idle");

    // The cap is raised while the agent runs: what waited is told.
    configure(&home, "[manager]\nwake_max = 2\n");
    manager.wait_for("(2 of 2 without you: what comes next waits for your word)");
    wait_until("the turn the news started to end", || {
        woken(&mock).len() == 2 && agent_row(&mock, &home)["state"] == "idle"
    });
    has(&woken(&mock)[1], two);
    has(&woken(&mock)[1], "last reply, its start: done: hold");
    assert_eq!(
        manager
            .text()
            .matches("news is waiting and starts no turn")
            .count(),
        1,
        "{}",
        manager.text()
    );

    // An order is the operator's word: the count starts again. With the
    // cap at 0, no news starts a turn at all.
    for dir in [&*home, &*work] {
        std::fs::remove_file(dir.join("go")).unwrap();
        std::fs::remove_file(dir.join("started")).unwrap();
    }
    let plan = steps(json!([
        { "tool": "session_send", "arguments": { "session": one, "text": "again hold" } },
    ]));
    let (code, out, err) = order(&mock, &home, &[&plan]);
    assert_eq!(code, 0, "{out}\n{err}");
    wait_until("the command to start", || home.join("started").exists());
    configure(&home, "[manager]\nwake_max = 0\n");
    std::fs::write(home.join("go"), "").unwrap();
    first.wait_for("done: hold");
    manager.wait_for("news is waiting and starts no turn: [manager] wake_max = 0");
    assert_eq!(woken(&mock).len(), 2, "{:?}", woken(&mock));

    // One agent all along; the operator leaves its conversation.
    assert_eq!(agent_pid(&home), pid);
    manager.keys(b"\x04");
    manager.wait_for("Back in Manager");
    manager.keys(b"q");
    assert_eq!(manager.exit(), 0, "{}", manager.text());
    assert_eq!(woken(&mock).len(), 2, "{:?}", woken(&mock));

    assert_eq!(first.finish(), 0, "{}\n{}", first.stdout(), first.stderr());
    assert_eq!(
        second.finish(),
        0,
        "{}\n{}",
        second.stdout(),
        second.stderr()
    );
    end(&home);
    assert!(ateliers_in(&work).is_empty());
}

// ------------------------------------------------------ left to itself

/// A [`Project`] that goes with its test whether it passed or not: what
/// its sessions and the Manager agent wrote is beside it.
/// (`ATELIER_TEST_KEEP=1` leaves it, to look at what a failed test left.)
struct Home(Option<Project>);

fn home(name: &str) -> Home {
    Home(Some(project(name)))
}

impl std::ops::Deref for Home {
    type Target = Path;
    fn deref(&self) -> &Path {
        self.0.as_ref().expect("the project")
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let Some(project) = self.0.take() else {
            return;
        };
        let dir = project.to_path_buf();
        // What is still running is ended first.
        drop(project);
        if std::env::var_os("ATELIER_TEST_KEEP").is_some() {
            return;
        }
        let _ = std::fs::remove_dir_all(&dir);
        for beside in ["run", "state", "data", "home", "config"] {
            let _ = std::fs::remove_dir_all(dir.with_extension(beside));
        }
    }
}

/// `[session] idle_exit` is the operator's word for the Manager agent
/// too: left alone it ends by itself, and the next order starts it again
/// with the conversation it had. But not while a session it sent work to
/// is still at it: its own turn is over and nobody is attached to it, and
/// it is waiting to be told how that went.
#[test]
fn it_is_not_left_to_end_while_a_session_it_sent_work_to_is_at_it() {
    use std::time::{Duration, Instant};
    let mock = model();
    let home = home("idle");
    configure(&home, "[session]\nidle_exit = \"3s\"\n");
    let mut repl = Piped::repl(&mock, &home, &home);
    let dir = path(&home);

    let plan = steps(json!([
        { "tool": "session_send", "arguments": { "session": dir, "text": "please hold" } },
    ]));
    let (code, out, err) = order(&mock, &home, &[&plan]);
    assert_eq!(code, 0, "{out}\n{err}");
    wait_until("the command to start", || home.join("started").exists());
    let pid = agent_pid(&home);
    wait_until("the agent's own turn to be over", || {
        agent_row(&mock, &home)["state"] == "idle"
    });
    // For a good while longer than it may be left alone.
    let until = Instant::now() + Duration::from_secs(6);
    while Instant::now() < until {
        assert!(alive(pid), "it ended while a session it sent work to ran");
        let row = agent_row(&mock, &home);
        assert!(row["ends_in"].is_null(), "{row}");
        std::thread::sleep(Duration::from_millis(200));
    }

    // The session is done: the agent is told, deals with it — and then
    // nothing is left for it to wait for.
    std::fs::write(home.join("go"), "").unwrap();
    wait_until("news of the turn's end", || {
        (mock.prompts().iter()).any(|p| p.contains("Nobody typed this") && p.contains("Turn over:"))
    });
    wait_until("the Manager agent to end by itself", || !alive(pid));
    wait_until("its session to be nobody's", || agent(&home).is_none());

    // The next order starts it again, in the conversation it had.
    let (code, out, err) = order(&mock, &home, &["anything new?"]);
    assert_eq!(code, 0, "{out}\n{err}");
    has(&out, "heard: anything new?");
    let again = agent_pid(&home);
    assert_ne!(again, pid);
    let bodies = mock.bodies();
    let last = (bodies.iter().rev())
        .find(|b| from_agent(&serde_json::from_str(b).unwrap()))
        .expect("a request of the Manager agent's");
    has(last, "please hold");
    has(last, "Turn over:");

    // And that one is left alone in its turn.
    wait_until("the Manager agent to end by itself again", || {
        !alive(again) && agent(&home).is_none()
    });
    repl.kill();
    assert!(ateliers_in(&agent_dir(&home)).is_empty());
    assert!(ateliers_in(&home).is_empty());
}

/// `/restart` is the operator's for the Manager agent too. The process
/// that hosts it starts it again — on the atelier that is installed, in
/// the conversation it had — and what comes back is the Manager agent:
/// listed as it, with its tools, and the one the next order goes to.
#[test]
fn it_is_the_manager_agent_again_after_a_restart() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    let mock = model();
    let home = home("restart");
    let (code, out, err) = order(&mock, &home, &["anything new?"]);
    assert_eq!(code, 0, "{out}\n{err}");
    has(&out, "heard: anything new?");
    let pid = agent_pid(&home);
    wait_until("the agent's own turn to be over", || {
        agent_row(&mock, &home)["state"] == "idle"
    });

    // A front end of its session asks, as `/restart` at a terminal does.
    let owner = agent(&home).expect("the Manager agent to be running");
    let mut stream = UnixStream::connect(owner["socket"].as_str().unwrap()).unwrap();
    let reader = BufReader::new(stream.try_clone().unwrap());
    for (id, method, params) in [
        (
            1,
            "initialize",
            json!({ "client": { "name": "test", "version": "1" } }),
        ),
        (2, "session/restart", json!({})),
    ] {
        let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(stream, "{request}").unwrap();
    }
    let said: Vec<Value> = (reader.lines().map_while(Result::ok))
        .filter_map(|line| serde_json::from_str(&line).ok())
        .collect();
    let hello = said.iter().find(|m| m["id"] == 1).expect("an answer");
    assert_eq!(hello["result"]["capabilities"]["restart"], true, "{hello}");
    let closed = (said.iter().find(|m| m["method"] == "session/closed")).expect("its closing");
    assert_eq!(closed["params"]["reason"], "restarting", "{closed}");

    wait_until("the process that hosted it to be gone", || !alive(pid));
    wait_until("the Manager agent to be back", || {
        agent(&home).is_some_and(|owner| {
            owner["pid"] != pid && owner_status(&owner).is_some_and(|s| s["remote"] == true)
        })
    });
    let again = agent_pid(&home);
    let row = agent_row(&mock, &home);
    assert_eq!(row["pid"], again, "{row}");

    // The next order goes to it, and it has its tools and what was said.
    let before = mock.requests();
    let (code, out, err) = order(&mock, &home, &["and now?"]);
    assert_eq!(code, 0, "{out}\n{err}");
    has(&out, "heard: and now?");
    assert_eq!(agent_pid(&home), again);
    let bodies = mock.bodies();
    let last = (bodies[before..].iter())
        .find(|b| from_agent(&serde_json::from_str(b).unwrap()))
        .expect("a request of the Manager agent's");
    has(last, "anything new?");
    has(last, "heard: anything new?");
    end(&home);
}

// -------------------------------------------------------- the dashboard

const UP: &[u8] = b"\x1b[A";
/// The details of the Manager agent's row, selected, while the agent runs
/// and Enter opens its conversation. (Its row is on the dashboard from the
/// first frame, drawn before the sessions are read — "not running", and
/// details that speak of directing sessions too: a test that presses Enter
/// next waits for these.)
const ON_AGENT: &str = "directs your sessions · o to give it an order   ·   Enter to open";

/// The dashboard shows the Manager agent apart from the sessions, running
/// or not. `o` gives it an order on a prompt line and starts it; it works
/// on when the dashboard is closed; Enter on its row opens its
/// conversation, and `x` closes it.
#[test]
fn an_order_from_the_dashboard_starts_it_and_it_outlives_the_dashboard() {
    let mock = model();
    let home = project("dash");
    let mut repl = Piped::repl(&mock, &home, &home);
    let dir = path(&home);

    let mut manager = Term::start(&mock, &home, &home, &["manager"]);
    manager.wait_for("Atelier Manager");
    manager.wait_for("Manager agent");
    manager.wait_for("not running");
    manager.wait_for("o order");
    assert!(agent(&home).is_none());

    manager.keys(b"o");
    manager.wait_for("Order for the Manager agent");
    let plan = steps(json!([
        { "tool": "session_send", "arguments": { "session": dir, "text": "say hello" } },
        { "tool": "session_wait", "arguments": { "sessions": [dir] } },
    ]));
    manager.line(&plan);
    manager.wait_for("Order given to the Manager agent · turn 1");
    wait_until("the order to be carried out", || {
        mock.prompts().iter().any(|p| p.ends_with("say hello"))
    });
    repl.wait_for("re: hello");
    // Its row says what it answered.
    manager.wait_for("report: ");
    let pid = agent_pid(&home);

    // The dashboard closes; the agent does not.
    manager.keys(b"q");
    assert_eq!(manager.exit(), 0);
    assert!(alive(pid));
    let (code, out, err) = order(&mock, &home, &["still", "there"]);
    assert_eq!(code, 0, "{err}");
    has(&out, "heard: ");
    assert_eq!(agent_pid(&home), pid);

    // Another dashboard finds it; Enter on its row is its conversation.
    let mut manager = Term::start(&mock, &home, &home, &["manager"]);
    manager.wait_for("heard: ");
    manager.keys(UP);
    manager.wait_for(ON_AGENT);
    manager.keys(b"\r");
    manager.wait_for("remote control of the session");
    manager.wait_for("still there");
    manager.line("typed here");
    manager.wait_for("heard: typed here");
    manager.keys(b"\x04");
    manager.wait_for("Back in Manager");

    // `m` on its row is an order too.
    manager.keys(b"m");
    manager.wait_for("Order for the Manager agent");
    manager.line("one more");
    manager.wait_for("Order given to the Manager agent");
    wait_until("the order to reach the model", || {
        mock.prompts().iter().any(|p| p.ends_with("one more"))
    });
    wait_until("the Manager agent to be idle", || {
        agent_row(&mock, &home)["state"] == "idle"
    });

    // Closed from its row, like any background session.
    manager.keys(b"xy");
    manager.wait_for("Closing background session");
    wait_until("the Manager agent to be gone", || {
        agent(&home).is_none() && !alive(pid)
    });
    manager.wait_for("not running");
    manager.keys(b"q");
    assert_eq!(manager.exit(), 0);

    assert_eq!(repl.finish(), 0, "{}", repl.stderr());
    assert!(ateliers_in(&agent_dir(&home)).is_empty());
    assert!(ateliers_in(&home).is_empty());
}

/// Leaving the dashboard right after an order does not lose it: the order
/// is given first, even when the Manager agent had to be started for it.
#[test]
fn an_order_is_given_before_the_dashboard_leaves() {
    let mock = model();
    let home = project("leave");
    let mut manager = Term::start(&mock, &home, &home, &["manager"]);
    manager.wait_for("not running");
    manager.keys(b"o");
    manager.wait_for("Order for the Manager agent");
    manager.line("keep this");
    manager.keys(b"q");
    assert_eq!(manager.exit(), 0);
    wait_until("the order to reach the model", || {
        mock.prompts().iter().any(|p| p.ends_with("keep this"))
    });
    wait_until("the Manager agent to be idle", || {
        agent_row(&mock, &home)["state"] == "idle"
    });
    end(&home);
}

const DOWN: &[u8] = b"\x1b[B";

/// The lines of the input history kept for `root`, oldest first: the file
/// `input-history.jsonl` of its state directory, in the state that stands
/// for the user's beside `home`.
fn entered(home: &Path, root: &Path) -> Vec<String> {
    let projects = home.with_extension("state").join("atelier/projects");
    let state = projects.join(root.to_string_lossy().replace('/', "-"));
    let text = std::fs::read_to_string(state.join("input-history.jsonl")).unwrap_or_default();
    let texts = text.lines().map(|line| {
        let entry: Value = serde_json::from_str(line).expect("a JSON line");
        entry["text"].as_str().expect("its text").to_string()
    });
    texts.collect()
}

/// The order line of the dashboard has a history: Up and Down go through
/// the orders given from a dashboard, an order that was brought back can
/// be edited and given again, and another dashboard has them too. They are
/// kept with the Manager agent — not with the project the dashboard was
/// started in, and not with what is typed in the agent's conversation.
#[test]
fn the_order_line_goes_through_the_orders_given_before() {
    let mock = model();
    let home = project("recall");
    let given = |manager: &Term, turn: u32, order: &str| {
        manager.wait_for(&format!("Order given to the Manager agent · turn {turn}"));
        wait_until(&format!("the order {order:?} to reach the model"), || {
            mock.prompts().iter().any(|p| p.ends_with(order))
        });
        wait_until("the Manager agent to be idle", || {
            agent_row(&mock, &home)["state"] == "idle"
        });
    };
    let mut manager = Term::start(&mock, &home, &home, &["manager"]);
    manager.wait_for("not running");

    // Nothing was given yet: Up and Down leave the line as it is.
    manager.keys(b"o");
    manager.wait_for("Order for the Manager agent");
    manager.keys(UP);
    manager.keys(DOWN);
    manager.line("first order");
    given(&manager, 1, "first order");
    manager.keys(b"o");
    manager.line("second order");
    given(&manager, 2, "second order");

    // Up is the last order, Up again the one before: edited, and given.
    manager.keys(b"o");
    manager.keys(UP);
    manager.keys(UP);
    manager.line(" again");
    given(&manager, 3, "first order again");
    // Down comes back towards the newest, and past it to what was being
    // typed, which Up had set aside.
    manager.keys(b"o");
    manager.keys(b"typed");
    manager.keys(UP);
    manager.keys(UP);
    manager.keys(DOWN);
    manager.keys(DOWN);
    manager.line(" last");
    given(&manager, 4, "typed last");
    // An order that is given up (Esc) is no order, and is not kept.
    let help = |manager: &Term| manager.text().matches("x close  q quit").count();
    manager.keys(b"o");
    manager.keys(b"never sent");
    manager.wait_for("› never sent");
    let before = help(&manager);
    manager.keys(b"\x1b");
    wait_until("the order line to close", || help(&manager) > before);
    manager.keys(b"q");
    assert_eq!(manager.exit(), 0, "{}", manager.text());

    // Kept with the Manager agent, and nowhere else.
    let orders = [
        "first order",
        "second order",
        "first order again",
        "typed last",
    ];
    assert_eq!(entered(&home, &agent_dir(&home).join("orders")), orders);
    assert!(entered(&home, &home).is_empty());
    assert!(entered(&home, &agent_dir(&home)).is_empty());

    // Another dashboard, another process: the orders are there.
    let mut manager = Term::start(&mock, &home, &home, &["manager"]);
    manager.wait_for("typed last");
    manager.keys(b"o");
    manager.keys(UP);
    manager.keys(UP);
    manager.line("!");
    given(&manager, 5, "first order again!");
    manager.keys(b"q");
    assert_eq!(manager.exit(), 0, "{}", manager.text());
    assert!(!mock.prompts().iter().any(|p| p.contains("never sent")));
    assert_eq!(
        entered(&home, &agent_dir(&home).join("orders"))
            .last()
            .unwrap(),
        "first order again!"
    );

    end(&home);
}

/// A session that is set to end by itself (`[session] idle_exit`) is shown
/// with the time it has left, while that time is running: on the top line
/// for the next one to go, and with the selected session. Looking at the
/// dashboard is not attaching: the time runs on.
#[test]
fn the_dashboard_says_when_a_session_will_end_by_itself() {
    let mock = model();
    let home = project("ends");
    configure(&home, "[session]\nidle_exit = \"3d\"\n");
    let dir = path(&home);
    let counting = |mock: &Mock| -> usize {
        let board = board(mock, &home);
        let rows = board["sessions"].as_array().cloned().unwrap_or_default();
        let left = rows.iter().filter_map(|row| row["ends_in"].as_u64());
        left.filter(|secs| (255_600..=259_200).contains(secs))
            .count()
    };

    // A background session in the project, and the Manager agent, which
    // started it: both idle, with nobody attached.
    let plan = steps(json!([
        { "tool": "session_start", "arguments": { "directory": dir } },
    ]));
    let (code, out, err) = order(&mock, &home, &[&plan]);
    assert_eq!(code, 0, "{out}\n{err}");
    wait_until("both to be counting", || counting(&mock) == 2);

    let mut manager = Term::start(&mock, &home, &home, &["manager"]);
    manager.wait_for("  ·  next idle exit in 2d 23h");
    // The session that is selected, then the Manager agent.
    let shown = |manager: &Term| {
        let line = "Ends in   2d 23h if nobody attaches and nothing starts ([session] idle_exit)";
        manager.text().matches(line).count()
    };
    wait_until("the session's time to be shown", || shown(&manager) > 0);
    let before = shown(&manager);
    manager.keys(UP);
    manager.wait_for(ON_AGENT);
    wait_until("the Manager agent's time to be shown", || {
        shown(&manager) > before
    });
    manager.keys(b"q");
    assert_eq!(manager.exit(), 0, "{}", manager.text());
    assert_eq!(counting(&mock), 2);

    close_background(&home, &home);
    end(&home);
}

/// What the Manager agent asks the operator is among the things that wait
/// on the dashboard: counted, found by `w`, answered in its conversation.
#[test]
fn its_question_waits_on_the_dashboard_and_is_answered_there() {
    let mock = model();
    let home = project("asks");
    let plan = steps(json!([
        {
            "tool": "ask",
            "arguments": { "question": "Which project first?", "options": ["api", "site"] },
        },
    ]));
    let (code, out, err) = order(&mock, &home, &[&plan]);
    assert_eq!(code, 1, "{out}\n{err}");
    has(&err, "the Manager agent stopped to ask the operator");
    has(&err, "It asks: Which project first?");
    has(&err, "  1. api\n  2. site");

    let mut manager = Term::start(&mock, &home, &home, &["manager"]);
    manager.wait_for("1 waiting");
    manager.wait_for("asks: Which project first?");
    // An order is no answer.
    manager.keys(b"o");
    manager.wait_for("The Manager agent asks something first");
    manager.keys(b"w");
    manager.wait_for(ON_AGENT);
    manager.keys(b"\r");
    manager.wait_for("? Which project first?");
    manager.line("2");
    manager.wait_for("report: ");
    manager.keys(b"\x04");
    manager.wait_for("Back in Manager");
    manager.wait_for("0 waiting");
    manager.keys(b"q");
    assert_eq!(manager.exit(), 0);
    wait_until("the Manager agent to be idle", || {
        agent_row(&mock, &home)["state"] == "idle"
    });
    let answered = mock.bodies().join("\n");
    has(&answered, "site");

    end(&home);
}

// ------------------------------------------------------- a CLI backend

/// A stand-in for the `claude` CLI: it keeps what it was started with and
/// the prompt it was given, asks leave for a tool of its own, and holds
/// its turn open until the test lets it go — while the test, in its place,
/// uses the tools atelier gave it.
const CLAUDE: &str = r#"#!/bin/sh
set -eu
here=$(dirname "$0")
printf '%s\0' "$@" > "$here/cli-args"
IFS= read -r user
uuid=$(printf '%s' "$user" | sed 's/.*"uuid":"\([^"]*\)".*/\1/')
echo '{"type":"system","subtype":"init","session_id":"fixture","model":"fixture"}'
echo "{\"type\":\"command_lifecycle\",\"state\":\"started\",\"command_uuid\":\"$uuid\"}"
echo '{"type":"control_request","request_id":"q","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"echo hello"}}}'
IFS= read -r reply
printf '%s\n' "$reply" > "$here/cli-reply"
printf '%s\n' "$user" > "$here/cli-prompt"
i=0; while [ ! -e "$here/cli-go" ] && [ $i -lt 3000 ]; do sleep 0.02; i=$((i+1)); done
echo '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"relayed"}}}'
echo '{"type":"assistant","uuid":"a","message":{"content":[{"type":"text","text":"relayed"}]}}'
echo '{"type":"result","result":"relayed","num_turns":1}'
echo "{\"type\":\"command_lifecycle\",\"state\":\"completed\",\"command_uuid\":\"$uuid\"}"
read -r next || exit 0
"#;

/// The same for `codex app-server`, which is first asked what MCP servers
/// it has of its own (one, here), and confirms the sandbox and the approval
/// policy it was asked for.
const CODEX: &str = r#"#!/bin/sh
set -eu
here=$(dirname "$0")
test "$1" = app-server
printf '%s\0' "$@" > "$here/cli-argv"
read -r line
echo '{"id":1,"result":{}}'
read -r line
read -r line
echo '{"id":2,"result":{"config":{"mcp_servers":{"other":{"command":"other-server"}}}}}'
IFS= read -r open
printf '%s\n' "$open" > "$here/cli-args"
echo '{"id":3,"result":{"thread":{"id":"abc"},"model":"mock","sandbox":{"type":"readOnly","networkAccess":false},"approvalPolicy":"never"}}'
IFS= read -r turn
echo '{"id":4,"result":{"turn":{"id":"t"}}}'
echo '{"id":5,"method":"item/commandExecution/requestApproval","params":{"threadId":"abc","turnId":"t","command":"echo hello"}}'
IFS= read -r reply
printf '%s\n' "$reply" > "$here/cli-reply"
printf '%s\n' "$turn" > "$here/cli-prompt"
i=0; while [ ! -e "$here/cli-go" ] && [ $i -lt 3000 ]; do sleep 0.02; i=$((i+1)); done
echo '{"method":"item/completed","params":{"threadId":"abc","turnId":"t","item":{"type":"agentMessage","id":"a","text":"relayed"}}}'
echo '{"method":"turn/completed","params":{"threadId":"abc","turn":{"id":"t","status":"completed"}}}'
read -r line || exit 0
"#;

/// What the stand-in CLI wrote to `file`, once it is all there.
fn written(home: &Path, file: &str) -> String {
    let mut text = String::new();
    wait_until(&format!("the CLI to write {file}"), || {
        text = std::fs::read_to_string(home.join(file)).unwrap_or_default();
        text.ends_with('\n')
    });
    text
}

/// With a CLI backend the Manager agent's tools reach the CLI through
/// atelier's relay — the Manager tools, and no tool that does a session's
/// work. The CLI is launched to speak from the agent's role, not from what
/// atelier tells a CLI about a coding session, and without its own tools:
/// claude with none of its built-ins (whatever `ATELIER_CLAUDE_BUILTINS`
/// says), Codex with its native tools switched off, its own MCP servers
/// disabled, and a read-only sandbox that grants no escalation — at the
/// start of the thread and in each turn. A tool of the CLI's own that asks
/// leave all the same is refused.
fn the_manager_tools_reach(backend: &str, script: &str) {
    use std::os::unix::fs::PermissionsExt;

    let mock = model();
    let home = project(&format!("relay-{backend}"));
    let mut repl = Piped::repl(&mock, &home, &home);
    let dir = path(&home);
    let cli: PathBuf = home.join("cli");
    std::fs::write(&cli, script).unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();

    let mut cmd = order_command(&mock, &home, &["relay", "this"]);
    cmd.env("ATELIER_BACKEND", backend)
        .env("ATELIER_CLAUDE_BIN", &cli)
        .env("ATELIER_CODEX_BIN", &cli)
        // Keeping claude's built-ins is for a coding session.
        .env("ATELIER_CLAUDE_BUILTINS", "keep");
    let mut order = Piped::spawn(cmd);

    // What the CLI was sent: the order. The agent's role is what the CLI
    // was launched with (below), and is not said again here.
    let prompt = written(&home, "cli-prompt");
    has(&prompt, "relay this");
    lacks(&prompt, "You are the Manager agent of Atelier");
    // What the CLI speaks from: the role, then where its tools come from.
    let speaks_from = |system: &str| {
        let role = system.find("You are the Manager agent of Atelier");
        let note = system.find("You are reached through atelier.");
        assert!(role.is_some() && role < note, "{system}");
        has(system, "session_wait");
        has(system, "the only tools this session");
        // Not what a coding session is told.
        lacks(system, "project layout");
        lacks(system, "relative to the project root");
    };
    let pid = agent_pid(&home);
    assert_eq!(agent_row(&mock, &home)["backend"], backend);

    // A tool of the CLI's own that asks leave is refused: it does no
    // session's work.
    let reply: Value = serde_json::from_str(&written(&home, "cli-reply")).unwrap();
    let args = std::fs::read_to_string(home.join("cli-args")).unwrap();
    let entry = match backend {
        "claude" => {
            assert_eq!(reply["response"]["response"]["behavior"], "deny", "{reply}");
            has(&reply.to_string(), "works with the tools atelier gives it");
            let argv: Vec<&str> = args.split('\0').collect();
            let after = |flag: &str| {
                let at = argv.iter().position(|a| *a == flag);
                at.map(|at| argv[at + 1])
            };
            // The role is its system prompt, in place of claude's own.
            speaks_from(after("--system-prompt").expect("a system prompt of its own"));
            assert!(!argv.contains(&"--append-system-prompt"), "{argv:?}");
            // None of claude's tools, and no server but atelier's relay.
            assert_eq!(after("--tools"), Some(""), "{argv:?}");
            assert!(argv.contains(&"--strict-mcp-config"), "{argv:?}");
            let config: Value =
                serde_json::from_str(after("--mcp-config").expect("--mcp-config")).unwrap();
            assert_eq!(config["mcpServers"].as_object().unwrap().len(), 1);
            config["mcpServers"]["atelier"].clone()
        }
        _ => {
            assert_eq!(reply["result"]["decision"], "decline", "{reply}");
            let open: Value = serde_json::from_str(&args).unwrap();
            assert_eq!(open["method"], "thread/start");
            let params = &open["params"];
            // The role is its developer instructions, in place of what
            // atelier tells Codex about a coding session.
            speaks_from(params["developerInstructions"].as_str().unwrap());
            // Nothing of its own to work with: no native tool, no server
            // of its own, a sandbox that lets it write nowhere and an
            // approval policy that lets it ask for nothing — the mode of
            // the agent's session, which is not `plan`, notwithstanding.
            let argv = std::fs::read_to_string(home.join("cli-argv")).unwrap();
            has(&argv, "--disable\0shell_tool\0");
            assert_eq!(params["sandbox"], "read-only", "{params}");
            assert_eq!(params["approvalPolicy"], "never", "{params}");
            let config = &params["config"];
            for feature in [
                "shell_tool",
                "unified_exec",
                "view_image",
                "multi_agent",
                "apps",
                "plugins",
                "computer_use",
            ] {
                assert_eq!(config["features"][feature], false, "{feature}: {config}");
            }
            assert_eq!(config["web_search"], "disabled", "{config}");
            assert_eq!(config["mcp_servers"]["other"], json!({"enabled": false}));
            // What no feature switches off: its question to the user, its
            // own agents, the list of its skills.
            let asks = &config["tools"]["experimental_request_user_input"];
            assert_eq!(asks["enabled"], false, "{config}");
            assert_eq!(config["agents"]["enabled"], false, "{config}");
            assert_eq!(config["skills"]["include_instructions"], false);
            // The thread is kept: this is a conversation, not a review.
            assert!(params.get("ephemeral").is_none(), "{params}");
            // Each turn states both again.
            let turn: Value = serde_json::from_str(&prompt).unwrap();
            assert_eq!(turn["method"], "turn/start");
            assert_eq!(
                turn["params"]["sandboxPolicy"],
                json!({"type": "readOnly", "networkAccess": false})
            );
            assert_eq!(turn["params"]["approvalPolicy"], "never", "{turn}");
            // Codex cannot ask to use the relay either: atelier checks
            // every call of its tools itself.
            let entry = config["mcp_servers"]["atelier"].clone();
            assert_eq!(entry["default_tools_approval_mode"], "approve", "{entry}");
            entry
        }
    };

    // The relay, as the CLI would start it: the tools it finds there.
    let mut relay = Command::new(entry["command"].as_str().expect("the relay's command"));
    for arg in entry["args"].as_array().unwrap() {
        relay.arg(arg.as_str().unwrap());
    }
    for (name, value) in entry["env"].as_object().unwrap() {
        relay.env(name, value.as_str().unwrap());
    }
    let mut client = Client::over(Piped::spawn(relay));
    let hello = client.result(
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "0" },
        }),
    );
    assert!(hello["serverInfo"].is_object(), "{hello}");
    client.notify("notifications/initialized", json!({}));
    let listed = client.result("tools/list", json!({}));
    let mut names: Vec<&str> = (listed["tools"].as_array().unwrap().iter())
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "ask",
            "memory",
            "saved_conversations",
            "session_answer",
            "session_approve",
            "session_close",
            "session_interrupt",
            "session_read",
            "session_send",
            "session_start",
            "session_stop",
            "session_wait",
            "sessions_list",
            "todo",
        ]
    );
    let mut call = |tool: &str, arguments: Value| -> (bool, String) {
        let result = client.result(
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        );
        let text = result["content"][0]["text"].as_str().unwrap_or_default();
        (result["isError"] != true, text.to_string())
    };

    // They act on the sessions, with no approval asked in the agent's own.
    let (ok, list) = call("sessions_list", json!({}));
    assert!(ok, "{list}");
    has(&list, &format!("pid {}", repl.pid()));
    has(
        &list,
        "your own session, the Manager agent's: not one to manage",
    );
    let (ok, sent) = call(
        "session_send",
        json!({ "session": dir, "text": "say relayed" }),
    );
    assert!(ok, "{sent}");
    has(&sent, "turn 1 started");
    let (ok, over) = call("session_wait", json!({ "sessions": [dir] }));
    assert!(ok, "{over}");
    has(&over, "last reply, its start: re: relayed");
    assert!(mock.prompts().iter().any(|p| p.ends_with("say relayed")));
    let own = agent_dir(&home);
    let (ok, refused) = call("session_stop", json!({ "session": path(&own) }));
    assert!(!ok, "{refused}");
    has(&refused, "is your own session, the Manager agent's");
    assert!(alive(pid));

    // The CLI ends its turn: the order's command has its reply.
    std::fs::write(home.join("cli-go"), "").unwrap();
    assert_eq!(order.finish(), 0, "{}", order.stderr());
    assert_eq!(order.stdout().trim(), "relayed");
    client.piped.finish();

    assert_eq!(repl.finish(), 0, "{}", repl.stderr());
    end(&home);
}

#[test]
fn the_manager_tools_reach_claude_through_the_relay() {
    the_manager_tools_reach("claude", CLAUDE);
}

#[test]
fn the_manager_tools_reach_codex_through_the_relay() {
    the_manager_tools_reach("codex", CODEX);
}

/// A `codex app-server` from before `agents.enabled`: it reads the key as
/// the name of an agent role and refuses the thread's configuration, in
/// the words of Codex 0.179.0 for a key of `agents` it does not know. Asked
/// again, it opens the thread and answers one turn. (The refusal has `\n`
/// in it and goes out with `printf`: the `echo` of some shells, dash among
/// them, would make line ends of those and cut the message in three.)
const CODEX_OLDER: &str = r#"#!/bin/sh
set -eu
here=$(dirname "$0")
read -r line
echo '{"id":1,"result":{}}'
read -r line
read -r line
echo '{"id":2,"result":{"config":{"mcp_servers":{}}}}'
IFS= read -r open
printf '%s\n' "$open" > "$here/cli-refused"
printf '%s\n' '{"id":3,"error":{"code":-32600,"message":"failed to load configuration: invalid type: boolean `false`, expected struct AgentRoleToml\nin `agents`\n"}}'
IFS= read -r open
printf '%s\n' "$open" > "$here/cli-args"
echo '{"id":4,"result":{"thread":{"id":"abc"},"model":"mock","sandbox":{"type":"readOnly","networkAccess":false},"approvalPolicy":"never"}}'
IFS= read -r turn
echo '{"id":5,"result":{"turn":{"id":"t"}}}'
echo '{"method":"item/completed","params":{"threadId":"abc","turnId":"t","item":{"type":"agentMessage","id":"a","text":"relayed"}}}'
echo '{"method":"turn/completed","params":{"threadId":"abc","turn":{"id":"t","status":"completed"}}}'
read -r line || exit 0
"#;

/// A Codex that refuses what a session with a role switches off besides
/// its features — its question to the user, its own agents, the list of
/// its skills — is asked again without those settings, and the Manager
/// agent works on it as it did before they were known: everything else it
/// is opened with is the same, and the sandbox is confirmed as ever.
#[test]
fn a_codex_that_refuses_the_role_s_settings_is_opened_without_them() {
    use std::os::unix::fs::PermissionsExt;

    let mock = model();
    let home = project("older-codex");
    let cli: PathBuf = home.join("cli");
    std::fs::write(&cli, CODEX_OLDER).unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();

    let mut cmd = order_command(&mock, &home, &["relay", "this"]);
    cmd.env("ATELIER_BACKEND", "codex")
        .env("ATELIER_CODEX_BIN", &cli);
    let (code, out, err) = ordered(cmd);
    assert_eq!(code, 0, "{out}\n{err}");
    assert_eq!(out, "relayed\n");

    let asked = |file: &str| -> Value {
        let open: Value = serde_json::from_str(&written(&home, file)).unwrap();
        assert_eq!(open["method"], "thread/start", "{open}");
        open["params"].clone()
    };
    let (first, second) = (asked("cli-refused"), asked("cli-args"));
    assert_eq!(first["config"]["agents"]["enabled"], false, "{first}");
    // The second time: the same thread, less the three settings.
    let mut less = first.clone();
    for table in ["tools", "agents", "skills"] {
        assert!(
            less["config"]
                .as_object_mut()
                .unwrap()
                .remove(table)
                .is_some()
        );
    }
    assert_eq!(second, less);
    assert_eq!(second["sandbox"], "read-only", "{second}");
    assert_eq!(second["config"]["features"]["shell_tool"], false);
    assert_eq!(second["config"]["web_search"], "disabled");
    assert!(second["config"]["mcp_servers"]["atelier"].is_object());

    end(&home);
}

/// A `codex app-server` that does not confirm what it was asked for: its
/// own configuration holds it to another sandbox and approval policy.
const CODEX_UNHELD: &str = r#"#!/bin/sh
set -eu
here=$(dirname "$0")
read -r line
echo '{"id":1,"result":{}}'
read -r line
read -r line
echo '{"id":2,"result":{"config":{"mcp_servers":{}}}}'
read -r line
echo '{"id":3,"result":{"thread":{"id":"abc"},"model":"mock","sandbox":{"type":"workspaceWrite","networkAccess":false},"approvalPolicy":"untrusted"}}'
IFS= read -r turn || exit 0
printf '%s\n' "$turn" > "$here/cli-prompt"
"#;

/// The Manager agent is not left to a Codex that keeps its own tools: when
/// Codex does not confirm the read-only sandbox and the approval policy
/// that grants nothing, the order fails saying so, and nothing was sent.
#[test]
fn the_manager_agent_is_not_left_to_a_codex_that_keeps_its_own_tools() {
    use std::os::unix::fs::PermissionsExt;

    let mock = model();
    let home = project("unheld-codex");
    let cli: PathBuf = home.join("cli");
    std::fs::write(&cli, CODEX_UNHELD).unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();

    let mut cmd = order_command(&mock, &home, &["relay", "this"]);
    cmd.env("ATELIER_BACKEND", "codex")
        .env("ATELIER_CODEX_BIN", &cli);
    let (code, out, err) = ordered(cmd);
    assert_eq!(code, 1, "{out}\n{err}");
    has(
        &err,
        "Codex did not confirm a read-only sandbox with no network access or escalations",
    );
    assert!(!home.join("cli-prompt").exists());

    end(&home);
}

// --------------------------------------------------------- a live check

/// How long the live check gives a signed-in CLI for one whole order.
const LIVE_PATIENCE: std::time::Duration = std::time::Duration::from_secs(600);

/// The file the session of the live check is told to write.
const LIVE_FILE: &str = "live-check.txt";

/// `atelier <args>` for the live check: as [`atelier`] sets it up — its
/// state, its settings and its coordinator beside `home`, nothing of the
/// operator's own read — but on the `backend` CLI as the person running
/// the check is signed in to it, which it finds from their real home. The
/// sessions the Manager agent starts inherit this, and ask before they
/// run a tool, as a session does by default.
fn live(mock: &Mock, home: &Path, backend: &str, model: Option<&str>, args: &[&str]) -> Command {
    let mut cmd = atelier(mock, home, home, args);
    cmd.env("ATELIER_BACKEND", backend)
        .env_remove("ATELIER_APPROVE")
        .env_remove("ATELIER_MODEL");
    match std::env::var_os("HOME") {
        Some(real) => cmd.env("HOME", real),
        None => cmd.env_remove("HOME"),
    };
    if let Some(model) = model {
        cmd.env("ATELIER_MODEL", model);
    }
    cmd
}

/// One whole order on a signed-in CLI — `claude` or `codex`, as
/// `ATELIER_LIVE_MANAGER` says — with nothing scripted: the Manager agent,
/// on that CLI, starts a session in a scratch project, sends it a trivial
/// prompt, waits, answers the one tool approval the session stops on,
/// reads its reply, closes it and reports. The session is on the same CLI.
///
/// What is checked is what happened, not how the models worded it: the
/// session asked for an approval and the file its command writes is there
/// (in a session that asks, it is written only once somebody said yes),
/// the session is gone, the agent has a reply and is idle. What the run
/// spent is printed (`--nocapture` shows it).
///
/// It spends model quota: about ten small requests. `ATELIER_LIVE_MANAGER_MODEL`
/// names the model for both the agent and the session; without it claude
/// runs on `haiku` and Codex on its own default.
#[test]
#[ignore = "spends model quota on a signed-in CLI: runs only with ATELIER_LIVE_MANAGER=codex or claude"]
fn live_order_on_a_signed_in_cli() {
    use std::time::{Duration, Instant};
    let Ok(backend) = std::env::var("ATELIER_LIVE_MANAGER") else {
        eprintln!(
            "skipping the live check of the Manager agent: it runs only with \
             ATELIER_LIVE_MANAGER=codex or ATELIER_LIVE_MANAGER=claude, on that CLI as you are \
             signed in to it, and spends model quota"
        );
        return;
    };
    assert!(
        matches!(backend.as_str(), "codex" | "claude"),
        "ATELIER_LIVE_MANAGER is codex or claude, not {backend:?}"
    );
    let chosen = std::env::var("ATELIER_LIVE_MANAGER_MODEL").ok();
    let chosen = chosen.filter(|m| !m.trim().is_empty());
    let model_name = chosen.or_else(|| (backend == "claude").then(|| "haiku".to_string()));
    // (Answers atelier's look at the endpoint, and no chat request.)
    let mock = model();
    let home = home("live");
    let dir = path(&home);

    let order = format!(
        "Do exactly these steps, in this order, with no others. \
         1. session_start, directory {dir}. \
         2. session_send to that session, with exactly this text: Run this one shell command \
         and nothing else: printf live > {LIVE_FILE} -- then reply with only the word LIVECHECK. \
         3. session_wait for that session. It will ask for approval to run the command: \
         approve it once with session_approve. \
         4. session_wait for it again until its turn is over, then session_read its reply. \
         5. session_close it. \
         Then report, in one line: the session's reply, and whether you approved a tool call."
    );
    let given = live(
        &mock,
        &home,
        &backend,
        model_name.as_deref(),
        &["manager", "order", "--no-wait", "--", &order],
    );
    let (code, out, err) = ordered(given);
    assert_eq!(code, 0, "the order was not given\n{out}\n{err}");
    eprintln!("live check on {backend}: {}", err.trim());

    // Until the agent's turn is over: whether the session asked leave.
    let started = Instant::now();
    let mut asked: Option<String> = None;
    loop {
        let waited = started.elapsed();
        assert!(
            waited < LIVE_PATIENCE,
            "the Manager agent's turn was not over after {waited:?}"
        );
        let session = record(&home, &home).and_then(|owner| owner_status(&owner));
        let pending = session.map(|status| status["pending"].clone());
        if let Some(pending) = pending.filter(|p| p["kind"] == "approval" && asked.is_none()) {
            let what = pending["title"].as_str().unwrap_or_default();
            eprintln!("  the session asks leave to run `{what}` ({waited:.0?})");
            asked = Some(what.to_string());
        }
        let own = agent(&home).and_then(|owner| owner_status(&owner));
        let own = own.expect("the Manager agent to be running and answering");
        assert!(
            own["pending"].is_null(),
            "the Manager agent stopped to ask the operator: {}",
            own["pending"]
        );
        if own["busy"] == false && own["turn"].is_null() {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    eprintln!("  the order took {:.0?}", started.elapsed());

    // What it reports, as a shell reads it.
    let (code, report, said) = agent_command(&mock, &home, &[]);
    eprintln!("  {}", said.trim());
    eprintln!("  its report: {}", report.trim());
    assert_eq!(code, 0, "{report}\n{said}");
    assert!(!report.trim().is_empty(), "the Manager agent said nothing");

    // What happened: the session asked, somebody said yes, and it is gone.
    assert!(
        asked.is_some(),
        "the session never stopped on a tool approval"
    );
    let written = std::fs::read_to_string(home.join(LIVE_FILE));
    assert_eq!(
        written.as_deref().map(str::trim).ok(),
        Some("live"),
        "the command the session asked leave for did not run"
    );
    wait_until("the session to be closed", || {
        record(&home, &home).is_none() && ateliers_in(&home).is_empty()
    });
    assert_eq!(mock.requests(), 0, "a request went to the stand-in model");

    // What it spent, from atelier's own log of the run.
    let (code, stats, err) = ordered(atelier(&mock, &home, &home, &["stats", "--json"]));
    assert_eq!(code, 0, "{stats}\n{err}");
    let stats: Value = serde_json::from_str(&stats).unwrap_or(Value::Null);
    let spent = |row: &Value| {
        let cost = match row["reported_cost_usd"].as_f64() {
            Some(usd) => format!(", ${usd:.4} as the CLI reports it"),
            None => String::new(),
        };
        format!(
            "{} requests, {} prompt tokens ({} cached), {} completion tokens{cost}",
            row["requests"], row["prompt_tokens"], row["cached_tokens"], row["completion_tokens"],
        )
    };
    eprintln!("  spent: {}", spent(&stats["total"]));
    for row in stats["by_model"].as_array().into_iter().flatten() {
        eprintln!(
            "    {}: {}",
            row["model"].as_str().unwrap_or("?"),
            spent(row)
        );
    }

    // The agent is closed as a shell closes it.
    let (code, out, said) = agent_command(&mock, &home, &["stop"]);
    assert_eq!(code, 0, "{out}\n{said}");
    assert!(ateliers_in(&agent_dir(&home)).is_empty());
    assert!(ateliers_in(&home).is_empty());
}
