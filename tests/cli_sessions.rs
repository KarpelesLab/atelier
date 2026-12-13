//! A saved Atelier conversation branches at the provider's last completed
//! turn. Exercise both adapters with scripted CLIs, including a restart
//! between confirming a rewind and the first new prompt.
#![cfg(unix)]

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::Value;

mod support;

const CODEX: &str = r#"
test "$1" = app-server
read -r init
echo '{"id":1,"result":{}}'
read -r initialized
IFS= read -r open
printf '%s\n' "$open" > "../open-$TURN"
echo "{\"id\":2,\"result\":{\"thread\":{\"id\":\"$SESSION\"}}}"
read -r turn
echo "{\"id\":3,\"result\":{\"turn\":{\"id\":\"$TURN\"}}}"
echo "{\"method\":\"item/completed\",\"params\":{\"threadId\":\"$SESSION\",\"turnId\":\"$TURN\",\"item\":{\"id\":\"text\",\"type\":\"agentMessage\",\"text\":\"ok\"}}}"
echo "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"$SESSION\",\"turn\":{\"id\":\"$TURN\",\"status\":\"completed\"}}}"
"#;

const CLAUDE: &str = r#"
printf '%s\0' "$@" > "../open-$TURN"
IFS= read -r user
uuid=$(printf '%s' "$user" | sed 's/.*"uuid":"\([^"]*\)".*/\1/')
echo "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$SESSION\"}"
echo "{\"type\":\"command_lifecycle\",\"state\":\"started\",\"command_uuid\":\"$uuid\"}"
echo '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"ok"}}}'
echo "{\"type\":\"assistant\",\"uuid\":\"$TURN\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"ok\"}]}}"
echo '{"type":"assistant","uuid":"child","parent_tool_use_id":"other","message":{"content":[]}}'
echo '{"type":"result","result":"ok","num_turns":1}'
echo "{\"type\":\"command_lifecycle\",\"state\":\"completed\",\"command_uuid\":\"$uuid\"}"
read -r next || exit 0
"#;

