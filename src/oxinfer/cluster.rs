//! The server and its cluster, as data and as lines: what `/oxinfer`, the
//! `oxinfer/*` queries of the protocol and `atelier oxinfer` show.
//!
//! Each of [`status`], [`models`] and [`catalog`] gathers oxinfer's own
//! answers into one JSON object (`server` first: which server, through
//! which provider, with which role), passed on as the server gave them so
//! that a front end sees every field oxinfer has; the `*_lines` functions
//! render those objects for a terminal. A part that could not be read is
//! `null`, and its error is in `errors`.

use serde_json::{Value, json};

use super::{Server, size};
use crate::settings::OxinferSettings;

/// The server as the data describes it: no key, only whether it is one an
/// admin holds.
pub fn describe(server: &Server) -> Value {
    json!({
        "label": server.label(),
        "provider": server.provider.name,
        "url": server.root,
        "version": server.info["version"],
        "hostname": server.info["hostname"],
        "admin": server.info["admin"],
        "role": server.info["role"],
    })
}

/// Whether the key may do what only an admin may: the server can be
/// managed at all, and the key is an admin's (or the listener is open to
/// this machine). The error says which it is not.
pub fn require_admin(server: &Server) -> anyhow::Result<()> {
    if server.info["admin"] == false {
        anyhow::bail!(
            "{} is read-only: it listens beyond its machine without an API key, so it \
             takes no change from anyone (start it with --api-key to manage it remotely)",
            server.label()
        );
    }
    match server.info["role"].as_str() {
        Some("admin") => Ok(()),
        Some(role) => anyhow::bail!(
            "this needs an admin key: the key of provider '{}' is a {role} key, which runs \
             models and reads their state but manages nothing",
            server.provider.name
        ),
        None => anyhow::bail!(
            "this needs an admin key: provider '{}' sends no key {} accepts",
            server.provider.name,
            server.label()
        ),
    }
}

/// Read `path`, or note why not.
fn read(server: &Server, path: &str, errors: &mut Vec<String>) -> Value {
    server.get(path).unwrap_or_else(|e| {
        errors.push(format!("{e:#}"));
        Value::Null
    })
}

/// The server and its cluster: `GET /v1/cluster` (this member, and every
/// member with the totals), `/health`, the downloads of every member
/// (`GET /v1/cluster/downloads`), the requests in flight
/// (`GET /api/web/requests`) and, for an admin, whether a newer oxinfer
/// is out (`GET /api/web/update`).
pub fn status(server: &Server) -> Value {
    let mut errors = Vec::new();
    let cluster = read(server, "/v1/cluster", &mut errors);
    let health = read(server, "/health", &mut errors);
    let downloads = read(server, "/v1/cluster/downloads", &mut errors)["data"].clone();
    let requests = read(server, "/api/web/requests", &mut errors)["data"].clone();
    // A user key is refused this; nobody needs telling.
    let update = if server.info["role"] == "admin" {
        read(server, "/api/web/update", &mut errors)
    } else {
        Value::Null
    };
    json!({
        "server": describe(server),
        "cluster": cluster,
        "health": health,
        "update": update,
        "downloads": downloads,
        "requests": requests,
        "errors": errors,
    })
}

/// Every model the cluster has (`GET /v1/cluster/models`: `members`,
/// `models`, `downloads`), those of `kind` only when one is given. From a
/// server too old for the cluster's list, `GET /v1/models`'s.
pub fn models(server: &Server, kind: Option<&str>) -> anyhow::Result<Value> {
    let mut v = match server.get("/v1/cluster/models") {
        Ok(v) => v,
        Err(_) => json!({"models": server.get("/v1/models")?["data"]}),
    };
    if let Some(kind) = kind
        && let Some(list) = v["models"].as_array_mut()
    {
        list.retain(|m| m["kind"] == kind);
    }
    v["server"] = describe(server);
    Ok(v)
}

/// The catalog: every model oxinfer was tested with, its variants, whether
/// it is on this server's disk, and the presets (`GET /api/web/catalog`).
/// With `kind`, that kind's models, and the presets of their bases.
pub fn catalog(server: &Server, kind: Option<&str>) -> anyhow::Result<Value> {
    let mut v = server.get("/api/web/catalog")?;
    if let Some(kind) = kind {
        let of_kind = |m: &Value| m["kind"] == kind || m["server_kind"] == kind;
        let mut bases = Vec::new();
        if let Some(list) = v["models"].as_array_mut() {
            list.retain(of_kind);
            bases = list.iter().map(|m| m["model"].clone()).collect();
        }
        if let Some(presets) = v["presets"].as_array_mut() {
            presets.retain(|p| bases.contains(&p["base"]));
        }
    }
    v["server"] = describe(server);
    Ok(v)
}

