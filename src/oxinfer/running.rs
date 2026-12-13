//! An oxinfer server already running on this machine, for `--local` to use
//! rather than start another: one oxinfer per machine is the point of it
//! (each loads models into the same memory and GPU).
//!
//! oxinfer leaves no file saying where it listens, so [`find`] looks at the
//! user's own processes: an `oxinfer serve` or `oxinfer web`, and the TCP
//! ports it listens on (`/proc` on Linux, `lsof` on macOS). Each port is
//! asked `GET /api/web/info`; the one that answers as oxinfer is the HTTP
//! listener (the cluster's port speaks TLS and answers nothing here).
//!
//! **Its key.** A server started without `--api-key` on loopback lets this
//! machine's requests in as an admin. One with a key (or on the network)
//! needs one: atelier makes itself an admin key the way oxinfer provides for
//! the machine's own user — `oxinfer keys add --local`, which writes the
//! server's key store directly and which the server takes in within
//! seconds — with the server's own program, and keeps it in its state
//! directory (mode 0600) for the next time ([`key_for`]). It never reads the
//! server's `--api-key` from its command line. `oxinfer keys revoke` with
//! the name it says removes the key.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::Value;

/// An `oxinfer serve` / `oxinfer web` of this user.
#[derive(Debug, Clone)]
pub struct Process {
    pub pid: u32,
    /// Its program (to make a key with: the server's own version).
    pub exe: PathBuf,
    pub args: Vec<String>,
    /// The addresses it listens on, as `host:port` to connect to (an
    /// address bound to every interface is reached on loopback).
    pub listening: Vec<String>,
}

impl Process {
    /// Its `--keys-dir`, where it was given one.
    fn keys_dir(&self) -> Option<&str> {
        let i = self.args.iter().position(|a| a == "--keys-dir")?;
        self.args.get(i + 1).map(String::as_str)
    }
}

/// A server found: where it answers and what it said of itself.
#[derive(Debug, Clone)]
pub struct Found {
    pub process: Process,
    /// `http://host:port`.
    pub root: String,
    /// `GET /api/web/info`.
    pub info: Value,
}

/// Whether `args` (after the program) run an oxinfer server.
fn is_server(args: &[String]) -> bool {
    // The subcommand is the first argument that is not an option.
    args.iter()
        .find(|a| !a.starts_with('-'))
        .is_some_and(|a| a == "serve" || a == "web")
}

/// The user's oxinfer servers, with the ports they listen on.
#[cfg(any(target_os = "linux", target_os = "fullrust"))]
pub fn processes() -> Vec<Process> {
    use std::os::unix::fs::MetadataExt;
    let me = own_uid();
    let listening = linux_listening();
    let mut out = Vec::new();
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return out;
    };
    for entry in dir.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let proc = entry.path();
        if std::fs::metadata(&proc).map(|m| m.uid()).ok() != Some(me) {
            continue;
        }
        let Ok(cmdline) = std::fs::read(proc.join("cmdline")) else {
            continue;
        };
        let mut parts = cmdline
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(|p| String::from_utf8_lossy(p).into_owned());
        let Some(program) = parts.next() else {
            continue;
        };
        let exe = std::fs::read_link(proc.join("exe")).unwrap_or_else(|_| program.clone().into());
        let named = |p: &Path| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.trim_end_matches(" (deleted)") == "oxinfer")
        };
        if !named(&exe) && !named(Path::new(&program)) {
            continue;
        }
        let args: Vec<String> = parts.collect();
        if !is_server(&args) {
            continue;
        }
        let inodes = socket_inodes(&proc);
        let ports: Vec<String> = listening
            .iter()
            .filter(|(inode, _)| inodes.contains(inode))
            .map(|(_, addr)| addr.clone())
            .collect();
        out.push(Process {
            pid,
            exe: program_path(&exe, &program),
            args,
            listening: ports,
        });
    }
    out
}

/// This process's user id, from `/proc/self` (no libc needed).
#[cfg(any(target_os = "linux", target_os = "fullrust"))]
fn own_uid() -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .unwrap_or(u32::MAX)
}

