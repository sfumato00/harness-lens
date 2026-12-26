//! dsh (DeepSeek Harness) acceptance tests on scrubbed real session logs
//! (tests/fixtures/dsh, see tests/fixtures/README.md) and synthetic logs.
#![allow(clippy::type_complexity)]

use duckdb::params;
use hl::ingest;
use hl::model::DshInputSemantics;
use hl::price::Prices;
use hl::report;
use hl::store::Store;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

fn fx(p: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(p)
}

const SENTINEL: &str = "HL_SENTINEL_7f3a9c";
const DEEPSEEK: &str = "session-10f7f0bb-d9a2-44de-983a-01af1fd53b1a";
const QWEN: &str = "session-21826715-f14b-4404-8faa-955e352377ac";
const TRELLIS: &str = "session-f64d7321-41fe-4b58-a4a1-2e75736db385";

fn store_dsh() -> Store {
    let mut s = Store::open_in_memory().unwrap();
    ingest::dsh(&mut s, &[fx("dsh/sessions")], DshInputSemantics::Disjoint).unwrap();
    s
}

fn i64q(s: &Store, sql: &str, p: &[&dyn duckdb::ToSql]) -> i64 {
    s.conn.query_row(sql, p, |r| r.get(0)).unwrap()
}

#[test]
fn dsh_token_totals_match_independent_sum() {
    let exp: Value =
        serde_json::from_str(&fs::read_to_string(fx("dsh/expected_totals.json")).unwrap()).unwrap();
    let store = store_dsh();
    let sessions = exp["sessions"].as_object().unwrap();
    assert_eq!(sessions.len(), 3);
    for (sid, e) in sessions {
        // every request, every class (input, cache_read, cache_write, output, reasoning)
        let mut st = store
            .conn
            .prepare(
                "SELECT request_key, input, cache_read, cache_write_5m + cache_write_1h + cache_write_unknown,
                        output, COALESCE(reasoning, 0), kind
                 FROM llm_requests WHERE session_id = ? ORDER BY request_key",
            )
            .unwrap();
        let got: BTreeMap<String, (Vec<i64>, String)> = st
            .query_map(params![sid], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (
                        vec![r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?],
                        r.get::<_, String>(6)?,
                    ),
                ))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let want: BTreeMap<String, Vec<i64>> = e["by_request"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    v.as_array()
                        .unwrap()
                        .iter()
                        .map(|x| x.as_i64().unwrap())
                        .collect(),
                )
            })
            .collect();
        assert_eq!(got.len(), want.len(), "{sid} request count");
        for (k, w) in &want {
            assert_eq!(&got[k].0, w, "{sid} {k}");
        }
        let mut kinds: BTreeMap<String, i64> = BTreeMap::new();
        for (_, kind) in got.values() {
            *kinds.entry(kind.clone()).or_default() += 1;
        }
        let want_kinds: BTreeMap<String, i64> = e["kinds"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.as_i64().unwrap()))
            .collect();
        assert_eq!(kinds, want_kinds, "{sid} kinds");
        // calls without usage are counted, not invented
        let (fa, ti, ws): (i64, i64, i64) = store
            .conn
            .query_row(
                "SELECT unmetered_failed_attempts, unmetered_title_calls, unmetered_web_search_calls FROM dsh_sessions WHERE session_id = ?",
                params![sid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            i64q(
                &store,
                "SELECT steps FROM dsh_sessions WHERE session_id = ?",
                &[sid]
            ),
            e["steps"].as_i64().unwrap(),
            "{sid} steps"
        );
        let u = &e["unmetered"];
        assert_eq!(
            (fa, ti, ws),
            (
                u["failed_attempt"].as_i64().unwrap(),
                u["title"].as_i64().unwrap(),
                u["web_search"].as_i64().unwrap()
            ),
            "{sid} unmetered"
        );
    }
    // the manual numbers in tests/fixtures/README.md
    let tot = |sid: &str, col: &str| {
        i64q(
            &store,
            &format!("SELECT COALESCE(sum({col}), 0) FROM llm_requests WHERE session_id = ?"),
            &[&sid],
        )
    };
    assert_eq!(
        [
            tot(DEEPSEEK, "input"),
            tot(DEEPSEEK, "cache_read"),
            tot(DEEPSEEK, "output"),
            tot(DEEPSEEK, "reasoning")
        ],
        [111_971, 642_816, 36_809, 29_924]
    );
    assert_eq!(
        [
            tot(QWEN, "input"),
            tot(QWEN, "cache_read"),
            tot(QWEN, "output")
        ],
        [74_530, 792_576, 10_069]
    );
    assert_eq!(
        [tot(TRELLIS, "input"), tot(TRELLIS, "output")],
        [16_819_797, 20_308]
    );
    // reasoning is a subset of output on every row, never a separate addend
    assert_eq!(
        i64q(
            &store,
            "SELECT count(*) FROM llm_requests WHERE reasoning > output",
            &[]
        ),
        0
    );
}

