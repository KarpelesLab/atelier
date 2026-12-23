//! A CLI backend hears of a background job that ends while the session is
//! idle: atelier starts a turn for it. Both adapters, against scripted CLIs
//! that call atelier's `bash` through the relay atelier gives them — no
//! account, model or installed CLI required.
#![cfg(unix)]

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

mod support;

/// How long anything here may take before the test gives up.
const PATIENCE: Duration = Duration::from_secs(60);

/// The prompt of the line interface.
const PROMPT: &str = "› ";

/// What both fixtures start with: `call_bash <entry>` calls atelier's
/// `bash` the way the CLI would, through the relay whose MCP entry is
/// somewhere in `<entry>`, and starts a background job that ends when the
/// test says so (`../release`) — or after a minute, whatever became of the
/// test.
const RELAY: &str = r#"
call_bash() {
    exe=$(printf '%s' "$1" | sed 's/.*"command":"\([^"]*\)".*/\1/')
    socket=$(printf '%s' "$1" | sed 's/.*"mcp-serve","\([^"]*\)".*/\1/')
    token=$(printf '%s' "$1" | sed 's/.*"ATELIER_MCP_TOKEN":"\([^"]*\)".*/\1/')
    printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"bash","arguments":{"command":"n=0; while [ ! -e ../release ] && [ $n -lt 1200 ]; do sleep 0.05; n=$((n+1)); done; echo finished","background":true}}}' \
        | ATELIER_MCP_TOKEN="$token" "$exe" mcp-serve "$socket" > ../started
}
"#;

/// `claude`: the first turn starts the job and answers; whatever is sent
/// next is kept (`../second`) and answered too.
const CLAUDE: &str = r#"
config=
while [ $# -gt 0 ]; do
    if [ "$1" = --mcp-config ]; then config=$2; fi
    shift
done
answer() {
    uuid=$(printf '%s' "$1" | sed 's/.*"uuid":"\([^"]*\)".*/\1/')
    echo "{\"type\":\"command_lifecycle\",\"state\":\"started\",\"command_uuid\":\"$uuid\"}"
    if [ "$2" = started ]; then call_bash "$config"; fi
    echo "{\"type\":\"stream_event\",\"event\":{\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"$2\"}}}"
    echo "{\"type\":\"assistant\",\"uuid\":\"$2\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"$2\"}]}}"
    echo "{\"type\":\"result\",\"result\":\"$2\",\"num_turns\":1}"
    echo "{\"type\":\"command_lifecycle\",\"state\":\"completed\",\"command_uuid\":\"$uuid\"}"
}
IFS= read -r user
echo '{"type":"system","subtype":"init","session_id":"session"}'
answer "$user" started
IFS= read -r next || exit 0
printf '%s\n' "$next" > ../second
answer "$next" noted
IFS= read -r last || exit 0
"#;

/// `codex app-server`: the same two turns.
const CODEX: &str = r#"
test "$1" = app-server
answer() {
    echo "{\"id\":$1,\"result\":{\"turn\":{\"id\":\"$2\"}}}"
    if [ "$2" = started ]; then call_bash "$open"; fi
    echo "{\"method\":\"item/completed\",\"params\":{\"threadId\":\"thread\",\"turnId\":\"$2\",\"item\":{\"id\":\"text\",\"type\":\"agentMessage\",\"text\":\"$2\"}}}"
    echo "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"thread\",\"turn\":{\"id\":\"$2\",\"status\":\"completed\"}}}"
}
read -r init
echo '{"id":1,"result":{}}'
read -r initialized
IFS= read -r open
echo '{"id":2,"result":{"thread":{"id":"thread"}}}'
read -r turn
answer 3 started
IFS= read -r next || exit 0
printf '%s\n' "$next" > ../second
answer 4 noted
IFS= read -r last || exit 0
"#;

/// Everything `from` says, as it is said, and the thread that listens
/// until it closes.
fn heard(mut from: impl Read + Send + 'static) -> (Arc<Mutex<String>>, JoinHandle<()>) {
    let said = Arc::new(Mutex::new(String::new()));
    let keep = Arc::clone(&said);
    let reader = thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = from.read(&mut buf) {
            if n == 0 {
                break;
            }
            keep.lock()
                .unwrap()
                .push_str(&String::from_utf8_lossy(&buf[..n]));
        }
    });
    (said, reader)
}

/// A test's home — the fixture, the project, and the temporary directory
/// of the session under test — removed when the test ends, passed or not.
struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The session under test, which does not outlive the test either.
/// Declared after its [`Home`], so that it ends first.
struct Run {
    child: Child,
    home: PathBuf,
}

