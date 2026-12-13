//! Azusa's package store is read-only. The only persistent writable mount is
//! a private ext4 disk. Never extract guest files or follow its links here.

use std::fs::{self, File, TryLockError};
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, ensure};

const SETUP: &str = include_str!("environment.sh");

pub(super) struct Lease(File);

impl Drop for Lease {
    fn drop(&mut self) {
        // Concurrent fork/exec may briefly hold a duplicate descriptor.
        // Release the slot synchronously when its VM has stopped.
        let _ = self.0.unlock();
    }
}

/// Hold the returned lock through the VM's lifetime. Each concurrent job uses
/// a different disk, so neither a compiler nor nixvm has to wait on a peer.
/// nixvm recovers the adjacent ext4 journal on opening after interruption.
pub(super) fn prepare(
    root: &Path,
    share: &Path,
    job: &str,
    cmd: &mut Command,
) -> Result<Option<Lease>> {
    if job == "rebase" {
        return Ok(None);
    }
    ensure!(matches!(job, "codex" | "claude" | "test"), "unknown VM job");
    ensure!(
        !root.starts_with("/atelier-cache")
            && !super::home().is_some_and(|p| p.starts_with("/atelier-cache")),
        "project and HOME must stay outside the Azusa cache mount"
    );
    fs::write(share.join("environment.sh"), SETUP)?;
    if super::env("ATELIER_WORKER_CACHE").as_deref() == Some("0") {
        return Ok(None);
    }

    // Project slugs can collide (e.g. /a/b and /a-b). Disambiguate them,
    // and never mix an offline test disk with a credentialed worker's.
    let state = crate::state::dir(root).context("VM workers require a state directory")?;
    let digest = purecrypto::hash::sha256(root.as_os_str().as_encoded_bytes());
    let dir = state.join("azusa").join(crate::update::hex(&digest[..16]));
    reserve(&dir, root, share, job, cmd).with_context(|| {
        format!(
            "preparing {} (set ATELIER_WORKER_CACHE=0 to use temporary storage)",
            dir.display()
        )
    })
}