/// The program to run: the process's, unless it was replaced since it
/// started (oxinfer updates itself), then the path it was started as.
#[cfg(any(target_os = "linux", target_os = "fullrust"))]
fn program_path(exe: &Path, program: &str) -> PathBuf {
    let text = exe.to_string_lossy();
    match text.strip_suffix(" (deleted)") {
        Some(path) if Path::new(path).is_file() => PathBuf::from(path),
        Some(_) => PathBuf::from(program),
        None => exe.to_path_buf(),
    }
}

/// The socket inodes a process holds.
#[cfg(any(target_os = "linux", target_os = "fullrust"))]
fn socket_inodes(proc: &Path) -> Vec<u64> {
    let Ok(fds) = std::fs::read_dir(proc.join("fd")) else {
        return Vec::new();
    };
    fds.flatten()
        .filter_map(|fd| std::fs::read_link(fd.path()).ok())
        .filter_map(|target| {
            let t = target.to_str()?;
            t.strip_prefix("socket:[")?.strip_suffix(']')?.parse().ok()
        })
        .collect()
}

/// Every listening TCP socket of the machine: its inode and the address to
/// connect to it at.
#[cfg(any(target_os = "linux", target_os = "fullrust"))]
fn linux_listening() -> Vec<(u64, String)> {
    let mut out = Vec::new();
    for (file, v6) in [("/proc/net/tcp", false), ("/proc/net/tcp6", true)] {
        if let Ok(text) = std::fs::read_to_string(file) {
            out.extend(parse_proc_net_tcp(&text, v6));
        }
    }
    out
}

/// The `LISTEN` lines of `/proc/net/tcp` (or `tcp6`): inode and address.
fn parse_proc_net_tcp(text: &str, v6: bool) -> Vec<(u64, String)> {
    text.lines()
        .skip(1)
        .filter_map(|line| {
            let cols: Vec<&str> = line.split_whitespace().collect();
            // 0A: LISTEN.
            if cols.get(3) != Some(&"0A") {
                return None;
            }
            let (addr, port) = cols.get(1)?.split_once(':')?;
            let port = u16::from_str_radix(port, 16).ok()?;
            let inode = cols.get(9)?.parse().ok()?;
            Some((inode, connect_address(addr, v6, port)?))
        })
        .collect()
}