struct Project {
    home: PathBuf,
    backend: &'static str,
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

impl Project {
    fn new(backend: &'static str, script: &str) -> Self {
        let home = support::home(&format!("{backend}-sessions"));
        fs::create_dir_all(home.join("project")).unwrap();
        let cli = home.join("tool");
        fs::write(&cli, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
        fs::set_permissions(cli, fs::Permissions::from_mode(0o700)).unwrap();
        Self { home, backend }
    }

    /// The fixture returns this run's assigned provider session and turn
    /// ids. The checks below inspect what Atelier actually asked it to open.
    fn run(&self, args: &[&str], session: &str, turn: &str, input: &str) -> String {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_atelier"));
        cmd.current_dir(self.home.join("project"))
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("ATELIER_NO_COORDINATOR", "1")
            .env("ATELIER_CODEX_BIN", self.home.join("tool"))
            .env("ATELIER_CLAUDE_BIN", self.home.join("tool"))
            .env("SESSION", session)
            .env("TURN", turn)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Explicit selection must restore the saved backend, even if a
        // different one would be chosen for a new project.
        if !matches!(args.first(), Some(&"--fork" | &"--resume")) {
            cmd.env("ATELIER_BACKEND", self.backend);
        } else {
            cmd.env("ATELIER_BACKEND", "openai");
        }
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn sessions(&self) -> Vec<Value> {
        serde_json::from_str(&self.run(&["sessions", "--json"], "", "", "")).unwrap()
    }

    fn check_open(&self, turn: &str, source: Option<&str>, through: Option<&str>) {
        let open = fs::read_to_string(self.home.join(format!("open-{turn}"))).unwrap();
        if self.backend == "codex" {
            let request: Value = serde_json::from_str(&open).unwrap();
            let method = match (source, through) {
                (None, _) => "thread/start",
                (Some(_), Some(_)) => "thread/fork",
                (Some(_), None) => "thread/resume",
            };
            assert_eq!(request["method"], method, "{turn}");
            assert_eq!(request["params"]["threadId"].as_str(), source, "{turn}");
            assert_eq!(request["params"]["lastTurnId"].as_str(), through, "{turn}");
        } else {
            let args: Vec<_> = open.split_terminator('\0').collect();
            let value = |key| args.windows(2).find(|p| p[0] == key).map(|p| p[1]);
            assert_eq!(value("--resume"), source, "{turn}");
            assert_eq!(
                args.contains(&"--fork-session"),
                through.is_some(),
                "{turn}"
            );
            assert_eq!(value("--resume-session-at"), through, "{turn}");
        }
    }
}

fn exercise(project: Project) {
    project.run(&[], "original", "first", "one\n/quit\n");
    project.check_open("first", None, None);
    let sessions = project.sessions();
    assert_eq!(sessions.len(), 1);
    let id = sessions[0]["id"].as_str().unwrap();
    project.run(&["--resume", id], "original", "second", "two\n/quit\n");
    project.check_open("second", Some("original"), None);

    project.run(&["--fork", id, "-p", "three"], "branch", "third", "");
    project.check_open("third", Some("original"), Some("second"));
    project.run(&["-c"], "branch", "fourth", "four\n/quit\n");
    project.check_open("fourth", Some("branch"), None);
    assert_eq!(project.sessions().len(), 2);

    let preview = project.run(&["--resume", id], "", "preview", "/rewind 2 chat\n/quit\n");
    assert!(preview.contains("/rewind 2 chat --confirm"), "{preview}");
    assert_eq!(project.sessions().len(), 2);
    project.run(
        &["--resume", id],
        "",
        "confirm",
        "/rewind 2 chat --confirm\n/quit\n",
    );
    for name in ["preview", "confirm"] {
        assert!(!project.home.join(format!("open-{name}")).exists());
    }
    project.run(&["-c"], "rewound", "fifth", "five\n/quit\n");
    project.check_open("fifth", Some("original"), Some("first"));
    project.run(&["-c"], "rewound", "sixth", "six\n/quit\n");
    project.check_open("sixth", Some("rewound"), None);
    let sessions = project.sessions();
    assert_eq!(sessions.len(), 3);
    assert_eq!(sessions.iter().find(|s| s["id"] == id).unwrap()["turns"], 2);
    let mut lengths: Vec<_> = sessions
        .iter()
        .filter(|s| s["parent"] == id)
        .map(|s| s["turns"].as_u64().unwrap())
        .collect();
    lengths.sort_unstable();
    assert_eq!(lengths, [3, 4]);
    project.run(&["--resume", id], "original", "seventh", "seven\n/quit\n");
    project.check_open("seventh", Some("original"), None);
}

#[test]
fn codex_forks_through_the_selected_turn_then_resumes_its_new_thread() {
    exercise(Project::new("codex", CODEX));
}

#[test]
fn claude_forks_at_the_selected_assistant_message_then_resumes_its_new_session() {
    exercise(Project::new("claude", CLAUDE));
}

#[test]
fn provider_native_file_changes_can_be_rewound_after_reopening() {
    for (backend, script) in [("codex", CODEX), ("claude", CLAUDE)] {
        let script = format!("printf native > note\n{script}");
        let project = Project::new(backend, &script);
        let note = project.home.join("project/note");
        fs::write(&note, "before").unwrap();
        project.run(&[], "original", "first", "edit\n/quit\n");
        assert_eq!(fs::read_to_string(&note).unwrap(), "native");
        let preview = project.run(&["-c"], "", "preview", "/rewind 1 files\n/quit\n");
        assert!(preview.contains("\"note\" (observed)"), "{preview}");
        project.run(&["-c"], "", "restore", "/rewind 1 files --confirm\n/quit\n");
        assert_eq!(fs::read_to_string(&note).unwrap(), "before");
        assert!(!project.home.join("open-restore").exists());
    }
}
