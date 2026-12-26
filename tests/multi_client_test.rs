//! Multi-client integration tests: Codex, Antigravity (`agy`), Cursor (IDE GUI + cursor-agent),
//! multi-provider `report summary` (`by_harness`, `by_provider`, `cross_provider_tokens_omitted`,
//! `unmetered` null-JSON & non-zero text rendering), date filters, pre-C3 DB read-only compat,
//! and R7 no-content sentinel guarantees.

use hl::price::Prices;
use hl::store::Store;
use hl::{ingest, summary};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

const SECRET_CODEX: &str = "HL_SENTINEL_CODEX_8841";
const SECRET_AGY: &str = "HL_SENTINEL_AGY_8842";
const SECRET_CURSOR: &str = "HL_SENTINEL_CURSOR_8843";

fn write_jsonl(path: &Path, lines: &[Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let body: Vec<String> = lines.iter().map(Value::to_string).collect();
    fs::write(path, body.join("\n") + "\n").unwrap();
}

fn all() -> summary::Window {
    summary::Window::back_from_now("all")
}

#[test]
fn multi_client_summary_separates_providers_and_keeps_unmetered_null() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Claude Code session (anthropic)
    let cc_dir = dir.path().join("cc");
    write_jsonl(
        &cc_dir.join("11111111-0000-4000-8000-000000000011.jsonl"),
        &[json!({
            "type": "assistant",
            "timestamp": "2026-12-24T10:00:00.000Z",
            "requestId": "req_cc1",
            "message": {
                "id": "msg_cc1",
                "model": "claude-opus-4-6",
                "role": "assistant",
                "content": [{"type": "text", "text": "ok"}],
                "usage": {"input_tokens": 100, "cache_read_input_tokens": 50, "cache_creation_input_tokens": 0, "output_tokens": 20}
            }
        })],
    );

    // 2. Codex session (openai)
    let codex_dir = dir.path().join("codex/2026/12/24");
    write_jsonl(
        &codex_dir.join("rollout-1.jsonl"),
        &[
            json!({"timestamp":"2026-12-24T10:05:00.000Z","type":"session_meta","payload":{"session_id":"codex-mc-1","cli_version":"0.45.0","cwd":"/tmp/mc","model_provider":"openai"}}),
            json!({"timestamp":"2026-12-24T10:05:01.000Z","type":"turn_context","payload":{"model":"gpt-5.2-pro"}}),
            json!({"timestamp":"2026-12-24T10:05:02.000Z","type":"token_usage_record","payload":{"response_id":"resp_mc1","model":"gpt-5.2-pro","usage":{"input_tokens":1000,"cached_input_tokens":700,"cache_write_input_tokens":0,"output_tokens":200,"reasoning_output_tokens":80,"total_tokens":1200}}}),
            json!({"timestamp":"2026-12-24T10:05:03.000Z","type":"event_msg","payload":{"type":"item_completed","item":{"type":"CommandExecution","id":"cmd1","command":format!("ph task start 12-23-x # {SECRET_CODEX}"),"aggregated_output":SECRET_CODEX,"exit_code":0,"status":"completed"}}}),
        ],
    );

    // 3. Antigravity session (strictly unmetered)
    let agy_dir = dir.path().join("agy");
    write_jsonl(
        &agy_dir.join("conv-mc-1/.system_generated/logs/transcript.jsonl"),
        &[
            json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-24T10:10:00.000Z","content":SECRET_AGY}),
            json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-24T10:10:01.000Z","model":"gemini-2.5-pro-high","input_tokens":9999,"cache_read_tokens":99999,"output_tokens":888,"thinking":SECRET_AGY,"tool_calls":[{"name":"run_command","args":{"CommandLine":format!("ph status # {SECRET_AGY}")}}]}),
            json!({"step_index":2,"source":"SYSTEM","type":"GENERIC","status":"DONE","created_at":"2026-12-24T10:10:02.000Z","exit_code":0,"content":SECRET_AGY}),
            json!({"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-24T10:10:03.000Z","tool_calls":[{"name":"run_command","args":{"CommandLine":"ls *.zz"}}]}),
            json!({"step_index":4,"source":"SYSTEM","type":"GENERIC","status":"DONE","created_at":"2026-12-24T10:10:04.000Z","exit_code":1,"content":format!("zsh: no matches found: {SECRET_AGY}")}),
            json!({"step_index":5,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","created_at":"2026-12-24T10:10:05.000Z","content":SECRET_AGY}),
        ],
    );

    // 4. Cursor IDE GUI session (strictly unmetered)
    let cursor_dir = dir.path().join("cursor/proj/agent-transcripts/c1");
    write_jsonl(
        &cursor_dir.join("c1.jsonl"),
        &[
            json!({"role":"user","message":{"content":[{"type":"text","text":SECRET_CURSOR}]}}),
            json!({"role":"assistant","message":{"content":[{"type":"tool_use","name":"Shell","input":{"command":format!("git status # {SECRET_CURSOR}")}}]}}),
            json!({"type":"turn_ended","status":"error","error":format!("fatal: not a git repository {SECRET_CURSOR}")}),
        ],
    );

    let mut store = Store::open_in_memory().unwrap();
    ingest::cc(&mut store, &[cc_dir]).unwrap();
    ingest::codex(&mut store, &[codex_dir]).unwrap();
    ingest::agy(&mut store, &[agy_dir]).unwrap();
    ingest::cursor(&mut store, &[cursor_dir]).unwrap();

    // R7 sentinel checks in DuckDB
    for secret in [SECRET_CODEX, SECRET_AGY, SECRET_CURSOR] {
        assert_eq!(store.count_containing(secret).unwrap(), vec![], "{secret}");
    }

    let prices = Prices::load(None).unwrap();
    let json_text = summary::report(&store, &prices, &all(), true).unwrap();
    let plain_text = summary::report(&store, &prices, &all(), false).unwrap();
    let req_text = summary::requests(&store, &prices).unwrap();

    for text in [&json_text, &plain_text, &req_text] {
        for bad in [
            SECRET_CODEX,
            SECRET_AGY,
            SECRET_CURSOR,
            "codex-mc-1",
            "conv-mc-1",
            "11111111",
        ] {
            assert!(!text.contains(bad), "leaked {bad}");
        }
    }

    let v: Value = serde_json::from_str(&json_text).unwrap();
    assert_eq!(v["sessions"], 4);
    assert_eq!(
        v["sessions_by_harness"],
        json!({"antigravity": 1, "claude-code": 1, "codex": 1, "cursor": 1})
    );

    // Multi-provider: NEVER sum tokens across Anthropic and OpenAI
    assert_eq!(v["totals"]["cross_provider_tokens_omitted"], json!(true));
    assert!(v["totals"]["input"].is_null());
    assert!(v["totals"]["cache_read"].is_null());
    assert!(v["totals"]["cache_write"].is_null());
    assert!(v["totals"]["output"].is_null());
    assert!(v["totals"]["usd"].as_f64().unwrap() > 0.0);
    assert_eq!(v["totals"]["unpriced"], 0);

    // by_provider separates anthropic and openai
    assert_eq!(v["by_provider"]["anthropic"]["input"], 100);
    assert_eq!(v["by_provider"]["openai"]["input"], 300); // 1000 - 700 cached
    assert_eq!(v["by_provider"]["openai"]["cache_read"], 700);
    assert_eq!(v["by_provider"]["openai"]["output"], 200);

    // Antigravity is strictly unmetered with null tokens/usd (never 0)
    let agy = &v["by_harness"]["antigravity"];
    assert_eq!(agy["token_coverage"], "unmetered");
    assert_eq!(
        agy["unmetered_reason"],
        "local_transcript_omits_provider_tokens"
    );
    assert!(agy["input"].is_null());
    assert!(agy["cache_read"].is_null());
    assert!(agy["cache_write"].is_null());
    assert!(agy["output"].is_null());
    assert!(agy["usd"].is_null());
    assert_eq!(agy["sessions"], 1);
    assert_eq!(agy["tool_calls"], 2);
    assert_eq!(agy["tool_errors"], 1);
    assert_eq!(agy["compactions"], 1);

    // Cursor IDE is strictly unmetered with null tokens/usd
    let cur = &v["by_harness"]["cursor"];
    assert_eq!(cur["token_coverage"], "unmetered");
    assert_eq!(cur["unmetered_reason"], "cursor_ide_transcript_omits_usage");
    assert!(cur["input"].is_null());
    assert!(cur["usd"].is_null());
    assert_eq!(cur["tool_calls"], 1);
    assert_eq!(cur["tool_errors"], 1);

    // Plain text renders unknown (unmetered) and never usd 0.0000 for unmetered lines
    let agy_line = plain_text
        .lines()
        .find(|l| l.trim_start().starts_with("antigravity"))
        .unwrap();
    assert!(agy_line.contains("unknown (unmetered)"), "{agy_line}");
    assert!(!agy_line.contains("usd 0"), "{agy_line}");
    assert!(!agy_line.contains("input 0"), "{agy_line}");
}

#[test]
fn single_provider_summary_stays_backward_compatible() {
    let dir = tempfile::tempdir().unwrap();
    write_jsonl(
        &dir.path().join("rollout-only.jsonl"),
        &[
            json!({"timestamp":"2026-12-24T10:00:00.000Z","type":"session_meta","payload":{"session_id":"codex-only","model_provider":"openai"}}),
            json!({"timestamp":"2026-12-24T10:00:01.000Z","type":"token_usage_record","payload":{"response_id":"r1","model":"gpt-5.1-codex","usage":{"input_tokens":500,"cached_input_tokens":100,"output_tokens":50,"total_tokens":550}}}),
        ],
    );
    let mut store = Store::open_in_memory().unwrap();
    ingest::codex(&mut store, &[dir.path().to_path_buf()]).unwrap();
    let v: Value = serde_json::from_str(
        &summary::report(&store, &Prices::load(None).unwrap(), &all(), true).unwrap(),
    )
    .unwrap();
    assert!(v["totals"].get("cross_provider_tokens_omitted").is_none());
    assert_eq!(v["totals"]["input"], 400);
    assert_eq!(v["totals"]["cache_read"], 100);
    assert_eq!(v["totals"]["output"], 50);
    assert_eq!(v["totals"]["unpriced"], 0);
}

#[test]
fn date_filters_work_for_codex_and_agy() {
    let dir = tempfile::tempdir().unwrap();
    let codex_dir = dir.path().join("codex");
    write_jsonl(
        &codex_dir.join("old.jsonl"),
        &[
            json!({"timestamp":"2026-11-01T00:00:00.000Z","type":"session_meta","payload":{"session_id":"c-old","model_provider":"openai"}}),
            json!({"timestamp":"2026-11-01T00:01:00.000Z","type":"token_usage_record","payload":{"response_id":"ro","model":"gpt-5.2-pro","usage":{"input_tokens":10,"output_tokens":5,"total_tokens":15}}}),
        ],
    );
    write_jsonl(
        &codex_dir.join("new.jsonl"),
        &[
            json!({"timestamp":"2026-12-24T00:00:00.000Z","type":"session_meta","payload":{"session_id":"c-new","model_provider":"openai"}}),
            json!({"timestamp":"2026-12-24T00:01:00.000Z","type":"token_usage_record","payload":{"response_id":"rn","model":"gpt-5.2-pro","usage":{"input_tokens":10,"output_tokens":5,"total_tokens":15}}}),
        ],
    );
    let mut store = Store::open_in_memory().unwrap();
    let since = ingest::Since {
        active: Some("2026-12-01".into()),
        started: None,
    };
    let s = ingest::codex_since(&mut store, &[codex_dir], &since).unwrap();
    assert_eq!(s.sessions, 1);
    assert_eq!(s.skipped, 1);

    let agy_dir = dir.path().join("agy");
    write_jsonl(
        &agy_dir.join("old-conv/.system_generated/logs/transcript.jsonl"),
        &[
            json!({"step_index":0,"type":"USER_INPUT","created_at":"2026-11-01T00:00:00.000Z","content":"x"}),
        ],
    );
    write_jsonl(
        &agy_dir.join("new-conv/.system_generated/logs/transcript.jsonl"),
        &[
            json!({"step_index":0,"type":"USER_INPUT","created_at":"2026-12-24T00:00:00.000Z","content":"x"}),
        ],
    );
    let s2 = ingest::agy_since(&mut store, &[agy_dir], &since).unwrap();
    assert_eq!(s2.sessions, 1);
    assert_eq!(s2.skipped, 1);
}

#[test]
fn read_only_summary_works_on_pre_c3_db_without_token_coverage_column() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.duckdb");
    {
        let store = Store::open(&db).unwrap();
        // Simulate a C2 DB that has compactions + error_category but not token_coverage yet
        store
            .conn
            .execute_batch("ALTER TABLE sessions DROP COLUMN token_coverage;")
            .unwrap();
    }
    let ro = Store::open_read_only(&db).unwrap();
    let out = summary::report(&ro, &Prices::load(None).unwrap(), &all(), true).unwrap();
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["sessions"], 0);
}