/// Where to connect to a socket bound to `addr` (the kernel's hex form):
/// loopback for one bound to every interface.
fn connect_address(addr: &str, v6: bool, port: u16) -> Option<String> {
    if !v6 {
        let n = u32::from_str_radix(addr, 16).ok()?;
        // Little-endian in the file.
        let ip = std::net::Ipv4Addr::from(n.swap_bytes());
        let ip = if ip.is_unspecified() {
            std::net::Ipv4Addr::LOCALHOST
        } else {
            ip
        };
        return Some(format!("{ip}:{port}"));
    }
    if addr.len() != 32 {
        return None;
    }
    // Four 32-bit words, each little-endian.
    let mut bytes = [0u8; 16];
    for (w, chunk) in addr.as_bytes().chunks(8).enumerate() {
        let word = u32::from_str_radix(std::str::from_utf8(chunk).ok()?, 16).ok()?;
        bytes[w * 4..w * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    let ip = std::net::Ipv6Addr::from(bytes);
    Some(match (ip.is_unspecified(), ip.to_ipv4_mapped()) {
        (true, _) => format!("[::1]:{port}"),
        (false, Some(v4)) if v4.is_unspecified() => format!("127.0.0.1:{port}"),
        (false, Some(v4)) => format!("{v4}:{port}"),
        (false, None) => format!("[{ip}]:{port}"),
    })
}

/// The user's oxinfer servers, with the ports they listen on (`ps` and
/// `lsof`).
#[cfg(target_os = "macos")]
pub fn processes() -> Vec<Process> {
    let run = |cmd: &str, args: &[&str]| {
        std::process::Command::new(cmd)
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let user = std::env::var("USER").unwrap_or_default();
    let Some(ps) = run("ps", &["-U", &user, "-o", "pid=,args="]) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in ps.lines() {
        let line = line.trim();
        let Some((pid, cmd)) = line.split_once(' ') else {
            continue;
        };
        let Ok(pid) = pid.parse::<u32>() else {
            continue;
        };
        let mut words = cmd.split_whitespace().map(str::to_string);
        let Some(program) = words.next() else {
            continue;
        };
        if Path::new(&program).file_name().and_then(|n| n.to_str()) != Some("oxinfer") {
            continue;
        }
        let args: Vec<String> = words.collect();
        if !is_server(&args) {
            continue;
        }
        let pid_s = pid.to_string();
        let listening = run(
            "lsof",
            &["-nP", "-a", "-p", &pid_s, "-iTCP", "-sTCP:LISTEN", "-Fn"],
        )
        .map(|text| parse_lsof(&text))
        .unwrap_or_default();
        out.push(Process {
            pid,
            exe: PathBuf::from(program),
            args,
            listening,
        });
    }
    out
}

/// `lsof -Fn`'s `n` lines: `n*:8080`, `n127.0.0.1:8080`, `n[::1]:8080`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_lsof(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| l.strip_prefix('n'))
        .filter_map(|addr| {
            let (host, port) = addr.rsplit_once(':')?;
            let port: u16 = port.parse().ok()?;
            Some(match host {
                "*" | "0.0.0.0" => format!("127.0.0.1:{port}"),
                "[::]" => format!("[::1]:{port}"),
                h => format!("{h}:{port}"),
            })
        })
        .collect()
}

#[cfg(not(any(target_os = "linux", target_os = "fullrust", target_os = "macos")))]
pub fn processes() -> Vec<Process> {
    Vec::new()
}

/// How long a port gets to answer as oxinfer.
const PROBE: Duration = Duration::from_secs(2);
/// The probes' own connection pool: rsurl keeps a socket's read timeout
/// when it reuses it, and no longer request may get one of these.
const PROBE_POOL: &str = "atelier-oxinfer-probe";

/// `GET http://addr/api/web/info`, when it answers as oxinfer.
fn probe(root: &str) -> Option<Value> {
    let resp = rsurl::Request::new("GET", &format!("{root}/api/web/info"))
        .ok()?
        .connect_timeout(PROBE)
        .read_timeout(Some(PROBE))
        .max_time(PROBE)
        .partition(PROBE_POOL)
        .send()
        .ok()?;
    let info: Value = serde_json::from_slice(&resp.body).ok()?;
    (resp.status == 200 && info["oxinfer"] == true).then_some(info)
}

/// The first oxinfer server of this user that answers, but none listening
/// on `skip` (the coordinator's own, which is used by its own rules). Every
/// port is asked at once: the cluster's, which speaks TLS, may make a
/// plain request wait for its timeout.
pub fn find(skip: Option<u16>) -> Option<Found> {
    let candidates: Vec<(Process, String)> = processes()
        .into_iter()
        .flat_map(|p| {
            let addrs = p.listening.clone();
            addrs.into_iter().map(move |a| (p.clone(), a))
        })
        .filter(|(_, addr)| !skip.is_some_and(|p| addr.ends_with(&format!(":{p}"))))
        .collect();
    let count = candidates.len();
    let (tx, rx) = std::sync::mpsc::channel();
    for (process, addr) in candidates {
        let tx = tx.clone();
        // Left to finish on its own once another port has answered.
        std::thread::spawn(move || {
            let root = format!("http://{addr}");
            let found = probe(&root).map(|info| Found {
                process,
                root,
                info,
            });
            let _ = tx.send(found);
        });
    }
    drop(tx);
    rx.iter().take(count).flatten().next()
}

/// The state file of atelier's keys for servers it found: `{root: key}`.
fn keys_file() -> Option<PathBuf> {
    crate::update::state_file("oxinfer-keys.json")
}

fn stored_key(root: &str) -> Option<String> {
    let text = std::fs::read_to_string(keys_file()?).ok()?;
    let keys: Value = serde_json::from_str(&text).ok()?;
    keys[root].as_str().map(str::to_string)
}

fn store_key(root: &str, key: &str) -> Result<()> {
    let path = keys_file().context("no home directory to keep the key in")?;
    let mut keys: Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}));
    keys[root] = Value::from(key);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unixlike)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(serde_json::to_string_pretty(&keys)?.as_bytes())?;
    }
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// Whether `key` (or none) may manage the server: `GET /v1/keys` is an
/// admin's only.
fn admits(root: &str, key: Option<&str>) -> bool {
    let Ok(mut req) = rsurl::Request::new("GET", &format!("{root}/v1/keys")) else {
        return false;
    };
    req = req
        .connect_timeout(PROBE)
        .read_timeout(Some(PROBE))
        .max_time(PROBE)
        .partition(PROBE_POOL);
    if let Some(key) = key {
        req = req.header("authorization", &format!("Bearer {key}"));
    }
    req.send().is_ok_and(|r| r.status == 200)
}

