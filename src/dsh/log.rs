//! dsh (DeepSeek Harness) session log parser: `<root>/--<cwd>--/<session-id>/session[.vN].jsonl[.zstd]`.
//! See docs/dsh-format.md for the record kinds and the accounting rules.
//!
//! Privacy: only ids, names, enum values, numbers and lengths are kept. Message text,
//! reasoning, tool arguments and results, system prompts, titles, summaries and error
//! messages are reduced to character counts or dropped.
//!
//! Billed unit = one provider attempt (dsh-token-meter rule): a settled `assistant/message`
//! replaces the streaming usage of its attempt; `llm/retry-started` (and `step/end`) closes an
//! attempt scope, so a retried attempt is another billed request. Failed attempts that report
//! usage are `attempt` rows; `compaction/summary` calls are `compaction` rows; calls the log
//! records without usage (title and web-search requests, failed attempts without a usage
//! chunk) are counted as unmetered.

use crate::cc::markers;
use crate::cc::transcript::ParsedSession;
use crate::model::*;
use crate::util::{char_len, format_ts_ms, json_chars};
use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

/// One session log file as selected by discovery.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionFile {
    pub path: PathBuf,
    /// every canonical generation file name in the session dir (sorted)
    pub generations: Vec<String>,
    /// lower generations of the same session dir: (generation, path), oldest first
    pub lower: Vec<(i64, PathBuf)>,
}

