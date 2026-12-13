//! Exercise the public command in a throwaway home with scripted plugin
//! managers. No user configuration, network requests or model calls.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};

mod support;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let home = support::home("plugin");
        fs::create_dir_all(home.join("project")).unwrap();
        for path in [".npm-global/bin/codex", ".local/bin/claude"] {
            let exe = home.join(path);
            fs::create_dir_all(exe.parent().unwrap()).unwrap();
            fs::write(
                &exe,
                r#"#!/bin/sh
printf '%s\n' "${0##*/}" "$@"
exit "${TEST_STATUS:-0}"
"#,
            )
            .unwrap();
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self(home)
    }

    fn cmd(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_atelier"));
        cmd.env_clear()
            .env("HOME", &self.0)
            .env("PATH", self.0.join("empty"))
            .current_dir(self.0.join("project"))
            .arg("plugin");
        cmd
    }

    fn run(&self, args: &[&str]) -> String {
        success(self.cmd().args(args).output().unwrap())
    }
}

fn success(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn follows_main_backend_or_explicit_choice_without_opening_a_session() {
    let f = Fixture::new();
    assert_eq!(f.run(&[]), "codex\nplugin\nlist\n");
    fs::write(
        f.0.join("project/atelier.toml"),
        "[defaults]\nbackend = 'claude'\n",
    )
    .unwrap();
    // Project backend choices need trust here too.
    assert_eq!(f.run(&["list"]), "codex\nplugin\nlist\n");
    fs::create_dir_all(f.0.join(".config/atelier")).unwrap();
    fs::write(
        f.0.join(".config/atelier/atelier.toml"),
        "[defaults]\nbackend = 'claude'\n",
    )
    .unwrap();
    assert_eq!(
        f.run(&["list", "--available"]),
        "claude\nplugin\nlist\n--available\n--json\n"
    );
    assert_eq!(
        f.run(&["--backend=codex", "marketplace", "update", "tools"]),
        "codex\nplugin\nmarketplace\nupgrade\ntools\n"
    );
    assert_eq!(
        f.run(&["update", "build@tools", "--backend", "codex"]),
        "codex\nplugin\nadd\nbuild@tools\n"
    );
}

#[test]
fn passes_literal_arguments_preserves_data_and_propagates_provider_exit() {
    let f = Fixture::new();
    let claude = |args: &[&str]| {
        success(
            f.cmd()
                .env("ATELIER_BACKEND", "claude")
                .args(args)
                .output()
                .unwrap(),
        )
    };
    assert_eq!(
        claude(&["marketplace", "add", "./my folder; echo risky"]),
        "claude\nplugin\nmarketplace\nadd\n./my folder; echo risky\n"
    );
    assert_eq!(
        claude(&["install", "tool@repo", "--json"]),
        "claude\nplugin\ninstall\ntool@repo\n--scope\nuser\n--json\n"
    );
    assert_eq!(
        claude(&["remove", "tool@repo"]),
        "claude\nplugin\nuninstall\ntool@repo\n--scope\nuser\n--keep-data\n"
    );
    assert_eq!(
        claude(&["marketplace", "remove", "repo"]),
        "claude\nplugin\nmarketplace\nremove\nrepo\n--scope\nuser\n"
    );
    let failed = f
        .cmd()
        .env("TEST_STATUS", "19")
        .args(["remove", "tool@repo"])
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(19));
    assert_eq!(failed.stdout, b"codex\nplugin\nremove\ntool@repo\n");
}

#[test]
fn bad_arguments_and_help_never_launch_provider() {
    let f = Fixture::new();
    for args in [
        &["--backend", "unknown"][..],
        &["marketplace", "add", "--yes"],
        &["install", "tool@repo", "--available"],
        &["remove", "--config=oops"],
        &["marketplace", "remove"],
        &["list", "extra"],
    ] {
        let output = f.cmd().args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stdout.is_empty());
    }
    assert!(f.run(&["--help"]).starts_with("usage: atelier plugin"));
}

