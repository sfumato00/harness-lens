//! Claude Code transcript parser (`<projects>/<slug>/<sessionId>.jsonl` plus
//! `<sessionId>/subagents/agent-<agentId>.jsonl` and `.meta.json`).
//!
//! Privacy: only ids, names, lengths, timestamps, usage and structural markers are kept.
//! Text, tool inputs and tool outputs are reduced to character counts.

use crate::cc::{friction, markers};
use crate::model::*;
use crate::util::json_chars;
use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

/// Session-level evidence used by the manifest (names only).
#[derive(Debug, Clone, Default)]
pub struct SessionEvidence {
    pub skills: BTreeSet<String>,
    pub agent_types_listed: BTreeSet<String>,
    pub mcp_servers: BTreeSet<String>,
    pub models: BTreeSet<String>,
    /// agent_id -> effort -> count of requests
    pub efforts: BTreeMap<String, BTreeMap<String, i64>>,
    /// server-side iteration type (e.g. advisor_message) -> count
    pub server_iterations: BTreeMap<String, i64>,
    pub server_iteration_models: BTreeSet<String>,
    /// `advisor_tool` attachment: (available, model)
    pub advisor_tool: Option<(bool, Option<String>)>,
}

#[derive(Debug, Clone, Default)]
pub struct ParsedSession {
    pub session: Session,
    pub agents: Vec<Agent>,
    pub requests: Vec<CcRequest>,
    pub tool_calls: Vec<ToolCall>,
    pub hooks: Vec<Hook>,
    pub markers: Vec<Marker>,
    pub compaction_events: Vec<CompactionEvent>,
    pub evidence: SessionEvidence,
    pub server_iterations: Vec<ServerIteration>,
    pub bad_lines: i64,
    /// ids repeated across this session's files (first file wins; main file first, then
    /// subagent files in name order)
    pub duplicates: Vec<Duplicate>,
    /// dsh only: session facts and raw usage rows
    pub dsh: Option<DshSession>,
    pub dsh_usage: Vec<DshUsageRaw>,
    pub warnings: Vec<IngestWarning>,
}

#[derive(Default)]
struct FileOut {
    requests: Vec<CcRequest>,
    /// request_key -> server-side iterations of the request's last line
    server_iterations: BTreeMap<String, Vec<ServerIteration>>,
    tool_calls: Vec<ToolCall>,
    hooks: Vec<Hook>,
    markers: Vec<Marker>,
    /// tool_use_id -> (agentId, resolvedModel) from toolUseResult of Agent/Task calls
    agent_results: HashMap<String, (String, Option<String>)>,
    cli_version: Option<String>,
    cwd: Option<String>,
    first_ts: Option<String>,
    last_ts: Option<String>,
    bad_lines: i64,
    /// event_id -> timestamp of every `compact_boundary` line
    compactions: BTreeMap<String, Option<String>>,
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(|x| x.as_str()).map(|x| x.to_string())
}

fn i(v: &Value, k: &str) -> i64 {
    v.get(k).and_then(|x| x.as_i64()).unwrap_or(0)
}

fn ttl_split(u: &Value) -> Option<(i64, i64)> {
    let cc = u.get("cache_creation").filter(|c| c.is_object())?;
    Some((
        i(cc, "ephemeral_5m_input_tokens"),
        i(cc, "ephemeral_1h_input_tokens"),
    ))
}

fn iterations(u: &Value) -> &[Value] {
    u.get("iterations")
        .and_then(|x| x.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[])
}

