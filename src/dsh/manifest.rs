//! dsh environment manifest: facts recorded in the session log (as of the session) plus the
//! configuration under `$DSH_HOME` (read now): `settings.yaml`, profiles (`package.json`
//! bundles, `cordis.yml`, `cordis.patch.yml`), the home-level `cordis.patch.yml`, and
//! optionally a saved `dsh --dump-config` output (hl never runs dsh).
//!
//! Secrets are recorded only as present/absent: API keys and tokens (literal, env reference
//! or `!!js` expression), base URLs (only a loopback flag and, for a fixed list of public
//! provider hosts, the host), `.env` and `.credentials.yaml` (stat only, never opened).
//! `!!js` expressions are counted, never copied. Only identifiers (provider ids, model ids,
//! package names, preset and mode names) are copied verbatim.

use crate::dsh::log::{self, DshMeta, SessionFile};
use crate::model::DshInputSemantics;
use crate::util::sha256_hex;
use anyhow::Result;
use serde_json::{json, Map, Value};
use serde_yaml::Value as Y;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Public API hosts whose name is safe to record (anything else is `<other>`).
const PUBLIC_HOSTS: [&str; 7] = [
    "api.deepseek.com",
    "api.anthropic.com",
    "api.openai.com",
    "generativelanguage.googleapis.com",
    "openrouter.ai",
    "api.mistral.ai",
    "dashscope.aliyuncs.com",
];

fn ident(s: &str) -> Option<String> {
    let ok = !s.is_empty()
        && s.len() <= 128
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.' | '@' | '/'));
    ok.then(|| s.to_string())
}

/// Parse YAML keeping `!!js` expressions visible as tagged values (serde_yaml resolves the
/// `!!` core tag handle and would drop the tag, so it is rewritten to a local `!js`).
fn parse_yaml(text: &str) -> Option<Y> {
    let t = regex::Regex::new(r"!!js(\s)")
        .expect("valid regex")
        .replace_all(text, "!js$1");
    serde_yaml::from_str(&t).ok()
}

fn is_js(v: &Y) -> bool {
    matches!(v, Y::Tagged(t) if t.tag == "js" || t.tag == "!js")
}

fn count_js(v: &Y) -> i64 {
    match v {
        Y::Tagged(t) if t.tag == "js" || t.tag == "!js" => 1,
        Y::Tagged(t) => count_js(&t.value),
        Y::Sequence(s) => s.iter().map(count_js).sum(),
        Y::Mapping(m) => m.values().map(count_js).sum(),
        _ => 0,
    }
}

fn key_str(k: &Y) -> Option<String> {
    k.as_str().and_then(ident)
}

fn get<'a>(v: &'a Y, k: &str) -> Option<&'a Y> {
    v.as_mapping()?.get(Y::String(k.to_string()))
}

fn ident_at(v: &Y, k: &str) -> Value {
    get(v, k)
        .and_then(|x| x.as_str())
        .and_then(ident)
        .map(Value::String)
        .unwrap_or(Value::Null)
}

/// A secret-bearing field: `absent`, `literal`, `env-ref` (an env var name), `js-expression`.
fn secret_kind(v: Option<&Y>, env_key: Option<&Y>) -> &'static str {
    match (v, env_key) {
        (Some(x), _) if is_js(x) => "js-expression",
        (Some(Y::Null), None) | (None, None) => "absent",
        (Some(_), _) => "literal",
        (None, Some(e)) if is_js(e) => "js-expression",
        (None, Some(_)) => "env-ref",
    }
}

/// Base URL: presence, loopback flag, and the host only when it is a known public API host.
fn base_url(v: Option<&Y>) -> Value {
    match v {
        None | Some(Y::Null) => json!({"present": false}),
        Some(x) if is_js(x) => json!({"present": true, "kind": "js-expression"}),
        Some(x) => {
            let s = x.as_str().unwrap_or("");
            let rest = s.split_once("://").map(|x| x.1).unwrap_or(s);
            let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
            let has_userinfo = authority.contains('@');
            let hostport = authority.rsplit('@').next().unwrap_or("");
            let host = if hostport.starts_with('[') {
                hostport
                    .split(']')
                    .next()
                    .unwrap_or("")
                    .trim_start_matches('[')
            } else {
                hostport.split(':').next().unwrap_or("")
            }
            .to_ascii_lowercase();
            let loopback = host == "localhost"
                || host.starts_with("127.")
                || host == "::1"
                || host == "0.0.0.0";
            let known = PUBLIC_HOSTS.contains(&host.as_str());
            json!({
                "present": true,
                "loopback": loopback,
                "host": if known { Value::String(host) } else { json!("<other>") },
                "userinfo_present": has_userinfo,
            })
        }
    }
}

