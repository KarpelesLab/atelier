//! Exercise the public command in a throwaway home with scripted plugin
//! managers. No user configuration, network requests or model calls.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::SystemTime;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let n = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home = std::env::temp_dir().join(format!("atelier-plugin-{}-{n}", std::process::id()));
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
