//! Exercise the public tool interface in an isolated project. A real login
//! is only used with an explicit ATELIER_LIVE_WORKER selection.
#![cfg(unix)]

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

mod support;

struct Project(PathBuf);

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn executable(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

impl Project {
    fn new() -> Self {
        let p = Self(support::home("workers"));
        fs::create_dir(p.dir()).unwrap();
        fs::create_dir_all(p.0.join("bin")).unwrap();
        fs::create_dir_all(p.0.join(".codex")).unwrap();
        fs::write(p.0.join(".codex/auth.json"), "fixture").unwrap();
        fs::write(p.0.join(".codex/history.jsonl"), "private").unwrap();
        executable(
            &p.0.join("bin/nixvm"),
            r#"
test "$1" = run && test "$2" = --azusa
test -z "${NIXVM_NET:-}"
test -z "${ATELIER_API_KEY:-}"
case "$*" in
    *--allow-host*)
        test "$(cat config/auth.json)" = fixture
        test ! -e config/history.jsonl
        test -x codex
        test -x codex-code-mode-host
        test ! -e claude
        ;;
    *--no-network*)
        test ! -e config
        test ! -e codex
        test ! -e codex-code-mode-host
        test ! -e claude
        : > unchanged
        echo offline
        exit 0
        ;;
    *) exit 70 ;;
esac
test -f input.bundle
test ! -e .git
while [ "$1" != -- ]; do shift; done
shift 5
project=$3
case "$project" in */project\ space) ;; *) exit 71 ;; esac
test "$PWD" != "$project"
test "$HOME" = "$1"
test "$4" = "$5"
test "$6" = codex
git init -q -b worker scratch
git -C scratch bundle unbundle "$PWD/input.bundle" >/dev/null
git -C scratch checkout -q "$5"
test ! -e scratch/untracked
echo worker >> scratch/note
git -C scratch -c user.name=Worker -c user.email=worker@example.org commit -qam fix
git -C scratch bundle create "$PWD/result.bundle" HEAD "^$5"
echo worker-report
"#,
        );
        executable(&p.0.join("bin/codex-code-mode-host"), "exit 0");
        executable(
            &p.0.join("bin/codex"),
            r#"
test "$*" = "exec --ephemeral --json --dangerously-bypass-approvals-and-sandbox -"
test "$(cat "$HOME/.codex/auth.json")" = fixture
test ! -e "$HOME/.codex/history.jsonl"
test ! -e untracked
test "$PWD" = "$HOME/project space"
test -z "$(git remote)"
test -z "$GIT_ALLOW_PROTOCOL"
test -z "${ATELIER_API_KEY:-}"
test "$(cat note)" = base
echo worker >> note
echo worker-report
"#,
        );
        p.git(&["init", "-q", "-b", "main"]);
        fs::write(p.dir().join("note"), "base\n").unwrap();
        p.commit("note");
        p.git(&[
            "remote",
            "add",
            "origin",
            "https://example.invalid/private.git",
        ]);
        p
    }

    fn dir(&self) -> PathBuf {
        self.0.join("project space")
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(self.dir())
            .env("HOME", &self.0)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().into()
    }

    fn commit(&self, name: &str) {
        self.git(&["add", name]);
        self.git(&["commit", "-qm", name]);
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_atelier"));
        cmd.current_dir(self.dir())
            .env_clear()
            .env("HOME", &self.0)
            .env("PATH", format!("{}/bin:/usr/bin:/bin", self.0.display()))
            .env("ATELIER_BASE_URL", "http://127.0.0.1:1/v1")
            .env("ATELIER_STATE_DIR", self.0.join("state"))
            .env("ATELIER_NO_COORDINATOR", "1")
            .env("ATELIER_WORKER", "codex")
            .env("ATELIER_TRUST_PROJECT", "1")
            .env("NIXVM_NET", "host")
            .env("ATELIER_API_KEY", "must-not-leak");
        cmd
    }

    fn call(&self, real: bool, name: &str, args: Value, expected: bool) -> String {
        self.call_as("codex", real, name, args, expected)
    }

    fn call_as(&self, agent: &str, real: bool, name: &str, args: Value, expected: bool) -> String {
        let mut cmd = self.command();
        cmd.env("ATELIER_WORKER", agent);
        if real {
            if let Some(bin) = std::env::var_os("ATELIER_NIXVM_BIN") {
                cmd.env("ATELIER_NIXVM_BIN", bin);
            }
            cmd.env(
                "NIXVM_CACHE",
                std::env::var_os("NIXVM_CACHE")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| {
                        PathBuf::from(std::env::var_os("HOME").unwrap()).join(".nixvm")
                    }),
            );
        } else {
            cmd.env("ATELIER_NIXVM_BIN", self.0.join("bin/nixvm"));
        }
        self.invoke(cmd, name, args, expected)
    }

    fn invoke(&self, mut cmd: Command, name: &str, args: Value, expected: bool) -> String {
        let mut child = cmd
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let request = json!({
            "jsonrpc":"2.0", "id":1, "method":"tools/call",
            "params":{"name":name,"arguments":args}
        });
        writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let response: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(response["result"]["isError"], !expected, "{response}");
        response["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned()
    }
}