/// Token classes of one usage object. Returns the tokens and whether any cache write has an
/// unknown TTL.
///
/// * The cache-write total is always `cache_creation_input_tokens` (equal to OTel).
/// * With `usage.iterations`, the top-level `cache_creation` TTL object describes only the
///   first iteration, so the TTL split is the sum over the `message` iterations instead.
/// * Without a TTL split at all, the whole write counts as 5m and is flagged (design.md).
/// * If a TTL split does not add up to the total, the remainder is `cache_write_unknown`.
pub fn usage_tokens(u: &Value) -> (Tokens, bool) {
    let total_cw = i(u, "cache_creation_input_tokens");
    let msg_iters: Vec<&Value> = iterations(u)
        .iter()
        .filter(|it| it.get("type").and_then(|t| t.as_str()) == Some("message"))
        .collect();
    let split = if msg_iters.is_empty() {
        ttl_split(u)
    } else {
        msg_iters.iter().try_fold((0, 0), |(a, b), it| {
            ttl_split(it).map(|(x, y)| (a + x, b + y))
        })
    };
    let (w5, w1, wu, unknown) = match split {
        None => (total_cw, 0, 0, total_cw > 0),
        Some((w5, w1)) if w5 + w1 == total_cw => (w5, w1, 0, false),
        Some((w5, w1)) if w5 + w1 < total_cw => (w5, w1, total_cw - w5 - w1, true),
        Some(_) => (0, 0, total_cw, true),
    };
    (
        Tokens {
            input: i(u, "input_tokens"),
            cache_read: i(u, "cache_read_input_tokens"),
            cache_write_5m: w5,
            cache_write_1h: w1,
            cache_write_unknown: wu,
            output: i(u, "output_tokens"),
        },
        unknown,
    )
}

/// Server-side iterations that are not part of the request's own usage (any type other
/// than `message`, e.g. `advisor_message`).
fn server_iterations(key: &str, u: &Value) -> Vec<ServerIteration> {
    iterations(u)
        .iter()
        .enumerate()
        .filter(|(_, it)| it.get("type").and_then(|t| t.as_str()) != Some("message"))
        .map(|(idx, it)| ServerIteration {
            request_key: key.to_string(),
            idx: idx as i64,
            kind: s(it, "type").unwrap_or_else(|| "unknown".into()),
            model: s(it, "model"),
            tokens: usage_tokens(it).0,
        })
        .collect()
}

fn user_text(content: &Value) -> Option<String> {
    match content {
        Value::String(t) => Some(t.clone()),
        Value::Array(blocks) => {
            if blocks
                .iter()
                .any(|b| b.get("type").and_then(|t| t.as_str()) == Some("tool_result"))
            {
                return None;
            }
            let t: Vec<&str> = blocks
                .iter()
                .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
                .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                .collect();
            Some(t.join("\n"))
        }
        _ => None,
    }
}

