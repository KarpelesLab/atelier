//! Snapshots contain only the supported component directories. Discover
//! prompts immediately, and keep executable components disabled until the
//! user enables the installed generation.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{agents, commands, skills};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Component {
    Skills,
    Commands,
    Agents,
    ShellCommands,
    Hooks,
    Mcp,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Bundle {
    pub generation: u64,
    pub components: BTreeSet<Component>,
    pub enabled: bool,
}

impl Bundle {
    pub fn has_code(&self) -> bool {
        use Component::*;
        self.components
            .iter()
            .any(|part| matches!(part, ShellCommands | Hooks | Mcp))
    }

    pub fn stage(source: &Path, dest: &Path, generation: u64) -> Result<Self> {
        ensure!(source.is_dir(), "expected a plugin directory");
        let mut remaining = Remaining {
            entries: 2048,
            bytes: 16 << 20,
        };
        for name in ["skills", "commands", "agents", "scripts", "atelier.toml"] {
            let from = source.join(name);
            match from.symlink_metadata() {
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                other => {
                    let kind = other?.file_type();
                    ensure!(
                        if name == "atelier.toml" {
                            kind.is_file()
                        } else {
                            kind.is_dir()
                        },
                        "invalid plugin component {name}, links are not allowed"
                    );
                }
            }
            remaining.copy(&from, &dest.join(name), 0)?;
        }
        let mut components = BTreeSet::new();
        let mut found = skills::Found::default();
        skills::scan(&dest.join("skills"), true, dest, &mut found);
        ensure!(
            found.invalid.is_empty(),
            "invalid plugin skills: {}",
            found.invalid.join(", ")
        );
        if !found.skills.is_empty() {
            components.insert(Component::Skills);
        }
        let mut agents = agents::Found::default();
        agents::scan(
            &dest.join("agents"),
            agents::Source::Global,
            false,
            &mut agents,
        );
        ensure!(
            agents.invalid.is_empty(),
            "invalid plugin agents: {}",
            agents.invalid.join(", ")
        );
        if !agents.agents.is_empty() {
            components.insert(Component::Agents);
        }
        for cmd in commands::definitions(&dest.join("commands")) {
            components.insert(if cmd.runs_shell() {
                Component::ShellCommands
            } else {
                Component::Commands
            });
        }
        let config = super::runtime::read(dest)?;
        if !config.hooks.is_empty() {
            components.insert(Component::Hooks);
        }
        if !config.mcp.is_empty() || !config.mcp_http.is_empty() {
            components.insert(Component::Mcp);
        }
        ensure!(
            !components.is_empty(),
            "no supported components in this plugin"
        );
        Ok(Self {
            generation,
            components,
            enabled: false,
        })
    }
}

struct Remaining {
    entries: usize,
    bytes: u64,
}

impl Remaining {
    fn copy(&mut self, from: &Path, to: &Path, depth: u32) -> Result<()> {
        ensure!(depth <= 12, "plugin exceeds 12 directory levels");
        self.entries = self
            .entries
            .checked_sub(1)
            .context("plugin exceeds 2048 entries")?;
        let kind = from.symlink_metadata()?.file_type();
        if kind.is_dir() {
            fs::create_dir(to)?;
            for entry in fs::read_dir(from)? {
                let entry = entry?;
                self.copy(&entry.path(), &to.join(entry.file_name()), depth + 1)?;
            }
            return Ok(());
        }
        ensure!(
            kind.is_file(),
            "plugin must contain only regular files and directories"
        );
        let file = File::open(from)?;
        let mut out = File::create_new(to)?;
        let n = std::io::copy(&mut (&file).take(self.bytes + 1), &mut out)?;
        self.bytes = self.bytes.checked_sub(n).context("plugin exceeds 16 MiB")?;
        #[cfg(unixlike)]
        {
            use std::os::unix::fs::PermissionsExt;
            let exec = file.metadata()?.permissions().mode() & 0o111 != 0;
            out.set_permissions(fs::Permissions::from_mode(if exec { 0o700 } else { 0o600 }))?;
        }
        Ok(())
    }
}
