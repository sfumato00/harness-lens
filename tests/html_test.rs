//! `hl report html`: self-contained pages whose numbers equal `hl report task` / `hl report runs`
//! on the scrubbed real fixtures (tests/fixtures/README.md).
#![allow(clippy::type_complexity)]

use hl::html::{self, Lang, Target};
use hl::ingest;
use hl::model::{DshInputSemantics, PHASES};
use hl::price::Prices;
use hl::report;
use hl::store::Store;
use regex::Regex;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn fx(p: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(p)
}

const HOME: &str = "10-03-home-interludes";
const CALC: &str = "10-05-calc-ops";
const LIVE: &str = "ca03f605-4d11-4bd6-b64b-1d0daccf30a2";
const DSH_LIVE: &str = "session-b107e027-b616-45e1-b9f3-47e7b7db489d";
const DSH_UNPRICED: &str = "session-f64d7321-41fe-4b58-a4a1-2e75736db385";
const LANGS: [Lang; 2] = [Lang::En, Lang::Zh];

fn store_all() -> Store {
    let mut s = Store::open_in_memory().unwrap();
    ingest::trellis_tasks(&mut s, &fx("trellis/tasks"), Some("demo-repo")).unwrap();
    ingest::cc(&mut s, &[fx("cc"), fx("otel")]).unwrap();
    ingest::otel_dir(&mut s, &fx("otel")).unwrap();
    s
}

fn store_live() -> Store {
    let mut s = Store::open_in_memory().unwrap();
    ingest::trellis_tasks(&mut s, &fx("live/trellis/tasks"), Some("livetrellis")).unwrap();
    ingest::cc(&mut s, &[fx("live/cc")]).unwrap();
    ingest::otel_dir(&mut s, &fx("live/otel")).unwrap();
    s
}

