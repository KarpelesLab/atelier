//! Brainmaxxing's plain Markdown vault. Build the index from tracked paths,
//! never by putting the remote's free-form index text in a system message.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};

use super::git::Repo;
use crate::memory::{MAX_BYTES, secret_kind, validate_name};
use crate::tools::FileState;

fn validate(name: &str) -> Result<()> {
    ensure!(name.len() <= 240, "brain path is too long");
    for slug in name.split('/') {
        validate_name(slug)?;
    }
    ensure!(secret_kind(name).is_none(), "possible secret in brain path");
    Ok(())
}

impl Repo {
    /// Check every component, including brain/ itself and dangling links.
    fn path(&self, name: &str) -> Result<PathBuf> {
        validate(name)?;
        let mut dir = self.dir.clone();
        let relative = format!("brain/{name}.md");
        let path = dir.join(&relative);
        for part in relative.split('/') {
            dir.push(part);
            match dir.symlink_metadata() {
                Ok(m) if (dir == path && m.is_file()) || (dir != path && m.is_dir()) => {}
                Ok(_) => bail!("unexpected file or symlink in {relative}"),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(path)
    }

    pub fn index(&self) -> Result<String> {
        // File modes exclude symlinks and submodules. Don't include
        // untracked files, Obsidian settings or the generated index itself.
        let files = self.git(&["ls-files", "--stage", "--", "brain/"])?;
        let mut groups = BTreeMap::<_, Vec<_>>::new();
        for line in files.lines() {
            let Some((meta, path)) = line.split_once('\t') else {
                continue;
            };
            if !meta.starts_with("100") || !meta.ends_with(" 0") {
                continue;
            }
            let Some(name) = path
                .strip_prefix("brain/")
                .and_then(|p| p.strip_suffix(".md"))
            else {
                continue;
            };
            if name != "index" && validate(name).is_ok() {
                let section = name.split('/').next().unwrap();
                groups.entry(section).or_default().push(name);
            }
        }
        let mut text = String::from("# Brain\n");
        let mut other = Vec::new();
        for (section, names) in groups {
            if names.len() == 1 && names[0] == section {
                other.push(section);
                continue;
            }
            let mut title = section.to_owned();
            title[..1].make_ascii_uppercase();
            text.push_str(&format!("\n## {title}\n"));
            for name in names {
                text.push_str(&format!("- [[{name}]]\n"));
            }
        }
        if !other.is_empty() {
            text.push_str("\n## Other\n");
            for name in other {
                text.push_str(&format!("- [[{name}]]\n"));
            }
        }
        Ok(text)
    }

    pub fn reindex(&self) -> Result<()> {
        fs::write(self.path("index")?, self.index()?)?;
        self.git(&["add", "--", "brain/index.md"])?;
        Ok(())
    }

    pub fn read(&self, name: &str, state: &mut FileState) -> Result<String> {
        if name == "index" {
            return self.index();
        }
        let path = self.path(name)?;
        self.git(&[
            "ls-files",
            "--error-unmatch",
            "--",
            &format!("brain/{name}.md"),
        ])
        .context("unknown brain note, use list")?;
        ensure!(
            path.metadata()?.len() <= MAX_BYTES as u64,
            "brain note exceeds {MAX_BYTES} bytes"
        );
        let text = fs::read_to_string(&path)?;
        ensure!(
            secret_kind(&text).is_none(),
            "refusing to read a possible secret"
        );
        state.record(&path, &text);
        Ok(text)
    }

    /// Caller holds the checkout lock. Commit locally first, so a network
    /// failure never leaves the next session guessing which files to add.
    pub fn edit(&self, name: &str, content: Option<&str>, state: &mut FileState) -> Result<String> {
        ensure!(
            name != "index",
            "brain/index.md is maintained automatically"
        );
        let path = self.path(name)?;
        self.path("index")?;
        self.check()?;
        self.check_head()?;
        let exists = path.try_exists()?;
        if exists {
            ensure!(
                path.metadata()?.len() <= MAX_BYTES as u64
                    && !state.is_stale(&path, &fs::read_to_string(&path)?),
                "read the current note before replacing or deleting it"
            );
        }
        let action = if let Some(text) = content {
            ensure!(
                !text.trim().is_empty() && text.len() <= MAX_BYTES,
                "provide a nonempty Markdown note up to {MAX_BYTES} bytes"
            );
            ensure!(
                secret_kind(text).is_none(),
                "refusing to save a possible secret"
            );
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(&path, text)?;
            state.record(&path, text);
            "Save"
        } else {
            ensure!(exists, "no such brain note");
            fs::remove_file(&path)?;
            "Delete"
        };
        let note = format!("brain/{name}.md");
        self.git(&["add", "--", &note])?;
        self.reindex()?;
        if self.git(&["diff", "--cached", "--name-only"])?.is_empty() {
            return Ok(format!("{note} unchanged"));
        }
        self.git(&[
            "commit",
            "--quiet",
            "-m",
            &format!("{action} {note}"),
            "--",
            &note,
            "brain/index.md",
        ])?;
        self.mark_pending()?;
        Ok(match self.sync(true) {
            Ok(()) => format!("{action} {note} committed and pushed"),
            Err(e) => format!(
                "{action} {note} committed locally. Sync pending ({e:#}). Retry with /brain sync."
            ),
        })
    }
}
