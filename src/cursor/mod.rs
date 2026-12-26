//! Cursor local agent log parser: dual-mode support for
//! 1. `cursor-agent` JSON / NDJSON (`-p --output-format json|stream-json`) with `usage` objects
//!    (`token_coverage = "full"` or `"partial"`), and
//! 2. Cursor IDE GUI `agent-transcripts/*/*.jsonl` without usage
//!    (`token_coverage = "unmetered"`, zero `llm_requests` rows).
//!
//! Privacy (R7): never reads credential/auth stores; zero prompt, command, or output text is
//! ever stored in DuckDB.

use crate::cc::transcript::ParsedSession;
use crate::cc::{friction, markers};
use crate::model::*;
use crate::util::{format_ts_ms, json_chars};
use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(|x| x.as_str()).map(String::from)
}

fn i_any(v: &Value, keys: &[&str]) -> Option<i64> {
    keys.iter()
        .find_map(|k| v.get(*k).and_then(|x| x.as_i64()))
        .filter(|&n| n >= 0)
}

fn is_sensitive_filename(name: &str) -> bool {
    let l = name.to_ascii_lowercase();
    l.contains("credential")
        || l.contains("secret")
        || l.contains("token")
        || l.contains("auth")
        || l == "settings.json"
}

/// Discover Cursor agent transcript `.jsonl` / `cursor-agent` `.json` files safely.
pub fn discover(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut out = BTreeSet::new();
    fn walk(dir: &Path, out: &mut BTreeSet<PathBuf>) -> Result<()> {
        let mut entries: Vec<PathBuf> = fs::read_dir(dir)
            .with_context(|| format!("read {}", dir.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect();
        entries.sort();
        for p in entries {
            let name = p.file_name().and_then(|x| x.to_str()).unwrap_or("");
            if is_sensitive_filename(name) {
                continue;
            }
            if p.is_dir() {
                walk(&p, out)?;
            } else if p.is_file() {
                let ext = p.extension().and_then(|x| x.to_str());
                if matches!(ext, Some("jsonl") | Some("json")) {
                    out.insert(p);
                }
            }
        }
        Ok(())
    }
    for p in paths {
        if p.is_file() {
            out.insert(p.clone());
        } else if p.is_dir() {
            walk(p, &mut out)?;
        } else {
            anyhow::bail!("no such file or directory: {}", p.display());
        }
    }
    Ok(out.into_iter().collect())
}

fn file_mtime_iso(path: &Path) -> Option<String> {
    let m = fs::metadata(path).ok()?.modified().ok()?;
    let ms = m.duration_since(UNIX_EPOCH).ok()?.as_millis() as i64;
    Some(format_ts_ms(ms))
}

fn push_marker(
    markers_out: &mut Vec<Marker>,
    session_id: &str,
    seq: i64,
    ts: &Option<String>,
    kind: &str,
    value: String,
    ref_id: Option<String>,
) {
    let sub = markers_out
        .iter()
        .rev()
        .take_while(|m| m.seq == seq)
        .count() as i64;
    markers_out.push(Marker {
        session_id: session_id.to_string(),
        agent_id: session_id.to_string(),
        seq,
        sub,
        ts: ts.clone(),
        kind: kind.into(),
        value,
        ref_id,
    });
}

fn parse_usage_obj(u: &Value) -> Option<(Tokens, Option<i64>, bool)> {
    if !u.is_object() {
        return None;
    }
    let input = i_any(u, &["input_tokens", "inputTokens"]);
    let output = i_any(u, &["output_tokens", "outputTokens"]);
    if input.is_none() && output.is_none() {
        return None;
    }
    let cached = i_any(u, &["cached_input_tokens", "cacheReadTokens"]).unwrap_or(0);
    let cw = i_any(u, &["cache_creation_input_tokens", "cacheWriteTokens"]).unwrap_or(0);
    let reasoning = i_any(u, &["reasoning_tokens", "reasoningTokens"]).filter(|&r| r > 0);
    let full = input.is_some() && output.is_some();
    Some((
        Tokens {
            input: input.unwrap_or(0),
            cache_read: cached,
            cache_write_5m: 0,
            cache_write_1h: 0,
            cache_write_unknown: cw,
            output: output.unwrap_or(0),
        },
        reasoning,
        full,
    ))
}

/// Parse one Cursor transcript (`.jsonl`) or `cursor-agent` output (`.json`/`.jsonl`).
pub fn parse_session(path: &Path) -> Result<ParsedSession> {
    let sid = path
        .file_stem()
        .and_then(|x| x.to_str())
        .unwrap_or("cursor-session")
        .to_string();

    let mut records: Vec<(i64, Value)> = Vec::new();
    let mut bad_lines = 0i64;
    if path.extension().and_then(|x| x.to_str()) == Some("json") {
        let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(map)) => records.push((0, Value::Object(map))),
            Ok(Value::Array(arr)) => {
                for (idx, v) in arr.into_iter().enumerate() {
                    if v.is_object() {
                        records.push((idx as i64, v));
                    } else {
                        bad_lines += 1;
                    }
                }
            }
            _ => bad_lines += 1,
        }
    } else {
        let f = fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
        for (n, raw) in BufReader::new(f).split(b'\n').enumerate() {
            let raw = raw.with_context(|| format!("read {}", path.display()))?;
            let Ok(line) = std::str::from_utf8(&raw) else {
                bad_lines += 1;
                continue;
            };
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(line) {
                Ok(v) if v.is_object() => records.push((n as i64, v)),
                _ => bad_lines += 1,
            }
        }
    }

    let mut requests: Vec<CcRequest> = Vec::new();
    let mut tool_calls: Vec<ToolCall> = Vec::new();
    let mut markers_out: Vec<Marker> = Vec::new();
    let mut compaction_events: Vec<CompactionEvent> = Vec::new();
    let mut first_ts: Option<String> = None;
    let mut last_ts: Option<String> = None;
    let mut compactions = 0i64;
    let mut any_partial = false;
    let mut last_cmd = String::new();
    let mut last_tc_idx: Option<usize> = None;

    for (seq, d) in &records {
        let seq = *seq;
        let ts = s(d, "timestamp").or_else(|| s(d, "created_at"));
        if let Some(t) = &ts {
            if first_ts.as_ref().is_none_or(|f| t < f) {
                first_ts = Some(t.clone());
            }
            if last_ts.as_ref().is_none_or(|l| t > l) {
                last_ts = Some(t.clone());
            }
        }

        // 1. Check for cursor-agent JSON/NDJSON usage
        if let Some(u) = d.get("usage").filter(|x| x.is_object()) {
            if let Some((tokens, reasoning, full)) = parse_usage_obj(u) {
                if !full {
                    any_partial = true;
                }
                let model = s(d, "model");
                let provider = s(d, "provider").or_else(|| Some("cursor".into()));
                let key = s(d, "request_id")
                    .or_else(|| s(d, "id"))
                    .map(|id| format!("cursor:{sid}:{id}"))
                    .unwrap_or_else(|| format!("cursor:{sid}:req:{seq}"));
                requests.push(CcRequest {
                    request_key: key,
                    request_id: s(d, "request_id"),
                    session_id: sid.clone(),
                    agent_id: sid.clone(),
                    seq,
                    ts: ts.clone(),
                    model,
                    effort: s(d, "effort"),
                    tokens,
                    ttl_unknown: tokens.cache_write_unknown > 0,
                    lines: 1,
                    provider,
                    reasoning,
                    kind: Some("message".into()),
                    source_generation: None,
                });
            }
        }

        let typ = d.get("type").and_then(|x| x.as_str()).unwrap_or("");
        if typ.to_ascii_lowercase().contains("compact") {
            compactions += 1;
            compaction_events.push(CompactionEvent {
                event_id: format!("cursor:{sid}:{seq}"),
                session_id: sid.clone(),
                harness: "cursor".into(),
                ts: ts.clone(),
            });
        }
        if typ == "turn_ended" {
            let status_s = s(d, "status").unwrap_or_default();
            let err_val = d.get("error").filter(|e| !e.is_null());
            if err_val.is_some() || status_s.eq_ignore_ascii_case("error") {
                let err_txt = err_val
                    .and_then(|e| {
                        e.as_str()
                            .map(String::from)
                            .or_else(|| s(e, "message"))
                            .or_else(|| s(e, "error"))
                    })
                    .unwrap_or_else(|| status_s.clone());
                let cat = friction::classify(&err_txt, &last_cmd).to_string();
                if let Some(idx) = last_tc_idx {
                    let tc = &mut tool_calls[idx];
                    tc.status = "error".into();
                    tc.error_category = Some(cat);
                } else {
                    tool_calls.push(ToolCall {
                        tool_use_id: format!("cursor:{sid}:turn_err:{seq}"),
                        session_id: sid.clone(),
                        agent_id: sid.clone(),
                        request_key: format!("cursor:{sid}:turn:{seq}"),
                        ts_start: ts.clone(),
                        ts_end: ts.clone(),
                        name: "turn".into(),
                        status: "error".into(),
                        input_chars: 0,
                        result_chars: None,
                        subagent_type: None,
                        error_category: Some(cat),
                    });
                }
            }
            continue;
        }

        // 2. IDE GUI agent-transcripts role/message structure
        let role = d.get("role").and_then(|x| x.as_str()).unwrap_or("");
        let msg = d.get("message");
        if role == "user" {
            push_marker(
                &mut markers_out,
                &sid,
                seq,
                &ts,
                "turn",
                "prompt".into(),
                None,
            );
            if let Some(blocks) = msg
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_array())
            {
                for b in blocks {
                    if let Some(txt) = b.get("text").and_then(|t| t.as_str()) {
                        for st in markers::states(txt) {
                            push_marker(
                                &mut markers_out,
                                &sid,
                                seq,
                                &ts,
                                "state",
                                st.encode(),
                                None,
                            );
                        }
                    }
                }
            }
        } else if role == "assistant" {
            if let Some(blocks) = msg
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_array())
            {
                for (bi, b) in blocks.iter().enumerate() {
                    let bt = b.get("type").and_then(|x| x.as_str()).unwrap_or("");
                    if bt != "tool_use" && bt != "tool_call" && bt != "tool-call" {
                        continue;
                    }
                    let name = s(b, "name").unwrap_or_else(|| "unknown".into());
                    let input = b.get("input").unwrap_or(&Value::Null);
                    let tuid = s(b, "id")
                        .map(|id| format!("cursor:{sid}:{id}"))
                        .unwrap_or_else(|| format!("cursor:{sid}:{seq}:{bi}"));
                    let idx = tool_calls.len();
                    tool_calls.push(ToolCall {
                        tool_use_id: tuid.clone(),
                        session_id: sid.clone(),
                        agent_id: sid.clone(),
                        request_key: format!("cursor:{sid}:turn:{seq}"),
                        ts_start: ts.clone(),
                        ts_end: ts.clone(),
                        name: name.clone(),
                        status: "ok".into(),
                        input_chars: json_chars(input),
                        result_chars: None,
                        subagent_type: s(input, "subagent_type"),
                        error_category: None,
                    });
                    last_tc_idx = Some(idx);
                    match name.as_str() {
                        "Shell" | "Bash" | "run_terminal_cmd" => {
                            let cmd = s(input, "command").unwrap_or_default();
                            if let Some(task) = markers::task_of_files(None, Some(&cmd)) {
                                push_marker(
                                    &mut markers_out,
                                    &sid,
                                    seq,
                                    &ts,
                                    "task_files",
                                    task,
                                    Some(tuid.clone()),
                                );
                            }
                            for (verb, arg) in markers::task_commands(&cmd) {
                                push_marker(
                                    &mut markers_out,
                                    &sid,
                                    seq,
                                    &ts,
                                    "task_cmd",
                                    format!("{verb} {arg}").trim().to_string(),
                                    Some(tuid.clone()),
                                );
                            }
                            for c in markers::ph_commands(&cmd) {
                                push_marker(
                                    &mut markers_out,
                                    &sid,
                                    seq,
                                    &ts,
                                    "task_cmd",
                                    format!("{} {}", c.verb, c.arg).trim().to_string(),
                                    Some(tuid.clone()),
                                );
                            }
                            for step in markers::phase_steps(&cmd) {
                                push_marker(
                                    &mut markers_out,
                                    &sid,
                                    seq,
                                    &ts,
                                    "step",
                                    step,
                                    Some(tuid.clone()),
                                );
                            }
                            last_cmd = cmd;
                        }
                        "Read" | "Write" | "StrReplace" | "Delete" => {
                            let fp = s(input, "path").or_else(|| s(input, "file_path"));
                            if let Some(task) = markers::task_of_files(fp.as_deref(), None) {
                                push_marker(
                                    &mut markers_out,
                                    &sid,
                                    seq,
                                    &ts,
                                    "task_files",
                                    task,
                                    Some(tuid),
                                );
                            }
                            last_cmd.clear();
                        }
                        _ => {
                            last_cmd.clear();
                        }
                    }
                }
            }
        }
    }

    // IDE GUI transcripts omit timestamps: fall back to file mtime so window filtering works.
    if first_ts.is_none() && last_ts.is_none() {
        if let Some(mt) = file_mtime_iso(path) {
            first_ts = Some(mt.clone());
            last_ts = Some(mt.clone());
            for tc in &mut tool_calls {
                if tc.ts_start.is_none() {
                    tc.ts_start = Some(mt.clone());
                }
            }
        }
    }

    let token_coverage = if requests.is_empty() {
        "unmetered"
    } else if any_partial {
        "partial"
    } else {
        "full"
    };

    Ok(ParsedSession {
        session: Session {
            session_id: sid.clone(),
            harness: "cursor".into(),
            cli_version: None,
            cwd: None,
            started_at: first_ts,
            ended_at: last_ts,
            source_path: path.display().to_string(),
            compactions,
            token_coverage: Some(token_coverage.into()),
        },
        agents: vec![Agent {
            agent_id: sid.clone(),
            session_id: sid,
            role: "orchestrator".into(),
            spawn_depth: 0,
            ..Default::default()
        }],
        requests,
        tool_calls,
        markers: markers_out,
        compaction_events,
        bad_lines,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use serde_json::json;

    const SECRET: &str = "CURSOR_R7_SENTINEL_7788";

    #[test]
    fn ide_gui_transcript_is_unmetered_with_markers_friction_and_r7() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("gui-session.jsonl");
        let lines = [
            json!({"role":"user","message":{"content":[{"type":"text","text":SECRET}]}}),
            json!({"role":"assistant","message":{"content":[{"type":"tool_use","name":"Shell","input":{"command":format!("ph task start 12-23-sample # {SECRET}")}}]}}),
            json!({"role":"assistant","message":{"content":[{"type":"tool_use","name":"Shell","input":{"command":"git merge foo"}}]}}),
            json!({"type":"turn_ended","status":"error","error":format!("fatal: merge conflict {SECRET}")}),
        ];
        fs::write(
            &p,
            lines
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();

        let ps = parse_session(&p).unwrap();
        assert_eq!(ps.session.harness, "cursor");
        assert_eq!(ps.session.token_coverage.as_deref(), Some("unmetered"));
        assert!(ps.requests.is_empty());
        assert_eq!(ps.tool_calls.len(), 2);
        assert_eq!(ps.tool_calls[1].status, "error");
        assert_eq!(
            ps.tool_calls[1].error_category.as_deref(),
            Some("git_state_or_conflict")
        );
        assert!(ps
            .markers
            .iter()
            .any(|m| m.kind == "task_cmd" && m.value == "start 12-23-sample"));

        let mut store = Store::open_in_memory().unwrap();
        store.replace_session(&ps).unwrap();
        assert_eq!(store.count_containing(SECRET).unwrap(), vec![]);
    }

    #[test]
    fn cursor_agent_json_with_usage_is_metered() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("agent-run.json");
        let doc = json!({
            "timestamp": "2026-12-24T13:00:00.000Z",
            "provider": "openai",
            "model": "gpt-5.2-pro",
            "usage": {
                "inputTokens": 1200,
                "cacheReadTokens": 400,
                "outputTokens": 250,
                "reasoningTokens": 50
            },
            "result": SECRET
        });
        fs::write(&p, doc.to_string()).unwrap();

        let ps = parse_session(&p).unwrap();
        assert_eq!(ps.session.harness, "cursor");
        assert_eq!(ps.session.token_coverage.as_deref(), Some("full"));
        assert_eq!(ps.requests.len(), 1);
        assert_eq!(ps.requests[0].tokens.input, 1200);
        assert_eq!(ps.requests[0].tokens.cache_read, 400);
        assert_eq!(ps.requests[0].tokens.output, 250);
        assert_eq!(ps.requests[0].reasoning, Some(50));

        let mut store = Store::open_in_memory().unwrap();
        store.replace_session(&ps).unwrap();
        assert_eq!(store.count_containing(SECRET).unwrap(), vec![]);
    }
}
