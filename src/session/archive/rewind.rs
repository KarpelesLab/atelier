//! File restores are opt-in. Never apply a chain across an intervening
//! edit by someone else.
use super::{Archive, Checkpoint, digest};
use crate::tools::change::{FileChange, Side, TEXT_CAP};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Serialize, Deserialize, Debug)]
pub(crate) struct Edit {
    pub path: PathBuf,
    before: Option<String>,
    after: Option<String>,
    #[serde(default)]
    pub observed: bool,
}

impl Archive {
    pub fn edits(&self, root: &Path, changes: Vec<FileChange>) -> Result<Vec<Edit>> {
        let side = |s| match s {
            Side::Absent => Ok(None),
            Side::Text(text) => self.put(text.as_bytes()).map(Some),
            _ => bail!("only text files up to 1 MiB can be rewound"),
        };
        changes
            .into_iter()
            .map(|change| {
                let path = change.path.strip_prefix(root)?.to_owned();
                Ok(Edit {
                    path,
                    before: side(change.before)?,
                    after: side(change.after)?,
                    observed: false,
                })
            })
            .collect()
    }

    pub fn plan(&self, root: &Path, points: &[Checkpoint], tools_only: bool) -> Result<Vec<Edit>> {
        // Exclude the entire chain for a mixed path. Replaying only some
        // transitions could remove an edit made by a different writer.
        let excluded: BTreeSet<_> = points
            .iter()
            .flat_map(|p| &p.edits)
            .filter(|e| tools_only && e.observed)
            .map(|e| &e.path)
            .collect();
        let mut plan: BTreeMap<PathBuf, Edit> = BTreeMap::new();
        for edit in points.iter().flat_map(|p| &p.edits) {
            if excluded.contains(&edit.path) {
                continue;
            }
            if let Some(previous) = plan.get_mut(&edit.path) {
                ensure!(
                    previous.after == edit.before,
                    "intervening edit to {}",
                    edit.path.display()
                );
                previous.after.clone_from(&edit.after);
                previous.observed |= edit.observed;
            } else {
                plan.insert(edit.path.clone(), edit.clone());
            }
        }
        let edits: Vec<_> = plan
            .into_values()
            .filter(|edit| edit.before != edit.after)
            .collect();
        for edit in &edits {
            edit.check(root)?;
            if let Some(hash) = &edit.before {
                self.get(hash)?;
            }
            // Rollback also needs the text we're about to replace.
            if let Some(hash) = &edit.after {
                self.get(hash)?;
            }
        }
        Ok(edits)
    }

    /// On a later I/O error put already restored files back if still ours.
    pub fn restore(&self, root: &Path, edits: &[Edit]) -> Result<Vec<Edit>> {
        let mut undo: Vec<Edit> = Vec::new();
        for edit in edits {
            if let Err(e) = self.apply(root, edit) {
                for done in undo.iter().rev() {
                    self.apply(root, done)
                        .with_context(|| format!("rewind failed ({e:#}) and rollback failed"))?;
                }
                return Err(e);
            }
            undo.push(Edit {
                path: edit.path.clone(),
                before: edit.after.clone(),
                after: edit.before.clone(),
                observed: edit.observed,
            });
        }
        Ok(undo)
    }

    fn apply(&self, root: &Path, edit: &Edit) -> Result<()> {
        let path = edit.check(root)?;
        if let Some(hash) = &edit.before {
            let text = self.get(hash)?;
            if edit.after.is_none() {
                // A checkout or rename may also have removed an emptied
                // directory. Validate its ancestors before and after creation.
                let mut dirs = fs::DirBuilder::new();
                dirs.recursive(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    dirs.mode(0o700);
                }
                dirs.create(path.parent().context("missing file parent")?)?;
                edit.check(root)?;
            }
            let tmp = path.with_file_name(format!(".atelier-{}.tmp", super::id()));
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&tmp)?;
            let result = (|| -> Result<()> {
                use std::io::Write;
                file.write_all(&text)?;
                if edit.after.is_some() {
                    file.set_permissions(fs::metadata(&path)?.permissions())?;
                    edit.check(root)?;
                    fs::rename(&tmp, &path)?;
                } else {
                    // No overwrite if somebody just re-created the file.
                    fs::hard_link(&tmp, &path)?;
                }
                Ok(())
            })();
            let _ = fs::remove_file(tmp);
            result?;
        } else {
            fs::remove_file(path)?;
        }
        Ok(())
    }
}

