//! The real atelier binary against a scripted stdio app-server. No account,
//! model, network service or Codex installation required.

#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

mod support;

struct Project(PathBuf);

impl Project {
    fn new(script: &str) -> Self {
        let dir = support::home("codex");
        fs::create_dir_all(dir.join("project")).unwrap();
        let exe = dir.join("codex");
        fs::write(
            &exe,
            format!(
                r#"#!/bin/sh
set -eu
test "$1" = app-server
receive() {{
    IFS= read -r line || return 1
    printf '%s\n' "$line" >> ../requests
}}
receive
echo '{{"id":1,"result":{{}}}}'
receive
receive
{script}
"#
            ),
        )
        .unwrap();
        fs::set_permissions(exe, fs::Permissions::from_mode(0o700)).unwrap();
        Self(dir)
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_atelier"));
        cmd.current_dir(self.0.join("project"))
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", &self.0)
            .env("ATELIER_BASE_URL", "http://127.0.0.1:1/v1")
            .env("ATELIER_NO_COORDINATOR", "1")
            .env("ATELIER_STATE_DIR", self.0.join("state"))
            .env("ATELIER_CODEX_BIN", self.0.join("codex"))
            .env("ATELIER_MODEL", "chosen");
        cmd
    }

    fn install_npm_link(&self) -> PathBuf {
        let dir = self.0.join(".npm-global/bin");
        fs::create_dir_all(&dir).unwrap();
        let link = dir.join("codex");
        std::os::unix::fs::symlink("../../codex", &link).unwrap();
        link
    }

