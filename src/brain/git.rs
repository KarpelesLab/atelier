//! One private checkout per remote, shared by all of the user's sessions.
//! Hold the same advisory lock across a read, a pull, or an entire edit
//! (including its commit and push). Only the selected note and the generated
//! index are staged. A failed push leaves a normal local commit to retry.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};

/// Only this exact commit may be retried after a network failure.
const PENDING: &str = "refs/atelier/brain-pending";

#[derive(Clone)]
pub(super) struct Repo {
    remote: String,
    pub dir: PathBuf,
}

struct Branch {
    local: String,
    upstream: String,
    empty: bool,
    synced: bool,
    pending: bool,
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir)
        .args([
            "--no-pager",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "submodule.recurse=false",
            "-c",
            "credential.interactive=false",
            "-c",
            "user.name=Atelier",
            "-c",
            "user.email=atelier@localhost",
            "-c",
            "commit.gpgSign=false",
        ])
        .args(args)
        .env("GIT_ALLOW_PROTOCOL", "file:ssh:https")
        .env("GIT_TERMINAL_PROMPT", "0");
    if std::env::var_os("GIT_SSH_COMMAND").is_none() {
        cmd.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }
    // Even when Atelier itself was started from a Git hook, this command
    // must operate on the managed checkout and its index.
    for key in [
        "GIT_DIR",
        "GIT_COMMON_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
    ] {
        cmd.env_remove(key);
    }
    let (code, stdout, _) = crate::hooks::run_process(cmd, vec![], Duration::from_secs(20))
        .map_err(|e| anyhow!("git {}: {e}", args[0]))?;
    // Git's stderr can contain credentials, remote text and private URLs.
    ensure!(
        code == Some(0),
        "git {} failed ({})",
        args[0],
        code.map_or_else(|| "interrupted".to_string(), |n| format!("exit {n}"))
    );
    ensure!(
        stdout.len() < crate::hooks::MAX_CAPTURE_BYTES,
        "brain Git output too large"
    );
    Ok(stdout.trim_end().to_owned())
}

impl Repo {
    pub fn new(remote: &str, data: &Path) -> Result<Self> {
        let remote = remote.trim();
        let scp = remote.split_once(':').is_some_and(|(host, path)| {
            !host.is_empty() && !host.contains('/') && !path.is_empty() && !path.starts_with(':')
        });
        ensure!(
            !remote.starts_with('-')
                && !remote.chars().any(char::is_control)
                && (Path::new(remote).is_absolute()
                    || remote.starts_with("file:///")
                    || remote.starts_with("ssh://")
                    || remote.starts_with("https://")
                    || (!remote.contains("://") && scp)),
            "brain.repo must be an SSH or HTTPS Git address or an absolute local path"
        );
        if let Some(address) = remote.strip_prefix("https://") {
            ensure!(
                !address.split('/').next().unwrap_or("").contains('@')
                    && !address.contains(['?', '#']),
                "use a Git credential helper instead of credentials in brain.repo"
            );
        }
        let key = crate::update::hex(&purecrypto::hash::sha256(remote.as_bytes()));
        Ok(Self {
            remote: remote.into(),
            dir: data.join("brains").join(&key[..24]).join("checkout"),
        })
    }

    pub fn git(&self, args: &[&str]) -> Result<String> {
        git(&self.dir, args)
    }

    /// The lock is outside the checkout so it also covers the first clone.
    pub fn lock(&self) -> Result<File> {
        let base = self.dir.parent().unwrap();
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(base)?;
        let file = File::options()
            .create(true)
            .append(true)
            .open(base.join("lock"))?;
        file.lock()?;
        if self.dir.try_exists()? {
            self.verify()?;
        }
        Ok(file)
    }

    fn verify(&self) -> Result<()> {
        ensure!(
            self.dir.symlink_metadata()?.is_dir()
                && self.dir.join(".git").symlink_metadata()?.is_dir()
                && self.git(&["config", "--local", "--get-all", "remote.origin.url"])?
                    == self.remote
                && self.git(&["remote", "get-url", "--push", "--all", "origin"])?
                    == self.git(&["remote", "get-url", "--all", "origin"])?,
            "unexpected brain checkout or origin"
        );
        Ok(())
    }