/// Text of a tool result, only for `friction::classify`.
fn result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(t)) => t.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn parse_file(
    path: &Path,
    session_id: &str,
    agent_id: &str,
    ev: &mut SessionEvidence,
) -> Result<FileOut> {
    let f = fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut out = FileOut::default();
    let mut req_idx: HashMap<String, usize> = HashMap::new();
    let mut tool_idx: HashMap<String, usize> = HashMap::new();
    // Bash commands by tool_use_id, only until the result line is classified
    let mut commands: HashMap<String, String> = HashMap::new();
    // tool calls that ran `ph task land`
    let mut lands: BTreeSet<String> = BTreeSet::new();
    let push_marker = |out: &mut FileOut,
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
            session_id: session_id.to_string(),
            agent_id: agent_id.to_string(),
            seq,
            sub,
            ts: ts.clone(),
            kind: kind.into(),
            value,
            ref_id,
        });
    };

    // split on bytes, not `lines()`: one non-UTF-8 line (e.g. a torn write) must count as a
    // bad line instead of aborting the whole ingest
    for (n, raw) in BufReader::new(f).split(b'\n').enumerate() {
        let raw = raw.with_context(|| format!("read {}", path.display()))?;
        let Ok(line) = std::str::from_utf8(&raw) else {
            out.bad_lines += 1;
            continue;
        };
        if line.trim().is_empty() {
            continue;
        }
        let d: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                out.bad_lines += 1;
                continue;
            }
        };
        let seq = n as i64;
        let ts = s(&d, "timestamp");
        if let Some(t) = &ts {
            if out.first_ts.as_ref().is_none_or(|f| t < f) {
                out.first_ts = Some(t.clone());
            }
            if out.last_ts.as_ref().is_none_or(|l| t > l) {
                out.last_ts = Some(t.clone());
            }
        }
        if let Some(v) = s(&d, "version") {
            out.cli_version = Some(v);
        }
        if out.cwd.is_none() {
            out.cwd = s(&d, "cwd");
        }
        let typ = d.get("type").and_then(|t| t.as_str()).unwrap_or("");
        match typ {
            "assistant" => {
                let m = match d.get("message") {
                    Some(m) => m,
                    None => continue,
                };
                let model = s(m, "model");
                if model.as_deref() == Some("<synthetic>") {
                    continue;
                }
                let request_id = s(&d, "requestId");
                let key = match s(m, "id").or_else(|| request_id.clone()) {
                    Some(k) => k,
                    None => continue,
                };
                let (tokens, ttl_unknown) = usage_tokens(m.get("usage").unwrap_or(&Value::Null));
                let effort = s(&d, "effort");
                let idx = *req_idx.entry(key.clone()).or_insert_with(|| {
                    out.requests.push(CcRequest {
                        request_key: key.clone(),
                        request_id: request_id.clone(),
                        session_id: session_id.to_string(),
                        agent_id: agent_id.to_string(),
                        seq,
                        ts: ts.clone(),
                        model: model.clone(),
                        effort: effort.clone(),
                        ..Default::default()
                    });
                    out.requests.len() - 1
                });
                let r = &mut out.requests[idx];
                // Lines sharing a message.id are streaming snapshots: the LAST line's usage is final.
                r.tokens = tokens;
                r.ttl_unknown = ttl_unknown;
                r.lines += 1;
                // same rule for server-side iterations: the last line's list is final
                let its = server_iterations(&key, m.get("usage").unwrap_or(&Value::Null));
                out.server_iterations.insert(key.clone(), its);
                if r.request_id.is_none() {
                    r.request_id = request_id;
                }
                if let Some(e) = &effort {
                    if r.lines == 1 {
                        *ev.efforts
                            .entry(agent_id.to_string())
                            .or_default()
                            .entry(e.clone())
                            .or_default() += 1;
                    }
                }
                if let Some(mo) = &model {
                    ev.models.insert(mo.clone());
                }
                let blocks = m
                    .get("content")
                    .and_then(|c| c.as_array())
                    .cloned()
                    .unwrap_or_default();
                for b in blocks {
                    if b.get("type").and_then(|t| t.as_str()) != Some("tool_use") {
                        continue;
                    }
                    let id = s(&b, "id").unwrap_or_default();
                    let name = s(&b, "name").unwrap_or_default();
                    let input = b.get("input").cloned().unwrap_or(Value::Null);
                    let subagent_type = s(&input, "subagent_type");
                    if !tool_idx.contains_key(&id) {
                        out.tool_calls.push(ToolCall {
                            tool_use_id: id.clone(),
                            session_id: session_id.to_string(),
                            agent_id: agent_id.to_string(),
                            request_key: key.clone(),
                            ts_start: ts.clone(),
                            ts_end: None,
                            name: name.clone(),
                            status: "pending".into(),
                            input_chars: json_chars(&input),
                            result_chars: None,
                            subagent_type: subagent_type.clone(),
                            error_category: None,
                        });
                        tool_idx.insert(id.clone(), out.tool_calls.len() - 1);
                    }
                    let work = match name.as_str() {
                        "Read" | "Write" | "Edit" | "MultiEdit" => {
                            markers::task_of_files(s(&input, "file_path").as_deref(), None)
                        }
                        "Bash" => markers::task_of_files(None, s(&input, "command").as_deref()),
                        _ => None,
                    };
                    if let Some(task) = work {
                        push_marker(&mut out, seq, &ts, "task_files", task, Some(id.clone()));
                    }
                    match name.as_str() {
                        "Bash" => {
                            let cmd = s(&input, "command").unwrap_or_default();
                            for (verb, arg) in markers::task_commands(&cmd) {
                                push_marker(
                                    &mut out,
                                    seq,
                                    &ts,
                                    "task_cmd",
                                    format!("{verb} {arg}").trim().to_string(),
                                    Some(id.clone()),
                                );
                            }
                            for c in markers::ph_commands(&cmd) {
                                if c.is_land {
                                    lands.insert(id.clone());
                                }
                                push_marker(
                                    &mut out,
                                    seq,
                                    &ts,
                                    "task_cmd",
                                    format!("{} {}", c.verb, c.arg).trim().to_string(),
                                    Some(id.clone()),
                                );
                            }
                            for step in markers::phase_steps(&cmd) {
                                push_marker(&mut out, seq, &ts, "step", step, Some(id.clone()));
                            }
                            commands.insert(id.clone(), cmd);
                        }
                        "Skill" => {
                            if let Some(sk) = s(&input, "skill") {
                                push_marker(&mut out, seq, &ts, "skill", sk, Some(id.clone()));
                            }
                        }
                        "Agent" | "Task" => {
                            let task = s(&input, "prompt")
                                .and_then(|p| markers::active_task(&p))
                                .unwrap_or_default();
                            let st = subagent_type.clone().unwrap_or_default();
                            push_marker(
                                &mut out,
                                seq,
                                &ts,
                                "dispatch",
                                format!("{st}|{task}"),
                                Some(id.clone()),
                            );
                        }
                        _ => {}
                    }
                }
            }
            "user" => {
                let m = match d.get("message") {
                    Some(m) => m,
                    None => continue,
                };
                let content = m.get("content").cloned().unwrap_or(Value::Null);
                let mut last_result_id = None;
                if let Some(blocks) = content.as_array() {
                    for b in blocks {
                        if b.get("type").and_then(|t| t.as_str()) != Some("tool_result") {
                            continue;
                        }
                        let tid = s(b, "tool_use_id").unwrap_or_default();
                        if let Some(&ix) = tool_idx.get(&tid) {
                            let tc = &mut out.tool_calls[ix];
                            tc.ts_end = ts.clone();
                            let err = b.get("is_error").and_then(|e| e.as_bool()).unwrap_or(false);
                            tc.status = if err { "error".into() } else { "ok".into() };
                            tc.result_chars =
                                Some(json_chars(b.get("content").unwrap_or(&Value::Null)));
                            let cmd = commands.remove(&tid).unwrap_or_default();
                            let is_land = lands.contains(&tid);
                            let text = if err || is_land {
                                result_text(b.get("content"))
                            } else {
                                String::new()
                            };
                            tc.error_category = err.then(|| friction::classify(&text, &cmd).into());
                            if is_land && (err || markers::land_refused(&text)) {
                                // a refused `ph task land` ends no task
                                out.markers.retain(|m| {
                                    m.kind != "task_cmd"
                                        || m.ref_id.as_deref() != Some(&tid)
                                        || !m.value.starts_with("archive ")
                                });
                            }
                        }
                        last_result_id = Some(tid);
                    }
                }
                if let (Some(tid), Some(r)) = (last_result_id, d.get("toolUseResult")) {
                    if let Some(aid) = s(r, "agentId") {
                        out.agent_results.insert(tid, (aid, s(r, "resolvedModel")));
                    }
                }
                let is_meta = d.get("isMeta").and_then(|x| x.as_bool()).unwrap_or(false);
                if is_meta {
                    continue;
                }
                if let Some(text) = user_text(&content) {
                    let t = text.trim_start();
                    if t.starts_with("<local-command-stdout>")
                        || t.starts_with("<local-command-caveat>")
                    {
                        continue;
                    }
                    let cmds = markers::command_names(&text);
                    if let Some((aid, status)) = markers::notification(&text) {
                        push_marker(&mut out, seq, &ts, "turn", "notification".into(), None);
                        push_marker(&mut out, seq, &ts, "notification", status, Some(aid));
                    } else if let Some(c) = cmds.first() {
                        push_marker(&mut out, seq, &ts, "turn", format!("command:{c}"), None);
                        // `/trellis:continue <task>` names its task explicitly
                        if c.ends_with("trellis:continue") {
                            if let Some(t) = markers::command_task_arg(&text) {
                                push_marker(&mut out, seq, &ts, "continue_task", t, None);
                            }
                        }
                    } else {
                        push_marker(&mut out, seq, &ts, "turn", "prompt".into(), None);
                    }
                }
            }
            "attachment" => {
                let a = match d.get("attachment") {
                    Some(a) => a,
                    None => continue,
                };
                let at = s(a, "type").unwrap_or_default();
                if at.starts_with("hook_") {
                    let out_chars = json_chars(a.get("content").unwrap_or(&Value::Null))
                        + json_chars(a.get("stdout").unwrap_or(&Value::Null));
                    out.hooks.push(Hook {
                        session_id: session_id.to_string(),
                        agent_id: agent_id.to_string(),
                        seq,
                        ts: ts.clone(),
                        kind: at.clone(),
                        hook_event: s(a, "hookEvent"),
                        hook_name: s(a, "hookName"),
                        exit_code: a.get("exitCode").and_then(|x| x.as_i64()),
                        duration_ms: a.get("durationMs").and_then(|x| x.as_i64()),
                        output_chars: out_chars,
                    });
                    // States come from the context actually injected (hook_additional_context).
                    if at == "hook_additional_context" {
                        let mut texts = Vec::new();
                        match a.get("content") {
                            Some(Value::String(t)) => texts.push(t.clone()),
                            Some(Value::Array(xs)) => {
                                texts.extend(xs.iter().filter_map(|x| x.as_str().map(String::from)))
                            }
                            _ => {}
                        }
                        for t in texts {
                            for st in markers::states(&t) {
                                push_marker(&mut out, seq, &ts, "state", st.encode(), None);
                            }
                        }
                    }
                }
                let names = |k: &str| -> Vec<String> {
                    a.get(k)
                        .and_then(|x| x.as_array())
                        .map(|xs| {
                            xs.iter()
                                .filter_map(|x| x.as_str().map(String::from))
                                .collect()
                        })
                        .unwrap_or_default()
                };
                match at.as_str() {
                    "skill_listing" => ev.skills.extend(names("names")),
                    "advisor_tool" => {
                        let avail = a
                            .get("available")
                            .and_then(|x| x.as_bool())
                            .unwrap_or(false);
                        ev.advisor_tool = Some((avail, s(a, "model")));
                    }
                    "agent_listing_delta" => ev.agent_types_listed.extend(names("addedTypes")),
                    "mcp_instructions_delta" => ev.mcp_servers.extend(names("addedNames")),
                    // background-agent completions can arrive as queued notifications
                    "queued_command" => {
                        if let Some((aid, status)) =
                            s(a, "prompt").as_deref().and_then(markers::notification)
                        {
                            push_marker(&mut out, seq, &ts, "notification", status, Some(aid));
                        }
                    }
                    _ => {}
                }
            }
            "system" if s(&d, "subtype").as_deref() == Some("compact_boundary") => {
                let id =
                    s(&d, "uuid").unwrap_or_else(|| format!("claude-code:{session_id}:line:{seq}"));
                out.compactions.entry(id).or_insert_with(|| ts.clone());
            }
            _ => {}
        }
    }
    Ok(out)
}

