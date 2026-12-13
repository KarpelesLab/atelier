//! Keep one MCP session alive across calls. A deterministic nixvm stand-in
//! holds a job open until a second one runs, then returns a real Git bundle.
#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

const NIXVM: &str = r#"#!/bin/sh
set -eu
case "$(cat task)" in
  *"prepare change")
    echo preparing
    n=0
    while [ ! -f "$HOME/go" ]; do
        n=$((n + 1))
        [ "$n" -lt 600 ] || exit 70
        sleep 0.05
    done
    git init -q -b worker scratch
    base=$(git -C scratch bundle unbundle "$PWD/input.bundle" | awk '$2 == "HEAD" {print $1}')
    git -C scratch checkout -q "$base"
    echo worker >> scratch/note
    git -C scratch -c user.name=Worker -c user.email=worker@example.org commit -qam change
    git -C scratch bundle create "$PWD/result.bundle" HEAD "^$base"
    echo ready
    ;;
  block)
    echo "$PWD" > "$HOME/staging"
    echo on-standby
    exec sleep 60
    ;;
  fail)
    echo "Worker 00000000000000000000000000000000 returned something"
    echo "diagnostic" >&2
    exit 44
    ;;
  *) echo "finished" ;;
esac
"#;

struct Server {
    home: PathBuf,
    child: Child,
    stdout: BufReader<ChildStdout>,
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.home);
    }
}

impl Server {
    fn new(real: bool) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home =
            std::env::temp_dir().join(format!("atelier-jobs-{}-{nonce}", std::process::id()));
        let repo = home.join("repo");
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("note"), "base\n").unwrap();
        fs::write(
            repo.join("atelier.toml"),
            "[agents]\nmax_background=2\n[permissions]\nallow=['vm_task','vm_test','vm_git']\n",
        )
        .unwrap();
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["add", "."],
            vec![
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "commit",
                "-qm",
                "start",
            ],
        ] {
            assert!(
                Command::new("git")
                    .current_dir(&repo)
                    .env("HOME", &home)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let vm = home.join("nixvm");
        fs::write(&vm, NIXVM).unwrap();
        fs::set_permissions(&vm, fs::Permissions::from_mode(0o700)).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_atelier"));
        cmd.arg("mcp")
            .current_dir(&repo)
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .env("ATELIER_STATE_DIR", home.join("state"))
            .env("ATELIER_TRUST_PROJECT", "1")
            .env("ATELIER_WORKER", "codex")
            .env("ATELIER_WORKER_BIN", "/bin/true");
        if real {
            if let Some(path) = std::env::var_os("ATELIER_NIXVM_BIN") {
                cmd.env("ATELIER_NIXVM_BIN", path);
            }
            let cache = std::env::var_os("NIXVM_CACHE")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap()).join(".nixvm"));
            cmd.env("NIXVM_CACHE", cache);
        } else {
            cmd.env("ATELIER_NIXVM_BIN", vm);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            home,
            child,
            stdout,
        }
    }

    fn call(&mut self, name: &str, args: Value, success: bool) -> String {
        let request = json!({
            "jsonrpc":"2.0", "id":1, "method":"tools/call",
            "params":{"name":name,"arguments":args}
        });
        writeln!(self.child.stdin.as_mut().unwrap(), "{request}").unwrap();
        let mut reply = String::new();
        self.stdout.read_line(&mut reply).unwrap();
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["result"]["isError"], !success, "{reply}");
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn start(&mut self, name: &str, mut args: Value) -> String {
        args["background"] = json!(true);
        let text = self.call(name, args, true);
        let id = text.split_whitespace().next().unwrap();
        assert!(id.starts_with("job-"), "{text}");
        id.to_string()
    }

    fn job(&mut self, action: &str, id: &str) -> String {
        self.call("vm_git", json!({"action":action,"id":id}), true)
    }

    fn started(&mut self, id: &str, output: &str) {
        let start = Instant::now();
        loop {
            let text = self.call(
                "vm_git",
                json!({"action":"wait","id":id,"wait_ms":100}),
                true,
            );
            assert!(text.contains(" running "), "{text}");
            if text.lines().skip(1).any(|line| line.contains(output)) {
                return;
            }
            assert!(start.elapsed() < Duration::from_secs(30), "{text}");
        }
    }
}

