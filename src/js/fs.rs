//! The mediated `fs` host object for the `node` tool.
//!
//! Each method is registered as a mangled global (`__atelier_fs_*`) that
//! captures the call's [`Scope`]. Every path argument is resolved with
//! [`Scope::resolve`]. Paths inside the project are in scope (checked by
//! [`crate::tools::confine`]), paths outside it only when
//! the call declared it in `allow_read`/`allow_write` (which makes the call
//! need approval — see [`super::Grants`]), and anything else throws a
//! catchable JS error. When the sandbox is enabled, its protected paths
//! stay read-only even with a write grant.
//!
//! A file `read` may not open is not handed to a script either: the
//! methods that give a script what a file holds — `readFile`,
//! `readFileBytes`, the source of `copyFile` — and `rename`, which would
//! carry the file to a path no rule names, ask the permission rules first
//! ([`Scope::reading`], [`Scope::moving`]) and throw for a path a deny or
//! an ask rule of `read` names, saying which. Names and sizes (`readdir`,
//! `glob`, `stat`, `exists`) are not contents, here as for `ls`.
//! The methods are **synchronous** (plain [`std::fs`]);
//! `fs.promises` is a promise-shaped layer over them, built in the bootstrap
//! (see [`super::runtime::BOOTSTRAP`]).

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use globset::Glob;
use ignore::WalkBuilder;
use kataan::{Ctx, Interp, NanBox};

use crate::permissions::screen::Screen;

/// Cap on the number of paths [`__atelier_fs_glob`](install) returns, mirroring
/// the `glob` tool's own cap (`src/tools/glob.rs`) in spirit (a smaller number
/// here since script output also flows through the console-output truncation).
const GLOB_MAX_RESULTS: usize = 500;

/// What a method does with a path: a read needs a read or a write grant
/// outside the project, a write needs a write grant.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Access {
    Read,
    Write,
    /// Rename and remove affect the entry, even if the entry is a symlink.
    Entry,
    Mkdir,
}

/// Where a script's `fs` may go: the project, plus the outside paths the
/// (approved) call declared. Grants are absolute and lexically normalized,
/// like the paths they are checked against, and each covers itself and
/// everything under it.
#[derive(Clone, Debug)]
pub struct Scope {
    pub root: PathBuf,
    /// Outside paths that may be read.
    pub read: Vec<PathBuf>,
    /// Outside paths that may be read and written.
    pub write: Vec<PathBuf>,
    /// The sandbox's read-only project paths at the start of the call.
    protected: Vec<PathBuf>,
    /// What `read`'s permission rules keep from the script: the screen of
    /// the call (see [`crate::tools::kept`]).
    kept: Option<Arc<Screen>>,
}

impl Scope {
    pub(super) fn new(root: &Path, grants: super::Grants) -> Self {
        let mut protected = Vec::new();
        // Capture the policy before starting either kind of script thread.
        // Keep the restriction if the sandbox was requested but unavailable.
        if !matches!(crate::sandbox::state(root), crate::sandbox::State::Off) {
            for rel in crate::sandbox::protected_paths(root) {
                let path = root.join(rel);
                protected.push(fold(&path));
                if let Ok(real) = physical_entry(&path)
                    && real != path
                {
                    protected.push(fold(&real));
                }
                if path.is_symlink()
                    && let Ok(target) = path.canonicalize()
                {
                    protected.push(fold(&target));
                }
            }
        }
        Self {
            root: root.to_path_buf(),
            read: grants.read,
            write: grants.write,
            protected,
            // Taken here, on the thread that runs the call: the script's
            // own thread was lent nothing.
            kept: crate::tools::kept(root),
        }
    }

    /// [`resolve`](Self::resolve) for a file the script is about to be
    /// given the contents of. A path a deny or an ask rule of `read` names
    /// is refused, in the words a search uses for what it leaves out: a
    /// script is no way round the rule.
    pub fn reading(&self, path: &str) -> Result<PathBuf, String> {
        let abs = self.resolve(path, Access::Read)?;
        match self.kept_back(&abs) {
            Some(why) => Err(format!("path {path:?} is {why}")),
            None => Ok(abs),
        }
    }