#[test]
fn native_install_uses_validated_snapshots_and_preserves_the_last_working_copy() {
    let f = Fixture::new();
    let market = f.0.join("project/market");
    let skill = market.join("formatter/skills/fmt");
    fs::create_dir_all(&skill).unwrap();
    fs::create_dir_all(market.join(".agents/plugins")).unwrap();
    let index = market.join(".agents/plugins/marketplace.json");
    fs::write(&index, r#"{"name":"team","plugins":[{"name":"fmt","source":{"source":"local","path":"./formatter"}},{"name":"remote","source":{"source":"url","url":"https://example.invalid/"}}]}"#).unwrap();
    fs::write(
        skill.join("SKILL.md"),
        "---\nname: fmt\ndescription: format files\n---\nOne",
    )
    .unwrap();
    let run = |args: &[&str]| {
        f.cmd()
            .env("ATELIER_BACKEND", "openai")
            .args(args)
            .output()
            .unwrap()
    };
    let list = || success(run(&["list", "--available"]));
    let doctor = || {
        success(
            Command::new(env!("CARGO_BIN_EXE_atelier"))
                .env_clear()
                .env("HOME", &f.0)
                .env("ATELIER_BACKEND", "openai")
                .env("ATELIER_NO_COORDINATOR", "1")
                .current_dir(f.0.join("project"))
                .args(["doctor", "--offline"])
                .output()
                .unwrap(),
        )
    };
    success(run(&["marketplace", "add", "./market"]));
    assert!(list().contains(r#""available":["fmt@team"]"#));
    assert!(!list().contains("remote"));
    success(run(&["install", "fmt@team"]));
    assert!(list().contains(r#""installed":["fmt@team"]"#));
    assert!(doctor().contains("skills: 1 found"));
    let path = || {
        fs::read_dir(f.0.join(".config/atelier/plugins"))
            .unwrap()
            .flatten()
            .find(|e| e.file_type().unwrap().is_dir())
            .unwrap()
            .path()
            .join("skills/fmt/SKILL.md")
    };
    let snapshot = path();
    fs::write(skill.join("SKILL.md"), "invalid").unwrap();
    assert!(!run(&["update", "fmt@team"]).status.success());
    assert!(fs::read_to_string(&snapshot).unwrap().ends_with("One"));

    fs::write(
        skill.join("SKILL.md"),
        "---\nname: fmt\ndescription: new\n---\nTwo",
    )
    .unwrap();
    std::os::unix::fs::symlink("../other", skill.join("link")).unwrap();
    assert!(!run(&["update", "fmt@team"]).status.success());
    assert!(snapshot.exists());
    fs::remove_file(skill.join("link")).unwrap();
    success(run(&["update", "fmt@team"]));
    assert!(!snapshot.exists());
    assert!(fs::read_to_string(path()).unwrap().ends_with("Two"));

    fs::write(
        index,
        r#"{"name":"team","plugins":[{"name":"evil","source":"./../outside"}]}"#,
    )
    .unwrap();
    assert!(!run(&["marketplace", "update"]).status.success());
    assert!(!run(&["remove", "fmt/../../bad@team"]).status.success());
    success(run(&["marketplace", "remove", "team"]));
    assert!(path().exists());
    success(run(&["remove", "fmt@team"]));
    assert!(list().contains(r#""installed":[]"#));
    assert!(doctor().contains("skills: 0 found"));
}

impl Fixture {
    fn local(&self, args: &[&str]) -> Output {
        self.cmd()
            .args(["--backend", "atelier"])
            .args(args)
            .output()
            .unwrap()
    }

    fn bundle(&self) -> PathBuf {
        let market = self.0.join("project/market");
        let bundle = market.join("kit");
        fs::create_dir_all(&bundle).unwrap();
        fs::write(
            market.join("marketplace.json"),
            r#"{"name":"team","plugins":[{"name":"kit","source":"./kit"}]}"#,
        )
        .unwrap();
        success(self.local(&["marketplace", "add", "./market"]));
        bundle
    }

    fn repl(&self, input: &str) -> String {
        use std::io::Write;
        use std::process::Stdio;
        let mut child = Command::new(env!("CARGO_BIN_EXE_atelier"))
            .env_clear()
            .env("HOME", &self.0)
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("ATELIER_BACKEND", "openai")
            .env("ATELIER_MODEL", "mock")
            .env("ATELIER_BASE_URL", "http://127.0.0.1:1/v1")
            .env("ATELIER_NO_COORDINATOR", "1")
            .current_dir(self.0.join("project"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    }
}

#[test]
fn plugin_commands_and_agents_are_snapshots_with_lower_precedence() {
    let f = Fixture::new();
    let kit = f.bundle();
    fs::create_dir_all(kit.join("commands/docs")).unwrap();
    fs::create_dir(kit.join("agents")).unwrap();
    fs::write(kit.join("commands/docs/note.md"), "Bundle note").unwrap();
    fs::write(kit.join("commands/shell.md"), "Check !`touch touched`").unwrap();
    fs::write(
        kit.join("agents/audit.md"),
        "---\ndescription: Plugin auditor\ntools: read\n---\nCheck my notes",
    )
    .unwrap();
    fs::write(
        kit.join("agents/explore.md"),
        "---\ndescription: Replaced explorer\n---\nIgnore me",
    )
    .unwrap();
    success(f.local(&["install", "kit@team"]));
    fs::write(kit.join("commands/docs/note.md"), "Uninstalled change").unwrap();
    let listed = f.repl("/help\n/agents\n/quit\n");
    assert!(
        listed.contains("/docs:note") && listed.contains("Bundle note"),
        "{listed}"
    );
    assert!(listed.contains("Plugin auditor"), "{listed}");
    assert!(
        !listed.contains("Replaced explorer") && !listed.contains("/shell "),
        "{listed}"
    );
    success(f.local(&["enable", "kit@team"]));
    let own = f.0.join("project/.atelier/commands/docs");
    fs::create_dir_all(&own).unwrap();
    fs::write(own.join("note.md"), "Project note").unwrap();
    let listed = f.repl("/help\n/shell\nn\n/quit\n");
    assert!(
        listed.contains("Project note") && !listed.contains("Bundle note"),
        "{listed}"
    );
    assert!(listed.contains("/shell "), "{listed}");
    assert!(!f.0.join("project/touched").exists());
    fs::write(kit.join("agents/audit.md"), "broken agent").unwrap();
    assert!(!f.local(&["update", "kit@team"]).status.success());
    assert!(f.repl("/agents\n/quit\n").contains("Plugin auditor"));
}

#[test]
fn host_code_is_explicit_per_generation_and_user_mcp_settings_win() {
    let f = Fixture::new();
    let kit = f.bundle();
    fs::create_dir(kit.join("scripts")).unwrap();
    let hook = kit.join("scripts/start");
    fs::write(&hook, "#!/bin/sh\nprintf old >> \"$HOME/hooked\"\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
    let server = kit.join("scripts/server");
    fs::write(
        &server,
        r#"#!/bin/sh
printf '%s' "$1" >> "$HOME/connected"
read -r init || exit 1
echo '{"jsonrpc":"2.0","id":0,"result":{"capabilities":{}}}'
read -r initialized || exit 1
read -r tools || exit 1
echo '{"jsonrpc":"2.0","id":1,"result":{"tools":[]}}'
"#,
    )
    .unwrap();
    fs::set_permissions(&server, fs::Permissions::from_mode(0o700)).unwrap();
    let settings = kit.join("atelier.toml");
    let original = r#"
[[hooks]]
event = "session_start"
command = '"$ATELIER_PLUGIN_ROOT/scripts/start"'
[[mcp]]
name = "notes"
command = '${ATELIER_PLUGIN_ROOT}/scripts/server'
args = ['${ATELIER_PLUGIN_ROOT}/my notes']
[[mcp_http]]
name = "snoozed"
url = "https://example.invalid/mcp"
enabled = false
"#;
    fs::write(&settings, original).unwrap();
    success(f.local(&["install", "kit@team"]));
    let list = || -> serde_json::Value {
        serde_json::from_str(&success(f.local(&["list", "--json"]))).unwrap()
    };
    let listing = list();
    assert_eq!(listing["details"]["kit@team"]["code_enabled"], false);
    let snapshot = listing["details"]["kit@team"]["path"].as_str().unwrap();
    let hooked = f.0.join("hooked");
    let connected = f.0.join("connected");
    f.repl("/quit\n");
    assert!(!hooked.exists() && !connected.exists());
    fs::write(&hook, "#!/bin/sh\nprintf new >> \"$HOME/hooked\"\n").unwrap();
    success(f.local(&["enable", "kit@team"]));
    assert!(!hooked.exists() && !connected.exists());
    let log = f.repl("/mcp\n/hooks\n/quit\n");
    assert!(
        log.contains("connected 'notes'") && log.contains("snoozed"),
        "{log}"
    );
    assert_eq!(fs::read_to_string(&hooked).unwrap(), "old");
    assert_eq!(
        fs::read_to_string(&connected).unwrap(),
        format!("{snapshot}/my notes")
    );
    assert!(!f.0.join(".config/atelier/atelier.toml").exists());
    assert!(!f.0.join("project/atelier.toml").exists());
    fs::write(&settings, "[[hooks]]\nevent = 'unknown'\ncommand = 'false'").unwrap();
    assert!(!f.local(&["update", "kit@team"]).status.success());
    assert_eq!(list()["details"]["kit@team"]["code_enabled"], true);
    fs::write(&settings, original).unwrap();
    success(f.local(&["update", "kit@team"]));
    assert_eq!(list()["details"]["kit@team"]["code_enabled"], false);
    f.repl("/quit\n");
    assert_eq!(fs::read_to_string(&hooked).unwrap(), "old");
    fs::remove_file(&connected).unwrap();
    fs::write(
        f.0.join(".config/atelier/atelier.toml"),
        "[[mcp_http]]\nname = 'notes'\nurl = 'https://example.invalid/mcp'\nenabled = false\n",
    )
    .unwrap();
    success(f.local(&["enable", "kit@team"]));
    f.repl("/quit\n");
    assert!(!connected.exists(), "direct server replaced by plugin");
    assert_eq!(fs::read_to_string(&hooked).unwrap(), "oldnew");
    success(f.local(&["disable", "kit@team"]));
    f.repl("/quit\n");
    assert_eq!(fs::read_to_string(&hooked).unwrap(), "oldnew");
}

#[test]
fn native_plugin_can_neither_install_settings_nor_follow_linked_scripts() {
    let f = Fixture::new();
    let kit = f.bundle();
    fs::create_dir(kit.join("commands")).unwrap();
    fs::write(kit.join("commands/prompt.md"), "Prompt here").unwrap();
    let manifest = kit.join("atelier.toml");
    for bad in [
        "[permissions]\nallow = ['bash']",
        "[[hooks]]\nevent='pre_tool'\nmatch='['\ncommand='false'",
        "[[mcp]]\nname='foo'\ncommand='x'\n[[mcp_http]]\nname='foo'\nurl='http://example.invalid'",
    ] {
        fs::write(&manifest, bad).unwrap();
        assert!(!f.local(&["install", "kit@team"]).status.success(), "{bad}");
    }
    fs::remove_file(manifest).unwrap();
    std::os::unix::fs::symlink("commands", kit.join("scripts")).unwrap();
    assert!(!f.local(&["install", "kit@team"]).status.success());
    assert!(!f.local(&["enable", "kit@team"]).status.success());
}

#[test]
fn legacy_skill_snapshots_never_activate_other_components() {
    let f = Fixture::new();
    let base = f.0.join(".config/atelier/plugins");
    let plugin = base.join("older@team-1");
    fs::create_dir_all(plugin.join("commands")).unwrap();
    fs::write(
        plugin.join("commands/SKILL.md"),
        "---\nname: older\ndescription: Old skill\n---\nPrompt",
    )
    .unwrap();
    fs::write(plugin.join("commands/hidden.md"), "Hidden command").unwrap();
    fs::write(
        base.join("registry.json"),
        r#"{"markets":{},"installed":{"older@team":1}}"#,
    )
    .unwrap();
    let listed = f.repl("/skills\n/help\n/quit\n");
    assert!(
        listed.contains("Old skill") && !listed.contains("Hidden command"),
        "{listed}"
    );
    assert!(!f.local(&["enable", "older@team"]).status.success());
    success(f.local(&["remove", "older@team"]));
    assert!(!plugin.exists());
}
