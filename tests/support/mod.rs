use std::fs::DirBuilder;
use std::io::ErrorKind;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

pub mod tmp;

/// Claim a private home for a CLI fixture, in this test process's directory
/// ([`tmp::root`], which goes when the process does). Parallel tests can
/// share a clock tick.
pub fn home(kind: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = tmp::root().join(format!("{kind}-{n}"));
        match DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return path,
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => panic!("could not create {}: {err}", path.display()),
        }
    }
}