    pub fn check(&self) -> Result<()> {
        ensure!(
            self.git(&["status", "--porcelain", "--untracked-files=normal"])?
                .is_empty()
                && !self.dir.join(".git/MERGE_HEAD").exists(),
            "brain checkout has local changes. Resolve them in {} before syncing",
            self.dir.display()
        );
        Ok(())
    }

    fn branch(&self) -> Result<Branch> {
        let branch = self.git(&["symbolic-ref", "HEAD"])?;
        let name = branch
            .strip_prefix("refs/heads/")
            .context("expected a local branch")?;
        let upstream = format!("refs/remotes/origin/{name}");
        let refs = self.git(&[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            &branch,
            PENDING,
            "refs/remotes/origin/",
        ])?;
        let oid = |name: &str| {
            refs.lines()
                .filter_map(|s| s.split_once(' '))
                .find_map(|(r, id)| (r == name).then_some(id))
        };
        let local = oid(&branch);
        let remote = oid(&upstream);
        ensure!(
            remote.is_some() || !refs.lines().any(|r| r.starts_with("refs/remotes/")),
            "brain branch missing on origin, check its default branch"
        );
        Ok(Branch {
            local: branch,
            upstream,
            empty: remote.is_none(),
            synced: local == remote,
            pending: local.is_some() && local == oid(PENDING),
        })
    }

    pub fn check_head(&self) -> Result<()> {
        let branch = self.branch()?;
        ensure!(
            branch.synced || branch.pending,
            "unexpected local brain history in {}. Sync before editing",
            self.dir.display()
        );
        Ok(())
    }

    pub fn mark_pending(&self) -> Result<()> {
        self.git(&["update-ref", PENDING, "HEAD"])?;
        Ok(())
    }

    pub fn sync(&self, writable: bool) -> Result<()> {
        if !self.dir.try_exists()? {
            let base = self.dir.parent().unwrap();
            let name = format!("clone-{}", crate::cli_bridge::new_uuid());
            git(
                base,
                &["clone", "--quiet", "--no-local", "--", &self.remote, &name],
            )
            .inspect_err(|_| {
                let _ = fs::remove_dir_all(base.join(&name));
            })
            .context("check brain.repo and non-interactive Git authentication")?;
            fs::rename(base.join(name), &self.dir)?;
            return self.verify();
        }
        self.check()?;
        self.git(&["fetch", "--quiet", "--prune", "origin"])?;
        let branch = self.branch()?;
        if branch.synced {
            // The server may have accepted a previous push even though the
            // connection dropped before Git received its acknowledgement.
            if branch.pending {
                self.git(&["update-ref", "-d", PENDING])?;
            }
            return Ok(());
        }
        if !branch.pending {
            ensure!(
                !branch.empty,
                "unrecognized local commits in {}",
                self.dir.display()
            );
            self.git(&["merge", "--ff-only", &branch.upstream])?;
            // Git also reports success if the remote is *behind*.
            ensure!(
                self.branch()?.synced,
                "unrecognized local history in {}",
                self.dir.display()
            );
            return Ok(());
        }
        ensure!(
            writable,
            "local brain commits awaiting push outside plan mode"
        );
        if !branch.empty {
            // A no-op when the local branch is strictly ahead.
            self.merge(&branch.upstream)?;
        }
        self.git(&[
            "push",
            "--quiet",
            "--no-follow-tags",
            "origin",
            &format!("{PENDING}:{}", branch.local),
        ])?;
        self.git(&["update-ref", "-d", PENDING])?;
        Ok(())
    }

    /// Two machines can add unrelated notes to the same section. Merge
    /// those, regenerating the one file we own. Never pick a side for a note.
    fn merge(&self, upstream: &str) -> Result<()> {
        let result = self.git(&["merge", "--no-commit", "--no-ff", upstream]);
        if !self.dir.join(".git/MERGE_HEAD").exists() {
            result?;
            return Ok(());
        }
        let finish = || -> Result<()> {
            let conflicts = self.git(&["diff", "--name-only", "--diff-filter=U"])?;
            if !conflicts.is_empty() && conflicts != "brain/index.md" {
                bail!(
                    "conflicting brain notes. Merge {upstream} manually in {}",
                    self.dir.display()
                );
            }
            if conflicts.is_empty() {
                result?;
            }
            self.reindex()?;
            self.git(&["commit", "--quiet", "-m", "Merge brain notes"])?;
            self.mark_pending()
        };
        finish().inspect_err(|_| {
            let _ = self.git(&["merge", "--abort"]);
        })
    }
}
