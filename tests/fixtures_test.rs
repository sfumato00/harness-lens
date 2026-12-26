//! Acceptance tests on scrubbed real fixtures (see tests/fixtures/README.md).
#![allow(clippy::type_complexity)] // row tuples read straight from SQL

use duckdb::params;
use hl::cc::transcript;
use hl::price::Prices;
use hl::store::Store;
use hl::{ingest, manifest, report};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

fn fx(p: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(p)
}

const SENTINEL: &str = "HL_SENTINEL_7f3a9c";

/// (session, fixture task, ac_checked, ac_total, implement_runs, check_runs, rework_rounds, archived)
/// Manual counts recorded in tests/fixtures/README.md.
const FIXTURES: [(&str, &str, i64, i64, i64, i64, i64, bool); 4] = [
    (
        "6de98566-8ab1-4066-9e12-284ceb0e1be9",
        "10-04-architecture-diagrams",
        0,
        9,
        2,
        1,
        0,
        false,
    ),
    (
        "b8efc4f7-b1a8-4902-a117-af35c612600c",
        "10-03-home-interludes",
        7,
        7,
        1,
        1,
        0,
        true,
    ),
    (
        "d90fefda-1220-4b3d-803e-c5b464e45eb4",
        "10-02-plp-browse-bar",
        7,
        7,
        1,
        1,
        0,
        true,
    ),
    // archived and completed, but the prd's AC checkboxes were never ticked (ticks went to
    // implement.md); the session also finishes and archives 09-17-media-gallery-v2
    (
        "a8d3f9da-4525-40e5-8523-3b567c492c20",
        "09-22-remove-destructive-paths",
        0,
        9,
        1,
        1,
        0,
        true,
    ),
];
const S0: &str = "7ccb764d-5e16-47af-888a-a54f1c8e8421";
const LIVE: &str = "ca03f605-4d11-4bd6-b64b-1d0daccf30a2";
const CLASSES: [&str; 6] = [
    "input",
    "cache_read",
    "cache_write_5m",
    "cache_write_1h",
    "cache_write_unknown",
    "output",
];

fn store_all() -> Store {
    let mut s = Store::open_in_memory().unwrap();
    ingest::trellis_tasks(&mut s, &fx("trellis/tasks"), Some("demo-repo")).unwrap();
    ingest::cc(&mut s, &[fx("cc"), fx("otel")]).unwrap();
    ingest::otel_dir(&mut s, &fx("otel")).unwrap();
    s
}

/// The live Trellis run (scratch repo, telemetry on): transcript + OTel + task dirs.
fn store_live() -> Store {
    let mut s = Store::open_in_memory().unwrap();
    ingest::trellis_tasks(&mut s, &fx("live/trellis/tasks"), Some("livetrellis")).unwrap();
    ingest::cc(&mut s, &[fx("live/cc")]).unwrap();
    ingest::otel_dir(&mut s, &fx("live/otel")).unwrap();
    s
}

fn i64q(s: &Store, sql: &str, p: &[&dyn duckdb::ToSql]) -> i64 {
    s.conn
        .query_row(sql, p, |r| r.get::<_, Option<i64>>(0))
        .unwrap()
        .unwrap_or(0)
}

#[test]
fn token_totals_match_independent_sum() {
    let mut s = store_all();
    ingest::cc(&mut s, &[fx("live/cc")]).unwrap();
    let expected: Value =
        serde_json::from_str(&fs::read_to_string(fx("expected_totals.json")).unwrap()).unwrap();
    let classes = CLASSES;
    assert_eq!(expected.as_object().unwrap().len(), 6);
    for (sid, e) in expected.as_object().unwrap() {
        // server-side (advisor) iterations, summed separately from the requests
        let adv = &e["advisor"];
        let n = i64q(
            &s,
            "SELECT count(*) FROM server_iterations WHERE session_id = ?",
            params![sid],
        );
        assert_eq!(n, adv["iterations"].as_i64().unwrap(), "{sid} iterations");
        for c in classes {
            let got = i64q(
                &s,
                &format!("SELECT sum({c}) FROM server_iterations WHERE session_id = ?"),
                params![sid],
            );
            assert_eq!(got, adv[c].as_i64().unwrap(), "{sid} advisor {c}");
        }
        let check = |scope: &str, filter: &str, id: &str, want: &Value| {
            let n = i64q(
                &s,
                &format!("SELECT count(*) FROM llm_requests WHERE {filter} = ?"),
                params![id],
            );
            assert_eq!(
                n,
                want["requests"].as_i64().unwrap(),
                "{scope} {id} requests"
            );
            for c in classes {
                let got = i64q(
                    &s,
                    &format!("SELECT sum({c}) FROM llm_requests WHERE {filter} = ?"),
                    params![id],
                );
                assert_eq!(got, want[c].as_i64().unwrap(), "{scope} {id} {c}");
            }
        };
        check("session", "session_id", sid, &e["session"]);
        // every request individually
        for (key, want) in e["requests"].as_object().unwrap() {
            let got: Vec<i64> = s
                .conn
                .query_row(
                    "SELECT input, cache_read, cache_write_5m, cache_write_1h, cache_write_unknown, output FROM llm_requests WHERE request_key = ?",
                    params![key],
                    |r| (0..6).map(|i| r.get::<_, i64>(i)).collect(),
                )
                .unwrap_or_else(|e| panic!("{key}: {e}"));
            let want: Vec<i64> = want
                .as_array()
                .unwrap()
                .iter()
                .map(|x| x.as_i64().unwrap())
                .collect();
            assert_eq!(got, want, "request {key}");
        }
        for (aid, want) in e["agents"].as_object().unwrap() {
            check("agent", "agent_id", aid, want);
        }
    }
}

#[test]
fn streaming_duplicate_lines_count_once_with_last_usage() {
    // The real fixtures contain message.ids repeated over several lines whose output_tokens
    // grow (streaming snapshots). Check the data exercises that, and that hl kept the last.
    let s = store_all();
    let mut last: HashMap<String, i64> = HashMap::new();
    let mut first: HashMap<String, i64> = HashMap::new();
    let mut lines: HashMap<String, i64> = HashMap::new();
    let mut files = vec![fx("cc/d90fefda-1220-4b3d-803e-c5b464e45eb4.jsonl")];
    for e in fs::read_dir(fx("cc/d90fefda-1220-4b3d-803e-c5b464e45eb4/subagents")).unwrap() {
        let p = e.unwrap().path();
        if p.extension().and_then(|x| x.to_str()) == Some("jsonl") {
            files.push(p);
        }
    }
    for f in files {
        for l in fs::read_to_string(f).unwrap().lines() {
            let d: Value = serde_json::from_str(l).unwrap();
            if d["type"] != "assistant" {
                continue;
            }
            let id = d["message"]["id"].as_str().unwrap().to_string();
            let out = d["message"]["usage"]["output_tokens"].as_i64().unwrap();
            first.entry(id.clone()).or_insert(out);
            last.insert(id.clone(), out);
            *lines.entry(id).or_default() += 1;
        }
    }
    let growing: Vec<&String> = last.keys().filter(|k| first[*k] != last[*k]).collect();
    assert!(
        !growing.is_empty(),
        "fixture has no streaming snapshot lines"
    );
    for id in growing {
        let got = i64q(
            &s,
            "SELECT output FROM llm_requests WHERE request_key = ?",
            params![id],
        );
        assert_eq!(got, last[id], "{id} must use the last line's usage");
        let n = i64q(
            &s,
            "SELECT lines FROM cc_requests WHERE request_key = ?",
            params![id],
        );
        assert_eq!(n, lines[id]);
    }
    let multi = lines.values().filter(|n| **n > 1).count() as i64;
    let in_store = i64q(&s, "SELECT count(*) FROM cc_requests WHERE lines > 1 AND session_id = 'd90fefda-1220-4b3d-803e-c5b464e45eb4'", &[]);
    assert_eq!(multi, in_store);
}