#[test]
fn git_default_blocks_host_changes_even_when_allowed_and_honors_explicit_modes() {
    let p = Project::new();
    fs::write(
        p.dir().join("atelier.toml"),
        "[permissions]\nallow=['write','bash','task']\n",
    )
    .unwrap();
    for (tool, args) in [
        ("write", json!({"path":"note","content":"bad"})),
        ("bash", json!({"command":"echo bad > note"})),
        ("node", json!({"code":"fs.writeFileSync('note','bad')"})),
    ] {
        assert!(p.call(false, tool, args, false).contains("delegate mode"));
    }
    assert_eq!(fs::read_to_string(p.dir().join("note")).unwrap(), "base\n");
    let decision = |mode: Option<&str>| {
        let mut cmd = p.command();
        if let Some(mode) = mode {
            cmd.env("ATELIER_MODE", mode);
        }
        String::from_utf8(
            cmd.args([
                "permissions",
                "check",
                "--tool",
                "write",
                "--args",
                r#"{"path":"file"}"#,
            ])
            .output()
            .unwrap()
            .stdout,
        )
        .unwrap()
    };
    assert!(decision(None).contains("delegate"));
    assert!(decision(Some("auto-edit")).contains("decision: allow"));
    assert!(decision(Some("plan")).contains("decision: deny"));
    assert!(
        p.call(
            false,
            "vm_git",
            json!({"action":"diff","id":"--all"}),
            false
        )
        .contains("invalid worker id")
    );
}

fn workflow(real: bool) {
    let p = Project::new();
    let base = p.git(&["rev-parse", "HEAD"]);
    let local = p.dir().join("untracked");
    fs::write(&local, "private").unwrap();
    let policy = p.dir().join("atelier.toml");
    fs::write(&policy, "[permissions]\nallow=['vm_task','vm_git']\n").unwrap();
    let report = p.call(real, "vm_task", json!({"prompt":"Fix it"}), true);
    assert!(report.contains("worker-report"), "{report}");
    let git = |action: &str, id: &str, ok: bool| {
        p.call(real, "vm_git", json!({"action":action,"id":id}), ok)
    };
    let id = git("list", "", true)
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned();
    assert!(report.contains(&id));
    assert!(git("diff", &id, true).contains("+worker"));
    assert_eq!(p.git(&["rev-parse", "HEAD"]), base);
    assert_eq!(fs::read_to_string(p.dir().join("note")).unwrap(), "base\n");
    assert_eq!(fs::read_to_string(&local).unwrap(), "private");
    assert!(git("merge", &id, false).contains("local changes"));
    if real {
        let result = p.call(
            true,
            "vm_test",
            json!({"from":id,"command":"test ! -e /work/config && test ! -e /work/codex && cat note"}),
            true,
        );
        assert!(result.contains("base\nworker\n"), "{result}");
        p.commit("untracked");
        let rebased = git("rebase", &id, true);
        assert!(rebased.contains("refs/atelier/workers/"), "{rebased}");
        assert!(git("merge", &id, false).contains("local changes"));
    }
    fs::remove_file(&policy).unwrap();
    if !real {
        fs::remove_file(&local).unwrap();
    }
    let denied = git("merge", &id, false);
    assert!(
        denied.contains("approval") || denied.contains("permission"),
        "{denied}"
    );
    let chosen = if real {
        git("list", "", true)
            .lines()
            .map(|l| l.split_whitespace().next().unwrap())
            .find(|v| *v != id)
            .unwrap()
            .to_string()
    } else {
        id
    };
    fs::create_dir_all(p.0.join(".config/atelier")).unwrap();
    fs::write(
        p.0.join(".config/atelier/atelier.toml"),
        "[permissions]\nallow=['vm_git']\n",
    )
    .unwrap();
    git("merge", &chosen, true);
    assert_eq!(
        fs::read_to_string(p.dir().join("note")).unwrap(),
        "base\nworker\n"
    );
}