#[test]
fn compaction_dedup_windowing_mixed_db_and_active_sessions_rework() {
    let dir = tempfile::tempdir().unwrap();
    let cc_dir = dir.path().join("cc");

    // Two forked Claude Code sessions sharing compact_boundary uuid "cb-old" (2026-12-01),
    // while s2 also has a newer compaction "cb-new" (2026-12-24).
    write_jsonl(
        &cc_dir.join("sess-a.jsonl"),
        &[
            json!({"type":"system","subtype":"compact_boundary","uuid":"cb-old","timestamp":"2026-12-01T10:00:00.000Z"}),
            json!({
                "type":"assistant","timestamp":"2026-12-24T10:00:00.000Z","requestId":"req_a",
                "message":{"id":"msg_a","model":"claude-opus-4-6","role":"assistant","content":[{"type":"text","text":"ok"}],
                "usage":{"input_tokens":10,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":5}}
            }),
        ],
    );
    write_jsonl(
        &cc_dir.join("sess-b.jsonl"),
        &[
            json!({"type":"system","subtype":"compact_boundary","uuid":"cb-old","timestamp":"2026-12-01T10:00:00.000Z"}),
            json!({"type":"system","subtype":"compact_boundary","uuid":"cb-new","timestamp":"2026-12-24T11:00:00.000Z"}),
            json!({
                "type":"assistant","timestamp":"2026-12-24T11:01:00.000Z","requestId":"req_b",
                "message":{"id":"msg_b","model":"claude-opus-4-6","role":"assistant","content":[{"type":"text","text":"ok"}],
                "usage":{"input_tokens":10,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":5}}
            }),
        ],
    );

    // Two Antigravity sessions: one active (has tool call), one idle (0 tool calls)
    let agy_dir = dir.path().join("agy");
    write_jsonl(
        &agy_dir.join("agy-active/.system_generated/logs/transcript.jsonl"),
        &[
            json!({"step_index":0,"type":"PLANNER_RESPONSE","created_at":"2026-12-24T12:00:00.000Z","model":"gemini-2.5-pro-high","tool_calls":[{"name":"run_command","args":{"CommandLine":"ph status"}}]}),
            json!({"step_index":1,"type":"GENERIC","created_at":"2026-12-24T12:00:01.000Z","exit_code":0,"content":"ok"}),
        ],
    );
    write_jsonl(
        &agy_dir.join("agy-idle/.system_generated/logs/transcript.jsonl"),
        &[
            json!({"step_index":0,"type":"USER_INPUT","created_at":"2026-12-24T12:05:00.000Z","content":"hi"}),
        ],
    );

    let mut store = Store::open_in_memory().unwrap();
    ingest::cc(&mut store, &[cc_dir]).unwrap();
    ingest::agy(&mut store, &[agy_dir]).unwrap();

    // Insert a legacy session row with compactions=2 and no compaction_events rows (mixed-DB fallback)
    store
        .conn
        .execute(
            "INSERT INTO sessions VALUES ('legacy-s','claude-code',NULL,NULL,'2026-12-24T09:00:00.000Z','2026-12-24T09:05:00.000Z',NULL,'/tmp/leg',2,'full')",
            [],
        )
        .unwrap();
    // Insert rework_rounds for the unmetered Antigravity session
    store
        .conn
        .execute(
            "INSERT INTO session_outcomes VALUES ('agy-active','t1',1,1,3,'pass',10,'wall',0,10)",
            [],
        )
        .unwrap();

    let prices = Prices::load(None).unwrap();
    // All-time: cb-old (1, deduped!) + cb-new (1) + legacy-s (2) = 4
    let v_all: Value =
        serde_json::from_str(&summary::report(&store, &prices, &all(), true).unwrap()).unwrap();
    assert_eq!(v_all["compactions"], 4);
    assert_eq!(v_all["rework_rounds"], 3);
    assert_eq!(v_all["sessions"], 5); // sess-a, sess-b, legacy-s, agy-active, agy-idle
    assert_eq!(v_all["active_sessions"], 3); // sess-a, sess-b, agy-active (not legacy-s or agy-idle)
    assert_eq!(v_all["by_harness"]["antigravity"]["sessions"], 2);
    assert_eq!(v_all["by_harness"]["antigravity"]["active_sessions"], 1);
    assert_eq!(v_all["by_harness"]["claude-code"]["sessions"], 3);
    assert_eq!(v_all["by_harness"]["claude-code"]["active_sessions"], 2);

    // Since 2026-12-20: cb-old (2026-12-01) is excluded even though sess-a/sess-b have requests on 12-24!
    // Remaining: cb-new (1) + legacy-s (2) = 3
    let v_since: Value = serde_json::from_str(
        &summary::report(&store, &prices, &summary::Window::since("2026-12-20"), true).unwrap(),
    )
    .unwrap();
    assert_eq!(v_since["compactions"], 3);
    assert_eq!(v_since["rework_rounds"], 3);
}

#[test]
fn read_only_summary_works_on_pre_r3_db_without_compaction_events_table() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("pre_r3.duckdb");
    {
        let store = Store::open(&db).unwrap();
        store
            .conn
            .execute_batch(
                "DROP TABLE compaction_events;
                 INSERT INTO sessions VALUES ('old-1','claude-code',NULL,NULL,'2026-12-24T00:00:00.000Z','2026-12-24T01:00:00.000Z',NULL,'/tmp/o',5,'full');",
            )
            .unwrap();
    }
    let ro = Store::open_read_only(&db).unwrap();
    let out = summary::report(&ro, &Prices::load(None).unwrap(), &all(), true).unwrap();
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["compactions"], 5);
}

#[test]
fn by_repo_aggregates_metrics_handles_unknown_and_enforces_r7_no_paths() {
    let store = Store::open_in_memory().unwrap();
    // 1. Metered session + unmetered session in the same repo ("personal-harness") -> token_coverage = "partial"
    store
        .conn
        .execute_batch(
            "INSERT INTO sessions VALUES
               ('s-ph-cc', 'claude-code', NULL, '/Users/alice_secret/repos/personal-harness',
                '2026-12-24T10:00:00.000Z', '2026-12-24T10:10:00.000Z', NULL, '/tmp/s1', 0, 'full'),
               ('s-ph-agy', 'antigravity', NULL, '/Users/alice_secret/repos/personal-harness/',
                '2026-12-24T11:00:00.000Z', '2026-12-24T11:10:00.000Z', NULL, '/tmp/s2', 0, 'unmetered'),
               ('s-hl-agy', 'antigravity', NULL, '/home/bob_secret/work/harness-lens',
                '2026-12-24T12:00:00.000Z', '2026-12-24T12:05:00.000Z', NULL, '/tmp/s3', 0, 'unmetered'),
               ('s-hl-idle', 'antigravity', NULL, '/home/bob_secret/work/harness-lens',
                '2026-12-24T12:10:00.000Z', '2026-12-24T12:11:00.000Z', NULL, '/tmp/s4', 0, 'unmetered'),
               ('s-unk-null', 'claude-code', NULL, NULL,
                '2026-12-24T13:00:00.000Z', '2026-12-24T13:05:00.000Z', NULL, '/tmp/s5', 0, 'full'),
               ('s-unk-home', 'codex', NULL, '/Users/charlie_secret',
                '2026-12-24T13:10:00.000Z', '2026-12-24T13:12:00.000Z', NULL, '/tmp/s6', 0, 'full');
             INSERT INTO llm_requests (request_key, request_id, session_id, agent_id, ts, model, input, cache_read, cache_write_5m, cache_write_1h, cache_write_unknown, output, provider) VALUES
               ('rk1', 'r1', 's-ph-cc', 'a1', '2026-12-24T10:01:00.000Z', 'claude-opus-4-6', 1000, 0, 0, 0, 0, 200, 'anthropic'),
               ('rk2', 'r2', 's-unk-null', 'a2', '2026-12-24T13:01:00.000Z', 'unpriced-mystery-model', 100, 0, 0, 0, 0, 50, 'anthropic');
             INSERT INTO tool_calls (tool_use_id, session_id, agent_id, request_key, ts_start, ts_end, name, status, input_chars, result_chars, subagent_type, error_category) VALUES
               ('tc1', 's-ph-cc', 'a1', 'rk1', '2026-12-24T10:02:00.000Z', '2026-12-24T10:02:01.000Z', 'Bash', 'ok', 10, 10, NULL, NULL),
               ('tc2', 's-ph-agy', 'a3', NULL, '2026-12-24T11:02:00.000Z', '2026-12-24T11:02:01.000Z', 'run_command', 'error', 10, 10, NULL, 'exit_code'),
               ('tc3', 's-hl-agy', 'a4', NULL, '2026-12-24T12:02:00.000Z', '2026-12-24T12:02:01.000Z', 'run_command', 'ok', 10, 10, NULL, NULL);
             INSERT INTO compaction_events VALUES
               ('ce1', 's-ph-cc', 'claude-code', '2026-12-24T10:05:00.000Z'),
               ('ce2', 's-ph-agy', 'antigravity', '2026-12-24T11:05:00.000Z'),
               ('ce3', 's-hl-agy', 'antigravity', '2026-12-24T12:04:00.000Z');",
        )
        .unwrap();

    let prices = Prices::load(None).unwrap();
    let json_text = summary::report(&store, &prices, &all(), true).unwrap();
    let plain_text = summary::report(&store, &prices, &all(), false).unwrap();

    // R7 sentinel assertions: ZERO host-absolute paths, usernames, or session IDs in JSON or plain output!
    for text in [&json_text, &plain_text] {
        for forbidden in [
            "/Users/",
            "/home/",
            "alice_secret",
            "bob_secret",
            "charlie_secret",
            "s-ph-cc",
            "s-ph-agy",
            "s-hl-agy",
            "s-hl-idle",
            "s-unk-null",
            "s-unk-home",
        ] {
            assert!(!text.contains(forbidden), "R7 leak detected: {forbidden}");
        }
    }

    let v: Value = serde_json::from_str(&json_text).unwrap();
    let by_repo = v["by_repo"].as_object().unwrap();
    assert_eq!(by_repo.len(), 3);

    // personal-harness: 2 sessions (both active), 1 metered req, 2 tool calls (1 err), 2 compactions, partial coverage
    let ph = &by_repo["personal-harness"];
    assert_eq!(ph["sessions"], 2);
    assert_eq!(ph["active_sessions"], 2);
    assert_eq!(ph["requests"], 1);
    assert_eq!(ph["tool_calls"], 2);
    assert_eq!(ph["tool_errors"], 1);
    assert_eq!(ph["compactions"], 2);
    assert_eq!(ph["token_coverage"], "partial");
    assert!(ph["metered_usd"].as_f64().unwrap() > 0.0);

    // harness-lens: 2 sessions (1 active, 1 idle), 0 reqs, 1 tool call, 1 compaction, unmetered -> metered_usd = null
    let hl = &by_repo["harness-lens"];
    assert_eq!(hl["sessions"], 2);
    assert_eq!(hl["active_sessions"], 1);
    assert_eq!(hl["requests"], 0);
    assert_eq!(hl["tool_calls"], 1);
    assert_eq!(hl["tool_errors"], 0);
    assert_eq!(hl["compactions"], 1);
    assert_eq!(hl["token_coverage"], "unmetered");
    assert!(hl["metered_usd"].is_null());

    // unknown (NULL cwd + home-dir cwd): 2 sessions (1 active), 1 unpriced req -> metered_usd = null
    let unk = &by_repo["unknown"];
    assert_eq!(unk["sessions"], 2);
    assert_eq!(unk["active_sessions"], 1);
    assert_eq!(unk["requests"], 1);
    assert_eq!(unk["tool_calls"], 0);
    assert_eq!(unk["tool_errors"], 0);
    assert_eq!(unk["compactions"], 0);
    assert_eq!(unk["token_coverage"], "full");
    assert!(unk["metered_usd"].is_null());
}