#[test]
fn dsh_reads_only_the_highest_log_generation() {
    let store = store_dsh();
    let (path, gens): (String, String) = store
        .conn
        .query_row(
            "SELECT s.source_path, d.generations FROM sessions s JOIN dsh_sessions d USING (session_id) WHERE session_id = ?",
            params![TRELLIS],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(path.ends_with("session.v3.jsonl.zstd"), "{path}");
    assert_eq!(gens, "session.jsonl.zstd,session.v3.jsonl.zstd");
    let harness: Vec<String> = {
        let mut st = store
            .conn
            .prepare("SELECT DISTINCT harness FROM sessions")
            .unwrap();
        st.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(harness, ["dsh"]);
}

#[test]
fn dsh_no_content_is_stored() {
    // the sentinel is planted in every content class of two fixtures (scripts/scrub_dsh.py)
    let plain = fs::read_to_string(fx(&format!(
        "dsh/sessions/--fixture--/{DEEPSEEK}/session.jsonl"
    )))
    .unwrap();
    let v3 = String::from_utf8(
        zstd::decode_all(
            fs::File::open(fx(&format!(
                "dsh/sessions/--fixture--/{TRELLIS}/session.v3.jsonl.zstd"
            )))
            .unwrap(),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(plain.matches(SENTINEL).count() >= 8, "sentinel not planted");
    assert!(v3.matches(SENTINEL).count() >= 8, "sentinel not planted");
    let store = store_dsh();
    assert!(store.count_containing(SENTINEL).unwrap().is_empty());
    // no placeholder text reaches the store either, except the scrubbed header cwd
    let hits: Vec<_> = store
        .count_containing("<len:")
        .unwrap()
        .into_iter()
        .filter(|(t, c, _)| !(t == "sessions" && c == "cwd"))
        .collect();
    assert!(hits.is_empty(), "{hits:?}");
    // tool arguments and results are lengths only
    assert!(
        i64q(
            &store,
            "SELECT count(*) FROM tool_calls WHERE session_id = ? AND input_chars > 0",
            &[&DEEPSEEK]
        ) > 0
    );
}

#[test]
fn dsh_reingest_is_idempotent_and_order_independent() {
    let mut a = store_dsh();
    let before = a.dump().unwrap();
    ingest::dsh(&mut a, &[fx("dsh/sessions")], DshInputSemantics::Disjoint).unwrap();
    assert_eq!(before, a.dump().unwrap());
    let mut b = Store::open_in_memory().unwrap();
    for sid in [TRELLIS, QWEN, DEEPSEEK] {
        ingest::dsh(
            &mut b,
            &[fx(&format!("dsh/sessions/--fixture--/{sid}"))],
            DshInputSemantics::Disjoint,
        )
        .unwrap();
    }
    assert_eq!(before, b.dump().unwrap());
}

#[test]
fn dsh_torn_zstd_tail_keeps_complete_records() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("--p--").join(QWEN);
    fs::create_dir_all(&dir).unwrap();
    let src = fs::read(fx(&format!(
        "dsh/sessions/--fixture--/{QWEN}/session.jsonl.zstd"
    )))
    .unwrap();
    // cut into the last frame: the decoder fails at the tail
    fs::write(dir.join("session.jsonl.zstd"), &src[..src.len() - 200]).unwrap();
    let mut s = Store::open_in_memory().unwrap();
    let sum = ingest::dsh(
        &mut s,
        &[d.path().to_path_buf()],
        DshInputSemantics::Disjoint,
    )
    .unwrap();
    assert_eq!(sum.sessions, 1);
    assert!(sum.bad_lines >= 1, "torn tail counted");
    assert!(sum.requests <= 31);
    // garbage and non-UTF-8 lines in a plain log are counted, never fatal
    let dir2 = d.path().join("--q--").join("session-x");
    fs::create_dir_all(&dir2).unwrap();
    fs::write(
        dir2.join("session.jsonl"),
        b"{\"type\":\"session\",\"id\":\"session-x\",\"version\":3,\"agentPreset\":\"p\",\"delegationDepth\":0}\n\
          {\"type\":\"assistant/message\",\"data\":{\"turn\":1,\"step\":1,\"message\":\"str\",\"usage\":[1]}}\n\
          \xff\xfe\n{\"type\":\"assistant/message\"\n[1,2]\n\
          {\"type\":\"assistant/message\",\"time\":1,\"data\":{\"turn\":1,\"step\":2,\"message\":{\"id\":\"m2\"},\"usage\":{\"inputTokens\":5,\"outputTokens\":2}}}\n",
    )
    .unwrap();
    let mut s = Store::open_in_memory().unwrap();
    let sum = ingest::dsh(&mut s, &[dir2], DshInputSemantics::Disjoint).unwrap();
    assert_eq!(sum.bad_lines, 3);
    assert_eq!(
        i64q(
            &s,
            "SELECT sum(input) FROM llm_requests WHERE request_key = 'm2'",
            &[]
        ),
        5
    );
}

#[test]
fn dsh_input_semantics_are_both_representable() {
    let mut s = Store::open_in_memory().unwrap();
    ingest::dsh(
        &mut s,
        &[fx(&format!("dsh/sessions/--fixture--/{DEEPSEEK}"))],
        DshInputSemantics::Inclusive,
    )
    .unwrap();
    // the inclusive reading is contradicted by rows whose cache reads exceed their input
    let (sem, contra): (String, i64) = s
        .conn
        .query_row(
            "SELECT input_semantics, semantics_contradictions FROM dsh_sessions",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((sem.as_str(), contra), ("inclusive", 14));
    // raw fields are kept verbatim either way, so both readings can be recomputed
    assert_eq!(
        i64q(&s, "SELECT sum(input_tokens) FROM dsh_usage_raw", &[]),
        111_971
    );
    assert_eq!(
        i64q(&s, "SELECT sum(cache_read_tokens) FROM dsh_usage_raw", &[]),
        642_816
    );
    let d = store_dsh();
    assert_eq!(
        i64q(
            &d,
            "SELECT semantics_contradictions FROM dsh_sessions WHERE session_id = ?",
            &[&DEEPSEEK]
        ),
        0
    );
}

#[test]
fn dsh_requests_are_priced_by_recorded_provider_or_flagged() {
    let store = store_dsh();
    let prices = Prices::load(None).unwrap();
    let out = report::usage(&store, &prices, true).unwrap();
    let v: Value = serde_json::from_str(&out).unwrap();
    for s in v["sessions"].as_array().unwrap() {
        for g in s["groups"].as_array().unwrap() {
            // none of the fixture routes has a list price: all flagged, none priced
            assert!(g["usd"].is_null(), "{g}");
            assert!(g["unpriced_reason"]
                .as_str()
                .unwrap()
                .contains(g["provider"].as_str().unwrap()));
        }
    }
    // the same tokens on a priced route
    let mut st = store.conn.prepare("UPDATE llm_requests SET provider = 'deepseek-official', model = 'deepseek-flash' WHERE session_id = ?").unwrap();
    st.execute(params![DEEPSEEK]).unwrap();
    let v: Value = serde_json::from_str(&report::usage(&store, &prices, true).unwrap()).unwrap();
    let s = v["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["session_id"] == DEEPSEEK)
        .unwrap();
    let want = (111_971.0 * 0.30 + 642_816.0 * 0.006 + 36_809.0 * 1.20) / 1e6;
    assert!((s["usd_priced_part"].as_f64().unwrap() - want).abs() < 1e-6);
    let g = &s["groups"][0];
    assert!((g["usd_off_peak"].as_f64().unwrap() - want / 2.0).abs() < 1e-6);
    assert_eq!(s["unpriced_requests"], json!(0));
}

const SECRET: &str = "HL_SECRET_SENTINEL_dsh_91";

fn dsh_manifest(dump: bool) -> Value {
    let files =
        hl::dsh::log::discover(&[fx("dsh/home/sessions/--fixture--/session-manifest-1")]).unwrap();
    hl::dsh::manifest::build(&hl::dsh::manifest::Inputs {
        log: &files[0],
        dsh_home: None,
        dump_config: dump.then(|| fx("dsh/home/dump-config.yml")),
    })
    .unwrap()
}

#[test]
fn dsh_manifest_lists_provider_model_preset_plugins_without_secrets() {
    // the sentinel is planted in every secret-bearing place of the synthetic home
    for f in [
        "settings.yaml",
        ".env",
        ".credentials.yaml",
        "cordis.patch.yml",
        "dump-config.yml",
        "profiles/web/package.json",
        "profiles/web/cordis.patch.yml",
    ] {
        let t = fs::read_to_string(fx(&format!("dsh/home/{f}"))).unwrap();
        assert!(t.contains(SECRET), "sentinel not planted in {f}");
    }
    let m = dsh_manifest(true);
    let text = m.to_string();
    assert!(!text.contains(SECRET), "secret leaked into the manifest");
    // the store copy is clean too
    let mut store = Store::open_in_memory().unwrap();
    store
        .put_manifest(
            "session-manifest-1",
            m["manifest_hash"].as_str().unwrap(),
            &text,
        )
        .unwrap();
    assert!(store.count_containing(SECRET).unwrap().is_empty());

    // home derived from the log path
    assert_eq!(m["dsh_home"]["basis"], "session log path");
    // provider, model, reasoning, preset as of the session
    let e = &m["session"]["effective"];
    assert_eq!(
        (
            e["provider"].as_str(),
            e["model"].as_str(),
            e["reasoning_effort"].as_str(),
            e["permission_preset"].as_str(),
            e["sandbox_mode"].as_str(),
            e["approval_policy"].as_str(),
            e["agent_preset"].as_str()
        ),
        (
            Some("deepseek-official"),
            Some("deepseek-flash"),
            Some("high"),
            Some("workspace-write"),
            Some("workspace-write"),
            Some("ask"),
            Some("standard")
        )
    );
    assert_eq!(m["served_models"], json!(["deepseek-flash"]));
    // secrets: presence and kind only
    let p = &m["dsh_home"]["settings"]["providers"];
    assert_eq!(p["local-proxy"]["api_key"], "env-ref");
    assert_eq!(p["remote-js"]["api_key"], "js-expression");
    assert_eq!(p["literal-key"]["api_key"], "literal");
    assert_eq!(p["local-proxy"]["base_url"]["loopback"], true);
    assert_eq!(p["local-proxy"]["base_url"]["host"], "<other>");
    assert_eq!(p["literal-key"]["base_url"]["host"], "api.deepseek.com");
    // a non-public host is never named
    assert_eq!(p["private-host"]["base_url"]["host"], "<other>");
    assert_eq!(p["private-host"]["base_url"]["loopback"], false);
    assert_eq!(p["private-host"]["api_key"], "absent");
    assert_eq!(p["remote-js"]["base_url"]["kind"], "js-expression");
    assert_eq!(m["dsh_home"]["settings"]["js_expressions"], 2);
    let sf = &m["dsh_home"]["settings"]["secret_fields"];
    assert_eq!(sf["llm-deepseek.token"], "literal");
    assert_eq!(sf["llm-deepseek.extraHeaders.Authorization"], "literal");
    assert_eq!(m["dsh_home"]["env_file_present"], true);
    assert_eq!(m["dsh_home"]["credentials_file_present"], true);
    // plugins: profile bundles and patch entries (names only; paths are `<path>`)
    let web = &m["dsh_home"]["profiles"]["web"];
    let bundles: Vec<&str> = web["profile"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        bundles,
        [
            "@deepseek-ai/dsh-base",
            "@deepseek-ai/dsh-web-app",
            "dsh-billing-glass"
        ]
    );
    assert_eq!(
        m["dsh_home"]["home_patch"]["names"],
        json!(["@deepseek-ai/dsh-llm-deepseek", "<path>"])
    );
    assert_eq!(m["dump_config"]["provided"], true);
    assert_eq!(m["dump_config"]["js_expressions"], 1);
    // without a dump, nothing is executed and the section says so
    assert_eq!(dsh_manifest(false)["dump_config"]["provided"], false);
}

#[test]
fn dsh_manifest_diff_flags_exactly_the_changed_key() {
    let m = dsh_manifest(false);
    let declared = fs::read_to_string(fx("dsh/declared.toml")).unwrap();
    assert!(hl::manifest::diff(&declared, &m).unwrap().is_empty());
    let changed = declared.replace(
        "permission_preset = \"workspace-write\"",
        "permission_preset = \"read-only\"",
    );
    let mism = hl::manifest::diff(&changed, &m).unwrap();
    assert_eq!(mism.len(), 1, "{mism:?}");
    assert_eq!(mism[0].key, "dsh.permission_preset");
    // served-model negative control
    let changed = declared.replace(
        "expect_model = \"deepseek-flash\"",
        "expect_model = \"deepseek-v3-pro\"",
    );
    let mism = hl::manifest::diff(&changed, &m).unwrap();
    assert_eq!(mism.len(), 1, "{mism:?}");
    assert_eq!(
        (mism[0].key.as_str(), mism[0].actual.as_str()),
        ("expect_model", "deepseek-flash")
    );
}

/// A Claude Code transcript as written when `ANTHROPIC_BASE_URL` points at DeepSeek's
/// Anthropic-compatible API: `message.model` is the served DeepSeek model.
fn cc_deepseek_transcript(dir: &Path, models: &[&str]) -> PathBuf {
    let cfg = dir.join("cfg");
    let p = cfg.join("projects/-tmp-repo/s-ds.jsonl");
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    let mut lines = vec![
        json!({"type":"user","timestamp":"2026-10-05T10:00:00.000Z","sessionId":"s-ds","version":"2.1.290","cwd":"/tmp/repo","message":{"role":"user","content":"hi"}}),
    ];
    for (i, m) in models.iter().enumerate() {
        lines.push(json!({
            "type":"assistant","timestamp":format!("2026-10-05T10:00:0{}.000Z", i + 1),
            "sessionId":"s-ds","requestId":format!("req_{i}"),
            "message":{"id":format!("msg_{i}"),"model":m,"role":"assistant",
                "content":[{"type":"text","text":"x"}],
                "usage":{"input_tokens":1000,"cache_read_input_tokens":20000,"cache_creation_input_tokens":0,"output_tokens":500}}
        }));
    }
    // a client placeholder never counts as served
    lines.push(json!({"type":"assistant","timestamp":"2026-10-05T10:00:09.000Z","sessionId":"s-ds","message":{"id":"msg_syn","model":"<synthetic>","content":[]}}));
    fs::write(
        &p,
        lines
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    p
}

#[test]
fn cc_deepseek_served_model_is_checked_and_cost_comes_from_the_table() {
    let d = tempfile::tempdir().unwrap();
    let p = cc_deepseek_transcript(d.path(), &["deepseek-flash", "deepseek-flash"]);
    let parsed = hl::cc::transcript::parse_session(&p).unwrap();
    let m = hl::manifest::build(&hl::manifest::Inputs {
        session: &parsed,
        config_dir: d.path().join("cfg"),
        project_dir: None,
        config_dir_basis: "test".into(),
        otel_env: None,
    })
    .unwrap();
    assert_eq!(m["served_models"], json!(["deepseek-flash"]));
    let ok = "expect_model = \"deepseek-flash\"\n";
    assert!(hl::manifest::diff(ok, &m).unwrap().is_empty());
    let mism = hl::manifest::diff("expect_model = \"deepseek-v3-flash\"\n", &m).unwrap();
    assert_eq!(mism.len(), 1);
    // a session that silently fell back to another model is flagged
    let d2 = tempfile::tempdir().unwrap();
    let p2 = cc_deepseek_transcript(d2.path(), &["deepseek-flash", "claude-opus-4-5"]);
    let parsed2 = hl::cc::transcript::parse_session(&p2).unwrap();
    let m2 = hl::manifest::build(&hl::manifest::Inputs {
        session: &parsed2,
        config_dir: d2.path().join("cfg"),
        project_dir: None,
        config_dir_basis: "test".into(),
        otel_env: None,
    })
    .unwrap();
    let mism = hl::manifest::diff(ok, &m2).unwrap();
    assert_eq!(mism.len(), 1);
    assert_eq!(mism[0].actual, "claude-opus-4-5,deepseek-flash");

    // cost: from prices.toml by the served model, never from OTel cost_usd
    let mut store = Store::open_in_memory().unwrap();
    ingest::cc(&mut store, &[p]).unwrap();
    store
        .upsert_otel(
            &[hl::model::OtelRequest {
                request_id: "req_0".into(),
                session_id: Some("s-ds".into()),
                model: Some("deepseek-flash".into()),
                input: Some(1000),
                cache_read: Some(20000),
                cache_creation: Some(0),
                output: Some(500),
                cost_usd: Some(99.0),
                has_event: true,
                ..Default::default()
            }],
            &[],
        )
        .unwrap();
    hl::trellis::rebuild(&mut store).unwrap();
    let prices = Prices::load(None).unwrap();
    let v: Value = serde_json::from_str(&report::usage(&store, &prices, true).unwrap()).unwrap();
    let s = &v["sessions"][0];
    let per = (1000.0 * 0.30 + 20000.0 * 0.006 + 500.0 * 1.20) / 1e6;
    assert!((s["usd_priced_part"].as_f64().unwrap() - 2.0 * per).abs() < 1e-9);
    assert_eq!(s["unpriced_requests"], 0);
    // the agent-reported cost is kept only as agent_cost_usd
    assert_eq!(
        i64q(
            &store,
            "SELECT CAST(agent_cost_usd AS BIGINT) FROM llm_requests WHERE request_id = 'req_0'",
            &[]
        ),
        99
    );
    let runs: Value = serde_json::from_str(&report::runs(&store, &prices, true).unwrap()).unwrap();
    assert!((runs["runs"][0]["usd"].as_f64().unwrap() - 2.0 * per).abs() < 1e-6);
}

#[test]
fn a_priced_model_id_under_another_provider_stays_unpriced_in_every_report() {
    let store = store_dsh();
    let prices = Prices::load(None).unwrap();
    // the model id matches the DeepSeek price entry, but the route is a local provider
    store
        .conn
        .execute(
            "UPDATE llm_requests SET provider = 'omlx-local', model = 'deepseek-flash' WHERE session_id = ?",
            params![DEEPSEEK],
        )
        .unwrap();
    let runs: Value = serde_json::from_str(&report::runs(&store, &prices, true).unwrap()).unwrap();
    let r = runs["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["session_id"] == DEEPSEEK)
        .unwrap();
    // unpriced cost is null, never 0 (agent-harness-bench reads `usd_incl_advisor`)
    for k in ["usd", "usd_incl_advisor"] {
        assert_eq!(r[k], Value::Null, "{k}");
    }
    assert_eq!(r["usd_incl_advisor_priced_part"], json!(0.0));
    assert_eq!(r["requests"]["usd"], Value::Null);
    assert_eq!(r["requests"]["usd_priced_part"], json!(0.0));
    for (p, a) in r["phases"].as_object().unwrap() {
        assert_eq!(a["usd"], Value::Null, "phase {p}");
    }
    assert_eq!(r["unpriced"], json!(16));
    let doc = hl::export::build(&store, &prices).unwrap().to_string();
    assert!(
        !doc.contains("hl.cost_usd"),
        "no cost attribute for unpriced spans"
    );
    // every fixture route is unpriced at this point: each span carries the flag
    let all = i64q(&store, "SELECT count(*) FROM llm_requests", &[]);
    assert_eq!(doc.matches("hl.cost_unpriced").count() as i64, all);
    assert!(doc.contains("\"omlx-local\""));
    // on the DeepSeek route it is priced
    store
        .conn
        .execute(
            "UPDATE llm_requests SET provider = 'deepseek-official' WHERE session_id = ?",
            params![DEEPSEEK],
        )
        .unwrap();
    let runs: Value = serde_json::from_str(&report::runs(&store, &prices, true).unwrap()).unwrap();
    let r = runs["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["session_id"] == DEEPSEEK)
        .unwrap();
    assert_eq!(r["unpriced"], json!(0));
    assert!(r["usd"].as_f64().unwrap() > 0.0);
    assert_eq!(r["usd_incl_advisor"], r["usd_incl_advisor_priced_part"]);
}

/// Builder for synthetic dsh logs (Trellis on dsh has no real implement/check session yet).
struct Log {
    lines: Vec<Value>,
    turn: i64,
    step: i64,
}

impl Log {
    fn new(id: &str, header_extra: Value) -> Log {
        let mut h = json!({"type":"session","id":id,"version":3,"createdAt":"2026-10-05T10:00:00.000Z",
            "cwd":"/tmp/repo","agentPreset":"standard","delegationDepth":0,"isSeeded":false});
        for (k, v) in header_extra.as_object().unwrap() {
            h[k] = v.clone();
        }
        Log {
            lines: vec![h],
            turn: 0,
            step: 0,
        }
    }
    fn ev(&mut self, t: &str, data: Value) -> &mut Self {
        let n = self.lines.len() as i64;
        self.lines.push(
            json!({"type": t, "seq": n - 1, "time": 1_789_000_000_000i64 + n * 1000, "data": data}),
        );
        self
    }
    /// a user turn; `skill` = a user-invoked skill (dsh `skill-invocation`)
    fn turn(&mut self, skill: Option<&str>) -> &mut Self {
        self.turn += 1;
        self.step = 0;
        let t = self.turn;
        self.ev("turn/start", json!({"turn": t}));
        self.step += 1;
        let s = self.step;
        self.ev("step/start", json!({"turn": t, "step": s}));
        self.ev(
            "user/message",
            json!({"id": format!("u{t}"), "role":"user",
            "content":[{"type":"text","text":"x"}], "source":{"kind":"user"}}),
        );
        if let Some(sk) = skill {
            self.ev("user/message", json!({"id": format!("u{t}s"), "role":"user",
                "content":[{"type":"text","text":"x"}], "source":{"kind":"skill-invocation","form":"instructions","name":sk}}));
        }
        self
    }
    /// one settled model call, optionally followed by a tool call (bash command, skill
    /// name or subagent dispatch)
    fn msg(&mut self, id: &str, call: Option<(&str, Value)>) -> &mut Self {
        let (t, s) = (self.turn, self.step);
        let mut content = vec![json!({"type":"text","text":"x"})];
        let cid = format!("call_{id}");
        if let Some((name, _)) = &call {
            content.push(json!({"type":"tool-call","id":cid,"name":name,"arguments":"{}"}));
        }
        self.ev("assistant/message", json!({"turn":t,"step":s,
            "message":{"id":id,"role":"assistant","source":{"kind":"model","provider":"deepseek-official","model":"deepseek-flash"},"content":content},
            "usage":{"inputTokens":100,"outputTokens":10,"cacheReadTokens":1000,"reasoningTokens":4}}));
        if let Some((name, args)) = call {
            self.ev(
                "tool/call",
                json!({"turn":t,"step":s,"callId":cid,"name":name,"arguments":args.to_string()}),
            );
            self.ev("tool/result", json!({"turn":t,"step":s,"message":{"id":format!("r_{id}"),"role":"user","source":{"kind":"tool","callId":cid},
                "content":[{"type":"tool-result","toolCallId":cid,"isError":false,"content":[{"type":"text","text":"ok"}]}]}}));
        }
        self.ev("step/end", json!({"turn":t,"step":s}));
        self.step += 1;
        let s = self.step;
        self.ev("step/start", json!({"turn":t,"step":s}));
        self
    }
    fn write(&self, root: &Path, id: &str) {
        let d = root.join("--repo--").join(id);
        fs::create_dir_all(&d).unwrap();
        let text: Vec<String> = self.lines.iter().map(|l| l.to_string()).collect();
        fs::write(d.join("session.v3.jsonl"), text.join("\n") + "\n").unwrap();
    }
}

fn bash(cmd: &str) -> Option<(&'static str, Value)> {
    Some(("bash", json!({"command": cmd, "description": "x"})))
}

fn skill(name: &str) -> Option<(&'static str, Value)> {
    Some(("skill", json!({ "name": name })))
}

fn attributions(s: &Store, sid: &str) -> BTreeMap<String, (String, String, String, String)> {
    let mut st = s
        .conn
        .prepare("SELECT request_key, COALESCE(task_id, '-'), phase, role, COALESCE(reason, evidence) FROM attributions WHERE session_id = ?")
        .unwrap();
    st.query_map(params![sid], |r| {
        Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
    })
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

#[test]
fn dsh_inline_implement_check_rework_from_skill_and_step_markers() {
    let d = tempfile::tempdir().unwrap();
    let mut l = Log::new("session-inline-a", json!({}));
    l.turn(None)
        .msg("m01", skill("trellis-brainstorm"))
        .msg(
            "m02",
            bash("python3 ./.trellis/scripts/task.py create \"Calc ops\" --slug calc-ops"),
        )
        .msg("m03", None);
    l.turn(None)
        .msg(
            "m04",
            bash("python3 ./.trellis/scripts/task.py start .trellis/tasks/10-05-calc-ops"),
        )
        .msg("m05", skill("trellis-before-dev"))
        .msg("m06", None)
        .msg("m07", skill("trellis-check"))
        .msg(
            "m08",
            bash(
                "python3 ./.trellis/scripts/get_context.py --mode phase --step 2.1 --platform dsh",
            ),
        )
        .msg("m09", skill("trellis-check"))
        .msg("m10", None);
    // a later turn without its own marker: the inline window does not carry over
    l.turn(None).msg("m11", None);
    // the entry skill mirrors /trellis:finish-work
    l.turn(Some("trellis-finish-work"))
        .msg(
            "m12",
            bash("python3 ./.trellis/scripts/task.py archive 10-05-calc-ops"),
        )
        .msg("m13", None);
    l.write(d.path(), "session-inline-a");
    // a session with inline markers but no task in progress is not attributed
    let mut n = Log::new("session-inline-b", json!({}));
    n.turn(None)
        .msg("n01", skill("trellis-check"))
        .msg("n02", None);
    n.write(d.path(), "session-inline-b");

    let mut s = Store::open_in_memory().unwrap();
    ingest::dsh(
        &mut s,
        &[d.path().to_path_buf()],
        DshInputSemantics::Disjoint,
    )
    .unwrap();
    let a = attributions(&s, "session-inline-a");
    let got: Vec<(&str, &str, &str, &str)> = a
        .iter()
        .map(|(k, (t, p, r, _))| (k.as_str(), t.as_str(), p.as_str(), r.as_str()))
        .collect();
    let t = "10-05-calc-ops";
    assert_eq!(
        got,
        [
            ("m01", t, "planning", "orchestrator"),
            ("m02", t, "planning", "orchestrator"),
            ("m03", t, "planning", "orchestrator"),
            ("m04", t, "planning", "orchestrator"),
            ("m05", t, "orchestration", "orchestrator"),
            ("m06", t, "implement", "implement"),
            ("m07", t, "implement", "implement"),
            ("m08", t, "check", "check"),
            ("m09", t, "rework", "implement"),
            ("m10", t, "check", "check"),
            ("m11", t, "orchestration", "orchestrator"),
            ("m12", t, "finish", "orchestrator"),
            ("m13", t, "finish", "orchestrator"),
        ]
    );
    assert_eq!(
        a["m06"].3,
        "inline:skill:trellis-before-dev+state:in_progress"
    );
    assert_eq!(a["m09"].3, "inline:step:2.1+state:in_progress");
    assert_eq!(a["m12"].3, "command:/trellis:finish-work");
    // inline runs are counted per session: implement 2 (one of them rework), check 2
    let (im, ch, rw, st): (i64, i64, i64, String) = s
        .conn
        .query_row(
            "SELECT implement_runs, check_runs, rework_rounds, last_check_status FROM session_outcomes WHERE session_id = 'session-inline-a' AND task_id = ?",
            params![t],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!((im, ch, rw, st.as_str()), (2, 2, 1, "inline"));
    let b = attributions(&s, "session-inline-b");
    // Trellis work whose task the log does not name gets its own reason
    assert_eq!(b["n01"].3, "no_active_task");
    assert_eq!(
        (
            b["n02"].0.as_str(),
            b["n02"].1.as_str(),
            b["n02"].3.as_str()
        ),
        ("-", "unattributed", "inline_without_task")
    );
    // coverage is reported per session, with reasons
    let cov = report::coverage(&s, None).unwrap();
    assert!(
        cov.contains("session-inline-a  requests 13  attributed 13 (100.00%)"),
        "{cov}"
    );
    assert!(
        cov.contains("session-inline-b  requests 2  attributed 0 (0.00%)"),
        "{cov}"
    );
}

#[test]
fn dsh_child_session_gets_its_role_from_the_dispatching_call() {
    let d = tempfile::tempdir().unwrap();
    let mut p = Log::new("session-parent", json!({}));
    p.turn(None)
        .msg(
            "p01",
            bash("python3 ./.trellis/scripts/task.py start .trellis/tasks/10-05-calc-ops"),
        )
        .msg(
            "p02",
            Some((
                "subagent",
                json!({"subagent_type": "trellis-implement",
                       "prompt": "Active task: .trellis/tasks/10-05-calc-ops\nimplement it"}),
            )),
        )
        .msg(
            "p03",
            Some((
                "subagent",
                json!({"persona": "reviewer", "prompt": "no task line"}),
            )),
        )
        .msg("p04", None);
    p.write(d.path(), "session-parent");
    let mut c = Log::new(
        "session-child",
        json!({"delegationDepth": 1, "parentSession": "session-parent", "origin": {"callId": "call_p02"}}),
    );
    c.turn(None).msg("c01", None).msg("c02", None);
    c.write(d.path(), "session-child");
    // a child of the second call (no task in its prompt), and an orphan child
    let mut c2 = Log::new(
        "session-child2",
        json!({"delegationDepth": 1, "parentSession": {"id": "session-parent"}, "origin": {"callId": "call_p03"}}),
    );
    c2.turn(None).msg("c21", None);
    c2.write(d.path(), "session-child2");
    let mut o = Log::new(
        "session-orphan",
        json!({"delegationDepth": 1, "parentSession": "session-not-ingested"}),
    );
    o.turn(None).msg("o01", None);
    o.write(d.path(), "session-orphan");

    let mut s = Store::open_in_memory().unwrap();
    let sum = ingest::dsh(
        &mut s,
        &[d.path().to_path_buf()],
        DshInputSemantics::Disjoint,
    )
    .unwrap();
    assert_eq!(
        sum.sessions, 2,
        "children belong to their parent session; an orphan child is its own session"
    );
    let orphan = attributions(&s, "session-orphan");
    assert_eq!(orphan["o01"].1, "unattributed");
    let parent_of: String = s
        .conn
        .query_row(
            "SELECT parent_session FROM dsh_sessions WHERE session_id = 'session-orphan'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(parent_of, "session-not-ingested");
    let a = attributions(&s, "session-parent");
    assert_eq!(
        (
            a["c01"].0.as_str(),
            a["c01"].1.as_str(),
            a["c01"].2.as_str()
        ),
        ("10-05-calc-ops", "implement", "implement")
    );
    // persona `reviewer` names no Trellis role; the dispatching request's phase is inherited
    assert_eq!(a["c21"].2, "reviewer");
    let (parent, depth): (String, i64) = s
        .conn
        .query_row(
            "SELECT parent_agent_id, spawn_depth FROM agents WHERE agent_id = 'session-child'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((parent.as_str(), depth), ("session-parent", 1));
    assert_eq!(
        i64q(
            &s,
            "SELECT implement_runs FROM session_outcomes WHERE task_id = '10-05-calc-ops'",
            &[]
        ),
        1
    );
}

#[test]
fn total_tokens_discriminates_the_input_reading() {
    let mut s = Store::open_in_memory().unwrap();
    ingest::dsh(
        &mut s,
        &[fx("dsh/home/sessions")],
        DshInputSemantics::Disjoint,
    )
    .unwrap();
    let prices = Prices::load(None).unwrap();
    let v: Value = serde_json::from_str(&report::usage(&s, &prices, true).unwrap()).unwrap();
    assert_eq!(
        v["sessions"][0]["total_tokens_check"],
        json!({"rows_with_total": 1, "match_disjoint": 1, "match_inclusive": 0})
    );
}

/// Content classes the scrubbed fixtures do not hold (compaction summary, PTC
/// `tool/code-dispatch`, failed attempts, title and web-search requests, v0 streaming chunks)
/// carry the sentinel in a synthetic log. Neither the tables nor the DuckDB file bytes may
/// contain it, while the billed calls of those records are still counted.
#[test]
fn dsh_content_of_every_record_kind_stays_out_of_the_store_file() {
    let d = tempfile::tempdir().unwrap();
    let x = format!("free text {SENTINEL} with spaces");
    let u = json!({"inputTokens": 7, "outputTokens": 3, "cacheReadTokens": 11});
    let mut l = Log::new("session-content-1", json!({}));
    l.turn(None);
    l.ev(
        "request/header",
        json!({"reason": "initial", "header": {
        "config": {"provider": "deepseek-official", "model": "deepseek-flash"},
        "system": x, "tools": [{"name": "bash", "description": x}]}}),
    );
    l.ev(
        "agent/inbox/spliced",
        json!({"content": [{"type": "text", "text": x}]}),
    );
    l.ev("system/message", json!({"content": x}));
    // v0-style streaming attempt that fails, then a retry
    l.ev(
        "assistant/chunk",
        json!({"turn": 1, "step": 1, "chunk": {"type": "text-delta", "text": x}}),
    );
    l.ev(
        "assistant/chunk",
        json!({"turn": 1, "step": 1, "chunk": {"type": "finish",
        "usage": u, "reason": {"kind": "error", "message": x}}}),
    );
    l.ev(
        "llm/retry",
        json!({"turn": 1, "step": 1, "provider": "deepseek-official", "failure": {"message": x}}),
    );
    l.ev("llm/retry-started", json!({"turn": 1, "step": 1}));
    // v1+ failed attempt with an embedded stream
    l.ev(
        "assistant/attempt",
        json!({"turn": 1, "step": 1, "stream": [
        {"chunk": {"type": "reasoning-delta", "text": x}},
        {"chunk": {"type": "finish", "usage": u, "reason": {"kind": "error", "message": x}}}]}),
    );
    l.msg("m1", bash(&format!("echo '{x}'")));
    l.ev(
        "tool/code-dispatch",
        json!({"turn": 1, "step": 2, "subCallId": "sub1", "rootCallId": "call_m1",
        "name": "bash", "arguments": {"command": format!("printf '{x}'")},
        "content": [{"type": "text", "text": x}], "isError": false}),
    );
    l.ev("compaction/start", json!({"reason": x}));
    l.ev(
        "compaction/summary",
        json!({"summary": x, "provider": "deepseek-official",
        "model": "deepseek-flash", "usage": u}),
    );
    l.ev("compaction/end", json!({}));
    l.ev(
        "session/title-llm-request",
        json!({"titleProvider": "deepseek-official",
        "messages": [{"role": "user", "content": [{"type": "text", "text": x}]}]}),
    );
    l.ev("session/title", json!({"title": x}));
    l.ev(
        "web/deepseek-search-llm-request",
        json!({"body": {"model": "deepseek-flash",
        "messages": [{"role": "user", "content": x}]}}),
    );
    l.ev(
        "todo/write",
        json!({"todos": [{"content": x, "status": "pending"}]}),
    );
    l.ev("turn/end", json!({"turn": 1, "error": {"message": x}}));
    l.write(d.path(), "session-content-1");
    let log =
        fs::read_to_string(d.path().join("--repo--/session-content-1/session.v3.jsonl")).unwrap();
    assert!(log.matches(SENTINEL).count() >= 19, "sentinel not planted");

    let db = d.path().join("store.duckdb");
    {
        let mut s = Store::open(&db).unwrap();
        ingest::dsh(
            &mut s,
            &[d.path().join("--repo--")],
            DshInputSemantics::Disjoint,
        )
        .unwrap();
        assert!(s.count_containing(SENTINEL).unwrap().is_empty());
        // message + v0 failed attempt + v1 failed attempt + compaction
        let kinds: Vec<(String, i64)> = s
            .conn
            .prepare("SELECT kind, count(*) FROM llm_requests GROUP BY 1 ORDER BY 1")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            kinds,
            vec![
                ("attempt".into(), 2),
                ("compaction".into(), 1),
                ("message".into(), 1)
            ]
        );
        assert_eq!(
            i64q(
                &s,
                "SELECT unmetered_title_calls + unmetered_web_search_calls FROM dsh_sessions",
                &[]
            ),
            2
        );
    }
    let mut bytes = fs::read(&db).unwrap();
    if let Ok(w) = fs::read(d.path().join("store.duckdb.wal")) {
        bytes.extend(w);
    }
    let needle = SENTINEL.as_bytes();
    assert!(
        !bytes.windows(needle.len()).any(|w| w == needle),
        "sentinel in the DuckDB file"
    );
}

/// Write a lower generation (`session.jsonl`, v0 header) holding `records` of the
/// highest generation's lines (by index) plus `extra` lines.
fn write_v0(root: &Path, id: &str, top: &Log, records: &[usize], extra: &[Value]) {
    let d = root.join("--repo--").join(id);
    let mut h = top.lines[0].clone();
    h["version"] = json!(0);
    let mut lines = vec![h.to_string()];
    lines.extend(records.iter().map(|i| top.lines[*i].to_string()));
    lines.extend(extra.iter().map(|l| l.to_string()));
    fs::write(d.join("session.jsonl"), lines.join("\n") + "\n").unwrap();
}

fn warnings(s: &Store) -> Vec<(String, String, String)> {
    let mut st = s
        .conn
        .prepare("SELECT session_id, kind, detail FROM ingest_warnings ORDER BY ALL")
        .unwrap();
    st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn lower_generation_not_contained_warns_and_counts_missing_billed_calls_once() {
    let d = tempfile::tempdir().unwrap();
    // highest generation (v3): two settled calls
    let mut top = Log::new("session-gen", json!({}));
    top.turn(None).msg("m1", None).msg("m2", None);
    top.write(d.path(), "session-gen");
    let m1 = top
        .lines
        .iter()
        .position(|l| l["type"] == "assistant/message")
        .unwrap();
    // v0 holds m1 (identical record) plus a billed call v3 lacks, and a usage-less record
    let extra = vec![
        json!({"type":"assistant/message","seq":90,"time":1_788_999_999_000i64,"data":{"turn":0,"step":1,
            "message":{"id":"m0","role":"assistant","source":{"kind":"model","provider":"deepseek-official","model":"deepseek-flash"},"content":[]},
            "usage":{"inputTokens":7,"outputTokens":3,"cacheReadTokens":50}}}),
        json!({"type":"permission/preset","seq":91,"time":1_788_999_999_001i64,"data":{"preset":"read-only"}}),
    ];
    write_v0(d.path(), "session-gen", &top, &[1, m1], &extra);

    let mut s = Store::open_in_memory().unwrap();
    let sum = ingest::dsh(
        &mut s,
        &[d.path().to_path_buf()],
        DshInputSemantics::Disjoint,
    )
    .unwrap();
    assert_eq!((sum.requests, sum.warnings), (3, 1));
    let w = warnings(&s);
    assert_eq!(w.len(), 1);
    assert_eq!(w[0].1, "generation_not_contained");
    assert_eq!(
        w[0].2,
        "session.jsonl: 2 of 4 records not in session.v3.jsonl; 1 billed calls with usage added from it"
    );
    // m1 is in both generations and counted once; m0 comes from v0, flagged
    let rows: Vec<(String, Option<i64>)> = {
        let mut st = s
            .conn
            .prepare("SELECT request_key, source_generation FROM llm_requests ORDER BY 1")
            .unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(
        rows,
        [
            ("m0".to_string(), Some(0)),
            ("m1".to_string(), None),
            ("m2".to_string(), None)
        ]
    );
    assert_eq!(i64q(&s, "SELECT sum(input) FROM llm_requests", &[]), 207);
    assert_eq!(
        i64q(
            &s,
            "SELECT count(*) FROM dsh_usage_raw WHERE request_key = 'm0'",
            &[]
        ),
        1
    );
    // surfaced in the coverage report; re-ingest is idempotent
    let cov = report::coverage(&s, None).unwrap();
    assert!(
        cov.contains("session-gen  generation_not_contained  session.jsonl: 2 of 4"),
        "{cov}"
    );
    let before = s.dump().unwrap();
    ingest::dsh(
        &mut s,
        &[d.path().to_path_buf()],
        DshInputSemantics::Disjoint,
    )
    .unwrap();
    assert_eq!(before, s.dump().unwrap());

    // a contained lower generation raises nothing and adds nothing
    let d2 = tempfile::tempdir().unwrap();
    top.write(d2.path(), "session-gen");
    write_v0(d2.path(), "session-gen", &top, &[1, 2, m1], &[]);
    let mut s2 = Store::open_in_memory().unwrap();
    let sum = ingest::dsh(
        &mut s2,
        &[d2.path().to_path_buf()],
        DshInputSemantics::Disjoint,
    )
    .unwrap();
    assert_eq!((sum.requests, sum.warnings), (2, 0));
}

#[test]
fn real_v0_generation_is_contained_in_v3() {
    let s = store_dsh();
    assert!(warnings(&s).is_empty());
    assert_eq!(
        i64q(
            &s,
            "SELECT count(*) FROM llm_requests WHERE source_generation IS NOT NULL",
            &[]
        ),
        0
    );
}

#[test]
fn compare_gives_no_cost_ratio_when_requests_are_unpriced() {
    let s = store_dsh();
    let prices = Prices::load(None).unwrap();
    let t = "09-15-cleanup-and-reliability-audit";
    let out = report::compare(&s, &prices, t, t).unwrap();
    assert!(
        out.contains("cost ratio B/A not computed: 208 + 208 requests have no price entry"),
        "{out}"
    );
    assert!(!out.contains("cost ratio B/A 1"), "{out}");
}

const LIVE_TRELLIS: &str = "session-b107e027-b616-45e1-b9f3-47e7b7db489d";
const LIVE_2REQ: &str = "session-a1709c18-08b3-4ac7-9609-f35ad3fac221";

fn store_live() -> Store {
    let mut s = Store::open_in_memory().unwrap();
    ingest::dsh(
        &mut s,
        &[fx("dsh/live/sessions")],
        DshInputSemantics::Disjoint,
    )
    .unwrap();
    ingest::trellis_tasks(&mut s, &fx("dsh/live/trellis/tasks"), Some("dshtrellis")).unwrap();
    s
}

/// Live 2026-10-06 (dsh 0.1.5-rc.1, deepseek-official, deepseek-flash): every billed call in the
/// log equals the usage DeepSeek put on the wire for that request (tests/fixtures/dsh/live/
/// provider_usage.json, captured by a usage-only proxy). This settles the semantics:
/// `inputTokens` = prompt_cache_miss_tokens (disjoint), `cacheReadTokens` =
/// prompt_cache_hit_tokens, `outputTokens` = completion_tokens (reasoning included),
/// `reasoningTokens` = completion_tokens_details.reasoning_tokens, `totalTokens` = total_tokens.
#[test]
fn live_dsh_usage_equals_provider_reported_usage() {
    let s = store_live();
    let p: Value =
        serde_json::from_str(&fs::read_to_string(fx("dsh/live/provider_usage.json")).unwrap())
            .unwrap();
    for sid in [LIVE_TRELLIS, LIVE_2REQ] {
        let mut st = s
            .conn
            .prepare(
                "SELECT r.input, r.cache_read, r.output, u.input_tokens, u.cache_read_tokens,
                        u.output_tokens, u.reasoning_tokens, u.total_tokens, r.model
                 FROM llm_requests r JOIN dsh_usage_raw u USING (request_key)
                 WHERE r.session_id = ? ORDER BY r.seq",
            )
            .unwrap();
        let rows: Vec<(i64, i64, i64, i64, i64, i64, i64, i64, String)> = st
            .query_map(params![sid], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let calls = p["sessions"][sid]["calls"].as_array().unwrap();
        assert_eq!(rows.len(), calls.len(), "{sid}");
        for (r, c) in rows.iter().zip(calls) {
            let g = |k: &str| c[k].as_i64().unwrap();
            let miss = g("prompt_cache_miss_tokens");
            let hit = g("prompt_cache_hit_tokens");
            assert_eq!(miss + hit, g("prompt_tokens"));
            // stored classes (disjoint reading) and the raw dsh fields
            assert_eq!(
                (r.0, r.1, r.2),
                (miss, hit, g("completion_tokens")),
                "{sid}"
            );
            assert_eq!(
                (r.3, r.4, r.5, r.6, r.7),
                (
                    miss,
                    hit,
                    g("completion_tokens"),
                    g("reasoning_tokens"),
                    g("total_tokens")
                ),
                "{sid}"
            );
            // the served model is the logged route model
            assert_eq!(r.8, c["model"].as_str().unwrap());
        }
        // title calls are billed by the provider but logged without usage: unmetered, counted
        assert_eq!(
            i64q(
                &s,
                "SELECT unmetered_title_calls FROM dsh_sessions WHERE session_id = ?",
                &[&sid]
            ),
            p["sessions"][sid]["title_calls"].as_array().unwrap().len() as i64
        );
        assert_eq!(
            i64q(
                &s,
                "SELECT semantics_contradictions FROM dsh_sessions WHERE session_id = ?",
                &[&sid]
            ),
            0
        );
    }
    // priced from the official table (deepseek-flash), never unpriced or Anthropic
    let prices = Prices::load(None).unwrap();
    let v: Value = serde_json::from_str(&report::usage(&s, &prices, true).unwrap()).unwrap();
    for sess in v["sessions"].as_array().unwrap() {
        assert!(sess["usd_priced_part"].as_f64().unwrap() > 0.0, "{sess}");
        assert_eq!(sess["unpriced_requests"], json!(0), "{sess}");
        assert_eq!(
            sess["total_tokens_check"]["match_disjoint"],
            sess["total_tokens_check"]["rows_with_total"]
        );
        assert_eq!(sess["total_tokens_check"]["match_inclusive"], json!(0));
    }
}

/// Live Trellis `--dsh` task (calc-ops, `task.py start` inside the session, then
/// trellis-continue Phase 2): measured coverage 10/11. The one unattributed request is the
/// one that runs `task.py start` (no planning evidence before it).
#[test]
fn live_trellis_dsh_session_coverage_is_measured() {
    let s = store_live();
    let att = attributions(&s, LIVE_TRELLIS);
    assert_eq!(att.len(), 11);
    let mut by: BTreeMap<(String, String), i64> = BTreeMap::new();
    for (task, phase, _role, reason) in att.values() {
        *by.entry((
            phase.clone(),
            if task == "-" {
                reason.clone()
            } else {
                task.clone()
            },
        ))
        .or_default() += 1;
    }
    let get = |p: &str, t: &str| by.get(&(p.into(), t.into())).copied().unwrap_or(0);
    assert_eq!(get("implement", "10-05-calc-ops"), 5);
    assert_eq!(get("check", "10-05-calc-ops"), 3);
    assert_eq!(get("orchestration", "10-05-calc-ops"), 2);
    assert_eq!(
        get("unattributed", "before_start_no_planning_evidence"),
        1,
        "{by:?}"
    );
    assert_eq!(
        i64q(
            &s,
            "SELECT count(*) FROM session_outcomes WHERE session_id = ? AND task_id = '10-05-calc-ops'
               AND implement_runs = 1 AND check_runs = 1 AND rework_rounds = 0 AND last_check_status = 'inline'",
            &[&LIVE_TRELLIS]
        ),
        1
    );
    // no content: the sentinel planted in every content class never reaches the store
    let raw = fs::read_to_string(fx(&format!(
        "dsh/live/sessions/--fixture--/{LIVE_TRELLIS}/session.v3.jsonl"
    )))
    .unwrap();
    assert!(raw.matches(SENTINEL).count() >= 8, "sentinel not planted");
    assert!(s.count_containing(SENTINEL).unwrap().is_empty());
}