impl Edit {
    fn check(&self, root: &Path) -> Result<PathBuf> {
        let mut path = root.to_owned();
        ensure!(self.path != Path::new(""), "empty checkpoint path");
        for part in self.path.components() {
            let Component::Normal(name) = part else {
                bail!("unsafe checkpoint path")
            };
            ensure!(name != ".git", "cannot rewind Git metadata");
            path.push(name);
            match fs::symlink_metadata(&path) {
                Ok(m) => ensure!(!m.file_type().is_symlink(), "symlink at {}", path.display()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        let hash = match fs::symlink_metadata(&path) {
            Ok(m) => {
                ensure!(
                    m.is_file() && m.len() <= TEXT_CAP,
                    "cannot rewind {}",
                    path.display()
                );
                #[cfg(unix)]
                if self.observed {
                    use std::os::unix::fs::MetadataExt;
                    ensure!(m.nlink() == 1, "hard link at {}", path.display());
                }
                Some(digest(&fs::read(&path)?))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        ensure!(
            self.after == hash,
            "{} changed outside this conversation",
            path.display()
        );
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chained_edits_and_deletions_restore_and_roll_back() {
        let root = crate::testdir::root().join(super::super::id());
        let archive = Archive(root.join("store"));
        fs::create_dir(&root).unwrap();
        let path = root.join("notes");
        let change = |before, after| FileChange {
            path: path.clone(),
            before,
            after,
        };
        let checkpoint = |changes| Checkpoint {
            prompt: "change".into(),
            before: Default::default(),
            edits: archive.edits(&root, changes).unwrap(),
            incomplete: false,
            partial: false,
        };
        let points = [
            checkpoint(vec![change(Side::text("old"), Side::text("next"))]),
            checkpoint(vec![change(Side::text("next"), Side::Absent)]),
        ];
        let plan = archive.plan(&root, &points, false).unwrap();
        assert_eq!(plan.len(), 1);
        let undo = archive.restore(&root, &plan).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "old");
        archive.restore(&root, &undo).unwrap();
        assert!(!path.exists());

        let mut interrupted = points;
        interrupted[1].edits[0].before = Some(archive.put(b"user").unwrap());
        assert!(archive.plan(&root, &interrupted, false).is_err());
        assert!(!path.exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn restore_refuses_unsafe_paths_and_rechecks_after_preview() {
        let root = crate::testdir::root().join(super::super::id());
        let archive = Archive(root.join("store"));
        fs::create_dir(&root).unwrap();
        let hash = archive.put(b"initial").unwrap();
        let edit = |name: &str| Edit {
            path: name.into(),
            before: Some(hash.clone()),
            after: None,
            observed: false,
        };
        for path in ["../sibling", ".git/config", "/tmp/file", ""] {
            assert!(archive.restore(&root, &[edit(path)]).is_err());
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&root, root.join("alias")).unwrap();
            assert!(archive.restore(&root, &[edit("alias/file")]).is_err());
        }
        let plan = vec![edit("first"), edit("second")];
        fs::write(root.join("second"), "late change").unwrap();
        assert!(archive.restore(&root, &plan).is_err());
        assert!(!root.join("first").exists());
        assert_eq!(
            fs::read_to_string(root.join("second")).unwrap(),
            "late change"
        );
        fs::remove_dir_all(&root).unwrap();
    }
}
