//! Antigravity (`agy`) local transcript parser
//! (`~/.gemini/antigravity/brain/<id>/.system_generated/logs/transcript.jsonl`).
//!
//! Strictly `token_coverage = "unmetered"`: zero `llm_requests` rows are inserted (never
//! fabricating `0` tokens or `$0.00` cost, and never raising false unpriced-model alerts on
//! internal unbillable models). Extracts turns, tool calls, `run_command` `ph` / `task.py`
//! markers, 17-category failure friction, and checkpoints/compactions.
//!
//! Privacy (R7): zero prompt, thinking, command, or output text is ever stored.

use crate::cc::transcript::ParsedSession;
use crate::cc::{friction, markers};
use crate::model::*;
use crate::util::{char_len, json_chars};
use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(|x| x.as_str()).map(String::from)
}

const AGY_SANDBOX_BANNER_MARKER: &str =
    "there were sandbox errors that may or may not be related to the failure";

/// Strip Antigravity's sandbox-hint wrapper paragraph from command error output while keeping
/// `"Command exited with code N."` and everything under `"Command output:"`.
/// Returns `(cleaned_text, had_banner)`.
pub(crate) fn strip_agy_sandbox_banner(text: &str) -> (String, bool) {
    if !text
        .to_ascii_lowercase()
        .contains(AGY_SANDBOX_BANNER_MARKER)
    {
        return (text.to_string(), false);
    }
    let normalized = text.replace("\r\n", "\n");
    let kept_paras: Vec<String> = normalized
        .split("\n\n")
        .filter_map(|para| {
            let low = para.to_ascii_lowercase();
            if !low.contains(AGY_SANDBOX_BANNER_MARKER) {
                return Some(para.to_string());
            }
            let kept_lines: Vec<&str> = para
                .lines()
                .filter(|line| {
                    let ll = line.to_ascii_lowercase();
                    !ll.contains(AGY_SANDBOX_BANNER_MARKER) && !ll.contains("bypasssandbox")
                })
                .collect();
            if kept_lines.is_empty() {
                None
            } else {
                Some(kept_lines.join("\n"))
            }
        })
        .collect();
    (kept_paras.join("\n\n"), true)
}

/// Classify an Antigravity tool error after stripping any sandbox-hint banner.
/// Genuine inner errors take precedence; if the remaining output classifies as
/// `"nonzero_empty_or_other"` and a sandbox banner was present, fall back to
/// `"permission_or_sandbox_error"`.
pub(crate) fn classify_agy_error(err_txt: &str, cmd: &str) -> &'static str {
    let (cleaned, had_banner) = strip_agy_sandbox_banner(err_txt);
    let cat = friction::classify(&cleaned, cmd);
    if cat == "nonzero_empty_or_other" && had_banner {
        "permission_or_sandbox_error"
    } else {
        cat
    }
}

fn is_excluded_workspace_path(p: &str) -> bool {
    p.contains("/.gemini/")
        || p.contains("/.agents/")
        || p.contains("/.claude/")
        || p.starts_with("/tmp/")
        || p.starts_with("/var/")
        || p.starts_with("/private/tmp/")
        || p.starts_with("/private/var/")
}

fn extract_cwd_from_system_message(txt: &str) -> Option<String> {
    for line in txt.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Command Working Directory:") {
            let p = rest.trim();
            if p.starts_with('/') && !p.is_empty() {
                return Some(p.to_string());
            }
        }
    }
    None
}