#[test]
fn independent_jobs_can_run_report_cancel_and_return_a_reviewable_result() {
    let mut server = Server::new(false);
    let coder = server.start("vm_task", json!({"prompt":"prepare change"}));
    let test = server.start("vm_test", json!({"command":"block"}));
    assert_ne!(coder, test);
    server.started(&coder, "preparing");
    server.started(&test, "on-standby");
    let list = server.call("vm_git", json!({"action":"jobs"}), true);
    assert!(list.contains(&format!("{coder} running codex")), "{list}");
    assert!(list.contains(&format!("{test} running test")), "{list}");
    let refused = server.call(
        "vm_test",
        json!({"command":"third","background":true}),
        false,
    );
    assert!(refused.contains("limit reached (2)"), "{refused}");

    let poll = server.call(
        "vm_git",
        json!({"action":"wait","id":test,"wait_ms":0}),
        true,
    );
    assert!(poll.contains("on-standby"), "{poll}");
    server.job("cancel", &test);
    let stopped = server.job("wait", &test);
    assert!(stopped.contains(" cancelled "), "{stopped}");
    let staging = fs::read_to_string(server.home.join("staging")).unwrap();
    assert!(!PathBuf::from(staging.trim()).exists());
    assert!(server.job("jobs", &coder).contains(" running codex"));

    fs::write(server.home.join("go"), "").unwrap();
    let result = server.job("wait", &coder);
    assert!(
        result.contains(" completed codex ") && result.contains("ready"),
        "{result}"
    );
    let worker = result
        .lines()
        .next()
        .unwrap()
        .split_once(" worker ")
        .unwrap()
        .1
        .split_whitespace()
        .next()
        .unwrap();
    assert!(server.job("diff", worker).contains("+worker"));
    assert_eq!(
        fs::read_to_string(server.home.join("repo/note")).unwrap(),
        "base\n"
    );
    let failing = server.start("vm_test", json!({"command":"fail","from":worker}));
    let failed = server.job("wait", &failing);
    assert!(
        failed.contains(" failed test ") && failed.contains("44") && failed.contains("diagnostic"),
        "{failed}"
    );
    assert!(failed.contains(&format!("from {worker}")), "{failed}");
    assert!(
        !failed.lines().next().unwrap().contains(" worker "),
        "{failed}"
    );
    assert_eq!(server.job("cancel", &failing), failed);
}

#[test]
fn closing_mcp_stops_unfinished_jobs_and_clears_staging() {
    let mut server = Server::new(false);
    let test = server.start("vm_test", json!({"command":"block"}));
    server.started(&test, "on-standby");
    let staging = fs::read_to_string(server.home.join("staging")).unwrap();
    drop(server.child.stdin.take());
    assert!(server.child.wait().unwrap().success());
    assert!(!PathBuf::from(staging.trim()).exists());
}

#[test]
fn job_and_worker_ids_are_distinct_and_invalid_options_are_refused() {
    let mut server = Server::new(false);
    let id = server.start("vm_test", json!({"command":"pass"}));
    assert!(server.job("wait", &id).contains("completed test"));
    for args in [
        json!({"action":"wait","id":id,"wait_ms":120001}),
        json!({"action":"wait","id":id,"wait_ms":-1}),
        json!({"action":"cancel"}),
        json!({"action":"wait","id":"not-a-job"}),
        json!({"action":"diff","id":id}),
    ] {
        server.call("vm_git", args, false);
    }
    server.call(
        "vm_test",
        json!({"command":"test","background":"yes"}),
        false,
    );
    server.call(
        "vm_test",
        json!({"command":"test","from":id,"background":true}),
        false,
    );
}

#[test]
#[ignore = "requires nixvm and Azusa Git, no agent login"]
fn real_azusa_parallel_test_and_cancellation() {
    let mut server = Server::new(true);
    let long = server.start(
        "vm_test",
        json!({"command":"echo private > note; echo sleeping; sleep 60"}),
    );
    server.started(&long, "sleeping");
    let short = server.start("vm_test", json!({"command":"cat note"}));
    let result = server.call(
        "vm_git",
        json!({"action":"wait","id":short,"wait_ms":30000}),
        true,
    );
    assert!(
        result.contains(" completed test ") && result.lines().any(|line| line == "base"),
        "{result}"
    );
    assert!(server.job("jobs", &long).contains(" running test"));
    server.job("cancel", &long);
    assert!(server.job("wait", &long).contains(" cancelled "));
    assert_eq!(
        fs::read_to_string(server.home.join("repo/note")).unwrap(),
        "base\n"
    );
}