/// Paths (key names only) of fields that look like credentials anywhere in a YAML tree.
fn secret_paths(v: &Y, path: &str, out: &mut BTreeMap<String, &'static str>) {
    if let Y::Mapping(m) = v {
        for (k, x) in m {
            let Some(ks) = k.as_str() else { continue };
            let p = if path.is_empty() {
                ks.to_string()
            } else {
                format!("{path}.{ks}")
            };
            let l = ks.to_ascii_lowercase();
            if [
                "key",
                "token",
                "secret",
                "password",
                "authorization",
                "credential",
            ]
            .iter()
            .any(|w| l.contains(w))
                && !matches!(x, Y::Mapping(_) | Y::Sequence(_))
            {
                let kind = if is_js(x) {
                    "js-expression"
                } else if l.ends_with("env") {
                    "env-ref"
                } else if x.is_null() {
                    "absent"
                } else {
                    "literal"
                };
                if let Some(p) = ident(&p.replace(' ', "_")) {
                    out.insert(p, kind);
                }
            }
            secret_paths(x, &p, out);
        }
    }
}

fn settings(home: &Path) -> Value {
    let path = home.join("settings.yaml");
    let Ok(text) = fs::read_to_string(&path) else {
        return json!({"present": false});
    };
    let Some(v) = parse_yaml(&text) else {
        return json!({"present": true, "parsed": false});
    };
    let sections: Vec<String> = v
        .as_mapping()
        .map(|m| m.keys().filter_map(key_str).collect())
        .unwrap_or_default();
    // provider routes: any section with a `providers` map (llm-pi-ai, llm-deepseek, …)
    let mut providers = Map::new();
    for (sk, sv) in v.as_mapping().into_iter().flatten() {
        let Some(section) = key_str(sk) else { continue };
        let Some(ps) = get(sv, "providers").and_then(|x| x.as_mapping()) else {
            continue;
        };
        for (pk, pv) in ps {
            let Some(pid) = key_str(pk) else { continue };
            let models: Vec<Value> = get(pv, "models")
                .and_then(|x| x.as_sequence())
                .into_iter()
                .flatten()
                .filter_map(|m| match m {
                    Y::String(s) => ident(s),
                    _ => get(m, "id").and_then(|x| x.as_str()).and_then(ident),
                })
                .map(Value::String)
                .collect();
            providers.insert(
                pid,
                json!({
                    "section": section,
                    "api": ident_at(pv, "api"),
                    "base_url": base_url(get(pv, "baseURL").or_else(|| get(pv, "baseUrl"))),
                    "api_key": secret_kind(get(pv, "apiKey"), get(pv, "apiKeyEnv")),
                    "models": models,
                }),
            );
        }
    }
    let dm = get(&v, "agent-default-model");
    let mut secrets = BTreeMap::new();
    secret_paths(&v, "", &mut secrets);
    json!({
        "present": true,
        "parsed": true,
        "sections": sections,
        "default_model": {
            "provider": dm.map(|d| ident_at(d, "provider")).unwrap_or(Value::Null),
            "model": dm.map(|d| ident_at(d, "model")).unwrap_or(Value::Null),
        },
        "agent_presets_default": get(&v, "agent-presets").map(|d| ident_at(d, "default")).unwrap_or(Value::Null),
        "providers": providers,
        "secret_fields": secrets,
        "js_expressions": count_js(&v),
    })
}

/// Entry names of a cordis config / patch list: package specifiers only (paths and file
/// URLs become `<path>`), plus counts.
fn cordis_file(path: &Path) -> Value {
    let Ok(text) = fs::read_to_string(path) else {
        return json!({"present": false});
    };
    let Some(v) = parse_yaml(&text) else {
        return json!({"present": true, "parsed": false});
    };
    let mut names = Vec::new();
    fn walk(v: &Y, names: &mut Vec<Value>) {
        match v {
            Y::Sequence(s) => s.iter().for_each(|x| walk(x, names)),
            Y::Mapping(m) => {
                if let Some(n) = m.get(Y::String("name".into())).and_then(|x| x.as_str()) {
                    let pkg = n.starts_with('@') || !n.contains(['/', '\\', ':']);
                    names.push(match ident(n) {
                        Some(i) if pkg => Value::String(i),
                        _ => json!("<path>"),
                    });
                }
                m.values().for_each(|x| walk(x, names));
            }
            Y::Tagged(t) => walk(&t.value, names),
            _ => {}
        }
    }
    walk(&v, &mut names);
    json!({
        "present": true,
        "parsed": true,
        "entries": v.as_sequence().map(|s| s.len()),
        "names": names,
        "js_expressions": count_js(&v),
    })
}

