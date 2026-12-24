//! Self-update from GitHub releases.
//!
//! Official builds — made by the release workflow, which sets
//! `ATELIER_RELEASE_TARGET` at compile time to the release platform —
//! check the repository's latest release at most once a day, in the
//! background, at startup. A newer release's binary for this target
//! (`atelier-<arch>-linux.gz`) is downloaded, checked against the release's
//! `SHA256SUMS`, decompressed, test-run (`--version`), and swapped in for
//! the running executable with an atomic
//! rename; it takes effect on the next launch, and the interface says so
//! ([`take_notice`]). `atelier update` does the same on demand.
//!
//! Builds from source never update themselves (there's no asset to update
//! from, and replacing a dev build with a release would surprise). Set
//! `ATELIER_NO_UPDATE=1` to turn the background check off.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde_json::Value;

/// Where releases are published.
const REPO: &str = "KarpelesLab/atelier";
/// GitHub's API, unless `ATELIER_UPDATE_API` points elsewhere (a mirror, or
/// a test server).
const DEFAULT_API: &str = "https://api.github.com";
/// This build's release target (e.g. `x86_64-linux`), set
/// by the release workflow; `None` for builds from source.
const TARGET: Option<&str> = option_env!("ATELIER_RELEASE_TARGET");
/// The version this binary is.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Minimum time between background checks.
const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
/// Checksums file published with each release.
const SUMS_ASSET: &str = "SHA256SUMS";
/// The most a release binary may decompress to; a download claiming more
/// is refused rather than unpacked.
const MAX_BINARY: u64 = 512 * 1024 * 1024;

/// A message for the user from the background check, picked up by the
/// interface.
static NOTICE: Mutex<Option<String>> = Mutex::new(None);

/// The program this process runs, as it was on disk when the process
/// started: where, and which file that was.
#[cfg_attr(not(tui), allow(dead_code))]
struct Started {
    path: PathBuf,
    file: Identity,
}

/// What tells one file at a path from the one that replaced it: where the
/// system has them, the device and the inode — a rename over the path is a
/// new one — and always the size and the time it was last written.
#[derive(Clone, PartialEq, Eq)]
struct Identity {
    place: (u64, u64),
    len: u64,
    modified: Option<SystemTime>,
}

