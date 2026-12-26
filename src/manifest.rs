//! Environment manifest (R3): what configuration a session ran under, from config files
//! plus session evidence (transcript listings, OTel environment events), and a diff
//! against a declared configuration.
//!
//! Only names, versions, flags and hook commands are read from config files. Nothing else
//! from `.claude.json` (which also holds account data) is ever read into the manifest.

use crate::cc::transcript::ParsedSession;
use crate::util::{canonical_json, sha256_hex};
use anyhow::{Context, Result};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

pub struct Inputs<'a> {
    pub session: &'a ParsedSession,
    pub config_dir: PathBuf,
    /// project root; defaults to the session cwd
    pub project_dir: Option<PathBuf>,
    /// how `config_dir` was chosen (transcript path, flag, environment)
    pub config_dir_basis: String,
    /// OTel-derived environment for this session (`session_env.json`), if ingested
    pub otel_env: Option<Value>,
}

fn read_json(p: &Path) -> Option<Value> {
    serde_json::from_str(&fs::read_to_string(p).ok()?).ok()
}

/// Top-level `key: value` pairs of a Markdown file's YAML frontmatter.
pub fn frontmatter(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return out;
    }
    for l in lines {
        if l.trim() == "---" {
            break;
        }
        if l.starts_with(' ') || l.starts_with('\t') {
            continue;
        }
        if let Some((k, v)) = l.split_once(':') {
            let v = v.trim().trim_matches(|c| c == '"' || c == '\'');
            if !v.is_empty() && v != "|" && v != ">" {
                out.insert(k.trim().to_string(), v.to_string());
            }
        }
    }
    out
}

fn agents_in(dir: &Path, source: &str, out: &mut BTreeMap<String, Value>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut files: Vec<PathBuf> = rd
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("md"))
        .collect();
    files.sort();
    for f in files {
        let fm = frontmatter(&fs::read_to_string(&f).unwrap_or_default());
        let name = fm.get("name").cloned().unwrap_or_else(|| {
            f.file_stem()
                .and_then(|x| x.to_str())
                .unwrap_or("")
                .to_string()
        });
        out.insert(
            name,
            json!({"model": fm.get("model"), "effort": fm.get("effort"), "source": source}),
        );
    }
}

/// True if a config string looks like it carries a credential: an env assignment or flag
/// whose name mentions a secret, an auth header, a well-known token prefix, or URL userinfo.
fn looks_secret(s: &str) -> bool {
    use regex::Regex;
    use std::sync::OnceLock;
    static R: OnceLock<Regex> = OnceLock::new();
    let r = R.get_or_init(|| {
        Regex::new(
            r"(?i)([A-Z0-9_]*(TOKEN|SECRET|PASSWORD|PASSWD|API_?KEY|ACCESS_?KEY|AUTH)[A-Z0-9_]*\s*=)|(--?(token|password|api[-_]?key|secret)[\s=])|(authorization\s*:)|(bearer\s+\S)|(\b(sk|pk|ghp|gho|ghs|github_pat|xox[abp])[-_][A-Za-z0-9_\-]{8,})|(://[^/\s:@]+:[^/\s@]+@)",
        )
        .expect("valid regex")
    });
    r.is_match(s)
}

/// A hook command as recorded in the manifest: verbatim unless it looks like it embeds a
/// credential, in which case only its length and a short hash are kept (a change stays
/// detectable without storing the secret).
fn hook_command(cmd: Option<&Value>) -> Value {
    match cmd.and_then(|c| c.as_str()) {
        Some(c) if looks_secret(c) => Value::String(format!(
            "<redacted:len:{}:sha256:{}>",
            crate::util::char_len(c),
            &sha256_hex(c.as_bytes())[..12]
        )),
        _ => cmd.cloned().unwrap_or(Value::Null),
    }
}

fn hooks_of(layer: &str, settings: &Value, out: &mut Vec<Value>) {
    let Some(h) = settings.get("hooks").and_then(|h| h.as_object()) else {
        return;
    };
    for (event, groups) in h {
        for g in groups.as_array().into_iter().flatten() {
            let matcher = g.get("matcher").and_then(|m| m.as_str()).unwrap_or("");
            for hk in g
                .get("hooks")
                .and_then(|x| x.as_array())
                .into_iter()
                .flatten()
            {
                out.push(json!({
                    "layer": layer,
                    "event": event,
                    "matcher": matcher,
                    "type": hk.get("type"),
                    "command": hook_command(hk.get("command")),
                }));
            }
        }
    }
}