#[test]
fn worker_returns_a_reviewable_ref_without_touching_the_checkout() {
    workflow(false);
}

#[test]
fn tests_and_rebases_request_offline_guests() {
    let p = Project::new();
    let id = "0123456789abcdef0123456789abcdef";
    p.git(&["update-ref", &format!("refs/atelier/workers/{id}"), "HEAD"]);
    for (tool, args) in [
        ("vm_test", json!({"command":"make test"})),
        ("vm_git", json!({"action":"rebase","id":id})),
    ] {
        let report = p.call(false, tool, args, true);
        assert!(report.contains("offline"), "{report}");
    }
}

#[test]
#[ignore = "requires nixvm with Azusa and its Git package"]
fn real_azusa_worker_and_offline_rebase() {
    workflow(true);
}

#[test]
fn git_default_distinguishes_worktrees_from_empty_mount_points() {
    let p = Project::new();
    let mode = |path: &Path| {
        let out = p
            .command()
            .current_dir(path)
            .args(["doctor", "--offline", "--json"])
            .output()
            .unwrap();
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["name"] == "permissions")
            .unwrap()["detail"]
            .clone()
    };
    fs::create_dir(p.0.join(".git")).unwrap();
    assert_eq!(mode(&p.0), "auto-edit");
    let linked = p.0.join("linked");
    p.git(&["worktree", "add", "--detach", linked.to_str().unwrap()]);
    let nested = linked.join("nested");
    fs::create_dir(&nested).unwrap();
    assert_eq!(mode(&nested), "delegate");
}