fn infer_workspace_root(paths: &[String]) -> Option<String> {
    let filtered: Vec<&str> = paths
        .iter()
        .map(String::as_str)
        .filter(|p| p.starts_with('/') && !is_excluded_workspace_path(p))
        .collect();
    if filtered.is_empty() {
        return None;
    }

    let mut repo_counts: BTreeMap<String, usize> = BTreeMap::new();
    for p in &filtered {
        if let Some((prefix, _)) = p.split_once("/.trellis/") {
            if prefix.starts_with('/') && !prefix.is_empty() {
                *repo_counts.entry(prefix.to_string()).or_default() += 1;
                continue;
            }
        }
        if let Some((prefix, rest)) = p.split_once("/repos/") {
            if let Some(repo_name) = rest.split('/').next().filter(|s| !s.is_empty()) {
                let candidate = format!("{prefix}/repos/{repo_name}");
                if candidate.starts_with('/') {
                    *repo_counts.entry(candidate).or_default() += 1;
                }
            }
        }
    }
    if !repo_counts.is_empty() {
        return repo_counts
            .into_iter()
            .fold(None::<(String, usize)>, |best, (root, count)| match best {
                None => Some((root, count)),
                Some((br, bc)) => {
                    if count > bc {
                        Some((root, count))
                    } else {
                        Some((br, bc))
                    }
                }
            })
            .map(|(r, _)| r);
    }

    // Fallback: longest common parent directory of depth >= 3 (no filesystem I/O).
    let mut common: Option<Vec<String>> = None;
    for p in &filtered {
        let Some(parent) = Path::new(p).parent() else {
            continue;
        };
        let comps: Vec<String> = parent
            .components()
            .filter_map(|c| match c {
                std::path::Component::Normal(os) => Some(os.to_string_lossy().to_string()),
                _ => None,
            })
            .collect();
        match &mut common {
            None => common = Some(comps),
            Some(cur) => {
                let shared = cur
                    .iter()
                    .zip(comps.iter())
                    .take_while(|(a, b)| a == b)
                    .count();
                cur.truncate(shared);
            }
        }
    }
    let comps = common?;
    if comps.len() >= 3 {
        Some(format!("/{}", comps.join("/")))
    } else {
        None
    }
}

