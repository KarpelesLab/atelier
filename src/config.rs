//! Runtime configuration: which backend, which endpoints, which model for
//! which job.
//!
//! # Providers
//!
//! The environment (`ATELIER_BASE_URL`, `ATELIER_API_KEY`) describes one
//! endpoint, as it always has; it is the provider named `env`, and the
//! default one. `[[provider]]` tables in `atelier.toml` — the user-global
//! file, then the project's, a project entry replacing a global one of the
//! same name — add more (see [`Provider`]). `[defaults] provider` makes
//! another one the default.
//!
//! # Addressing a model
//!
//! A model is written `provider/model#variant`; both the prefix and the
//! suffix are optional. The spelling has to coexist with model ids that
//! contain those characters themselves (`meta/llama-3`, as an aggregator
//! names them), so the prefix is taken as a provider only when it names a
//! configured one, and the suffix as a variant only when it names a known
//! one. Anything else is part of the model id and goes to the default
//! provider — which is what a setup that predates providers relies on.
//!
//! # Variants
//!
//! A variant is a set of request-body fields (`reasoning_effort`,
//! `temperature`, …) from a `[variant.<name>]` table; `low`, `medium` and
//! `high` exist without being configured and set `reasoning_effort`. They
//! travel as [`Target::options`] and are merged into the request body by the
//! provider code — never into the messages, so the prompt a server caches is
//! the same whatever the variant.
//!
//! # Roles
//!
//! `[models]` assigns a model per [`Role`]. The main model is also set by
//! `ATELIER_MODEL` (which wins), `[defaults] model`, and `/model` during a
//! session; the others fall back towards it, so a file with no `[models]`
//! table sends every request where it always went.
//!
//! The CLI backends are different. Each CLI picks and calls its own
//! models, so the main model, the roles and the variants mean nothing to the
//! conversation there. The tables are read all the same, because one request
//! is still atelier's own under that backend — the approval reviewer's (see
//! [`crate::permissions::reviewer`]), which needs a model on a configured
//! provider to exist at all.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::provider::endpoint::{ENV_PROVIDER, Provider, Target};
use crate::settings::{ModelRoles, PriceConfig, Settings, VariantConfig};

/// Default OpenAI-compatible endpoint (our test server).
pub const DEFAULT_BASE_URL: &str = "http://192.168.0.50:11400/v1";
/// Default model — thinking- and vision-capable.
pub const DEFAULT_MODEL: &str = "qwen3.8-unc:q4";
/// Default Claude Code executable for the Claude backend.
pub const DEFAULT_CLAUDE_BIN: &str = "claude";

fn executable(path: &Path) -> bool {
    let Ok(meta) = path.metadata() else {
        return false;
    };
    #[cfg(unixlike)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    meta.is_file()
}

/// Resolve an explicit CLI path or find the first executable on `PATH`.
pub(crate) fn cli_path(bin: &str) -> Option<PathBuf> {
    let candidate = Path::new(bin);
    if candidate.components().count() > 1 {
        return executable(candidate).then(|| candidate.to_path_buf());
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(bin))
        .find(|p| executable(p))
}

/// CLI discovery order for main sessions and VM workers.
pub(crate) const CLIS: [&str; 2] = ["codex", "claude"];

/// Choices for [defaults] backend, in the order shown in /config.
pub(crate) const BACKENDS: &[&str] = &["auto", "codex", "claude", "openai", "local"];

/// Main sessions and workers must discover the same installations. An
/// explicit executable is authoritative, even when it is missing.
pub(crate) fn cli_bin(name: &str) -> String {
    let (variable, fallback) = match name {
        "codex" => ("ATELIER_CODEX_BIN", ".npm-global/bin/codex"),
        "claude" => ("ATELIER_CLAUDE_BIN", ".local/bin/claude"),
        _ => unreachable!("unknown CLI"),
    };
    if let Ok(bin) = std::env::var(variable)
        && !bin.is_empty()
    {
        return bin;
    }
    if cli_path(name).is_none()
        && let Ok(home) = std::env::var("HOME")
        && Path::new(&home).is_absolute()
    {
        let bin = Path::new(&home).join(fallback);
        if executable(&bin) {
            return bin.display().to_string();
        }
    }
    name.to_owned()
}

