//! A shell command, provider CLI or worker merge can edit files without
//! going through the file tools. Compare two bounded views of the project
//! around the operation. Only its differences enter the archive.
use crate::permissions::{Decision, Policy};
use crate::tools::change::{FileChange, Side, TEXT_CAP};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_ENTRIES: usize = 16_384;

/// In memory until the end of a saved prompt. Direct tool reports and
/// observed changes stay in execution order for each path.
#[derive(Default)]
pub(crate) struct Trace {
    pub changes: Vec<FileChange>,
    pub observed: BTreeSet<PathBuf>,
    pub partial: bool,
    pub observe_tools: bool,
    recorded: usize,
}

/// A single operation. An editable native CLI is observed over the whole
/// prompt because its own tools can start and finish without notifying us.
pub(crate) struct Observation {
    policy: Policy,
    start: usize,
    before: Snapshot,
}

impl Observation {
    pub fn begin(root: &Path, policy: Policy, start: usize) -> Option<Self> {
        if std::env::var_os("ATELIER_FILE_CHECKPOINTS").is_some_and(|v| v == "tools")
            || root.parent().is_none()
            || std::env::var_os("HOME").is_some_and(|home| Path::new(&home).starts_with(root))
        {
            return None;
        }
        let before = Snapshot::capture(root, &policy);
        Some(Self {
            policy,
            start,
            before,
        })
    }

    pub fn finish(self, root: &Path, trace: &mut Trace) {
        let after = Snapshot::capture(root, &self.policy);
        let before = self.before;
        trace.partial |= before.partial || after.partial;
        // A CLI can call our relay, then run its own formatter on the
        // same file. Keep exact reports where they explain the entire
        // change. Otherwise record the observed transition once.
        let mut direct = BTreeMap::<PathBuf, Vec<FileChange>>::new();
        for change in trace.changes.drain(self.start..) {
            direct.entry(change.path.clone()).or_default().push(change);
        }
        // A relay can create a temporary file that the native CLI removes
        // before the prompt ends. Neither snapshot then lists the path.
        let reported = direct.keys().cloned().collect::<Vec<_>>();
        let paths = before
            .files
            .keys()
            .chain(after.files.keys())
            .chain(&reported)
            .collect::<BTreeSet<_>>();
        for path in paths {
            if !direct.contains_key(path) && before.files.get(path) == after.files.get(path) {
                continue;
            }
            let (Some(old), Some(new)) = (before.side(path), after.side(path)) else {
                continue;
            };
            if let Some(chain) = direct.get(path)
                && chain[0].before == old
                && chain.last().unwrap().after == new
                && chain.windows(2).all(|pair| pair[0].after == pair[1].before)
            {
                continue;
            }
            if old == new {
                direct.remove(path);
                continue;
            }
            let bytes = |side: &Side| match side {
                Side::Text(text) => text.len(),
                _ => 0,
            };
            let cost = bytes(&old) + bytes(&new);
            if trace.recorded + cost > MAX_BYTES * 2 || trace.observed.len() >= MAX_ENTRIES {
                trace.partial = true;
                continue;
            }
            direct.remove(path);
            trace.recorded += cost;
            trace.observed.insert(path.clone());
            trace.changes.push(FileChange {
                path: path.clone(),
                before: old,
                after: new,
            });
        }
        trace.changes.extend(direct.into_values().flatten());
    }
}

#[derive(Default)]
struct Snapshot {
    files: BTreeMap<PathBuf, String>,
    // Include the names of unreadable, ignored and filtered children.
    // Becoming visible must never be mistaken for being newly created.
    children: HashMap<PathBuf, HashSet<OsString>>,
    partial: bool,
}

impl Snapshot {
    fn capture(root: &Path, policy: &Policy) -> Self {
        let mut view = Self::default();
        let state = crate::state::dir(root).and_then(|d| d.parent()?.parent().map(Path::to_owned));
        let walker = ignore::WalkBuilder::new(root)
            .require_git(false)
            .follow_links(false)
            .filter_entry(move |entry| {
                entry.depth() == 0
                    || (Some(entry.path()) != state.as_deref()
                        && entry
                            .file_name()
                            .to_str()
                            .is_some_and(|name| !excluded(name))
                        && !(entry.file_type().is_some_and(|t| t.is_dir())
                            && entry.path().join(".git").symlink_metadata().is_ok()))
            })
            .build();
        let mut entries = 0;
        let mut bytes = 0;
        for (n, entry) in walker.enumerate() {
            let Ok(entry) = entry else {
                view.partial = true;
                continue;
            };
            if n >= MAX_ENTRIES || entry.error().is_some() {
                view.partial = true;
                break;
            }
            let path = entry.path();
            if entry.file_type().is_some_and(|t| t.is_dir()) {
                let Ok(dir) = fs::read_dir(path) else {
                    view.partial = true;
                    continue;
                };
                let mut names = HashSet::new();
                for child in dir {
                    entries += 1;
                    let Ok(child) = child else {
                        view.partial = true;
                        return view;
                    };
                    if entries > MAX_ENTRIES {
                        view.partial = true;
                        return view;
                    }
                    names.insert(child.file_name());
                }
                view.children.insert(path.to_owned(), names);
                continue;
            }
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let args = serde_json::json!({"path": path});
            if matches!(
                policy.decide("read", &args, root).decision,
                Decision::Deny | Decision::Ask
            ) {
                continue;
            }
            let Ok(metadata) = fs::symlink_metadata(path) else {
                view.partial = true;
                continue;
            };
            if !metadata.is_file() || metadata.len() > TEXT_CAP {
                continue;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if metadata.nlink() != 1 {
                    continue;
                }
            }
            bytes += metadata.len() as usize;
            if bytes > MAX_BYTES {
                view.partial = true;
                break;
            }
            if path.canonicalize().as_deref().ok() != Some(path) {
                continue;
            }
            let Ok(file) = fs::File::open(path) else {
                view.partial = true;
                continue;
            };
            let mut text = String::new();
            if file.take(TEXT_CAP + 1).read_to_string(&mut text).is_ok()
                && text.len() as u64 <= TEXT_CAP
                && !text.contains('\0')
            {
                view.files.insert(path.to_owned(), text);
            }
        }
        view
    }