    /// [`resolve`](Self::resolve) for an entry about to be renamed: moved,
    /// a file `read` may not open would be at a path no rule names. So
    /// would the files of a directory, which is looked through for them.
    pub fn moving(&self, path: &str) -> Result<PathBuf, String> {
        let abs = self.resolve(path, Access::Entry)?;
        if let Some(why) = self.kept_back(&abs) {
            return Err(format!("path {path:?} is {why}"));
        }
        if self.kept.is_some() && abs.is_dir() && !abs.is_symlink() {
            let inside = WalkBuilder::new(&abs).standard_filters(false).build();
            for entry in inside.flatten().filter(|entry| entry.depth() > 0) {
                if let Some(why) = self.kept_back(entry.path()) {
                    let below = entry.path().strip_prefix(&abs).unwrap_or(entry.path());
                    return Err(format!(
                        "path {path:?} holds {:?}, which is {why}",
                        below.display().to_string()
                    ));
                }
            }
        }
        Ok(abs)
    }

    /// Why the rules keep the file at `abs` from the script, when they do.
    fn kept_back(&self, abs: &Path) -> Option<String> {
        self.kept.as_ref()?.refusal(abs, "a script")
    }

    pub fn resolve(&self, path: &str, access: Access) -> Result<PathBuf, String> {
        let abs = self.granted(path, access)?;
        if access != Access::Read && !self.protected.is_empty() {
            // Protect the name as well as its target. A rename or removal
            // of a parent would also move a protected name. mkdir is safe
            // on ancestors and is often called on an existing directory.
            let check =
                |p: &Path| {
                    let p = fold(p);
                    if self.protected.iter().any(|ro| {
                        p.starts_with(ro) || (access != Access::Mkdir && ro.starts_with(&p))
                    }) {
                        return Err(format!("path {path:?} is read-only in the sandbox"));
                    }
                    Ok(())
                };
            check(&abs)?;
            let unresolved = |e| format!("sandbox cannot resolve write path {path:?}: {e}");
            let entry = physical_entry(&abs).map_err(unresolved)?;
            if entry != abs {
                check(&entry)?;
            }
            // Content writes follow a final link. Reject dangling links
            // because their new target may itself be a protected name.
            if access == Access::Write && entry.is_symlink() {
                check(&entry.canonicalize().map_err(unresolved)?)?;
            }
        }
        Ok(abs)
    }

    /// Project confinement and per-call grants are lexical, like the file tools.
    fn granted(&self, path: &str, access: Access) -> Result<PathBuf, String> {
        let escape = match crate::tools::confine(&self.root, path) {
            Ok(p) => return Ok(p),
            Err(e) => e,
        };
        let abs = crate::tools::normalize(&self.root.join(path));
        let under = |grants: &[PathBuf]| grants.iter().any(|g| abs.starts_with(g));
        if under(&self.write) || (access == Access::Read && under(&self.read)) {
            return Ok(abs);
        }
        if access != Access::Read && under(&self.read) {
            return Err(format!(
                "path {path:?} is outside the project and granted for reading only \
                 (allow_write grants writing)"
            ));
        }
        Err(format!(
            "{escape} (reaching outside the project needs the path in the call's \
             allow_read/allow_write)"
        ))
    }
}

/// Match the guest's case-insensitive, whole-component comparisons.
fn fold(path: &Path) -> PathBuf {
    PathBuf::from(path.to_string_lossy().to_lowercase())
}