/// Parse one main session file plus its subagents.
pub fn parse_session(main: &Path) -> Result<ParsedSession> {
    let sid = main
        .file_stem()
        .and_then(|x| x.to_str())
        .context("session file name")?
        .to_string();
    let mut ev = SessionEvidence::default();
    let mut files: Vec<(String, FileOut, Option<Value>)> = Vec::new();
    files.push((sid.clone(), parse_file(main, &sid, &sid, &mut ev)?, None));

    let sub_dir = main.with_file_name(&sid).join("subagents");
    if sub_dir.is_dir() {
        let mut names: Vec<PathBuf> = fs::read_dir(&sub_dir)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                let n = p.file_name().and_then(|x| x.to_str()).unwrap_or("");
                n.starts_with("agent-") && n.ends_with(".jsonl")
            })
            .collect();
        names.sort();
        for p in names {
            let stem = p.file_stem().and_then(|x| x.to_str()).unwrap_or("");
            let aid = stem.trim_start_matches("agent-").to_string();
            let meta_path = p.with_file_name(format!("{stem}.meta.json"));
            let meta = fs::read_to_string(&meta_path)
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok());
            let fo = parse_file(&p, &sid, &aid, &mut ev)?;
            files.push((aid, fo, meta));
        }
    }

    // tool_use_id -> agent whose file issued it; and Agent results by tool_use_id
    let mut issuer: HashMap<String, String> = HashMap::new();
    let mut results: HashMap<String, (String, Option<String>)> = HashMap::new();
    for (aid, fo, _) in &files {
        for tc in &fo.tool_calls {
            issuer.insert(tc.tool_use_id.clone(), aid.clone());
        }
        results.extend(fo.agent_results.clone());
    }
    let by_agent: HashMap<String, (String, Option<String>)> = results
        .iter()
        .map(|(tid, (aid, model))| (aid.clone(), (tid.clone(), model.clone())))
        .collect();

    let mut p = ParsedSession {
        evidence: ev,
        ..Default::default()
    };
    let mut first_ts: Option<String> = None;
    let mut last_ts: Option<String> = None;
    let mut compactions: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut req_owner: HashMap<String, String> = HashMap::new();
    let mut tool_owner: HashMap<String, String> = HashMap::new();
    for (idx, (aid, fo, meta)) in files.into_iter().enumerate() {
        if idx == 0 {
            p.session.cli_version = fo.cli_version.clone();
            p.session.cwd = fo.cwd.clone();
            p.agents.push(Agent {
                agent_id: aid.clone(),
                session_id: sid.clone(),
                role: "orchestrator".into(),
                spawn_depth: 0,
                ..Default::default()
            });
        } else {
            let meta = meta.unwrap_or(Value::Null);
            let agent_type = s(&meta, "agentType");
            let tool_use_id =
                s(&meta, "toolUseId").or_else(|| by_agent.get(&aid).map(|x| x.0.clone()));
            let resolved_model = by_agent.get(&aid).and_then(|x| x.1.clone());
            let parent = tool_use_id.as_ref().and_then(|t| issuer.get(t).cloned());
            p.agents.push(Agent {
                agent_id: aid.clone(),
                session_id: sid.clone(),
                parent_agent_id: parent,
                role: agent_type
                    .as_deref()
                    .map(role_for_agent_type)
                    .unwrap_or_else(|| "subagent".into()),
                agent_type,
                tool_use_id,
                resolved_model,
                spawn_depth: meta.get("spawnDepth").and_then(|x| x.as_i64()).unwrap_or(1),
            });
        }
        for t in [&fo.first_ts, &fo.last_ts].into_iter().flatten() {
            if first_ts.as_ref().is_none_or(|f| t < f) {
                first_ts = Some(t.clone());
            }
            if last_ts.as_ref().is_none_or(|l| t > l) {
                last_ts = Some(t.clone());
            }
        }
        if p.session.cli_version.is_none() {
            p.session.cli_version = fo.cli_version.clone();
        }
        p.bad_lines += fo.bad_lines;
        for (eid, ts) in fo.compactions {
            compactions.entry(eid).or_insert(ts);
        }
        // an id already taken by an earlier file of this session is a copy: keep the first
        let mut dup = |kind: &str, key: &str, owner: &mut HashMap<String, String>| -> bool {
            match owner.get(key) {
                Some(first) => {
                    p.duplicates.push(Duplicate {
                        session_id: sid.clone(),
                        kind: kind.into(),
                        key: key.into(),
                        kept_in: format!("agent:{first}"),
                    });
                    true
                }
                None => {
                    owner.insert(key.to_string(), aid.clone());
                    false
                }
            }
        };
        let mut dropped: BTreeSet<String> = BTreeSet::new();
        let mut reqs = Vec::new();
        for r in fo.requests {
            if dup("request", &r.request_key, &mut req_owner) {
                dropped.insert(r.request_key);
            } else {
                reqs.push(r);
            }
        }
        let mut tools = Vec::new();
        for t in fo.tool_calls {
            if !dup("tool_call", &t.tool_use_id, &mut tool_owner) {
                tools.push(t);
            }
        }
        for (key, its) in fo.server_iterations {
            if dropped.contains(&key) {
                continue;
            }
            for it in its {
                *p.evidence
                    .server_iterations
                    .entry(it.kind.clone())
                    .or_default() += 1;
                if let Some(m) = &it.model {
                    p.evidence.server_iteration_models.insert(m.clone());
                }
                p.server_iterations.push(it);
            }
        }
        p.requests.extend(reqs);
        p.tool_calls.extend(tools);
        p.hooks.extend(fo.hooks);
        p.markers.extend(fo.markers);
    }
    p.compaction_events = compactions
        .into_iter()
        .map(|(event_id, ts)| CompactionEvent {
            event_id,
            session_id: sid.clone(),
            harness: "claude-code".into(),
            ts,
        })
        .collect();
    p.session.session_id = sid;
    p.session.harness = "claude-code".into();
    p.session.started_at = first_ts;
    p.session.ended_at = last_ts;
    p.session.source_path = main.display().to_string();
    p.session.compactions = p.compaction_events.len() as i64;
    Ok(p)
}