/// The variants that exist without a `[variant.*]` table: reasoning effort.
const BUILTIN_VARIANTS: [&str; 3] = ["low", "medium", "high"];

/// Where turns are sent.
#[derive(Debug, Clone, PartialEq)]
pub enum Backend {
    /// An OpenAI-compatible chat-completions endpoint, driven by atelier's own
    /// agent loop.
    OpenAi,
    /// The user's installed Claude Code CLI, driven as a subprocess (see
    /// `src/claude`).
    Claude {
        /// The `claude` executable.
        bin: String,
        /// `--model` to pass, if the user chose one.
        model: Option<String>,
        /// Keep claude's built-in tools that overlap atelier's (by default
        /// they're switched off in favor of atelier's).
        keep_builtins: bool,
    },
    /// The installed Codex CLI, speaking app-server JSON-RPC over stdio.
    Codex { bin: String, model: Option<String> },
}

impl Backend {
    /// A CLI owns the conversation and makes its own model requests.
    pub fn is_cli(&self) -> bool {
        matches!(self, Self::Claude { .. } | Self::Codex { .. })
    }

    /// Levels understood by the CLI. A particular model can offer a subset.
    pub(crate) fn effort_levels(&self) -> &'static [&'static str] {
        match self {
            Self::Claude { .. } => &["low", "medium", "high", "xhigh", "max"],
            Self::Codex { .. } => &["none", "minimal", "low", "medium", "high", "xhigh", "max"],
            Self::OpenAi => &[],
        }
    }

    pub(crate) fn check_effort(&self, level: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            level == "off" || self.effort_levels().contains(&level),
            "unknown effort '{level}'. Choose off or one of {}",
            self.effort_levels().join(", ")
        );
        Ok(())
    }

    /// Keep CLI model ids intact except for an explicit effort suffix.
    pub(crate) fn split_effort<'a>(&self, name: &'a str) -> (&'a str, Option<&'a str>) {
        match name.rsplit_once('#') {
            Some((model, level)) if !model.is_empty() && self.check_effort(level).is_ok() => {
                (model, Some(level))
            }
            _ => (name, None),
        }
    }
}

/// What a model request is for. Each role can have its own model in
/// `[models]`; an unset one falls back as noted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The conversation.
    Main,
    /// Cheap upkeep work (summaries; titles and memory upkeep to come).
    /// Falls back to main.
    Small,
    /// Subagents started by the `task` tool. Falls back to main.
    Subagent,
    /// The background reviewer. Falls back to `[review] model`, then main.
    Review,
    /// Compaction's hand-off summary. Falls back to small, then main.
    Summary,
}

impl Role {
    pub const ALL: [Role; 5] = [
        Role::Main,
        Role::Small,
        Role::Subagent,
        Role::Review,
        Role::Summary,
    ];

    /// The role's key in `[models]`.
    pub fn name(self) -> &'static str {
        match self {
            Role::Main => "main",
            Role::Small => "small",
            Role::Subagent => "subagent",
            Role::Review => "review",
            Role::Summary => "summary",
        }
    }
}

/// A model address taken apart (see the module docs for the rules).
#[derive(Debug, PartialEq)]
pub struct ModelRef<'a> {
    /// The provider named in the address, if one was.
    pub provider: Option<&'a str>,
    pub model: &'a str,
    pub variant: Option<&'a str>,
}

#[derive(Debug, Clone)]
pub struct Config {
    /// The main model as addressed (`provider/model#variant`, or any part
    /// of that), or the display label of the model serving the session
    /// (Claude backend).
    pub model: String,
    pub backend: Backend,
    /// An explicit CLI effort, separate from the model so that the CLI can
    /// still choose its own model. "off" resets an existing override.
    pub(crate) cli_effort: Option<String>,
    /// The local server also uses the OpenAI-compatible conversation loop.
    pub(crate) start_local: bool,
    /// `ATELIER_MODEL` chose the model: `atelier.toml` doesn't get to.
    model_from_env: bool,
    /// The configured endpoints; `env` is always among them.
    providers: Vec<Arc<Provider>>,
    /// Index in `providers` of the one a bare model name is on.
    default_provider: usize,
    /// `[models]`, with `[review] model` folded into `review`. `main` is
    /// not kept here: it becomes [`Config::model`].
    roles: ModelRoles,
    /// Request options by variant name.
    variants: BTreeMap<String, Map<String, Value>>,
    /// `[[price]]` entries in force, the project's first.
    prices: Vec<PriceConfig>,
    pub(crate) budget: Arc<crate::usage::Budget>,
}

