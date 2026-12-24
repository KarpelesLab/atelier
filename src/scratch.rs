//! The short-lived files of a running atelier: never straight in the
//! temporary directory.
//!
//! A session needs a few things on disk for a moment: the socket the relay
//! of its Claude or Codex backend connects to (`cli_bridge::host`), the
//! status file of a sandboxed command (`sandbox`), the directory a VM
//! worker's Git bundle and credentials are staged in (`workers`). Each is a
//! [`Scratch`]: a directory of its own, only the user's (mode 0700), in a
//! place that is the user's already, removed when its job is done.
//!
//! ```text
//! <runtime directory>/tmp/<kind>-<pid>-<random>/     small things: [`Scratch::runtime`]
//! <state directory>/tmp/<kind>-<pid>-<random>/       what may be large: [`Scratch::state`]
//! ```
//!
//! The runtime directory is the coordinator's (`coord::runtime_dir`:
//! `$ATELIER_COORDINATOR_DIR`, else `$XDG_RUNTIME_DIR/atelier`, else
//! `~/.local/state/atelier`), which is memory on most systems; the state
//! directory is the one that holds `projects/` (`state`:
//! `$ATELIER_STATE_DIR`, else `$XDG_STATE_HOME/atelier`, else
//! `~/.local/state/atelier`), which is disk.
//!
//! What is small goes to the state directory when the runtime directory
//! cannot be written (an `XDG_RUNTIME_DIR` left over from another user,
//! after `su`). Only a user with neither — no usable `HOME`, no
//! `XDG_RUNTIME_DIR`, or both read-only — gets a directory in the temporary
//! directory, and then exactly one, `$TMPDIR/atelier-<uid>/`, with the same
//! `tmp/` in it. It is used only if it is the user's and closed to everyone
//! else, the temporary directory being shared.
//!
//! # What a session that died leaves
//!
//! A directory is removed when its `Scratch` is dropped. A process that is
//! killed, or that ends through `std::process::exit`, drops nothing, so its
//! directories stay — until the next session starts: [`sweep`] removes
//! every directory nobody holds.
//!
//! Held, not "whose pid is alive": for as long as a `Scratch` lives, its
//! process keeps a lock (`flock`) on the directory, which the kernel gives
//! up when the process ends, however it ends. A sweep removes a directory
//! only once it has that lock itself. So a pid that came back keeps
//! nothing alive, and a session in another pid namespace (a container that
//! shares the home directory) is not mistaken for a dead one. Where a
//! directory cannot be locked (a file system without locks), it is used
//! all the same and no sweep ever touches it.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};

/// The directory, in the runtime and state directories, that holds them.
const DIR: &str = "tmp";

/// A directory for one job's short-lived files, removed with this.
pub(crate) struct Scratch {
    dir: PathBuf,
    /// The lock that says the directory is in use (see the module docs).
    _held: Option<std::fs::File>,
}

impl Scratch {
    /// A new directory for small things that live as long as a session at
    /// most (a socket, a status file), named after `kind`.
    pub(crate) fn runtime(kind: &str) -> Result<Scratch> {
        let bases = runtime_base().into_iter().chain(state_base());
        Self::among(bases.chain(in_tmp()), kind)
    }

    /// [`Scratch::runtime`], in a place that is not inside `apart` where
    /// there is one: for a file that what runs in `apart` must not be able
    /// to write (a sandboxed command is given its project, and a project
    /// can be the home directory, with atelier's own directories in it).
    pub(crate) fn runtime_outside(kind: &str, apart: &Path) -> Result<Scratch> {
        let bases = runtime_base().into_iter().chain(state_base());
        Self::among_outside(bases.chain(in_tmp()), kind, apart)
    }

    /// In the first of `bases` that is not inside `apart`; in the first of
    /// them when all are.
    fn among_outside(
        bases: impl Iterator<Item = PathBuf>,
        kind: &str,
        apart: &Path,
    ) -> Result<Scratch> {
        let apart = apart.canonicalize().unwrap_or_else(|_| apart.to_path_buf());
        let inside = |scratch: &Scratch| {
            let real = scratch.dir.canonicalize();
            real.is_ok_and(|dir| dir.starts_with(&apart))
        };
        let (mut within, mut failed) = (None, None);
        for base in bases {
            match Self::in_base(&base, kind) {
                Ok(scratch) if !inside(&scratch) => return Ok(scratch),
                // Kept in case there is nowhere else; a later one goes.
                Ok(scratch) => drop(within.get_or_insert(scratch)),
                Err(e) => failed = Some(e),
            }
        }
        within.ok_or_else(|| failed.unwrap_or_else(nowhere))
    }

