//! Codex local session rollout parser (`~/.codex/sessions/**/*.jsonl`).
//!
//! Privacy (R7): only ids, names, enum values, token counts, char lengths, timestamps, and
//! structural markers are stored. Prompt text, commands, reasoning, and tool outputs are
//! dropped immediately after in-memory marker/friction extraction.

use crate::cc::transcript::ParsedSession;
use crate::cc::{friction, markers};
use crate::model::*;
use crate::util::{char_len, json_chars};
use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(|x| x.as_str()).map(String::from)
}

fn i(v: &Value, k: &str) -> i64 {
    v.get(k).and_then(|x| x.as_i64()).unwrap_or(0)
}

fn i_opt(v: &Value, k: &str) -> Option<i64> {
    v.get(k).and_then(|x| x.as_i64())
}

/// Recursively discover Codex `*.jsonl` rollout files in sorted order.
pub fn discover(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut out = BTreeSet::new();
    fn walk(dir: &Path, out: &mut BTreeSet<PathBuf>) -> Result<()> {
        let mut entries: Vec<PathBuf> = fs::read_dir(dir)
            .with_context(|| format!("read {}", dir.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect();
        entries.sort();
        for p in entries {
            if p.is_dir() {
                walk(&p, out)?;
            } else if p.is_file() && p.extension().and_then(|x| x.to_str()) == Some("jsonl") {
                out.insert(p);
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RawUsage {
    input: i64,
    cached: i64,
    cache_write: i64,
    output: i64,
    reasoning: i64,
}

impl RawUsage {
    fn from_value(u: &Value) -> Option<Self> {
        if !u.is_object() {
            return None;
        }
        // Require at least input_tokens or output_tokens to treat as valid usage.
        if u.get("input_tokens").is_none() && u.get("output_tokens").is_none() {
            return None;
        }
        Some(Self {
            input: i(u, "input_tokens"),
            cached: i(u, "cached_input_tokens"),
            cache_write: i(u, "cache_write_input_tokens"),
            output: i(u, "output_tokens"),
            reasoning: i(u, "reasoning_output_tokens"),
        })
    }

    fn sub(self, prev: Self) -> Self {
        Self {
            input: (self.input - prev.input).max(0),
            cached: (self.cached - prev.cached).max(0),
            cache_write: (self.cache_write - prev.cache_write).max(0),
            output: (self.output - prev.output).max(0),
            reasoning: (self.reasoning - prev.reasoning).max(0),
        }
    }

    /// Codex `input_tokens` includes `cached_input_tokens`, and `output_tokens` includes
    /// `reasoning_output_tokens` (verified 100% `input_tokens + output_tokens == total_tokens`).
    fn to_tokens(self) -> (Tokens, Option<i64>) {
        let uncached = self.input.saturating_sub(self.cached);
        let tokens = Tokens {
            input: uncached,
            cache_read: self.cached,
            cache_write_5m: 0,
            cache_write_1h: 0,
            cache_write_unknown: self.cache_write,
            output: self.output,
        };
        let reasoning = (self.reasoning > 0).then_some(self.reasoning);
        (tokens, reasoning)
    }
}

fn command_to_string(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|x| x.as_str())
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

fn output_to_string(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|x| x.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn push_marker(
    markers: &mut Vec<Marker>,
    session_id: &str,
    seq: i64,
    ts: &Option<String>,
    kind: &str,
    value: String,
    ref_id: Option<String>,
) {
    let sub = markers.iter().rev().take_while(|m| m.seq == seq).count() as i64;
    markers.push(Marker {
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

#[allow(clippy::too_many_arguments)]
fn extract_shell_markers(
    markers_out: &mut Vec<Marker>,
    session_id: &str,
    seq: i64,
    ts: &Option<String>,
    tool_use_id: &str,
    cmd: &str,
    output: &str,
    is_error: bool,
) {
    if let Some(task) = markers::task_of_files(None, Some(cmd)) {
        push_marker(
            markers_out,
            session_id,
            seq,
            ts,
            "task_files",
            task,
            Some(tool_use_id.to_string()),
        );
    }
    for (verb, arg) in markers::task_commands(cmd) {
        push_marker(
            markers_out,
            session_id,
            seq,
            ts,
            "task_cmd",
            format!("{verb} {arg}").trim().to_string(),
            Some(tool_use_id.to_string()),
        );
    }
    for c in markers::ph_commands(cmd) {
        if c.is_land && (is_error || markers::land_refused(output)) {
            continue;
        }
        push_marker(
            markers_out,
            session_id,
            seq,
            ts,
            "task_cmd",
            format!("{} {}", c.verb, c.arg).trim().to_string(),
            Some(tool_use_id.to_string()),
        );
    }
    for step in markers::phase_steps(cmd) {
        push_marker(
            markers_out,
            session_id,
            seq,
            ts,
            "step",
            step,
            Some(tool_use_id.to_string()),
        );
    }
}

/// Parse one Codex rollout `.jsonl` file into a normalized `ParsedSession`.
pub fn parse_session(path: &Path) -> Result<ParsedSession> {
    let f = fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let fallback_sid = path
        .file_stem()
        .and_then(|x| x.to_str())
        .unwrap_or("codex-session")
        .to_string();

    let mut lines_parsed: Vec<(i64, Value)> = Vec::new();
    let mut bad_lines = 0i64;
    let mut session_id: Option<String> = None;
    let mut cli_version: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut provider: Option<String> = None;
    let mut first_ts: Option<String> = None;
    let mut last_ts: Option<String> = None;
    let mut has_token_usage_record = false;
    let mut has_cmd_execution_items = false;

    for (n, raw) in BufReader::new(f).split(b'\n').enumerate() {
        let raw = raw.with_context(|| format!("read {}", path.display()))?;
        let Ok(line) = std::str::from_utf8(&raw) else {
            bad_lines += 1;
            continue;
        };
        if line.trim().is_empty() {
            continue;
        }
        let d: Value = match serde_json::from_str::<Value>(line) {
            Ok(v) if v.is_object() => v,
            _ => {
                bad_lines += 1;
                continue;
            }
        };
        if let Some(ts) = s(&d, "timestamp") {
            if first_ts.as_ref().is_none_or(|f| &ts < f) {
                first_ts = Some(ts.clone());
            }
            if last_ts.as_ref().is_none_or(|l| &ts > l) {
                last_ts = Some(ts);
            }
        }
        let typ = d.get("type").and_then(|x| x.as_str()).unwrap_or("");
        let payload = d.get("payload");
        if typ == "session_meta" {
            if let Some(p) = payload {
                if session_id.is_none() {
                    session_id = s(p, "session_id").or_else(|| s(p, "id"));
                }
                if cli_version.is_none() {
                    cli_version = s(p, "cli_version");
                }
                if cwd.is_none() {
                    cwd = s(p, "cwd");
                }
                if provider.is_none() {
                    provider = s(p, "model_provider");
                }
            }
        } else if typ == "token_usage_record" {
            has_token_usage_record = true;
            if session_id.is_none() {
                session_id = payload.and_then(|p| s(p, "session_id"));
            }
        } else if typ == "event_msg" {
            if let Some(p) = payload {
                if p.get("type").and_then(|x| x.as_str()) == Some("item_completed")
                    && p.get("item")
                        .and_then(|it| it.get("type"))
                        .and_then(|x| x.as_str())
                        == Some("CommandExecution")
                {
                    has_cmd_execution_items = true;
                }
            }
        }
        lines_parsed.push((n as i64, d));
    }

    let sid = session_id.unwrap_or(fallback_sid);
    let provider_name = provider.unwrap_or_else(|| "openai".into());

    let mut requests: Vec<CcRequest> = Vec::new();
    let mut seen_response_ids: BTreeSet<String> = BTreeSet::new();
    let mut tool_calls: Vec<ToolCall> = Vec::new();
    let mut markers_out: Vec<Marker> = Vec::new();
    let mut compaction_events: Vec<CompactionEvent> = Vec::new();
    let mut compactions = 0i64;

    let mut cur_model: Option<String> = None;
    let mut cur_effort: Option<String> = None;
    let mut last_req_key = format!("codex:{sid}:init");
    let mut prev_total_usage: Option<RawUsage> = None;
    let mut missing_usage_turns = 0i64;

    // Fallback tracking for response_item tool calls (non-exec, or exec when CommandExecution absent)
    let mut pending_calls: HashMap<String, (usize, String, i64, Option<String>)> = HashMap::new();

    for (seq, d) in &lines_parsed {
        let seq = *seq;
        let ts = s(d, "timestamp");
        let typ = d.get("type").and_then(|x| x.as_str()).unwrap_or("");
        let payload = d.get("payload");
        let pt = payload
            .and_then(|p| p.get("type"))
            .and_then(|x| x.as_str())
            .unwrap_or("");

        if typ.to_ascii_lowercase().contains("compact")
            || pt.to_ascii_lowercase().contains("compact")
        {
            compactions += 1;
            compaction_events.push(CompactionEvent {
                event_id: format!("codex:{sid}:{seq}"),
                session_id: sid.clone(),
                harness: "codex".into(),
                ts: ts.clone(),
            });
        }

        match typ {
            "session_meta" => {
                if let Some(p) = payload {
                    if let Some(m) = s(p, "model") {
                        cur_model = Some(m);
                    }
                }
            }
            "turn_context" => {
                if let Some(p) = payload {
                    if let Some(m) = s(p, "model") {
                        cur_model = Some(m);
                    }
                    if let Some(e) = s(p, "effort") {
                        cur_effort = Some(e);
                    }
                    if cwd.is_none() {
                        cwd = s(p, "cwd");
                    }
                }
            }
            "token_usage_record" => {
                if let Some(p) = payload {
                    let resp_id = s(p, "response_id");
                    if let Some(rid) = &resp_id {
                        if !seen_response_ids.insert(rid.clone()) {
                            continue;
                        }
                    }
                    let model = s(p, "model").or_else(|| cur_model.clone());
                    let Some(raw) = p.get("usage").and_then(RawUsage::from_value) else {
                        missing_usage_turns += 1;
                        continue;
                    };
                    let (tokens, reasoning) = raw.to_tokens();
                    let key = resp_id
                        .as_deref()
                        .map(|r| format!("codex:{sid}:{r}"))
                        .unwrap_or_else(|| format!("codex:{sid}:tur:{seq}"));
                    last_req_key = key.clone();
                    requests.push(CcRequest {
                        request_key: key,
                        request_id: resp_id,
                        session_id: sid.clone(),
                        agent_id: sid.clone(),
                        seq,
                        ts,
                        model,
                        effort: cur_effort.clone(),
                        tokens,
                        ttl_unknown: raw.cache_write > 0,
                        lines: 1,
                        provider: Some(provider_name.clone()),
                        reasoning,
                        kind: Some("message".into()),
                        source_generation: None,
                    });
                }
            }
            "event_msg" => {
                let Some(p) = payload else { continue };
                match pt {
                    "task_started" => {
                        push_marker(
                            &mut markers_out,
                            &sid,
                            seq,
                            &ts,
                            "turn",
                            "prompt".into(),
                            None,
                        );
                    }
                    "token_count" if !has_token_usage_record => {
                        let Some(info) = p.get("info").filter(|x| x.is_object()) else {
                            continue;
                        };
                        let tot = info.get("total_token_usage").and_then(RawUsage::from_value);
                        let last = info.get("last_token_usage").and_then(RawUsage::from_value);
                        let delta = match (tot, prev_total_usage, last) {
                            (Some(cur), Some(prev), _) if cur == prev => continue,
                            (Some(cur), Some(prev), _) => {
                                prev_total_usage = Some(cur);
                                cur.sub(prev)
                            }
                            (Some(cur), None, Some(l)) => {
                                prev_total_usage = Some(cur);
                                l
                            }
                            (Some(cur), None, None) => {
                                prev_total_usage = Some(cur);
                                cur
                            }
                            (None, _, Some(l)) => l,
                            (None, _, None) => {
                                missing_usage_turns += 1;
                                continue;
                            }
                        };
                        let (tokens, reasoning) = delta.to_tokens();
                        let key = format!("codex:{sid}:tc:{seq}");
                        last_req_key = key.clone();
                        requests.push(CcRequest {
                            request_key: key,
                            request_id: None,
                            session_id: sid.clone(),
                            agent_id: sid.clone(),
                            seq,
                            ts,
                            model: cur_model.clone(),
                            effort: cur_effort.clone(),
                            tokens,
                            ttl_unknown: delta.cache_write > 0,
                            lines: 1,
                            provider: Some(provider_name.clone()),
                            reasoning,
                            kind: Some("message".into()),
                            source_generation: None,
                        });
                    }
                    "item_completed" => {
                        let Some(item) = p.get("item").filter(|x| x.is_object()) else {
                            continue;
                        };
                        let itype = item.get("type").and_then(|x| x.as_str()).unwrap_or("");
                        if itype == "CommandExecution" {
                            let cid = s(item, "id").unwrap_or_else(|| format!("cmd:{seq}"));
                            let tuid = format!("codex:{sid}:{cid}");
                            let cmd = command_to_string(item.get("command"));
                            let output = s(item, "aggregated_output").unwrap_or_default();
                            let exit_code = i_opt(item, "exit_code");
                            let status_s = s(item, "status").unwrap_or_default();
                            let is_err = exit_code.is_some_and(|c| c != 0)
                                || status_s.eq_ignore_ascii_case("failed")
                                || status_s.eq_ignore_ascii_case("error");
                            let err_cat = is_err.then(|| friction::classify(&output, &cmd).into());
                            extract_shell_markers(
                                &mut markers_out,
                                &sid,
                                seq,
                                &ts,
                                &tuid,
                                &cmd,
                                &output,
                                is_err,
                            );
                            tool_calls.push(ToolCall {
                                tool_use_id: tuid,
                                session_id: sid.clone(),
                                agent_id: sid.clone(),
                                request_key: last_req_key.clone(),
                                ts_start: ts.clone(),
                                ts_end: ts,
                                name: "exec".into(),
                                status: if is_err { "error".into() } else { "ok".into() },
                                input_chars: char_len(&cmd),
                                result_chars: Some(char_len(&output)),
                                subagent_type: None,
                                error_category: err_cat,
                            });
                        } else if itype == "UserMessage" {
                            if let Some(txt) = item.get("content").and_then(|c| c.as_str()) {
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
                    _ => {}
                }
            }
            "response_item" => {
                let Some(p) = payload else { continue };
                match pt {
                    "custom_tool_call" | "function_call" => {
                        let name = s(p, "name").unwrap_or_else(|| pt.to_string());
                        let is_exec = matches!(name.as_str(), "exec" | "shell" | "local_shell");
                        if is_exec && has_cmd_execution_items {
                            continue;
                        }
                        let call_id = s(p, "call_id")
                            .or_else(|| s(p, "id"))
                            .unwrap_or_else(|| format!("call:{seq}"));
                        let tuid = format!("codex:{sid}:{call_id}");
                        let input_val = p
                            .get("input")
                            .or_else(|| p.get("arguments"))
                            .unwrap_or(&Value::Null);
                        let cmd = if is_exec {
                            match input_val {
                                Value::String(st) => {
                                    // Could be raw shell command or JSON {"command": ...}
                                    serde_json::from_str::<Value>(st)
                                        .ok()
                                        .and_then(|v| {
                                            v.get("command").map(|c| command_to_string(Some(c)))
                                        })
                                        .unwrap_or_else(|| st.clone())
                                }
                                Value::Object(map) => command_to_string(map.get("command")),
                                _ => String::new(),
                            }
                        } else {
                            String::new()
                        };
                        let idx = tool_calls.len();
                        tool_calls.push(ToolCall {
                            tool_use_id: tuid,
                            session_id: sid.clone(),
                            agent_id: sid.clone(),
                            request_key: last_req_key.clone(),
                            ts_start: ts.clone(),
                            ts_end: None,
                            name,
                            status: "pending".into(),
                            input_chars: json_chars(input_val),
                            result_chars: None,
                            subagent_type: None,
                            error_category: None,
                        });
                        pending_calls.insert(call_id, (idx, cmd, seq, ts));
                    }
                    "custom_tool_call_output" | "function_call_output" => {
                        let Some(call_id) = s(p, "call_id").or_else(|| s(p, "id")) else {
                            continue;
                        };
                        let Some((idx, cmd, cseq, cts)) = pending_calls.remove(&call_id) else {
                            continue;
                        };
                        let out_text = output_to_string(p.get("output"));
                        let out_low = out_text.to_ascii_lowercase();
                        let is_err = out_low.contains("exit code:")
                            && !out_low.contains("exit code: 0")
                            || out_low.contains("process exited with code ")
                                && !out_low.contains("process exited with code 0")
                            || out_low.starts_with("error:");
                        let tc = &mut tool_calls[idx];
                        tc.ts_end = ts.clone();
                        tc.status = if is_err { "error".into() } else { "ok".into() };
                        tc.result_chars = Some(char_len(&out_text));
                        tc.error_category =
                            is_err.then(|| friction::classify(&out_text, &cmd).into());
                        if !cmd.is_empty() {
                            extract_shell_markers(
                                &mut markers_out,
                                &sid,
                                cseq,
                                &cts,
                                &tc.tool_use_id,
                                &cmd,
                                &out_text,
                                is_err,
                            );
                        }
                    }
                    "message" => {
                        if let Some(arr) = p.get("content").and_then(|c| c.as_array()) {
                            for block in arr {
                                if let Some(txt) = block.get("text").and_then(|t| t.as_str()) {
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
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    let token_coverage = if requests.is_empty() {
        "unmetered"
    } else if missing_usage_turns > 0 {
        "partial"
    } else {
        "full"
    };

    Ok(ParsedSession {
        session: Session {
            session_id: sid.clone(),
            harness: "codex".into(),
            cli_version,
            cwd,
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
    use crate::price::Prices;
    use crate::store::Store;
    use serde_json::json;

    const SECRET: &str = "CODEX_R7_SENTINEL_9911";

    fn write_jsonl(path: &Path, lines: &[Value]) {
        let body: Vec<String> = lines.iter().map(Value::to_string).collect();
        fs::write(path, body.join("\n") + "\n").unwrap();
    }

    #[test]
    fn token_usage_record_dedup_and_inclusive_math() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("rollout-1.jsonl");
        write_jsonl(
            &p,
            &[
                json!({"timestamp":"2026-12-24T10:00:00.000Z","type":"session_meta","payload":{"session_id":"codex-s1","cli_version":"0.45.0","cwd":"/tmp/r","model_provider":"openai"}}),
                json!({"timestamp":"2026-12-24T10:00:01.000Z","type":"turn_context","payload":{"model":"gpt-5.2-pro","effort":"high"}}),
                // First billed call: input=1000 (cached=800 -> uncached=200), output=300 (reasoning=120, subset of output)
                json!({"timestamp":"2026-12-24T10:00:02.000Z","type":"token_usage_record","payload":{"response_id":"resp_1","model":"gpt-5.2-pro","usage":{"input_tokens":1000,"cached_input_tokens":800,"cache_write_input_tokens":0,"output_tokens":300,"reasoning_output_tokens":120,"total_tokens":1300}}}),
                // Duplicate response_id must be ignored
                json!({"timestamp":"2026-12-24T10:00:03.000Z","type":"token_usage_record","payload":{"response_id":"resp_1","model":"gpt-5.2-pro","usage":{"input_tokens":1000,"cached_input_tokens":800,"cache_write_input_tokens":0,"output_tokens":300,"reasoning_output_tokens":120,"total_tokens":1300}}}),
                // Accompanying event_msg:token_count must NOT double-count when token_usage_record is present
                json!({"timestamp":"2026-12-24T10:00:03.500Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":800,"output_tokens":300,"reasoning_output_tokens":120,"total_tokens":1300},"last_token_usage":{"input_tokens":1000,"cached_input_tokens":800,"output_tokens":300,"reasoning_output_tokens":120,"total_tokens":1300}}}}),
                // Second billed call
                json!({"timestamp":"2026-12-24T10:00:05.000Z","type":"token_usage_record","payload":{"response_id":"resp_2","model":"gpt-5.1-codex","usage":{"input_tokens":500,"cached_input_tokens":100,"cache_write_input_tokens":0,"output_tokens":50,"reasoning_output_tokens":0,"total_tokens":550}}}),
                // Compaction + CommandExecution with ph marker & failure
                json!({"timestamp":"2026-12-24T10:00:06.000Z","type":"event_msg","payload":{"type":"context_compacted"}}),
                json!({"timestamp":"2026-12-24T10:00:07.000Z","type":"event_msg","payload":{"type":"item_completed","item":{"type":"CommandExecution","id":"c1","command":format!("ph task start 12-23-sample # {SECRET}"),"aggregated_output":format!("ok {SECRET}"),"exit_code":0,"status":"completed"}}}),
                json!({"timestamp":"2026-12-24T10:00:08.000Z","type":"event_msg","payload":{"type":"item_completed","item":{"type":"CommandExecution","id":"c2","command":"ls *.zz","aggregated_output":format!("zsh: no matches found: {SECRET}"),"exit_code":1,"status":"failed"}}}),
            ],
        );
        let ps = parse_session(&p).unwrap();
        assert_eq!(ps.session.harness, "codex");
        assert_eq!(ps.session.token_coverage.as_deref(), Some("full"));
        assert_eq!(ps.session.compactions, 1);
        assert_eq!(ps.requests.len(), 2);
        assert_eq!(ps.requests[0].tokens.input, 200);
        assert_eq!(ps.requests[0].tokens.cache_read, 800);
        assert_eq!(ps.requests[0].tokens.output, 300);
        assert_eq!(ps.requests[0].reasoning, Some(120));
        assert_eq!(ps.requests[1].tokens.input, 400);
        assert_eq!(ps.requests[1].tokens.cache_read, 100);
        assert_eq!(ps.requests[1].tokens.output, 50);
        assert_eq!(ps.requests[1].reasoning, None);
        assert_eq!(ps.tool_calls.len(), 2);
        assert_eq!(
            ps.tool_calls[1].error_category.as_deref(),
            Some("zsh_glob_no_matches")
        );
        // Pricing check against prices.toml
        let prices = Prices::load(None).unwrap();
        let c0 = prices
            .request_cost(Some("openai"), "gpt-5.2-pro", &ps.requests[0].tokens)
            .unwrap();
        let want0 = (200.0 * 8.0 + 800.0 * 0.4 + 300.0 * 40.0) / 1e6;
        assert!((c0 - want0).abs() < 1e-12);
        let c1 = prices
            .request_cost(Some("openai"), "gpt-5.1-codex", &ps.requests[1].tokens)
            .unwrap();
        let want1 = (400.0 * 2.0 + 100.0 * 0.1 + 50.0 * 10.0) / 1e6;
        assert!((c1 - want1).abs() < 1e-12);
        // codex-auto-review stays explicitly unpriced
        assert!(prices
            .request_cost(Some("openai"), "codex-auto-review", &ps.requests[0].tokens)
            .is_none());

        // R7 sentinel test in DuckDB
        let mut store = Store::open_in_memory().unwrap();
        store.replace_session(&ps).unwrap();
        assert_eq!(store.count_containing(SECRET).unwrap(), vec![]);
    }

    #[test]
    fn fallback_token_count_cumulative_delta_and_dup_skip() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("rollout-fallback.jsonl");
        write_jsonl(
            &p,
            &[
                json!({"timestamp":"2026-12-24T11:00:00.000Z","type":"session_meta","payload":{"session_id":"codex-fb","model_provider":"openai"}}),
                json!({"timestamp":"2026-12-24T11:00:01.000Z","type":"turn_context","payload":{"model":"gpt-5.2-pro"}}),
                json!({"timestamp":"2026-12-24T11:00:02.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":600,"output_tokens":100,"reasoning_output_tokens":40,"total_tokens":1100},"last_token_usage":{"input_tokens":1000,"cached_input_tokens":600,"output_tokens":100,"reasoning_output_tokens":40,"total_tokens":1100}}}}),
                // Exact duplicate cumulative snapshot -> must be skipped
                json!({"timestamp":"2026-12-24T11:00:03.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":600,"output_tokens":100,"reasoning_output_tokens":40,"total_tokens":1100},"last_token_usage":{"input_tokens":1000,"cached_input_tokens":600,"output_tokens":100,"reasoning_output_tokens":40,"total_tokens":1100}}}}),
                // Second turn cumulative total -> delta is input=500 (cached=400 -> uncached=100), output=80 (reas=20)
                json!({"timestamp":"2026-12-24T11:00:04.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1500,"cached_input_tokens":1000,"output_tokens":180,"reasoning_output_tokens":60,"total_tokens":1680},"last_token_usage":{"input_tokens":500,"cached_input_tokens":400,"output_tokens":80,"reasoning_output_tokens":20,"total_tokens":580}}}}),
            ],
        );
        let ps = parse_session(&p).unwrap();
        assert_eq!(ps.requests.len(), 2);
        assert_eq!(ps.requests[0].tokens.input, 400);
        assert_eq!(ps.requests[0].tokens.cache_read, 600);
        assert_eq!(ps.requests[0].tokens.output, 100);
        assert_eq!(ps.requests[0].reasoning, Some(40));
        assert_eq!(ps.requests[1].tokens.input, 100);
        assert_eq!(ps.requests[1].tokens.cache_read, 400);
        assert_eq!(ps.requests[1].tokens.output, 80);
        assert_eq!(ps.requests[1].reasoning, Some(20));
    }
}
