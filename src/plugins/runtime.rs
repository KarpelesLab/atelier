//! Executable native components are a runtime layer of their own. They
//! never enter the user or project settings that Atelier writes back.

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use crate::commands::config_home;
use crate::settings::{HookConfig, HttpServerConfig, McpServerConfig, Settings};

use super::native;

/// Decode only the sections a plugin is allowed to provide. In particular
/// a plugin cannot bring its own permission grants or model endpoints.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Components {
    #[serde(default)]
    pub hooks: Vec<HookConfig>,
    #[serde(default)]
    pub mcp: Vec<McpServerConfig>,
    #[serde(default)]
    pub mcp_http: Vec<HttpServerConfig>,
}

pub(super) fn read(root: &Path) -> Result<Components> {
    let file = root.join("atelier.toml");
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Components::default()),
        Err(e) => return Err(e.into()),
    };
    let mut config: Components =
        tomlproc::serde::from_str(&text).with_context(|| format!("reading {}", file.display()))?;
    crate::hooks::validate_plugin(&config.hooks)?;
    let mut names = BTreeSet::new();
    let mut register = |name: &str| -> Result<()> {
        ensure!(
            native::valid_name(name) && !name.contains("__"),
            "invalid plugin MCP name {name:?}"
        );
        ensure!(
            names.insert(name.to_owned()),
            "duplicate plugin MCP server {name}"
        );
        Ok(())
    };
    for m in &mut config.mcp {
        register(&m.name)?;
        ensure!(
            !m.command.trim().is_empty(),
            "missing command for {}",
            m.name
        );
        // MCP launches directly. Substitute the path into individual argv
        // elements, without parsing it as shell syntax or splitting on spaces.
        for arg in std::iter::once(&mut m.command).chain(&mut m.args) {
            *arg = arg.replace("${ATELIER_PLUGIN_ROOT}", &root.to_string_lossy());
        }
    }
    for m in &config.mcp_http {
        register(&m.name)?;
        ensure!(
            m.url.starts_with("https://") || m.url.starts_with("http://"),
            "invalid plugin MCP URL for {}",
            m.name
        );
    }
    Ok(config)
}

fn enabled(user_dir: &Path) -> impl Iterator<Item = (PathBuf, Components)> {
    native::enabled_dirs(user_dir)
        .into_iter()
        .filter_map(|path| match read(&path) {
            Ok(settings) => Some((path, settings)),
            Err(e) => {
                eprintln!("warning: ignoring plugin {}: {e:#}", path.display());
                None
            }
        })
}

pub(crate) fn plugin_hooks(user_dir: &Path) -> impl Iterator<Item = (PathBuf, Vec<HookConfig>)> {
    enabled(user_dir).map(|(path, config)| (path, config.hooks))
}

/// User-defined servers win, even disabled ones. The first plugin in ID
/// order wins any remaining collisions across both transports.
pub(crate) fn runtime_user() -> Settings {
    let mut settings = Settings::load_user().unwrap_or_default();
    let Some(dir) = config_home() else {
        return settings;
    };
    let mut names: BTreeSet<_> = settings
        .mcp
        .iter()
        .map(|m| m.name.clone())
        .chain(settings.mcp_http.iter().map(|m| m.name.clone()))
        .collect();
    for (_, config) in enabled(&dir.join("atelier")) {
        settings.mcp.extend(
            config
                .mcp
                .into_iter()
                .filter(|m| names.insert(m.name.clone())),
        );
        settings.mcp_http.extend(
            config
                .mcp_http
                .into_iter()
                .filter(|m| names.insert(m.name.clone())),
        );
    }
    settings
}