/// What a query answers: the data, or `{"server": null, "error"}` when
/// there is no server or it could not be read.
pub fn query(settings: &OxinferSettings, what: Query) -> Value {
    let answer = super::server(settings).and_then(|server| match what {
        Query::Status => Ok(status(&server)),
        Query::Models(kind) => models(&server, kind),
        Query::Catalog(kind) => catalog(&server, kind),
    });
    answer.unwrap_or_else(|e| json!({"server": null, "error": format!("{e:#}")}))
}

/// Which of the three.
#[derive(Debug, Clone, Copy)]
pub enum Query<'a> {
    Status,
    Models(Option<&'a str>),
    Catalog(Option<&'a str>),
}

// ---- rendering ----

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or("?")
}

fn bytes(v: &Value) -> Option<String> {
    v.as_u64().map(size)
}

fn rate(v: &Value) -> String {
    format!("{:.1}", v.as_f64().unwrap_or(0.0))
}

/// `1 request`, `3 requests`.
fn count(n: u64, what: &str) -> String {
    if n == 1 {
        format!("1 {what}")
    } else {
        format!("{n} {what}s")
    }
}

/// The lines of `/oxinfer status`, from [`status`]'s data.
pub fn status_lines(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let server = &v["server"];
    let role = match server["role"].as_str() {
        Some(role) => format!("{role} key"),
        None => "no key accepted".to_string(),
    };
    out.push(format!(
        "{} — {}, {role}",
        text(&server["label"]),
        text(&server["url"])
    ));
    if server["admin"] == false {
        out.push(
            "  read-only: no change is taken from anyone (no API key on a public listener)".into(),
        );
    }

    let health = &v["health"];
    if !health.is_null() {
        let warnings: Vec<String> = health["warnings"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|w| w.as_str().map_or_else(|| w.to_string(), str::to_string))
            .collect();
        if health["degraded"] == true {
            out.push(format!("health: degraded — {}", warnings.join("; ")));
        } else if !warnings.is_empty() {
            out.push(format!(
                "health: {} — {}",
                text(&health["status"]),
                warnings.join("; ")
            ));
        } else {
            out.push(format!("health: {}", text(&health["status"])));
        }
    }
    if let Some(line) = update_line(&v["update"]) {
        out.push(line);
    }

    let node = &v["cluster"];
    if !node.is_null() {
        let cluster = &node["cluster"];
        let members = cluster["members"].as_array().filter(|m| !m.is_empty());
        if let Some(members) = members {
            out.push(totals_line(&cluster["totals"]));
            out.push(if cluster["enabled"] == true {
                "members:".into()
            } else {
                "this server (not in a cluster):".into()
            });
            for m in members {
                out.extend(member_lines(m));
            }
        } else {
            // Not in a cluster (or a server that does not say): this one.
            out.push("this server (not in a cluster):".into());
            out.extend(member_lines(&lone_member(node, server)));
        }
    }

    let downloads = v["downloads"].as_array().cloned().unwrap_or_default();
    if !downloads.is_empty() {
        out.push("downloads:".into());
        for d in &downloads {
            out.push(format!("  {}", download_line(d)));
        }
    }
    let requests = v["requests"].as_array().cloned().unwrap_or_default();
    if !requests.is_empty() {
        out.push(format!(
            "{} in flight:",
            count(requests.len() as u64, "request")
        ));
        for r in &requests {
            out.push(format!("  {}", request_line(r)));
        }
    }
    for e in v["errors"].as_array().into_iter().flatten() {
        out.push(format!("could not read: {}", text(e)));
    }
    out
}

fn update_line(update: &Value) -> Option<String> {
    match update["state"].as_str()? {
        "available" => {
            let mut line = format!(
                "update: oxinfer {} is available ({})",
                text(&update["latest"]),
                text(&update["url"])
            );
            if update["can_update"] != true
                && let Some(cmd) = update["command"].as_str()
            {
                line.push_str(&format!("; run `{cmd}` on that machine"));
            }
            Some(line)
        }
        "up_to_date" => Some(format!(
            "update: {} is the latest",
            text(&update["current"])
        )),
        "checking" | "unknown" => None,
        state => {
            let why = update["error"]
                .as_str()
                .map(|e| format!(": {e}"))
                .unwrap_or_default();
            Some(format!("update: {state}{why}"))
        }
    }
}