impl Config {
    /// Build a standalone library configuration from environment variables.
    /// Application startup also considers files, trust and installed CLIs.
    ///
    /// - `ATELIER_BACKEND`    — `claude` for the Claude backend (also selected
    ///   by `--claude`), `codex` for Codex. Anything else or unset means
    ///   OpenAI-compatible
    /// - `ATELIER_CODEX_BIN` — Codex executable (default `codex` on `PATH`,
    ///   then `~/.npm-global/bin/codex`)
    /// - `ATELIER_BASE_URL`   — endpoint base (default [`DEFAULT_BASE_URL`])
    /// - `ATELIER_MODEL`      — model (default [`DEFAULT_MODEL`]); with the
    ///   Claude backend, passed as `--model` only when set
    /// - `ATELIER_EFFORT`     — reasoning effort for a CLI backend
    /// - `ATELIER_API_KEY`    — bearer token (optional)
    /// - `ATELIER_CLAUDE_BIN` — Claude Code executable (default
    ///   [`DEFAULT_CLAUDE_BIN`] on PATH, then `~/.local/bin/claude`)
    /// - `ATELIER_CLAUDE_BUILTINS` — `keep` to leave claude's own file/shell/
    ///   fetch tools enabled next to atelier's (default: switched off)
    ///
    /// The result knows the `env` provider only; [`Config::apply_settings`]
    /// adds what `atelier.toml` configures.
    pub fn from_env(claude: bool) -> Self {
        Self::from_env_for(claude.then_some("claude"))
    }

    /// Resolve the main backend once, before registering tools. Only trusted
    /// projects may choose where prompts are sent. A later /trust applies to
    /// the next session, never to a conversation already in progress.
    pub(crate) fn startup(
        flag: Option<&str>,
        project: Option<&Settings>,
        user: &Settings,
        native_default: bool,
    ) -> anyhow::Result<(Self, String)> {
        let env = |key: &str| std::env::var(key).ok().filter(|s| !s.is_empty());
        let configured = env("ATELIER_BACKEND");
        let (choice, reason) = if let Some(flag) = flag {
            (flag, format!("--{flag}"))
        } else if let Some(v) = configured.as_deref() {
            (v, format!("ATELIER_BACKEND={v}"))
        } else if let Some(v) = project.and_then(|s| s.defaults.backend.as_deref()) {
            (v, "project [defaults] backend".into())
        } else if let Some(v) = user.defaults.backend.as_deref() {
            (v, "user [defaults] backend".into())
        } else {
            ("auto", "auto-detected".into())
        };
        anyhow::ensure!(
            BACKENDS.contains(&choice),
            "unknown backend {choice:?}. Choose one of {}",
            BACKENDS.join(", ")
        );
        let has_main = |s: &Settings| {
            s.defaults.provider.is_some() || s.defaults.model.is_some() || s.models.main.is_some()
        };
        let selected = if choice != "auto" {
            choice
        } else if native_default
            || env("ATELIER_BASE_URL").is_some()
            || env("ATELIER_API_KEY").is_some()
            || has_main(user)
            || project.is_some_and(has_main)
            || crate::auth::load().is_some()
        {
            "openai"
        } else {
            CLIS.into_iter()
                .find(|name| cli_path(&cli_bin(name)).is_some())
                .unwrap_or("openai")
        };
        let cfg = Self::from_env_for(Some(selected));
        if let Some(level) = &cfg.cli_effort {
            cfg.backend
                .check_effort(level)
                .map_err(|e| anyhow::anyhow!("ATELIER_EFFORT: {e}"))?;
        }
        Ok((cfg, reason))
    }

