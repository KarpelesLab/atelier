//! User-installed skill bundles. Marketplace refresh reads a local index,
//! installation copies its selected skills, and only that copy is advertised.
//! No live links to a checkout, commands, hooks or implicit server launches.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Action;
use crate::{commands::config_home, skills};

#[derive(Default, Serialize, Deserialize)]
struct Registry {
    markets: BTreeMap<String, Market>,
    // A generation per plugin. Registry rename publishes a whole new
    // installation at once, after copying and validating all its skills.
    installed: BTreeMap<String, u64>,
}

#[derive(Serialize, Deserialize)]
struct Market {
    root: PathBuf,
    sources: BTreeMap<String, PathBuf>,
}

fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 80
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && !s.starts_with('.')
}

fn split(id: &str) -> Result<(&str, &str)> {
    id.split_once('@')
        .filter(|(plugin, market)| valid_name(plugin) && valid_name(market))
        .context("expected a plugin ID of the form NAME@MARKET")
}

fn base() -> Result<PathBuf> {
    Ok(config_home()
        .context("set HOME or XDG_CONFIG_HOME for plugin storage")?
        .join("atelier/plugins"))
}

fn load(dir: &Path) -> Result<Registry> {
    let path = dir.join("registry.json");
    match fs::read(&path) {
        Ok(data) => {
            serde_json::from_slice(&data).with_context(|| format!("reading {}", path.display()))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Registry::default()),
        Err(e) => Err(e.into()),
    }
}

/// Invalid entries in a hand-edited registry must not introduce arbitrary paths.
pub(crate) fn skill_dirs() -> Vec<PathBuf> {
    let Ok(dir) = base() else { return vec![] };
    load(&dir)
        .unwrap_or_default()
        .installed
        .into_iter()
        .filter(|(id, _)| split(id).is_ok())
        .map(|(id, generation)| dir.join(format!("{id}-{generation}")))
        .collect()
}

// Resolve each relative component inside the catalog. Refuse symlinks at
// any level, including the plugin's top-level skills directory.
fn confined(root: &Path, path: &Path) -> Result<PathBuf> {
    ensure!(
        root.canonicalize()? == root,
        "marketplace directory changed"
    );
    let mut here = root.to_owned();
    for part in path.components() {
        match part {
            Component::CurDir => continue,
            Component::Normal(name) => here.push(name),
            _ => bail!("expected a path inside the marketplace"),
        }
        ensure!(
            !here.symlink_metadata()?.is_symlink(),
            "links are not allowed in marketplace paths"
        );
    }
    Ok(here)
}

fn catalog(root: &Path) -> Result<(String, Market)> {
    let root = root.canonicalize()?;
    let file = [
        "marketplace.json",
        ".agents/plugins/marketplace.json",
        ".claude-plugin/marketplace.json",
    ]
    .into_iter()
    .find(|p| root.join(p).is_file())
    .context("missing marketplace.json in marketplace directory")?;
    let file = confined(&root, Path::new(file))?;
    ensure!(
        file.metadata()?.len() <= 4 << 20,
        "marketplace index exceeds 4 MiB"
    );
    let data: Value = serde_json::from_reader(File::open(file)?)?;
    let name = data["name"]
        .as_str()
        .filter(|s| valid_name(s))
        .context("invalid marketplace name")?;
    let mut sources = BTreeMap::new();
    for plugin in data["plugins"]
        .as_array()
        .context("expected a plugins array")?
    {
        let key = plugin["name"]
            .as_str()
            .filter(|s| valid_name(s))
            .context("invalid plugin name")?;
        let source = &plugin["source"];
        let relative = if source["source"] == "local" {
            source["path"].as_str()
        } else {
            source.as_str().filter(|s| s.starts_with("./"))
        };
        // Ignore remote and executable sources in mixed catalogs.
        let Some(relative) = relative else { continue };
        let path = PathBuf::from(relative);
        ensure!(
            path.components()
                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
            "path outside the marketplace for {key}"
        );
        ensure!(
            sources.insert(key.to_owned(), path).is_none(),
            "duplicate plugin {key}"
        );
    }
    ensure!(!sources.is_empty(), "marketplace has no local plugins");
    Ok((name.to_owned(), Market { root, sources }))
}

struct Remaining {
    entries: usize,
    bytes: u64,
}

impl Remaining {
    fn copy(&mut self, from: &Path, to: &Path, depth: u32) -> Result<()> {
        ensure!(depth <= 12, "plugin exceeds 12 directory levels");
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let dest = to.join(entry.file_name());
            self.entries = self
                .entries
                .checked_sub(1)
                .context("plugin exceeds 2048 entries")?;
            if kind.is_dir() {
                fs::create_dir(&dest)?;
                self.copy(&entry.path(), &dest, depth + 1)?;
            } else {
                ensure!(
                    kind.is_file(),
                    "plugin skills must contain only regular files and directories"
                );
                let file = File::open(entry.path())?;
                let mut out = File::create_new(&dest)?;
                let n = std::io::copy(&mut (&file).take(self.bytes + 1), &mut out)?;
                self.bytes = self.bytes.checked_sub(n).context("plugin exceeds 16 MiB")?;
                #[cfg(unixlike)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let exec = file.metadata()?.permissions().mode() & 0o111 != 0;
                    out.set_permissions(fs::Permissions::from_mode(if exec {
                        0o700
                    } else {
                        0o600
                    }))?;
                }
            }
        }
        Ok(())
    }
}