fn mcp_names(v: Option<&Value>, out: &mut BTreeSet<String>) {
    if let Some(o) = v.and_then(|x| x.as_object()) {
        out.extend(o.keys().cloned());
    }
}

/// The `installed_plugins.json` record of a plugin: the entry for this project
/// (`projectPath`), else the user-scope entry, else the first one.
fn installed_entry<'a>(ip: &'a Value, id: &str, project: Option<&Path>) -> Option<&'a Value> {
    let all = ip.get("plugins")?.get(id)?.as_array()?;
    let proj = project.map(|p| p.display().to_string());
    all.iter()
        .find(|e| {
            proj.is_some() && e.get("projectPath").and_then(|x| x.as_str()) == proj.as_deref()
        })
        .or_else(|| {
            all.iter()
                .find(|e| e.get("scope").and_then(|x| x.as_str()) == Some("user"))
        })
        .or_else(|| all.first())
}

/// A plugin's installed directory: the record's `installPath` when it exists, else
/// `<config>/plugins/cache/<marketplace>/<name>/<version>` (records copied between config
/// dirs can point at another config dir).
fn plugin_dir(config_dir: &Path, id: &str, rec: Option<&Value>) -> (Option<PathBuf>, String) {
    let ip = rec
        .and_then(|e| e.get("installPath"))
        .and_then(|x| x.as_str());
    if let Some(p) = ip.map(PathBuf::from).filter(|p| p.is_dir()) {
        return (Some(p), "installPath".into());
    }
    let ver = rec.and_then(|e| e.get("version")).and_then(|x| x.as_str());
    if let (Some((name, mkt)), Some(ver)) = (id.rsplit_once('@'), ver) {
        let p = config_dir
            .join("plugins/cache")
            .join(mkt)
            .join(name)
            .join(ver);
        if p.is_dir() {
            return (Some(p), "config cache (installPath missing)".into());
        }
    }
    (
        None,
        "not found (installPath and config cache missing)".into(),
    )
}

enum PluginFile {
    Path(PathBuf),
    Inline(Value),
}

/// Config files of one kind in a plugin dir: the default files that exist, plus what
/// `.claude-plugin/plugin.json` declares under `key` (a path, a list of paths, or an inline
/// object). A file referenced twice is read once.
fn plugin_files(dir: &Path, key: &str, defaults: &[&str]) -> Vec<PluginFile> {
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    let mut out = Vec::new();
    let mut add = |p: PathBuf, out: &mut Vec<PluginFile>| {
        if p.is_file() && seen.insert(p.canonicalize().unwrap_or(p.clone())) {
            out.push(PluginFile::Path(p));
        }
    };
    for d in defaults {
        add(dir.join(d), &mut out);
    }
    let pj = read_json(&dir.join(".claude-plugin/plugin.json"));
    match pj.as_ref().and_then(|v| v.get(key)) {
        Some(Value::String(p)) => add(dir.join(p.trim_start_matches("./")), &mut out),
        Some(Value::Array(ps)) => {
            for p in ps.iter().filter_map(|x| x.as_str()) {
                add(dir.join(p.trim_start_matches("./")), &mut out);
            }
        }
        Some(v @ Value::Object(_)) => out.push(PluginFile::Inline(v.clone())),
        _ => {}
    }
    out
}

/// OTel `hook_source` for a manifest hook layer.
fn hook_source(layer: &str) -> &str {
    match layer {
        "user" => "userSettings",
        "project" => "projectSettings",
        "local" => "localSettings",
        l if l.starts_with("plugin:") => "pluginHook",
        other => other,
    }
}