    fn from_env_for(flag: Option<&str>) -> Self {
        let env = |k: &str| std::env::var(k).ok().filter(|s| !s.is_empty());
        let base_url = env("ATELIER_BASE_URL").unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        let api_key = env("ATELIER_API_KEY");
        let model_env = env("ATELIER_MODEL");
        let configured = env("ATELIER_BACKEND");
        let selected = flag.or(configured.as_deref());
        let (backend, model) = if selected == Some("codex") {
            let bin = cli_bin("codex");
            let label = model_env.clone().unwrap_or_else(|| "codex".into());
            (
                Backend::Codex {
                    bin,
                    model: model_env,
                },
                label,
            )
        } else if selected == Some("claude") {
            let bin = cli_bin("claude");
            let label = model_env.clone().unwrap_or_else(|| "claude".to_string());
            (
                Backend::Claude {
                    bin,
                    model: model_env,
                    keep_builtins: matches!(
                        env("ATELIER_CLAUDE_BUILTINS").as_deref(),
                        Some("keep" | "on" | "1" | "yes")
                    ),
                },
                label,
            )
        } else {
            (
                Backend::OpenAi,
                model_env.unwrap_or_else(|| DEFAULT_MODEL.to_string()),
            )
        };
        let mut cfg = Self {
            backend,
            start_local: selected == Some("local"),
            // Set at all, as before providers: an empty value still keeps
            // `[defaults] model` out, leaving the built-in default.
            model_from_env: std::env::var_os("ATELIER_MODEL").is_some(),
            ..Self::single(Provider::from_env(base_url, api_key), model)
        };
        if cfg.backend.is_cli() {
            let (name, suffix) = cfg.backend.split_effort(&cfg.model);
            cfg.cli_effort = env("ATELIER_EFFORT").or_else(|| suffix.map(str::to_owned));
            if suffix.is_some() {
                let name = name.to_owned();
                cfg.set_cli_model(&name);
            }
        }
        cfg
    }

    pub(crate) fn set_cli_model(&mut self, name: &str) {
        let (name, suffix) = self.backend.split_effort(name);
        if let Some(level) = suffix {
            self.cli_effort = Some(level.to_owned());
        }
        if let Backend::Claude { model, .. } | Backend::Codex { model, .. } = &mut self.backend {
            *model = Some(name.to_owned());
            self.model = name.to_owned();
        }
    }

    /// A configuration with one provider and nothing else set.
    pub(crate) fn single(provider: Provider, model: String) -> Self {
        let variants = BUILTIN_VARIANTS
            .iter()
            .map(|&effort| {
                let mut options = Map::new();
                options.insert("reasoning_effort".into(), json!(effort));
                (effort.to_string(), options)
            })
            .collect();
        Self {
            model,
            backend: Backend::OpenAi,
            cli_effort: None,
            start_local: false,
            model_from_env: false,
            budget: Arc::clone(&provider.budget),
            providers: vec![Arc::new(provider)],
            default_provider: 0,
            roles: ModelRoles::default(),
            variants,
            prices: Vec::new(),
        }
    }

    /// Make the local model server the main model's provider: `local` is
    /// added (or replaced — the server's port and key change when it is
    /// restarted) and the main model becomes `model`, the name the server
    /// knows this session's model by.
    pub fn use_local(&mut self, mut provider: Provider, model: &str) {
        provider.budget = Arc::clone(&self.budget);
        let provider = Arc::new(provider);
        match self.providers.iter_mut().find(|p| p.name == provider.name) {
            Some(slot) => *slot = provider,
            None => self.providers.push(provider),
        }
        self.model = format!("{}/{model}", crate::provider::LOCAL_PROVIDER);
        crate::oxinfer::set_providers(&self.providers);
    }