fn totals_line(t: &Value) -> String {
    let m = &t["members"];
    let total = m["total"].as_u64().unwrap_or(0);
    let mut states = vec![format!("{} up", m["up"].as_u64().unwrap_or(0))];
    for state in ["down", "unreachable", "draining", "incompatible"] {
        if let Some(n) = m[state].as_u64().filter(|n| *n > 0) {
            states.push(format!("{n} {state}"));
        }
    }
    let mut line = format!(
        "cluster: {} ({})",
        count(total, "member"),
        states.join(", ")
    );
    if let (Some(all), Some(free)) = (
        bytes(&t["memory"]["total"]),
        bytes(&t["memory"]["for_models"]),
    ) {
        line.push_str(&format!(" · memory {all}, {free} free for models"));
    }
    if let Some(vram) = bytes(&t["vram"]["total"]) {
        line.push_str(&format!(" · VRAM {vram}"));
        if let Some(free) = bytes(&t["vram"]["free"]) {
            line.push_str(&format!(" ({free} free)"));
        }
    }
    line.push_str(&format!(
        " · {} tok/s · {}",
        rate(&t["tokens_per_sec"]),
        count(t["requests"].as_u64().unwrap_or(0), "request")
    ));
    line
}

/// A member made of what a server outside a cluster says of itself.
fn lone_member(node: &Value, server: &Value) -> Value {
    let loaded: Vec<Value> = node["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["loaded"] == true)
        .cloned()
        .collect();
    json!({
        "name": node["node"]["name"].as_str().or(server["hostname"].as_str()),
        "self": true,
        "state": "up",
        "version": node["version"],
        "device": node["device"],
        "memory": node["memory"],
        "load": node["load"],
        "upgrade": node["node"]["upgrade"],
        "models": loaded,
    })
}

/// A member: who, its device and memory, its load, what is loaded on it.
fn member_lines(m: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let name = text(&m["name"]);
    let this = if m["self"] == true {
        " (this server)"
    } else {
        ""
    };
    let mut head = format!("  {name}{this} · {}", text(&m["state"]));
    if let Some(v) = m["version"].as_str() {
        head.push_str(&format!(" · oxinfer {v}"));
    }
    let d = &m["device"];
    if let Some(backend) = d["backend"].as_str() {
        head.push_str(&format!(" · {backend}"));
        if let Some(name) = d["name"].as_str() {
            head.push_str(&format!(": {name}"));
        }
        if d["unified"] == true {
            head.push_str(" (unified memory)");
        }
    }
    out.push(head);
    if let Some(e) = m["error"].as_str() {
        out.push(format!("    error: {e}"));
    }

    let mem = &m["memory"];
    let mut memory = Vec::new();
    if let Some(budget) = bytes(&mem["budget"]) {
        memory.push(format!("budget {budget}"));
    }
    if let Some(free) = bytes(&mem["free"]) {
        memory.push(format!("{free} free for models"));
    }
    if let Some(total) = bytes(&mem["total"]) {
        memory.push(format!("{total} in the machine"));
    }
    let mut line = format!("    memory: {}", memory.join(", "));
    if let Some(vram) = bytes(&d["vram_total"]) {
        line.push_str(&format!(" · VRAM {vram}"));
        if let Some(free) = bytes(&d["vram_free"]) {
            line.push_str(&format!(" ({free} free)"));
        }
    }
    if !memory.is_empty() {
        out.push(line);
    }

    let load = &m["load"];
    if load.is_object() {
        let mut line = format!(
            "    load: {} tok/s (peak {}) · {}",
            rate(&load["tokens_per_sec"]),
            rate(&load["peak_tokens_per_sec"]),
            count(load["requests"].as_u64().unwrap_or(0), "request")
        );
        if let Some(n) = load["forwarding"].as_u64().filter(|n| *n > 0) {
            line.push_str(&format!(" · {n} forwarded"));
        }
        out.push(line);
    }

    let loaded: Vec<String> = m["models"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|model| {
            let mut parts = vec![text(&model["kind"]).to_string()];
            if let Some(mem) = bytes(&model["memory"]).filter(|_| model["memory"] != 0) {
                parts.push(mem);
            }
            if let Some(n) = model["requests"].as_u64().filter(|n| *n > 0) {
                parts.push(count(n, "request"));
            }
            if model["split"].is_object() {
                parts.push("split".into());
            }
            format!("{} ({})", text(&model["id"]), parts.join(", "))
        })
        .collect();
    if loaded.is_empty() {
        out.push("    loaded: nothing".into());
    } else {
        out.push("    loaded:".into());
        out.extend(loaded.into_iter().map(|l| format!("      {l}")));
    }

    let up = &m["upgrade"];
    match up["state"].as_str() {
        None | Some("current") => {}
        Some(state) => {
            let mut line = format!("    update: {state}");
            if let Some(newest) = up["newest"].as_str().or(up["published"].as_str()) {
                line.push_str(&format!(" (to {newest})"));
            }
            if let Some(why) = up["blocked"].as_str().or(up["note"].as_str()) {
                line.push_str(&format!(": {why}"));
            }
            out.push(line);
        }
    }
    out
}

/// One download: `dl-1 org/model on spark-1: downloading 42% (1.2 GB of
/// 2.9 GB), 35 MB/s, about 2 min left`.
pub fn download_line(d: &Value) -> String {
    let mut line = format!("{} {}", text(&d["id"]), text(&d["model"]));
    if let Some(member) = d["member"]["name"].as_str() {
        line.push_str(&format!(" on {member}"));
    }
    let status = text(&d["status"]);
    line.push_str(&format!(": {status}"));
    let (done, total) = (d["done"].as_u64(), d["total"].as_u64());
    if let (Some(done), Some(total)) = (done, total)
        && total > 0
    {
        let pct = done.min(total) * 100 / total;
        line.push_str(&format!(" {pct}% ({} of {})", size(done), size(total)));
    }
    if status == "downloading" {
        if let Some(speed) = d["speed"].as_f64().filter(|s| *s > 0.0) {
            line.push_str(&format!(", {}/s", size(speed as u64)));
        }
        if let Some(eta) = d["eta"].as_f64() {
            line.push_str(&format!(", {}", eta_words(eta)));
        }
    }
    if let Some(e) = d["error"].as_str() {
        line.push_str(&format!(" — {e}"));
    }
    line
}

fn eta_words(s: f64) -> String {
    match s {
        s if s >= 5400.0 => format!("about {:.0} h left", s / 3600.0),
        s if s >= 90.0 => format!("about {:.0} min left", s / 60.0),
        s => format!("about {s:.0} s left"),
    }
}

/// One request in flight: `req-4 image lodestones/Kromoss: generating, 26 s
/// · step 1 of 12 · from 127.0.0.1:46714 (curl/8.21.0)`.
pub fn request_line(r: &Value) -> String {
    let mut line = format!(
        "{} {} {}: {}, {:.0} s",
        text(&r["id"]),
        text(&r["kind"]),
        text(&r["model"]),
        text(&r["stage"]),
        r["elapsed"].as_f64().unwrap_or(0.0)
    );
    let of = |v: &Value, what: &str| {
        let (done, total) = (v["done"].as_u64()?, v["total"].as_u64()?);
        Some(format!(" · {what} {done} of {total}"))
    };
    match r["stage"].as_str() {
        Some("prompt") => line.push_str(&of(&r["prompt"], "prompt tokens").unwrap_or_default()),
        Some("downloading") => {
            if let (Some(done), Some(total)) = (
                r["download"]["done"].as_u64(),
                r["download"]["total"].as_u64(),
            ) {
                line.push_str(&format!(" · downloaded {} of {}", size(done), size(total)));
            }
        }
        _ => {}
    }
    if let Some(step) = of(&r["step"], "step") {
        line.push_str(&step);
    }
    if let Some(n) = r["tokens"].as_u64().filter(|n| *n > 0) {
        line.push_str(&format!(" · {n} tokens"));
        if let Some(rate) = r["tokens_per_sec"].as_f64() {
            line.push_str(&format!(" at {rate:.1} tok/s"));
        }
    }
    if let Some(client) = r["client"].as_str() {
        line.push_str(&format!(" · from {client}"));
        if let Some(agent) = r["user_agent"].as_str() {
            line.push_str(&format!(" ({agent})"));
        }
    }
    if r["cancelling"] == true {
        line.push_str(" · cancelling");
    }
    line
}

/// The lines of `/oxinfer requests`.
pub fn requests_lines(v: &Value) -> Vec<String> {
    let requests = v["requests"].as_array().cloned().unwrap_or_default();
    if requests.is_empty() {
        return vec!["no request in flight".into()];
    }
    let mut out = vec![format!(
        "{} in flight:",
        count(requests.len() as u64, "request")
    )];
    out.extend(requests.iter().map(|r| format!("  {}", request_line(r))));
    out
}

/// Where a model of `/v1/cluster/models` is, in words, and an order to
/// list them in: loaded first, what nobody has last.
fn whereabouts(m: &Value) -> (u8, String) {
    let names = |key: &str| -> String {
        let list: Vec<&str> = m[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x["name"].as_str())
            .collect();
        list.join(", ")
    };
    match m["state"].as_str() {
        Some("loaded_here") => (0, "loaded here".into()),
        Some("loaded") => (1, format!("loaded on {}", names("loaded"))),
        Some("split") => (1, "split between two members".into()),
        Some("loading") => (2, format!("loading on {}", names("loading"))),
        Some("disk_here") => (3, "on disk here".into()),
        Some("disk") => (4, format!("on disk on {}", names("disk"))),
        Some("listed") => (5, "listed, not downloaded".into()),
        Some(other) => (5, other.to_string()),
        // `/v1/models`: listed here.
        None if m["loaded"] == true => (0, "loaded".into()),
        None => (3, "listed".into()),
    }
}

/// The lines of `/oxinfer models`, from [`models`]'s data.
pub fn models_lines(v: &Value, kind: Option<&str>) -> Vec<String> {
    let mut list: Vec<(u8, String, &Value)> = v["models"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| {
            let (rank, place) = whereabouts(m);
            (rank, place, m)
        })
        .collect();
    let of = kind.map(|k| format!(" of kind {k}")).unwrap_or_default();
    if list.is_empty() {
        return vec![format!("no model{of} in the cluster")];
    }
    list.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| text(&a.2["id"]).cmp(text(&b.2["id"])))
    });
    let members: Vec<&str> = v["members"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["name"].as_str())
        .collect();
    let mut out = vec![if members.is_empty() {
        format!("{}{of}:", count(list.len() as u64, "model"))
    } else {
        format!(
            "{}{of} (members: {}):",
            count(list.len() as u64, "model"),
            members.join(", ")
        )
    }];
    let width = list
        .iter()
        .map(|(_, _, m)| text(&m["id"]).chars().count())
        .max()
        .unwrap_or(0)
        .min(56);
    for (_, place, m) in &list {
        let kind = m["kind"].as_str().unwrap_or("-");
        let mut line = format!("  {:<width$}  {kind:<13} {place}", text(&m["id"]));
        if let Some(s) = bytes(&m["size"]) {
            line.push_str(&format!(" · {s}"));
        }
        if m["usable"] == false {
            line.push_str(" · loads by hand only");
        }
        out.push(line);
    }
    let downloads = v["downloads"].as_array().cloned().unwrap_or_default();
    if !downloads.is_empty() {
        out.push("downloads:".into());
        out.extend(downloads.iter().map(|d| format!("  {}", download_line(d))));
    }
    out
}