    /// A new directory for what may be large (a staged repository), named
    /// after `kind`.
    pub(crate) fn state(kind: &str) -> Result<Scratch> {
        Self::among(state_base().into_iter().chain(in_tmp()), kind)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.dir
    }

    /// In the first of `bases` that one can be made in.
    fn among(bases: impl Iterator<Item = PathBuf>, kind: &str) -> Result<Scratch> {
        let mut failed = None;
        for base in bases {
            match Self::in_base(&base, kind) {
                Ok(scratch) => return Ok(scratch),
                Err(e) => failed = Some(e),
            }
        }
        Err(failed.unwrap_or_else(nowhere))
    }

    fn in_base(base: &Path, kind: &str) -> Result<Scratch> {
        use purecrypto::rng::{OsRng, RngCore};
        private(true)
            .create(base)
            .with_context(|| format!("creating {}", base.display()))?;
        // In the temporary directory, which everyone can write to: nothing
        // is made in a directory someone else could have put there.
        let shared = is_shared(base);
        if shared {
            trusted(base, None)?;
        }
        // A name nobody had: a sweep that got to a directory first (between
        // its creation and its lock) has removed it, and another is made.
        for _ in 0..16 {
            let mut bytes = [0; 4];
            OsRng.fill_bytes(&mut bytes);
            let name = format!(
                "{kind}-{}-{}",
                std::process::id(),
                crate::update::hex(&bytes)
            );
            let dir = base.join(name);
            match private(false).create(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e).with_context(|| format!("creating {}", dir.display())),
            }
            // What was just made is this user's: so must what it is in be.
            if shared && let Err(e) = trusted(base, owner(&dir)) {
                let _ = std::fs::remove_dir(&dir);
                return Err(e);
            }
            match hold(&dir) {
                Held::Yes(lock) => {
                    return Ok(Scratch {
                        dir,
                        _held: Some(lock),
                    });
                }
                Held::CannotLock => return Ok(Scratch { dir, _held: None }),
                Held::Taken => continue,
            }
        }
        Err(anyhow!("could not make a directory in {}", base.display()))
    }
}

fn nowhere() -> anyhow::Error {
    anyhow!("nowhere to keep a temporary file (set HOME, XDG_RUNTIME_DIR or TMPDIR)")
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Remove the directories that sessions which are gone left behind: every
/// one that nobody holds. Called when a session starts; what it finds is
/// never this process's, whose directories are held.
pub(crate) fn sweep() {
    let bases = runtime_base().into_iter().chain(state_base());
    // Not made here: a user who never needed it has none.
    let shared = shared_dir().map(|dir| dir.join(DIR));
    for base in bases.chain(shared.filter(|dir| trusted(dir, None).is_ok())) {
        let Ok(entries) = std::fs::read_dir(&base) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            // A real directory: nothing is followed out of there.
            if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
                continue;
            }
            // Removed while the lock is ours: nobody can be using it.
            if let Held::Yes(_lock) = hold(&path) {
                let _ = std::fs::remove_dir_all(&path);
            }
        }
    }
}

/// `<runtime directory>/tmp`.
#[cfg(not(test))]
fn runtime_base() -> Option<PathBuf> {
    let dir = crate::coord::runtime_dir().filter(|dir| dir.is_absolute())?;
    Some(dir.join(DIR))
}

/// In unit tests: in the test process's own directory, whatever the
/// environment says (as `state` does for the state directory).
#[cfg(test)]
fn runtime_base() -> Option<PathBuf> {
    Some(crate::testdir::root().join("run").join(DIR))
}

/// `<state directory>/tmp`.
fn state_base() -> Option<PathBuf> {
    crate::state::own_dir(DIR)
}

/// `$TMPDIR/atelier-<uid>/tmp`: for a user who has no other place.
fn in_tmp() -> Option<PathBuf> {
    Some(shared_dir()?.join(DIR))
}

/// The one directory a user may get in the temporary directory:
/// `atelier-<uid>`, the temporary directory being everyone's.
#[cfg(all(unixlike, not(test)))]
fn shared_dir() -> Option<PathBuf> {
    // The user by number, where the system says it; else by name.
    let status = std::fs::read_to_string("/proc/self/status").ok();
    let uid = status.as_deref().and_then(|status| {
        // `Uid:` real, effective, saved, file system.
        let ids = status.lines().find_map(|line| line.strip_prefix("Uid:"))?;
        ids.split_whitespace().nth(1).map(str::to_string)
    });
    let name = |key: &str| {
        std::env::var(key).ok().filter(|name| {
            let plain = |b: u8| b.is_ascii_alphanumeric() || b"-_.".contains(&b);
            !name.is_empty() && !name.starts_with('.') && name.bytes().all(plain)
        })
    };
    let who = uid.or_else(|| name("USER")).or_else(|| name("LOGNAME"))?;
    Some(std::env::temp_dir().join(format!("atelier-{who}")))
}