impl Drop for Run {
    fn drop(&mut self) {
        // The job first, which would wait out its minute: let it go, and
        // give it the moment it takes to see that.
        let _ = fs::write(self.home.join("release"), "");
        if self.child.try_wait().ok().flatten().is_none() {
            thread::sleep(Duration::from_millis(200));
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Wait until `done` holds; `what` and `state` name the wait when it
/// does not come to hold.
fn wait_for(what: &str, state: &dyn Fn() -> String, done: impl Fn() -> bool) {
    let since = Instant::now();
    while !done() {
        assert!(since.elapsed() < PATIENCE, "no {what}: {}", state());
        thread::sleep(Duration::from_millis(20));
    }
}

/// The session's CLI starts a background job in its first turn and ends
/// the turn. Nothing is typed after that: when the job ends, the session —
/// idle at its prompt — shows the user the job's line, says it starts a
/// turn, and the CLI is sent the job's notice with the reason the turn
/// started. The CLI's answer is shown, and the session is at its prompt
/// again, with nothing more to start.
fn a_job_that_ends_while_idle_starts_a_turn(backend: &str, script: &str) {
    let kept = Home(support::home(&format!("{backend}-idle")));
    let home = kept.0.clone();
    fs::create_dir_all(home.join("project")).unwrap();
    // What the session keeps in its temporary directory (the relay's
    // socket) goes with the home; the name is short, for the socket's path.
    fs::create_dir_all(home.join("t")).unwrap();
    let cli = home.join("tool");
    fs::write(&cli, format!("#!/bin/sh\nset -eu\n{RELAY}\n{script}\n")).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_atelier"))
        .current_dir(home.join("project"))
        .env_clear()
        .env("HOME", &home)
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("TMPDIR", home.join("t"))
        .env("ATELIER_NO_COORDINATOR", "1")
        .env("ATELIER_STATE_DIR", home.join("state"))
        .env("ATELIER_CODEX_BIN", &cli)
        .env("ATELIER_CLAUDE_BIN", &cli)
        .env("ATELIER_BACKEND", backend)
        .env("ATELIER_APPROVE", "all")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut run = Run {
        child,
        home: home.clone(),
    };
    let mut stdin = run.child.stdin.take().unwrap();
    let (stdout, out) = heard(run.child.stdout.take().unwrap());
    let (stderr, err) = heard(run.child.stderr.take().unwrap());
    let readers = [out, err];
    let said = || {
        format!(
            "\n--- stdout\n{}\n--- stderr\n{}",
            stdout.lock().unwrap(),
            stderr.lock().unwrap()
        )
    };
    let prompts = || stdout.lock().unwrap().matches(PROMPT).count();

    writeln!(stdin, "start it").unwrap();
    // The turn is over and the session waits at its prompt; the job runs.
    wait_for("prompt after the first turn", &said, || prompts() >= 2);
    let started = fs::read_to_string(home.join("started")).unwrap();
    assert!(started.contains("job-1"), "{backend}: {started}");
    thread::sleep(Duration::from_millis(500));
    assert!(!home.join("second").exists(), "{backend}: {}", said());
    assert_eq!(prompts(), 2, "{backend}: {}", said());

    // The job ends. Nobody types anything.
    fs::write(home.join("release"), "").unwrap();
    wait_for("prompt after the turn atelier starts", &said, || {
        prompts() >= 3
    });
    let second = fs::read_to_string(home.join("second")).unwrap();
    for part in [
        "<background-job id=\\\"job-1\\\" exit=\\\"0\\\"",
        "output:\\nfinished\\n</background-job>",
        "[background work ended] Nobody typed this prompt",
    ] {
        assert!(second.contains(part), "{backend}: no {part} in {second}");
    }
    let job = second.find("<background-job ").unwrap();
    let why = second.find("[background work ended]").unwrap();
    assert!(job < why, "{backend}: {second}");

    // One turn for it, and the session is idle again.
    thread::sleep(Duration::from_millis(500));
    assert_eq!(prompts(), 3, "{backend}: {}", said());
    writeln!(stdin, "/quit").unwrap();
    drop(stdin);
    let status = run.child.wait().unwrap();
    for reader in readers {
        reader.join().unwrap();
    }
    assert!(status.success(), "{backend}: {}", said());
    // What the user saw of it, in order: the first answer, the job's line,
    // why a turn starts, its answer.
    let shown = stdout.lock().unwrap().clone();
    let mut from = 0;
    for part in [
        "started",
        "⚙ job 1 finished (exit 0, ",
        "⏰ a turn for what ended in the background (1 of 5 without you)",
        "noted",
    ] {
        let at = shown[from..].find(part);
        from += at.unwrap_or_else(|| panic!("{backend}: no {part:?} in turn: {shown}"));
    }
    assert_eq!(shown.matches("⚙ job 1 finished").count(), 1, "{shown}");
    assert_eq!(shown.matches("⏰").count(), 1, "{shown}");
}

#[test]
fn claude_is_told_of_a_job_that_ends_while_the_session_is_idle() {
    a_job_that_ends_while_idle_starts_a_turn("claude", CLAUDE);
}

#[test]
fn codex_is_told_of_a_job_that_ends_while_the_session_is_idle() {
    a_job_that_ends_while_idle_starts_a_turn("codex", CODEX);
}