/// `session.jsonl[.zstd]` (generation 0) or `session.vN.jsonl[.zstd]`.
pub fn generation(name: &str) -> Option<i64> {
    let rest = name.strip_prefix("session")?;
    let rest = rest.strip_suffix(".zstd").unwrap_or(rest);
    let rest = rest.strip_suffix(".jsonl")?;
    if rest.is_empty() {
        return Some(0);
    }
    let n = rest.strip_prefix(".v")?;
    (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .then(|| n.parse().ok())
        .flatten()
}

fn generations_in(dir: &Path) -> Result<Vec<(i64, String)>> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let e = e?;
        let name = e.file_name().to_string_lossy().to_string();
        if e.path().is_file() {
            if let Some(g) = generation(&name) {
                out.push((g, name));
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Expand CLI paths into session log files. A session dir yields its highest canonical
/// generation only (dsh's runtime reads that one; lower generations are migration sources
/// whose events the successor already holds). Other dirs are walked.
pub fn discover(paths: &[PathBuf]) -> Result<Vec<SessionFile>> {
    let mut out: BTreeMap<PathBuf, SessionFile> = BTreeMap::new();
    fn walk(p: &Path, out: &mut BTreeMap<PathBuf, SessionFile>) -> Result<()> {
        let gens = generations_in(p)?;
        if let Some((_, top)) = gens.last() {
            let path = p.join(top);
            out.insert(
                path.clone(),
                SessionFile {
                    path,
                    generations: gens.iter().map(|g| g.1.clone()).collect(),
                    lower: gens[..gens.len() - 1]
                        .iter()
                        .map(|(g, n)| (*g, p.join(n)))
                        .collect(),
                },
            );
            return Ok(());
        }
        let mut dirs: Vec<PathBuf> = fs::read_dir(p)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|x| x.is_dir())
            .collect();
        dirs.sort();
        for d in dirs {
            walk(&d, out)?;
        }
        Ok(())
    }
    for p in paths {
        if p.is_file() {
            let gens = p
                .parent()
                .map(generations_in)
                .transpose()?
                .unwrap_or_default();
            let me = p.file_name().and_then(|x| x.to_str()).and_then(generation);
            let dir = p.parent().map(Path::to_path_buf).unwrap_or_default();
            out.insert(
                p.clone(),
                SessionFile {
                    path: p.clone(),
                    lower: gens
                        .iter()
                        .filter(|(g, _)| me.is_some_and(|m| *g < m))
                        .map(|(g, n)| (*g, dir.join(n)))
                        .collect(),
                    generations: gens.into_iter().map(|g| g.1).collect(),
                },
            );
        } else if p.is_dir() {
            walk(p, &mut out)?;
        } else {
            anyhow::bail!("no such file or directory: {}", p.display());
        }
    }
    Ok(out.into_values().collect())
}

/// One decoded line: (raw line index, bytes).
pub type RawLine = (i64, Vec<u8>);

/// Decoded lines: (raw line index, bytes). A torn final Zstandard frame contributes the
/// lines it decoded before the error (dsh's own recovery rule); the torn tail is counted.
pub fn read_lines(path: &Path) -> Result<(Vec<RawLine>, bool)> {
    let raw = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let (bytes, torn) = if path.extension().and_then(|x| x.to_str()) == Some("zstd") {
        let mut dec = zstd::stream::read::Decoder::new(raw.as_slice())?;
        let mut out = Vec::new();
        let mut buf = vec![0u8; 1 << 16];
        let mut torn = false;
        loop {
            match dec.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(_) => {
                    torn = true;
                    break;
                }
            }
        }
        (out, torn)
    } else {
        (raw, false)
    };
    let mut lines: Vec<RawLine> = bytes
        .split(|b| *b == b'\n')
        .enumerate()
        .map(|(i, l)| (i as i64, l.to_vec()))
        .collect();
    // an incomplete final line (no newline after it) of a torn file is not a record
    if torn && !bytes.ends_with(b"\n") {
        lines.pop();
    }
    Ok((lines, torn))
}

/// Facts the manifest needs, taken from the log as of the session (names and enums only).
#[derive(Debug, Clone, Default)]
pub struct DshMeta {
    pub format_version: Option<i64>,
    pub created_at: Option<String>,
    pub agent_preset: Option<String>,
    pub delegation_depth: i64,
    pub is_seeded: Option<bool>,
    pub parent_session: Option<String>,
    /// (provider, model) -> settled assistant messages served by that route
    pub served: BTreeMap<(String, String), i64>,
    /// `request/header` configs in order: provider, model, reasoningEffort, maxTokens, reason
    pub request_headers: Vec<Value>,
    /// (provider, model, contextWindow) from `request/context`
    pub contexts: BTreeSet<(String, String, i64)>,
    pub model_selections: Vec<(String, String)>,
    pub permission_presets: Vec<String>,
    pub sandbox_modes: Vec<String>,
    pub approval_policies: Vec<String>,
    pub agent_presets_selected: Vec<String>,
    /// tool names declared in request headers
    pub tools_declared: BTreeSet<String>,
    /// tool name -> calls
    pub tools_called: BTreeMap<String, i64>,
    /// skill names loaded (skill tool) or invoked by the user
    pub skills: BTreeSet<String>,
    /// plugin ids named as message sources (e.g. `@deepseek-ai/dsh-system-prompt`)
    pub source_plugins: BTreeSet<String>,
    pub title_providers: BTreeSet<String>,
}

/// One parsed log file (not yet assembled with its children).
#[derive(Debug, Default)]
pub struct FileParse {
    pub session_id: String,
    pub cwd: Option<String>,
    pub meta: DshMeta,
    pub requests: Vec<CcRequest>,
    pub usage: Vec<DshUsageRaw>,
    pub tool_calls: Vec<ToolCall>,
    pub markers: Vec<Marker>,
    /// spawn origin call id named by a child session header (`origin.callId`), if any
    pub origin_call: Option<String>,
    pub first_ts: Option<String>,
    pub last_ts: Option<String>,
    pub unmetered_failed: i64,
    pub unmetered_title: i64,
    pub unmetered_web: i64,
    pub steps: i64,
    pub contradictions: i64,
    pub bad_lines: i64,
    pub file: SessionFile,
    /// billed-call identity of each request (aligned with `requests`)
    pub bill_keys: Vec<String>,
    /// (kind, detail) warnings raised while reading the session's log generations
    pub warnings: Vec<(String, String)>,
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(|x| x.as_str()).map(String::from)
}

fn n(v: &Value, k: &str) -> Option<i64> {
    v.get(k).and_then(|x| x.as_i64())
}

fn raw_usage(key: &str, sid: &str, u: &Value) -> DshUsageRaw {
    DshUsageRaw {
        request_key: key.into(),
        session_id: sid.into(),
        input_tokens: n(u, "inputTokens"),
        output_tokens: n(u, "outputTokens"),
        cache_read_tokens: n(u, "cacheReadTokens"),
        cache_write_tokens: n(u, "cacheWriteTokens"),
        reasoning_tokens: n(u, "reasoningTokens"),
        total_tokens: n(u, "totalTokens"),
    }
}

/// Last usage chunk of an embedded attempt stream (`assistant/attempt.data.stream`).
fn stream_usage(stream: &Value) -> Option<&Value> {
    stream
        .as_array()?
        .iter()
        .rev()
        .filter_map(|x| x.get("chunk")?.get("usage"))
        .find(|u| u.is_object())
}

/// A name as written by the harness (tool, skill, agent type): kept only if it is a plain
/// identifier, never free text.
fn plain_name(x: &str) -> Option<String> {
    let ok = !x.is_empty()
        && x.len() <= 96
        && x.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.' | '@' | '/'));
    ok.then(|| x.to_string())
}

/// Tools that delegate to a child agent (dsh-tool-subagent registers `subagent` by default;
/// the tool name is configurable, so any name containing `subagent` counts).
fn is_subagent_tool(name: &str) -> bool {
    name.contains("subagent") || name == "spawn_agent"
}

/// Trellis entry skills on dsh mirror the slash commands of other hosts (Trellis DSH.md:
/// `trellis-start` / `trellis-continue` / `trellis-finish-work`).
fn entry_command(skill: &str) -> Option<String> {
    let rest = skill.strip_prefix("trellis-")?;
    matches!(rest, "start" | "continue" | "finish-work").then(|| format!("/trellis:{rest}"))
}

#[derive(Default)]
struct Route {
    provider: Option<String>,
    model: Option<String>,
    effort: Option<String>,
}

/// Parse one session log file.
pub fn parse_file(f: &SessionFile, sem: DshInputSemantics) -> Result<FileParse> {
    let (lines, torn) = read_lines(&f.path)?;
    let mut evs: Vec<(i64, Value)> = Vec::new();
    let mut bad = i64::from(torn);
    for (i, raw) in lines {
        let Ok(t) = std::str::from_utf8(&raw) else {
            bad += 1;
            continue;
        };
        if t.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(t) {
            Ok(v) if v.is_object() => evs.push((i, v)),
            _ => bad += 1,
        }
    }
    let header = evs
        .first()
        .filter(|(_, v)| v.get("agentPreset").is_some() || v.get("delegationDepth").is_some())
        .map(|(_, v)| v.clone())
        .unwrap_or(Value::Null);
    let sid = s(&header, "id")
        .and_then(|x| plain_name(&x))
        .or_else(|| {
            f.path
                .parent()
                .and_then(|d| d.file_name())
                .map(|x| x.to_string_lossy().to_string())
        })
        .context("session id")?;
    let mut out = FileParse {
        session_id: sid.clone(),
        cwd: s(&header, "cwd"),
        bad_lines: bad,
        file: f.clone(),
        ..Default::default()
    };
    let m = &mut out.meta;
    m.format_version = n(&header, "version");
    m.created_at = s(&header, "createdAt").or_else(|| n(&header, "createdAt").map(format_ts_ms));
    m.agent_preset = s(&header, "agentPreset").and_then(|x| plain_name(&x));
    m.delegation_depth = n(&header, "delegationDepth").unwrap_or(0);
    m.is_seeded = header.get("isSeeded").and_then(|x| x.as_bool());
    m.parent_session = match header.get("parentSession") {
        Some(Value::String(p)) => plain_name(p),
        Some(o @ Value::Object(_)) => s(o, "id")
            .or_else(|| s(o, "sessionId"))
            .and_then(|x| plain_name(&x)),
        _ => None,
    };
    out.origin_call = header.get("origin").and_then(|o| {
        ["callId", "toolCallId", "parentCallId"]
            .iter()
            .find_map(|k| s(o, k))
            .and_then(|x| plain_name(&x))
    });

    // turn kinds: a `turn/start` takes its kind from the user messages appended before the
    // turn's first billed call (dsh appends the prompt after `step/start`)
    let mut turn_kind: HashMap<usize, String> = HashMap::new();
    for (i, (_, e)) in evs.iter().enumerate() {
        if e["type"] != "turn/start" {
            continue;
        }
        let mut kind: Option<String> = None;
        let mut user = false;
        let mut plugin = false;
        for (_, x) in &evs[i + 1..] {
            let t = x["type"].as_str().unwrap_or("");
            if matches!(
                t,
                "turn/start" | "assistant/message" | "assistant/attempt" | "assistant/chunk"
            ) {
                break;
            }
            if t == "user/message" {
                let src = &x["data"]["source"];
                match src["kind"].as_str() {
                    Some("user") => user = true,
                    Some("skill-invocation") => {
                        if let Some(c) = s(src, "name").as_deref().and_then(entry_command) {
                            kind.get_or_insert(format!("command:{c}"));
                        }
                        user = true;
                    }
                    Some("plugin") => plugin = true,
                    _ => {}
                }
            }
        }
        let k = kind.unwrap_or_else(|| {
            if user || !plugin {
                "prompt".into()
            } else {
                "notification".into()
            }
        });
        turn_kind.insert(i, k);
    }

    let mut route = Route::default();
    // (turn, step) -> (line, usage, ts) of an open v0 streaming attempt
    let mut pending: BTreeMap<(i64, i64), (i64, Value, Option<String>)> = BTreeMap::new();
    let mut errored: BTreeMap<(i64, i64), i64> = BTreeMap::new();
    let mut call_req: HashMap<String, String> = HashMap::new();
    let mut tool_idx: HashMap<String, usize> = HashMap::new();
    let mut last_req: Option<String> = None;

    let push_marker = |out: &mut FileParse,
                       seq: i64,
                       ts: &Option<String>,
                       kind: &str,
                       value: String,
                       ref_id: Option<String>| {
        let sub = out
            .markers
            .iter()
            .rev()
            .take_while(|m| m.seq == seq)
            .count() as i64;
        out.markers.push(Marker {
            session_id: sid.clone(),
            agent_id: sid.clone(),
            seq,
            sub,
            ts: ts.clone(),
            kind: kind.into(),
            value,
            ref_id,
        });
    };
    let add_request = |out: &mut FileParse,
                       k: (i64, i64),
                       key: String,
                       seq: i64,
                       ts: &Option<String>,
                       provider: Option<String>,
                       model: Option<String>,
                       effort: Option<String>,
                       kind: &str,
                       u: &Value| {
        let raw = raw_usage(&key, &sid, u);
        let (tokens, contradiction) = raw.tokens(sem);
        out.contradictions += i64::from(contradiction);
        out.requests.push(CcRequest {
            request_key: key.clone(),
            request_id: None,
            session_id: sid.clone(),
            agent_id: sid.clone(),
            seq,
            ts: ts.clone(),
            model,
            effort,
            tokens,
            ttl_unknown: tokens.cache_write_unknown > 0,
            lines: 1,
            provider,
            reasoning: raw.reasoning_tokens,
            kind: Some(kind.into()),
            source_generation: None,
        });
        // billed-call identity across log generations: a settled message by its id, any
        // other call by kind, turn, step and its usage numbers (no content)
        out.bill_keys.push(if kind == "message" {
            format!("message:{key}")
        } else {
            format!(
                "{kind}:{}:{}:{:?}:{:?}:{:?}:{:?}:{:?}",
                k.0,
                k.1,
                raw.input_tokens,
                raw.output_tokens,
                raw.cache_read_tokens,
                raw.cache_write_tokens,
                raw.reasoning_tokens
            )
        });
        out.usage.push(raw);
    };
    // markers of one shell command / skill load / delegation, from a top-level tool call
    // or a `run_code` sub-dispatch
    let tool_markers =
        |out: &mut FileParse, seq: i64, ts: &Option<String>, name: &str, args: &Value, id: &str| {
            let lname = name.to_ascii_lowercase();
            if lname == "bash" {
                let cmd = s(args, "command").unwrap_or_default();
                for (verb, arg) in markers::task_commands(&cmd) {
                    push_marker(
                        out,
                        seq,
                        ts,
                        "task_cmd",
                        format!("{verb} {arg}").trim().to_string(),
                        Some(id.into()),
                    );
                }
                for step in markers::phase_steps(&cmd) {
                    push_marker(out, seq, ts, "step", step, Some(id.into()));
                }
            } else if lname == "skill" {
                if let Some(sk) = s(args, "name")
                    .or_else(|| s(args, "skill"))
                    .and_then(|x| plain_name(&x))
                {
                    out.meta.skills.insert(sk.clone());
                    push_marker(out, seq, ts, "skill", sk, Some(id.into()));
                }
            } else if is_subagent_tool(&lname) {
                let st = ["subagent_type", "agent", "persona", "type", "agentType"]
                    .iter()
                    .find_map(|k| s(args, k).and_then(|x| plain_name(&x)))
                    .unwrap_or_default();
                let task = ["prompt", "task", "message", "instructions"]
                    .iter()
                    .find_map(|k| s(args, k).and_then(|p| markers::active_task(&p)))
                    .unwrap_or_default();
                push_marker(
                    out,
                    seq,
                    ts,
                    "dispatch",
                    format!("{st}|{task}"),
                    Some(id.into()),
                );
            }
        };

    for (i, (seq, e)) in evs.iter().enumerate() {
        let seq = *seq;
        if i == 0 && !header.is_null() {
            continue;
        }
        let t = e["type"].as_str().unwrap_or("");
        let d = e.get("data").cloned().unwrap_or(Value::Null);
        let ts = n(e, "time").or_else(|| n(e, "time0")).map(format_ts_ms);
        if let Some(x) = &ts {
            if out.first_ts.as_ref().is_none_or(|f| x < f) {
                out.first_ts = Some(x.clone());
            }
            if out.last_ts.as_ref().is_none_or(|l| x > l) {
                out.last_ts = Some(x.clone());
            }
        }
        let k = (n(&d, "turn").unwrap_or(-1), n(&d, "step").unwrap_or(-1));
        let close = |out: &mut FileParse,
                     pending: &mut BTreeMap<(i64, i64), (i64, Value, Option<String>)>,
                     errored: &mut BTreeMap<(i64, i64), i64>,
                     route: &Route,
                     k: (i64, i64)| {
            if let Some((line, u, uts)) = pending.remove(&k) {
                errored.remove(&k);
                add_request(
                    out,
                    k,
                    format!("{sid}#{line}"),
                    line,
                    &uts,
                    route.provider.clone(),
                    route.model.clone(),
                    route.effort.clone(),
                    "attempt",
                    &u,
                );
            } else if errored.remove(&k).is_some() {
                out.unmetered_failed += 1;
            }
        };
        match t {
            "turn/start" => {
                let kind = turn_kind
                    .get(&i)
                    .cloned()
                    .unwrap_or_else(|| "prompt".into());
                push_marker(&mut out, seq, &ts, "turn", kind, None);
            }
            "request/header" => {
                let c = &d["header"]["config"];
                route.provider = s(c, "provider").and_then(|x| plain_name(&x));
                route.model = s(c, "model").and_then(|x| plain_name(&x));
                route.effort = s(c, "reasoningEffort").and_then(|x| plain_name(&x));
                out.meta.request_headers.push(serde_json::json!({
                    "provider": route.provider, "model": route.model,
                    "reasoningEffort": route.effort,
                    "maxTokens": c.get("maxTokens").and_then(|x| x.as_i64()),
                    "reason": s(&d, "reason").and_then(|x| plain_name(&x)),
                }));
                for tool in d["header"]["tools"].as_array().into_iter().flatten() {
                    if let Some(nm) = s(tool, "name").and_then(|x| plain_name(&x)) {
                        out.meta.tools_declared.insert(nm);
                    }
                }
            }
            "request/context" => {
                if let (Some(p), Some(mo)) = (s(&d, "provider"), s(&d, "model")) {
                    if let (Some(p), Some(mo)) = (plain_name(&p), plain_name(&mo)) {
                        out.meta
                            .contexts
                            .insert((p, mo, n(&d, "contextWindow").unwrap_or(0)));
                    }
                }
            }
            "model/selection" => {
                if let (Some(p), Some(mo)) = (
                    s(&d, "provider").and_then(|x| plain_name(&x)),
                    s(&d, "model").and_then(|x| plain_name(&x)),
                ) {
                    route.provider = Some(p.clone());
                    route.model = Some(mo.clone());
                    out.meta.model_selections.push((p, mo));
                }
            }
            "permission/preset" => out
                .meta
                .permission_presets
                .extend(s(&d, "preset").and_then(|x| plain_name(&x))),
            "sandbox/mode" => out
                .meta
                .sandbox_modes
                .extend(s(&d, "mode").and_then(|x| plain_name(&x))),
            "approval/policy" => out
                .meta
                .approval_policies
                .extend(s(&d, "policy").and_then(|x| plain_name(&x))),
            "agent-preset/selected" => out
                .meta
                .agent_presets_selected
                .extend(s(&d, "agentPreset").and_then(|x| plain_name(&x))),
            "user/message" => {
                let src = &d["source"];
                if let Some(pl) = s(src, "plugin").and_then(|x| plain_name(&x)) {
                    out.meta.source_plugins.insert(pl);
                }
                if src["kind"] == "skill-invocation" {
                    if let Some(nm) = s(src, "name").and_then(|x| plain_name(&x)) {
                        out.meta.skills.insert(nm.clone());
                        push_marker(&mut out, seq, &ts, "skill", nm, None);
                    }
                }
            }
            "assistant/chunk" => {
                let c = &d["chunk"];
                if c["usage"].is_object() {
                    pending.insert(k, (seq, c["usage"].clone(), ts.clone()));
                }
                if c["type"] == "finish"
                    && c["reason"]["kind"] == "error"
                    && !pending.contains_key(&k)
                {
                    errored.insert(k, seq);
                }
            }
            "assistant/message" => {
                pending.remove(&k);
                errored.remove(&k);
                let msg = &d["message"];
                let key = s(msg, "id")
                    .and_then(|x| plain_name(&x))
                    .unwrap_or_else(|| format!("{sid}#{seq}"));
                let src = &msg["source"];
                let provider = s(src, "provider")
                    .and_then(|x| plain_name(&x))
                    .or_else(|| route.provider.clone());
                let model = s(src, "model")
                    .and_then(|x| plain_name(&x))
                    .or_else(|| route.model.clone());
                if let (Some(p), Some(mo)) = (&provider, &model) {
                    *out.meta.served.entry((p.clone(), mo.clone())).or_default() += 1;
                }
                for b in msg["content"].as_array().into_iter().flatten() {
                    if let Some(id) = s(b, "id") {
                        if b.get("name").is_some() {
                            call_req.insert(id, key.clone());
                        }
                    }
                }
                add_request(
                    &mut out,
                    k,
                    key.clone(),
                    seq,
                    &ts,
                    provider,
                    model,
                    route.effort.clone(),
                    "message",
                    &d["usage"],
                );
                last_req = Some(key);
            }
            "assistant/attempt" => match stream_usage(&d["stream"]) {
                Some(u) => {
                    let u = u.clone();
                    add_request(
                        &mut out,
                        k,
                        format!("{sid}#{seq}"),
                        seq,
                        &ts,
                        route.provider.clone(),
                        route.model.clone(),
                        route.effort.clone(),
                        "attempt",
                        &u,
                    );
                }
                None => out.unmetered_failed += 1,
            },
            "llm/retry-started" | "step/end" => {
                out.steps += i64::from(t == "step/end");
                close(&mut out, &mut pending, &mut errored, &route, k);
            }
            "compaction/summary" if d["usage"].is_object() => {
                add_request(
                    &mut out,
                    k,
                    format!("{sid}#{seq}"),
                    seq,
                    &ts,
                    s(&d, "provider").and_then(|x| plain_name(&x)),
                    s(&d, "model").and_then(|x| plain_name(&x)),
                    None,
                    "compaction",
                    &d["usage"],
                );
            }
            "session/title-llm-request" => {
                out.unmetered_title += 1;
                if let Some(tp) = s(&d, "titleProvider").and_then(|x| plain_name(&x)) {
                    out.meta.title_providers.insert(tp);
                }
            }
            "web/deepseek-search-llm-request" => out.unmetered_web += 1,
            "tool/call" => {
                let id = s(&d, "callId").unwrap_or_else(|| format!("{sid}#{seq}"));
                let name = s(&d, "name")
                    .and_then(|x| plain_name(&x))
                    .unwrap_or_else(|| "<unnamed>".into());
                let args_text = s(&d, "arguments").unwrap_or_default();
                let args: Value = serde_json::from_str(&args_text).unwrap_or(Value::Null);
                *out.meta.tools_called.entry(name.clone()).or_default() += 1;
                let rk = call_req
                    .get(&id)
                    .cloned()
                    .or_else(|| last_req.clone())
                    .unwrap_or_default();
                if !tool_idx.contains_key(&id) {
                    out.tool_calls.push(ToolCall {
                        tool_use_id: id.clone(),
                        session_id: sid.clone(),
                        agent_id: sid.clone(),
                        request_key: rk,
                        ts_start: ts.clone(),
                        ts_end: None,
                        name: name.clone(),
                        status: "pending".into(),
                        input_chars: char_len(&args_text),
                        result_chars: None,
                        subagent_type: None,
                        error_category: None,
                    });
                    tool_idx.insert(id.clone(), out.tool_calls.len() - 1);
                }
                tool_markers(&mut out, seq, &ts, &name, &args, &id);
            }
            "tool/code-dispatch" => {
                // a tool call made from inside `run_code` (PTC); its result is inline
                let id = s(&d, "subCallId").unwrap_or_else(|| format!("{sid}#{seq}"));
                let name = s(&d, "name")
                    .and_then(|x| plain_name(&x))
                    .unwrap_or_else(|| "<unnamed>".into());
                let root = s(&d, "rootCallId").unwrap_or_default();
                let rk = call_req
                    .get(&root)
                    .cloned()
                    .or_else(|| last_req.clone())
                    .unwrap_or_default();
                *out.meta.tools_called.entry(name.clone()).or_default() += 1;
                if !tool_idx.contains_key(&id) {
                    let err = d["isError"].as_bool().unwrap_or(false);
                    out.tool_calls.push(ToolCall {
                        tool_use_id: id.clone(),
                        session_id: sid.clone(),
                        agent_id: sid.clone(),
                        request_key: rk,
                        ts_start: ts.clone(),
                        ts_end: ts.clone(),
                        name: name.clone(),
                        status: if err { "error".into() } else { "ok".into() },
                        input_chars: json_chars(&d["arguments"]),
                        result_chars: Some(json_chars(&d["content"])),
                        subagent_type: None,
                        error_category: None,
                    });
                    tool_idx.insert(id.clone(), out.tool_calls.len() - 1);
                }
                tool_markers(&mut out, seq, &ts, &name, &d["arguments"], &id);
            }
            "tool/result" => {
                for c in d["message"]["content"].as_array().into_iter().flatten() {
                    let Some(id) = s(c, "toolCallId") else {
                        continue;
                    };
                    if let Some(&ix) = tool_idx.get(&id) {
                        let tc = &mut out.tool_calls[ix];
                        tc.ts_end = ts.clone();
                        let err = c["isError"].as_bool().unwrap_or(false);
                        tc.status = if err { "error".into() } else { "ok".into() };
                        tc.result_chars = Some(json_chars(&c["content"]));
                    }
                }
            }
            _ => {}
        }
    }
    let keys: Vec<(i64, i64)> = pending.keys().chain(errored.keys()).copied().collect();
    for k in keys {
        if let Some((line, u, uts)) = pending.remove(&k) {
            errored.remove(&k);
            add_request(
                &mut out,
                k,
                format!("{sid}#{line}"),
                line,
                &uts,
                route.provider.clone(),
                route.model.clone(),
                route.effort.clone(),
                "attempt",
                &u,
            );
        } else if errored.remove(&k).is_some() {
            out.unmetered_failed += 1;
        }
    }
    Ok(out)
}

/// Assemble a session from its main log and the logs of its child (delegated) sessions.
/// A child's requests, tool calls and markers belong to the parent session under the
/// child's id as agent id.
pub fn assemble(
    main: FileParse,
    children: Vec<FileParse>,
    sem: DshInputSemantics,
) -> ParsedSession {
    let sid = main.session_id.clone();
    let mut p = ParsedSession {
        session: Session {
            compactions: 0,
            session_id: sid.clone(),
            harness: "dsh".into(),
            cli_version: main.meta.format_version.map(|v| format!("dsh-log-v{v}")),
            cwd: main.cwd.clone(),
            started_at: main.first_ts.clone(),
            ended_at: main.last_ts.clone(),
            source_path: main.file.path.display().to_string(),
            token_coverage: Some("full".into()),
        },
        ..Default::default()
    };
    p.agents.push(Agent {
        agent_id: sid.clone(),
        session_id: sid.clone(),
        role: "orchestrator".into(),
        spawn_depth: main.meta.delegation_depth,
        ..Default::default()
    });
    let issuer: HashMap<String, String> = std::iter::once(&main)
        .chain(children.iter())
        .flat_map(|f| {
            f.tool_calls
                .iter()
                .map(move |t| (t.tool_use_id.clone(), f.session_id.clone()))
        })
        .collect();
    p.dsh = Some(DshSession {
        session_id: sid.clone(),
        file: main.file.path.display().to_string(),
        format_version: main.meta.format_version,
        generations: main.file.generations.join(","),
        agent_preset: main.meta.agent_preset.clone(),
        delegation_depth: main.meta.delegation_depth,
        parent_session: main.meta.parent_session.clone(),
        input_semantics: sem.as_str().into(),
        ..Default::default()
    });
    let mut files = vec![main];
    files.extend(children);
    for (idx, mut f) in files.into_iter().enumerate() {
        let aid = f.session_id.clone();
        if idx > 0 {
            let parent = f
                .origin_call
                .as_ref()
                .and_then(|c| issuer.get(c).cloned())
                .or_else(|| f.meta.parent_session.clone());
            p.agents.push(Agent {
                agent_id: aid.clone(),
                session_id: sid.clone(),
                parent_agent_id: parent,
                role: "subagent".into(),
                agent_type: None,
                tool_use_id: f.origin_call.clone(),
                resolved_model: f.meta.served.keys().next().map(|(_, m)| m.clone()),
                spawn_depth: f.meta.delegation_depth.max(1),
            });
            for r in &mut f.requests {
                r.session_id = sid.clone();
                r.agent_id = aid.clone();
            }
            for u in &mut f.usage {
                u.session_id = sid.clone();
            }
            for t in &mut f.tool_calls {
                t.session_id = sid.clone();
                t.agent_id = aid.clone();
            }
            for m in &mut f.markers {
                m.session_id = sid.clone();
                m.agent_id = aid.clone();
            }
        }
        for t in [&f.first_ts, &f.last_ts].into_iter().flatten() {
            if p.session.started_at.as_ref().is_none_or(|x| t < x) {
                p.session.started_at = Some(t.clone());
            }
            if p.session.ended_at.as_ref().is_none_or(|x| t > x) {
                p.session.ended_at = Some(t.clone());
            }
        }
        let d = p.dsh.as_mut().expect("set above");
        d.semantics_contradictions += f.contradictions;
        d.unmetered_failed_attempts += f.unmetered_failed;
        d.unmetered_title_calls += f.unmetered_title;
        d.unmetered_web_search_calls += f.unmetered_web;
        d.steps += f.steps;
        d.bad_lines += f.bad_lines;
        p.bad_lines += f.bad_lines;
        p.evidence
            .models
            .extend(f.requests.iter().filter_map(|r| r.model.clone()));
        p.requests.extend(f.requests);
        p.dsh_usage.extend(f.usage);
        p.warnings
            .extend(f.warnings.into_iter().map(|(kind, detail)| IngestWarning {
                session_id: sid.clone(),
                kind,
                detail,
            }));
        p.tool_calls.extend(f.tool_calls);
        p.markers.extend(f.markers);
    }
    p
}

/// Parse files and group child sessions under their parent (when the parent is among the
/// files). Children whose parent is not in the input are sessions of their own.
/// Containment signatures of a log's durable records: (type, time, hash of structural
/// fields). Excluded: the header, v0/v1 packed rows (`seq0`) and streaming-delta kinds
/// (`assistant/chunk`, `*-chunks`), which later formats embed in the settled record. `seq`
/// is not part of the signature: migrations insert synthetic events and remap the dense
/// positions, while preserving order and timestamps (dsh-session-format-v2-to-v3). The
/// structural fields are ids, turn/step and usage numbers only (no content).
fn record_signatures(path: &Path) -> Result<BTreeMap<String, i64>> {
    let (lines, _) = read_lines(path)?;
    let mut out: BTreeMap<String, i64> = BTreeMap::new();
    for (i, (_, raw)) in lines.iter().enumerate() {
        let Ok(v) = serde_json::from_slice::<Value>(raw) else {
            continue;
        };
        let t = v["type"].as_str().unwrap_or("");
        if i == 0 && (v.get("agentPreset").is_some() || v.get("delegationDepth").is_some())
            || v.get("seq0").is_some()
            || t == "assistant/chunk"
            || t.ends_with("-chunks")
            || t.is_empty()
        {
            continue;
        }
        let d = &v["data"];
        let proj = serde_json::json!({
            "turn": d["turn"], "step": d["step"], "usage": d["usage"],
            "message_id": d["message"]["id"], "call_id": d["callId"], "id": d["id"],
        });
        let h = crate::util::sha256_hex(crate::util::canonical_json(&proj).as_bytes());
        let key = format!("{t}|{}|{}", v["time"], &h[..16]);
        *out.entry(key).or_default() += 1;
    }
    Ok(out)
}

/// Check that every lower log generation is contained in the highest one. Records missing
/// from it raise a `generation_not_contained` warning (counts only), and the missing billed
/// calls with usage are added from the lower generation (flagged with its number), so that
/// a billed call is never silently dropped.
fn reconcile_generations(main: &mut FileParse, sem: DshInputSemantics) -> Result<()> {
    if main.file.lower.is_empty() {
        return Ok(());
    }
    let top_sigs = record_signatures(&main.file.path)?;
    let top_name = main
        .file
        .path
        .file_name()
        .map(|x| x.to_string_lossy().to_string())
        .unwrap_or_default();
    // billed calls already counted: identity -> remaining count (multiset)
    let mut have: BTreeMap<String, i64> = BTreeMap::new();
    for k in &main.bill_keys {
        *have.entry(k.clone()).or_default() += 1;
    }
    for (gen, path) in main.file.lower.clone() {
        let mut missing = 0i64;
        let mut total = 0i64;
        let mut left = top_sigs.clone();
        for (k, n) in record_signatures(&path)? {
            total += n;
            let avail = left.entry(k).or_default();
            let used = n.min(*avail);
            *avail -= used;
            missing += n - used;
        }
        let low = parse_file(
            &SessionFile {
                path: path.clone(),
                ..Default::default()
            },
            sem,
        )?;
        let mut added = 0i64;
        for ((mut r, mut u), k) in low.requests.into_iter().zip(low.usage).zip(low.bill_keys) {
            match have.get_mut(&k) {
                Some(n) if *n > 0 => *n -= 1,
                _ => {
                    if r.kind.as_deref() != Some("message") {
                        // line-based keys of another file must not collide
                        r.request_key = format!("{}#v{gen}:{}", main.session_id, r.seq);
                        u.request_key = r.request_key.clone();
                    }
                    r.session_id = main.session_id.clone();
                    r.agent_id = main.session_id.clone();
                    u.session_id = main.session_id.clone();
                    r.source_generation = Some(gen);
                    main.contradictions += i64::from(u.tokens(sem).1);
                    main.requests.push(r);
                    main.usage.push(u);
                    main.bill_keys.push(k);
                    added += 1;
                }
            }
        }
        if missing > 0 || added > 0 {
            let name = path
                .file_name()
                .map(|x| x.to_string_lossy().to_string())
                .unwrap_or_default();
            main.warnings.push((
                "generation_not_contained".into(),
                format!(
                    "{name}: {missing} of {total} records not in {top_name}; {added} billed calls with usage added from it"
                ),
            ));
        }
    }
    Ok(())
}

pub fn parse_all(files: &[SessionFile], sem: DshInputSemantics) -> Result<Vec<ParsedSession>> {
    let mut parsed = Vec::new();
    for f in files {
        let mut fp = parse_file(f, sem)?;
        reconcile_generations(&mut fp, sem)?;
        parsed.push(fp);
    }
    let ids: BTreeSet<String> = parsed.iter().map(|f| f.session_id.clone()).collect();
    let mut children: BTreeMap<String, Vec<FileParse>> = BTreeMap::new();
    let mut mains = Vec::new();
    for f in parsed {
        match f.meta.parent_session.clone() {
            Some(par) if f.meta.delegation_depth > 0 && ids.contains(&par) => {
                children.entry(par).or_default().push(f)
            }
            _ => mains.push(f),
        }
    }
    // nested children (depth > 1) are attached to their root session
    let mut out = Vec::new();
    for m in mains {
        let mut kids = Vec::new();
        let mut queue = vec![m.session_id.clone()];
        while let Some(id) = queue.pop() {
            for c in children.remove(&id).unwrap_or_default() {
                queue.push(c.session_id.clone());
                kids.push(c);
            }
        }
        kids.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        out.push(assemble(m, kids, sem));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_names() {
        assert_eq!(generation("session.jsonl.zstd"), Some(0));
        assert_eq!(generation("session.jsonl"), Some(0));
        assert_eq!(generation("session.v3.jsonl.zstd"), Some(3));
        assert_eq!(generation("session.v12.jsonl"), Some(12));
        assert_eq!(generation("session.lock"), None);
        assert_eq!(generation("session.vx.jsonl"), None);
        assert_eq!(generation("other.jsonl"), None);
    }

    #[test]
    fn entry_skills_map_to_slash_commands() {
        assert_eq!(
            entry_command("trellis-continue").as_deref(),
            Some("/trellis:continue")
        );
        assert_eq!(
            entry_command("trellis-finish-work").as_deref(),
            Some("/trellis:finish-work")
        );
        assert_eq!(entry_command("trellis-check"), None);
        assert_eq!(plain_name("has space"), None);
        assert_eq!(
            plain_name("deepseek-v3-flash").as_deref(),
            Some("deepseek-v3-flash")
        );
    }
}