/// Where the temporary directory is each user's own already: `atelier`,
/// which is also where `serve --listen` keeps its token there (`listen`).
#[cfg(all(not(unixlike), not(test)))]
fn shared_dir() -> Option<PathBuf> {
    Some(std::env::temp_dir().join("atelier"))
}

/// In unit tests: what stands for it in the test process's own directory,
/// so that no test adds a directory to the real one.
#[cfg(test)]
fn shared_dir() -> Option<PathBuf> {
    Some(crate::testdir::root().join("tmp-user"))
}

/// Whether `base` is in the directory of [`shared_dir`].
fn is_shared(base: &Path) -> bool {
    shared_dir().is_some_and(|dir| base.starts_with(dir))
}

/// Who owns `path`, itself and not what it may link to.
#[cfg(unixlike)]
fn owner(path: &Path) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).ok().map(|meta| meta.uid())
}

#[cfg(not(unixlike))]
fn owner(_path: &Path) -> Option<u32> {
    None
}

/// Check that `base`, a directory in the shared temporary directory, and
/// the directory it is in, are one user's alone: real directories that
/// nobody else can enter or write to — and that this user is `mine`, when
/// it is known who this process's files belong to.
fn trusted(base: &Path, mine: Option<u32>) -> Result<()> {
    #[cfg(unixlike)]
    {
        use std::os::unix::fs::MetadataExt;
        for dir in [base.parent(), Some(base)].into_iter().flatten() {
            let meta = std::fs::symlink_metadata(dir)
                .with_context(|| format!("reading {}", dir.display()))?;
            anyhow::ensure!(
                meta.is_dir()
                    && meta.mode() & 0o077 == 0
                    && mine.is_none_or(|uid| uid == meta.uid()),
                "{} is not a directory of yours alone (mode {:o}): remove it, or set HOME or \
                 XDG_RUNTIME_DIR",
                dir.display(),
                meta.mode() & 0o7777
            );
        }
    }
    #[cfg(not(unixlike))]
    let _ = (base, mine);
    Ok(())
}

/// What makes a directory only this user can enter.
fn private(recursive: bool) -> std::fs::DirBuilder {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(recursive);
    #[cfg(unixlike)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
}

/// What came of trying to hold a directory.
enum Held {
    /// The lock, for as long as the directory is in use.
    Yes(std::fs::File),
    /// Someone holds it: it is in use — or a sweep has it, and it is going.
    Taken,
    /// Nothing can be said: no locks here, or the directory is gone.
    CannotLock,
}

/// Take the lock on the directory `dir`, without waiting.
#[cfg(unixlike)]
fn hold(dir: &Path) -> Held {
    use std::os::unix::fs::MetadataExt;
    let Ok(file) = std::fs::File::open(dir) else {
        // Gone already: taken, for whoever just made it.
        return Held::Taken;
    };
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Held::Taken,
        Err(std::fs::TryLockError::Error(_)) => return Held::CannotLock,
    }
    // Still the directory by that name: one removed between the open and
    // the lock is locked for nothing.
    let same =
        |a: &std::fs::Metadata, b: &std::fs::Metadata| a.dev() == b.dev() && a.ino() == b.ino();
    match (file.metadata(), std::fs::symlink_metadata(dir)) {
        (Ok(open), Ok(named)) if same(&open, &named) => Held::Yes(file),
        _ => Held::Taken,
    }
}