fn profile(dir: &Path) -> Value {
    let pkg: Option<Value> = fs::read_to_string(dir.join("package.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok());
    let names = |v: Option<&Value>| -> Vec<Value> {
        let mut out = Vec::new();
        match v {
            Some(Value::Array(a)) => {
                for x in a {
                    if let Some(s) = x.as_str() {
                        out.push(ident(s).map(Value::String).unwrap_or(json!("<path>")));
                    }
                }
            }
            Some(Value::Object(o)) => {
                for (k, x) in o {
                    if let Some(a) = x.as_array() {
                        for y in a.iter().filter_map(|y| y.as_str()) {
                            let i = ident(y).map(Value::String).unwrap_or(json!("<path>"));
                            out.push(json!({ "group": ident(k), "name": i }));
                        }
                    }
                }
            }
            _ => {}
        }
        out
    };
    let deps: Vec<Value> = pkg
        .as_ref()
        .and_then(|p| p.get("dependencies"))
        .and_then(|d| d.as_object())
        .map(|o| {
            o.keys()
                .filter_map(|k| ident(k))
                .map(Value::String)
                .collect()
        })
        .unwrap_or_default();
    json!({
        "package_json": pkg.is_some(),
        "profile": names(pkg.as_ref().and_then(|p| p.pointer("/dsh/profile"))),
        "dependencies": deps,
        "patch_reload": pkg.as_ref().and_then(|p| p.pointer("/dsh/patchReload")).and_then(|x| x.as_str()).and_then(ident),
        "cordis": cordis_file(&dir.join("cordis.yml")),
        "patch": cordis_file(&dir.join("cordis.patch.yml")),
    })
}

/// `$DSH_HOME` of a session log: `<home>/sessions/--<cwd>--/<session>/<file>`.
pub fn home_of(log: &Path) -> Option<PathBuf> {
    let sessions = log.parent()?.parent()?.parent()?;
    (sessions.file_name()?.to_str()? == "sessions")
        .then(|| sessions.parent().map(Path::to_path_buf))?
}

pub struct Inputs<'a> {
    pub log: &'a SessionFile,
    /// `--dsh-home`; else derived from the log path
    pub dsh_home: Option<PathBuf>,
    /// saved output of `dsh --dump-config`
    pub dump_config: Option<PathBuf>,
}

fn last<T: Clone>(v: &[T]) -> Option<T> {
    v.last().cloned()
}

fn session_facts(m: &DshMeta) -> Value {
    let served: Vec<Value> = m
        .served
        .iter()
        .map(|((p, mo), n)| json!({"provider": p, "model": mo, "messages": n}))
        .collect();
    let last_header = m.request_headers.last().cloned().unwrap_or(Value::Null);
    json!({
        "served": served,
        "request_headers": m.request_headers,
        "contexts": m.contexts.iter().map(|(p, mo, w)| json!({"provider": p, "model": mo, "context_window": w})).collect::<Vec<_>>(),
        "model_selections": m.model_selections.iter().map(|(p, mo)| json!({"provider": p, "model": mo})).collect::<Vec<_>>(),
        "permission_presets": m.permission_presets,
        "sandbox_modes": m.sandbox_modes,
        "approval_policies": m.approval_policies,
        "agent_presets_selected": m.agent_presets_selected,
        "tools_declared": m.tools_declared,
        "tools_called": m.tools_called,
        "skills": m.skills,
        "source_plugins": m.source_plugins,
        "title_providers": m.title_providers,
        // the configuration in force at the end of the session (what `[dsh]` declarations
        // in `hl manifest diff` are compared with)
        "effective": {
            "provider": last_header["provider"],
            "model": last_header["model"],
            "reasoning_effort": last_header["reasoningEffort"],
            "permission_preset": last(&m.permission_presets),
            "sandbox_mode": last(&m.sandbox_modes),
            "approval_policy": last(&m.approval_policies),
            "agent_preset": last(&m.agent_presets_selected).or_else(|| m.agent_preset.clone()),
        },
    })
}

pub fn build(inp: &Inputs) -> Result<Value> {
    let f = log::parse_file(inp.log, DshInputSemantics::Disjoint)?;
    let m = &f.meta;
    let (home, basis) = match (&inp.dsh_home, home_of(&inp.log.path)) {
        (Some(h), _) => (Some(h.clone()), "--dsh-home"),
        (None, Some(h)) => (Some(h), "session log path"),
        (None, None) => (None, "unknown (pass --dsh-home)"),
    };
    let home_v = match &home {
        None => json!({"basis": basis}),
        Some(h) => {
            let mut profiles = Map::new();
            if let Ok(rd) = fs::read_dir(h.join("profiles")) {
                let mut dirs: Vec<PathBuf> = rd
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| p.is_dir())
                    .collect();
                dirs.sort();
                for d in dirs {
                    let name = d.file_name().and_then(|x| x.to_str()).unwrap_or("");
                    if name == "node_modules" || name.starts_with('.') {
                        continue;
                    }
                    if let Some(n) = ident(name) {
                        profiles.insert(n, profile(&d));
                    }
                }
            }
            json!({
                "path": h.display().to_string(),
                "basis": basis,
                "settings": settings(h),
                "profiles": profiles,
                "home_patch": cordis_file(&h.join("cordis.patch.yml")),
                // presence only: these files are never opened
                "env_file_present": h.join(".env").is_file(),
                "credentials_file_present": h.join(".credentials.yaml").is_file(),
                "note": "config files are read now, not as of the session; the `session` section is as of the session",
            })
        }
    };
    let dump = match &inp.dump_config {
        None => {
            json!({"provided": false, "note": "hl never runs dsh; pass a saved `dsh --dump-config` output with --dump-config"})
        }
        Some(p) => {
            let mut v = cordis_file(p);
            v["provided"] = json!(true);
            v
        }
    };
    let served_models: std::collections::BTreeSet<String> =
        m.served.keys().map(|(_, mo)| mo.clone()).collect();
    let sections: BTreeMap<&str, Value> = BTreeMap::from([
        ("harness", json!("dsh")),
        (
            "log",
            json!({
                "file": inp.log.path.display().to_string(),
                "generations": inp.log.generations,
                "format_version": m.format_version,
                "created_at": m.created_at,
                "agent_preset": m.agent_preset,
                "delegation_depth": m.delegation_depth,
                "is_seeded": m.is_seeded,
                "parent_session": m.parent_session,
            }),
        ),
        ("session", session_facts(m)),
        ("served_models", json!(served_models)),
        ("dsh_home", home_v),
        ("dump_config", dump),
    ]);
    let mut doc = Map::new();
    let mut hashes = Map::new();
    for (k, v) in &sections {
        hashes.insert(
            k.to_string(),
            Value::String(sha256_hex(crate::util::canonical_json(v).as_bytes())[..16].to_string()),
        );
        doc.insert(k.to_string(), v.clone());
    }
    let manifest_hash =
        sha256_hex(crate::util::canonical_json(&Value::Object(doc.clone())).as_bytes());
    doc.insert("session_id".into(), json!(f.session_id));
    doc.insert("section_hashes".into(), Value::Object(hashes));
    doc.insert("manifest_hash".into(), json!(manifest_hash));
    Ok(Value::Object(doc))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_tags_survive_parsing_and_base_urls_keep_no_private_host() {
        let v = parse_yaml("a: !!js process.env.X\nb: [1, !!js f()]\nc: plain\n").unwrap();
        assert_eq!(count_js(&v), 2);
        assert!(is_js(get(&v, "a").unwrap()));
        let u = base_url(Some(&Y::String(
            "http://user:pw@my-box.internal:8080/v1".into(),
        )));
        assert_eq!(u["host"], json!("<other>"));
        assert_eq!(u["userinfo_present"], json!(true));
        let u = base_url(Some(&Y::String(
            "https://api.deepseek.com/anthropic".into(),
        )));
        assert_eq!(u["host"], json!("api.deepseek.com"));
        let u = base_url(Some(&Y::String("http://127.0.0.1:51200/v1".into())));
        assert_eq!(u["loopback"], json!(true));
        assert_eq!(
            home_of(Path::new(
                "/h/.dsh/sessions/--x--/session-1/session.jsonl.zstd"
            )),
            Some(PathBuf::from("/h/.dsh"))
        );
        assert_eq!(home_of(Path::new("/tmp/a/b.jsonl")), None);
    }
}