/// Reconcile config-file hooks and MCP servers with what OTel saw the session register
/// and connect. Counts are compared per (source, event) for hooks and per scope for MCP;
/// a plugin's OTel `plugin_id_hash` is named only when its hook events match exactly one
/// enabled plugin. Config files are read now, not as of the session, so a difference can
/// also be configuration drift.
fn reconcile(
    oe: &Value,
    hooks: &[Value],
    mcp_scope: &BTreeMap<&str, BTreeSet<String>>,
    plugin_mcp: &BTreeMap<String, BTreeSet<String>>,
    session_mcp: &BTreeSet<String>,
    flags: &mut Vec<Value>,
) -> Value {
    let st = |v: &Value, k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let n = |v: &Value| v.get("count").and_then(|x| x.as_i64()).unwrap_or(1);
    // hooks: (source, event) -> (config, otel)
    let mut by: BTreeMap<(String, String), (i64, i64)> = BTreeMap::new();
    let mut cfg_plugin: BTreeMap<String, BTreeMap<String, i64>> = BTreeMap::new();
    for h in hooks {
        let layer = st(h, "layer");
        let ev = st(h, "event");
        by.entry((hook_source(&layer).to_string(), ev.clone()))
            .or_default()
            .0 += 1;
        if let Some(id) = layer.strip_prefix("plugin:") {
            *cfg_plugin
                .entry(id.to_string())
                .or_default()
                .entry(ev)
                .or_default() += 1;
        }
    }
    let mut otel_plugin: BTreeMap<String, BTreeMap<String, i64>> = BTreeMap::new();
    let mut otel_total = 0;
    for h in oe["hooks_registered"].as_array().into_iter().flatten() {
        let (src, ev, c) = (st(h, "hook_source"), st(h, "hook_event"), n(h));
        otel_total += c;
        by.entry((src.clone(), ev.clone())).or_default().1 += c;
        if src == "pluginHook" {
            let hash = h
                .get("plugin_id_hash")
                .and_then(|x| x.as_str())
                .unwrap_or("?");
            *otel_plugin
                .entry(hash.to_string())
                .or_default()
                .entry(ev)
                .or_default() += c;
        }
    }
    let mut rows = Vec::new();
    let (mut explained, mut unexplained, mut not_in_otel) = (0, Vec::new(), Vec::new());
    for ((src, ev), (c, o)) in &by {
        explained += c.min(o);
        rows.push(json!({"source": src, "event": ev, "config": c, "otel": o}));
        if o > c {
            unexplained.push(json!({"source": src, "event": ev, "count": o - c}));
        } else if c > o {
            not_in_otel.push(json!({"source": src, "event": ev, "count": c - o}));
        }
    }
    let plugins_by_hash: Vec<Value> = otel_plugin
        .iter()
        .map(|(hash, evs)| {
            let cands: Vec<&String> = cfg_plugin
                .iter()
                .filter(|(_, c)| *c == evs)
                .map(|(id, _)| id)
                .collect();
            json!({
                "plugin_id_hash": hash,
                "events": evs,
                "plugin": (cands.len() == 1).then(|| cands[0].clone()),
                "candidates": cands,
            })
        })
        .collect();
    if !unexplained.is_empty() || !not_in_otel.is_empty() {
        flags.push(json!({
            "check": "hooks_config_vs_otel_hook_registered",
            "otel_unexplained": unexplained.clone(), "config_not_registered": not_in_otel.clone(),
            "note": "config files are read now, not as of the session; differences can be drift"
        }));
    }

    // MCP: connected servers per (scope, is_plugin) vs config names per scope
    let mut otel_mcp: BTreeMap<String, i64> = BTreeMap::new();
    for m in oe["mcp_connections"].as_array().into_iter().flatten() {
        if st(m, "status") != "connected" {
            continue;
        }
        let plugin = m.get("is_plugin").and_then(|x| x.as_bool()) == Some(true);
        let scope = if plugin {
            "plugin".to_string()
        } else {
            st(m, "server_scope")
        };
        *otel_mcp.entry(scope).or_default() += n(m);
    }
    let mut cfg_mcp: BTreeMap<String, i64> = mcp_scope
        .iter()
        .map(|(k, v)| (k.to_string(), v.len() as i64))
        .collect();
    cfg_mcp.insert(
        "plugin".into(),
        plugin_mcp.values().map(|v| v.len() as i64).sum(),
    );
    // claude.ai connectors are not in config files; the transcript names those that sent
    // instructions
    let all_cfg: BTreeSet<&String> = mcp_scope
        .values()
        .chain(plugin_mcp.values())
        .flatten()
        .collect();
    let session_only: Vec<&String> = session_mcp
        .iter()
        .filter(|x| !all_cfg.contains(x))
        .collect();
    let mut keys: BTreeSet<String> = otel_mcp.keys().cloned().collect();
    keys.extend(cfg_mcp.keys().cloned());
    let mut mcp_rows = Vec::new();
    let mut mcp_mismatch = Vec::new();
    for k in keys {
        let (c, o) = (
            cfg_mcp.get(&k).copied().unwrap_or(0),
            otel_mcp.get(&k).copied().unwrap_or(0),
        );
        mcp_rows.push(json!({"scope": k, "config": c, "otel_connected": o}));
        if c != o && k != "claudeai" {
            mcp_mismatch.push(json!({"scope": k, "config": c, "otel_connected": o}));
        }
    }
    if !mcp_mismatch.is_empty() {
        flags.push(json!({
            "check": "mcp_config_vs_otel_connected",
            "mismatches": mcp_mismatch,
            "note": "config files are read now, not as of the session; differences can be drift"
        }));
    }
    // connected claude.ai connectors that no evidence names (they sent no instructions)
    let claudeai_named = session_only
        .iter()
        .filter(|x| x.starts_with("claude.ai "))
        .count() as i64;
    let claudeai_unnamed = (otel_mcp.get("claudeai").copied().unwrap_or(0) - claudeai_named).max(0);
    json!({
        "hooks": {
            "otel_registered": otel_total,
            "config": hooks.len(),
            "explained": explained,
            "by_source_event": rows,
            "otel_unexplained": unexplained,
            "config_not_registered": not_in_otel,
            "plugins_by_hash": plugins_by_hash,
        },
        "mcp": {
            "by_scope": mcp_rows,
            "claudeai_named_in_transcript": session_only,
            "claudeai_unnamed": claudeai_unnamed,
        },
    })
}