/// Stream sibling `transcript_full.jsonl` (if `path` is `transcript.jsonl`) to collect untruncated
/// per-step lengths `(tool_call_arg_chars, content_char_len)`. Drops all text immediately (R7 safe).
fn load_full_lengths(path: &Path) -> HashMap<i64, (Vec<i64>, Option<i64>)> {
    if path.file_name().and_then(|x| x.to_str()) != Some("transcript.jsonl") {
        return HashMap::new();
    }
    let full = path.with_file_name("transcript_full.jsonl");
    let Ok(f) = fs::File::open(&full) else {
        return HashMap::new();
    };
    let mut map = HashMap::new();
    for (n, raw) in BufReader::new(f).split(b'\n').enumerate() {
        let Ok(raw) = raw else {
            break;
        };
        let Ok(line) = std::str::from_utf8(&raw) else {
            continue;
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(d) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if !d.is_object() {
            continue;
        }
        let step = d
            .get("step_index")
            .and_then(|x| x.as_i64())
            .unwrap_or(n as i64);
        let arg_lens: Vec<i64> = d
            .get("tool_calls")
            .and_then(|x| x.as_array())
            .map(|calls| {
                calls
                    .iter()
                    .map(|tc| json_chars(tc.get("args").unwrap_or(&Value::Null)))
                    .collect()
            })
            .unwrap_or_default();
        let content_len = d
            .get("content")
            .filter(|c| !c.is_null())
            .map(|c| char_len(&content_to_string(Some(c))));
        map.insert(step, (arg_lens, content_len));
    }
    map
}

struct PendingTool {
    idx: usize,
    call_id: Option<String>,
    name: String,
    cmd: String,
    is_land: bool,
    tuid: String,
}

/// Discover Antigravity `transcript.jsonl` files from:
/// - direct `.jsonl` files,
/// - a conversation dir (`<id>/.system_generated/logs/transcript.jsonl`),
/// - a brain root (`<brain>/<id>/.system_generated/logs/transcript.jsonl`),
/// - or a fixture directory containing `*.jsonl`.
pub fn discover(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut out = BTreeSet::new();
    for p in paths {
        if p.is_file() {
            out.insert(p.clone());
            continue;
        }
        if !p.is_dir() {
            anyhow::bail!("no such file or directory: {}", p.display());
        }
        let direct = p.join(".system_generated/logs/transcript.jsonl");
        if direct.is_file() {
            out.insert(direct);
            continue;
        }
        let mut found_brain = false;
        let mut entries: Vec<PathBuf> = fs::read_dir(p)
            .with_context(|| format!("read {}", p.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect();
        entries.sort();
        for e in &entries {
            if e.is_dir() {
                let candidate = e.join(".system_generated/logs/transcript.jsonl");
                if candidate.is_file() {
                    out.insert(candidate);
                    found_brain = true;
                }
            }
        }
        if !found_brain {
            for e in entries {
                if e.is_file() && e.extension().and_then(|x| x.to_str()) == Some("jsonl") {
                    if e.file_name().and_then(|x| x.to_str()) == Some("transcript_full.jsonl")
                        && e.with_file_name("transcript.jsonl").is_file()
                    {
                        continue;
                    }
                    out.insert(e);
                }
            }
        }
    }
    Ok(out.into_iter().collect())
}

/// Derive a stable session id from `.../<conv-id>/.system_generated/logs/transcript.jsonl`
/// or fall back to the file stem.
fn session_id_from_path(path: &Path) -> String {
    let comps: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_string())
        .collect();
    if comps.len() >= 4
        && comps[comps.len() - 1] == "transcript.jsonl"
        && comps[comps.len() - 2] == "logs"
        && comps[comps.len() - 3] == ".system_generated"
    {
        return comps[comps.len() - 4].clone();
    }
    path.file_stem()
        .and_then(|x| x.to_str())
        .unwrap_or("agy-session")
        .to_string()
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

fn content_to_string(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(st)) => st.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|x| {
                x.as_str()
                    .or_else(|| x.get("text").and_then(|t| t.as_str()))
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Parse one Antigravity `transcript.jsonl` into a strictly `unmetered` `ParsedSession`.
pub fn parse_session(path: &Path) -> Result<ParsedSession> {
    let f = fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let sid = session_id_from_path(path);
    let full_lengths = load_full_lengths(path);

    let mut tool_calls: Vec<ToolCall> = Vec::new();
    let mut markers_out: Vec<Marker> = Vec::new();
    let mut compaction_events: Vec<CompactionEvent> = Vec::new();
    let mut model_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut explicit_cwd: Option<String> = None;
    let mut seen_file_paths: Vec<String> = Vec::new();
    let mut first_ts: Option<String> = None;
    let mut last_ts: Option<String> = None;
    let mut compactions = 0i64;
    let mut bad_lines = 0i64;

    // Turn-local pending tool calls awaiting their `GENERIC` result rows.
    // Cleared at the start of every `PLANNER_RESPONSE` so backgrounded/skipped commands
    // never shift subsequent turns.
    let mut pending_batch: VecDeque<PendingTool> = VecDeque::new();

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
        let step_seq = d
            .get("step_index")
            .and_then(|x| x.as_i64())
            .unwrap_or(n as i64);
        // Line index is strictly unique per file, preventing PK collisions when a
        // transcript re-emits the same `step_index` (e.g. retried or rewritten steps).
        let seq = n as i64;
        let ts = s(&d, "created_at").or_else(|| s(&d, "timestamp"));
        if let Some(t) = &ts {
            if first_ts.as_ref().is_none_or(|f| t < f) {
                first_ts = Some(t.clone());
            }
            if last_ts.as_ref().is_none_or(|l| t > l) {
                last_ts = Some(t.clone());
            }
        }
        if explicit_cwd.is_none() {
            explicit_cwd = s(&d, "cwd")
                .or_else(|| s(&d, "workspace_root"))
                .filter(|c| !c.trim().is_empty());
        }
        let typ = d.get("type").and_then(|x| x.as_str()).unwrap_or("");
        match typ {
            "USER_INPUT" => {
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
            "SYSTEM_MESSAGE" => {
                let txt = content_to_string(d.get("content"));
                if explicit_cwd.is_none() {
                    explicit_cwd = extract_cwd_from_system_message(&txt);
                }
                for st in markers::states(&txt) {
                    push_marker(&mut markers_out, &sid, seq, &ts, "state", st.encode(), None);
                }
            }
            "CHECKPOINT" => {
                compactions += 1;
                compaction_events.push(CompactionEvent {
                    event_id: format!("antigravity:{sid}:{seq}"),
                    session_id: sid.clone(),
                    harness: "antigravity".into(),
                    ts: ts.clone(),
                });
            }
            "PLANNER_RESPONSE" => {
                pending_batch.clear();
                if let Some(m) = s(&d, "model") {
                    let trimmed = m.trim();
                    if !trimmed.is_empty() {
                        *model_counts.entry(trimmed.to_string()).or_default() += 1;
                    }
                }
                let req_key = format!("agy:{sid}:step:{seq}");
                if let Some(calls) = d.get("tool_calls").and_then(|x| x.as_array()) {
                    for (ci, tc) in calls.iter().enumerate() {
                        let name = s(tc, "name").unwrap_or_else(|| "unknown".into());
                        let args = tc.get("args").unwrap_or(&Value::Null);
                        let call_id = s(tc, "id")
                            .or_else(|| s(tc, "call_id"))
                            .or_else(|| s(tc, "tool_call_id"));
                        let tuid = format!("agy:{sid}:{seq}:{ci}");
                        let subagent_type = if name == "invoke_subagent" {
                            ["TypeName", "agent_type", "subagent_type", "Role", "role"]
                                .iter()
                                .find_map(|k| s(args, k).filter(|v| !v.is_empty()))
                        } else if name == "swarm" && s(args, "action").as_deref() == Some("add") {
                            Some("swarm-worker".into())
                        } else {
                            None
                        };
                        let input_chars = full_lengths
                            .get(&step_seq)
                            .and_then(|(arg_lens, _)| arg_lens.get(ci).copied())
                            .unwrap_or_else(|| json_chars(args));
                        let idx = tool_calls.len();
                        tool_calls.push(ToolCall {
                            tool_use_id: tuid.clone(),
                            session_id: sid.clone(),
                            agent_id: sid.clone(),
                            request_key: req_key.clone(),
                            ts_start: ts.clone(),
                            ts_end: None,
                            name: name.clone(),
                            status: "ok".into(),
                            input_chars,
                            result_chars: None,
                            subagent_type,
                            error_category: None,
                        });
                        let mut cmd = String::new();
                        let mut is_land = false;
                        match name.as_str() {
                            "run_command" => {
                                cmd = s(args, "CommandLine").unwrap_or_default();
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
                                    if c.is_land {
                                        is_land = true;
                                    }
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
                            }
                            "read_file" | "write_file" | "edit_file" => {
                                let fp = s(args, "Path").or_else(|| s(args, "file_path"));
                                if let Some(p) = &fp {
                                    if p.starts_with('/') {
                                        seen_file_paths.push(p.clone());
                                    }
                                }
                                if let Some(task) = markers::task_of_files(fp.as_deref(), None) {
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
                            }
                            _ => {}
                        }
                        pending_batch.push_back(PendingTool {
                            idx,
                            call_id,
                            name,
                            cmd,
                            is_land,
                            tuid,
                        });
                    }
                }
            }
            "GENERIC" => {
                let status_s = s(&d, "status").unwrap_or_default();
                let err_val = d.get("error").filter(|e| !e.is_null());
                let content_txt = content_to_string(d.get("content"));
                let err_txt = err_val
                    .and_then(|e| e.as_str().map(String::from))
                    .unwrap_or_else(|| content_txt.clone());
                let exit_code = d.get("exit_code").and_then(|x| x.as_i64());
                let res_call_id = s(&d, "tool_call_id")
                    .or_else(|| s(&d, "call_id"))
                    .or_else(|| s(&d, "id"));

                let matched = res_call_id
                    .as_deref()
                    .and_then(|cid| {
                        pending_batch
                            .iter()
                            .position(|pt| pt.call_id.as_deref() == Some(cid))
                            .and_then(|pos| pending_batch.remove(pos))
                    })
                    .or_else(|| {
                        if exit_code.is_some() {
                            pending_batch
                                .iter()
                                .position(|pt| pt.name == "run_command")
                                .and_then(|pos| pending_batch.remove(pos))
                        } else {
                            pending_batch.pop_front()
                        }
                    });

                if let Some(pt) = matched {
                    let is_err = exit_code.is_some_and(|ec| ec != 0)
                        || status_s.eq_ignore_ascii_case("ERROR")
                        || err_val.is_some();
                    let result_len = full_lengths
                        .get(&step_seq)
                        .and_then(|(_, cl)| *cl)
                        .unwrap_or_else(|| char_len(&content_txt));
                    let tc = &mut tool_calls[pt.idx];
                    tc.ts_end = ts.clone();
                    tc.status = if is_err { "error".into() } else { "ok".into() };
                    tc.result_chars = Some(result_len);
                    tc.error_category =
                        is_err.then(|| classify_agy_error(&err_txt, &pt.cmd).into());
                    if pt.is_land && (is_err || markers::land_refused(&content_txt)) {
                        markers_out.retain(|m| {
                            m.kind != "task_cmd"
                                || m.ref_id.as_deref() != Some(&pt.tuid)
                                || !m.value.starts_with("archive ")
                        });
                    }
                }
            }
            _ => {}
        }
    }

    let resolved_model = model_counts
        .into_iter()
        .fold(None::<(String, usize)>, |best, (m, c)| match best {
            None => Some((m, c)),
            Some((bm, bc)) => {
                if c > bc {
                    Some((m, c))
                } else {
                    Some((bm, bc))
                }
            }
        })
        .map(|(m, _)| m);
    let cwd = explicit_cwd.or_else(|| infer_workspace_root(&seen_file_paths));

    Ok(ParsedSession {
        session: Session {
            session_id: sid.clone(),
            harness: "antigravity".into(),
            cli_version: None,
            cwd,
            started_at: first_ts,
            ended_at: last_ts,
            source_path: path.display().to_string(),
            compactions,
            token_coverage: Some("unmetered".into()),
        },
        agents: vec![Agent {
            agent_id: sid.clone(),
            session_id: sid,
            role: "orchestrator".into(),
            resolved_model,
            spawn_depth: 0,
            ..Default::default()
        }],
        requests: Vec::new(), // strictly unmetered: never fabricate 0-token or unpriced rows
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

    const SECRET: &str = "AGY_R7_SENTINEL_4422";

    #[test]
    fn parses_unmetered_session_markers_friction_and_r7_sentinel() {
        let dir = tempfile::tempdir().unwrap();
        let conv = dir.path().join("conv-abc/.system_generated/logs");
        fs::create_dir_all(&conv).unwrap();
        let p = conv.join("transcript.jsonl");
        let lines = [
            json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-24T12:00:00.000Z","content":SECRET}),
            json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-24T12:00:01.000Z","model":"gemini-2.5-pro-high","input_tokens":500,"cache_read_tokens":2000,"output_tokens":100,"thinking":SECRET,"content":SECRET,"tool_calls":[{"name":"run_command","args":{"CommandLine":format!("ph task start 12-23-sample # {SECRET}")}}]}),
            json!({"step_index":2,"source":"SYSTEM","type":"GENERIC","status":"DONE","created_at":"2026-12-24T12:00:02.000Z","exit_code":0,"content":format!("started {SECRET}")}),
            json!({"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-24T12:00:03.000Z","tool_calls":[{"name":"run_command","args":{"CommandLine":"python3 -m unittest"}}]}),
            json!({"step_index":4,"source":"SYSTEM","type":"GENERIC","status":"DONE","created_at":"2026-12-24T12:00:04.000Z","exit_code":1,"content":format!("AssertionError: {SECRET}")}),
            json!({"step_index":5,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","created_at":"2026-12-24T12:00:05.000Z","content":SECRET}),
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

        let found = discover(&[dir.path().to_path_buf()]).unwrap();
        assert_eq!(found, vec![p.clone()]);
        let ps = parse_session(&p).unwrap();
        assert_eq!(ps.session.session_id, "conv-abc");
        assert_eq!(ps.session.harness, "antigravity");
        assert_eq!(ps.session.token_coverage.as_deref(), Some("unmetered"));
        assert_eq!(ps.session.compactions, 1);
        assert!(ps.requests.is_empty());
        assert_eq!(ps.tool_calls.len(), 2);
        assert_eq!(ps.tool_calls[0].status, "ok");
        assert_eq!(ps.tool_calls[1].status, "error");
        assert_eq!(
            ps.tool_calls[1].error_category.as_deref(),
            Some("test_lint_or_typecheck_failure")
        );
        assert!(ps
            .markers
            .iter()
            .any(|m| m.kind == "task_cmd" && m.value == "start 12-23-sample"));

        let mut store = Store::open_in_memory().unwrap();
        store.replace_session(&ps).unwrap();
        assert_eq!(store.count_containing(SECRET).unwrap(), vec![]);
        assert_eq!(
            ps.agents[0].resolved_model.as_deref(),
            Some("gemini-2.5-pro-high")
        );
        assert_eq!(ps.compaction_events.len(), 1);
        assert_eq!(ps.compaction_events[0].event_id, "antigravity:conv-abc:5");
        assert_eq!(
            ps.compaction_events[0].ts.as_deref(),
            Some("2026-12-24T12:00:05.000Z")
        );
    }

    #[test]
    fn sandbox_banner_stripping_and_classification() {
        let banner = "There were sandbox errors that may or may not be related to the failure. If you think the failure is because of running in the sandbox, you can run the command again with `BypassSandbox` set to true to request explicit user permission.";

        let inner_not_found = format!(
            "Command exited with code 2.\n\n{banner}\n\nCommand output:\nrg: src/: No such file or directory (os error 2)"
        );
        let (cleaned, had_banner) = strip_agy_sandbox_banner(&inner_not_found);
        assert!(had_banner);
        assert!(cleaned.contains("Command exited with code 2."));
        assert!(cleaned.contains("No such file or directory"));
        assert!(!cleaned.to_ascii_lowercase().contains("sandbox"));
        assert_eq!(
            classify_agy_error(&inner_not_found, "rg foo src/"),
            "command_or_path_not_found"
        );

        let genuine_perm = format!(
            "Command exited with code 1.\n\n{banner}\n\nCommand output:\nOperation not permitted"
        );
        assert_eq!(
            classify_agy_error(&genuine_perm, "cat /etc/secret"),
            "permission_or_sandbox_error"
        );

        let empty_with_banner =
            format!("Command exited with code 9.\n\n{banner}\n\nCommand output:");
        assert_eq!(
            classify_agy_error(&empty_with_banner, "mystery_bin"),
            "permission_or_sandbox_error"
        );
    }

    #[test]
    fn turn_local_alignment_subagents_model_tiebreak_full_lengths_and_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let conv = dir.path().join("conv-r2/.system_generated/logs");
        fs::create_dir_all(&conv).unwrap();
        let p = conv.join("transcript.jsonl");
        let full = conv.join("transcript_full.jsonl");
        let full_secret = "AGY_FULL_ONLY_SECRET_9900";

        let lines = [
            // Turn 0: SYSTEM_MESSAGE without cwd, plus two PLANNER_RESPONSEs with tied models
            json!({"step_index":0,"type":"PLANNER_RESPONSE","created_at":"2026-12-25T01:00:00.000Z","model":"model-z","tool_calls":[
                {"name":"run_command","args":{"CommandLine":"sleep 60"}}, // backgrounded: no GENERIC result
                {"name":"invoke_subagent","args":{"TypeName":"ph-check","Prompt":SECRET}},
                {"name":"swarm","args":{"action":"add","name":"worker-1","brief":SECRET}}
            ]}),
            // Turn 1: new PLANNER_RESPONSE clears prior pending_batch; explicit call_ids out of order
            json!({"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-12-25T01:00:05.000Z","model":"model-a","tool_calls":[
                {"id":"c-read","name":"read_file","args":{"Path":"/Users/dev/repos/demo-app/src/lib.rs"}},
                {"id":"c-cmd","name":"run_command","args":{"CommandLine":"rg foo src/"}}
            ]}),
            // Out-of-order GENERIC: cmd arrives first by explicit call_id, then read_file
            json!({"step_index":2,"type":"GENERIC","tool_call_id":"c-cmd","created_at":"2026-12-25T01:00:06.000Z","exit_code":2,"content":"Command exited with code 2.\n\nThere were sandbox errors that may or may not be related to the failure.\n\nCommand output:\nNo such file or directory"}),
            json!({"step_index":3,"type":"GENERIC","tool_call_id":"c-read","created_at":"2026-12-25T01:00:07.000Z","status":"DONE","content":"truncated"}),
            // Ignored path under /.gemini/ must not pollute cwd inference
            json!({"step_index":4,"type":"PLANNER_RESPONSE","created_at":"2026-12-25T01:00:08.000Z","tool_calls":[
                {"name":"read_file","args":{"Path":"/Users/dev/.gemini/antigravity/brain/x/notes.md"}}
            ]}),
            json!({"step_index":5,"type":"GENERIC","created_at":"2026-12-25T01:00:09.000Z","status":"DONE","content":"ok"}),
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

        // Sibling transcript_full.jsonl has longer untruncated content & args
        let full_lines = [
            json!({"step_index":1,"type":"PLANNER_RESPONSE","tool_calls":[
                {"id":"c-read","name":"read_file","args":{"Path":"/Users/dev/repos/demo-app/src/lib.rs","Extra":full_secret}},
                {"id":"c-cmd","name":"run_command","args":{"CommandLine":"rg foo src/"}}
            ]}),
            json!({"step_index":3,"type":"GENERIC","content":format!("full content with {full_secret} and padding 0123456789")}),
        ];
        fs::write(
            &full,
            full_lines
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();

        // Fixture-dir discover skips transcript_full.jsonl when transcript.jsonl exists
        let fixture_found = discover(std::slice::from_ref(&conv)).unwrap();
        assert_eq!(fixture_found, vec![p.clone()]);

        let ps = parse_session(&p).unwrap();
        // Tied model-z (1) vs model-a (1) -> lexicographic tie-break picks model-a
        assert_eq!(ps.agents[0].resolved_model.as_deref(), Some("model-a"));
        assert_eq!(ps.session.cwd.as_deref(), Some("/Users/dev/repos/demo-app"));

        // Subagent types
        assert_eq!(ps.tool_calls[1].subagent_type.as_deref(), Some("ph-check"));
        assert_eq!(
            ps.tool_calls[2].subagent_type.as_deref(),
            Some("swarm-worker")
        );

        // Turn 0's backgrounded run_command stayed untouched (ts_end = None)
        assert!(ps.tool_calls[0].ts_end.is_none());

        // Turn 1's read_file (idx 3) and run_command (idx 4) aligned by explicit call_id
        let tc_read = &ps.tool_calls[3];
        assert_eq!(tc_read.name, "read_file");
        assert_eq!(tc_read.status, "ok");
        assert_eq!(tc_read.ts_end.as_deref(), Some("2026-12-25T01:00:07.000Z"));
        // Untruncated lengths came from transcript_full.jsonl
        assert!(tc_read.result_chars.unwrap() > "truncated".len() as i64);
        assert!(tc_read.input_chars > 50);

        let tc_cmd = &ps.tool_calls[4];
        assert_eq!(tc_cmd.name, "run_command");
        assert_eq!(tc_cmd.status, "error");
        assert_eq!(
            tc_cmd.error_category.as_deref(),
            Some("command_or_path_not_found")
        );
        assert_eq!(tc_cmd.ts_end.as_deref(), Some("2026-12-25T01:00:06.000Z"));

        // R7: neither SECRET nor full_secret is stored anywhere in DuckDB
        let mut store = Store::open_in_memory().unwrap();
        store.replace_session(&ps).unwrap();
        assert_eq!(store.count_containing(SECRET).unwrap(), vec![]);
        assert_eq!(store.count_containing(full_secret).unwrap(), vec![]);
    }

    #[test]
    fn cwd_prefers_system_message_over_inferred_paths() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("cwd-sys.jsonl");
        let lines = [
            json!({"step_index":0,"type":"SYSTEM_MESSAGE","content":"Active Workspaces:\nCommand Working Directory: /Users/dev/custom/ws\n"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","tool_calls":[{"name":"read_file","args":{"Path":"/Users/dev/repos/other/a.rs"}}]}),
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
        assert_eq!(ps.session.cwd.as_deref(), Some("/Users/dev/custom/ws"));
    }

    #[test]
    fn duplicate_step_index_does_not_collide_primary_keys() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("dup-step.jsonl");
        let lines = [
            json!({"step_index":64,"type":"PLANNER_RESPONSE","created_at":"2026-12-25T01:00:00.000Z","tool_calls":[{"name":"run_command","args":{"CommandLine":"echo 1"}}]}),
            json!({"step_index":64,"type":"PLANNER_RESPONSE","created_at":"2026-12-25T01:00:01.000Z","tool_calls":[{"name":"run_command","args":{"CommandLine":"echo 2"}}]}),
            json!({"step_index":64,"type":"CHECKPOINT","created_at":"2026-12-25T01:00:02.000Z","content":"cp1"}),
            json!({"step_index":64,"type":"CHECKPOINT","created_at":"2026-12-25T01:00:03.000Z","content":"cp2"}),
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
        assert_eq!(ps.tool_calls.len(), 2);
        assert_ne!(ps.tool_calls[0].tool_use_id, ps.tool_calls[1].tool_use_id);
        assert_eq!(ps.compaction_events.len(), 2);
        assert_ne!(
            ps.compaction_events[0].event_id,
            ps.compaction_events[1].event_id
        );
        let mut store = Store::open_in_memory().unwrap();
        store.replace_session(&ps).unwrap();
    }
}
