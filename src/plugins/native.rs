//! User-installed snapshots from a local marketplace. A successful update
//! publishes a complete new generation and clears executable consent.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Component as PathComponent, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Action;
use super::bundle::{Bundle, Component};
use crate::commands::config_home;

#[derive(Default, Serialize, Deserialize)]
struct Registry {
    markets: BTreeMap<String, Market>,
    // A generation per plugin. Registry rename publishes a whole new
    // installation at once, after copying and validating all its components.
    installed: BTreeMap<String, Installation>,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Installation {
    // Early registries stored only a generation, with skills in its root.
    Legacy(u64),
    Bundle(Bundle),
}

impl Installation {
    fn path(&self, dir: &Path, id: &str) -> PathBuf {
        let generation = match self {
            Self::Legacy(n) => *n,
            Self::Bundle(b) => b.generation,
        };
        dir.join(format!("{id}-{generation}"))
    }
}

#[derive(Serialize, Deserialize)]
struct Market {
    root: PathBuf,
    sources: BTreeMap<String, PathBuf>,
}

pub(super) fn valid_name(s: &str) -> bool {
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
fn installed(user: &Path) -> impl Iterator<Item = (PathBuf, Installation)> {
    let dir = user.join("plugins");
    let registry = if user.is_absolute() {
        load(&dir).unwrap_or_default()
    } else {
        Registry::default()
    };
    registry
        .installed
        .into_iter()
        .filter_map(move |(id, entry)| {
            split(&id).ok()?;
            Some((entry.path(&dir, &id), entry))
        })
}

pub(crate) fn skill_dirs() -> Vec<PathBuf> {
    let Some(dir) = config_home() else {
        return vec![];
    };
    installed(&dir.join("atelier"))
        .filter_map(|(path, entry)| match entry {
            Installation::Legacy(_) => Some(path),
            Installation::Bundle(b) if b.components.contains(&Component::Skills) => {
                Some(path.join("skills"))
            }
            _ => None,
        })
        .collect()
}

pub(crate) fn command_dirs(global: &Path) -> Vec<(PathBuf, bool)> {
    let Some(user) = global.parent() else {
        return vec![];
    };
    installed(user)
        .filter_map(|(path, entry)| {
            let Installation::Bundle(b) = entry else {
                return None;
            };
            (b.components.contains(&Component::Commands)
                || (b.enabled && b.components.contains(&Component::ShellCommands)))
            .then(|| (path.join("commands"), b.enabled))
        })
        .collect()
}

pub(crate) fn agent_dirs(global: &Path) -> Vec<PathBuf> {
    let Some(user) = global.parent() else {
        return vec![];
    };
    installed(user)
        .filter_map(|(path, entry)| {
            let Installation::Bundle(b) = entry else {
                return None;
            };
            b.components
                .contains(&Component::Agents)
                .then(|| path.join("agents"))
        })
        .collect()
}

pub(super) fn enabled_dirs(user: &Path) -> Vec<PathBuf> {
    installed(user)
        .filter_map(|(path, entry)| {
            let Installation::Bundle(b) = entry else {
                return None;
            };
            (b.enabled
                && (b.components.contains(&Component::Hooks)
                    || b.components.contains(&Component::Mcp)))
            .then_some(path)
        })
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
            PathComponent::CurDir => continue,
            PathComponent::Normal(name) => here.push(name),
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
                .all(|c| matches!(c, PathComponent::Normal(_) | PathComponent::CurDir)),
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

fn show(dir: &Path, registry: &Registry, action: Action<'_>, json: bool) {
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
        let details: BTreeMap<_, _> = registry
            .installed
            .iter()
            .map(|(id, entry)| {
                let path = entry.path(dir, id);
                let data = match entry {
                    Installation::Legacy(_) => json!({"path":path, "components":["skills"]}),
                    Installation::Bundle(b) => {
                        json!({"path": path, "components": b.components, "code_enabled": b.enabled})
                    }
                };
                (id, data)
            })
            .collect();
        println!(
            "{}",
            json!({"installed": installed, "available": available, "details": details})
        );
    } else if installed.is_empty() {
        println!("No Atelier plugins installed");
    } else {
        for name in installed {
            match &registry.installed[name] {
                Installation::Bundle(b) if b.has_code() => {
                    let state = if b.enabled { "enabled" } else { "disabled" };
                    let path = registry.installed[name].path(dir, name);
                    println!("{name}  code {state}  {}", path.display());
                }
                _ => println!("{name}"),
            }
        }
    }
}

pub(super) fn run(action: Action<'_>, json: bool) -> Result<u8> {
    use Action::*;
    let dir = base()?;
    if matches!(action, List { .. } | Markets) {
        show(&dir, &load(&dir)?, action, json);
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
            Enable(id) | Disable(id) => {
                split(id)?;
                let entry = registry
                    .installed
                    .get_mut(id)
                    .context("unknown installed plugin")?;
                let path = entry.path(&dir, id);
                let Installation::Bundle(bundle) = entry else {
                    bail!("{id} has no executable components")
                };
                ensure!(bundle.has_code(), "{id} has no executable components");
                if action == Enable(id) {
                    ensure!(path.is_dir(), "missing installed plugin");
                    super::runtime::read(&path)?;
                    bundle.enabled = true;
                    format!("Enabled code in {id} for this installation")
                } else {
                    bundle.enabled = false;
                    format!("Disabled code in {id}")
                }
            }
            Install(id) | Update(id) | Remove(id) => {
                let (name, market) = split(id)?;
                if let Some(previous) = registry.installed.remove(id) {
                    ensure!(action != Install(id), "{id} is installed, use update");
                    obsolete = Some(previous.path(&dir, id));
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
                    let mut builder = fs::DirBuilder::new();
                    #[cfg(unixlike)]
                    {
                        use std::os::unix::fs::DirBuilderExt;
                        builder.mode(0o700);
                    }
                    builder.create(&dest)?;
                    added = Some(dest.clone());
                    let relative = source
                        .sources
                        .get(name)
                        .context("unknown plugin in this marketplace")?;
                    let path = confined(&source.root, relative)?;
                    let bundle = Bundle::stage(&path, &dest, generation)
                        .with_context(|| format!("installing {id}"))?;
                    let message = if bundle.has_code() {
                        format!(
                            "Installed {id} with code disabled. Review {} before running atelier plugin --backend atelier enable {id}",
                            dest.display()
                        )
                    } else {
                        format!("Installed {id}")
                    };
                    registry
                        .installed
                        .insert(id.to_owned(), Installation::Bundle(bundle));
                    message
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