/// Resolve the parent up to its last existing component, since writes can
/// create entire directory trees. Keep the final entry's own name.
fn physical_entry(path: &Path) -> std::io::Result<PathBuf> {
    for prefix in path.parent().unwrap_or(path).ancestors() {
        match prefix.symlink_metadata() {
            Ok(_) => {
                let mut real = prefix.canonicalize()?;
                real.extend(path.strip_prefix(prefix).unwrap().components());
                return Ok(real);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::ErrorKind::NotFound.into())
}

/// Read the first argument as a string path.
fn arg_path(cx: &mut Ctx, args: &[NanBox]) -> Result<String, NanBox> {
    cx.to_string(args.first().copied().unwrap_or_else(|| cx.undefined()))
}

/// Read argument `i` as a string.
fn arg_str(cx: &mut Ctx, args: &[NanBox], i: usize) -> Result<String, NanBox> {
    cx.to_string(args.get(i).copied().unwrap_or_else(|| cx.undefined()))
}

/// Resolve `path` within `scope` for `access`, turning a refusal into a
/// catchable JS error.
fn resolve(cx: &mut Ctx, scope: &Scope, path: &str, access: Access) -> Result<PathBuf, NanBox> {
    scope.resolve(path, access).map_err(|e| cx.error(&e))
}

/// Register the `__atelier_fs_*` global functions on `interp`. The bootstrap
/// program (run before user code) assembles them into `globalThis.fs`.
pub fn install(interp: &mut Interp, scope: Scope) {
    let scope = Rc::new(scope);
    let r = scope.clone();
    interp.register_global_fn("__atelier_fs_readFile", 1, move |cx, _this, args| {
        let p = arg_path(cx, args)?;
        let path = r.reading(&p).map_err(|e| cx.error(&e))?;
        let content =
            std::fs::read_to_string(&path).map_err(|e| cx.error(&format!("readFile: {e}")))?;
        Ok(cx.string(&content))
    });

    let r = scope.clone();
    interp.register_global_fn("__atelier_fs_writeFile", 2, move |cx, _this, args| {
        let p = arg_path(cx, args)?;
        let content = cx.to_string(args.get(1).copied().unwrap_or_else(|| cx.undefined()))?;
        let path = resolve(cx, &r, &p, Access::Write)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| cx.error(&format!("writeFile (mkdir): {e}")))?;
        }
        std::fs::write(&path, content).map_err(|e| cx.error(&format!("writeFile: {e}")))?;
        Ok(cx.undefined())
    });

    let r = scope.clone();
    interp.register_global_fn("__atelier_fs_readdir", 1, move |cx, _this, args| {
        let p = arg_path(cx, args)?;
        let path = resolve(cx, &r, &p, Access::Read)?;
        let entries = std::fs::read_dir(&path).map_err(|e| cx.error(&format!("readdir: {e}")))?;
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| cx.error(&format!("readdir: {e}")))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            names.push(cx.string(&name));
        }
        Ok(cx.new_array(names))
    });

    let r = scope.clone();
    interp.register_global_fn("__atelier_fs_exists", 1, move |cx, _this, args| {
        let p = arg_path(cx, args)?;
        let path = resolve(cx, &r, &p, Access::Read)?;
        Ok(cx.boolean(path.exists()))
    });

    let r = scope.clone();
    interp.register_global_fn("__atelier_fs_mkdir", 1, move |cx, _this, args| {
        let p = arg_path(cx, args)?;
        let path = resolve(cx, &r, &p, Access::Mkdir)?;
        std::fs::create_dir_all(&path).map_err(|e| cx.error(&format!("mkdir: {e}")))?;
        Ok(cx.undefined())
    });

    // stat(path) -> { isFile, isDirectory, size, mtimeMs }. Follows symlinks
    // (like Node's `fs.stat`). `mtimeMs` is the modified time in milliseconds
    // since the Unix epoch, or 0 when the platform can't report it.
    let r = scope.clone();
    interp.register_global_fn("__atelier_fs_stat", 1, move |cx, _this, args| {
        let p = arg_path(cx, args)?;
        let path = resolve(cx, &r, &p, Access::Read)?;
        let meta = std::fs::metadata(&path).map_err(|e| cx.error(&format!("stat: {e}")))?;
        let mtime_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0.0, |d| d.as_millis() as f64);

        let obj = cx.new_object();
        let is_file = cx.boolean(meta.is_file());
        cx.set_property(obj, "isFile", is_file)?;
        let is_dir = cx.boolean(meta.is_dir());
        cx.set_property(obj, "isDirectory", is_dir)?;
        let size = cx.number(meta.len() as f64);
        cx.set_property(obj, "size", size)?;
        let mtime = cx.number(mtime_ms);
        cx.set_property(obj, "mtimeMs", mtime)?;
        Ok(obj)
    });

    // appendFile(path, content) — append text, creating the file and any missing
    // parent directories first.
    let r = scope.clone();
    interp.register_global_fn("__atelier_fs_appendFile", 2, move |cx, _this, args| {
        use std::io::Write;
        let p = arg_path(cx, args)?;
        let content = arg_str(cx, args, 1)?;
        let path = resolve(cx, &r, &p, Access::Write)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| cx.error(&format!("appendFile (mkdir): {e}")))?;
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| cx.error(&format!("appendFile: {e}")))?;
        f.write_all(content.as_bytes())
            .map_err(|e| cx.error(&format!("appendFile: {e}")))?;
        Ok(cx.undefined())
    });

    // rm(path) — remove a file. Errors if the path is a directory (use rmdir).
    let r = scope.clone();
    interp.register_global_fn("__atelier_fs_rm", 1, move |cx, _this, args| {
        let p = arg_path(cx, args)?;
        let path = resolve(cx, &r, &p, Access::Entry)?;
        if path.is_dir() {
            return Err(cx.error("rm: path is a directory (use rmdir)"));
        }
        std::fs::remove_file(&path).map_err(|e| cx.error(&format!("rm: {e}")))?;
        Ok(cx.undefined())
    });

    // rmdir(path) — remove an empty directory. NON-recursive for safety: a
    // non-empty directory (or a non-directory path) throws.
    let r = scope.clone();
    interp.register_global_fn("__atelier_fs_rmdir", 1, move |cx, _this, args| {
        let p = arg_path(cx, args)?;
        let path = resolve(cx, &r, &p, Access::Entry)?;
        std::fs::remove_dir(&path).map_err(|e| cx.error(&format!("rmdir: {e}")))?;
        Ok(cx.undefined())
    });

    // rename(from, to) — both paths need write access (the source goes away),
    // and the source must be one the script could read where it is.
    let r = scope.clone();
    interp.register_global_fn("__atelier_fs_rename", 2, move |cx, _this, args| {
        let from = arg_path(cx, args)?;
        let to = arg_str(cx, args, 1)?;
        let from_path = r.moving(&from).map_err(|e| cx.error(&e))?;
        let to_path = resolve(cx, &r, &to, Access::Entry)?;
        std::fs::rename(&from_path, &to_path).map_err(|e| cx.error(&format!("rename: {e}")))?;
        Ok(cx.undefined())
    });

    // readFileBytes(path) — returns the file's raw bytes as a plain JS array of
    // byte numbers (0..255). The bootstrap wraps this in `new Uint8Array(...)`
    // so the script sees a real Uint8Array (kataan exposes a working
    // `Uint8Array` global, as its own Buffer host relies on it).
    let r = scope.clone();
    interp.register_global_fn("__atelier_fs_readFileBytes", 1, move |cx, _this, args| {
        let p = arg_path(cx, args)?;
        let path = r.reading(&p).map_err(|e| cx.error(&e))?;
        let bytes = std::fs::read(&path).map_err(|e| cx.error(&format!("readFileBytes: {e}")))?;
        let nums: Vec<NanBox> = bytes.iter().map(|&b| cx.number(f64::from(b))).collect();
        Ok(cx.new_array(nums))
    });

    // writeFileBytes(path, data) — write raw bytes, creating parents if needed.
    // The bootstrap normalizes `data` (a Uint8Array or a plain array of byte
    // numbers) into a plain array before calling this, so here we just read
    // `length` and each indexed element and coerce to a byte.
    let r = scope.clone();
    interp.register_global_fn("__atelier_fs_writeFileBytes", 2, move |cx, _this, args| {
        let p = arg_path(cx, args)?;
        let data = args.get(1).copied().unwrap_or_else(|| cx.undefined());

        let len_nb = cx.get(data, "length")?;
        let len = cx.to_number(len_nb)?;
        if !(len.is_finite() && len >= 0.0) {
            return Err(cx.error("writeFileBytes: data must be an array-like of bytes"));
        }
        let len = len as usize;
        let mut bytes = Vec::with_capacity(len);
        for i in 0..len {
            let el = cx.get(data, &i.to_string())?;
            let n = cx.to_number(el)?;
            // Truncate to a byte the way Uint8Array assignment does.
            bytes.push((n as i64).rem_euclid(256) as u8);
        }

        // Finish all JS conversions before resolving the write path.
        let path = resolve(cx, &r, &p, Access::Write)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| cx.error(&format!("writeFileBytes (mkdir): {e}")))?;
        }
        std::fs::write(&path, bytes).map_err(|e| cx.error(&format!("writeFileBytes: {e}")))?;
        Ok(cx.undefined())
    });

    // glob(pattern) -> string[] — list project files matching a glob pattern
    // (e.g. "src/**/*.rs"), respecting .gitignore. Mirrors `src/tools/glob.rs`:
    // walk the project root with `ignore::WalkBuilder` (which skips
    // gitignored/hidden-by-default entries the same way `git status` would),
    // match each file's project-relative path (or bare file name) against a
    // compiled `globset::Glob`, and return sorted, capped results.
    let r = scope.clone();
    interp.register_global_fn("__atelier_fs_glob", 1, move |cx, _this, args| {
        let pattern = arg_path(cx, args)?;
        let matcher = Glob::new(&pattern)
            .map_err(|e| cx.error(&format!("glob: invalid pattern {pattern:?}: {e}")))?
            .compile_matcher();

        let mut results = Vec::new();
        let walker = WalkBuilder::new(&r.root)
            .hidden(false)
            .filter_entry(crate::tools::spill::keep_in_walk(&r.root))
            .build();
        for entry in walker {
            let Ok(entry) = entry else { continue };
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let file_path = entry.path();
            let rel = file_path.strip_prefix(&r.root).unwrap_or(file_path);
            if matcher.is_match(rel) || matcher.is_match(file_path.file_name().unwrap_or_default())
            {
                results.push(rel.to_string_lossy().into_owned());
                if results.len() >= GLOB_MAX_RESULTS {
                    break;
                }
            }
        }
        results.sort();

        let items: Vec<NanBox> = results.iter().map(|s| cx.string(s)).collect();
        Ok(cx.new_array(items))
    });

    // copyFile(src, dst) — copy a file; src needs read access (and is read:
    // what `read` may not open is not copied), dst write access.
    // Creates dst's parent directories first (mirroring writeFile).
    let r = scope;
    interp.register_global_fn("__atelier_fs_copyFile", 2, move |cx, _this, args| {
        let src = arg_path(cx, args)?;
        let dst = arg_str(cx, args, 1)?;
        let src_path = r.reading(&src).map_err(|e| cx.error(&e))?;
        let dst_path = resolve(cx, &r, &dst, Access::Write)?;
        if let Some(parent) = dst_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| cx.error(&format!("copyFile (mkdir): {e}")))?;
        }
        std::fs::copy(&src_path, &dst_path).map_err(|e| cx.error(&format!("copyFile: {e}")))?;
        Ok(cx.undefined())
    });
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{Access, Scope};

    fn scope() -> Scope {
        Scope {
            root: PathBuf::from("/work/proj"),
            read: vec![PathBuf::from("/data/ref")],
            write: vec![PathBuf::from("/tmp/out")],
            protected: Vec::new(),
            kept: None,
        }
    }

    /// In the project anything goes; outside, only under a grant that
    /// allows the access, matched by whole components.
    #[test]
    fn resolve_by_grant_and_access() {
        let s = scope();
        let ok = |p: &str, a| s.resolve(p, a).ok();
        assert_eq!(
            ok("src/a.rs", Access::Write),
            Some(PathBuf::from("/work/proj/src/a.rs"))
        );
        assert_eq!(
            ok("/data/ref/x/y.txt", Access::Read),
            Some(PathBuf::from("/data/ref/x/y.txt"))
        );
        assert_eq!(ok("/data/ref/x.txt", Access::Write), None);
        assert_eq!(
            ok("../../tmp/out/a", Access::Write),
            Some(PathBuf::from("/tmp/out/a"))
        );
        assert_eq!(
            ok("/tmp/out/a", Access::Read),
            Some(PathBuf::from("/tmp/out/a"))
        );
        // A sibling sharing a prefix is not under the grant.
        assert_eq!(ok("/data/reference", Access::Read), None);
        // `..` is folded before the check.
        assert_eq!(ok("/data/ref/../secret", Access::Read), None);
        assert_eq!(ok("/etc/passwd", Access::Read), None);
    }

    /// A script is given nothing of a file `read` may not open: not its
    /// contents, by any path to it, and not the file under another name.
    /// What it may do to the entry otherwise, it still may.
    #[cfg(unix)]
    #[test]
    fn a_script_is_kept_from_what_read_may_not_open() {
        use crate::permissions::screen::testing::{Project, policy};
        use std::sync::Arc;

        let project = Project::with(
            "fs-kept",
            &[
                (".env", "TOKEN=1"),
                ("vault/key.txt", "k"),
                ("vault/deep/k2.txt", "k"),
                ("id.key", "k"),
                ("src/a.rs", "x"),
                ("docs/a.md", "x"),
            ],
        );
        let root = project.0.canonicalize().unwrap();
        std::os::unix::fs::symlink(root.join(".env"), root.join("shortcut")).unwrap();
        std::os::unix::fs::symlink("vault", root.join("door")).unwrap();
        let rules = policy(&["read(*.key)"], &["read(.env*)", "read(vault/**)"]);
        let scope = Scope {
            root: root.clone(),
            read: vec![PathBuf::from("/data/ref")],
            write: Vec::new(),
            protected: Vec::new(),
            kept: rules.kept_from_readers(&root, true, &[]).map(Arc::new),
        };
        let from = format!("(project, {})", root.join("atelier.toml").display());

        // Reading: refused by every path to the file, with the rule named.
        let absolute = root.join("vault/key.txt").display().to_string();
        for path in [
            ".env",
            "./src/../.env",
            "shortcut",
            "vault/key.txt",
            "door/key.txt",
            "vault/deep/k2.txt",
            &absolute,
        ] {
            let why = scope.reading(path).expect_err(path);
            assert!(
                why.starts_with(&format!("path {path:?} is left out by")),
                "{why}"
            );
            assert!(why.contains("`read(") && why.contains(&from), "{why}");
            assert!(why.ends_with("do not go after it another way."), "{why}");
        }
        assert_eq!(
            scope.reading("id.key").unwrap_err(),
            format!(
                "path \"id.key\" is left out: the permission rule `read(*.key)` {from} asks \
                 before it is read, and a script asks nobody. Read it with `read` and the user \
                 is asked."
            )
        );
        assert_eq!(scope.reading("src/a.rs").unwrap(), root.join("src/a.rs"));
        assert_eq!(
            scope.reading("no/such.rs").unwrap(),
            root.join("no/such.rs")
        );
        // The checks that were there stay: a path nothing grants.
        assert!(
            scope
                .reading("/etc/passwd")
                .unwrap_err()
                .contains("allow_read")
        );

        // Moving: the file itself, and a directory that holds one.
        for path in [".env", "vault/key.txt", "shortcut", "id.key"] {
            assert!(
                scope.moving(path).unwrap_err().contains("left out"),
                "{path}"
            );
        }
        let why = scope.moving("vault").unwrap_err();
        assert!(why.starts_with("path \"vault\" holds \""), "{why}");
        assert!(
            why.contains("which is left out by the permission rule `read(vault/**)`"),
            "{why}"
        );
        let why = scope.moving(".").unwrap_err();
        assert!(why.contains("holds") && why.contains("left out"), "{why}");
        assert_eq!(scope.moving("src").unwrap(), root.join("src"));
        assert_eq!(scope.moving("docs/a.md").unwrap(), root.join("docs/a.md"));

        // Names and sizes are not contents, and writing is not reading.
        for access in [Access::Read, Access::Write, Access::Entry] {
            assert_eq!(scope.resolve(".env", access).unwrap(), root.join(".env"));
        }

        // With no rule of `read`, nothing is asked.
        let free = Scope {
            kept: None,
            ..scope
        };
        assert_eq!(free.reading(".env").unwrap(), root.join(".env"));
        assert_eq!(free.moving("vault").unwrap(), root.join("vault"));
    }
}