pub fn build(inp: &Inputs) -> Result<Value> {
    let s = inp.session;
    let project = inp
        .project_dir
        .clone()
        .or_else(|| s.session.cwd.as_ref().map(PathBuf::from));
    // A bench run declares its config dir and settings layers as OTel resource attributes
    // (`bench.config_dir`, `bench.setting_sources`, `bench.isolated`). When present they
    // are used exactly, because the transcript location does not show the isolation.
    let declared = |k: &str| -> Option<String> {
        let vals = inp.otel_env.as_ref()?.get("resource")?.get(k)?.as_array()?;
        match vals.as_slice() {
            [Value::String(v)] => Some(v.clone()),
            _ => None,
        }
    };
    let (config_dir, config_dir_basis) = match declared("bench.config_dir") {
        Some(d) => (PathBuf::from(d), "bench_declared".to_string()),
        None => (inp.config_dir.clone(), inp.config_dir_basis.clone()),
    };
    let (active, sources_basis): (Vec<String>, &str) = match declared("bench.setting_sources") {
        Some(list) => (
            list.split(',')
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect(),
            "bench_declared",
        ),
        None => (
            vec!["user".into(), "project".into(), "local".into()],
            "all layers (default)",
        ),
    };
    let mut layers: Vec<(String, PathBuf)> = Vec::new();
    for l in &active {
        match l.as_str() {
            "user" => layers.push(("user".into(), config_dir.join("settings.json"))),
            "project" => {
                if let Some(p) = &project {
                    layers.push(("project".into(), p.join(".claude/settings.json")));
                }
            }
            "local" => {
                if let Some(p) = &project {
                    layers.push(("local".into(), p.join(".claude/settings.local.json")));
                }
            }
            _ => {}
        }
    }

    let mut sources = Vec::new();
    let mut plugins: BTreeMap<String, Value> = BTreeMap::new();
    let mut hooks = Vec::new();
    let mut model = Value::Null;
    let mut effort_level = Value::Null;
    for (layer, path) in &layers {
        let v = read_json(path);
        sources.push(
            json!({"layer": layer, "path": path.display().to_string(), "present": v.is_some()}),
        );
        let Some(v) = v else { continue };
        if let Some(ep) = v.get("enabledPlugins").and_then(|x| x.as_object()) {
            for (k, on) in ep {
                plugins.insert(
                    k.clone(),
                    json!({"enabled": on.as_bool().unwrap_or(false), "layer": layer}),
                );
            }
        }
        hooks_of(layer, &v, &mut hooks);
        if let Some(m) = v.get("model") {
            model = m.clone();
        }
        if let Some(e) = v.get("effortLevel") {
            effort_level = e.clone();
        }
    }
    // Enabled plugins: install record, install dir, hooks and MCP servers they bring.
    let installed = read_json(&config_dir.join("plugins/installed_plugins.json"));
    let mut plugin_mcp: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (id, p) in plugins.iter_mut() {
        let rec = installed
            .as_ref()
            .and_then(|ip| installed_entry(ip, id, project.as_deref()));
        p["version"] = rec
            .and_then(|e| e.get("version"))
            .cloned()
            .unwrap_or(Value::Null);
        if p["enabled"].as_bool() != Some(true) {
            continue;
        }
        p["install_scope"] = rec
            .and_then(|e| e.get("scope"))
            .cloned()
            .unwrap_or(Value::Null);
        let (dir, basis) = plugin_dir(&config_dir, id, rec);
        p["install_dir"] = json!(dir.as_ref().map(|d| d.display().to_string()));
        p["install_dir_basis"] = json!(basis);
        let Some(dir) = dir else { continue };
        let layer = format!("plugin:{id}");
        let n_before = hooks.len();
        for f in plugin_files(&dir, "hooks", &["hooks/hooks.json"]) {
            match f {
                PluginFile::Path(path) => {
                    if let Some(v) = read_json(&path) {
                        hooks_of(&layer, &v, &mut hooks);
                    }
                }
                PluginFile::Inline(v) => {
                    let v = if v.get("hooks").is_some() {
                        v
                    } else {
                        json!({ "hooks": v })
                    };
                    hooks_of(&layer, &v, &mut hooks);
                }
            }
        }
        p["hooks"] = json!(hooks.len() - n_before);
        let names = plugin_mcp.entry(id.clone()).or_default();
        for f in plugin_files(&dir, "mcpServers", &[".mcp.json"]) {
            let v = match f {
                PluginFile::Path(path) => read_json(&path).unwrap_or(Value::Null),
                PluginFile::Inline(v) => v,
            };
            // `{ "mcpServers": { name: … } }` or flat `{ name: … }`
            mcp_names(v.get("mcpServers").or(Some(&v)), names);
        }
        p["mcp_servers"] = json!(names);
    }
    hooks.sort_by_key(canonical_json);

    // MCP servers: names only, per config scope (OTel `server_scope` names)
    let mut mcp_scope: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    // the global config: `~/.claude.json` for the default `~/.claude` dir, else
    // `<config_dir>/.claude.json` (CLAUDE_CONFIG_DIR). Only MCP server names are read.
    let default_dir = config_dir.file_name().and_then(|n| n.to_str()) == Some(".claude");
    let claude_json = if default_dir {
        [
            config_dir.with_file_name(".claude.json"),
            config_dir.join(".claude.json"),
        ]
    } else {
        [
            config_dir.join(".claude.json"),
            config_dir.with_file_name(".claude.json"),
        ]
    };
    let global_config = claude_json.iter().find(|p| p.is_file()).cloned();
    if let Some(cj) = global_config.as_deref().and_then(read_json) {
        mcp_names(cj.get("mcpServers"), mcp_scope.entry("user").or_default());
        if let Some(p) = &project {
            let key = p.display().to_string();
            mcp_names(
                cj.get("projects")
                    .and_then(|x| x.get(&key))
                    .and_then(|x| x.get("mcpServers")),
                mcp_scope.entry("local").or_default(),
            );
        }
    }
    if let Some(p) = &project {
        if let Some(m) = read_json(&p.join(".mcp.json")) {
            mcp_names(m.get("mcpServers"), mcp_scope.entry("project").or_default());
        }
    }
    let mcp_config: BTreeSet<String> = mcp_scope.values().flatten().cloned().collect();

    let mut agents = BTreeMap::new();
    agents_in(&config_dir.join("agents"), "user", &mut agents);
    if let Some(p) = &project {
        agents_in(&p.join(".claude/agents"), "project", &mut agents);
    }

    // per-agent effort observed in the session
    let mut by_type: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut main_effort: Option<(String, i64)> = None;
    for a in &s.agents {
        let Some(counts) = s.evidence.efforts.get(&a.agent_id) else {
            continue;
        };
        if a.agent_id == a.session_id {
            for (e, n) in counts {
                if main_effort.as_ref().is_none_or(|(_, m)| n > m) {
                    main_effort = Some((e.clone(), *n));
                }
            }
        } else {
            let t = a.agent_type.clone().unwrap_or_else(|| "subagent".into());
            by_type.entry(t).or_default().extend(counts.keys().cloned());
        }
    }

    let trellis_version = project
        .as_ref()
        .and_then(|p| fs::read_to_string(p.join(".trellis/.version")).ok())
        .map(|v| v.trim().to_string());

    // Telemetry as the session itself shows it (never hl's own process environment):
    // ingested OTel data for this session is the evidence that an exporter ran.
    let telemetry = match &inp.otel_env {
        Some(oe) => json!({
            "observed": true,
            "basis": "OTel data ingested for this session",
            "service_version": oe["cli_version"],
            "resource": oe.get("resource").cloned().unwrap_or(json!({})),
            "events": oe.get("events").cloned().unwrap_or(json!({})),
            "spans": oe.get("spans").cloned().unwrap_or(json!({})),
        }),
        None => json!({
            "observed": false,
            "basis": "no OTel data ingested for this session (not evidence that telemetry was off)",
        }),
    };

    let enabled: Vec<&String> = plugins
        .iter()
        .filter(|(_, v)| v["enabled"].as_bool() == Some(true))
        .map(|(k, _)| k)
        .collect();
    let mut flags = Vec::new();
    let reconciliation = match &inp.otel_env {
        Some(oe) => reconcile(
            oe,
            &hooks,
            &mcp_scope,
            &plugin_mcp,
            &s.evidence.mcp_servers,
            &mut flags,
        ),
        None => Value::Null,
    };
    if let Some(oe) = &inp.otel_env {
        let loaded: Vec<&Value> = oe["plugins_loaded"]
            .as_array()
            .into_iter()
            .flatten()
            .collect();
        let n_loaded = loaded.len();
        // built-in plugins (marketplace `builtin`, e.g. default-bundle) are not in settings
        let n_builtin = loaded
            .iter()
            .filter(|p| p["marketplace.name"].as_str() == Some("builtin"))
            .count();
        if n_loaded - n_builtin != enabled.len() {
            flags.push(json!({
                "check": "plugins_enabled_vs_otel_plugin_loaded",
                "config": enabled.len(), "otel": n_loaded, "otel_builtin": n_builtin,
                "note": "OTel anonymizes third-party plugin names; compare counts and hashes. Config files are read now, not as of the session; differences can be drift"
            }));
        }
        let otel_versions: Vec<String> = oe["cli_version"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        if let Some(v) = &s.session.cli_version {
            if !otel_versions.is_empty() && !otel_versions.contains(v) {
                flags.push(json!({"check": "cli_version_transcript_vs_otel", "transcript": v, "otel": otel_versions}));
            }
        }
    }

    let sections: BTreeMap<&str, Value> = BTreeMap::from([
        ("cli", json!({"version": s.session.cli_version})),
        (
            "settings",
            json!({"config_dir": config_dir.display().to_string(), "config_dir_basis": config_dir_basis, "setting_sources": active, "setting_sources_basis": sources_basis, "bench_isolated": declared("bench.isolated"), "global_config": global_config.as_ref().map(|p| p.display().to_string()), "sources": sources, "model": model, "effortLevel": effort_level}),
        ),
        ("plugins", json!(plugins)),
        ("hooks", json!(hooks)),
        (
            "mcp_servers",
            json!({"config": mcp_config, "config_by_scope": mcp_scope, "plugins": plugin_mcp, "session": s.evidence.mcp_servers}),
        ),
        ("agents", json!(agents)),
        ("skills", json!(s.evidence.skills)),
        // models the transcript says served the session (`message.model`), for the
        // served-model check (`expect_model` in `hl manifest diff`)
        (
            "served_models",
            json!(s
                .evidence
                .models
                .iter()
                .filter(|m| m.as_str() != "<synthetic>")
                .collect::<Vec<_>>()),
        ),
        (
            "advisor",
            json!({
                "tool_available": s.evidence.advisor_tool.as_ref().map(|t| t.0),
                "tool_model": s.evidence.advisor_tool.as_ref().and_then(|t| t.1.clone()),
                "server_iterations": s.evidence.server_iterations,
                "iteration_models": s.evidence.server_iteration_models,
            }),
        ),
        (
            "efforts",
            json!({"main": main_effort.map(|x| x.0), "by_agent_type": by_type}),
        ),
        ("trellis", json!({"version": trellis_version})),
        ("telemetry", telemetry),
        ("otel_session", inp.otel_env.clone().unwrap_or(Value::Null)),
        ("consistency", json!(flags)),
        ("reconciliation", reconciliation),
    ]);
    let mut doc = Map::new();
    let mut hashes = Map::new();
    for (k, v) in &sections {
        hashes.insert(
            k.to_string(),
            Value::String(sha256_hex(canonical_json(v).as_bytes())[..16].to_string()),
        );
        doc.insert(k.to_string(), v.clone());
    }
    let manifest_hash = sha256_hex(canonical_json(&Value::Object(doc.clone())).as_bytes());
    doc.insert("session_id".into(), json!(s.session.session_id));
    doc.insert("section_hashes".into(), Value::Object(hashes));
    doc.insert("manifest_hash".into(), json!(manifest_hash));
    Ok(Value::Object(doc))
}

/// The session's Claude config dir, and how it was chosen: the `--config-dir` flag, else
/// the transcript's own location (`<config>/projects/<slug>/<session>.jsonl`), else
/// `$CLAUDE_CONFIG_DIR` or `~/.claude` of the process running hl (a labelled fallback).
pub fn session_config_dir(flag: Option<&Path>, transcript: &Path) -> (PathBuf, String) {
    if let Some(d) = flag {
        return (d.to_path_buf(), "--config-dir".into());
    }
    let from_path = transcript
        .canonicalize()
        .ok()
        .and_then(|p| p.parent()?.parent().map(Path::to_path_buf))
        .filter(|p| p.file_name().and_then(|n| n.to_str()) == Some("projects"))
        .and_then(|p| p.parent().map(Path::to_path_buf));
    if let Some(d) = from_path {
        return (d, "transcript path".into());
    }
    if let Some(d) = std::env::var_os("CLAUDE_CONFIG_DIR") {
        return (
            PathBuf::from(d),
            "fallback: CLAUDE_CONFIG_DIR of the hl process (transcript is not under <config>/projects)".into(),
        );
    }
    let home = std::env::var_os("HOME")
        .map(|h| Path::new(&h).join(".claude"))
        .unwrap_or_else(|| PathBuf::from(".claude"));
    (
        home,
        "fallback: ~/.claude of the hl process (transcript is not under <config>/projects)".into(),
    )
}

// ---------------------------------------------------------------------------------------
// Declared configuration and diff

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mismatch {
    pub key: String,
    pub declared: String,
    pub actual: String,
}

impl std::fmt::Display for Mismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: declared={} actual={}",
            self.key, self.declared, self.actual
        )
    }
}

