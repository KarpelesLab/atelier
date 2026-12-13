//! Dedicated CLI reviews, using scripted subprocesses and real Git diffs.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

struct Project(PathBuf);

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Project {
    fn new(script: &str) -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home =
            std::env::temp_dir().join(format!("atelier-cli-review-{}-{stamp}", std::process::id()));
        let root = home.join("project");
        fs::create_dir_all(&root).unwrap();
        for args in [
            &["init", "-q"][..],
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "commit",
                "-qm",
                "initial",
                "--allow-empty",
            ],
        ] {
            assert!(
                Command::new("git")
                    .current_dir(&root)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        fs::write(root.join("new.txt"), "review this change\n").unwrap();
        let tool = home.join("tool");
        fs::write(
            &tool,
            format!("#!/bin/sh\nset -eu\nprintf '%s\\0' \"$@\" > ../args\n{script}\n"),
        )
        .unwrap();
        fs::set_permissions(tool, fs::Permissions::from_mode(0o700)).unwrap();
        let state = home.join("state/projects").join(
            root.canonicalize()
                .unwrap()
                .to_str()
                .unwrap()
                .replace('/', "-"),
        );
        fs::create_dir_all(&state).unwrap();
        for file in ["claude-session", "codex-thread"] {
            fs::write(state.join(file), "saved").unwrap();
        }
        Self(home)
    }

    fn command(&self, backend: &str) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_atelier"));
        cmd.current_dir(self.0.join("project"))
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", &self.0)
            .env("ATELIER_STATE_DIR", self.0.join("state"))
            .env("ATELIER_NO_COORDINATOR", "1")
            .env("ATELIER_CODEX_BIN", self.0.join("tool"))
            .env("ATELIER_CLAUDE_BIN", self.0.join("tool"))
            .env("ATELIER_CLAUDE_BUILTINS", "keep")
            .env("ATELIER_MODE", "yolo")
            .env("ATELIER_BACKEND", backend)
            .args(["review", "--uncommitted", "--output-format=json"]);
        cmd
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.0.join(path)).unwrap()
    }

    fn check(&self, out: Output) {
        assert!(out.status.success(), "{out:?}");
        let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(answer["reviewed"]["files"][0], "new.txt");
        assert!(answer["findings"].as_array().unwrap().is_empty());
        let state = fs::read_dir(self.0.join("state/projects"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        for file in ["claude-session", "codex-thread"] {
            assert_eq!(fs::read_to_string(state.join(file)).unwrap(), "saved");
        }
    }
}

const CODEX: &str = r#"
receive() {
    IFS= read -r line
    printf '%s\n' "$line" >> ../requests
}
receive
echo '{"id":1,"result":{}}'
receive
receive
echo '{"id":2,"result":{"config":{"mcp_servers":{"external":{"command":"not-used"}}}}}'
receive
"#;

#[test]
fn codex_requires_a_confirmed_read_only_sandbox_before_sending_the_diff() {
    let p = Project::new(&format!(
        "{CODEX}\n{}",
        r#"
echo '{"id":3,"result":{"thread":{"id":"t","ephemeral":true},"sandbox":{"type":"workspaceWrite"},"approvalPolicy":"never"}}'
receive || exit 0
"#
    ));
    let out = p.command("codex").output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("read-only sandbox"),
        "{out:?}"
    );
    assert!(!p.read("requests").contains("review this change"));
}