/// Without directories to lock, none is ever held, and none is swept.
#[cfg(not(unixlike))]
fn hold(_dir: &Path) -> Held {
    Held::CannotLock
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scratch_directory_is_private_and_goes_when_dropped() {
        let scratch = Scratch::runtime("unit").unwrap();
        let dir = scratch.path().to_path_buf();
        assert!(dir.is_dir());
        assert!(dir.starts_with(crate::testdir::root()), "{}", dir.display());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
        }
        std::fs::write(dir.join("file"), "x").unwrap();
        drop(scratch);
        assert!(!dir.exists());
    }

    #[test]
    fn the_runtime_and_state_directories_are_apart() {
        let (small, large) = (
            Scratch::runtime("unit").unwrap(),
            Scratch::state("unit").unwrap(),
        );
        assert_ne!(small.path().parent(), large.path().parent());
        assert!(
            large
                .path()
                .starts_with(crate::state::own_dir(DIR).unwrap())
        );
    }

    /// The status file of a sandboxed command is kept where the command
    /// cannot write: not in its project, when atelier's own directories
    /// are in it.
    #[test]
    fn a_directory_can_be_kept_apart_from_a_project() {
        let root = crate::testdir::root();
        // Nothing of ours is in this project: the runtime directory serves.
        let free = Scratch::runtime_outside("unit-apart", &root.join("no-such-project")).unwrap();
        assert!(free.path().starts_with(root.join("run")));
        // The runtime directory is in the project: the state directory.
        let apart = Scratch::runtime_outside("unit-apart", &root.join("run")).unwrap();
        assert!(
            apart
                .path()
                .starts_with(crate::state::own_dir(DIR).unwrap())
        );

        // A home directory that is the project, and what is outside it.
        let home = root.join("scratch-apart/home");
        let bases = [
            home.join("run/tmp"),
            home.join("state/tmp"),
            root.join("scratch-apart/elsewhere/tmp"),
        ];
        let among =
            |apart: &Path| Scratch::among_outside(bases.iter().cloned(), "unit", apart).unwrap();
        let outside = among(&home);
        assert!(
            outside.path().starts_with(&bases[2]),
            "{:?}",
            outside.path()
        );
        // What was tried on the way is gone.
        let count = |dir: &Path| std::fs::read_dir(dir).unwrap().count();
        assert_eq!((count(&bases[0]), count(&bases[1])), (0, 0));
        // With nowhere outside, the first place is used, and only that one.
        let within = among(&root.join("scratch-apart"));
        assert!(within.path().starts_with(&bases[0]));
        assert_eq!(
            (count(&bases[0]), count(&bases[1]), count(&bases[2])),
            (1, 0, 1)
        );
    }

    /// A directory someone holds stays; one nobody holds — what a killed
    /// session leaves — goes, whatever pid its name carries.
    #[cfg(unix)]
    #[test]
    fn a_sweep_removes_what_nobody_holds_and_nothing_else() {
        let live = Scratch::runtime("unit-live").unwrap();
        let base = live.path().parent().unwrap().to_path_buf();
        // Left by a process that is gone, and by one whose pid is ours now.
        let dead = base.join("unit-dead-4194999-00000000");
        let reused = base.join(format!("unit-dead-{}-00000000", std::process::id()));
        for dir in [&dead, &reused] {
            std::fs::create_dir_all(dir.join("inner")).unwrap();
            std::fs::write(dir.join("inner/mcp.sock"), "").unwrap();
        }
        // Not a directory, and a link out of there: not followed.
        let outside = crate::testdir::root().join("scratch-sweep-outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("kept"), "").unwrap();
        std::fs::write(base.join("unit-file"), "").unwrap();
        std::os::unix::fs::symlink(&outside, base.join("unit-link")).unwrap();

        sweep();

        assert!(live.path().is_dir(), "a held directory was swept");
        assert!(!dead.exists() && !reused.exists());
        assert!(outside.join("kept").exists());
        assert!(base.join("unit-file").exists());
        let _ = std::fs::remove_file(base.join("unit-file"));
        let _ = std::fs::remove_file(base.join("unit-link"));
    }

    /// A sweep that gets to a directory before its maker has locked it
    /// takes it, and the maker is told so.
    #[cfg(unix)]
    #[test]
    fn a_directory_that_was_removed_under_its_lock_is_not_held() {
        let dir = crate::testdir::root().join("scratch-gone");
        std::fs::create_dir_all(&dir).unwrap();
        let opened = std::fs::File::open(&dir).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        drop(opened);
        assert!(matches!(hold(&dir), Held::Taken));
        // And one that someone holds is taken too.
        std::fs::create_dir_all(&dir).unwrap();
        let Held::Yes(_first) = hold(&dir) else {
            panic!("a free directory was not held");
        };
        assert!(matches!(hold(&dir), Held::Taken));
        let _ = std::fs::remove_dir(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn the_directory_in_the_temporary_directory_must_be_the_users_alone() {
        use std::os::unix::fs::PermissionsExt;
        let parent = crate::testdir::root().join("scratch-shared");
        let base = parent.join(DIR);
        private(true).create(&base).unwrap();
        trusted(&base, None).unwrap();
        trusted(&base, owner(&base)).unwrap();
        // Someone else's, however closed it is.
        let other = owner(&base).unwrap() + 1;
        assert!(trusted(&base, Some(other)).is_err());
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let refused = trusted(&base, None).unwrap_err().to_string();
        assert!(
            refused.contains("not a directory of yours alone"),
            "{refused}"
        );
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        // A link where the directory should be is not followed.
        std::fs::remove_dir(&base).unwrap();
        std::os::unix::fs::symlink(crate::testdir::root(), &base).unwrap();
        assert!(trusted(&base, None).is_err());
        let _ = std::fs::remove_file(&base);
    }
}