#[test]
fn subagents_link_to_parent_tool_use() {
    let s = store_all();
    let mut checked = 0;
    for (sid, ..) in FIXTURES {
        let dir = fx(&format!("cc/{sid}/subagents"));
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            let name = p.file_name().unwrap().to_str().unwrap().to_string();
            let Some(aid) = name
                .strip_prefix("agent-")
                .and_then(|n| n.strip_suffix(".meta.json"))
            else {
                continue;
            };
            let meta: Value = serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
            let (parent, agent_type, tool_use_id, model): (Option<String>, Option<String>, Option<String>, Option<String>) = s
                .conn
                .query_row(
                    "SELECT parent_agent_id, agent_type, tool_use_id, resolved_model FROM agents WHERE agent_id = ?",
                    params![aid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
            assert_eq!(parent.as_deref(), Some(sid));
            assert_eq!(agent_type.as_deref(), meta["agentType"].as_str());
            assert_eq!(tool_use_id.as_deref(), meta["toolUseId"].as_str());
            assert_eq!(model.as_deref(), Some("claude-opus-4-5"));
            // the parent's Agent tool_use carries the same id and subagent_type
            let (name, st, issuer): (String, Option<String>, String) = s
                .conn
                .query_row(
                    "SELECT name, subagent_type, agent_id FROM tool_calls WHERE tool_use_id = ?",
                    params![tool_use_id.clone().unwrap()],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(name, "Agent");
            assert_eq!(st, agent_type);
            assert_eq!(issuer, sid);
            checked += 1;
        }
    }
    assert_eq!(checked, 10);
}

#[test]
fn attribution_covers_at_least_95_percent_per_fixture_task() {
    let s = store_all();
    for (sid, task, ..) in FIXTURES {
        let total = i64q(
            &s,
            "SELECT count(*) FROM attributions WHERE session_id = ?",
            params![sid],
        );
        let attributed = i64q(
            &s,
            "SELECT count(*) FROM attributions WHERE session_id = ? AND phase <> 'unattributed'",
            params![sid],
        );
        let to_task = i64q(
            &s,
            "SELECT count(*) FROM attributions WHERE session_id = ? AND task_id = ?",
            params![sid, task],
        );
        assert!(total > 0);
        assert!(
            attributed * 100 >= total * 95,
            "{sid}: {attributed}/{total}"
        );
        assert!(to_task > 0, "{task} has requests");
        // every unattributed request carries a reason
        let no_reason = i64q(&s, "SELECT count(*) FROM attributions WHERE session_id = ? AND phase = 'unattributed' AND reason IS NULL", params![sid]);
        assert_eq!(no_reason, 0);
        // every tool call inherits an attribution through the request that issued it
        let tools = i64q(
            &s,
            "SELECT count(*) FROM tool_calls WHERE session_id = ?",
            params![sid],
        );
        let orphan = i64q(
            &s,
            "SELECT count(*) FROM tool_calls t LEFT JOIN attributions a USING (request_key)
             WHERE t.session_id = ? AND a.phase IS NULL",
            params![sid],
        );
        assert!(tools > 0);
        assert_eq!(orphan, 0, "{sid}: tool calls without attribution");
        // subagent roles follow agent_type: check agents are check, implement agents are
        // implement or rework, and only the main thread is orchestrator
        let bad = i64q(
            &s,
            "SELECT count(*) FROM attributions WHERE session_id = ? AND phase <> 'unattributed' AND (
               (role = 'check' AND phase <> 'check') OR
               (role = 'implement' AND phase NOT IN ('implement', 'rework')) OR
               (role = 'orchestrator' AND agent_id <> session_id))",
            params![sid],
        );
        assert_eq!(bad, 0);
    }
    // the S0 probe has no Trellis evidence and must stay unattributed, with a reason
    let r: String = s
        .conn
        .query_row(
            "SELECT reason FROM attributions WHERE session_id = ?",
            params![S0],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(r, "no_active_task");
}

#[test]
fn outcomes_match_manual_counts() {
    let s = store_all();
    for (_, task, ac_c, ac_t, impl_runs, check_runs, rework, archived) in FIXTURES {
        let row: (Option<i64>, Option<i64>, i64, i64, i64, bool, String) = s
            .conn
            .query_row(
                "SELECT ac_checked, ac_total, implement_runs, check_runs, rework_rounds, archived, check_verdict FROM outcomes WHERE task_id = ?",
                params![task],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
            )
            .unwrap();
        assert_eq!(
            row,
            (
                Some(ac_c),
                Some(ac_t),
                impl_runs,
                check_runs,
                rework,
                archived,
                "unknown".into()
            ),
            "{task}"
        );
    }
    // each check agent's run status comes from its <task-notification> (user line or queued)
    let completed = i64q(
        &s,
        "SELECT count(*) FROM outcomes WHERE last_check_status = 'completed'",
        &[],
    );
    assert_eq!(completed, 4);
    // home-interludes: start and archive are both in the transcript
    let wall = i64q(
        &s,
        "SELECT wall_s FROM outcomes WHERE task_id = '10-03-home-interludes'",
        &[],
    );
    assert_eq!(wall, 4878); // 04:19:57.x -> 05:41:16.x
                            // remove-destructive-paths: `task.py start` 03:26:07.665 and `archive` 04:27:58.448
    let wall = i64q(
        &s,
        "SELECT wall_s FROM outcomes WHERE task_id = '09-22-remove-destructive-paths'",
        &[],
    );
    assert_eq!(wall, 3710); // 3710.78 s, truncated
                            // the same session also finishes 09-17-media-gallery-v2 (resumed with no active task,
                            // step 3.3/3.4, then `task.py archive`): its AC are bold bullets, not checkboxes
    let mg: (Option<i64>, Option<i64>, bool, i64) = s
        .conn
        .query_row(
            "SELECT o.ac_checked, o.ac_total, o.archived,
                    (SELECT count(*) FROM attributions a WHERE a.task_id = o.task_id AND a.phase = 'finish')
             FROM outcomes o WHERE o.task_id = '09-17-media-gallery-v2'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    // 44 before 2026-10-05's fix round: the 2 requests of the archive turn that precede
    // `task.py archive` have no finish evidence in their turn and are now unattributed
    assert_eq!(mg, (Some(0), Some(0), true, 42));
}

#[test]
fn finish_lookahead_needs_an_archive_and_finish_evidence() {
    // a8d3f9da: the first turn (/trellis:continue, no active task) reviews and closes
    // 09-17-media-gallery-v2 (get_context --step 3.3/3.4), creates a follow-up task, and the
    // next turn archives media-gallery-v2. `task.py create --help` must not count as a create.
    let s = store_all();
    let rows: Vec<(String, String, String, i64)> = s
        .conn
        .prepare(
            "SELECT COALESCE(task_id, '-'), phase, evidence, count(*) FROM attributions
             WHERE session_id = 'a8d3f9da-4525-40e5-8523-3b567c492c20' AND role = 'orchestrator'
               AND (evidence LIKE '%before_archive%' OR evidence LIKE '%before_create%')
             GROUP BY ALL ORDER BY ALL",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let rows: Vec<(&str, &str, &str, i64)> = rows
        .iter()
        .map(|(a, b, c, d)| (a.as_str(), b.as_str(), c.as_str(), *d))
        .collect();
    // The archive turn (a plain prompt at 02:47:56) has no finish marker, so the archive
    // command itself is its anchor: its 2 requests before the command (02:47:59.6, and the
    // request at 02:48:04.2 that issues the archive) are unattributed, not
    // `before_archive` finish. The 40 requests of the earlier /trellis:continue turn keep
    // `finish` through its step 3.3/3.4 markers.
    assert_eq!(
        rows,
        vec![
            (
                "09-17-media-gallery-v2",
                "finish",
                "finish_turn+before_archive",
                40
            ),
            (
                "09-22-remove-destructive-paths",
                "planning",
                "before_create",
                12
            ),
        ]
    );
    let unattr: Vec<(String, String)> = s
        .conn
        .prepare(
            "SELECT request_key, reason FROM attributions
             WHERE session_id = 'a8d3f9da-4525-40e5-8523-3b567c492c20' AND phase = 'unattributed'
             ORDER BY request_key",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        unattr,
        vec![
            (
                "msg_011CfKcDcXmxAAkUwZR53quJ".to_string(),
                "before_archive_no_finish_evidence".to_string()
            ),
            (
                "msg_011CfKcE23dZZaC2dshLqaDS".to_string(),
                "before_archive_no_finish_evidence".to_string()
            ),
        ]
    );
    assert!(
        hl::cc::markers::task_commands("python3 ./.trellis/scripts/task.py create --help")
            .is_empty()
    );
}

#[test]
fn live_trellis_run_joins_otel_and_attributes_every_request() {
    let s = store_live();
    let j = report::join(&s).unwrap();
    for want in [
        "otel requests 27 (api_request events 27, llm_request spans 27)",
        "joined 1:1 with transcript 27",
        "otel-only 0",
        "transcript-only in sessions with otel data 0",
        "agent_id agreement: subagent rows 17 (otel agent_id differs 0), main-thread rows with otel agent_id 0",
        "token mismatches among joined 0",
    ] {
        assert!(j.contains(want), "missing `{want}` in:\n{j}");
    }
    let rows: Vec<(String, String, i64)> = s
        .conn
        .prepare("SELECT phase, role, count(*) FROM attributions WHERE task_id = '10-05-calc-ops' GROUP BY ALL ORDER BY ALL")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let rows: Vec<(&str, &str, i64)> = rows
        .iter()
        .map(|(a, b, c)| (a.as_str(), b.as_str(), *c))
        .collect();
    assert_eq!(
        rows,
        vec![
            ("check", "check", 8),
            ("finish", "orchestrator", 3),
            ("implement", "implement", 9),
            ("orchestration", "orchestrator", 7),
        ]
    );
    // OTel fields fill the transcript rows: subagent query_source and per-agent effort
    let qs: Vec<(String, String, String, i64)> = s
        .conn
        .prepare(
            "SELECT a.role, r.query_source, r.effort, count(*) FROM llm_requests r JOIN attributions a USING (request_key)
             GROUP BY ALL ORDER BY ALL",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        qs.contains(&(
            "implement".into(),
            "agent:custom".into(),
            "medium".into(),
            9
        )),
        "{qs:?}"
    );
    assert!(
        qs.contains(&("check".into(), "agent:custom".into(), "high".into(), 8)),
        "{qs:?}"
    );
}

#[test]
fn multi_iteration_usage_and_advisor_iterations() {
    let s = store_live();
    // request …4zLtwDwf: top-level cache_creation object says 1h 2368 (first iteration only);
    // the two `message` iterations wrote 2368 (1h) + 869 (5m) = 3237 = OTel cache_creation
    let key: String = s
        .conn
        .query_row(
            "SELECT request_key FROM llm_requests WHERE request_id LIKE '%4zLtwDwf'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let row: (i64, i64, i64, i64, i64, i64, i64) = s
        .conn
        .query_row(
            "SELECT input, cache_read, cache_write_5m, cache_write_1h, cache_write_unknown, output, otel_cache_creation
             FROM llm_requests WHERE request_key = ?",
            params![key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
        )
        .unwrap();
    assert_eq!(row, (4, 87370, 869, 2368, 0, 342, 3237));
    // the advisor iteration is its own row, never folded into the request
    let adv: (i64, String, Option<String>, i64, i64, i64, i64) = s
        .conn
        .query_row(
            "SELECT idx, kind, model, input, cache_read, cache_write_5m + cache_write_1h + cache_write_unknown, output
             FROM server_iterations WHERE request_key = ?",
            params![key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
        )
        .unwrap();
    assert_eq!(
        adv,
        (
            1,
            "advisor_message".into(),
            Some("claude-opus-4-5".into()),
            46315,
            0,
            0,
            2298
        )
    );
    // reports show advisor spend as a separate role and keep the request total unchanged
    let prices = Prices::load(None).unwrap();
    let r = report::task(&s, &prices, "10-05-calc-ops").unwrap();
    assert!(r.contains("TOTAL          requests"), "{r}");
    assert!(r.contains("TOTAL          advisor"), "{r}");
    assert!(
        r.lines().any(|l| l.starts_with("finish         advisor")
            && l.contains("46315")
            && l.contains("2298")),
        "{r}"
    );
    // the manifest records that advisor iterations happened in the session
    let parsed = transcript::parse_session(&fx(&format!("live/cc/{LIVE}.jsonl"))).unwrap();
    let m = manifest::build(&manifest::Inputs {
        session: &parsed,
        config_dir: fx("manifest/config"),
        project_dir: Some(fx("manifest/project")),
        config_dir_basis: "test".into(),
        otel_env: None,
    })
    .unwrap();
    assert_eq!(m["advisor"]["server_iterations"]["advisor_message"], 2);
    assert_eq!(
        m["advisor"]["iteration_models"],
        serde_json::json!(["claude-opus-4-5"])
    );
}

fn write_lines(p: &Path, lines: &[Value]) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    let text: String = lines.iter().map(|l| l.to_string() + "\n").collect();
    fs::write(p, text).unwrap();
}

fn asst(id: &str, ts: &str, blocks: Value) -> Value {
    serde_json::json!({"type":"assistant","timestamp":ts,"requestId":format!("req_{id}"),
        "message":{"id":format!("msg_{id}"),"model":"claude-opus-4-5","content":blocks,
        "usage":{"input_tokens":1,"cache_read_input_tokens":10,"cache_creation_input_tokens":0,"output_tokens":5}}})
}

fn agent_call(tid: &str, st: &str) -> Value {
    serde_json::json!([{"type":"tool_use","id":tid,"name":"Agent",
        "input":{"subagent_type":st,"prompt":"Active task: .trellis/tasks/10-05-demo\n<len:10>"}}])
}

fn agent_result(tid: &str, aid: &str, ts: &str) -> Value {
    serde_json::json!({"type":"user","timestamp":ts,"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":tid,"content":"<len:3>"}]},
        "toolUseResult":{"agentId":aid,"resolvedModel":"claude-opus-4-5","status":"async_launched"}})
}

#[test]
fn implement_after_check_is_rework() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("sess-demo.jsonl");
    write_lines(
        &main,
        &[
            serde_json::json!({"type":"user","timestamp":"2026-10-05T10:00:00.000Z","message":{"role":"user","content":"<len:20>"}}),
            serde_json::json!({"type":"attachment","timestamp":"2026-10-05T10:00:00.100Z","attachment":{"type":"hook_additional_context","hookEvent":"UserPromptSubmit","content":["<workflow-state>\nTask: demo (in_progress)\n</workflow-state>"]}}),
            asst(
                "m1",
                "2026-10-05T10:00:01.000Z",
                agent_call("t1", "trellis-implement"),
            ),
            agent_result("t1", "aaa1", "2026-10-05T10:00:02.000Z"),
            asst(
                "m2",
                "2026-10-05T10:10:00.000Z",
                agent_call("t2", "trellis-check"),
            ),
            agent_result("t2", "aaa2", "2026-10-05T10:10:01.000Z"),
            asst(
                "m3",
                "2026-10-05T10:20:00.000Z",
                agent_call("t3", "trellis-implement"),
            ),
            agent_result("t3", "aaa3", "2026-10-05T10:20:01.000Z"),
            asst(
                "m4",
                "2026-10-05T10:30:00.000Z",
                serde_json::json!([{"type":"text","text":"<len:4>"}]),
            ),
        ],
    );
    for (aid, tid, st, ts) in [
        (
            "aaa1",
            "t1",
            "trellis-implement",
            "2026-10-05T10:00:05.000Z",
        ),
        ("aaa2", "t2", "trellis-check", "2026-10-05T10:10:05.000Z"),
        (
            "aaa3",
            "t3",
            "trellis-implement",
            "2026-10-05T10:20:05.000Z",
        ),
    ] {
        let sub = dir.path().join("sess-demo/subagents");
        write_lines(
            &sub.join(format!("agent-{aid}.jsonl")),
            &[asst(
                &format!("s{aid}"),
                ts,
                serde_json::json!([{"type":"text","text":"x"}]),
            )],
        );
        fs::write(
            sub.join(format!("agent-{aid}.meta.json")),
            serde_json::json!({"agentType":st,"toolUseId":tid,"spawnDepth":1}).to_string(),
        )
        .unwrap();
    }
    let mut s = Store::open_in_memory().unwrap();
    ingest::cc(&mut s, &[main]).unwrap();
    let phase = |key: &str| -> (String, Option<String>) {
        s.conn
            .query_row(
                "SELECT phase, task_id FROM attributions WHERE request_key = ?",
                params![key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    };
    assert_eq!(
        phase("msg_saaa1"),
        ("implement".into(), Some("10-05-demo".into()))
    );
    assert_eq!(
        phase("msg_saaa2"),
        ("check".into(), Some("10-05-demo".into()))
    );
    assert_eq!(
        phase("msg_saaa3"),
        ("rework".into(), Some("10-05-demo".into()))
    );
    // the workflow-state slug "demo" resolves to the dated id seen in the dispatch prompt
    assert_eq!(
        phase("msg_m1"),
        ("orchestration".into(), Some("10-05-demo".into()))
    );
    assert_eq!(phase("msg_m4").0, "finish");
    let rw = i64q(
        &s,
        "SELECT rework_rounds FROM outcomes WHERE task_id = '10-05-demo'",
        &[],
    );
    assert_eq!(rw, 1);
}

fn bash(tid: &str, cmd: &str) -> Value {
    serde_json::json!([{"type":"tool_use","id":tid,"name":"Bash","input":{"command":cmd}}])
}

fn prompt(ts: &str, text: &str) -> Value {
    serde_json::json!({"type":"user","timestamp":ts,"message":{"role":"user","content":text}})
}

#[test]
fn finish_evidence_does_not_reach_back_or_leak_into_the_next_task() {
    // Regression for two false positives seen on real sessions (2026-10-05 review):
    // * a long plain turn (inline work) that only at its end runs step 3.4 and archives the
    //   task: the work before step 3.4 is not finish work (7111cf2f, 141 requests);
    // * a turn that finishes task A (trellis-update-spec) then creates and starts task B:
    //   B's in_progress work must not inherit A's finish hint (7a637aa8, 75 requests).
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("sess-fin.jsonl");
    let step34 = "python3 ./.trellis/scripts/get_context.py --mode phase --step 3.4";
    write_lines(
        &main,
        &[
            prompt("2026-10-05T08:00:00.000Z", "<len:20>"),
            asst("w1", "2026-10-05T08:00:01.000Z", bash("b1", "<len:9>")),
            asst("w2", "2026-10-05T12:00:00.000Z", bash("b2", "<len:9>")),
            asst("f1", "2026-10-05T16:00:00.000Z", bash("b3", step34)),
            asst("f2", "2026-10-05T16:00:05.000Z", bash("b4", "<len:9>")),
            asst(
                "f3",
                "2026-10-05T16:00:10.000Z",
                bash(
                    "b5",
                    "python3 ./.trellis/scripts/task.py archive 10-04-alpha",
                ),
            ),
            // next turn: finish task beta, then create and start gamma in the same turn
            prompt("2026-10-05T17:00:00.000Z", "<len:20>"),
            serde_json::json!({"type":"attachment","timestamp":"2026-10-05T17:00:00.100Z","attachment":{"type":"hook_additional_context","hookEvent":"UserPromptSubmit","content":["<workflow-state>\nTask: 10-04-beta (in_progress)\n</workflow-state>"]}}),
            asst(
                "g1",
                "2026-10-05T17:00:01.000Z",
                serde_json::json!([{"type":"tool_use","id":"s1","name":"Skill","input":{"skill":"trellis-update-spec"}}]),
            ),
            asst("g2", "2026-10-05T17:00:02.000Z", bash("b6", "<len:9>")),
            asst(
                "g3",
                "2026-10-05T17:00:03.000Z",
                bash(
                    "b7",
                    "python3 ./.trellis/scripts/task.py create 'x' --slug gamma",
                ),
            ),
            asst(
                "g4",
                "2026-10-05T17:00:04.000Z",
                bash(
                    "b8",
                    "python3 ./.trellis/scripts/task.py start .trellis/tasks/10-05-gamma",
                ),
            ),
            asst("g5", "2026-10-05T17:00:05.000Z", bash("b9", "<len:9>")),
        ],
    );
    let mut s = Store::open_in_memory().unwrap();
    ingest::cc(&mut s, &[main]).unwrap();
    let at = |key: &str| -> (String, Option<String>, Option<String>) {
        s.conn
            .query_row(
                "SELECT phase, task_id, reason FROM attributions WHERE request_key = ?",
                params![format!("msg_{key}")],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
    };
    let before = (
        "unattributed".to_string(),
        None,
        Some("before_finish_evidence".to_string()),
    );
    // w1/w2 precede the turn's finish evidence; f1 is the request that issues step 3.4
    for k in ["w1", "w2", "f1"] {
        assert_eq!(at(k), before, "{k}");
    }
    for k in ["f2", "f3"] {
        assert_eq!(at(k).0, "finish", "{k}");
        assert_eq!(at(k).1.as_deref(), Some("10-04-alpha"), "{k}");
    }
    assert_eq!(at("g2").0, "finish");
    assert_eq!(at("g2").1.as_deref(), Some("10-04-beta"));
    assert_eq!(at("g4").0, "planning"); // after create, status planning
    assert_eq!(
        at("g5"),
        ("orchestration".into(), Some("10-05-gamma".into()), None)
    );
}

#[test]
fn manifest_reads_project_scoped_mcp_servers_from_claude_json() {
    // ~/.claude.json keys project MCP servers by the absolute project path
    let cfg = tempfile::tempdir().unwrap();
    let project = fx("manifest/project");
    let cj = serde_json::json!({
        "oauthAccount": {"emailAddress": "HL_SENTINEL_ACCOUNT@example.invalid"},
        "projects": {project.display().to_string(): {"mcpServers": {"project-db": {"type": "stdio"}}}},
        "mcpServers": {"user-wide": {"type": "stdio"}}
    });
    fs::write(cfg.path().join(".claude.json"), cj.to_string()).unwrap();
    let parsed = transcript::parse_session(&fx(&format!("otel/{S0}.jsonl"))).unwrap();
    let m = manifest::build(&manifest::Inputs {
        session: &parsed,
        config_dir: cfg.path().to_path_buf(),
        project_dir: Some(project),
        config_dir_basis: "test".into(),
        otel_env: None,
    })
    .unwrap();
    assert_eq!(
        m["mcp_servers"]["config"],
        serde_json::json!(["playwright", "project-db", "user-wide"])
    );
    assert!(!m.to_string().contains("HL_SENTINEL_ACCOUNT"));
    // without ingested OTel the manifest says "not observed", not "off"
    assert_eq!(m["telemetry"]["observed"], false);
}

fn fixture_manifest(store: &mut Store) -> Value {
    let parsed = transcript::parse_session(&fx(&format!("otel/{S0}.jsonl"))).unwrap();
    let otel_env: Option<Value> = store
        .conn
        .query_row(
            "SELECT json FROM session_env WHERE session_id = ?",
            params![S0],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .and_then(|j| serde_json::from_str(&j).ok());
    let m = manifest::build(&manifest::Inputs {
        session: &parsed,
        config_dir: fx("manifest/config"),
        config_dir_basis: "test".into(),
        project_dir: Some(fx("manifest/project")),
        otel_env,
    })
    .unwrap();
    store
        .put_manifest(S0, m["manifest_hash"].as_str().unwrap(), &m.to_string())
        .unwrap();
    m
}

#[test]
fn manifest_lists_environment_and_diff_flags_exactly_the_toggled_plugin() {
    let mut s = store_all();
    let m = fixture_manifest(&mut s);
    // every enabled plugin with its version, hooks from all layers, MCP servers, skills, efforts
    assert_eq!(
        m["plugins"]["context-mode@context-mode"]["version"],
        "0.9.3"
    );
    assert_eq!(m["plugins"]["codex@openai-codex"]["enabled"], false);
    assert_eq!(m["plugins"]["codex@openai-codex"]["layer"], "project");
    assert_eq!(m["hooks"].as_array().unwrap().len(), 5);
    // settings `env` is never read, and a hook command that embeds a credential is kept only
    // as length + hash
    let text = m.to_string();
    assert!(!text.contains("HL_SECRET_SENTINEL_42"), "secret leaked");
    assert!(text.contains("session-banner.mjs") && text.contains("<redacted:len:"));
    // telemetry comes from the session's own OTel data, never from hl's process env
    assert_eq!(m["telemetry"]["observed"], true);
    assert_eq!(m["telemetry"]["events"]["api_request"], 1);
    assert_eq!(
        m["telemetry"]["resource"]["service.name"],
        serde_json::json!(["claude-code"])
    );
    assert_eq!(
        m["mcp_servers"]["config"],
        serde_json::json!(["local-notes", "playwright"])
    );
    assert!(m["skills"].as_array().unwrap().len() > 10);
    assert_eq!(m["agents"]["trellis-implement"]["effort"], "medium");
    assert_eq!(m["efforts"]["main"], "high");
    assert_eq!(m["trellis"]["version"], "0.5.2");
    // OTel saw 8 plugins loaded while config enables 2: recorded as a consistency flag
    let flag = |check: &str| -> Value {
        m["consistency"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["check"] == check)
            .cloned()
            .unwrap_or(Value::Null)
    };
    assert_eq!(flag("plugins_enabled_vs_otel_plugin_loaded")["otel"], 8);
    // the fixture's plugin dirs are not installed here, so the S0 session's 19 OTel hook
    // registrations are compared with the 5 config-file hooks and the gap is flagged
    assert_eq!(m["reconciliation"]["hooks"]["otel_registered"], 19);
    assert!(flag("hooks_config_vs_otel_hook_registered").is_object());

    let declared = fs::read_to_string(fx("manifest/declared.toml")).unwrap();
    assert_eq!(manifest::diff(&declared, &m).unwrap(), vec![]);
    let toggled = declared.replace(
        "\"context-mode@context-mode\" = true",
        "\"context-mode@context-mode\" = false",
    );
    assert_ne!(toggled, declared);
    let d = manifest::diff(&toggled, &m).unwrap();
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(d[0].key, "plugins.context-mode@context-mode");
    assert_eq!(
        (d[0].declared.as_str(), d[0].actual.as_str()),
        ("false", "true")
    );
    // an undeclared enabled plugin is a mismatch too
    let missing = declared.replace("\"brand-tools@local-marketplace\" = true\n", "");
    let d = manifest::diff(&missing, &m).unwrap();
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].declared, "<undeclared>");
}

#[test]
fn otel_api_request_joins_transcript_one_to_one() {
    let s = store_all();
    let row: (String, i64, i64, i64, i64, i64, i64, i64, i64, i64, String, String, f64) = s
        .conn
        .query_row(
            "SELECT request_key, source_mask, input, cache_read, cache_write_5m, cache_write_1h, output,
                    otel_input, otel_cache_read, otel_cache_creation, effort, query_source, agent_cost_usd
             FROM llm_requests WHERE session_id = ?",
            params![S0],
            |r| {
                Ok((
                    r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?,
                    r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?, r.get(12)?,
                ))
            },
        )
        .unwrap();
    assert!(row.0.starts_with("msg_"), "keyed on message.id");
    assert_eq!(row.1, 3, "both sources");
    assert_eq!(
        (row.2, row.3, row.4, row.5, row.6),
        (2, 8248, 0, 22665, 4),
        "transcript tokens with TTL split"
    );
    assert_eq!((row.7, row.8, row.9), (2, 8248, 22665), "OTel tokens equal");
    assert_eq!((row.10.as_str(), row.11.as_str()), ("high", "sdk"));
    assert!((row.12 - 0.1830576).abs() < 1e-9);
    let n = i64q(&s, "SELECT count(*) FROM llm_requests", &[]);
    assert_eq!(
        n, 1039,
        "no double counting: 322+202+297+217+1 transcript requests, the OTel one joined, none added"
    );
    let j = report::join(&s).unwrap();
    assert!(
        j.contains("joined 1:1 with transcript 1")
            && j.contains("otel-only 0")
            && j.contains("token mismatches among joined 0"),
        "{j}"
    );
}

#[test]
fn reingest_is_idempotent_and_order_independent() {
    let mut a = store_all();
    let first = a.dump().unwrap();
    ingest::cc(&mut a, &[fx("cc"), fx("otel")]).unwrap();
    ingest::otel_dir(&mut a, &fx("otel")).unwrap();
    ingest::trellis_tasks(&mut a, &fx("trellis/tasks"), Some("demo-repo")).unwrap();
    assert_eq!(first, a.dump().unwrap(), "re-ingest changed the store");

    let mut b = Store::open_in_memory().unwrap();
    ingest::otel_dir(&mut b, &fx("otel")).unwrap();
    ingest::cc(&mut b, &[fx("otel"), fx("cc")]).unwrap();
    ingest::trellis_tasks(&mut b, &fx("trellis/tasks"), Some("demo-repo")).unwrap();
    assert_eq!(first, b.dump().unwrap(), "ingest order changed the store");
}

#[test]
fn report_task_is_byte_identical_across_runs() {
    let prices = Prices::load(None).unwrap();
    let a = store_all();
    let b = store_all();
    for (_, task, ..) in FIXTURES {
        let r1 = report::task(&a, &prices, task).unwrap();
        let r2 = report::task(&a, &prices, task).unwrap();
        let r3 = report::task(&b, &prices, task).unwrap();
        assert_eq!(r1, r2);
        assert_eq!(r1, r3);
        assert!(r1.contains("TOTAL"));
    }
    let p1 = report::phase(&a, &prices, None).unwrap();
    assert_eq!(p1, report::phase(&b, &prices, None).unwrap());
    let c1 = report::compare(&a, &prices, FIXTURES[1].1, FIXTURES[2].1).unwrap();
    assert_eq!(
        c1,
        report::compare(&b, &prices, FIXTURES[1].1, FIXTURES[2].1).unwrap()
    );
}

#[test]
fn no_content_is_stored_by_default() {
    // the sentinel is planted in a user prompt, an assistant text block, a Bash tool input,
    // a toolUseResult and an attachment of the b8efc4f7 fixture (scripts/scrub_fixture.py)
    let raw = fs::read_to_string(fx("cc/b8efc4f7-b1a8-4902-a117-af35c612600c.jsonl")).unwrap();
    assert!(raw.matches(SENTINEL).count() >= 5, "sentinel not planted");

    // OTel copy with identity and prompt values replaced by sentinels
    let dir = tempfile::tempdir().unwrap();
    for f in ["v1_logs.ndjson", "v1_traces.ndjson"] {
        let t = fs::read_to_string(fx(&format!("otel/{f}"))).unwrap();
        assert!(t.contains("<pii>") && (f != "v1_logs.ndjson" || t.contains("<REDACTED>")));
        let t = t
            .replace("<pii>", "HL_SENTINEL_PII@example.invalid")
            .replace("<REDACTED>", "HL_SENTINEL_PROMPT");
        fs::write(dir.path().join(f), t).unwrap();
    }
    // live capture (all event types incl. assistant_response.response, tool spans)
    let live = tempfile::tempdir().unwrap();
    for f in ["v1_logs.ndjson", "v1_traces.ndjson"] {
        let t = fs::read_to_string(fx(&format!("live/otel/{f}"))).unwrap();
        assert!(t.contains("<pii>"));
        let t = t
            .replace("<pii>", "HL_SENTINEL_PII@example.invalid")
            .replace("<REDACTED>", "HL_SENTINEL_PROMPT");
        fs::write(live.path().join(f), t).unwrap();
    }
    let mut s = Store::open_in_memory().unwrap();
    ingest::trellis_tasks(&mut s, &fx("trellis/tasks"), None).unwrap();
    ingest::cc(&mut s, &[fx("cc"), fx("otel"), fx("live/cc")]).unwrap();
    ingest::otel_dir(&mut s, dir.path()).unwrap();
    ingest::otel_dir(&mut s, live.path()).unwrap();
    let m = fixture_manifest(&mut s); // config has account data with sentinels in .claude.json
    let mtext = m.to_string();

    for needle in [
        SENTINEL,
        "HL_SENTINEL_PII",
        "HL_SENTINEL_PROMPT",
        "HL_SENTINEL_ACCOUNT",
        "Authorization=secret",
        "user.email",
        "user.id",
        "user.account_uuid",
        "user.account_id",
        "organization.id",
        "<len:", // every free-text field of the fixtures is a <len:N> placeholder
    ] {
        assert_eq!(
            s.count_containing(needle).unwrap(),
            vec![],
            "{needle} stored"
        );
        assert!(!mtext.contains(needle), "{needle} in manifest");
    }
}

#[test]
fn duplicate_ids_across_files_keep_the_first_copy_and_are_counted() {
    // A resumed or forked session copies history into a new session file: the same
    // message.id, tool_use_id and subagent id appear in two sessions. A subagent file can
    // also repeat a main-thread message.id. Ingest must not abort on the primary keys.
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("sess-a.jsonl");
    let b = dir.path().join("sess-b.jsonl");
    let shared = [
        prompt("2026-10-05T09:00:00.000Z", "<len:5>"),
        asst("x1", "2026-10-05T09:00:01.000Z", bash("tb1", "<len:3>")),
        asst(
            "x2",
            "2026-10-05T09:00:02.000Z",
            agent_call("ta1", "trellis-implement"),
        ),
        agent_result("ta1", "dupagent", "2026-10-05T09:00:03.000Z"),
    ];
    write_lines(&a, &shared);
    let mut bl = shared.to_vec();
    bl.push(asst(
        "y1",
        "2026-10-05T10:00:00.000Z",
        bash("tb2", "<len:3>"),
    ));
    write_lines(&b, &bl);
    for sess in ["sess-a", "sess-b"] {
        let sub = dir.path().join(format!("{sess}/subagents"));
        // the subagent file repeats the main thread's msg_x1 once
        write_lines(
            &sub.join("agent-dupagent.jsonl"),
            &[
                asst(
                    "sub1",
                    "2026-10-05T09:00:04.000Z",
                    serde_json::json!([{"type":"text","text":"x"}]),
                ),
                asst(
                    "x1",
                    "2026-10-05T09:00:01.000Z",
                    serde_json::json!([{"type":"text","text":"x"}]),
                ),
            ],
        );
        fs::write(
            sub.join("agent-dupagent.meta.json"),
            serde_json::json!({"agentType":"trellis-implement","toolUseId":"ta1","spawnDepth":1})
                .to_string(),
        )
        .unwrap();
    }
    let mut s = Store::open_in_memory().unwrap();
    let sum = ingest::cc(&mut s, &[dir.path().to_path_buf()]).unwrap();
    assert_eq!(sum.sessions, 2);
    // sess-a keeps x1, x2, sub1 (its subagent's copy of x1 is dropped); sess-b adds only y1
    assert_eq!(i64q(&s, "SELECT count(*) FROM cc_requests", &[]), 4);
    assert_eq!(
        i64q(
            &s,
            "SELECT count(*) FROM cc_requests WHERE session_id = 'sess-b'",
            &[]
        ),
        1
    );
    assert_eq!(sum.requests, 4);
    let dups: Vec<(String, String, String, String)> = s
        .conn
        .prepare("SELECT session_id, kind, key, kept_in FROM ingest_duplicates ORDER BY ALL")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let d = |s: &str, k: &str, key: &str, kept: &str| {
        (
            s.to_string(),
            k.to_string(),
            key.to_string(),
            kept.to_string(),
        )
    };
    assert_eq!(
        dups,
        vec![
            d("sess-a", "request", "msg_x1", "agent:sess-a"),
            d("sess-b", "agent", "dupagent", "session:sess-a"),
            d("sess-b", "request", "msg_sub1", "session:sess-a"),
            d("sess-b", "request", "msg_x1", "agent:sess-b"),
            d("sess-b", "request", "msg_x1", "session:sess-a"),
            d("sess-b", "request", "msg_x2", "session:sess-a"),
            d("sess-b", "tool_call", "ta1", "session:sess-a"),
            d("sess-b", "tool_call", "tb1", "session:sess-a"),
        ]
    );
    assert_eq!(sum.duplicates, dups.len());
    // sess-b's copied dispatch marker does not move the dispatch away from sess-a, which
    // owns the tool call: the per-session outcome stays with sess-a only
    let so: Vec<(String, i64)> = s
        .conn
        .prepare(
            "SELECT session_id, implement_runs FROM session_outcomes WHERE task_id = '10-05-demo' ORDER BY ALL",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(so, vec![("sess-a".to_string(), 1)]);
    // re-ingest is idempotent: the same rows are kept and the same duplicates recorded
    let before = s.dump().unwrap();
    ingest::cc(&mut s, &[dir.path().to_path_buf()]).unwrap();
    assert_eq!(s.dump().unwrap(), before);
    assert!(report::coverage(&s, None)
        .unwrap()
        .contains("sess-b  request    4"));
}

/// One session running a task: implement, then check, then a closing main-thread request.
fn write_run(dir: &Path, sid: &str, hour: u32) {
    let ts = |m: u32| format!("2026-10-05T{hour:02}:{m:02}:00.000Z");
    let main = dir.join(format!("{sid}.jsonl"));
    let t_impl = format!("{sid}-ti");
    let t_check = format!("{sid}-tc");
    let (a_impl, a_check) = (format!("{sid}impl"), format!("{sid}chk"));
    write_lines(
        &main,
        &[
            prompt(&ts(0), "<len:20>"),
            serde_json::json!({"type":"attachment","timestamp":ts(0),"attachment":{"type":"hook_additional_context","hookEvent":"UserPromptSubmit","content":["<workflow-state>\nTask: demo (in_progress)\n</workflow-state>"]}}),
            asst(
                &format!("{sid}m1"),
                &ts(1),
                agent_call(&t_impl, "trellis-implement"),
            ),
            agent_result(&t_impl, &a_impl, &ts(2)),
            asst(
                &format!("{sid}m2"),
                &ts(10),
                agent_call(&t_check, "trellis-check"),
            ),
            agent_result(&t_check, &a_check, &ts(11)),
            asst(
                &format!("{sid}m3"),
                &ts(20),
                serde_json::json!([{"type":"text","text":"x"}]),
            ),
        ],
    );
    for (aid, tid, st, m) in [
        (&a_impl, &t_impl, "trellis-implement", 3),
        (&a_check, &t_check, "trellis-check", 12),
    ] {
        let sub = dir.join(format!("{sid}/subagents"));
        write_lines(
            &sub.join(format!("agent-{aid}.jsonl")),
            &[asst(
                &format!("s{aid}"),
                &ts(m),
                serde_json::json!([{"type":"text","text":"x"}]),
            )],
        );
        fs::write(
            sub.join(format!("agent-{aid}.meta.json")),
            serde_json::json!({"agentType":st,"toolUseId":tid,"spawnDepth":1}).to_string(),
        )
        .unwrap();
    }
}

/// OTLP logs document for one session with bench resource attributes.
fn bench_otel(sid: &str, run_id: &str, variant: &str) -> String {
    let kv = |k: &str, v: &str| serde_json::json!({"key":k,"value":{"stringValue":v}});
    serde_json::json!({"resourceLogs":[{"resource":{"attributes":[
            kv("service.name","claude-code"), kv("service.version","2.1.290"),
            kv("bench.run_id",run_id), kv("bench.variant",variant),
            kv("host.name","secret-host"), kv("user.email","HL_SENTINEL_USER@example.invalid")]},
        "scopeLogs":[{"logRecords":[{"attributes":[
            kv("event.name","api_request"), kv("session.id",sid), kv("request_id",&format!("req_{sid}m1")),
            {"key":"input_tokens","value":{"intValue":"1"}}]},
          {"attributes":[kv("event.name","hook_registered"), kv("session.id",sid),
            kv("hook_event","SessionStart"), kv("hook_type","command"), kv("hook_source","userSettings")]}]}]}]})
    .to_string()
}

#[test]
fn reruns_of_one_task_are_phased_per_session() {
    // Two controlled reruns of one frozen task in two sessions (bench smoke, 2026-10-05):
    // the later run's implement comes after the earlier run's check, but it is still
    // `implement` (not rework), because dispatch order is per session.
    let dir = tempfile::tempdir().unwrap();
    write_run(dir.path(), "runa", 9);
    write_run(dir.path(), "runb", 10);
    let otel = dir.path().join("otel");
    fs::create_dir_all(&otel).unwrap();
    fs::write(
        otel.join("v1_logs.ndjson"),
        bench_otel("runa", "base-1", "baseline")
            + "\n"
            + &bench_otel("runb", "high-1", "impl-high")
            + "\n",
    )
    .unwrap();
    let mut s = Store::open_in_memory().unwrap();
    ingest::cc(&mut s, &[dir.path().to_path_buf()]).unwrap();
    ingest::otel_dir(&mut s, &otel).unwrap();
    let phase = |key: &str| -> String {
        s.conn
            .query_row(
                "SELECT phase FROM attributions WHERE request_key = ?",
                params![key],
                |r| r.get(0),
            )
            .unwrap()
    };
    for sid in ["runa", "runb"] {
        assert_eq!(phase(&format!("msg_s{sid}impl")), "implement", "{sid}");
        assert_eq!(phase(&format!("msg_s{sid}chk")), "check", "{sid}");
        // before this session's own check: orchestration, even though the other run's
        // check is earlier (runb) or later (runa) in wall time
        assert_eq!(phase(&format!("msg_{sid}m2")), "orchestration", "{sid}");
        assert_eq!(phase(&format!("msg_{sid}m3")), "finish", "{sid}");
    }
    let per: Vec<(String, i64, i64, i64, i64)> = s
        .conn
        .prepare("SELECT session_id, implement_runs, check_runs, rework_rounds, requests FROM session_outcomes WHERE task_id = '10-05-demo' ORDER BY 1")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        per,
        vec![("runa".into(), 1, 1, 0, 5), ("runb".into(), 1, 1, 0, 5)]
    );
    // the task-level outcome is an explicit aggregate over both sessions
    let agg: (i64, i64, i64, i64) = s
        .conn
        .query_row(
            "SELECT implement_runs, check_runs, rework_rounds, sessions FROM outcomes WHERE task_id = '10-05-demo'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(agg, (2, 2, 0, 2));
    let p = Prices::load(None).unwrap();
    let rep = report::task(&s, &p, "10-05-demo").unwrap();
    assert!(rep.contains("sessions           2"));
    // per-session task spend adds up to the task total
    let num_after = |line: &str, key: &str| -> f64 {
        let i = line.find(key).unwrap() + key.len();
        line[i..]
            .split_whitespace()
            .next()
            .unwrap()
            .trim_end_matches('*')
            .parse()
            .unwrap()
    };
    let per_session: f64 = rep
        .lines()
        .filter(|l| l.starts_with("  session ") && l.contains("usd_incl_advisor"))
        .map(|l| num_after(l, "usd_incl_advisor "))
        .sum();
    let total_line = rep
        .lines()
        .find(|l| l.starts_with("TOTAL") && l.contains("requests"))
        .unwrap();
    let total: f64 = total_line
        .split_whitespace()
        .last()
        .unwrap()
        .trim_end_matches('*')
        .parse()
        .unwrap();
    assert!(
        total > 0.0 && (per_session - total).abs() < 1e-3,
        "{per_session} vs {total}"
    );
    // bench labels come from OTel resource attributes; other resource keys are not kept
    let bench: Vec<(String, String, String)> = s
        .conn
        .prepare("SELECT session_id, run_id, variant FROM session_bench ORDER BY 1")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        bench,
        vec![
            ("runa".into(), "base-1".into(), "baseline".into()),
            ("runb".into(), "high-1".into(), "impl-high".into())
        ]
    );
    assert!(s.count_containing("secret-host").unwrap().is_empty());
    assert!(s.count_containing("HL_SENTINEL_USER").unwrap().is_empty());
    let j: Value = serde_json::from_str(&report::runs(&s, &p, true).unwrap()).unwrap();
    let runs = j["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[1]["run_id"], "high-1");
    assert_eq!(runs[1]["variant"], "impl-high");
    assert_eq!(runs[1]["task"], "10-05-demo");
    assert_eq!(runs[1]["rework_rounds"], 0);
    assert_eq!(runs[1]["phases"]["implement"]["requests"], 1);
    assert_eq!(runs[1]["requests"]["requests"], 5);
    assert_eq!(
        report::runs(&s, &p, true).unwrap(),
        report::runs(&s, &p, true).unwrap()
    );
}

#[test]
fn planning_needs_an_anchor_restart_is_not_planning_and_archive_needs_finish_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let step =
        |n: &str| format!("python3 ./.trellis/scripts/get_context.py --mode phase --step {n}");
    let task = |v: &str| format!("python3 ./.trellis/scripts/task.py {v}");
    let skill = |id: &str, name: &str| serde_json::json!([{"type":"tool_use","id":id,"name":"Skill","input":{"skill":name}}]);
    let no_task = |ts: &str| serde_json::json!({"type":"attachment","timestamp":ts,"attachment":{"type":"hook_additional_context","hookEvent":"UserPromptSubmit","content":["<workflow-state>\nStatus: no_task\n</workflow-state>"]}});
    // (5) planning lookahead before `task.py create` is bounded by its anchor
    write_lines(
        &dir.path().join("sess-plan.jsonl"),
        &[
            prompt("2026-10-05T01:00:00.000Z", "<len:9>"),
            asst("q0", "2026-10-05T01:00:01.000Z", bash("c0", "<len:9>")),
            prompt("2026-10-05T02:00:00.000Z", "<len:9>"),
            asst(
                "q1",
                "2026-10-05T02:00:01.000Z",
                skill("c1", "trellis-brainstorm"),
            ),
            prompt("2026-10-05T03:00:00.000Z", "<len:9>"),
            asst("q2", "2026-10-05T03:00:01.000Z", bash("c2", "<len:9>")),
            prompt("2026-10-05T04:00:00.000Z", "<len:9>"),
            asst("q3", "2026-10-05T04:00:01.000Z", bash("c3", "<len:9>")),
            prompt("2026-10-05T05:00:00.000Z", "<len:9>"),
            asst(
                "q4",
                "2026-10-05T05:00:01.000Z",
                bash("c4", &task("create 'x' --slug beta")),
            ),
        ],
    );
    // a create with no planning evidence: only its own turn and the user turn immediately
    // before it (the consent exchange) are planning
    write_lines(
        &dir.path().join("sess-plan2.jsonl"),
        &[
            prompt("2026-10-05T06:00:00.000Z", "<len:9>"),
            asst("u1", "2026-10-05T06:00:01.000Z", bash("c5", "<len:9>")),
            prompt("2026-10-05T07:00:00.000Z", "<len:9>"),
            asst("u2", "2026-10-05T07:00:01.000Z", bash("c6", "<len:9>")),
            serde_json::json!({"type":"user","timestamp":"2026-10-05T07:30:00.000Z","message":{"role":"user","content":"<task-notification><task-id>zz</task-id><status>completed</status></task-notification>"}}),
            asst("u3", "2026-10-05T07:30:01.000Z", bash("c7", "<len:9>")),
            prompt("2026-10-05T08:00:00.000Z", "<len:9>"),
            asst(
                "u4",
                "2026-10-05T08:00:01.000Z",
                bash("c8", &task("create 'y' --slug gamma")),
            ),
        ],
    );
    // (2) a rerun re-starts a task that is already in progress: the hook shows no_task,
    // and the turn runs step 2.1 before `task.py start`
    write_lines(
        &dir.path().join("sess-rerun.jsonl"),
        &[
            no_task("2026-10-05T09:00:00.000Z"),
            prompt(
                "2026-10-05T09:00:00.100Z",
                "<command-message>trellis:continue</command-message>\n<command-name>/trellis:continue</command-name>",
            ),
            asst("r1", "2026-10-05T09:00:01.000Z", bash("d1", &step("2.1"))),
            asst("r2", "2026-10-05T09:00:02.000Z", bash("d2", &task("start 10-05-calc"))),
            asst("r3", "2026-10-05T09:00:03.000Z", bash("d3", "<len:9>")),
        ],
    );
    // the same rerun when the continue command names its task (`/trellis:continue <task>`):
    // explicit evidence, so the turn is orchestration of that task from its start
    let cont = |args: &str| {
        format!("<command-message>trellis:continue</command-message>\n<command-name>/trellis:continue</command-name>\n<command-args>{args}</command-args>")
    };
    write_lines(
        &dir.path().join("sess-rerun2.jsonl"),
        &[
            no_task("2026-10-05T09:30:00.000Z"),
            prompt("2026-10-05T09:30:00.100Z", &cont("10-05-calc <len:40>")),
            asst("k1", "2026-10-05T09:30:01.000Z", bash("g1", "<len:9>")),
            asst("k2", "2026-10-05T09:30:02.000Z", bash("g2", &step("2.1"))),
            asst(
                "k3",
                "2026-10-05T09:30:03.000Z",
                bash("g3", &task("start 10-05-calc")),
            ),
            asst("k4", "2026-10-05T09:30:04.000Z", bash("g4", "<len:9>")),
        ],
    );
    // first workflow marker is an implement dispatch for the named task
    write_lines(
        &dir.path().join("sess-rerun3.jsonl"),
        &[
            no_task("2026-10-05T09:40:00.000Z"),
            prompt(
                "2026-10-05T09:40:00.100Z",
                &cont(".trellis/tasks/10-05-calc"),
            ),
            asst("k5", "2026-10-05T09:40:01.000Z", bash("g5", "<len:9>")),
            asst(
                "k6",
                "2026-10-05T09:40:02.000Z",
                serde_json::json!([{"type":"tool_use","id":"g6","name":"Agent",
                    "input":{"subagent_type":"trellis-implement","prompt":"Active task: .trellis/tasks/10-05-calc\n<len:10>"}}]),
            ),
        ],
    );
    // a continue turn naming the task but starting with a 1.x step has not resumed
    // execution: no continue_2x
    write_lines(
        &dir.path().join("sess-rerun4.jsonl"),
        &[
            no_task("2026-10-05T09:50:00.000Z"),
            prompt("2026-10-05T09:50:00.100Z", &cont("10-05-calc")),
            asst("k7", "2026-10-05T09:50:01.000Z", bash("g7", &step("1.3"))),
        ],
    );
    // a resumed continue turn that reaches finish evidence (step 3.x) and archives: the
    // finish evidence wins over continue_2x after it
    write_lines(
        &dir.path().join("sess-rerun5.jsonl"),
        &[
            no_task("2026-10-05T09:55:00.000Z"),
            prompt("2026-10-05T09:55:00.100Z", &cont("10-05-calc")),
            asst("k8", "2026-10-05T09:55:01.000Z", bash("g8", &step("2.2"))),
            asst("k9", "2026-10-05T09:55:02.000Z", bash("g9", &step("3.4"))),
            asst("k10", "2026-10-05T09:55:03.000Z", bash("g10", "<len:9>")),
            asst(
                "k11",
                "2026-10-05T09:55:04.000Z",
                bash("g11", &task("archive 10-05-calc")),
            ),
        ],
    );
    // a normal start: step 1.4 (review gate) in the turn before the user's go-ahead
    write_lines(
        &dir.path().join("sess-start.jsonl"),
        &[
            prompt("2026-10-05T10:00:00.000Z", "<len:9>"),
            asst("s0", "2026-10-05T10:00:01.000Z", bash("e0", "<len:9>")),
            prompt("2026-10-05T10:10:00.000Z", "<len:9>"),
            asst("s1", "2026-10-05T10:10:01.000Z", bash("e1", &step("1.4"))),
            prompt("2026-10-05T10:20:00.000Z", "<len:9>"),
            asst(
                "s2",
                "2026-10-05T10:20:01.000Z",
                bash("e2", &task("start 10-05-delta")),
            ),
        ],
    );
    // (4) an archive in a turn with no finish marker: the command itself is the anchor
    write_lines(
        &dir.path().join("sess-arch.jsonl"),
        &[
            prompt("2026-10-05T11:00:00.000Z", "<len:9>"),
            asst("w1", "2026-10-05T11:00:01.000Z", bash("f1", "<len:9>")),
            asst(
                "w2",
                "2026-10-05T11:00:02.000Z",
                bash("f2", &task("archive 10-05-eps")),
            ),
            asst("w3", "2026-10-05T11:00:03.000Z", bash("f3", "<len:9>")),
        ],
    );
    let mut s = Store::open_in_memory().unwrap();
    ingest::cc(&mut s, &[dir.path().to_path_buf()]).unwrap();
    let at = |key: &str| -> (String, String, Option<String>, Option<String>) {
        s.conn
            .query_row(
                "SELECT phase, evidence, reason, task_id FROM attributions WHERE request_key = ?",
                params![format!("msg_{key}")],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
    };
    let un = |reason: &str| {
        (
            "unattributed".to_string(),
            "none".to_string(),
            Some(reason.to_string()),
            None,
        )
    };
    let pl = |ev: &str, t: &str| {
        (
            "planning".to_string(),
            ev.to_string(),
            None,
            Some(t.to_string()),
        )
    };
    assert_eq!(at("q0"), un("before_planning_evidence"));
    assert_eq!(at("q1"), pl("before_create+planning_evidence", "beta"));
    assert_eq!(at("q2"), pl("before_create+planning_evidence", "beta"));
    assert_eq!(at("q3"), pl("before_create+consent_turn", "beta"));
    assert_eq!(at("q4"), pl("before_create", "beta"));
    assert_eq!(at("u1"), un("before_planning_evidence"));
    // the consent turn is the user turn before the create's turn; the notification turn
    // between them stays in the window
    assert_eq!(at("u2"), pl("before_create+consent_turn", "gamma"));
    assert_eq!(at("u3"), pl("before_create+consent_turn", "gamma"));
    assert_eq!(at("u4"), pl("before_create", "gamma"));
    for k in ["r1", "r2"] {
        assert_eq!(at(k), un("before_start_no_planning_evidence"), "{k}");
    }
    assert_eq!(at("r3").0, "orchestration");
    let c2x = (
        "orchestration".to_string(),
        "continue_2x".to_string(),
        None,
        Some("10-05-calc".to_string()),
    );
    for k in ["k1", "k2", "k3", "k5"] {
        assert_eq!(at(k), c2x, "{k}");
    }
    // after the start the task is current: plain orchestration from the state machine
    assert_eq!(at("k4").1, "state:in_progress");
    assert_eq!(at("k7"), un("no_active_task"));
    // k9 issues step 3.4, so it precedes the finish anchor
    for k in ["k8", "k9"] {
        assert_eq!(at(k), c2x, "{k}");
    }
    for k in ["k10", "k11"] {
        assert_eq!(
            at(k),
            (
                "finish".to_string(),
                "finish_turn+before_archive".to_string(),
                None,
                Some("10-05-calc".to_string())
            ),
            "{k}"
        );
    }
    assert_eq!(at("s0"), un("before_start_no_planning_evidence"));
    for k in ["s1", "s2"] {
        assert_eq!(
            at(k),
            pl("before_start+planning_evidence", "10-05-delta"),
            "{k}"
        );
    }
    for k in ["w1", "w2"] {
        assert_eq!(at(k), un("before_archive_no_finish_evidence"), "{k}");
    }
    assert_eq!(
        at("w3"),
        (
            "finish".into(),
            "after_task_finish".into(),
            None,
            Some("10-05-eps".into())
        )
    );
}

#[test]
fn manifest_names_plugin_hooks_and_mcp_servers_and_reconciles_with_otel() {
    let cfg = tempfile::tempdir().unwrap();
    let c = cfg.path();
    let w = |p: &str, v: Value| {
        let p = c.join(p);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, v.to_string()).unwrap();
    };
    let cmd = |x: &str| serde_json::json!({"type":"command","command":x});
    w(
        "settings.json",
        serde_json::json!({"enabledPlugins": {"alpha@mkt": true, "beta@mkt": true, "off@mkt": false},
            "hooks": {"SessionStart": [{"hooks": [cmd("node user.mjs")]}]}}),
    );
    // alpha: user record whose installPath is dead (copied from another config dir), so the
    // config's own cache is used; a project-scoped record for another project is ignored.
    // beta: installPath exists.
    let beta_dir = c.join("elsewhere/beta/2.0.0");
    w(
        "plugins/installed_plugins.json",
        serde_json::json!({"version": 2, "plugins": {
            "alpha@mkt": [
                {"scope": "project", "projectPath": "/other/project", "installPath": "/nope/a/0.9", "version": "0.9.0"},
                {"scope": "user", "installPath": "/nope/alpha/1.0.0", "version": "1.0.0"}],
            "beta@mkt": [{"scope": "user", "installPath": beta_dir.display().to_string(), "version": "2.0.0"}],
            "off@mkt": [{"scope": "user", "installPath": "/nope/off", "version": "1"}]}}),
    );
    // alpha: hooks/hooks.json (PreToolUse x2, Stop) plus an inline MCP server in plugin.json
    w(
        "plugins/cache/mkt/alpha/1.0.0/hooks/hooks.json",
        serde_json::json!({"hooks": {
            "PreToolUse": [{"matcher": "Bash", "hooks": [cmd("node pre.mjs")]}, {"matcher": "Read", "hooks": [cmd("node pre.mjs")]}],
            "Stop": [{"hooks": [cmd("API_TOKEN=HL_SECRET_SENTINEL_42 node stop.mjs")]}]}}),
    );
    w(
        "plugins/cache/mkt/alpha/1.0.0/.claude-plugin/plugin.json",
        serde_json::json!({"name": "alpha", "hooks": "./hooks/hooks.json", "mcpServers": {"alpha-db": {"command": "x", "args": ["--token", "HL_SECRET_SENTINEL_43"],
            "env": {"DB_PASSWORD": "HL_SECRET_SENTINEL_44"}}}}),
    );
    // beta: hooks from a path declared in plugin.json, MCP from a flat .mcp.json
    w(
        "elsewhere/beta/2.0.0/.claude-plugin/plugin.json",
        serde_json::json!({"name": "beta", "hooks": "./cfg/h.json"}),
    );
    w(
        "elsewhere/beta/2.0.0/cfg/h.json",
        serde_json::json!({"hooks": {"SessionStart": [{"hooks": [cmd("node b.mjs")]}]}}),
    );
    w(
        "elsewhere/beta/2.0.0/.mcp.json",
        serde_json::json!({"beta-api": {"type": "http", "url": "https://u:HL_SECRET_SENTINEL_45@h/mcp",
            "headers": {"Authorization": "Bearer HL_SECRET_SENTINEL_46"}}}),
    );
    let hook = |src: &str, ev: &str, hash: Option<&str>, n: i64| {
        let mut v = serde_json::json!({"hook_event": ev, "hook_type": "command", "hook_source": src, "count": n});
        if let Some(h) = hash {
            v["plugin_id_hash"] = serde_json::json!(h);
        }
        v
    };
    let otel_env = serde_json::json!({
        "cli_version": ["2.1.290"],
        "plugins_loaded": [],
        "hooks_registered": [
            hook("userSettings", "SessionStart", None, 1),
            hook("pluginHook", "PreToolUse", Some("aaaa"), 2),
            hook("pluginHook", "Stop", Some("aaaa"), 1),
            hook("pluginHook", "SessionStart", Some("bbbb"), 1),
            // registered by something not in any config file
            hook("pluginHook", "SessionEnd", Some("cccc"), 1),
        ],
        "mcp_connections": [
            {"status": "connected", "server_scope": "dynamic", "is_plugin": true, "count": 2},
            {"status": "disconnected", "server_scope": "dynamic", "is_plugin": true, "count": 2},
            {"status": "connected", "server_scope": "claudeai", "is_plugin": false, "count": 3}
        ],
    });
    let parsed = transcript::parse_session(&fx(&format!("otel/{S0}.jsonl"))).unwrap();
    let m = manifest::build(&manifest::Inputs {
        session: &parsed,
        config_dir: c.to_path_buf(),
        config_dir_basis: "test".into(),
        project_dir: Some(c.join("no-project")),
        otel_env: Some(otel_env),
    })
    .unwrap();
    let a = &m["plugins"]["alpha@mkt"];
    assert_eq!(a["version"], "1.0.0");
    assert_eq!(a["install_dir_basis"], "config cache (installPath missing)");
    assert_eq!(a["hooks"], 3); // hooks.json referenced twice is read once
    assert_eq!(a["mcp_servers"], serde_json::json!(["alpha-db"]));
    let b = &m["plugins"]["beta@mkt"];
    assert_eq!(b["install_dir_basis"], "installPath");
    assert_eq!(
        (b["hooks"].clone(), b["mcp_servers"].clone()),
        (serde_json::json!(1), serde_json::json!(["beta-api"]))
    );
    assert!(m["plugins"]["off@mkt"].get("hooks").is_none());
    let layers: Vec<&str> = m["hooks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["layer"].as_str().unwrap())
        .collect();
    assert_eq!(
        layers.iter().filter(|l| **l == "plugin:alpha@mkt").count(),
        3
    );
    // plugin hook commands go through the secret rule; MCP configs give names only
    // (args, env, url and headers are never read into the manifest)
    for n in 42..=46 {
        assert!(
            !m.to_string().contains(&format!("HL_SECRET_SENTINEL_{n}")),
            "{n}"
        );
    }
    let r = &m["reconciliation"]["hooks"];
    assert_eq!(
        (r["otel_registered"].clone(), r["explained"].clone()),
        (serde_json::json!(6), serde_json::json!(5))
    );
    assert_eq!(
        r["otel_unexplained"],
        serde_json::json!([{"source": "pluginHook", "event": "SessionEnd", "count": 1}])
    );
    let byhash: Vec<(String, Value)> = r["plugins_by_hash"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| {
            (
                x["plugin_id_hash"].as_str().unwrap().to_string(),
                x["plugin"].clone(),
            )
        })
        .collect();
    assert_eq!(
        byhash,
        vec![
            ("aaaa".into(), serde_json::json!("alpha@mkt")),
            ("bbbb".into(), serde_json::json!("beta@mkt")),
            ("cccc".into(), Value::Null),
        ]
    );
    let mcp = &m["reconciliation"]["mcp"]["by_scope"];
    assert!(mcp
        .as_array()
        .unwrap()
        .contains(&serde_json::json!({"scope": "plugin", "config": 2, "otel_connected": 2})));
    let checks: Vec<&str> = m["consistency"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["check"].as_str().unwrap())
        .collect();
    assert!(checks.contains(&"hooks_config_vs_otel_hook_registered"));
    assert!(!checks.contains(&"mcp_config_vs_otel_connected"));
    // three claude.ai connectors connected; the S0 transcript names two of them
    assert_eq!(
        m["reconciliation"]["mcp"]["claudeai_named_in_transcript"],
        serde_json::json!(["claude.ai Claude Docs", "claude.ai DemoRepo"])
    );
    assert_eq!(m["reconciliation"]["mcp"]["claudeai_unnamed"], 1);
}

#[test]
fn manifest_survives_missing_and_malformed_plugin_files() {
    let cfg = tempfile::tempdir().unwrap();
    let c = cfg.path();
    let w = |p: &str, s: &str| {
        let p = c.join(p);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    };
    w(
        "settings.json",
        r#"{"enabledPlugins": {"bad@m": true, "gone@m": true, "norec@m": true, "odd@m": true}}"#,
    );
    w(
        "plugins/installed_plugins.json",
        r#"{"plugins": {"bad@m": [{"scope": "user", "version": "1"}],
            "gone@m": [{"scope": "user", "installPath": "/nope/gone", "version": "2"}],
            "odd@m": {"not": "an array"}}}"#,
    );
    // bad: truncated hooks.json and .mcp.json, plugin.json with wrong value types
    w(
        "plugins/cache/m/bad/1/hooks/hooks.json",
        r#"{"hooks": {"Stop": ["#,
    );
    w("plugins/cache/m/bad/1/.mcp.json", "[1, 2");
    w(
        "plugins/cache/m/bad/1/.claude-plugin/plugin.json",
        r#"{"hooks": 7, "mcpServers": ["./missing.json", 3]}"#,
    );
    let parsed = transcript::parse_session(&fx(&format!("otel/{S0}.jsonl"))).unwrap();
    for otel_env in [
        None,
        Some(serde_json::json!([])),
        Some(
            serde_json::json!({"hooks_registered": "x", "mcp_connections": [1, null], "plugins_loaded": {}}),
        ),
    ] {
        let m = manifest::build(&manifest::Inputs {
            session: &parsed,
            config_dir: c.to_path_buf(),
            config_dir_basis: "test".into(),
            project_dir: Some(c.join("no-project")),
            otel_env,
        })
        .unwrap();
        let p = &m["plugins"];
        assert_eq!(p["bad@m"]["hooks"], 0);
        assert_eq!(p["bad@m"]["mcp_servers"], serde_json::json!([]));
        for id in ["gone@m", "norec@m", "odd@m"] {
            assert_eq!(p[id]["install_dir"], Value::Null, "{id}");
            assert_eq!(
                p[id]["install_dir_basis"], "not found (installPath and config cache missing)",
                "{id}"
            );
        }
    }
}

#[test]
fn bench_declared_config_dir_and_setting_sources_drive_the_manifest() {
    // agent-harness-bench runs with an isolated config dir and `--setting-sources
    // project,local`, and declares both as OTel resource attributes. The transcript sits
    // under the daily config, so only the declaration shows which layers were active.
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let w = |p: &Path, v: Value| {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, v.to_string()).unwrap();
    };
    let cmd = |x: &str| serde_json::json!({"type":"command","command":x});
    // both config dirs enable a plugin with hooks; neither may be used (user layer excluded)
    for d in ["daily", "isolated"] {
        w(
            &t.join(d).join("settings.json"),
            serde_json::json!({"enabledPlugins": {"alpha@mkt": true},
                "hooks": {"SessionStart": [{"hooks": [cmd("node user.mjs")]}]}}),
        );
        w(
            &t.join(d).join("plugins/installed_plugins.json"),
            serde_json::json!({"plugins": {"alpha@mkt": [{"scope": "user", "installPath": "/nope", "version": "1.0.0"}]}}),
        );
        w(
            &t.join(d)
                .join("plugins/cache/mkt/alpha/1.0.0/hooks/hooks.json"),
            serde_json::json!({"hooks": {"Stop": [{"hooks": [cmd("node stop.mjs")]}]}}),
        );
    }
    let project = t.join("worktree");
    w(
        &project.join(".claude/settings.json"),
        serde_json::json!({"hooks": {
            "SessionStart": [{"hooks": [cmd("python3 .claude/hooks/session-start.py")]}],
            "PreToolUse": [{"matcher": "Bash", "hooks": [cmd("python3 .claude/hooks/guard.py")]}]}}),
    );
    // the session's OTel: bench resource attributes and the hooks it registered
    let kv = |k: &str, v: &str| serde_json::json!({"key":k,"value":{"stringValue":v}});
    let sid = S0;
    let reg = |ev: &str| {
        serde_json::json!({"attributes":[kv("event.name","hook_registered"), kv("session.id",sid),
            kv("hook_event",ev), kv("hook_type","command"), kv("hook_source","projectSettings")]})
    };
    let isolated = t.join("isolated").display().to_string();
    let doc = serde_json::json!({"resourceLogs":[{"resource":{"attributes":[
            kv("service.name","claude-code"), kv("bench.run_id","r1"), kv("bench.variant","v"),
            kv("bench.setting_sources","project,local"), kv("bench.config_dir",&isolated),
            kv("bench.isolated","true")]},
        "scopeLogs":[{"logRecords":[reg("SessionStart"), reg("PreToolUse")]}]}]});
    let otel = t.join("otel");
    fs::create_dir_all(&otel).unwrap();
    fs::write(otel.join("v1_logs.ndjson"), doc.to_string() + "\n").unwrap();
    let mut s = Store::open_in_memory().unwrap();
    ingest::otel_dir(&mut s, &otel).unwrap();
    let otel_env: Value = serde_json::from_str(
        &s.conn
            .query_row(
                "SELECT json FROM session_env WHERE session_id = ?",
                params![sid],
                |r| r.get::<_, String>(0),
            )
            .unwrap(),
    )
    .unwrap();
    // the three bench attributes are kept (allow-listed)
    for k in [
        "bench.setting_sources",
        "bench.config_dir",
        "bench.isolated",
    ] {
        assert!(otel_env["resource"][k].is_array(), "{k}");
    }
    let parsed = transcript::parse_session(&fx(&format!("otel/{S0}.jsonl"))).unwrap();
    let m = manifest::build(&manifest::Inputs {
        session: &parsed,
        config_dir: t.join("daily"),
        config_dir_basis: "transcript path".into(),
        project_dir: Some(project),
        otel_env: Some(otel_env),
    })
    .unwrap();
    assert_eq!(m["settings"]["config_dir"], isolated.as_str());
    assert_eq!(m["settings"]["config_dir_basis"], "bench_declared");
    assert_eq!(
        m["settings"]["setting_sources"],
        serde_json::json!(["project", "local"])
    );
    assert_eq!(m["settings"]["bench_isolated"], "true");
    let layers: Vec<&str> = m["settings"]["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["layer"].as_str().unwrap())
        .collect();
    assert_eq!(layers, ["project", "local"]);
    // no user layer, so no plugins and no plugin hooks; project hooks only
    assert_eq!(m["plugins"], serde_json::json!({}));
    let hl: Vec<&str> = m["hooks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["layer"].as_str().unwrap())
        .collect();
    assert_eq!(hl, ["project", "project"]);
    let r = &m["reconciliation"]["hooks"];
    assert_eq!(
        (r["otel_registered"].clone(), r["explained"].clone()),
        (serde_json::json!(2), serde_json::json!(2))
    );
    let checks: Vec<&str> = m["consistency"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["check"].as_str().unwrap())
        .collect();
    assert!(
        !checks.contains(&"hooks_config_vs_otel_hook_registered"),
        "{checks:?}"
    );
}

#[test]
fn shell_variable_task_refs_resolve_only_from_literal_assignments() {
    let dir = tempfile::tempdir().unwrap();
    let task = |v: &str| format!("python3 ./.trellis/scripts/task.py {v}");
    let state = |ts: &str, body: &str| serde_json::json!({"type":"attachment","timestamp":ts,"attachment":{"type":"hook_additional_context","hookEvent":"UserPromptSubmit","content":[format!("<workflow-state>\n{body}\n</workflow-state>")]}});
    let step34 = "python3 ./.trellis/scripts/get_context.py --mode phase --step 3.4";
    write_lines(
        &dir.path().join("sess-vars.jsonl"),
        &[
            // (1) a literal assignment in the same command resolves the variable
            prompt("2026-10-05T08:00:00.000Z", "<len:9>"),
            state("2026-10-05T08:00:00.100Z", "Status: no_task"),
            asst(
                "v1",
                "2026-10-05T08:00:01.000Z",
                bash(
                    "b1",
                    &format!("T=.trellis/tasks/10-05-alpha && {}", task("start $T")),
                ),
            ),
            asst("v2", "2026-10-05T08:00:02.000Z", bash("b2", "<len:9>")),
            // (2) finish evidence for alpha, then a loop archives unknown tasks: nothing after
            // it may be finish of alpha, after_task_finish, or fall back to alpha
            prompt("2026-10-05T09:00:00.000Z", "<len:9>"),
            state("2026-10-05T09:00:00.100Z", "Task: alpha (in_progress)"),
            asst("v3", "2026-10-05T09:00:01.000Z", bash("b3", step34)),
            asst("v4", "2026-10-05T09:00:02.000Z", bash("b4", "<len:9>")),
            asst(
                "v5",
                "2026-10-05T09:00:03.000Z",
                bash(
                    "b5",
                    &format!("for t in 10-01-a 10-01-b; do {}; done", task("archive $t")),
                ),
            ),
            asst("v6", "2026-10-05T09:00:04.000Z", bash("b6", "<len:9>")),
            // (3) a known archive, then a start from a command substitution: no
            // after_task_finish leaks past the unresolved start
            prompt("2026-10-05T10:00:00.000Z", "<len:9>"),
            state("2026-10-05T10:00:00.100Z", "Status: no_task"),
            asst(
                "v7",
                "2026-10-05T10:00:01.000Z",
                bash("b7", &task("archive 10-05-beta")),
            ),
            asst("v8", "2026-10-05T10:00:02.000Z", bash("b8", "<len:9>")),
            asst(
                "v9",
                "2026-10-05T10:00:03.000Z",
                bash(
                    "b9",
                    &format!(
                        "T=$(ls .trellis/tasks | grep x); {}",
                        task("start .trellis/tasks/$T")
                    ),
                ),
            ),
            asst("v10", "2026-10-05T10:00:04.000Z", bash("b10", "<len:9>")),
            // a hook state block naming a task resolves the unknown state
            prompt("2026-10-05T11:00:00.000Z", "<len:9>"),
            state(
                "2026-10-05T11:00:00.100Z",
                "Task: 10-05-gamma (in_progress)",
            ),
            asst("v11", "2026-10-05T11:00:01.000Z", bash("b11", "<len:9>")),
            // (4) a create whose slug is a function parameter: its window does not become
            // planning of any task
            prompt("2026-10-05T12:00:00.000Z", "<len:9>"),
            state("2026-10-05T12:00:00.100Z", "Status: no_task"),
            asst("v12", "2026-10-05T12:00:01.000Z", bash("b12", "<len:9>")),
            asst(
                "v13",
                "2026-10-05T12:00:02.000Z",
                bash(
                    "b13",
                    &format!(
                        "mk(){{ {} --parent $P; }}; mk x y",
                        task(r#"create "$1" --slug "$2""#)
                    ),
                ),
            ),
            asst("v14", "2026-10-05T12:00:03.000Z", bash("b14", "<len:9>")),
        ],
    );
    let mut s = Store::open_in_memory().unwrap();
    ingest::cc(&mut s, &[dir.path().to_path_buf()]).unwrap();
    let at = |key: &str| -> (String, String, Option<String>, Option<String>) {
        s.conn
            .query_row(
                "SELECT phase, evidence, reason, task_id FROM attributions WHERE request_key = ?",
                params![format!("msg_{key}")],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
    };
    let unres = (
        "unattributed".to_string(),
        "none".to_string(),
        Some("unresolved_task_ref".to_string()),
        None,
    );
    assert_eq!(
        at("v2"),
        (
            "orchestration".into(),
            "state:in_progress".into(),
            None,
            Some("10-05-alpha".into())
        )
    );
    assert_eq!(at("v4").0, "finish"); // step 3.4 for alpha
    for k in ["v6", "v10", "v14"] {
        assert_eq!(at(k), unres, "{k}");
    }
    assert_eq!(at("v8").1, "after_task_finish");
    assert_eq!(at("v11").3.as_deref(), Some("10-05-gamma"));
    // the create's own turn would be planning for the created task: unknown here
    assert_eq!(at("v12"), unres);
    // no shell expression ever becomes a task, and the loop archive did not archive alpha
    let fake = i64q(
        &s,
        "SELECT count(*) FROM attributions WHERE task_id LIKE '%$%' OR task_id LIKE '%(%' OR task_id LIKE '%<%'",
        &[],
    );
    assert_eq!(fake, 0);
    let fake_tasks = i64q(
        &s,
        "SELECT count(*) FROM outcomes WHERE task_id LIKE '%$%' OR task_id LIKE '%<%'",
        &[],
    );
    assert_eq!(fake_tasks, 0);
    let alpha_archived = i64q(
        &s,
        "SELECT count(*) FROM outcomes WHERE task_id = '10-05-alpha' AND archived",
        &[],
    );
    assert_eq!(alpha_archived, 0);
}