    /// Lay the model tables of `atelier.toml` over the environment: the
    /// project's file and the user-global one, the project winning wherever
    /// both name the same thing. Returns what was wrong with them, for the
    /// caller to print; a faulty entry is skipped, the rest still applies.
    pub fn apply_settings(&mut self, project: &Settings, user: &Settings) -> Vec<String> {
        // A CLI picks and calls its own models (see the module docs): the
        // main model is not atelier's to set there. The providers and the
        // other roles are still read, for the one request atelier makes
        // itself under that backend — the approval reviewer's.
        let cli = self.backend.is_cli();
        let mut warnings = Vec::new();

        for table in user.provider.iter().chain(&project.provider) {
            let provider = match Provider::from_config(table) {
                Ok(p) if p.name == ENV_PROVIDER => {
                    warnings.push(format!(
                        "provider name '{ENV_PROVIDER}' is taken by the endpoint the environment \
                         describes; pick another"
                    ));
                    continue;
                }
                Ok(mut p) => {
                    p.budget = Arc::clone(&self.budget);
                    Arc::new(p)
                }
                Err(e) => {
                    warnings.push(format!("{e:#}"));
                    continue;
                }
            };
            match self.providers.iter_mut().find(|p| p.name == provider.name) {
                Some(slot) => *slot = provider,
                None => self.providers.push(provider),
            }
        }

        let default = (project.defaults.provider.as_deref()).or(user.defaults.provider.as_deref());
        if let Some(name) = default {
            match self.providers.iter().position(|p| p.name == name) {
                Some(i) => self.default_provider = i,
                None => warnings.push(format!(
                    "[defaults] provider = \"{name}\" names no configured provider; \
                     using '{ENV_PROVIDER}'"
                )),
            }
        }

        for (name, table) in user.variant.iter().chain(&project.variant) {
            if name.is_empty() || name.contains(['/', '#']) {
                warnings.push(format!("variant name {name:?} can't contain '/' or '#'"));
                continue;
            }
            self.variants.insert(name.clone(), variant_options(table));
        }

        let pick = |role: fn(&ModelRoles) -> &Option<String>| {
            role(&project.models)
                .clone()
                .or_else(|| role(&user.models).clone())
        };
        self.roles = ModelRoles {
            main: None,
            small: pick(|m| &m.small),
            subagent: pick(|m| &m.subagent),
            review: pick(|m| &m.review)
                .or_else(|| project.review.model.clone())
                .or_else(|| user.review.model.clone()),
            summary: pick(|m| &m.summary),
        };
        // ATELIER_MODEL wins; then the role, then the older spelling of it.
        if !cli
            && !self.model_from_env
            && let Some(main) = pick(|m| &m.main)
                .or_else(|| project.defaults.model.clone())
                .or_else(|| user.defaults.model.clone())
        {
            self.model = main;
        }

        self.prices = merged_prices(project, user);
        if let Some(warning) = self.budget.configure(user.budget.session, &self.prices) {
            warnings.push(warning);
        }
        crate::oxinfer::set_providers(&self.providers);
        warnings
    }

