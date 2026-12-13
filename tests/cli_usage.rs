//! A session's budget and usage log, against each real CLI adapter with a
//! scripted child. No account or external service required.
#![cfg(unix)]

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

mod support;

struct Project(PathBuf);

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Project {
    fn command(&self, backend: &str) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_atelier"));
        cmd.current_dir(self.0.join("work"))
            .env_clear()
            .env("HOME", &self.0)
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("ATELIER_NO_COORDINATOR", "1")
            .env("ATELIER_BACKEND", backend)
            .env("ATELIER_CODEX_BIN", self.0.join("cli"))
            .env("ATELIER_CLAUDE_BIN", self.0.join("cli"));
        cmd
    }
}

fn check(backend: &str, script: &str) -> Value {
    let p = Project(support::home("cli-usage"));
    fs::create_dir_all(p.0.join("work")).unwrap();
    fs::create_dir_all(p.0.join(".config/atelier")).unwrap();
    fs::write(p.0.join(".config/atelier/atelier.toml"),format!(
        "[budget]\nsession = 2.0\n[[price]]\nmodel = '{backend}/fixture'\ninput = 0.0\noutput = 100000.0\ncached = 0.0\n"
    )).unwrap();
    let cli = p.0.join("cli");
    fs::write(&cli, format!("#!/bin/sh\nset -eu\n{script}")).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    let mut child = p
        .command(backend)
        .args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    for _ in 0..3 {
        writeln!(input, "{}", json!({"type":"user","text":"private prompt"})).unwrap();
    }
    drop(input);
    let out = child.wait_with_output().unwrap();
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(combined.contains("session budget exhausted"), "{combined}");
    assert_eq!(fs::read_to_string(p.0.join("turns")).unwrap(), "1\n1\n");
    let log = fs::read_dir(p.0.join(".local/state/atelier/usage"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let lines = fs::read_to_string(log).unwrap();
    assert!(!lines.contains("private prompt"));
    assert_eq!(lines.lines().count(), 2, "{lines}");
    let stats = p
        .command(backend)
        .args(["stats", "--project", "--json"])
        .output()
        .unwrap();
    assert!(stats.status.success(), "{stats:?}");
    let stats: Value = serde_json::from_slice(&stats.stdout).unwrap();
    assert_eq!(stats["by_model"][0]["model"], format!("{backend}/fixture"));
    let totals = &stats["total"];
    assert_eq!(totals["requests"], 2);
    assert_eq!(totals["cost"], 2.0);
    assert_eq!(totals["completion_tokens"], 20);
    assert_eq!(totals["prompt_tokens"], 18);
    assert_eq!(totals["cached_tokens"], 8);
    totals.clone()
}

#[test]
fn codex_accounts_for_distinct_reports_once_and_stops_the_next_turn() {
    let total = check(
        "codex",
        r#"
read -r init
echo '{"id":1,"result":{}}'
read -r initialized
read -r open
echo '{"id":2,"result":{"model":"fixture","thread":{"id":"tid"}}}'
for id in 3 4 5; do
    read -r start || exit 0
    echo 1 >> ../turns
    echo "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"$id\"}}}"
    for duplicate in 1 2; do
        echo "{\"method\":\"thread/tokenUsage/updated\",\"params\":{\"threadId\":\"tid\",\"turnId\":\"$id\",\"tokenUsage\":{\"last\":{\"inputTokens\":9,\"cachedInputTokens\":4,\"outputTokens\":10},\"total\":{\"totalTokens\":$((19 * id))}}}}"
    done
    echo "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"tid\",\"turn\":{\"id\":\"$id\",\"status\":\"completed\"}}}"
done
"#,
    );
    assert!(total["reported_cost_usd"].is_null());
}

#[test]
fn claude_accounts_for_result_deltas_separately_from_usd_and_stops_the_next_turn() {
    let total = check(
        "claude",
        r#"
echo '{"type":"system","subtype":"init","session_id":"sid","model":"fixture"}'
for n in 1 2 3; do
    IFS= read -r user || exit 0
    # Some shells' echo turns escaped JSON newlines into real line breaks.
    uuid=$(printf '%s\n' "$user" | sed -e 's/.*"uuid":"\([^"]*\)".*/\1/')
    test "${#uuid}" -eq 36
    echo 1 >> ../turns
    echo "{\"type\":\"command_lifecycle\",\"state\":\"started\",\"command_uuid\":\"$uuid\"}"
    echo '{"type":"assistant","message":{"usage":{"input_tokens":2,"cache_creation_input_tokens":3,"cache_read_input_tokens":4,"output_tokens":1}}}'
    echo "{\"type\":\"result\",\"num_turns\":1,\"usage\":{\"output_tokens\":10},\"modelUsage\":{\"fixture\":{\"inputTokens\":$((2*n)),\"cacheCreationInputTokens\":$((3*n)),\"cacheReadInputTokens\":$((4*n)),\"outputTokens\":$((10*n)),\"costUSD\":$n.5}}}"
    echo "{\"type\":\"command_lifecycle\",\"state\":\"completed\",\"command_uuid\":\"$uuid\"}"
done
"#,
    );
    assert_eq!(total["reported_cost_usd"], 2.5);
}

#[test]
fn claude_message_usage_can_stop_an_active_turn_before_any_result() {
    let p = Project(support::home("claude-live-budget"));
    fs::create_dir_all(p.0.join("work")).unwrap();
    fs::create_dir_all(p.0.join(".config/atelier")).unwrap();
    fs::write(
        p.0.join(".config/atelier/atelier.toml"),
        "[budget]\nsession=1.0\n[[price]]\nmodel='claude/fixture'\ninput=0.0\noutput=100000.0\n",
    )
    .unwrap();
    let cli = p.0.join("cli");
    fs::write(&cli, r#"#!/bin/sh
set -eu
IFS= read -r prompt
echo '{"type":"system","subtype":"init","session_id":"sid","model":"fixture"}'
echo '{"type":"stream_event","event":{"type":"message_start","message":{"id":"a","model":"fixture","usage":{"input_tokens":4}}}}'
echo '{"type":"stream_event","event":{"type":"message_delta","usage":{"output_tokens":6}}}'
echo '{"type":"assistant","message":{"id":"a","model":"fixture","usage":{"output_tokens":6}}}'
echo '{"type":"assistant","message":{"id":"b","model":"fixture","usage":{"output_tokens":4}}}'
exec sleep 5
"#).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    let out = p.command("claude").args(["-p", "task"]).output().unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("session budget exhausted"),
        "{out:?}"
    );
    let out = p
        .command("claude")
        .args(["stats", "--json"])
        .output()
        .unwrap();
    let stats: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(stats["total"]["requests"], 2, "{stats}");
    assert_eq!(stats["total"]["completion_tokens"], 10);
    assert_eq!(stats["total"]["prompt_tokens"], 4);
}