fn reserve(
    dir: &Path,
    root: &Path,
    share: &Path,
    job: &str,
    cmd: &mut Command,
) -> Result<Option<Lease>> {
    ensure!(!dir.starts_with(root), "worker state inside checkout");
    let mut builder = fs::DirBuilder::new();
    #[cfg(unixlike)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(dir)?;
    let dir = dir.canonicalize()?;
    ensure!(
        !dir.starts_with(root) && !dir.starts_with(share.canonicalize()?),
        "worker state must stay outside the checkout and guest share"
    );
    let dir = dir.to_str().context("invalid worker cache path")?;
    ensure!(!dir.contains(':'), "nixvm disk paths cannot contain ':'");
    // Bound persistent storage even if many applications share this project.
    // Additional jobs use the disposable guest filesystem.
    for slot in 0..4 {
        let prefix = format!("{dir}/{job}-{slot}");
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(format!("{prefix}.lock"))?;
        match lock.try_lock() {
            Ok(()) => {
                cmd.arg("--qcow2")
                    .arg(format!("{prefix}.qcow2:/atelier-cache:8G"));
                return Ok(Some(Lease(lock)));
            }
            Err(TryLockError::WouldBlock) => continue,
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
    }
    Ok(None)
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::{Stage, nixvm};
    use super::*;

    #[test]
    fn parallel_jobs_take_independent_disks_and_reuse_closed_slots() -> Result<()> {
        let stage = Stage::new()?;
        let share = stage.dir.join("share");
        fs::create_dir(&share)?;
        let repo = stage.dir.join("repo");
        let dir = stage.dir.join("disks");
        let disk = |job: &str| -> Result<_> {
            let mut cmd = Command::new("nixvm");
            let lock = reserve(&dir, &repo, &share, job, &mut cmd)?;
            Ok((lock, cmd.get_args().nth(1).map(|a| a.to_owned())))
        };
        let (first, path) = disk("codex")?;
        assert!(first.is_some());
        let (second, other) = disk("codex")?;
        assert!(second.is_some());
        assert_ne!(path, other);
        assert_ne!(path, disk("claude")?.1);
        assert_ne!(path, disk("test")?.1);
        let _third = disk("codex")?;
        let _fourth = disk("codex")?;
        assert_eq!(disk("codex")?.1, None);
        drop(first);
        assert_eq!(disk("codex")?.1, path);
        Ok(())
    }

    #[test]
    fn rebases_never_see_caches_and_disks_stay_outside_the_share() -> Result<()> {
        let stage = Stage::new()?;
        let share = stage.dir.join("share");
        fs::create_dir(&share)?;
        let repo = stage.dir.join("repo");
        let mut cmd = Command::new("nixvm");
        assert!(prepare(&repo, &share, "rebase", &mut cmd)?.is_none());
        assert!(cmd.get_args().next().is_none());
        assert!(!share.join("environment.sh").exists());
        assert!(reserve(&share, &repo, &share, "test", &mut cmd).is_err());
        assert!(reserve(&repo, &repo, &share, "test", &mut cmd).is_err());
        assert!(!repo.exists());
        Ok(())
    }

    #[test]
    #[ignore = "requires nixvm with Azusa, development packages and writable qcow2"]
    fn real_azusa_selects_tools_and_reuses_only_the_expected_disk() -> Result<()> {
        let stage = Stage::new()?;
        let share = stage.dir.join("share");
        fs::create_dir(&share)?;
        fs::write(share.join("environment.sh"), SETUP)?;
        let boot = |job: &str, action: &str| -> Result<()> {
            let mut cmd = Command::new(nixvm()?);
            cmd.current_dir(&share)
                .args([
                    "run",
                    "--azusa",
                    "--no-host-pkg",
                    "--no-network",
                    "--workdir",
                ])
                .arg(&share);
            let _lock = reserve(
                &stage.dir.join("disk"),
                &stage.dir.join("repo"),
                &share,
                job,
                &mut cmd,
            )?;
            let output = cmd
                .args([
                    "--",
                    "sh",
                    "-ec",
                    r#"
                export HOME=/home/test
                job=$1
                repo="$HOME/repo with spaces"
                project="$repo/nested"
                mkdir -p "$project"
                cd "$repo"
                git init -q
                touch nested/Cargo.toml go.mod package.json pyproject.toml
                git add .
                . /work/environment.sh
                [ ! -e "$HOME/.codex/auth.json" ]
                if [ "$job" != test ]; then
                    mkdir -p "$HOME/.$job"
                    worker_memory "$HOME/.$job"
                fi
                sh -ec "$2"
            "#,
                    "test",
                    job,
                    action,
                ])
                .output()?;
            ensure!(output.status.success(), "{output:?}");
            Ok(())
        };
        boot(
            "codex",
            r#"
            cargo --version
            rustc --version
            go version
            node --version
            npm --version
            python --version
            [ "$CARGO_NET_OFFLINE" = true ]
            [ "$GOPROXY" = off ]
            [ "$npm_config_offline" = true ]
            [ "$PIP_NO_INDEX" = 1 ]
            mkdir -p "$CARGO_TARGET_DIR"
            touch "$CARGO_TARGET_DIR/hit" "$HOME/.codex/memories/note" "$HOME/.codex/auth.json"
        "#,
        )?;
        boot(
            "claude",
            r#"
            [ ! -e /atelier-cache/memory/note ]
            touch "$HOME/.claude/projects/-home-test-repo-with-spaces/memory/example"
            [ -f "$HOME/.claude/projects/-home-test-repo-with-spaces-nested/memory/example" ]
        "#,
        )?;
        boot(
            "test",
            r#"
            [ ! -e "$CARGO_TARGET_DIR/hit" ]
            [ ! -e /atelier-cache/memory/note ]
        "#,
        )?;
        boot(
            "codex",
            r#"
            [ -f "$CARGO_TARGET_DIR/hit" ]
            [ -f "$HOME/.codex/memories/note" ]
        "#,
        )
    }
}