/// The lines of `/oxinfer catalog`, from [`catalog`]'s data: by kind, the
/// smallest download first.
pub fn catalog_lines(v: &Value, kind: Option<&str>) -> Vec<String> {
    let models = v["models"].as_array().cloned().unwrap_or_default();
    let of = kind.map(|k| format!(" of kind {k}")).unwrap_or_default();
    if models.is_empty() {
        return vec![format!("no model{of} in the catalog")];
    }
    let kind_of = |m: &Value| {
        m["server_kind"]
            .as_str()
            .or(m["kind"].as_str())
            .unwrap_or("-")
            .to_string()
    };
    let mut kinds: Vec<String> = models.iter().map(kind_of).collect();
    kinds.sort();
    kinds.dedup();
    let on_disk = models.iter().filter(|m| m["on_disk"] == true).count();
    let mut out = vec![format!(
        "catalog: {}{of}, {on_disk} on disk here",
        count(models.len() as u64, "model")
    )];
    let width = models
        .iter()
        .map(|m| text(&m["model"]).chars().count())
        .max()
        .unwrap_or(0)
        .min(48);
    for k in kinds {
        out.push(format!("{k}:"));
        let mut of_kind: Vec<&Value> = models.iter().filter(|m| kind_of(m) == k).collect();
        of_kind.sort_by(|a, b| {
            let gb = |m: &Value| m["download_gb"].as_f64().unwrap_or(f64::MAX);
            gb(a).total_cmp(&gb(b))
        });
        for m in of_kind {
            let mut line = format!("  {:<width$}", text(&m["model"]));
            if let Some(p) = m["params_b"].as_f64() {
                let params = if p >= 1.0 {
                    format!("{p:.1}B")
                } else {
                    format!("{:.0}M", p * 1000.0)
                };
                line.push_str(&format!(" {params:>6}"));
            }
            if let Some(gb) = m["download_gb"].as_f64() {
                line.push_str(&format!(" {:>8}", size((gb * 1e9) as u64)));
            }
            if m["on_disk"] == true {
                line.push_str(" · on disk");
            }
            let variants = m["variants"].as_array().cloned().unwrap_or_default();
            let best = variants
                .iter()
                .find(|x| x["recommended"] == true)
                .or(variants.first());
            if let Some(tok) = best.and_then(|x| x["decode_tok_s"].as_f64()) {
                line.push_str(&format!(" · ~{tok:.0} tok/s"));
            }
            if variants.len() > 1 {
                line.push_str(&format!(" · {} variants", variants.len()));
            }
            if m["servable"] == false {
                line.push_str(" · not served here");
            }
            if let Some(note) = m["note"].as_str().filter(|n| !n.is_empty()) {
                line.push_str(&format!(" — {}", crate::events::truncate(note, 70).0));
            }
            out.push(line);
        }
    }
    let presets = v["presets"].as_array().cloned().unwrap_or_default();
    if !presets.is_empty() {
        out.push("presets:".into());
        for p in &presets {
            let cached = if p["base_cached"] == true {
                ", on disk"
            } else {
                ""
            };
            let mut line = format!("  {} ({}{cached})", text(&p["id"]), text(&p["base"]));
            if let Some(note) = p["note"].as_str().filter(|n| !n.is_empty()) {
                line.push_str(&format!(" — {}", crate::events::truncate(note, 70).0));
            }
            out.push(line);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `GET /v1/cluster` of oxinfer 0.0.27, cut down: one member, two models
    /// loaded, one busy.
    fn node() -> Value {
        json!({
            "object": "cluster.node", "version": "0.0.27",
            "memory": {"budget": 215621035616u64, "free": 193849974784u64, "total": 269526294528u64},
            "models": [
                {"id": "lodestones/Kromoss", "kind": "image", "loaded": true, "memory": 27469175245u64, "requests": 1},
                {"id": "isaiahbjork/orpheus", "kind": null, "loaded": false, "memory": 0}
            ],
            "node": {"id": "772c", "name": "shiro", "upgrade": {"state": "current"}},
            "device": {"backend": "cuda", "name": "NVIDIA RTX PRO 6000", "unified": false,
                       "vram_total": 101970345984u64, "vram_free": null},
            "load": {"requests": 1, "forwarding": 0, "tokens_per_sec": 0.9, "peak_tokens_per_sec": 12.25},
            "cluster": {
                "enabled": true,
                "members": [{
                    "id": "772c", "name": "shiro", "self": true, "state": "up", "error": null,
                    "version": "0.0.27",
                    "device": {"backend": "cuda", "name": "NVIDIA RTX PRO 6000", "unified": false,
                               "vram_total": 101970345984u64, "vram_free": null},
                    "memory": {"budget": 215621035616u64, "free": 193849974784u64, "total": 269526294528u64},
                    "load": {"requests": 1, "forwarding": 0, "tokens_per_sec": 0.9, "peak_tokens_per_sec": 12.25},
                    "upgrade": {"state": "waiting", "newest": "0.0.28", "note": "a request runs"},
                    "models": [
                        {"id": "sentence-transformers/all-MiniLM-L6-v2", "kind": "embedding", "memory": 90868376, "requests": 0, "split": null},
                        {"id": "lodestones/Kromoss", "kind": "image", "memory": 27469175245u64, "requests": 1, "split": null}
                    ]
                }, {
                    "id": "57fb", "name": "spark-1", "self": false, "state": "unreachable",
                    "error": "no route to host", "models": []
                }],
                "totals": {
                    "members": {"total": 2, "up": 1, "down": 0, "unreachable": 1, "draining": 0, "incompatible": 0},
                    "memory": {"total": 269526294528u64, "for_models": 193849974784u64},
                    "vram": {"total": 101970345984u64, "free": null},
                    "requests": 1, "tokens_per_sec": 0.9
                }
            }
        })
    }

    fn server() -> Value {
        json!({"label": "oxinfer 0.0.27 on shiro (local)", "provider": "local",
               "url": "http://127.0.0.1:10000", "admin": true, "role": "admin"})
    }

    #[test]
    fn status_shows_members_loads_downloads_and_health() {
        let v = json!({
            "server": server(),
            "cluster": node(),
            "health": {"status": "degraded", "degraded": true, "warnings": ["the GPU is gone"]},
            "update": {"state": "available", "latest": "0.0.28", "current": "0.0.27",
                       "url": "https://github.com/KarpelesLab/oxinfer/releases/tag/v0.0.28",
                       "can_update": false, "command": "oxinfer --update"},
            "downloads": [{"id": "dl-1", "model": "taobao-mnn/MNN-Pocket-0.3B", "status": "downloading",
                           "done": 363956952, "total": 727913905, "speed": 35000000.0, "eta": 10.4,
                           "error": null, "member": {"name": "shiro", "self": true}}],
            "requests": [{"id": "req-4", "kind": "image", "model": "lodestones/Kromoss",
                          "stage": "generating", "elapsed": 26.4, "step": {"done": 1, "total": 12},
                          "tokens": 0, "client": "127.0.0.1:46714", "user_agent": "curl/8.21.0",
                          "cancelling": false}],
            "errors": [],
        });
        let lines = status_lines(&v);
        let text = lines.join("\n");
        assert_eq!(
            lines[0],
            "oxinfer 0.0.27 on shiro (local) — http://127.0.0.1:10000, admin key"
        );
        for want in [
            "health: degraded — the GPU is gone",
            "update: oxinfer 0.0.28 is available (https://github.com/KarpelesLab/oxinfer/releases/tag/v0.0.28); run `oxinfer --update` on that machine",
            "cluster: 2 members (1 up, 1 unreachable) · memory 269.5 GB, 193.8 GB free for models · VRAM 102.0 GB · 0.9 tok/s · 1 request",
            "  shiro (this server) · up · oxinfer 0.0.27 · cuda: NVIDIA RTX PRO 6000",
            "    memory: budget 215.6 GB, 193.8 GB free for models, 269.5 GB in the machine · VRAM 102.0 GB",
            "    load: 0.9 tok/s (peak 12.2) · 1 request",
            "      lodestones/Kromoss (image, 27.5 GB, 1 request)",
            "    update: waiting (to 0.0.28): a request runs",
            "  spark-1 · unreachable",
            "    error: no route to host",
            "  dl-1 taobao-mnn/MNN-Pocket-0.3B on shiro: downloading 49% (364 MB of 728 MB), 35 MB/s, about 10 s left",
            "  req-4 image lodestones/Kromoss: generating, 26 s · step 1 of 12 · from 127.0.0.1:46714 (curl/8.21.0)",
        ] {
            assert!(
                lines.iter().any(|l| l == want),
                "missing {want:?} in\n{text}"
            );
        }
    }

    #[test]
    fn a_server_outside_a_cluster_is_shown_alone() {
        let mut lone = node();
        lone["cluster"] = json!({"enabled": false, "members": []});
        let v = json!({"server": server(), "cluster": lone, "health": {"status": "ok", "degraded": false, "warnings": []},
                       "update": null, "downloads": [], "requests": [], "errors": ["GET /api/web/update: HTTP 403: no"]});
        let lines = status_lines(&v);
        assert!(lines.contains(&"health: ok".to_string()), "{lines:#?}");
        assert!(lines.contains(&"this server (not in a cluster):".to_string()));
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("  shiro (this server) · up"))
        );
        assert!(
            lines.contains(&"      lodestones/Kromoss (image, 27.5 GB, 1 request)".to_string())
        );
        assert!(!lines.iter().any(|l| l.contains("orpheus")), "not loaded");
        assert_eq!(
            lines.last().unwrap(),
            "could not read: GET /api/web/update: HTTP 403: no"
        );
    }

    #[test]
    fn models_are_listed_loaded_first_with_where_and_size() {
        let v = json!({
            "members": [{"name": "shiro"}, {"name": "spark-1"}],
            "models": [
                {"id": "Qwen/Qwen3-0.6B", "kind": "chat", "state": "disk_here", "size": 1514733679, "usable": true},
                {"id": "isaiahbjork/orpheus", "kind": null, "state": "listed", "size": null},
                {"id": "big", "kind": "chat", "state": "disk", "size": 3834152,
                 "disk": [{"name": "spark-1", "self": false}], "usable": false},
                {"id": "lodestones/Kromoss", "kind": "image", "state": "loaded_here", "size": 27469175245u64},
            ],
            "downloads": [],
        });
        let lines = models_lines(&v, None);
        assert_eq!(
            lines,
            [
                "4 models (members: shiro, spark-1):",
                "  lodestones/Kromoss   image         loaded here · 27.5 GB",
                "  Qwen/Qwen3-0.6B      chat          on disk here · 1.5 GB",
                "  big                  chat          on disk on spark-1 · 4 MB · loads by hand only",
                "  isaiahbjork/orpheus  -             listed, not downloaded",
            ]
        );
        let none = json!({"models": []});
        assert_eq!(
            models_lines(&none, Some("ocr")),
            ["no model of kind ocr in the cluster"]
        );
    }

    #[test]
    fn the_catalog_is_grouped_by_kind_smallest_first() {
        let v = json!({
            "models": [
                {"model": "big/chat", "kind": "chat", "params_b": 27.0, "download_gb": 55.6, "on_disk": true,
                 "variants": [{"recommended": true, "decode_tok_s": 40.2}, {"recommended": false}]},
                {"model": "taobao-mnn/MNN-Pocket-0.3B", "kind": "chat", "params_b": 0.36, "download_gb": 0.72,
                 "on_disk": false, "note": "a small Qwen3 without a thinking block",
                 "variants": [{"recommended": true, "decode_tok_s": 417.076}]},
                {"model": "lodestones/Kromoss", "kind": "image", "server_kind": "image", "download_gb": 27.5,
                 "on_disk": true, "variants": []},
            ],
            "presets": [{"id": "kromoss", "base": "lodestones/Kromoss", "base_cached": true,
                         "note": "the full model"}],
        });
        assert_eq!(
            catalog_lines(&v, None),
            [
                "catalog: 3 models, 2 on disk here",
                "chat:",
                "  taobao-mnn/MNN-Pocket-0.3B   360M   720 MB · ~417 tok/s — a small Qwen3 without a thinking block",
                "  big/chat                    27.0B  55.6 GB · on disk · ~40 tok/s · 2 variants",
                "image:",
                "  lodestones/Kromoss          27.5 GB · on disk",
                "presets:",
                "  kromoss (lodestones/Kromoss, on disk) — the full model",
            ]
        );
    }

    #[test]
    fn requests_and_downloads_read_as_lines() {
        let none = json!({"requests": []});
        assert_eq!(requests_lines(&none), ["no request in flight"]);
        let v = json!({"requests": [{"id": "req-9", "kind": "chat", "model": "q", "stage": "prompt",
                                     "elapsed": 3.0, "prompt": {"done": 512, "total": 1219}}]});
        assert_eq!(
            requests_lines(&v),
            [
                "1 request in flight:",
                "  req-9 chat q: prompt, 3 s · prompt tokens 512 of 1219"
            ]
        );
        let failed = json!({"id": "dl-2", "model": "m", "status": "error", "done": 0, "total": null,
                            "error": "HTTP 404"});
        assert_eq!(download_line(&failed), "dl-2 m: error — HTTP 404");
    }

    /// Managing takes an admin key on a server that can be managed, and
    /// the refusal says which is missing.
    #[test]
    fn only_an_admin_manages() {
        let server = |info: Value| Server {
            provider: std::sync::Arc::new(crate::provider::Provider::from_env(
                "http://h:1/v1".into(),
                None,
            )),
            root: "http://h:1".into(),
            info,
        };
        let refusal = |info| format!("{:#}", require_admin(&server(info)).unwrap_err());
        assert!(require_admin(&server(json!({"admin": true, "role": "admin"}))).is_ok());
        assert!(refusal(json!({"admin": true, "role": "user"})).contains("is a user key"));
        assert!(refusal(json!({"admin": true, "role": null})).contains("sends no key"));
        assert!(refusal(json!({"admin": false, "role": "admin"})).contains("read-only"));
    }
}