fn show(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "<unset>".into(),
        Some(Value::String(s)) => s.clone(),
        Some(x) => x.to_string(),
    }
}

/// Compare a declared configuration (TOML) against a manifest. Every declared key is
/// checked; for plugins the declared table is the complete set, so an enabled plugin that
/// is not declared is also a mismatch.
pub fn diff(declared_toml: &str, manifest: &Value) -> Result<Vec<Mismatch>> {
    let d: toml::Value = toml::from_str(declared_toml).context("parse declared toml")?;
    let d: Value = serde_json::to_value(d)?;
    let mut out = Vec::new();
    let mut cmp = |key: &str, declared: Option<&Value>, actual: Option<&Value>| {
        if let Some(dv) = declared {
            let (ds, as_) = (show(Some(dv)), show(actual));
            if ds != as_ {
                out.push(Mismatch {
                    key: key.into(),
                    declared: ds,
                    actual: as_,
                });
            }
        }
    };
    cmp(
        "cli_version",
        d.get("cli_version"),
        manifest.pointer("/cli/version"),
    );
    cmp(
        "trellis_version",
        d.get("trellis_version"),
        manifest.pointer("/trellis/version"),
    );
    if let Some(main) = d.get("main") {
        cmp(
            "main.effort",
            main.get("effort"),
            manifest.pointer("/efforts/main"),
        );
        cmp(
            "main.model",
            main.get("model"),
            manifest.pointer("/settings/model"),
        );
    }
    if let Some(dp) = d.get("plugins").and_then(|x| x.as_object()) {
        let actual = manifest
            .get("plugins")
            .and_then(|x| x.as_object())
            .cloned()
            .unwrap_or_default();
        let mut keys: BTreeSet<&String> = dp.keys().collect();
        keys.extend(actual.keys());
        for k in keys {
            let a_on = actual
                .get(k)
                .and_then(|p| p["enabled"].as_bool())
                .unwrap_or(false);
            let d_on = dp.get(k).and_then(|x| x.as_bool());
            match d_on {
                Some(d_on) if d_on != a_on => out.push(Mismatch {
                    key: format!("plugins.{k}"),
                    declared: d_on.to_string(),
                    actual: a_on.to_string(),
                }),
                None if a_on => out.push(Mismatch {
                    key: format!("plugins.{k}"),
                    declared: "<undeclared>".into(),
                    actual: "true".into(),
                }),
                _ => {}
            }
        }
    }
    if let Some(da) = d.get("agents").and_then(|x| x.as_object()) {
        for (name, fields) in da {
            for (f, dv) in fields.as_object().into_iter().flatten() {
                let actual = manifest.pointer(&format!("/agents/{name}/{f}"));
                let dv = dv.clone();
                let (ds, as_) = (show(Some(&dv)), show(actual));
                if ds != as_ {
                    out.push(Mismatch {
                        key: format!("agents.{name}.{f}"),
                        declared: ds,
                        actual: as_,
                    });
                }
            }
        }
    }
    if let Some(dm) = d.get("mcp_servers").and_then(|x| x.as_array()) {
        let declared: BTreeSet<String> = dm
            .iter()
            .filter_map(|x| x.as_str().map(String::from))
            .collect();
        let actual: BTreeSet<String> = manifest
            .pointer("/mcp_servers/config")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        for k in declared.symmetric_difference(&actual) {
            out.push(Mismatch {
                key: format!("mcp_servers.{k}"),
                declared: declared.contains(k).to_string(),
                actual: actual.contains(k).to_string(),
            });
        }
    }
    if let Some(ds) = d.get("skills").and_then(|x| x.as_array()) {
        let actual: BTreeSet<String> = manifest
            .get("skills")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        for s in ds.iter().filter_map(|x| x.as_str()) {
            if !actual.contains(s) {
                out.push(Mismatch {
                    key: format!("skills.{s}"),
                    declared: "present".into(),
                    actual: "missing".into(),
                });
            }
        }
    }
    // served-model check: every model the session reports serving must be the declared one
    // (e.g. Claude Code pointed at DeepSeek through ANTHROPIC_BASE_URL, or a dsh route)
    if let Some(want) = d.get("expect_model").and_then(|x| x.as_str()) {
        let served: Vec<String> = manifest
            .get("served_models")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        if served.is_empty() || served.iter().any(|m| m != want) {
            out.push(Mismatch {
                key: "expect_model".into(),
                declared: want.into(),
                actual: if served.is_empty() {
                    "<none served>".into()
                } else {
                    served.join(",")
                },
            });
        }
    }
    // dsh: the configuration in force at the end of the session (from the session log)
    if let Some(dd) = d.get("dsh").and_then(|x| x.as_object()) {
        for (k, dv) in dd {
            let actual = manifest.pointer(&format!("/session/effective/{k}"));
            let (ds, as_) = (show(Some(dv)), show(actual));
            if ds != as_ {
                out.push(Mismatch {
                    key: format!("dsh.{k}"),
                    declared: ds,
                    actual: as_,
                });
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_in_hook_commands_are_not_recorded() {
        let s = "HL_SECRET_SENTINEL_42";
        for cmd in [
            format!("API_TOKEN={s} ~/.claude/hooks/notify.sh"),
            format!("curl -H 'Authorization: Bearer {s}' https://x.invalid"),
            format!("notify --token {s}"),
            format!("curl https://u:{s}@x.invalid/hook"),
        ] {
            let v = hook_command(Some(&json!(cmd)));
            assert!(!v.to_string().contains(s), "{cmd} -> {v}");
            assert!(v.as_str().unwrap().starts_with("<redacted:len:"));
        }
        // ordinary commands stay readable
        let plain = "python3 .claude/hooks/session-start.py";
        assert_eq!(hook_command(Some(&json!(plain))), json!(plain));
    }

    #[test]
    fn config_dir_comes_from_the_transcript_location() {
        let d = tempfile::tempdir().unwrap();
        let cfg = d.path().join("cfg-x");
        let t = cfg.join("projects/-tmp-repo/s1.jsonl");
        fs::create_dir_all(t.parent().unwrap()).unwrap();
        fs::write(&t, "").unwrap();
        let (dir, basis) = session_config_dir(None, &t);
        assert_eq!(dir, cfg.canonicalize().unwrap());
        assert_eq!(basis, "transcript path");
        let (dir, basis) = session_config_dir(Some(Path::new("/x")), &t);
        assert_eq!((dir, basis.as_str()), (PathBuf::from("/x"), "--config-dir"));
        let other = d.path().join("s2.jsonl");
        fs::write(&other, "").unwrap();
        assert!(session_config_dir(None, &other).1.starts_with("fallback:"));
    }

    #[test]
    fn frontmatter_reads_top_level_scalars() {
        let fm = frontmatter("---\nname: trellis-implement\ndescription: |\n  long text\nmodel: opus\neffort: medium\n---\n# body\nmodel: no");
        assert_eq!(
            fm.get("name").map(String::as_str),
            Some("trellis-implement")
        );
        assert_eq!(fm.get("effort").map(String::as_str), Some("medium"));
        assert_eq!(fm.get("model").map(String::as_str), Some("opus"));
        assert!(!fm.contains_key("description"));
    }
}
