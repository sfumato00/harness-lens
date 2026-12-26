//! Sessions that work through `ph` (personal-harness), the summary reports, the date filters
//! and the read-only store, on small made-up transcripts.

use hl::price::Prices;
use hl::store::Store;
use hl::{ingest, report, summary};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

const SECRET: &str = "HL_SENTINEL_TEXT";
const TASK: &str = "12-24-sample";

fn usage(input: i64, output: i64) -> Value {
    json!({"input_tokens":input,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":output})
}

fn asst(id: &str, ts: &str, model: &str, u: Value, blocks: Value) -> Value {
    json!({"type":"assistant","timestamp":ts,"uuid":format!("u-{id}"),"requestId":format!("req_{id}"),
           "message":{"id":format!("msg_{id}"),"model":model,"role":"assistant","content":blocks,"usage":u}})
}

fn call(id: &str, name: &str, input: Value) -> Value {
    json!([{"type":"tool_use","id":format!("toolu_{id}"),"name":name,"input":input}])
}

fn bash(id: &str, cmd: &str) -> Value {
    call(id, "Bash", json!({ "command": cmd }))
}

fn result(id: &str, ts: &str, text: &str, err: bool) -> Value {
    json!({"type":"user","timestamp":ts,"message":{"role":"user","content":[
        {"type":"tool_result","tool_use_id":format!("toolu_{id}"),"content":text,"is_error":err}]}})
}

fn write(path: &Path, lines: &[Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let text: Vec<String> = lines.iter().map(Value::to_string).collect();
    fs::write(path, text.join("\n") + "\n").unwrap();
}

fn t(minute: u32) -> String {
    format!("2026-12-24T10:{minute:02}:00.000Z")
}

const OPUS: &str = "claude-opus-4-6";

/// One session: plan and start a task with `ph`, implement, review, implement again, land.
fn ph_session(dir: &Path) -> PathBuf {
    let sid = "11111111-0000-4000-8000-000000000001";
    let main = dir.join(format!("{sid}.jsonl"));
    let text = json!([{"type":"text","text":SECRET}]);
    let agent = |id: &str, kind: &str| {
        call(
            id,
            "Task",
            json!({"subagent_type":kind,"description":SECRET,"prompt":format!("Active task: .trellis/tasks/{TASK}\n{SECRET}")}),
        )
    };
    let mut lines = vec![
        json!({"type":"user","timestamp":t(0),"sessionId":sid,"version":"2.1.290","cwd":"/tmp/x",
               "message":{"role":"user","content":SECRET}}),
        asst(
            "a",
            &t(1),
            OPUS,
            usage(10, 1),
            bash("a", &format!("ph task create 'x' --slug {TASK} --json")),
        ),
        result("a", &t(2), "ok", false),
        asst(
            "b",
            &t(3),
            OPUS,
            usage(10, 1),
            bash("b", "ph task start --help"),
        ),
        result("b", &t(4), "ok", false),
        asst(
            "c",
            &t(5),
            OPUS,
            usage(10, 1),
            bash("c", &format!("ph task start {TASK}")),
        ),
        result("c", &t(6), "ok", false),
        asst("d", &t(7), OPUS, usage(10, 1), agent("d", "ph-implement")),
        json!({"type":"system","subtype":"compact_boundary","timestamp":t(9),"uuid":"cb-1","content":SECRET}),
        asst("e", &t(10), OPUS, usage(10, 1), agent("e", "ph-review")),
        asst("f", &t(20), OPUS, usage(10, 1), agent("f", "ph-implement")),
        // refused: the task goes on
        asst(
            "g",
            &t(30),
            OPUS,
            usage(10, 1),
            bash("g", &format!("ph task land {TASK}")),
        ),
        result(
            "g",
            &t(31),
            &format!("Exit code 2\n{SECRET} not complete"),
            true,
        ),
        // the focus of the checkout names another session's task
        json!({"type":"attachment","timestamp":t(31),"attachment":{"type":"hook_additional_context","hookEvent":"UserPromptSubmit",
               "content":["<workflow-state status=\"in_progress\" task=\"12-24-other\" source=\"ph_focus\">\nx\n</workflow-state>"]}}),
        // refused behind a pipe: no error is reported
        asst(
            "p",
            &t(31),
            OPUS,
            usage(10, 1),
            bash("p", &format!("ph task land {TASK} | tail")),
        ),
        result("p", &t(31), "## Blocking Reasons\n\n- x", false),
        asst("h", &t(32), OPUS, usage(10, 1), bash("h", "ls *.zz")),
        result(
            "h",
            &t(33),
            &format!("zsh: no matches found: {SECRET}"),
            true,
        ),
        asst(
            "i",
            &t(34),
            OPUS,
            usage(10, 1),
            bash("i", &format!("ph task land {TASK}")),
        ),
        result("i", &t(35), "ok", false),
        asst("j", &t(36), OPUS, usage(10, 1), text.clone()),
    ];
    for (id, ts) in [("d", t(8)), ("e", t(15)), ("f", t(25))] {
        lines.push(result(id, &ts, "ok", false));
    }
    write(&main, &lines);
    let sub = dir.join(sid).join("subagents");
    for (id, kind, ts) in [
        ("d", "ph-implement", t(8)),
        ("e", "ph-review", t(12)),
        ("f", "ph-implement", t(22)),
    ] {
        write(
            &sub.join(format!("agent-{id}.jsonl")),
            &[asst(
                &format!("s{id}"),
                &ts,
                OPUS,
                usage(100, 10),
                text.clone(),
            )],
        );
        fs::write(
            sub.join(format!("agent-{id}.meta.json")),
            json!({"agentType":kind,"toolUseId":format!("toolu_{id}")}).to_string(),
        )
        .unwrap();
    }
    main
}

fn requests(s: &Store) -> Vec<Value> {
    let doc = summary::requests(s, &Prices::load(None).unwrap()).unwrap();
    serde_json::from_str::<Value>(&doc).unwrap()["requests"]
        .as_array()
        .unwrap()
        .clone()
}

fn all() -> summary::Window {
    summary::Window::back_from_now("all")
}

#[test]
fn ph_work_is_attributed_to_task_phase_and_role() {
    let dir = tempfile::tempdir().unwrap();
    ph_session(dir.path());
    let mut s = Store::open_in_memory().unwrap();
    ingest::cc(&mut s, &[dir.path().to_path_buf()]).unwrap();
    let rows = requests(&s);
    let at = |ts: String| {
        let r = rows.iter().find(|r| r["ts"] == json!(ts)).unwrap();
        (
            r["task"].as_str().unwrap_or("-").to_string(),
            r["phase"].as_str().unwrap().to_string(),
            r["role"].as_str().unwrap().to_string(),
        )
    };
    let e = |p: &str, r: &str| (TASK.to_string(), p.to_string(), r.to_string());
    assert_eq!(at(t(8)), e("implement", "implement"));
    assert_eq!(at(t(12)), e("check", "check"));
    assert_eq!(at(t(22)), e("rework", "implement"));
    // after refused landings, and a block that names another session's task, it is still current
    assert_eq!(at(t(32)).0, TASK);
    let v: Value = serde_json::from_str(
        &summary::report(&s, &Prices::load(None).unwrap(), &all(), true).unwrap(),
    )
    .unwrap();
    assert_eq!(v["compactions"], 1);
    assert_eq!(v["rework_rounds"], 1);
    assert_eq!(v["totals"]["requests"], 14);
    assert_eq!(v["totals"]["unpriced"], 0);
    assert_eq!(
        v["tool_friction"]["errors_by_category"],
        json!({"ph_or_trellis_cli_error":1,"zsh_glob_no_matches":1})
    );
}

#[test]
fn opened_task_files_and_the_next_command_name_the_task_together() {
    let run = |file: &str, state: Option<&str>| {
        let dir = tempfile::tempdir().unwrap();
        let user =
            |m| json!({"type":"user","timestamp":t(m),"message":{"role":"user","content":"x"}});
        let mut lines = vec![
            user(0),
            asst("a", &t(1), OPUS, usage(1, 1), json!([])),
            user(2),
            asst("b", &t(3), OPUS, usage(1, 1), json!([])),
            asst(
                "c",
                &t(4),
                OPUS,
                usage(1, 1),
                call(
                    "c",
                    "Read",
                    json!({"file_path":format!("/r/.trellis/tasks/{file}/prd.md")}),
                ),
            ),
        ];
        if let Some(task) = state {
            lines.push(json!({"type":"attachment","timestamp":t(5),"attachment":{"type":"hook_additional_context",
                "content":[format!("<workflow-state>\nTask: {task} (planning)\n</workflow-state>")]}}));
        }
        lines.extend([
            user(6),
            asst(
                "d",
                &t(7),
                OPUS,
                usage(1, 1),
                bash("d", &format!("ph task start {TASK}")),
            ),
        ]);
        write(
            &dir.path()
                .join("44444444-0000-4000-8000-000000000004.jsonl"),
            &lines,
        );
        let mut s = Store::open_in_memory().unwrap();
        ingest::cc(&mut s, &[dir.path().to_path_buf()]).unwrap();
        requests(&s)
            .iter()
            .map(|r| {
                (
                    r["task"].as_str().unwrap_or("-").to_string(),
                    r["phase"].as_str().unwrap().to_string(),
                )
            })
            .collect::<Vec<_>>()
    };
    let none = ("-".to_string(), "unattributed".to_string());
    let plan = (TASK.to_string(), "planning".to_string());
    // from the turn in which the file is opened; the turn before stays open
    assert_eq!(
        run(TASK, None),
        vec![none.clone(), plan.clone(), plan.clone(), plan.clone()]
    );
    // files of another task, or another active task in between, are no evidence
    assert_eq!(run("12-24-other", None), vec![none.clone(); 4]);
    assert_eq!(run(TASK, Some("12-24-other"))[..3], vec![none; 3]);
}

#[test]
fn summary_and_requests_hold_no_text_path_or_id() {
    let dir = tempfile::tempdir().unwrap();
    ph_session(dir.path());
    let mut s = Store::open_in_memory().unwrap();
    ingest::cc(&mut s, &[dir.path().to_path_buf()]).unwrap();
    assert_eq!(s.count_containing(SECRET).unwrap(), vec![]);
    let p = Prices::load(None).unwrap();
    for text in [
        summary::report(&s, &p, &all(), true).unwrap(),
        summary::report(&s, &p, &all(), false).unwrap(),
        summary::requests(&s, &p).unwrap(),
    ] {
        for bad in [SECRET, "11111111", "/tmp/x", "msg_", "toolu_", ".jsonl"] {
            assert!(!text.contains(bad), "{bad}");
        }
        assert!(!text.contains(dir.path().to_str().unwrap()));
    }
}

#[test]
fn every_report_prices_a_long_prompt_alike() {
    let dir = tempfile::tempdir().unwrap();
    let m = "claude-haiku-4-6";
    write(
        &dir.path()
            .join("22222222-0000-4000-8000-000000000002.jsonl"),
        &[
            json!({"type":"user","timestamp":t(0),"message":{"role":"user","content":"x"}}),
            asst("k", &t(1), m, usage(100_000, 0), json!([])),
            asst("l", &t(2), m, usage(100_001, 0), json!([])),
        ],
    );
    let mut s = Store::open_in_memory().unwrap();
    ingest::cc(&mut s, &[dir.path().to_path_buf()]).unwrap();
    let p = Prices::load(None).unwrap();
    // 100,000 at 0.10 and 100,001 at 0.50 USD per million
    let want = 0.01 + 0.0500005;
    let each: f64 = requests(&s)
        .iter()
        .map(|r| r["usd"].as_f64().unwrap())
        .sum();
    assert!((each - want).abs() < 1e-12);
    let runs: Value = serde_json::from_str(&report::runs(&s, &p, true).unwrap()).unwrap();
    let usage: Value = serde_json::from_str(&report::usage(&s, &p, true).unwrap()).unwrap();
    for doc in [runs, usage] {
        // both print $ with 6 decimals
        assert!(doc.to_string().contains("0.060001") || doc.to_string().contains("0.06000"));
    }
}

#[test]
fn date_filters_take_whole_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let session = |n: u32, days: &[&str]| {
        let sid = format!("33333333-0000-4000-8000-00000000000{n}");
        let lines: Vec<Value> = days
            .iter()
            .enumerate()
            .map(|(i, d)| {
                asst(
                    &format!("{n}{i}"),
                    &format!("{d}T00:00:00.000Z"),
                    OPUS,
                    usage(1, 1),
                    json!([]),
                )
            })
            .collect();
        write(&dir.path().join(format!("{sid}.jsonl")), &lines);
    };
    session(1, &["2026-11-01", "2026-11-23"]);
    session(2, &["2026-11-01", "2026-11-24"]);
    session(3, &["2026-11-24"]);
    let count = |active: Option<&str>, started: Option<&str>| {
        let mut s = Store::open_in_memory().unwrap();
        let since = ingest::Since {
            active: active.map(Into::into),
            started: started.map(Into::into),
        };
        let r = ingest::cc_since(&mut s, &[dir.path().to_path_buf()], &since).unwrap();
        (r.sessions, r.requests, r.skipped)
    };
    assert_eq!(count(None, None), (3, 5, 0));
    assert_eq!(count(Some("2026-11-24"), None), (2, 3, 1));
    assert_eq!(count(None, Some("2026-11-24")), (1, 1, 2));
}

#[test]
fn a_read_only_store_is_never_created_or_written() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("sub/none.duckdb");
    assert!(Store::open_read_only(&missing).is_err());
    assert!(!missing.exists() && !missing.parent().unwrap().exists());

    let db = dir.path().join("hl.duckdb");
    drop(Store::open(&db).unwrap());
    let before = fs::read(&db).unwrap();
    {
        let ro = Store::open_read_only(&db).unwrap();
        let second = Store::open_read_only(&db).unwrap();
        for sql in [
            "INSERT INTO manifests VALUES ('a','b')",
            "DELETE FROM sessions",
            "CREATE TABLE x(a INT)",
        ] {
            let e = ro.conn.execute_batch(sql).unwrap_err().to_string();
            assert!(e.contains("read-only"), "{e}");
        }
        report::sessions(&second).unwrap();
    }
    assert!(fs::read(&db).unwrap() == before);
}