    /// Take a model address apart (see the module docs).
    pub fn parse<'a>(&self, spec: &'a str) -> ModelRef<'a> {
        let (rest, variant) = match spec.rsplit_once('#') {
            Some((rest, v)) if !rest.is_empty() && self.variants.contains_key(v) => (rest, Some(v)),
            _ => (spec, None),
        };
        let (provider, model) = match rest.split_once('/') {
            Some((p, m)) if !m.is_empty() && self.providers.iter().any(|x| x.name == p) => {
                (Some(p), m)
            }
            _ => (None, rest),
        };
        ModelRef {
            provider,
            model,
            variant,
        }
    }

    /// Where a request for the model addressed as `spec` goes.
    pub fn resolve(&self, spec: &str) -> Target {
        let parsed = self.parse(spec);
        let provider = parsed
            .provider
            .and_then(|name| self.providers.iter().find(|p| p.name == name))
            .unwrap_or(&self.providers[self.default_provider]);
        Target {
            provider: Arc::clone(provider),
            model: parsed.model.to_string(),
            options: parsed
                .variant
                .and_then(|v| self.variants.get(v))
                .cloned()
                .unwrap_or_default(),
        }
    }

    /// The model configured for `role` itself (or for the role it falls
    /// back to, short of main), as addressed.
    pub fn own_model(&self, role: Role) -> Option<&str> {
        let r = &self.roles;
        match role {
            Role::Main => None,
            Role::Small => r.small.as_deref(),
            Role::Subagent => r.subagent.as_deref(),
            Role::Review => r.review.as_deref(),
            Role::Summary => r.summary.as_deref().or(r.small.as_deref()),
        }
    }

    /// The model serving `role`, as addressed.
    pub fn role_model(&self, role: Role) -> &str {
        self.own_model(role).unwrap_or(&self.model)
    }

    /// Whether `role` was given a model of its own, rather than following
    /// the main one. (A session signed in with ChatGPT sends the main
    /// model's requests there, and only those.)
    pub fn has_own_model(&self, role: Role) -> bool {
        self.own_model(role).is_some()
    }

    /// Where a request made for `role` goes.
    pub fn target(&self, role: Role) -> Target {
        self.resolve(self.role_model(role))
    }

    /// `spec` addressed with another variant, or with none.
    pub fn with_variant(&self, spec: &str, variant: Option<&str>) -> String {
        let base = match self.parse(spec).variant {
            Some(v) => &spec[..spec.len() - v.len() - 1],
            None => spec,
        };
        match variant {
            Some(v) => format!("{base}#{v}"),
            None => base.to_string(),
        }
    }

    /// `spec` as a model id and its variant's request options, ignoring
    /// providers: for the ChatGPT backend, which is its own endpoint.
    pub fn model_and_options<'a>(&self, spec: &'a str) -> (&'a str, Map<String, Value>) {
        match self.parse(spec).variant {
            Some(v) => (
                &spec[..spec.len() - v.len() - 1],
                self.variants.get(v).cloned().unwrap_or_default(),
            ),
            None => (spec, Map::new()),
        }
    }

    /// A `#suffix` on `spec` that names no variant — so is being sent as
    /// part of the model id, which after a typo is not what was meant.
    pub fn stray_variant<'a>(&self, spec: &'a str) -> Option<&'a str> {
        let (_, suffix) = spec.rsplit_once('#')?;
        (!self.variants.contains_key(suffix)).then_some(suffix)
    }

    /// The known variant names, built-in ones included.
    pub fn variant_names(&self) -> Vec<&str> {
        self.variants.keys().map(String::as_str).collect()
    }

    /// The configured endpoints, `env` first.
    pub fn providers(&self) -> &[Arc<Provider>] {
        &self.providers
    }

    /// The provider a model addressed without one is on.
    pub fn default_provider(&self) -> &Provider {
        &self.providers[self.default_provider]
    }

    /// The request options each known variant stands for, by name.
    pub fn variants(&self) -> &BTreeMap<String, Map<String, Value>> {
        &self.variants
    }

    /// `[[price]]` entries in force.
    pub fn prices(&self) -> &[PriceConfig] {
        &self.prices
    }

    /// `/providers`: each endpoint with where its key comes from (never the
    /// key), then which model serves which role.
    pub fn describe(&self) -> Vec<String> {
        let mut out = vec!["providers:".to_string()];
        let width = self.providers.iter().map(|p| p.name.len()).max();
        let width = width.unwrap_or(0);
        for p in &self.providers {
            let default = if p.name == self.default_provider().name {
                "  (default)"
            } else {
                ""
            };
            out.push(format!(
                "  {:<width$}  {}  key: {}{default}",
                p.name,
                p.base_url,
                p.key_description(),
            ));
        }
        out.push("models:".to_string());
        for role in Role::ALL {
            let target = self.target(role);
            let options = if target.options.is_empty() {
                String::new()
            } else {
                format!("  {}", Value::Object(target.options))
            };
            out.push(format!(
                "  {:<8}  {}/{}{options}",
                role.name(),
                target.provider.name,
                target.model,
            ));
        }
        out
    }
}

/// The request-body fields a `[variant.<name>]` table stands for. `extra`
/// is applied last, so it can express anything the named fields can.
fn variant_options(table: &VariantConfig) -> Map<String, Value> {
    let mut options = Map::new();
    let named = [
        (
            "reasoning_effort",
            table.reasoning_effort.as_ref().map(|v| json!(v)),
        ),
        ("temperature", table.temperature.map(|v| json!(v))),
        ("top_p", table.top_p.map(|v| json!(v))),
        ("max_tokens", table.max_tokens.map(|v| json!(v))),
    ];
    for (key, value) in named {
        if let Some(value) = value {
            options.insert(key.to_string(), value);
        }
    }
    for (key, value) in &table.extra {
        options.insert(key.clone(), value.clone());
    }
    options
}