/// Expand CLI paths into main session files. A directory yields its top-level `*.jsonl`
/// files; `subagents/` and `tool-results/` are reached through their session.
pub fn discover(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut out = BTreeSet::new();
    for p in paths {
        if p.is_file() {
            out.insert(p.clone());
        } else if p.is_dir() {
            for e in fs::read_dir(p)? {
                let e = e?.path();
                if e.is_file() && e.extension().and_then(|x| x.to_str()) == Some("jsonl") {
                    out.insert(e);
                }
            }
        } else {
            anyhow::bail!("no such file or directory: {}", p.display());
        }
    }
    Ok(out.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn line(id: &str, out: i64, block: &str) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"2026-10-04T00:00:00.000Z","requestId":"req_{id}","message":{{"id":"msg_{id}","model":"claude-opus-4-5","content":[{block}],"usage":{{"input_tokens":2,"cache_read_input_tokens":100,"cache_creation_input_tokens":30,"cache_creation":{{"ephemeral_5m_input_tokens":10,"ephemeral_1h_input_tokens":20}},"output_tokens":{out}}}}}}}"#
        )
    }

    #[test]
    fn content_block_lines_are_one_request_with_last_usage() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s1.jsonl");
        let mut f = fs::File::create(&p).unwrap();
        // three content-block lines of one request; output grows while streaming
        writeln!(f, "{}", line("a", 8, r#"{"type":"thinking"}"#)).unwrap();
        writeln!(f, "{}", line("a", 8, r#"{"type":"text","text":"<len:5>"}"#)).unwrap();
        writeln!(
            f,
            "{}",
            line(
                "a",
                365,
                r#"{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"<len:9>"}}"#
            )
        )
        .unwrap();
        // an exact duplicate line must not be double counted either
        writeln!(f, "{}", line("b", 4, r#"{"type":"text","text":"x"}"#)).unwrap();
        writeln!(f, "{}", line("b", 4, r#"{"type":"text","text":"x"}"#)).unwrap();
        drop(f);
        let ps = parse_session(&p).unwrap();
        assert_eq!(ps.requests.len(), 2);
        let a = &ps.requests[0];
        assert_eq!(a.request_key, "msg_a");
        assert_eq!(a.request_id.as_deref(), Some("req_a"));
        assert_eq!(a.lines, 3);
        assert_eq!(
            a.tokens,
            Tokens {
                input: 2,
                cache_read: 100,
                cache_write_5m: 10,
                cache_write_1h: 20,
                cache_write_unknown: 0,
                output: 365
            }
        );
        assert_eq!(a.tokens.total_input(), 132);
        assert_eq!(ps.requests[1].tokens.output, 4);
        assert_eq!(ps.tool_calls.len(), 1);
        assert_eq!(ps.tool_calls[0].input_chars, 9);
    }

    #[test]
    fn malformed_lines_are_counted_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s2.jsonl");
        let mut f = fs::File::create(&p).unwrap();
        writeln!(f, "{}", line("a", 8, r#"{"type":"text","text":"x"}"#)).unwrap();
        f.write_all(b"{\"type\":\"user\",\"x\":\"\xff\xfe\"}\n")
            .unwrap(); // invalid UTF-8
        writeln!(f, r#"{{"type":"assistant","message":{{"id":"msg_t""#).unwrap(); // truncated
                                                                                  // valid JSON with unexpected shapes must not panic
        writeln!(f, r#"{{"type":"assistant","message":"str"}}"#).unwrap();
        writeln!(
            f,
            r#"{{"type":"assistant","message":{{"id":"msg_w","usage":[1,2],"content":{{"a":1}}}}}}"#
        )
        .unwrap();
        writeln!(f, r#"{{"type":"user","message":{{"content":[1,null,{{"type":"tool_result"}}]}},"toolUseResult":"s"}}"#).unwrap();
        writeln!(f, r#"{{"type":"attachment","attachment":{{"type":"hook_additional_context","content":7}}}}"#).unwrap();
        writeln!(f, "{}", line("b", 4, r#"{"type":"text","text":"x"}"#)).unwrap();
        drop(f);
        let ps = parse_session(&p).unwrap();
        assert_eq!(ps.bad_lines, 2);
        let keys: Vec<&str> = ps.requests.iter().map(|r| r.request_key.as_str()).collect();
        assert_eq!(keys, ["msg_a", "msg_w", "msg_b"]);
        assert_eq!(ps.requests[1].tokens, Tokens::default());
    }

    #[test]
    fn missing_ttl_split_counts_as_5m_and_is_flagged() {
        let (t, unknown) = usage_tokens(
            &serde_json::json!({"input_tokens":1,"cache_creation_input_tokens":50,"output_tokens":2}),
        );
        assert!(unknown);
        assert_eq!(t.cache_write_5m, 50);
        assert_eq!(t.cache_write_1h, 0);
    }

    #[test]
    fn iterations_give_the_ttl_split_and_advisor_rows() {
        // shape of request …4zLtwDwf (live run 2026-10-05)
        let u = serde_json::json!({
            "input_tokens": 4, "cache_read_input_tokens": 87370, "output_tokens": 342,
            "cache_creation_input_tokens": 3237,
            "cache_creation": {"ephemeral_5m_input_tokens": 0, "ephemeral_1h_input_tokens": 2368},
            "iterations": [
                {"type": "message", "input_tokens": 2, "output_tokens": 158, "cache_read_input_tokens": 42501,
                 "cache_creation_input_tokens": 2368,
                 "cache_creation": {"ephemeral_5m_input_tokens": 0, "ephemeral_1h_input_tokens": 2368}},
                {"type": "advisor_message", "model": "claude-opus-4-5", "input_tokens": 46315, "output_tokens": 2298,
                 "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0},
                {"type": "message", "input_tokens": 2, "output_tokens": 184, "cache_read_input_tokens": 44869,
                 "cache_creation_input_tokens": 869,
                 "cache_creation": {"ephemeral_5m_input_tokens": 869, "ephemeral_1h_input_tokens": 0}}
            ]
        });
        let (t, unknown) = usage_tokens(&u);
        assert!(!unknown);
        assert_eq!(
            t,
            Tokens {
                input: 4,
                cache_read: 87370,
                cache_write_5m: 869,
                cache_write_1h: 2368,
                cache_write_unknown: 0,
                output: 342
            }
        );
        let its = server_iterations("msg_x", &u);
        assert_eq!(its.len(), 1);
        assert_eq!((its[0].idx, its[0].kind.as_str()), (1, "advisor_message"));
        assert_eq!((its[0].tokens.input, its[0].tokens.output), (46315, 2298));

        // a split that does not add up: the remainder is unknown-TTL and flagged
        let (t, unknown) = usage_tokens(&serde_json::json!({
            "cache_creation_input_tokens": 100,
            "iterations": [{"type": "message", "cache_creation": {"ephemeral_5m_input_tokens": 30, "ephemeral_1h_input_tokens": 50}}]
        }));
        assert!(unknown);
        assert_eq!(
            (t.cache_write_5m, t.cache_write_1h, t.cache_write_unknown),
            (30, 50, 20)
        );
        assert_eq!(t.cache_write(), 100);
    }
}