fn stage(market: &Market, name: &str, dest: &Path) -> Result<()> {
    let path = market
        .sources
        .get(name)
        .context("unknown plugin in this marketplace")?;
    let source = confined(&market.root, &path.join("skills"))?;
    let mut remaining = Remaining {
        entries: 2048,
        bytes: 16 << 20,
    };
    remaining.copy(&source, dest, 0)?;
    let mut found = skills::Found::default();
    skills::scan(dest, true, dest, &mut found);
    ensure!(
        found.invalid.is_empty(),
        "invalid plugin skills: {}",
        found.invalid.join(", ")
    );
    ensure!(!found.skills.is_empty(), "no skills found in this plugin");
    Ok(())
}

fn show(registry: &Registry, action: Action<'_>, json: bool) {
    if action == Action::Markets {
        let markets: BTreeMap<_, _> = registry
            .markets
            .iter()
            .map(|(key, m)| (key, &m.root))
            .collect();
        if json {
            println!("{}", json!(markets));
        } else {
            for (name, root) in markets {
                println!("{name}  {}", root.display());
            }
        }
        return;
    }
    let mut available = Vec::new();
    if matches!(action, Action::List { available: true }) {
        for (name, market) in &registry.markets {
            available.extend(
                market
                    .sources
                    .keys()
                    .map(|plugin| format!("{plugin}@{name}"))
                    .filter(|id| !registry.installed.contains_key(id)),
            );
        }
    }
    let installed: Vec<_> = registry.installed.keys().collect();
    if json {
        println!(
            "{}",
            json!({"installed": installed, "available": available})
        );
    } else if installed.is_empty() {
        println!("No Atelier plugins installed");
    } else {
        for name in installed {
            println!("{name}");
        }
    }
}

pub(super) fn run(action: Action<'_>, json: bool) -> Result<u8> {
    use Action::*;
    let dir = base()?;
    if matches!(action, List { .. } | Markets) {
        show(&load(&dir)?, action, json);
        return Ok(0);
    }
    fs::create_dir_all(&dir)?;
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("registry.lock"))?;
    lock.try_lock().context("locking the plugin registry")?;
    let mut registry = load(&dir)?;
    let mut added = None;
    let mut obsolete = None;
    let result = (|| -> Result<String> {
        let message = match action {
            AddMarket(src) => {
                let (name, market) = catalog(Path::new(src))?;
                ensure!(
                    !registry.markets.contains_key(&name),
                    "marketplace {name} is already registered"
                );
                registry.markets.insert(name.clone(), market);
                format!("Registered {name}")
            }
            RemoveMarket(name) => {
                registry
                    .markets
                    .remove(name)
                    .context("unknown marketplace")?;
                format!("Unregistered {name}")
            }
            UpdateMarket(selected) => {
                if let Some(name) = selected {
                    ensure!(
                        registry.markets.contains_key(name),
                        "unknown marketplace {name}"
                    );
                }
                for (key, market) in &mut registry.markets {
                    if selected.is_none_or(|name| key == name) {
                        let (name, refreshed) = catalog(&market.root)?;
                        ensure!(key == &name, "marketplace {key} changed name");
                        *market = refreshed;
                    }
                }
                "Refreshed marketplace index".to_string()
            }
            Install(id) | Update(id) | Remove(id) => {
                let (name, market) = split(id)?;
                if let Some(previous) = registry.installed.remove(id) {
                    ensure!(action != Install(id), "{id} is installed, use update");
                    obsolete = Some(dir.join(format!("{id}-{previous}")));
                } else {
                    ensure!(action == Install(id), "{id} is not installed");
                }
                if action == Remove(id) {
                    format!("Removed {id}")
                } else {
                    let source = registry
                        .markets
                        .get(market)
                        .context("unknown marketplace")?;
                    let generation =
                        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as u64;
                    let dest = dir.join(format!("{id}-{generation}"));
                    fs::create_dir(&dest)?;
                    added = Some(dest.clone());
                    stage(source, name, &dest).with_context(|| format!("installing {id}"))?;
                    registry.installed.insert(id.to_owned(), generation);
                    format!("Installed {id}")
                }
            }
            Markets | List { .. } => unreachable!(),
        };
        let temp = dir.join("registry.tmp");
        fs::write(&temp, serde_json::to_vec_pretty(&registry)?)?;
        fs::rename(temp, dir.join("registry.json"))?;
        Ok(message)
    })();
    if let Some(unused) = if result.is_ok() { obsolete } else { added }
        && let Err(e) = fs::remove_dir_all(&unused)
    {
        eprintln!("warning: could not remove {}: {e}", unused.display());
    }
    let message = result?;
    if json {
        println!("{}", json!({"message":message}));
    } else {
        println!("{message}");
    }
    Ok(0)
}