impl Identity {
    fn of(path: &Path) -> Option<Identity> {
        let meta = std::fs::metadata(path).ok()?;
        #[cfg(unixlike)]
        let place = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino())
        };
        #[cfg(not(unixlike))]
        let place = (0, 0);
        Some(Identity {
            place,
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

static STARTED: std::sync::OnceLock<Option<Started>> = std::sync::OnceLock::new();

/// What [`replaced`] has seen at the program's path so far.
#[cfg_attr(not(tui), allow(dead_code))]
struct Seen {
    /// The file found there at the last look, when it was not the one
    /// that was started.
    last: Option<Identity>,
    /// The one that has been told of.
    told: Option<Identity>,
}

#[cfg_attr(not(tui), allow(dead_code))]
impl Seen {
    /// One more look found `now` where `started` was: whether that is news
    /// to tell. Each file that turns up there is news once, and only when
    /// two looks in a row found it: one that is still being written is not
    /// one to describe, or to run.
    fn news(&mut self, started: &Identity, now: Identity) -> bool {
        if now == *started {
            *self = Seen {
                last: None,
                told: None,
            };
            return false;
        }
        if self.told.as_ref() == Some(&now) {
            return false;
        }
        if self.last.as_ref() != Some(&now) {
            self.last = Some(now);
            return false;
        }
        self.told = Some(now);
        true
    }
}

#[cfg_attr(not(tui), allow(dead_code))]
static SEEN: Mutex<Seen> = Mutex::new(Seen {
    last: None,
    told: None,
});

/// An interface of this process watches the program's file itself
/// ([`replaced`]), and says what it finds better than the background check
/// can.
static WATCHED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Remember which program this process is, as the process starts: before
/// anything can have replaced the file.
pub fn note_started() {
    STARTED.get_or_init(|| {
        let path = std::env::current_exe().ok()?;
        let file = Identity::of(&path)?;
        Some(Started { path, file })
    });
}

/// Where the program this process runs was started from: what is there now
/// is the installed atelier, which may be a newer one.
#[cfg_attr(not(tui), allow(dead_code))]
pub(crate) fn started_exe() -> Option<PathBuf> {
    Some(STARTED.get()?.as_ref()?.path.clone())
}

/// Whether the program on disk is no longer the one this process runs —
/// atelier was updated, by itself or by hand, while the session went on:
/// what it is now, in words, for a notice. `Some` once for each file that
/// turns up there (see [`Seen::news`]).
#[cfg_attr(not(tui), allow(dead_code))]
pub(crate) fn replaced() -> Option<String> {
    WATCHED.store(true, std::sync::atomic::Ordering::Relaxed);
    let started = STARTED.get()?.as_ref()?;
    let now = Identity::of(&started.path)?;
    if !SEEN.lock().ok()?.news(&started.file, now) {
        return None;
    }
    Some(match version_of(&started.path) {
        Some(version) if version != VERSION => {
            format!("atelier {version} is installed, and this session runs {VERSION}")
        }
        Some(_) => format!(
            "another build of atelier {VERSION} has been installed since this session started"
        ),
        None => "the atelier program on disk has changed since this session started".to_string(),
    })
}

/// The version the program at `path` says it is (`--version`).
#[cfg_attr(not(tui), allow(dead_code))]
fn version_of(path: &Path) -> Option<String> {
    let out = std::process::Command::new(path)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let said = String::from_utf8_lossy(&out.stdout);
    let mut words = said.split_whitespace();
    (out.status.success() && words.next() == Some("atelier"))
        .then(|| words.next().map(str::to_string))
        .flatten()
}

/// `atelier --version` text.
pub fn version_line() -> String {
    match TARGET {
        Some(t) => format!("atelier {VERSION} ({t})"),
        None => format!("atelier {VERSION} (built from source)"),
    }
}

/// The background check's message, if it has one (once).
pub fn take_notice() -> Option<String> {
    NOTICE.lock().ok()?.take()
}

/// Leave a message for the interface to pick up with [`take_notice`],
/// after any already waiting: the local model's program
/// ([`crate::local`]) updates itself in the background too.
pub(crate) fn set_notice(text: String) {
    if let Ok(mut slot) = NOTICE.lock() {
        *slot = Some(match slot.take() {
            Some(before) => format!("{before}\n{text}"),
            None => text,
        });
    }
}

/// Whether the user has turned updates off: `ATELIER_NO_UPDATE` set to
/// anything but empty or `0`.
pub(crate) fn turned_off() -> bool {
    std::env::var_os("ATELIER_NO_UPDATE").is_some_and(|v| !v.is_empty() && v != "0")
}

/// Start the daily background check, if this build updates itself and the
/// user hasn't turned it off. Never blocks; failures stay quiet (a network
/// hiccup isn't worth interrupting anyone for).
pub fn spawn_background_check() {
    let Some(target) = TARGET else {
        return;
    };
    if turned_off() {
        return;
    }
    std::thread::spawn(move || {
        let stamp = stamp_path();
        if let Some(p) = &stamp
            && !due(p, SystemTime::now())
        {
            return;
        }
        let outcome = check_and_install(target);
        if let Some(p) = &stamp {
            let _ = record_check(p, SystemTime::now());
        }
        let notice = match outcome {
            // (An interface that watches the program's file says so
            // itself, with how to restart: see `replaced`.)
            Ok(Outcome::Installed { .. }) if WATCHED.load(std::sync::atomic::Ordering::Relaxed) => {
                None
            }
            Ok(Outcome::Installed { to, .. }) => Some(format!(
                "atelier {to} installed — restart atelier to use it"
            )),
            Ok(Outcome::NotWritable { version, path }) => Some(format!(
                "atelier {version} is available, but {} isn't writable; run `atelier update` \
                 with permission to replace it",
                path.display()
            )),
            Ok(Outcome::UpToDate { .. }) | Err(_) => None,
        };
        if let Some(n) = notice {
            set_notice(n);
        }
    });
}

/// `atelier update`: check now and install if there's something newer.
pub fn run_command() -> Result<()> {
    let Some(target) = TARGET else {
        bail!(
            "this atelier was built from source ({VERSION}), so it doesn't update itself; \
             update the checkout and rebuild instead"
        );
    };
    match check_and_install(target)? {
        Outcome::UpToDate { latest } => {
            println!("atelier {VERSION} is up to date (latest release: {latest})");
        }
        Outcome::Installed { from, to, path } => {
            println!("updated atelier {from} → {to} ({})", path.display());
        }
        Outcome::NotWritable { version, path } => bail!(
            "atelier {version} is available, but {} isn't writable (try again with \
             permission to replace it)",
            path.display()
        ),
    }
    if let Some(p) = stamp_path() {
        let _ = record_check(&p, SystemTime::now());
    }
    Ok(())
}

enum Outcome {
    UpToDate {
        latest: String,
    },
    Installed {
        from: &'static str,
        to: String,
        path: PathBuf,
    },
    NotWritable {
        version: String,
        path: PathBuf,
    },
}

fn check_and_install(target: &str) -> Result<Outcome> {
    let api = std::env::var("ATELIER_UPDATE_API")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_API.to_string());
    let release = get(&format!(
        "{}/repos/{REPO}/releases/latest",
        api.trim_end_matches('/')
    ))
    .context("checking the latest release")?;
    let release: Value = serde_json::from_slice(&release).context("parsing the release")?;
    let tag = release["tag_name"]
        .as_str()
        .context("release has no tag")?
        .to_string();
    let latest =
        parse_version(&tag).with_context(|| format!("unrecognized release tag {tag:?}"))?;
    let current = parse_version(VERSION).context("unrecognized own version")?;
    if latest <= current {
        return Ok(Outcome::UpToDate { latest: tag });
    }

    let asset_name = asset_name(target);
    let url_of = |name: &str| {
        release["assets"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|a| a["name"] == name)
            .and_then(|a| a["browser_download_url"].as_str())
            .map(str::to_owned)
            .with_context(|| format!("release {tag} has no {name}"))
    };
    let sums = String::from_utf8(get(&url_of(SUMS_ASSET)?)?).context("reading checksums")?;
    let expected = checksum_for(&sums, &asset_name)
        .with_context(|| format!("{SUMS_ASSET} of {tag} doesn't list {asset_name}"))?;
    // The checksum covers the download as published, so nothing unverified
    // reaches the decompressor.
    let download = get(&url_of(&asset_name)?).context("downloading the new binary")?;
    let actual = hex(&purecrypto::hash::sha256(&download));
    if actual != expected {
        bail!("checksum mismatch for {asset_name} of {tag}; not installing it");
    }
    let binary = gunzip(&download).with_context(|| format!("decompressing {asset_name}"))?;

    let exe = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .context("locating the running executable")?;
    let version = tag.trim_start_matches('v').to_string();
    match install(&exe, &binary)? {
        true => Ok(Outcome::Installed {
            from: VERSION,
            to: version,
            path: exe,
        }),
        false => Ok(Outcome::NotWritable { version, path: exe }),
    }
}

/// The release asset holding the binary for `target`: gzip-compressed.
fn asset_name(target: &str) -> String {
    format!("atelier-{target}.gz")
}

/// Decompress a gzip file (its CRC is checked).
fn gunzip(data: &[u8]) -> Result<Vec<u8>> {
    compcol::vec::decompress_to_vec_capped::<compcol::gzip::Gzip>(data, MAX_BINARY)
        .map_err(|e| anyhow::anyhow!("{e}"))
}

/// Put `binary` in place of `exe`: write it next to it, check it runs, then
/// rename over (atomic, and harmless to the running process, which keeps
/// its open copy). `Ok(false)` when the directory isn't writable.
fn install(exe: &Path, binary: &[u8]) -> Result<bool> {
    let dir = exe.parent().context("executable has no directory")?;
    let name = exe.file_name().context("executable has no name")?;
    let tmp = dir.join(format!(
        ".{}.update-{}",
        name.to_string_lossy(),
        std::process::id()
    ));
    match std::fs::write(&tmp, binary) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return Ok(false),
        Err(e) => return Err(e).with_context(|| format!("writing {}", tmp.display())),
    }
    let result = (|| {
        #[cfg(unixlike)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        }
        // It must at least start on this machine before it replaces us.
        let out = std::process::Command::new(&tmp)
            .arg("--version")
            .env("ATELIER_NO_UPDATE", "1")
            .output()
            .context("running the new binary")?;
        if !out.status.success() || !String::from_utf8_lossy(&out.stdout).starts_with("atelier ") {
            bail!("the downloaded binary doesn't run here");
        }
        std::fs::rename(&tmp, exe).with_context(|| format!("replacing {}", exe.display()))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map(|()| true)
}

/// GET a URL (following GitHub's redirects to its asset storage).
fn get(url: &str) -> Result<Vec<u8>> {
    let resp = rsurl::Request::new("GET", url)
        .with_context(|| format!("building request for {url}"))?
        .header("user-agent", &format!("atelier/{VERSION}"))
        .header(
            "accept",
            "application/vnd.github+json, application/octet-stream",
        )
        .follow_redirects(true)
        .connect_timeout(Duration::from_secs(15))
        .max_time(Duration::from_secs(300))
        .send()
        .with_context(|| format!("fetching {url}"))?;
    if !(200..300).contains(&resp.status) {
        bail!("{url}: HTTP {}", resp.status);
    }
    Ok(resp.body)
}

/// `v1.2.3` / `1.2.3` → (1, 2, 3). Pre-releases (`-rc1` …) aren't offered.
pub(crate) fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let mut parts = s.strip_prefix('v').unwrap_or(s).split('.');
    let mut next = || parts.next()?.parse::<u64>().ok();
    let v = (next()?, next()?, next()?);
    parts.next().is_none().then_some(v)
}

/// The expected hex digest of `name` in `sha256sum` output.
fn checksum_for(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let (hash, file) = l.split_once(char::is_whitespace)?;
        // `sha256sum` marks binary mode with a leading `*`.
        let file = file.trim_start().trim_start_matches('*');
        (file == name).then(|| hash.to_ascii_lowercase())
    })
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Where the time of the last check is kept.
fn stamp_path() -> Option<PathBuf> {
    state_file("last-update-check")
}