    fn requests(&self) -> Vec<Value> {
        lines(&fs::read(self.0.join("requests")).unwrap())
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn lines(bytes: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect()
}

fn success(out: Output) -> Vec<Value> {
    assert!(out.status.success(), "{out:?}");
    lines(&out.stdout)
}

#[test]
fn doctor_prefers_override_then_path_then_npm() {
    let project = Project::new("");
    let npm = project.install_npm_link();
    let dir = project.0.join("bin");
    fs::create_dir(&dir).unwrap();
    let on_path = dir.join("codex");
    let mut doctor = project.command();
    doctor
        .env("PATH", &dir)
        .args(["doctor", "--codex", "--offline", "--json"]);
    let check = |cmd: &mut Command, expected: &std::path::Path| {
        let output = success(cmd.output().unwrap());
        let backend = output[0]["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "backend")
            .unwrap();
        assert_eq!(
            backend["detail"],
            format!("Codex CLI at {} (--codex)", expected.display())
        );
    };

    fs::write(&on_path, "not executable").unwrap();
    doctor.env_remove("ATELIER_CODEX_BIN");
    check(&mut doctor, &npm);
    fs::set_permissions(&on_path, fs::Permissions::from_mode(0o700)).unwrap();
    check(&mut doctor, &on_path);
    let explicit = project.0.join("codex");
    doctor.env("ATELIER_CODEX_BIN", &explicit);
    check(&mut doctor, &explicit);
}

#[test]
fn one_process_streams_two_prompts_and_the_next_resumes_that_thread() {
    let project = Project::new(
        r#"
echo '{"id":2,"result":{"thread":{"id":"thread-1"},"model":"chosen"}}'
for id in 3 4; do
    receive || exit 0
    echo '{"method":"item/started","params":{"threadId":"thread-1","turnId":"t","item":{"type":"agentMessage","id":"a","phase":"final_answer"}}}'
    echo "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"t\"}}}"
    echo '{"method":"item/agentMessage/delta","params":{"threadId":"other","turnId":"t","itemId":"a","delta":"noise"}}'
    echo '{"method":"item/agentMessage/delta","params":{"threadId":"thread-1","turnId":"t","itemId":"a","delta":"he"}}'
    echo '{"method":"item/completed","params":{"threadId":"thread-1","turnId":"t","item":{"type":"agentMessage","id":"a","text":"hello"}}}'
    echo '{"method":"thread/tokenUsage/updated","params":{"threadId":"thread-1","turnId":"t","tokenUsage":{"last":{"inputTokens":15,"outputTokens":4}}}}'
    echo '{"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"t","status":"completed"}}}'
done
"#,
    );
    let mut child = project
        .command()
        .args([
            "--codex",
            "-p",
            "--max-turns",
            "1",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
        ])
        .env("ATELIER_BACKEND", "claude")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(
        child.stdin.take().unwrap(),
        "{}\n{}",
        json!({"type":"user","text":"one"}),
        json!({"type":"user","text":"two"})
    )
    .unwrap();
    let events = success(child.wait_with_output().unwrap());
    let results: Vec<_> = events.iter().filter(|v| v["type"] == "result").collect();
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|r| r["result"] == "hello"), "{events:?}");
    assert_eq!(results[0]["usage"]["context_tokens"], 15);
    assert_eq!(results[1]["usage"]["output_tokens"], 4);
    let req = project.requests();
    assert_eq!(req.len(), 5);
    assert_eq!(req[0]["method"], "initialize");
    assert_eq!(req[1]["method"], "initialized");
    assert_eq!(req[2]["method"], "thread/start");
    assert_eq!(req[2]["params"]["model"], "chosen");
    assert_eq!(
        req[2]["params"]["config"]["mcp_servers"]["atelier"]["args"][0],
        "mcp-serve"
    );
    assert_eq!(req[3]["method"], "turn/start");
    assert!(
        req[3]["params"]["input"][0]["text"]
            .as_str()
            .unwrap()
            .ends_with("one")
    );
    assert_eq!(req[4]["params"]["threadId"], "thread-1");
    project.install_npm_link();
    let out = project
        .command()
        .env_remove("ATELIER_CODEX_BIN")
        .env("PATH", project.0.join("project"))
        .env_remove("ATELIER_BASE_URL")
        .args(["-c", "-p", "three", "--output-format", "json"])
        .output()
        .unwrap();
    assert_eq!(success(out)[0]["result"], "hello");
    let req = project.requests();
    assert_eq!(req[7]["method"], "thread/resume");
    assert_eq!(req[7]["params"]["threadId"], "thread-1");
}

#[test]
fn server_requests_have_their_own_ids_and_must_pass_the_policy() {
    let project = Project::new(
        r#"
echo '{"id":2,"result":{"thread":{"id":"abc"}}}'
receive
echo '{"id":3,"result":{"turn":{"id":"t"}}}'
echo '{"method":"item/started","params":{"threadId":"abc","turnId":"t","item":{"id":"call","type":"commandExecution","command":"echo example"}}}'
echo '{"id":3,"method":"item/commandExecution/requestApproval","params":{"threadId":"abc","turnId":"t","itemId":"call","command":"echo example"}}'
receive
echo '{"method":"item/completed","params":{"threadId":"abc","turnId":"t","item":{"id":"call","type":"commandExecution","status":"declined"}}}'
echo '{"id":"probe","method":"unrecognized","params":{"threadId":"abc","turnId":"t"}}'
receive
echo '{"id":"relay","method":"mcpServer/elicitation/request","params":{"threadId":"abc","turnId":"t","serverName":"atelier","mode":"form","_meta":{"codex_approval_kind":"mcp_tool_call","tool_name":"read"},"requestedSchema":{"type":"object","properties":{}}}}'
receive
echo '{"id":"external","method":"mcpServer/elicitation/request","params":{"threadId":"abc","turnId":"t","serverName":"other","mode":"form","_meta":{"codex_approval_kind":"mcp_tool_call"},"requestedSchema":{"type":"object","properties":{}}}}'
receive
echo '{"method":"turn/completed","params":{"threadId":"abc","turn":{"id":"t","status":"failed","error":{"message":"test error"}}}}'
"#,
    );
    let out = project
        .command()
        .args([
            "--codex",
            "--mode",
            "plan",
            "--print",
            "check",
            "--output-format",
            "stream-json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let events = lines(&out.stdout);
    assert!(
        events.last().unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("test error")
    );
    assert!(events.iter().any(|v| v["type"] == "tool_start"));
    assert!(
        events
            .iter()
            .any(|v| v["type"] == "tool_end" && v["ok"] == false)
    );
    let req = project.requests();
    assert_eq!(req[2]["params"]["sandbox"], "read-only");
    assert_eq!(req[3]["params"]["sandboxPolicy"]["type"], "readOnly");
    assert_eq!(req[4], json!({"id":3,"result":{"decision":"decline"}}));
    assert_eq!(req[5]["id"], "probe");
    assert_eq!(req[5]["error"]["code"], -32601);
    assert_eq!(req[6]["result"]["action"], "accept");
    assert_eq!(req[7]["result"]["action"], "decline");
}

#[test]
fn incompatible_flags_and_invalid_limits_never_start_a_turn() {
    let project = Project::new("exit 1");
    for other in ["--claude", "--local"] {
        let out = project
            .command()
            .args(["--codex", other, "-p", "hi"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
    }
    let out = project
        .command()
        .args(["--codex", "--max-turns", "0", "-p", "hi"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--max-turns"));
    assert!(!project.0.join("requests").exists());
}

#[test]
fn final_step_interrupts_another_tool_and_preserves_the_reason_on_late_completion() {
    let project = Project::new(
        r#"
echo '{"id":2,"result":{"thread":{"id":"abc"}}}'
receive
echo '{"id":3,"result":{"turn":{"id":"t"}}}'
echo '{"method":"item/started","params":{"threadId":"abc","turnId":"t","item":{"id":"first","type":"commandExecution","command":"pwd"}}}'
echo '{"method":"item/completed","params":{"threadId":"abc","turnId":"t","item":{"id":"first","type":"commandExecution","status":"completed"}}}'
for repeat in 1 2; do
    echo '{"method":"thread/tokenUsage/updated","params":{"threadId":"abc","turnId":"t","tokenUsage":{"last":{"inputTokens":5,"outputTokens":7},"total":{"totalTokens":12}}}}'
done
echo '{"method":"item/started","params":{"threadId":"abc","turnId":"t","item":{"id":"second","type":"mcpToolCall","server":"atelier","tool":"read"}}}'
echo '{"id":"late","method":"mcpServer/elicitation/request","params":{"threadId":"abc","turnId":"t","serverName":"atelier","mode":"form","_meta":{"codex_approval_kind":"mcp_tool_call"},"requestedSchema":{"properties":{}}}}'
echo '{"method":"turn/completed","params":{"threadId":"abc","turn":{"id":"t","status":"completed"}}}'
receive || exit 0
receive || exit 0
"#,
    );
    let out = project
        .command()
        .args([
            "--codex",
            "--max-turns",
            "2",
            "-p",
            "go",
            "--output-format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let result = &lines(&out.stdout)[0];
    assert_eq!(result["subtype"], "max_turns");
    assert_eq!(result["num_steps"], 2);
    assert_eq!(result["usage"]["output_tokens"], 7);
    let req = project.requests();
    assert_eq!(req[4]["method"], "turn/interrupt");
    assert_eq!(req[4]["params"], json!({"threadId":"abc","turnId":"t"}));
    assert_eq!(req[5]["id"], "late");
    assert_eq!(req[5]["error"]["code"], -32601);
}

#[test]
fn serve_max_turns_stops_an_early_tool_even_without_usage_telemetry() {
    let project = Project::new(
        r#"
echo '{"id":2,"result":{"thread":{"id":"abc"}}}'
receive
echo '{"method":"item/started","params":{"threadId":"abc","turnId":"t","item":{"id":"early","type":"commandExecution","command":"pwd"}}}'
echo '{"id":3,"result":{"turn":{"id":"t"}}}'
echo '{"method":"turn/completed","params":{"threadId":"abc","turn":{"id":"t","status":"interrupted"}}}'
receive || exit 0
"#,
    );
    let mut child = project
        .command()
        .args(["serve", "--codex"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    for req in [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
        json!({"jsonrpc":"2.0","id":2,"method":"turn/start","params":{"text":"go","max_turns":1}}),
    ] {
        writeln!(input, "{req}").unwrap();
    }
    let ended = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap())
        .find(|event| event["method"] == "turn/ended" || event["error"].is_object())
        .unwrap();
    drop(input);
    child.wait().unwrap();
    assert_eq!(ended["params"]["status"], "max_turns", "{ended}");
    assert_eq!(ended["params"]["steps"], 1);
    assert_eq!(project.requests()[4]["method"], "turn/interrupt");
}

#[test]
fn a_live_budget_limit_stops_codex_without_waiting_for_the_end_of_the_prompt() {
    let project = Project::new(
        r#"
echo '{"id":2,"result":{"thread":{"id":"abc"},"model":"chosen"}}'
receive
echo '{"id":3,"result":{"turn":{"id":"t"}}}'
echo '{"method":"thread/tokenUsage/updated","params":{"threadId":"abc","turnId":"t","tokenUsage":{"last":{"inputTokens":9,"outputTokens":10},"total":{"totalTokens":19}}}}'
echo '{"method":"item/started","params":{"threadId":"abc","turnId":"t","item":{"id":"blocked","type":"commandExecution","command":"pwd"}}}'
echo '{"method":"turn/completed","params":{"threadId":"abc","turn":{"id":"t","status":"interrupted"}}}'
receive || exit 0
"#,
    );
    let cfg = project.0.join(".config/atelier");
    fs::create_dir_all(&cfg).unwrap();
    fs::write(cfg.join("atelier.toml"),
        "[budget]\nsession = 1.0\n[[price]]\nmodel = 'codex/chosen'\ninput = 0.0\noutput = 100000.0\n",
    ).unwrap();
    let out = project
        .command()
        .args(["--codex", "-p", "go", "--output-format", "json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let result = &lines(&out.stdout)[0];
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("session budget exhausted"),
        "{result}"
    );
    assert_eq!(result["num_steps"], 1);
    assert_eq!(project.requests()[4]["method"], "turn/interrupt");
}

#[test]
fn automatic_main_choice_and_trusted_overrides() {
    let project = Project::new("");
    let mut doctor = project.command();
    doctor
        .env_remove("ATELIER_BASE_URL")
        .env_remove("ATELIER_CODEX_BIN")
        .env("PATH", project.0.join("project"))
        .args(["doctor", "--offline", "--json"]);
    let check = |cmd: &mut Command, expected: &str, ok: bool| {
        let out = cmd.output().unwrap();
        assert_eq!(out.status.success(), ok, "{out:?}");
        let body: Value = serde_json::from_slice(&out.stdout).unwrap();
        let detail = body["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "backend")
            .unwrap()["detail"]
            .as_str()
            .unwrap();
        assert!(detail.contains(expected), "expected {expected} in {detail}");
    };
    check(&mut doctor, "OpenAI-compatible endpoint", true);
    let claude = project.0.join(".local/bin/claude");
    fs::create_dir_all(claude.parent().unwrap()).unwrap();
    fs::copy(project.0.join("codex"), &claude).unwrap();
    check(&mut doctor, ".local/bin/claude (auto-detected)", true);
    project.install_npm_link();
    check(&mut doctor, ".npm-global/bin/codex (auto-detected)", true);
    check(
        doctor.env("ATELIER_BASE_URL", "http://localhost:1234/v1"),
        "http://localhost:1234/v1",
        true,
    );
    let user = project.0.join(".config/atelier/atelier.toml");
    fs::create_dir_all(user.parent().unwrap()).unwrap();
    fs::write(&user, "[defaults]\nbackend='claude'\n").unwrap();
    check(&mut doctor, "claude (user [defaults] backend)", true);
    fs::write(
        project.0.join("project/atelier.toml"),
        "[defaults]\nbackend='codex'\n",
    )
    .unwrap();
    check(&mut doctor, "claude (user [defaults] backend)", true);
    check(
        doctor.env("ATELIER_TRUST_PROJECT", "1"),
        "codex (project [defaults] backend)",
        true,
    );
    check(
        doctor.env("ATELIER_BACKEND", "local"),
        "local oxinfer",
        true,
    );
    check(
        doctor.env("ATELIER_BACKEND", "unknown"),
        "unknown backend",
        false,
    );
    check(
        doctor
            .env("ATELIER_BACKEND", "claude")
            .env("ATELIER_CLAUDE_BIN", "absent"),
        "absent",
        false,
    );
    check(doctor.arg("--codex"), "codex (--codex)", true);
}

#[test]
fn effort_off_uses_the_project_default_or_the_selected_models_default() {
    for (configured, expected) in [(true, "low"), (false, "medium")] {
        let project = Project::new(
            r#"
echo '{"id":2,"result":{"thread":{"id":"tid"},"model":"chosen"}}'
receive
if test "$CONFIGURED" = true; then
    echo '{"id":3,"result":{"config":{"model_reasoning_effort":"low"}}}'
    next=4
else
    echo '{"id":3,"result":{"config":{}}}'
    receive
    echo '{"id":4,"result":{"data":[{"model":"other","defaultReasoningEffort":"high"},{"model":"chosen","defaultReasoningEffort":"medium"}]}}'
    next=5
fi
receive
echo "{\"id\":$next,\"result\":{\"turn\":{\"id\":\"t\"}}}"
echo '{"method":"turn/completed","params":{"threadId":"tid","turn":{"id":"t","status":"completed"}}}'
"#,
        );
        let out = project
            .command()
            .env("CONFIGURED", configured.to_string())
            .env("ATELIER_EFFORT", "off")
            .args(["--codex", "-p", "test"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let requests = project.requests();
        assert_eq!(requests[3]["method"], "config/read");
        assert_eq!(
            requests[3]["params"]["cwd"],
            project
                .0
                .join("project")
                .canonicalize()
                .unwrap()
                .to_str()
                .unwrap()
        );
        let turn = requests.last().unwrap();
        assert_eq!(turn["method"], "turn/start");
        assert_eq!(turn["params"]["effort"], expected);
    }
}