    /// Absent only with positive evidence from the closest directory we
    /// inspected. A missing entry in a partial scan proves nothing.
    fn side(&self, path: &Path) -> Option<Side> {
        if let Some(text) = self.files.get(path) {
            return Some(Side::Text(text.clone()));
        }
        for child in path.ancestors() {
            if let Some(names) = self.children.get(child.parent()?) {
                return (!names.contains(child.file_name()?)).then_some(Side::Absent);
            }
        }
        None
    }
}

fn excluded(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with('.')
        || matches!(
            name.as_str(),
            "node_modules"
                | "target"
                | "id_rsa"
                | "id_ed25519"
                | "id_ecdsa"
                | "credentials"
                | "auth.json"
                | "secrets"
                | "atelier.toml"
        )
        || ["credentials.", "secrets."]
            .iter()
            .any(|prefix| name.starts_with(prefix))
        || [".key", ".pem", ".p12", ".pfx"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Permissions;

    fn policy() -> Policy {
        let rules = Permissions {
            deny: vec!["read(blocked)".into()],
            ask: vec!["read(confirm)".into()],
            ..Default::default()
        };
        Policy::new(&rules, &Default::default(), None)
    }

    #[test]
    fn excludes_unreadable_files_and_never_treats_revealed_paths_as_new() {
        let root = crate::testdir::root().join(super::super::id());
        fs::create_dir_all(root.join("ignored")).unwrap();
        fs::create_dir_all(root.join("nested/.git")).unwrap();
        fs::write(root.join(".gitignore"), "ignored/\n").unwrap();
        for path in [
            "ignored/private",
            "nested/config",
            ".env",
            "blocked",
            "confirm",
            "credentials.json",
            "ssh.key",
            "auth.json",
            "before",
        ] {
            fs::write(root.join(path), "private").unwrap();
        }
        fs::write(root.join("binary"), "a\0b").unwrap();
        fs::File::create(root.join("large"))
            .unwrap()
            .set_len(TEXT_CAP + 1)
            .unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join(".env"), root.join("alias")).unwrap();
            fs::hard_link(root.join(".env"), root.join("other")).unwrap();
        }
        let observation = Observation::begin(&root, policy(), 0).unwrap();
        assert_eq!(
            observation.before.files.len(),
            1,
            "{:?}",
            observation.before.files.keys()
        );
        fs::write(root.join(".gitignore"), "before\n").unwrap();
        fs::write(root.join("binary"), "now text").unwrap();
        fs::write(root.join("large"), "now small").unwrap();
        fs::create_dir_all(root.join("added/here")).unwrap();
        fs::write(root.join("added/here/note"), "new").unwrap();
        let mut trace = Trace::default();
        observation.finish(&root, &mut trace);
        assert_eq!(
            trace.changes,
            [FileChange {
                path: root.join("added/here/note"),
                before: Side::Absent,
                after: Side::text("new"),
            }]
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn distinguishes_relay_edits_from_later_native_cli_changes() {
        let root = crate::testdir::root().join(super::super::id());
        fs::create_dir_all(&root).unwrap();
        let plain = root.join("plain");
        let formatted = root.join("formatted");
        fs::write(&formatted, "original").unwrap();
        let observation = Observation::begin(&root, policy(), 0).unwrap();
        let mut trace = Trace::default();
        trace.changes.push(FileChange {
            path: root.join("temporary"),
            before: Side::Absent,
            after: Side::text("removed by the native CLI"),
        });
        trace.changes.push(FileChange {
            path: plain.clone(),
            before: Side::Absent,
            after: Side::text("relay"),
        });
        trace.changes.push(FileChange {
            path: formatted.clone(),
            before: Side::text("original"),
            after: Side::text("relay"),
        });
        fs::write(&plain, "relay").unwrap();
        fs::write(&formatted, "final").unwrap();
        observation.finish(&root, &mut trace);
        assert_eq!(trace.changes.len(), 2);
        assert_eq!(trace.observed, BTreeSet::from([formatted.clone()]));
        assert!(trace.changes.contains(&FileChange {
            path: formatted,
            before: Side::text("original"),
            after: Side::text("final")
        }));
        fs::remove_dir_all(root).unwrap();
    }
}