/// `name` in atelier's state directory: `$XDG_STATE_HOME/atelier/`
/// (default `~/.local/state/atelier/`). `None` when there's no home.
pub(crate) fn state_file(name: &str) -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(base.join("atelier").join(name))
}

/// Whether a check is due: the stamp is missing, unreadable, older than
/// [`CHECK_INTERVAL`], or in the future (a clock that jumped back).
pub(crate) fn due(stamp: &Path, now: SystemTime) -> bool {
    let Some(last) = std::fs::read_to_string(stamp)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
    else {
        return true;
    };
    let now = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    last > now || now - last >= CHECK_INTERVAL.as_secs()
}

pub(crate) fn record_check(stamp: &Path, now: SystemTime) -> Result<()> {
    if let Some(dir) = stamp.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let secs = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    std::fs::write(stamp, secs.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A program that replaced the one a session runs is news once, and
    /// only when it has been there for two looks: not while it is being
    /// written, not again at every look, and again when yet another takes
    /// its place — or the first one comes back and goes again.
    #[test]
    fn a_program_that_replaced_the_running_one_is_news_once() {
        let file = |inode: u64, len: u64| Identity {
            place: (1, inode),
            len,
            modified: None,
        };
        let started = file(10, 500);
        let mut seen = Seen {
            last: None,
            told: None,
        };
        assert!(!seen.news(&started, started.clone()));
        // Written in place: it grows between two looks.
        assert!(!seen.news(&started, file(11, 100)));
        assert!(!seen.news(&started, file(11, 480)));
        assert!(seen.news(&started, file(11, 480)));
        assert!(!seen.news(&started, file(11, 480)));
        // Another one, renamed into place.
        assert!(!seen.news(&started, file(12, 520)));
        assert!(seen.news(&started, file(12, 520)));
        assert!(!seen.news(&started, file(12, 520)));
        // The first one again, then the second again.
        assert!(!seen.news(&started, started.clone()));
        assert!(!seen.news(&started, file(12, 520)));
        assert!(seen.news(&started, file(12, 520)));
    }

    /// What `--version` says is read as `atelier <version> …`, and
    /// anything else is no version.
    #[test]
    fn the_installed_program_is_asked_its_version() {
        let dir = crate::testdir::root().join(format!("atelier-version-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = |name: &str, body: &str| {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let said = [
            (
                script("new", "echo 'atelier 9.8.7 (x86_64-linux)'"),
                Some("9.8.7"),
            ),
            (script("other", "echo 'something else 1.0'"), None),
            (script("failing", "echo 'atelier 1.0.0'; exit 3"), None),
            (dir.join("missing"), None),
        ]
        .map(|(path, want)| (version_of(&path), want.map(str::to_string)));
        let _ = std::fs::remove_dir_all(&dir);
        for (got, want) in said {
            assert_eq!(got, want);
        }
    }

    #[test]
    fn versions() {
        assert_eq!(parse_version("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_version("0.10.0"), Some((0, 10, 0)));
        assert!(parse_version("v0.10.0") > parse_version("v0.9.9"));
        assert_eq!(parse_version("v1.2.3-rc1"), None);
        assert_eq!(parse_version("v1.2"), None);
        assert_eq!(parse_version("v1.2.3.4"), None);
        assert!(parse_version(VERSION).is_some());
    }

    #[test]
    fn checksums() {
        let sums = "AB12  atelier-x86_64-linux.gz\n\
                    cd34 *atelier-aarch64-linux.gz\n";
        assert_eq!(
            checksum_for(sums, &asset_name("x86_64-linux")).as_deref(),
            Some("ab12")
        );
        assert_eq!(
            checksum_for(sums, &asset_name("aarch64-linux")).as_deref(),
            Some("cd34")
        );
        // The binary's own name isn't an asset any more.
        assert_eq!(checksum_for(sums, "atelier-aarch64-linux"), None);
        assert_eq!(checksum_for(sums, "atelier-other"), None);
        assert_eq!(hex(&purecrypto::hash::sha256(b"abc"))[..8], *"ba7816bf");
    }

    /// What `gzip -9` makes of a file is read back whole; damage and
    /// oversized claims are refused.
    #[test]
    fn gunzip_reads_what_gzip_writes() {
        let dir = crate::testdir::root().join(format!("atelier-gunzip-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let plain = dir.join("atelier-test");
        let content: Vec<u8> = (0..200_000u32)
            .flat_map(|i| (i / 7).to_le_bytes())
            .collect();
        std::fs::write(&plain, &content).unwrap();
        let ran = std::process::Command::new("gzip")
            .args(["-9", "-k"])
            .arg(&plain)
            .status();
        if !ran.is_ok_and(|s| s.success()) {
            eprintln!("skipping: no gzip here");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let mut gz = std::fs::read(dir.join("atelier-test.gz")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(gz.len() < content.len());
        assert_eq!(gunzip(&gz).unwrap(), content);

        assert!(gunzip(&gz[..gz.len() / 2]).is_err()); // cut short
        assert!(gunzip(b"not gzip at all").is_err());
        let mid = gz.len() / 2;
        gz[mid] ^= 0xff; // damaged
        assert!(gunzip(&gz).is_err());
    }

    #[test]
    fn check_throttle() {
        let dir = crate::testdir::root().join(format!("atelier-update-{}", std::process::id()));
        let stamp = dir.join("last-update-check");
        let t0 = UNIX_EPOCH + Duration::from_secs(1_000_000);
        assert!(due(&stamp, t0)); // never checked
        record_check(&stamp, t0).unwrap();
        assert!(!due(&stamp, t0 + Duration::from_secs(3600)));
        assert!(due(&stamp, t0 + CHECK_INTERVAL));
        assert!(due(&stamp, t0 - Duration::from_secs(60))); // clock went back
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_swaps_in_a_working_binary_only() {
        let dir = crate::testdir::root().join(format!("atelier-install-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("atelier");
        std::fs::write(&exe, "old").unwrap();

        // Doesn't run: refused, old binary left alone, no temp file left.
        assert!(install(&exe, b"#!/bin/sh\nexit 1\n").is_err());
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "old");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

        // Runs and says it's atelier: installed.
        let new = b"#!/bin/sh\necho atelier 9.9.9\n";
        assert!(install(&exe, new).unwrap());
        assert_eq!(std::fs::read(&exe).unwrap(), new);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