#[test]
fn codex_review_denies_native_calls_and_isolates_the_relay() {
    let p = Project::new(&format!(
        "{CODEX}\n{}",
        r#"
echo '{"id":3,"result":{"thread":{"id":"t","ephemeral":true},"sandbox":{"type":"readOnly","networkAccess":false},"approvalPolicy":"never"}}'
receive
echo '{"id":4,"result":{"turn":{"id":"one"}}}'
echo '{"id":5,"method":"item/commandExecution/requestApproval","params":{"threadId":"t","turnId":"one","command":"echo hello"}}'
receive
echo '{"method":"item/completed","params":{"threadId":"t","turnId":"one","item":{"type":"agentMessage","id":"a","text":"{\"findings\":[]}"}}}'
echo '{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"one","status":"completed"}}}'
"#
    ));
    let out = p
        .command("codex")
        .env("ATELIER_MODEL", "fixture#xhigh")
        .output()
        .unwrap();
    p.check(out);
    let args = p.read("args");
    assert!(args.contains("--disable\0shell_tool\0"));
    let requests: Vec<Value> = p
        .read("requests")
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(requests[2]["method"], "config/read");
    assert_eq!(requests[3]["method"], "thread/start");
    let start = &requests[3]["params"];
    assert_eq!(start["ephemeral"], true);
    assert_eq!(start["sandbox"], "read-only");
    assert_eq!(start["approvalPolicy"], "never");
    assert!(
        start["developerInstructions"]
            .as_str()
            .unwrap()
            .contains("You are a code reviewer")
    );
    assert_eq!(start["config"]["mcp_servers"]["external"]["enabled"], false);
    assert_eq!(
        start["config"]["mcp_servers"]["atelier"]["default_tools_approval_mode"],
        "approve"
    );
    let turn = &requests[4]["params"];
    assert_eq!(turn["model"], "fixture");
    assert_eq!(turn["effort"], "xhigh");
    assert_eq!(turn["sandboxPolicy"]["type"], "readOnly");
    assert!(
        turn["input"][0]["text"]
            .as_str()
            .unwrap()
            .contains("review this change")
    );
    assert_eq!(requests[5]["result"]["decision"], "decline");
}

#[test]
fn claude_review_uses_only_the_relay_even_with_keep_builtins() {
    let p = Project::new(
        r#"
IFS= read -r user
printf '%s\n' "$user" > ../prompt
uuid=$(printf '%s' "$user" | sed 's/.*"uuid":"\([^"]*\)".*/\1/')
echo '{"type":"system","subtype":"init","session_id":"new","model":"fixture"}'
echo "{\"type\":\"command_lifecycle\",\"state\":\"started\",\"command_uuid\":\"$uuid\"}"
echo '{"type":"control_request","request_id":"q","request":{"subtype":"can_use_tool","tool_name":"Write","input":{"file_path":"new.txt"}}}'
IFS= read -r reply
printf '%s\n' "$reply" > ../reply
echo '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"{\"findings\":[]}"}}}'
echo '{"type":"result","result":"{\"findings\":[]}","num_turns":1}'
echo "{\"type\":\"command_lifecycle\",\"state\":\"completed\",\"command_uuid\":\"$uuid\"}"
"#,
    );
    let out = p
        .command("claude")
        .env("ATELIER_MODEL", "sonnet#low")
        .env("ATELIER_EFFORT", "max")
        .output()
        .unwrap();
    p.check(out);
    let args = p.read("args");
    for want in [
        "--tools\0\0",
        "--strict-mcp-config\0",
        "--restricted\0",
        "--no-session-persistence\0",
        "--system-prompt\0You are a code reviewer",
        "--effort\0max\0",
        "--model\0sonnet\0",
    ] {
        assert!(args.contains(want), "missing {want}");
    }
    assert!(!args.contains("--resume"));
    assert!(p.read("prompt").contains("review this change"));
    let reply: Value = serde_json::from_str(&p.read("reply")).unwrap();
    assert_eq!(reply["response"]["response"]["behavior"], "deny");
}

#[test]
fn invalid_cli_effort_stops_before_launch() {
    let p = Project::new("exit 2");
    let out = p
        .command("claude")
        .env("ATELIER_EFFORT", "minimal")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("ATELIER_EFFORT"),
        "{out:?}"
    );
    assert!(!p.0.join("args").exists());
}