/// The `[[price]]` entries of both files, the project's ahead of the
/// user-global ones (the first match is the price — see `usage`).
pub fn merged_prices(project: &Settings, user: &Settings) -> Vec<PriceConfig> {
    project.price.iter().chain(&user.price).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(toml: &str) -> Settings {
        tomlproc::serde::from_str(toml).expect("valid settings")
    }

    /// A config for the `env` endpoint with `project` (and `user`) applied.
    fn config(project: &str, user: &str) -> (Config, Vec<String>) {
        let env = Provider::from_env("http://env.test/v1".into(), None);
        let mut cfg = Config::single(env, "base-model".into());
        let warnings = cfg.apply_settings(&settings(project), &settings(user));
        (cfg, warnings)
    }

    const TWO_PROVIDERS: &str = r#"
[[provider]]
name = "local"
base_url = "http://local.test/v1"

[[provider]]
name = "second"
base_url = "http://second.test/v1"
api_key_env = "SECOND_KEY"
"#;

    /// With no model tables, every role is the one model on the one
    /// endpoint, and nothing is added to the request: the setup that
    /// predates providers.
    #[test]
    fn an_env_only_setup_resolves_as_before() {
        let (cfg, warnings) = config("", "");
        assert!(warnings.is_empty(), "{warnings:?}");
        for role in Role::ALL {
            let t = cfg.target(role);
            assert_eq!(t.provider.name, "env");
            assert_eq!(t.provider.base_url, "http://env.test/v1");
            assert_eq!(t.model, "base-model");
            assert!(t.options.is_empty());
            assert!(!cfg.has_own_model(role));
        }
        // Ids with a slash or a hash of their own stay whole.
        for id in ["meta/llama-3", "org/name:tag", "weird#id", "a/b#c"] {
            let t = cfg.resolve(id);
            assert_eq!((t.provider.name.as_str(), t.model.as_str()), ("env", id));
        }
    }

    #[test]
    fn addresses_split_only_on_known_providers_and_variants() {
        let (cfg, warnings) = config(TWO_PROVIDERS, "");
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            cfg.parse("second/qwen3-coder:30b#high"),
            ModelRef {
                provider: Some("second"),
                model: "qwen3-coder:30b",
                variant: Some("high"),
            }
        );
        let t = cfg.resolve("second/org/model-b");
        assert_eq!(t.provider.base_url, "http://second.test/v1");
        assert_eq!(t.model, "org/model-b");
        // An unknown prefix is part of the id, on the default provider.
        let t = cfg.resolve("nowhere/m#medium");
        assert_eq!(t.provider.name, "env");
        assert_eq!(t.model, "nowhere/m");
        assert_eq!(t.options["reasoning_effort"], "medium");
        assert_eq!(cfg.stray_variant("m#hihg"), Some("hihg"));
        assert_eq!(cfg.stray_variant("m#high"), None);
        assert_eq!(cfg.stray_variant("m"), None);
    }

    #[test]
    fn project_providers_replace_global_ones_by_name() {
        let user = r#"
[defaults]
provider = "local"

[[provider]]
name = "local"
base_url = "http://global.test/v1"

[[provider]]
name = "mine"
base_url = "http://mine.test/v1"
"#;
        let (cfg, warnings) = config(TWO_PROVIDERS, user);
        assert!(warnings.is_empty(), "{warnings:?}");
        let names: Vec<_> = cfg.providers().iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["env", "local", "mine", "second"]);
        // The default came from the global file; its URL from the project's.
        let t = cfg.resolve("m");
        assert_eq!(t.provider.base_url, "http://local.test/v1");
        assert_eq!(cfg.resolve("env/m").provider.base_url, "http://env.test/v1");
    }

    #[test]
    fn faulty_entries_are_reported_and_skipped() {
        let (cfg, warnings) = config(
            r#"
[defaults]
provider = "nope"

[[provider]]
name = "env"
base_url = "http://shadow.test/v1"

[[provider]]
name = "ok"
base_url = "http://ok.test/v1"
"#,
            "",
        );
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert_eq!(cfg.resolve("m").provider.base_url, "http://env.test/v1");
        assert_eq!(cfg.resolve("ok/m").provider.base_url, "http://ok.test/v1");
    }

    #[test]
    fn roles_fall_back_towards_the_main_model() {
        let (mut cfg, _) = config(
            &format!(
                "{TWO_PROVIDERS}\n[models]\nmain = \"local/big#high\"\nsmall = \"second/tiny\"\n\
                 [review]\nmodel = \"local/critic\"\n"
            ),
            "[models]\nsubagent = \"local/worker\"\nsmall = \"ignored\"\n",
        );
        let at = |cfg: &Config, role| {
            let t = cfg.target(role);
            format!("{}/{}", t.provider.name, t.model)
        };
        assert_eq!(cfg.model, "local/big#high");
        assert_eq!(at(&cfg, Role::Main), "local/big");
        assert_eq!(cfg.target(Role::Main).options["reasoning_effort"], "high");
        assert_eq!(at(&cfg, Role::Small), "second/tiny");
        // summary -> small; subagent from the global file; review from the
        // older `[review] model`.
        assert_eq!(at(&cfg, Role::Summary), "second/tiny");
        assert!(cfg.target(Role::Summary).options.is_empty());
        assert_eq!(at(&cfg, Role::Subagent), "local/worker");
        assert_eq!(at(&cfg, Role::Review), "local/critic");
        assert!(cfg.has_own_model(Role::Summary) && !cfg.has_own_model(Role::Main));

        // `/model` moves the main model; roles with their own stay put.
        cfg.model = "second/other".into();
        assert_eq!(at(&cfg, Role::Main), "second/other");
        assert_eq!(at(&cfg, Role::Subagent), "local/worker");

        // Unset, they follow it: subagent and review -> main,
        // summary -> small -> main.
        let (cfg, _) = config("[models]\nreview = \"r\"\nsummary = \"s\"\n", "");
        assert_eq!(at(&cfg, Role::Subagent), "env/base-model");
        assert_eq!(at(&cfg, Role::Small), "env/base-model");
        assert_eq!(at(&cfg, Role::Summary), "env/s");
        assert_eq!(at(&cfg, Role::Review), "env/r");
    }

    #[test]
    fn variants_carry_request_options() {
        let (cfg, warnings) = config(
            r#"
[variant.creative]
temperature = 1.1
top_p = 0.9
max_tokens = 4096
extra = { top_k = 40, temperature = 1.2 }

[variant.high]
reasoning_effort = "xhigh"
"#,
            "[variant.terse]\nmax_tokens = 200\n",
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        let options = cfg.resolve("m#creative").options;
        assert_eq!(options["top_p"], 0.9);
        assert_eq!(options["max_tokens"], 4096);
        assert_eq!(options["top_k"], 40);
        // `extra` has the last word.
        assert_eq!(options["temperature"], 1.2);
        // A built-in can be redefined; the others stay.
        assert_eq!(cfg.resolve("m#high").options["reasoning_effort"], "xhigh");
        assert_eq!(cfg.resolve("m#low").options["reasoning_effort"], "low");
        assert_eq!(cfg.resolve("m#terse").options["max_tokens"], 200);
        assert_eq!(
            cfg.variant_names(),
            ["creative", "high", "low", "medium", "terse"]
        );

        assert_eq!(cfg.with_variant("p/m#low", Some("high")), "p/m#high");
        assert_eq!(cfg.with_variant("p/m", Some("terse")), "p/m#terse");
        assert_eq!(cfg.with_variant("p/m#creative", None), "p/m");
        assert_eq!(cfg.with_variant("odd#id", None), "odd#id");
    }

    #[test]
    fn describe_lists_providers_and_roles_without_keys() {
        let env = Provider::from_env("http://env.test/v1".into(), Some("sk-secret".into()));
        let mut cfg = Config::single(env, "m#low".into());
        cfg.apply_settings(&settings(TWO_PROVIDERS), &Settings::default());
        let text = cfg.describe().join("\n");
        assert!(text.contains("env     http://env.test/v1  key: ATELIER_API_KEY  (default)"));
        assert!(text.contains("second  http://second.test/v1  key: $SECOND_KEY"));
        assert!(text.contains("subagent  env/m  {\"reasoning_effort\":\"low\"}"));
        assert!(!text.contains("sk-secret"), "{text}");
    }
}