#[test]
fn the_main_agent_is_given_workers_instead_of_writers() {
    let p = Project::new();
    let prompt = |cmd: &mut Command| {
        let out = cmd
            .args(["debug", "prompt", "inspecting"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let body: Value = serde_json::from_slice(&out.stdout).unwrap();
        body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["function"]["name"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    let diagnostic = p.command().args(["doctor", "--offline"]).output().unwrap();
    let diagnostic = String::from_utf8(diagnostic.stdout).unwrap();
    assert!(
        diagnostic.contains("delegate via /pkg/main/app-emulation.nixvm.core/bin/nixvm ")
            && diagnostic.contains("bin/codex"),
        "{diagnostic}"
    );
    // Removing the decoy on PATH must not change the Git default.
    fs::remove_file(p.0.join("bin/nixvm")).unwrap();
    let names = prompt(&mut p.command());
    assert_eq!(
        names,
        prompt(p.command().env("ATELIER_NIXVM_BIN", p.0.join("missing")))
    );
    for name in ["read", "vm_task", "vm_test", "vm_git", "issues"] {
        assert!(names.iter().any(|s| s == name), "{names:?}");
    }
    for name in ["write", "task", "apply_patch", "bash", "node"] {
        assert!(names.iter().all(|s| s != name), "{names:?}");
    }
    fs::write(
        p.dir().join("atelier.toml"),
        "[defaults]\nmode='auto-edit'\n",
    )
    .unwrap();
    let untrusted = prompt(p.command().env_remove("ATELIER_TRUST_PROJECT"));
    assert_eq!(untrusted, names);
    let opted_out = prompt(&mut p.command());
    assert!(opted_out.iter().any(|s| s == "write"));
    assert!(opted_out.iter().all(|s| s != "vm_task"));
}

#[test]
fn invalid_guest_result_never_becomes_a_ref() {
    let p = Project::new();
    fs::write(
        p.dir().join("atelier.toml"),
        "[permissions]\nallow=['vm_task']\n",
    )
    .unwrap();
    executable(&p.0.join("bin/nixvm"), "ln -s /dev/null result.bundle");
    let error = p.call(false, "vm_task", json!({"prompt":"a job"}), false);
    assert!(error.contains("invalid or oversized"), "{error}");
    assert_eq!(p.git(&["for-each-ref", "refs/atelier"]), "");
    executable(&p.0.join("bin/nixvm"), "exit 45");
    assert!(
        p.call(false, "vm_task", json!({"prompt":"another job"}), false)
            .contains("45")
    );
    assert_eq!(p.git(&["for-each-ref", "refs/atelier"]), "");
}

#[test]
#[ignore = "requires nixvm with Azusa and its Git package"]
fn real_azusa_claude_has_unrestricted_tools_and_only_its_own_profile() {
    let p = Project::new();
    fs::write(
        p.dir().join("atelier.toml"),
        "[permissions]\nallow=['vm_task']\n",
    )
    .unwrap();
    fs::create_dir(p.0.join(".claude")).unwrap();
    fs::write(p.0.join(".claude/.credentials.json"), "claude-fixture").unwrap();
    executable(
        &p.0.join("bin/claude"),
        r#"
test "$*" = "-p --no-session-persistence --output-format json --dangerously-skip-permissions"
test "$IS_SANDBOX" = 1
test ! -e /work/codex
test ! -e /work/config/auth.json
test ! -e "$HOME/.codex"
test "$(cat "$CLAUDE_CONFIG_DIR/.credentials.json")" = claude-fixture
echo updated > "$CLAUDE_CONFIG_DIR/.credentials.json"
echo "claude" >> note
git commit -am "Claude worker change"
"#,
    );
    let report = p.call(
        true,
        "vm_task",
        json!({"prompt":"Update note","agent":"claude"}),
        true,
    );
    assert!(report.contains("refs/atelier/workers/"), "{report}");
    assert_eq!(fs::read_to_string(p.dir().join("note")).unwrap(), "base\n");
    assert_eq!(
        fs::read_to_string(p.0.join(".claude/.credentials.json")).unwrap(),
        "claude-fixture"
    );
}

/// This test spends real model credits. An ordinary --include-ignored run
/// must still work offline, without accessing a user's CLI or credentials.
#[test]
#[ignore = "requires explicit ATELIER_LIVE_WORKER=codex or claude and a real login"]
fn live_model_edits_tests_and_rebases_in_azusa() {
    let Ok(agent) = std::env::var("ATELIER_LIVE_WORKER") else {
        eprintln!("skipping live model test without ATELIER_LIVE_WORKER");
        return;
    };
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let (binary, profile, login) = match agent.as_str() {
        "codex" => (".npm-global/bin/codex", "CODEX_HOME", "auth.json"),
        "claude" => (
            ".local/bin/claude",
            "CLAUDE_CONFIG_DIR",
            ".credentials.json",
        ),
        _ => panic!("expected codex or claude"),
    };
    let p = Project::new();
    let config = format!(".{agent}");
    let source = std::env::var_os(profile)
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(&config));
    fs::create_dir_all(p.0.join(&config)).unwrap();
    // Forward just the login into the existing staging code. No plugins,
    // settings, user project, instructions or other account are needed.
    let destination = p.0.join(config).join(login);
    if destination.exists() {
        fs::remove_file(&destination).unwrap();
    }
    std::os::unix::fs::symlink(source.join(login), destination).unwrap();
    let bin = std::env::var_os("ATELIER_WORKER_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(binary))
        .canonicalize()
        .unwrap();
    let launcher = p.0.join("bin").join(&agent);
    if launcher.exists() {
        fs::remove_file(&launcher).unwrap();
    }
    std::os::unix::fs::symlink(bin, launcher).unwrap();
    fs::create_dir_all(p.0.join(".config/atelier")).unwrap();
    fs::write(
        p.0.join(".config/atelier/atelier.toml"),
        "[permissions]\nallow=['vm_task','vm_git']\n",
    )
    .unwrap();

    let base = p.git(&["rev-parse", "HEAD"]);
    let report = p.call_as(&agent, true, "vm_task", json!({
        "prompt":"In this tiny smoke-test project, replace note with the single line worker. Run grep -qx worker note and commit just note with the subject Smoke. Reply briefly."
    }), true);
    let list = || p.call(true, "vm_git", json!({"action":"list"}), true);
    let id = list()
        .split_whitespace()
        .next()
        .unwrap_or_else(|| panic!("no worker ref from {agent}: {report}"))
        .to_owned();
    assert!(report.contains(&id));
    assert_eq!(p.git(&["rev-parse", "HEAD"]), base);
    assert_eq!(fs::read_to_string(p.dir().join("note")).unwrap(), "base\n");
    let reference = format!("refs/atelier/workers/{id}");
    assert_eq!(p.git(&["show", &format!("{reference}:note")]), "worker");
    assert_eq!(p.git(&["diff", "--name-only", "HEAD", &reference]), "note");
    assert!(
        !p.git(&["log", "-1", "--pretty=%s", &reference])
            .contains("Checkpoint uncommitted")
    );
    fs::write(p.dir().join("other"), "new base\n").unwrap();
    p.commit("other");
    let new_base = p.git(&["rev-parse", "HEAD"]);
    p.call(true, "vm_git", json!({"action":"rebase","id":id}), true);
    let results = list();
    let rebased = results
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .find(|n| *n != id)
        .unwrap();
    p.call(true,"vm_test",json!({"from":rebased,"command":"grep -qx worker note && grep -qx 'new base' other && test -z \"$(git remote)\" && test ! -e /work/config"}),true);
    assert_eq!(p.git(&["rev-parse", "HEAD"]), new_base);
    assert!(p.git(&["status", "--porcelain"]).is_empty());
}

#[test]
fn rebase_only_accepts_another_worker_as_its_target() {
    let p = Project::new();
    let id = "0123456789abcdef0123456789abcdef";
    for onto in [id, "HEAD", "main", "--all", "../other"] {
        let reply = p.call(
            false,
            "vm_git",
            json!({"action":"rebase","id":id,"onto":onto}),
            false,
        );
        assert!(reply.contains("worker id"), "{reply}");
    }
    let reply = p.call(
        false,
        "vm_git",
        json!({"action":"merge","id":id,"onto":id}),
        false,
    );
    assert!(
        reply.contains("approval") || reply.contains("onto requires"),
        "{reply}"
    );
}

#[test]
#[ignore = "requires nixvm with Azusa and its Git package"]
fn real_azusa_combines_independent_results_without_changing_the_host() {
    let p = Project::new();
    let main = p.git(&["rev-parse", "HEAD"]);
    let left = "11111111111111111111111111111111";
    let right = "22222222222222222222222222222222";
    let conflict = "33333333333333333333333333333333";
    let worker = |id: &str, file: &str| {
        p.git(&["checkout", "-q", "--detach", &main]);
        fs::write(p.dir().join(file), format!("{id}\n")).unwrap();
        p.commit(file);
        p.git(&["update-ref", &format!("refs/atelier/workers/{id}"), "HEAD"]);
        p.git(&["checkout", "-q", "main"]);
    };
    worker(left, "left");
    worker(right, "right");
    worker(conflict, "left");
    let before = p.git(&["for-each-ref", "refs/atelier/workers"]);
    p.call(
        true,
        "vm_git",
        json!({"action":"rebase","id":conflict,"onto":left}),
        false,
    );
    assert_eq!(p.git(&["for-each-ref", "refs/atelier/workers"]), before);
    let report = p.call(
        true,
        "vm_git",
        json!({"action":"rebase","id":right,"onto":left}),
        true,
    );
    let results = p.call(true, "vm_git", json!({"action":"list"}), true);
    let id = results
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .find(|n| ![left, right, conflict].contains(n))
        .unwrap();
    assert!(report.contains(id));
    assert_eq!(
        p.git(&["rev-parse", &format!("refs/atelier/workers/{id}^")]),
        p.git(&["rev-parse", &format!("refs/atelier/workers/{left}")])
    );
    p.call(
        true,
        "vm_test",
        json!({"from":id, "command":format!("grep -qx {left} left && grep -qx {right} right")}),
        true,
    );
    assert_eq!(p.git(&["rev-parse", "HEAD"]), main);
    assert_eq!(p.git(&["status", "--short", "--branch"]), "## main");
}

#[test]
fn main_agent_sees_installed_workers_and_can_switch_per_task() {
    let p = Project::new();
    fs::write(
        p.dir().join("atelier.toml"),
        "[permissions]\nallow=['vm_task']\n",
    )
    .unwrap();
    let choices = || {
        let out = p
            .command()
            .args(["debug", "prompt", "inspect"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let body: Value = serde_json::from_slice(&out.stdout).unwrap();
        body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["function"]["name"] == "vm_task")
            .unwrap()["function"]["parameters"]["properties"]["agent"]["enum"]
            .clone()
    };
    assert_eq!(choices(), json!(["codex"]));
    for unknown in ["claude", "other", "test", "rebase"] {
        let report = p.call(
            false,
            "vm_task",
            json!({"prompt":"task", "agent":unknown}),
            false,
        );
        assert!(report.contains("worker"), "{report}");
    }
    fs::create_dir_all(p.0.join(".local/bin")).unwrap();
    executable(&p.0.join(".local/bin/claude"), "echo claude-cli");
    fs::create_dir_all(p.0.join(".claude")).unwrap();
    fs::write(p.0.join(".claude/.credentials.json"), "claude-fixture").unwrap();
    assert_eq!(choices(), json!(["codex", "claude"]));
    executable(&p.0.join("bin/override"), "echo override-cli");
    executable(
        &p.0.join("bin/nixvm"),
        r#"
case "$*" in
    *api.anthropic.com*)
        test ! -e config/auth.json && test ! -e codex
        test "$(cat config/.credentials.json)" = claude-fixture
        case "$*" in *api.openai.com*) exit 70 ;; esac
        ./claude
        ;;
    *api.openai.com*)
        test ! -e config/.credentials.json && test ! -e claude
        test "$(cat config/auth.json)" = fixture
        test -x codex
        echo codex-cli
        ;;
    *) exit 71 ;;
esac
: > unchanged
"#,
    );
    let run = |main: &str, args| {
        let mut cmd = p.command();
        cmd.env("ATELIER_BACKEND", main)
            .env_remove("ATELIER_WORKER")
            .env("ATELIER_WORKER_BIN", p.0.join("bin/override"))
            .env("ATELIER_NIXVM_BIN", p.0.join("bin/nixvm"));
        p.invoke(cmd, "vm_task", args, true)
    };
    assert!(run("codex", json!({"prompt":"task","agent":"claude"})).contains("claude-cli"));
    assert!(run("claude", json!({"prompt":"task","agent":"codex"})).contains("codex-cli"));
    assert!(run("claude", json!({"prompt":"task"})).contains("override-cli"));
}

#[test]
fn claude_worker_stops_when_message_usage_reaches_the_budget() {
    metered_claude(false);
}

#[test]
#[ignore = "requires nixvm with Azusa and its Git package"]
fn real_azusa_claude_budget_uses_streaming_usage_and_stops_the_guest() {
    metered_claude(true);
}

fn metered_claude(real: bool) {
    let p = Project::new();
    fs::write(
        p.dir().join("atelier.toml"),
        "[permissions]\nallow=['vm_task']\n",
    )
    .unwrap();
    fs::create_dir_all(p.0.join(".claude")).unwrap();
    fs::write(p.0.join(".claude/.credentials.json"), "fixture").unwrap();
    fs::create_dir_all(p.0.join(".config/atelier")).unwrap();
    fs::write(
        p.0.join(".config/atelier/atelier.toml"),
        "[budget]\nsession=1.0\n[[price]]\nmodel='claude/fixture'\ninput=0.0\noutput=100000.0\n",
    )
    .unwrap();
    let script = r#"
case "$*" in *"--output-format stream-json --verbose --include-partial-messages"*) ;; *) exit 31;; esac
echo '{"type":"stream_event","event":{"type":"message_start","message":{"id":"first","model":"fixture","usage":{"input_tokens":7}}}}'
echo '{"type":"stream_event","event":{"type":"message_delta","usage":{"output_tokens":10}}}'
exec sleep 4
"#;
    executable(&p.0.join("bin/claude"), script);
    if !real {
        executable(
            &p.0.join("bin/nixvm"),
            r#"
case "$*" in *"claude meter") ;; *) exit 31;; esac
exec ./claude --output-format stream-json --verbose --include-partial-messages
"#,
        );
    }
    let result = p.call(
        real,
        "vm_task",
        json!({"agent":"claude","prompt":"start"}),
        false,
    );
    assert!(result.contains("session budget exhausted"), "{result}");
    let out = p.command().args(["stats", "--json"]).output().unwrap();
    let stats: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(stats["total"]["requests"], 1, "{stats}");
    assert_eq!(stats["total"]["completion_tokens"], 10);
    assert_eq!(p.git(&["for-each-ref", "refs/atelier"]), "");
}

