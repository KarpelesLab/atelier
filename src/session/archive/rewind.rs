//! File restores are opt-in and limited to the same text changes a tool
//! reported. Never apply a chain across an intervening edit by someone else.
use super::{Archive, Checkpoint, digest};
use crate::tools::change::{FileChange, Side, TEXT_CAP};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Serialize, Deserialize, Debug)]
pub(crate) struct Edit {
    pub path: PathBuf,
    before: Option<String>,
    after: Option<String>,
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
                })
            })
            .collect()
    }

    pub fn plan(&self, root: &Path, points: &[Checkpoint]) -> Result<Vec<Edit>> {
        let mut plan: BTreeMap<PathBuf, Edit> = BTreeMap::new();
        for edit in points.iter().flat_map(|p| &p.edits) {
            if let Some(previous) = plan.get_mut(&edit.path) {
                ensure!(
                    previous.after == edit.before,
                    "intervening edit to {}",
                    edit.path.display()
                );
                previous.after.clone_from(&edit.after);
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
            });
        }
        Ok(undo)
    }

    fn apply(&self, root: &Path, edit: &Edit) -> Result<()> {
        let path = edit.check(root)?;
        if let Some(hash) = &edit.before {
            let text = self.get(hash)?;
            let tmp = path.with_file_name(format!(".atelier-{}.tmp", super::id()));
            let mut file = fs::File::create_new(&tmp)?;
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
                Some(digest(&fs::read(&path)?))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                ensure!(
                    path.parent().is_some_and(Path::is_dir),
                    "missing parent directory for {}",
                    path.display()
                );
                None
            }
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
