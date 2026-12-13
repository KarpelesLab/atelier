//! The only channel for code across the VM boundary is a Git bundle. Never
//! open a guest-written repository, config, hooks or checkout on the host.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};

const PREFIX: &str = "refs/atelier/workers/";

pub(super) fn git(root: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .current_dir(root)
        .args([
            "--no-pager",
            "--no-optional-locks",
            "--no-replace-objects",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "transfer.fsckObjects=true",
            "-c",
            "maintenance.auto=false",
        ])
        .args(args)
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .context("starting git")?;
    if !output.status.success() {
        bail!(
            "git {} failed ({}): {}",
            args[0],
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned())
}

pub(super) fn repo(root: &Path) -> Result<PathBuf> {
    let top = git(root, &["rev-parse", "--show-toplevel"])?;
    let top = PathBuf::from(top).canonicalize()?;
    ensure!(root.starts_with(&top), "project is outside Git worktree");
    Ok(top)
}

pub(super) fn reference(id: &str) -> Result<String> {
    ensure!(
        id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit()),
        "invalid worker id"
    );
    Ok(format!("{PREFIX}{id}"))
}

fn head(root: &Path) -> Result<String> {
    let rev = git(root, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let branch = git(root, &["rev-parse", "--symbolic-full-name", "HEAD"])?;
    Ok(format!("{rev} {branch}"))
}

pub(super) fn inspect(
    root: &Path,
    action: &str,
    id: &str,
    expected_tip: Option<&str>,
    expected_head: Option<&str>,
) -> Result<String> {
    match action {
        "list" => git(
            root,
            &[
                "for-each-ref",
                "--format=%(refname:strip=3) %(objectname:short) %(subject)",
                PREFIX,
            ],
        ),
        "tip" => git(root, &["rev-parse", "--verify", &reference(id)?]),
        "head" => head(root),
        "status" => git(root, &["status", "--short", "--branch"]),
        "diff" => git(
            root,
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                &format!("HEAD...{}", reference(id)?),
                "--",
            ],
        ),
        "log" => git(
            root,
            &[
                "log",
                "--oneline",
                &format!("HEAD..{}", reference(id)?),
                "--",
            ],
        ),
        "merge" => {
            let tip = git(root, &["rev-parse", "--verify", &reference(id)?])?;
            ensure!(
                git(root, &["status", "--porcelain"])?.is_empty(),
                "checkout has local changes, refusing merge"
            );
            git(root, &["merge-base", "--is-ancestor", "HEAD", &tip])
                .context("the worker needs a rebase first")?;
            ensure!(
                expected_tip.is_none_or(|expected| tip == expected),
                "worker tip changed, review again before merging"
            );
            if let Some(expected) = expected_head {
                ensure!(
                    head(root)? == expected,
                    "checkout changed, review again before merging"
                );
            }
            git(
                root,
                &[
                    "merge",
                    "--ff-only",
                    "--no-autostash",
                    "--no-overwrite-ignore",
                    &tip,
                ],
            )
        }
        _ => bail!("unknown vm_git action"),
    }
}

/// Pin the input commit even if the user switches branches during the run.
pub(super) struct Input {
    /// HEAD, or the other worker when combining two results.
    pub(super) base: String,
    pub(super) start: String,
}

impl Input {
    pub(super) fn create(
        root: &Path,
        share: &Path,
        from: Option<&str>,
        onto: Option<&str>,
    ) -> Result<Self> {
        let target = onto
            .map(reference)
            .transpose()?
            .unwrap_or_else(|| "HEAD".into());
        let base = git(
            root,
            &["rev-parse", "--verify", &format!("{target}^{{commit}}")],
        )
        .with_context(|| format!("VM workers need a commit at {target}"))?;
        let path = share.join("input.bundle");
        let mut args = vec![
            "bundle",
            "create",
            path.to_str().context("invalid bundle path")?,
            &target,
        ];
        let name = from.map(reference).transpose()?;
        let start = if let Some(name) = &name {
            args.push(name);
            git(root, &["rev-parse", "--verify", name])?
        } else {
            base.clone()
        };
        git(root, &args)?;
        Ok(Self { base, start })
    }
}

/// Accept only a regular file after nixvm has exited, only the named HEAD,
/// and only a descendant of the expected commit. No checkout or FETCH_HEAD.
pub(super) fn import(root: &Path, share: &Path, base: &str, id: &str) -> Result<String> {
    let file = share.join("result.bundle");
    let meta = file
        .symlink_metadata()
        .context("worker produced no result bundle")?;
    ensure!(
        meta.is_file() && meta.len() <= 1024 * 1024 * 1024,
        "invalid or oversized result bundle"
    );
    let file = file.to_str().context("invalid bundle path")?;
    let refs = git(root, &["bundle", "unbundle", file])?;
    let tip = refs
        .strip_suffix(" HEAD")
        .context("expected a single HEAD in worker bundle")?;
    ensure!(
        tip.len() == base.len() && tip.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid worker commit"
    );
    git(root, &["merge-base", "--is-ancestor", base, tip])
        .context("worker history does not extend its base")?;
    ensure!(tip != base, "worker returned a bundle without changes");
    let name = reference(id)?;
    git(root, &["update-ref", &name, tip, ""])?;
    Ok(format!(
        "Worker {id} returned {tip} at {name} (base {base}). Review with vm_git diff or log. Pass this id as from for follow-up work."
    ))
}