#[test]
fn worker_usage_is_logged_once_and_budget_exhaustion_blocks_new_agents() {
    let p = Project::new();
    fs::write(
        p.dir().join("atelier.toml"),
        "[permissions]\nallow=['vm_task']\n",
    )
    .unwrap();
    fs::create_dir_all(p.0.join(".claude")).unwrap();
    fs::write(p.0.join(".claude/.credentials.json"), "fixture").unwrap();
    executable(&p.0.join("bin/claude"), "exit 0");
    executable(
        &p.0.join("bin/nixvm"),
        r#"
case "$*" in
  *api.anthropic.com*)
    echo '{"type":"result","result":"claude done","modelUsage":{"opus":{"inputTokens":3,"cacheReadInputTokens":2,"outputTokens":1,"costUSD":0.25}}}'
    ;;
  *)
    echo '{"type":"item.completed","item":{"type":"command_execution","aggregated_output":"private output"}}'
    echo '{"type":"item.completed","item":{"type":"agent_message","text":"codex done"}}'
    for i in 1 2; do
      echo '{"type":"turn.completed","usage":{"input_tokens":10,"cached_input_tokens":7,"output_tokens":5}}'
    done
    ;;
esac
: > unchanged
"#,
    );
    for agent in ["codex", "claude"] {
        let report = p.call(
            false,
            "vm_task",
            json!({"prompt":"do it", "agent":agent}),
            true,
        );
        assert!(report.contains(&format!("{agent} done")), "{report}");
        assert!(!report.contains("private output"), "{report}");
        assert!(!report.contains("input_tokens"), "{report}");
    }
    let out = p.command().args(["stats", "--json"]).output().unwrap();
    let stats: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(stats["total"]["requests"], 2, "{stats}");
    assert_eq!(stats["by_model"][0]["model"], "claude/opus");
    assert_eq!(stats["by_model"][1]["model"], "codex/unknown");
    assert_eq!(stats["total"]["prompt_tokens"], 15);
    assert_eq!(stats["total"]["cached_tokens"], 9);
    assert_eq!(stats["total"]["completion_tokens"], 6);
    assert_eq!(stats["total"]["reported_cost_usd"], 0.25);
    fs::create_dir_all(p.0.join(".config/atelier")).unwrap();
    fs::write(
        p.0.join(".config/atelier/atelier.toml"),
        "[budget]\nsession=0.0\n",
    )
    .unwrap();
    let blocked = p.call(false, "vm_task", json!({"prompt":"blocked"}), false);
    assert!(blocked.contains("session budget exhausted"), "{blocked}");
}