fn store_dsh_live() -> Store {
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

fn store_dsh() -> Store {
    let mut s = Store::open_in_memory().unwrap();
    ingest::dsh(&mut s, &[fx("dsh/sessions")], DshInputSemantics::Disjoint).unwrap();
    s
}

fn page(s: &Store, t: Target, lang: Lang) -> String {
    html::page(s, &Prices::load(None).unwrap(), t, lang)
        .unwrap()
        .html
}

/// Visible text of an HTML fragment: tags removed, entities decoded.
fn text(h: &str) -> String {
    let t = Regex::new(r"<[^>]*>").unwrap().replace_all(h, " ");
    t.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Cells of the `<tr {attr}="{key}">` row, as visible text.
fn row_cells(h: &str, attr: &str, key: &str) -> Option<Vec<String>> {
    let re = Regex::new(&format!(
        r#"(?s)<tr {attr}="{}"[^>]*>(.*?)</tr>"#,
        regex::escape(key)
    ))
    .unwrap();
    let td = Regex::new(r"(?s)<td[^>]*>(.*?)</td>").unwrap();
    re.captures(h).map(|c| {
        td.captures_iter(&c[1])
            .map(|x| text(&x[1]))
            .collect::<Vec<_>>()
    })
}

const DETAIL_COLS: [&str; 8] = [
    "reqs",
    "input",
    "cache_read",
    "cache_write_5m",
    "cache_write_1h",
    "cache_write_unknown",
    "output",
    "usd",
];

/// The 8 numbers of a detail row (`data-c` cells) as the text reports print them. A token
/// column hidden because it is zero everywhere reads "0"; the page must then say it hid it.
fn detail_nums(h: &str, key: &str) -> Option<Vec<String>> {
    let re = Regex::new(&format!(
        r#"(?s)<tr data-row="{}"[^>]*>(.*?)</tr>"#,
        regex::escape(key)
    ))
    .unwrap();
    let td = Regex::new(r#"(?s)<td[^>]*data-c="([a-z_0-9]+)"[^>]*>(.*?)</td>"#).unwrap();
    let row = re.captures(h)?;
    let cells: BTreeMap<String, String> = td
        .captures_iter(&row[1])
        .map(|c| (c[1].to_string(), text(&c[2])))
        .collect();
    Some(
        DETAIL_COLS
            .iter()
            .map(|k| match cells.get(*k) {
                Some(v) => num(v),
                None => {
                    assert!(
                        h.contains("Columns that are zero everywhere on this page are not shown")
                            || h.contains("本页各处都为零的列不显示"),
                        "column {k} hidden without a note"
                    );
                    "0".into()
                }
            })
            .collect(),
    )
}

/// A number cell as the text reports print it: separators and `$` dropped; unpriced -> `*`.
fn num(cell: &str) -> String {
    if cell.starts_with("unpriced") || cell.starts_with("未定价") {
        // "unpriced (priced part $X; n without a price)" -> "X*"
        let part = Regex::new(r"\$([0-9,]+\.[0-9]{4})").unwrap();
        // nothing priced: the page gives no partial sum (the text report prints 0.0000*)
        let p = part
            .captures(cell)
            .map(|c| c[1].replace(',', ""))
            .unwrap_or_else(|| "0.0000".into());
        return format!("{p}*");
    }
    cell.replace([',', '$'], "")
}

fn data_k(h: &str, k: &str) -> String {
    let re = Regex::new(&format!(r#"(?s)data-k="{k}">(.*?)</(td|p|div)>"#)).unwrap();
    text(&re.captures(h).unwrap_or_else(|| panic!("no data-k {k}"))[1])
}

/// `hl report task` rows: (key, the 8 numbers reqs..usd as printed).
fn task_text_rows(out: &str) -> Vec<(String, Vec<String>)> {
    let mut rows = Vec::new();
    let mut on = false;
    for line in out.lines() {
        if line.starts_with("phase ") && line.contains("cache_read") {
            on = true;
            continue;
        }
        if !on || line.trim().is_empty() || line.starts_with("total_input") {
            continue;
        }
        if line.starts_with("usd incl. advisor") || line.starts_with('*') {
            continue;
        }
        let tok: Vec<&str> = line.split_whitespace().collect();
        let nums: Vec<String> = tok[tok.len() - 8..].iter().map(|x| x.to_string()).collect();
        let key = match (tok[0], tok[1]) {
            ("TOTAL", r) => format!("TOTAL|{r}"),
            (p, "*") => format!("{p}|*"),
            (p, r) => format!("{p}|{r}|{}", tok[2]),
        };
        rows.push((key, nums));
    }
    rows
}

fn field<'a>(line: &'a str, name: &str) -> &'a str {
    let tok: Vec<&str> = line.split_whitespace().collect();
    let i = tok
        .iter()
        .position(|t| *t == name)
        .unwrap_or_else(|| panic!("{name} in {line}"));
    tok[i + 1]
}

fn outcome_line<'a>(out: &'a str, name: &str) -> &'a str {
    out.lines()
        .find(|l| l.trim_start().starts_with(name))
        .unwrap_or_else(|| panic!("{name}"))
        .trim_start()[name.len()..]
        .trim()
}

/// Every number of `hl report task <id>` appears, equal, in the page body.
fn assert_task_page_equals_text(s: &Store, task: &str) {
    let prices = Prices::load(None).unwrap();
    let out = report::task(s, &prices, task).unwrap();
    for lang in LANGS {
        let h = page(s, Target::Task(task), lang);
        // phase x role x agent rows, per-phase sums and totals
        let rows = task_text_rows(&out);
        assert!(rows.len() >= 4, "{out}");
        for (key, nums) in &rows {
            let got =
                detail_nums(&h, key).unwrap_or_else(|| panic!("{task} {lang:?}: no row {key}"));
            assert_eq!(&got, nums, "{task} {lang:?} row {key}");
        }
        let total_req = &rows.iter().find(|r| r.0 == "TOTAL|requests").unwrap().1[7];
        let incl = out
            .lines()
            .find_map(|l| l.strip_prefix("usd incl. advisor "))
            .unwrap_or(total_req);
        let all = row_cells(&h, "data-row", "TOTAL|all").unwrap();
        assert_eq!(
            &num(all.last().unwrap()),
            incl,
            "{task} {lang:?} incl. advisor"
        );
        // the bottom line states the same totals
        let cost = data_k(&h, "cost");
        if !incl.ends_with('*') {
            assert!(cost.contains(&format!("${incl}")), "{lang:?} {cost}");
            assert!(cost.contains(&format!("${total_req}")), "{lang:?} {cost}");
        }
        // outcome
        let ac = outcome_line(&out, "ac_checked/total").replace('/', " / ");
        assert_eq!(data_k(&h, "ac"), ac);
        for (k, name) in [
            ("check_runs", "check_runs"),
            ("implement_runs", "implement_runs"),
            ("rework_rounds", "rework_rounds"),
        ] {
            assert_eq!(data_k(&h, k), outcome_line(&out, name), "{k}");
        }
        assert_eq!(
            data_k(&h, "sessions"),
            outcome_line(&out, "sessions")
                .split_whitespace()
                .next()
                .unwrap()
        );
        let wall = outcome_line(&out, "wall_s")
            .split_whitespace()
            .next()
            .unwrap();
        if wall != "-" {
            let w: i64 = wall.parse().unwrap();
            assert!(data_k(&h, "wall").contains(&html::int(w)), "wall");
        }
        // per-session outcome lines
        let mut seen = (0, 0);
        for line in out
            .lines()
            .filter(|l| l.starts_with("  session ") && l.contains("implement_runs"))
        {
            seen.0 += 1;
            let sid = field(line, "session");
            let c = row_cells(&h, "data-session", sid).unwrap();
            assert_eq!(c[2], field(line, "implement_runs"));
            assert_eq!(c[3], field(line, "check_runs"));
            assert_eq!(c[4], field(line, "rework_rounds"));
            assert_eq!(num(&c[6]), field(line, "requests"));
            assert_eq!(num(&c[7]), field(line, "usd"));
            assert_eq!(num(&c[8]), field(line, "usd_incl_advisor"));
        }
        // coverage lines
        for line in out
            .lines()
            .filter(|l| l.starts_with("  session ") && l.contains("attributed"))
        {
            seen.1 += 1;
            let sid = field(line, "session");
            let c = row_cells(&h, "data-cov", sid).unwrap();
            assert_eq!(num(&c[1]), field(line, "requests"));
            assert_eq!(num(&c[2]), field(line, "attributed"));
            assert_eq!(num(&c[4]), field(line, "task"));
        }
        assert!(
            seen.0 > 0 && seen.1 > 0,
            "{task}: per-session lines not checked"
        );
    }
}

#[test]
fn task_page_numbers_equal_report_task_on_home_interludes() {
    let s = store_all();
    assert_task_page_equals_text(&s, HOME);
    // values from tests/fixtures/README.md, as rendered
    let h = page(&s, Target::Task(HOME), Lang::En);
    let cost = data_k(&h, "cost");
    assert!(cost.contains("$12.3244") && cost.contains("$11.7624") && cost.contains("$0.5620"));
    assert!(data_k(&h, "done").contains("all 7 acceptance criteria"));
    assert!(data_k(&h, "wall").contains("4,878 s"));
}

#[test]
fn task_page_numbers_equal_report_task_on_the_live_run() {
    let s = store_live();
    assert_task_page_equals_text(&s, CALC);
    let h = page(&s, Target::Task(CALC), Lang::En);
    // advisor is 0.3640 of 1.2208 (29.8%): flagged; the task is not finished
    assert!(data_k(&h, "unusual").contains("Advisor calls are 29.8% of the $"));
    assert!(data_k(&h, "done").contains("No. Status in_progress, not archived"));
    // the live run has OTel: every request joined, no mismatch
    let j = row_cells(&h, "data-health", "otel_join").unwrap();
    assert!(j[1].contains("OK") && j[2].contains("27 of 27"), "{j:?}");
    let m = row_cells(&h, "data-health", "token_mismatch").unwrap();
    assert!(m[1].contains("OK"), "{m:?}");
}

#[test]
fn task_page_numbers_equal_report_task_on_the_dsh_live_run() {
    let s = store_dsh_live();
    assert_task_page_equals_text(&s, CALC);
    let h = page(&s, Target::Task(CALC), Lang::En);
    // DeepSeek: the peak price with the all-off-peak figure beside it
    let cost = data_k(&h, "cost");
    assert!(
        cost.contains("$0.0068") && cost.contains("off-peak"),
        "{cost}"
    );
    // 1 of the session's 11 requests is unattributed, outside the task's totals
    let r = row_cells(
        &h,
        "data-reason",
        "before_start_no_planning_evidence|orchestrator",
    )
    .unwrap();
    assert_eq!(r[3], "1");
    let a = row_cells(&h, "data-health", "attribution").unwrap();
    assert!(a[1].contains("CHECK") && a[2].contains("10 of 11"), "{a:?}");
    let j = row_cells(&h, "data-health", "otel_join").unwrap();
    assert!(
        j[2].contains("dsh (DeepSeek Harness) writes no OTel"),
        "{j:?}"
    );
}

/// Session pages equal `hl report runs` (text for $, JSON for tokens and counts).
fn assert_session_page_equals_runs(s: &Store, sid: &str) {
    let prices = Prices::load(None).unwrap();
    let doc: Value = serde_json::from_str(&report::runs(s, &prices, true).unwrap()).unwrap();
    let run = doc["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["session_id"] == sid)
        .unwrap()
        .clone();
    let txt = report::runs(s, &prices, false).unwrap();
    let lines: Vec<&str> = txt.lines().collect();
    let i = lines
        .iter()
        .position(|l| l.contains(&format!("session {sid}")))
        .unwrap();
    let money = lines[i + 1];
    let phase_lines: BTreeMap<&str, Vec<&str>> = lines[i + 3..]
        .iter()
        .take_while(|l| l.starts_with("  ") && !l.trim().is_empty())
        .map(|l| {
            let t: Vec<&str> = l.split_whitespace().collect();
            (t[0], t[t.len() - 8..].to_vec())
        })
        .collect();
    for lang in LANGS {
        let h = page(s, Target::Session(sid), lang);
        let classes = [
            "requests",
            "input",
            "cache_read",
            "cache_write_5m",
            "cache_write_1h",
            "cache_write_unknown",
            "output",
        ];
        for (p, a) in run["phases"].as_object().unwrap() {
            let got = detail_nums(&h, &format!("{p}|*")).unwrap();
            for (k, cls) in classes.iter().enumerate() {
                assert_eq!(got[k], a[cls].to_string(), "{sid} {lang:?} {p} {cls}");
            }
            assert_eq!(got[7], phase_lines[p.as_str()][7], "{sid} {p} usd");
            assert_eq!(a["usd"].is_null(), got[7].ends_with('*'));
        }
        let tot = row_cells(&h, "data-row", "TOTAL|requests").unwrap();
        assert_eq!(num(tot.last().unwrap()), field(money, "usd"));
        assert_eq!(
            detail_nums(&h, "TOTAL|requests").unwrap()[0],
            run["requests"]["requests"].to_string()
        );
        let all = row_cells(&h, "data-row", "TOTAL|all").unwrap();
        assert_eq!(num(all.last().unwrap()), field(money, "usd_incl_advisor"));
        if run["advisor"]["requests"].as_i64().unwrap() > 0 {
            let adv = row_cells(&h, "data-row", "TOTAL|advisor").unwrap();
            assert_eq!(num(adv.last().unwrap()), field(money, "advisor_usd"));
        }
        assert_eq!(
            data_k(&h, "counts"),
            format!(
                "{} · {} · {}",
                run["implement_runs"], run["check_runs"], run["rework_rounds"]
            )
        );
    }
}

#[test]
fn session_pages_equal_report_runs() {
    assert_session_page_equals_runs(&store_live(), LIVE);
    assert_session_page_equals_runs(&store_dsh_live(), DSH_LIVE);
    assert_session_page_equals_runs(&store_dsh(), DSH_UNPRICED);
}

#[test]
fn unpriced_is_shown_as_unpriced_never_as_zero() {
    let s = store_dsh();
    let prices = Prices::load(None).unwrap();
    let doc: Value = serde_json::from_str(&report::runs(&s, &prices, true).unwrap()).unwrap();
    let run = doc["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["session_id"] == DSH_UNPRICED)
        .unwrap()
        .clone();
    assert!(run["usd_incl_advisor"].is_null());
    let total = Regex::new(r#"data-k="usd-all">(.*?)</td>"#).unwrap();
    for (lang, word) in [(Lang::En, "unpriced"), (Lang::Zh, "未定价")] {
        for t in [
            Target::Session(DSH_UNPRICED),
            Target::Task("09-15-cleanup-and-reliability-audit"),
        ] {
            let h = page(&s, t, lang);
            for key in ["TOTAL|requests", "TOTAL|all"] {
                let c = row_cells(&h, "data-row", key).unwrap();
                assert!(c.last().unwrap().starts_with(word), "{key}: {c:?}");
            }
            assert!(text(&total.captures(&h).unwrap()[1]).starts_with(word));
            let u = row_cells(&h, "data-health", "unpriced").unwrap();
            assert!(u[1].contains('✖'), "{u:?}");
            // the bottom line says the cost is unknown; no $ total is claimed
            let cost = data_k(&h, "cost");
            assert!(cost.contains("Unknown") || cost.contains("未知"), "{cost}");
            // nothing is priced here: no "$0" anywhere on the page
            assert!(
                !h.contains("$0.0000"),
                "{lang:?}: $0.0000 on an unpriced page"
            );
        }
    }
}

#[test]
fn pages_are_self_contained_small_and_deterministic() {
    let all = store_all();
    let live = store_live();
    let dl = store_dsh_live();
    let pages: Vec<(String, String)> = LANGS
        .iter()
        .flat_map(|l| {
            vec![
                (format!("home {l:?}"), page(&all, Target::Task(HOME), *l)),
                (format!("live {l:?}"), page(&live, Target::Task(CALC), *l)),
                (
                    format!("live-s {l:?}"),
                    page(&live, Target::Session(LIVE), *l),
                ),
                (format!("dsh {l:?}"), page(&dl, Target::Task(CALC), *l)),
                (
                    format!("dsh-s {l:?}"),
                    page(&dl, Target::Session(DSH_LIVE), *l),
                ),
            ]
        })
        .collect();
    let attr = Regex::new(r#"(?i)\s(src|href|srcset|action|xlink:href|on[a-z]+)\s*="#).unwrap();
    for (name, h) in &pages {
        assert!(h.starts_with("<!doctype html>"), "{name}");
        assert!(h.len() < 2 * 1024 * 1024, "{name}: {} bytes", h.len());
        let lower = h.to_lowercase();
        for bad in [
            "<script",
            "<link",
            "<iframe",
            "<img",
            "<object",
            "<embed",
            "@import",
            "url(",
            "http://",
            "https://",
            "xmlns",
            "javascript:",
        ] {
            assert!(!lower.contains(bad), "{name}: contains {bad}");
        }
        assert!(!attr.is_match(h), "{name}: external-capable attribute");
        // privacy: no file paths of this machine, no scrubbed-content markers
        assert!(!h.contains(env!("CARGO_MANIFEST_DIR")), "{name}: path");
        assert!(!h.contains("tests/fixtures"), "{name}: fixture path");
        assert!(!h.contains("/Users/") && !h.contains("<len:"), "{name}");
        assert!(!h.contains("HL_SENTINEL"), "{name}");
        // all sections in the shared order
        let order = [
            "id=\"bottom-line\"",
            "id=\"how-to-read\"",
            "id=\"outcome\"",
            "id=\"where\"",
            "id=\"details\"",
            "id=\"health\"",
            "id=\"glossary\"",
            "id=\"method\"",
        ];
        let pos: Vec<usize> = order.iter().map(|x| h.find(x).unwrap()).collect();
        assert!(pos.windows(2).all(|w| w[0] < w[1]), "{name}: section order");
        // the fixtures are flagged as test data
        let d = row_cells(h, "data-health", "data_source").unwrap();
        assert!(d[1].contains('▲'), "{name}: {d:?}");
    }
    // same store, same page
    assert_eq!(
        page(&all, Target::Task(HOME), Lang::Zh),
        page(&all, Target::Task(HOME), Lang::Zh)
    );
}

#[test]
fn string_tables_have_identical_keys_and_placeholders() {
    let t = html::string_table();
    let mut keys = BTreeSet::new();
    for (k, en, zh) in t {
        assert!(keys.insert(*k), "duplicate key {k}");
        assert!(!en.trim().is_empty() && !zh.trim().is_empty(), "{k} empty");
        assert_eq!(
            html::placeholders(en),
            html::placeholders(zh),
            "{k}: placeholders differ"
        );
        assert_ne!(en, zh, "{k}: zh not translated");
    }
    for code in html::reason_codes() {
        assert!(keys.contains(format!("r_{code}").as_str()), "reason {code}");
    }
    for p in PHASES {
        assert!(keys.contains(format!("ph_{p}").as_str()), "phase {p}");
        assert!(keys.contains(format!("phd_{p}").as_str()), "phase {p}");
    }
    // every reason code hl can write has words: the codes in the attribution source
    let src = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/trellis.rs"))
        .unwrap();
    let re = Regex::new(r#"(?:Some\(|unattributed\(r, [^,]+, )"((?:no|before|unresolved|inline|dispatch|unknown)_[a-z_]+)""#).unwrap();
    let mut found: BTreeSet<String> = re.captures_iter(&src).map(|c| c[1].to_string()).collect();
    found.extend([
        "before_archive_no_finish_evidence".into(),
        "before_finish_no_finish_evidence".into(),
    ]);
    for c in &found {
        assert!(
            html::reason_codes().contains(&c.as_str()),
            "reason {c} has no plain words"
        );
    }
}

#[test]
fn manifest_flags_and_unjoinable_otel_reach_data_health() {
    let mut s = store_live();
    let h = page(&s, Target::Task(CALC), Lang::En);
    let m = row_cells(&h, "data-health", "manifest").unwrap();
    assert!(m[1].contains('○') && m[2].contains("not recorded"), "{m:?}");
    s.put_manifest(
        LIVE,
        "h-test",
        r#"{"consistency":[{"check":"hooks_config_vs_otel_hook_registered"}],"plugins":[],"advisor":{"tool_available":true}}"#,
    )
    .unwrap();
    s.conn
        .execute(
            "UPDATE session_env SET json = json_merge_patch(json, '{\"no_request_id\":{\"events\":2,\"spans\":1}}') WHERE session_id = ?",
            [LIVE],
        )
        .unwrap();
    let h = page(&s, Target::Task(CALC), Lang::En);
    let m = row_cells(&h, "data-health", "manifest").unwrap();
    assert!(m[1].contains('▲'), "{m:?}");
    assert!(
        m[2].contains("hooks_config_vs_otel_hook_registered"),
        "{m:?}"
    );
    let j = row_cells(&h, "data-health", "otel_join").unwrap();
    assert!(
        j[1].contains('▲') && j[2].contains("2 events, 1 spans"),
        "{j:?}"
    );
}

#[test]
fn version_line_and_json_reports_carry_the_build_commit() {
    assert_eq!(
        hl::VERSION_LINE,
        format!("{} (commit {})", env!("CARGO_PKG_VERSION"), hl::COMMIT)
    );
    // a short hash or "unknown", never empty (the hash itself depends on the build)
    assert!(!hl::COMMIT.is_empty() && !hl::COMMIT.contains(' '));
    let s = store_live();
    let prices = Prices::load(None).unwrap();
    for out in [
        report::runs(&s, &prices, true).unwrap(),
        report::usage(&s, &prices, true).unwrap(),
    ] {
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["hl"]["commit"], hl::COMMIT);
        assert_eq!(v["hl"]["version"], env!("CARGO_PKG_VERSION"));
        assert!(v["prices_as_of"].is_string());
    }
}

#[test]
fn class_split_names_advisor_dominated_classes() {
    // live run: 69,029 of the 69,087 input tokens are advisor calls
    let s = store_live();
    let en = page(&s, Target::Task(CALC), Lang::En);
    let d = data_k(&en, "adv-dom");
    assert!(
        d.starts_with("input: 99.9% of these tokens (69,029 of 69,087) come from advisor calls"),
        "{d}"
    );
    // the live run has a real near-tie for most $: orchestration 30.1% vs advisor 29.8%
    assert!(
        data_k(&en, "where").starts_with("Where the money went: Most $: orchestration · orchestrator (30.1% of $) and advisor (29.8% of $) are roughly tied"),
        "{}",
        data_k(&en, "where")
    );
    let row = row_cells(&en, "data-class", "input").unwrap();
    assert_eq!(row[5], "69,029", "{row:?}");
    // the same sentence leads the bottom line's grey notes
    assert!(data_k(&en, "where").contains("69,029 of 69,087"));
    let zh = page(&s, Target::Task(CALC), Lang::Zh);
    assert!(data_k(&zh, "adv-dom").contains("69,087 个中的 69,029 个"));
    // no advisor: no sentence
    let h = page(&store_dsh_live(), Target::Task(CALC), Lang::En);
    assert!(!h.contains("data-k=\"adv-dom\""));
}

#[test]
fn zero_token_columns_are_hidden_with_a_note() {
    // dsh live: DeepSeek reports no cache writes at all; numbers still equal report task
    let s = store_dsh_live();
    for lang in LANGS {
        let h = page(&s, Target::Task(CALC), lang);
        for c in ["cache_write_5m", "cache_write_1h", "cache_write_unknown"] {
            assert!(!h.contains(&format!("data-c=\"{c}\"")), "{c} shown");
        }
        assert!(h.contains("data-c=\"cache_read\""));
        assert!(!h.contains("data-class=\"cache_write\""));
    }
    let h = page(&s, Target::Task(CALC), Lang::En);
    assert!(h.contains("Columns that are zero everywhere on this page are not shown: cache write (5 minutes), cache write (1 hour), cache write of unknown duration."));
    assert!(h.contains("Not shown, because they are zero everywhere on this page: cache write."));
    // the live run has 5m and 1h writes but none of unknown duration
    let h = page(&store_live(), Target::Task(CALC), Lang::En);
    assert!(
        h.contains("data-c=\"cache_write_1h\"") && !h.contains("data-c=\"cache_write_unknown\"")
    );
}

#[test]
fn commands_are_complete_and_never_truncated() {
    let all = store_all();
    let live = store_live();
    let dl = store_dsh_live();
    for lang in LANGS {
        for (h, name) in [
            (page(&all, Target::Task(HOME), lang), "home"),
            (page(&live, Target::Task(CALC), lang), "live"),
            (page(&dl, Target::Task(CALC), lang), "dsh"),
            (page(&dl, Target::Session(DSH_LIVE), lang), "dsh-s"),
        ] {
            assert!(
                !h.contains('…') && !h.contains("..."),
                "{name} {lang:?}: truncated text"
            );
            assert!(
                !h.contains("--session <id>") && !h.contains("manifest <session>"),
                "{name}"
            );
        }
    }
    // not finished: the full ingest + report commands, with this task's id and the page language
    let h = page(&live, Target::Task(CALC), Lang::En);
    let next = data_k(&h, "next");
    assert!(next.contains("hl ingest trellis <repo>/.trellis/tasks --repo <repo-name>; hl ingest cc <session.jsonl>; hl report html --task 10-05-calc-ops --lang en --out <page.html>"), "{next}");
    // known sessions are named in full
    let h = page(&dl, Target::Task(CALC), Lang::En);
    let a = row_cells(&h, "data-health", "attribution").unwrap();
    assert!(
        a[4].contains(&format!("hl report coverage --session {DSH_LIVE}")),
        "{a:?}"
    );
    let m = row_cells(&h, "data-health", "manifest").unwrap();
    assert!(m[4].contains(&format!("hl manifest {DSH_LIVE}")), "{m:?}");
    assert!(data_k(&h, "next").contains("hl ingest dsh <dsh-session-dir>"));
}

#[test]
fn page_shows_models_prices_session_times_and_a_timeline() {
    let s = store_live();
    let h = page(&s, Target::Task(CALC), Lang::En);
    let m = row_cells(&h, "data-model", "claude-opus-4-5").unwrap();
    assert_eq!(m[1], "27 request(s), 2 advisor call(s)", "{m:?}");
    assert!(m[2].contains("anthropic/claude-opus-4-5"), "{m:?}");
    assert_eq!(&m[3..8], ["4", "0.2", "5", "8", "20"], "{m:?}");
    // timeline: one row per request, collapsed without script
    let tl = Regex::new(r#"(?s)<details id="timeline"><summary>(.*?)</summary>(.*?)</details>"#)
        .unwrap();
    let c = tl.captures(&h).unwrap();
    assert!(text(&c[1]).contains("27 requests"), "{}", &c[1]);
    assert_eq!(c[2].matches("<tr>").count(), 1 + 27);
    // session start and duration
    let c = row_cells(&h, "data-session", LIVE).unwrap();
    assert!(c[11].starts_with("2026-10-06T00:44:27"), "{c:?}");
    assert!(c[12].contains(" s)"), "{c:?}");
    // the title is not stored; its length is
    assert!(
        data_k(&h, "title").starts_with("not stored ("),
        "{}",
        data_k(&h, "title")
    );
    // DeepSeek row shows the off-peak rate beside the peak one
    let h = page(&store_dsh_live(), Target::Task(CALC), Lang::En);
    let m = row_cells(&h, "data-model", "deepseek-official deepseek-flash").unwrap();
    assert!(
        m[2].contains("deepseek/deepseek-flash") && m[2].contains("off-peak"),
        "{m:?}"
    );
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let dst = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &dst);
        } else {
            std::fs::copy(e.path(), &dst).unwrap();
        }
    }
}

#[test]
fn completion_badge_never_claims_more_than_the_task_record() {
    // archived with every AC ticked: COMPLETED
    let h = page(&store_all(), Target::Task(HOME), Lang::En);
    let done = data_k(&h, "done");
    assert!(done.starts_with("✔ COMPLETED"), "{done}");
    // not archived: NOT FINISHED
    let h = page(&store_live(), Target::Task(CALC), Lang::En);
    let done = data_k(&h, "done");
    assert!(done.starts_with("■ NOT FINISHED"), "{done}");
    // archived with an unticked AC: not COMPLETED, the gap is named
    let d = tempfile::tempdir().unwrap();
    copy_dir(&fx("trellis/tasks"), d.path());
    let prd = d.path().join("archive/2026-10").join(HOME).join("prd.md");
    let text_ = std::fs::read_to_string(&prd).unwrap();
    std::fs::write(&prd, text_.replacen("- [x]", "- [ ]", 1)).unwrap();
    let mut s = Store::open_in_memory().unwrap();
    ingest::trellis_tasks(&mut s, d.path(), Some("demo-repo")).unwrap();
    ingest::cc(&mut s, &[fx("cc"), fx("otel")]).unwrap();
    for lang in LANGS {
        let h = page(&s, Target::Task(HOME), lang);
        let done = data_k(&h, "done");
        assert!(!done.contains("✔"), "{done}");
        match lang {
            Lang::En => assert!(
                done.starts_with("? COMPLETED, AC UNCLEAR")
                    && done.contains("only 6 of 7 acceptance criteria"),
                "{done}"
            ),
            Lang::Zh => assert!(
                done.starts_with("? 已完成，验收存疑") && done.contains("只勾了 6 条"),
                "{done}"
            ),
        }
    }
}