/// The key atelier uses on `found`: none when the server lets this machine
/// in without one, the one atelier made earlier when it still works, else
/// a new admin key made with `oxinfer keys add --local` (`say` is told).
pub fn key_for(found: &Found, say: &mut dyn FnMut(&str)) -> Result<Option<String>> {
    if admits(&found.root, None) {
        return Ok(None);
    }
    if let Some(key) = stored_key(&found.root)
        && admits(&found.root, Some(&key))
    {
        return Ok(Some(key));
    }
    let name = format!(
        "atelier-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    );
    let mut cmd = std::process::Command::new(&found.process.exe);
    cmd.args(["keys", "add", "--name", &name, "--role", "admin", "--local"]);
    if let Some(dir) = found.process.keys_dir() {
        cmd.args(["--keys-dir", dir]);
    }
    let out = cmd
        .stdin(std::process::Stdio::null())
        .output()
        .with_context(|| format!("running {} keys add", found.process.exe.display()))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let Some(key) = stdout
        .split_whitespace()
        .find(|w| w.starts_with("oxk-"))
        .map(str::to_string)
    else {
        bail!(
            "oxinfer did not make a key: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    };
    // The server reads its store every five seconds, and at once when a
    // key it does not know is shown to it.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !admits(&found.root, Some(&key)) {
        if Instant::now() >= deadline {
            bail!(
                "the oxinfer at {} did not take the key atelier made ({name}); is its key store \
                 another directory?",
                found.root
            );
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    store_key(&found.root, &key)?;
    say(&format!(
        "atelier made itself an admin key on the oxinfer at {} (named {name}; `oxinfer keys \
         revoke {name}` removes it)",
        found.root
    ));
    Ok(Some(key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_is_serve_or_web() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(is_server(&args(&["serve", "--port", "1"])));
        assert!(is_server(&args(&["--quiet", "web"])));
        assert!(!is_server(&args(&["keys", "add"])));
        assert!(!is_server(&args(&["--model", "x", "--download-only"])));
    }

    #[test]
    fn listening_sockets_are_read_from_proc_net() {
        let v4 = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
   0: 0100007F:44C3 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 290422229 1 0 100 0 0 10 0\n\
   1: 00000000:2710 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 42 1 0 100 0 0 10 0\n\
   2: 1900A8C0:2711 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 43 1 0 100 0 0 10 0\n\
   3: 0100007F:1F90 0100007F:9C40 01 00000000:00000000 00:00000000 00000000  1000        0 44 1 0 100 0 0 10 0\n";
        assert_eq!(
            parse_proc_net_tcp(v4, false),
            vec![
                (290422229, "127.0.0.1:17603".to_string()),
                (42, "127.0.0.1:10000".to_string()),
                (43, "192.168.0.25:10001".to_string()),
            ]
        );
        let v6 = "  sl  local_address                         remote_address                        st\n\
   0: 00000000000000000000000000000000:2710 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 50 1\n\
   1: 0000000000000000FFFF00000100007F:2712 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 51 1\n";
        assert_eq!(
            parse_proc_net_tcp(v6, true),
            vec![
                (50, "[::1]:10000".to_string()),
                (51, "127.0.0.1:10002".to_string()),
            ]
        );
    }

    #[test]
    fn lsof_addresses_are_reachable_ones() {
        assert_eq!(
            parse_lsof("p123\nf7\nn*:8080\nf8\nn127.0.0.1:8081\nn[::]:8082\n"),
            vec!["127.0.0.1:8080", "127.0.0.1:8081", "[::1]:8082"]
        );
    }

    /// The server this machine runs, if any: `cargo test running -- --ignored`.
    #[test]
    #[ignore = "looks at this machine's processes"]
    fn finds_a_running_server() {
        let found = find(None);
        eprintln!("{found:#?}");
    }
}
