//! `hl report html`: one self-contained HTML page for a Trellis task or a session, in English
//! or Chinese. Inline CSS and SVG only: no script, no external reference, no file path, no
//! timestamp of its own. Every number comes from the same query code as `hl report task` /
//! `hl report runs` (`crate::report`); this module only decides wording and layout.
//!
//! Visual language shared with agent-harness-bench `ahb report` (ahb/report_render.py): page
//! order Bottom line -> How to read -> 1..3 results and details -> 4 Data health -> 5 Glossary
//! -> 6 Method and sources; badges green / amber / grey and health green / yellow / red / grey,
//! each with a text label and a symbol (never colour alone); light theme, printable.

mod strings;

use crate::model::PHASES;
use crate::price::Prices;
use crate::report::{self, Agg, JoinStats, Run, SessionOutcome, TaskOutcome, ADVISOR_ROLE};
use crate::store::Store;
use anyhow::{bail, Result};
use duckdb::params;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

/// Every page string as (key, en, zh); see `strings.rs`.
pub fn string_table() -> &'static [(&'static str, &'static str, &'static str)] {
    strings::STRINGS
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    En,
    Zh,
}

impl Lang {
    pub fn parse(s: &str) -> Option<Lang> {
        match s {
            "en" => Some(Lang::En),
            "zh" => Some(Lang::Zh),
            _ => None,
        }
    }
}

/// What the page is about.
pub enum Target<'a> {
    Task(&'a str),
    Session(&'a str),
}

/// The page and its bottom line as plain text (for the terminal).
pub struct Page {
    pub html: String,
    pub summary: Vec<String>,
}

// ---- strings ------------------------------------------------------------------------------

fn tr(key: &str, lang: Lang) -> &'static str {
    match strings::STRINGS.iter().find(|(k, _, _)| *k == key) {
        Some((_, en, zh)) => match lang {
            Lang::En => en,
            Lang::Zh => zh,
        },
        None => panic!("hl report html: no string {key}"),
    }
}

/// Fill `{name}` placeholders in one pass (values are inserted verbatim, never re-scanned).
fn fill(template: &str, args: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len() + 32);
    let mut rest = template;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        match after.find('}') {
            Some(j)
                if after[..j]
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_') =>
            {
                let name = &after[..j];
                match args.iter().find(|(k, _)| *k == name) {
                    Some((_, v)) => out.push_str(v),
                    None => {
                        out.push('{');
                        out.push_str(name);
                        out.push('}');
                    }
                }
                rest = &after[j + 1..];
            }
            _ => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// The placeholder names of a template (for the string-table test).
pub fn placeholders(template: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut rest = template;
    while let Some(i) = rest.find('{') {
        let after = &rest[i + 1..];
        match after.find('}') {
            Some(j)
                if after[..j]
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_') =>
            {
                out.insert(after[..j].to_string());
                rest = &after[j + 1..];
            }
            _ => rest = after,
        }
    }
    out
}

fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&#39;"),
            _ => o.push(c),
        }
    }
    o
}

// ---- number formats -----------------------------------------------------------------------

/// Integer with thousands separators: 2,642,484.
pub fn int(n: i64) -> String {
    let s = n.unsigned_abs().to_string();
    let mut o = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            o.push(',');
        }
        o.push(c);
    }
    if n < 0 {
        format!("-{o}")
    } else {
        o
    }
}

/// US$ with 4 decimals, as the text reports print them: $11.7624.
pub fn dollars(x: f64) -> String {
    let s = format!("{:.4}", x.abs());
    let (i, f) = s.split_once('.').unwrap_or((&s, "0000"));
    let i = int(i.parse::<i64>().unwrap_or(0));
    format!(
        "{}${i}.{f}",
        if x < 0.0 && s != "0.0000" { "-" } else { "" }
    )
}

fn pct(x: Option<f64>) -> String {
    match x {
        Some(v) => format!("{:.1}%", v * 100.0),
        None => "—".into(),
    }
}

fn share(part: f64, total: f64) -> Option<f64> {
    (total > 0.0).then(|| part / total)
}

fn usd_cell(a: &Agg, lang: Lang) -> String {
    if a.unpriced > 0 && a.usd == 0.0 {
        // nothing priced: no partial sum at all, so no "$0" anywhere
        format!(
            "{}<br><span class=g>{}</span>",
            esc(tr("unpriced", lang)),
            esc(&fill(tr("unpriced_all", lang), &[("n", &int(a.unpriced))]))
        )
    } else if a.unpriced > 0 {
        format!(
            "{}<br><span class=g>{}</span>",
            esc(tr("unpriced", lang)),
            esc(&fill(
                tr("unpriced_part", lang),
                &[("part", &dollars(a.usd)), ("n", &int(a.unpriced))]
            ))
        )
    } else {
        esc(&dollars(a.usd))
    }
}

fn duration(s: i64, lang: Lang) -> String {
    let (h, m, sec) = (s / 3600, (s % 3600) / 60, s % 60);
    let (h, m, sec) = (h.to_string(), m.to_string(), sec.to_string());
    if s >= 3600 {
        fill(tr("dur_h", lang), &[("h", &h), ("m", &m), ("s", &sec)])
    } else if s >= 60 {
        fill(tr("dur_m", lang), &[("m", &m), ("s", &sec)])
    } else {
        fill(tr("dur_s", lang), &[("s", &sec)])
    }
}

fn wall_text(wall_s: Option<i64>, basis: &str, lang: Lang) -> String {
    match wall_s {
        Some(s) => fill(
            tr("wall_measured", lang),
            &[("d", &duration(s, lang)), ("s", &int(s))],
        ),
        None if basis.contains("before task.py start") => tr("wall_order", lang).into(),
        None if basis.starts_with("no task.py start/archive") => tr("wall_no_both", lang).into(),
        None if basis.starts_with("no task.py archive") => tr("wall_no_archive", lang).into(),
        None if basis.starts_with("no task.py start") => tr("wall_no_start", lang).into(),
        None => tr("unknown", lang).into(),
    }
}

fn short_id(id: &str) -> String {
    let n = if id.starts_with("session-") { 16 } else { 8 };
    id.chars().take(n).collect()
}

fn phase_name(p: &str, lang: Lang) -> String {
    if PHASES.contains(&p) {
        tr(&format!("ph_{p}"), lang).into()
    } else {
        p.into()
    }
}

fn role_known(r: &str) -> bool {
    matches!(
        r,
        "orchestrator" | "implement" | "check" | "research" | "advisor"
    )
}

fn role_name(r: &str, lang: Lang) -> String {
    if role_known(r) {
        tr(&format!("ro_{r}"), lang).into()
    } else {
        r.into()
    }
}

fn role_def(r: &str, lang: Lang) -> String {
    if role_known(r) {
        tr(&format!("rod_{r}"), lang).into()
    } else {
        fill(tr("rod_other", lang), &[("role", r)])
    }
}

const REASONS: [&str; 13] = [
    "no_active_task",
    "inline_without_task",
    "before_planning_evidence",
    "before_start_no_planning_evidence",
    "before_finish_evidence",
    "before_archive_no_finish_evidence",
    "before_finish_no_finish_evidence",
    "unresolved_task_ref",
    "no_transcript_position",
    "no_dispatch_found",
    "dispatch_without_task",
    "no_phase_evidence",
    "unknown_agent",
];

/// The unattributed reason codes hl writes (each has a plain-words entry `r_<code>`).
pub fn reason_codes() -> &'static [&'static str] {
    &REASONS
}

fn reason_words(code: &str, lang: Lang) -> String {
    if REASONS.contains(&code) {
        tr(&format!("r_{code}"), lang).into()
    } else {
        tr("r_other", lang).into()
    }
}

fn last_check_words(s: Option<&str>, lang: Lang) -> String {
    match s {
        Some("completed") => tr("lcs_completed", lang).into(),
        Some("inline") => tr("lcs_inline", lang).into(),
        Some("unknown") | None => tr("lcs_unknown", lang).into(),
        Some(x) => fill(tr("lcs_other", lang), &[("s", x)]),
    }
}

fn ac_text(c: Option<i64>, t: Option<i64>, lang: Lang) -> String {
    match (c, t) {
        (_, Some(0)) => tr("ac_none", lang).into(),
        (Some(c), Some(t)) => fill(
            tr("ac_of", lang),
            &[("c", &c.to_string()), ("t", &t.to_string())],
        ),
        _ => tr("unknown", lang).into(),
    }
}

// ---- model --------------------------------------------------------------------------------

struct SessInfo {
    id: String,
    harness: String,
    version: String,
    started: Option<String>,
    ended: Option<String>,
    fixture: bool,
    manifest: Option<serde_json::Value>,
    dsh: Option<(i64, i64, i64)>, // bad lines, calls without usage, semantics contradictions
}

impl SessInfo {
    fn label(&self) -> String {
        match self.harness.as_str() {
            "claude-code" => format!("Claude Code {}", self.version),
            "dsh" => format!("dsh ({})", self.version),
            h => format!("{h} {}", self.version),
        }
    }
    /// first to last record of the session
    fn duration(&self, lang: Lang) -> String {
        let ms = |x: &Option<String>| x.as_deref().and_then(crate::util::parse_ts_ms);
        match (ms(&self.started), ms(&self.ended)) {
            (Some(a), Some(b)) if b >= a => wall_text(Some((b - a) / 1000), "", lang),
            _ => "—".into(),
        }
    }
    fn is_dsh(&self) -> bool {
        self.harness == "dsh"
    }
}

/// One stacked-bar segment / where-table row.
struct Seg {
    phase: String,
    role: String,
    agg: Agg,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum St {
    Grey,
    Green,
    Yellow,
    Red,
}

impl St {
    fn key(self) -> &'static str {
        match self {
            St::Green => "green",
            St::Yellow => "yellow",
            St::Red => "red",
            St::Grey => "grey",
        }
    }
}

struct Item {
    key: &'static str,
    st: St,
    value: String,
    threshold: String,
    means: String,
    todo: String,
}

struct Model {
    task_mode: bool,
    id: String,
    asof: String,
    sessions: Vec<SessInfo>,
    outcome: Option<TaskOutcome>,
    /// task mode: per session of the task; session mode: per task of the session.
    /// (outcome row, $ requests, $ incl. advisor)
    per: Vec<(SessionOutcome, Agg, Agg)>,
    run: Option<Run>,
    detail: Vec<(String, String, String, Agg)>,
    by_phase: Vec<(String, Agg)>,
    total: Agg,
    advisor: Agg,
    all: Agg,
    segs: Vec<Seg>,
    advisor_by_phase: Vec<(String, Agg)>,
    unattr: Vec<(String, String, Agg)>,
    coverage: Vec<(String, i64, i64, i64)>,
    join: JoinStats,
    /// task id -> outcome (session mode: the tasks of the session)
    task_states: BTreeMap<String, TaskOutcome>,
    commit: String,
    /// task.json title length (hl stores no task text)
    title_chars: Option<i64>,
    models: Vec<ModelUse>,
    timeline: Vec<TlRow>,
    timeline_n: usize,
}

/// One request of the per-request timeline.
struct TlRow {
    ts: String,
    phase: String,
    role: String,
    model: String,
    tokens: i64,
    usd: Option<f64>,
    /// advisor calls inside the request: None when there were none
    adv_usd: Option<Option<f64>>,
}

const TIMELINE_MAX: usize = 2000;

/// (provider, model, requests, advisor calls)
type ModelUse = (Option<String>, String, i64, i64);

/// Models used under a filter on the attribution (`a.`) columns.
fn models_used(store: &Store, filter: &str, arg: &str) -> Result<Vec<ModelUse>> {
    let mut st = store.conn.prepare(&format!(
        "SELECT r.provider, COALESCE(r.model, ''), count(*), 0
         FROM attributions a JOIN llm_requests r USING (request_key) WHERE {filter} GROUP BY ALL
         UNION ALL
         SELECT NULL, COALESCE(s.model, ''), 0, count(*)
         FROM attributions a JOIN server_iterations s USING (request_key) WHERE {filter} GROUP BY ALL"
    ))?;
    let rows: Vec<ModelUse> = st
        .query_map(params![arg, arg], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<Result<_, _>>()?;
    let mut m: BTreeMap<(Option<String>, String), (i64, i64)> = BTreeMap::new();
    for (p, mo, n, a) in rows {
        let e = m.entry((p, mo)).or_default();
        e.0 += n;
        e.1 += a;
    }
    Ok(m.into_iter()
        .map(|((p, mo), (n, a))| (p, mo, n, a))
        .collect())
}

fn tokens_at(r: &duckdb::Row, from: usize) -> duckdb::Result<crate::model::Tokens> {
    let g =
        |i: usize| -> duckdb::Result<i64> { Ok(r.get::<_, Option<i64>>(from + i)?.unwrap_or(0)) };
    Ok(crate::model::Tokens {
        input: g(0)?,
        cache_read: g(1)?,
        cache_write_5m: g(2)?,
        cache_write_1h: g(3)?,
        cache_write_unknown: g(4)?,
        output: g(5)?,
    })
}

/// Requests under a filter, in time order, each priced like every report prices it.
fn timeline(
    store: &Store,
    prices: &Prices,
    filter: &str,
    arg: &str,
) -> Result<(Vec<TlRow>, usize)> {
    let mut adv: BTreeMap<String, Option<f64>> = BTreeMap::new();
    let mut st = store.conn.prepare(&format!(
        "SELECT s.request_key, COALESCE(s.model, ''), s.input, s.cache_read, s.cache_write_5m,
                s.cache_write_1h, s.cache_write_unknown, s.output
         FROM attributions a JOIN server_iterations s USING (request_key) WHERE {filter}
         ORDER BY s.request_key, s.idx"
    ))?;
    let it: Vec<(String, String, crate::model::Tokens)> = st
        .query_map(params![arg], |r| {
            Ok((r.get(0)?, r.get(1)?, tokens_at(r, 2)?))
        })?
        .collect::<Result<_, _>>()?;
    for (k, model, t) in it {
        let c = prices.request_cost(None, &model, &t);
        let e = adv.entry(k).or_insert(Some(0.0));
        *e = match (*e, c) {
            (Some(x), Some(y)) => Some(x + y),
            _ => None,
        };
    }
    let mut st = store.conn.prepare(&format!(
        "SELECT r.request_key, COALESCE(r.ts, ''), a.phase, a.role, COALESCE(r.model, ''), r.provider,
                r.input, r.cache_read, r.cache_write_5m, r.cache_write_1h, r.cache_write_unknown, r.output
         FROM attributions a JOIN llm_requests r USING (request_key) WHERE {filter}
         ORDER BY r.ts NULLS LAST, r.seq NULLS LAST, r.request_key"
    ))?;
    type Raw = (
        String,
        String,
        String,
        String,
        String,
        Option<String>,
        crate::model::Tokens,
    );
    let raw: Vec<Raw> = st
        .query_map(params![arg], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                tokens_at(r, 6)?,
            ))
        })?
        .collect::<Result<_, _>>()?;
    let n = raw.len();
    let rows = raw
        .into_iter()
        .take(TIMELINE_MAX)
        .map(|(k, ts, phase, role, model, provider, t)| TlRow {
            usd: prices.request_cost(provider.as_deref(), &model, &t),
            tokens: t.total_input() + t.output,
            adv_usd: adv.get(&k).copied(),
            ts,
            phase,
            role,
            model,
        })
        .collect();
    Ok((rows, n))
}

fn sess_info(store: &Store, ids: &[String]) -> Result<Vec<SessInfo>> {
    let mut out = Vec::new();
    for id in ids {
        let row = store
            .conn
            .query_row(
                "SELECT COALESCE(s.harness, '-'), COALESCE(s.cli_version, '-'), s.started_at, s.ended_at,
                        COALESCE(s.source_path, ''), m.json
                 FROM sessions s LEFT JOIN manifests m USING (manifest_hash) WHERE s.session_id = ?",
                params![id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, Option<String>>(5)?,
                    ))
                },
            )
            .ok();
        let dsh = store
            .conn
            .query_row(
                "SELECT COALESCE(bad_lines, 0), COALESCE(unmetered_failed_attempts, 0) + COALESCE(unmetered_title_calls, 0)
                        + COALESCE(unmetered_web_search_calls, 0), COALESCE(semantics_contradictions, 0)
                 FROM dsh_sessions WHERE session_id = ?",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .ok();
        let (harness, version, started, ended, path, man) =
            row.unwrap_or_else(|| ("-".into(), "-".into(), None, None, String::new(), None));
        // the path only decides the label; it is never written to the page
        let fixture = path.contains("tests/fixtures/") || path.contains("--fixture--");
        out.push(SessInfo {
            id: id.clone(),
            harness,
            version,
            started,
            ended,
            fixture,
            manifest: man.and_then(|j| serde_json::from_str(&j).ok()),
            dsh,
        });
    }
    Ok(out)
}

fn split_rows(detail: &[(String, String, String, Agg)]) -> (Vec<Seg>, Vec<(String, Agg)>) {
    let mut segs: BTreeMap<(usize, String), Agg> = BTreeMap::new();
    let mut adv: BTreeMap<usize, Agg> = BTreeMap::new();
    for (phase, role, _, a) in detail {
        let p = report::phase_idx(phase);
        if role == ADVISOR_ROLE {
            adv.entry(p).or_default().add(a);
        } else {
            segs.entry((p, role.clone())).or_default().add(a);
        }
    }
    let name = |p: usize| PHASES.get(p).copied().unwrap_or("?").to_string();
    (
        segs.into_iter()
            .map(|((p, role), agg)| Seg {
                phase: name(p),
                role,
                agg,
            })
            .collect(),
        adv.into_iter().map(|(p, a)| (name(p), a)).collect(),
    )
}

fn build(store: &Store, prices: &Prices, target: &Target) -> Result<Model> {
    let commit = crate::COMMIT.to_string();
    match target {
        Target::Task(id) => {
            let outcome = report::task_outcome(store, id)?;
            let mut per = Vec::new();
            for so in report::session_outcomes(store, true, id)? {
                let (req, adv) = report::task_session_spend(store, prices, id, &so.session_id)?;
                let mut all = req.clone();
                all.add(&adv);
                per.push((so, req, all));
            }
            let detail = report::rows(store, prices, "WHERE a.task_id = ?", &[id])?;
            // totals exactly as `hl report task` sums them
            let (mut total, mut advisor) = (Agg::default(), Agg::default());
            let mut by_phase: BTreeMap<usize, Agg> = BTreeMap::new();
            for (phase, role, _, a) in &detail {
                if role == ADVISOR_ROLE {
                    advisor.add(a);
                } else {
                    total.add(a);
                    by_phase.entry(report::phase_idx(phase)).or_default().add(a);
                }
            }
            let mut all = total.clone();
            all.add(&advisor);
            let coverage = report::task_coverage(store, id)?;
            let sids: Vec<String> = coverage.iter().map(|c| c.0.clone()).collect();
            let unattr = report::unattributed_by_reason(
                store,
                prices,
                "WHERE a.session_id IN (SELECT session_id FROM attributions WHERE task_id = ?)",
                &[id],
            )?;
            let (segs, advisor_by_phase) = split_rows(&detail);
            let title_chars: Option<i64> = store
                .conn
                .query_row(
                    "SELECT title_chars FROM trellis_tasks WHERE task_id = ?",
                    params![id],
                    |r| r.get(0),
                )
                .ok()
                .flatten();
            let (tl, tl_n) = timeline(store, prices, "a.task_id = ?", id)?;
            Ok(Model {
                title_chars,
                models: models_used(store, "a.task_id = ?", id)?,
                timeline: tl,
                timeline_n: tl_n,
                task_mode: true,
                id: id.to_string(),
                asof: prices.meta.as_of.clone(),
                sessions: sess_info(store, &sids)?,
                outcome: Some(outcome),
                per,
                run: None,
                by_phase: by_phase
                    .into_iter()
                    .map(|(p, a)| (PHASES[p].to_string(), a))
                    .collect(),
                detail,
                total,
                advisor,
                all,
                segs,
                advisor_by_phase,
                unattr,
                coverage,
                join: report::join_stats(store, Some(&sids))?,
                task_states: BTreeMap::new(),
                commit,
            })
        }
        Target::Session(sid) => {
            let Some(run) = report::load_run(store, prices, sid)? else {
                bail!("unknown session: {sid} (no attributed requests; see `hl report sessions`)");
            };
            let detail = report::rows(store, prices, "WHERE a.session_id = ?", &[sid])?;
            // totals exactly as `hl report runs` sums them
            let mut total = Agg::default();
            for a in run.phases.values() {
                total.add(a);
            }
            let advisor = run.advisor.clone();
            let mut all = total.clone();
            all.add(&advisor);
            let mut per = Vec::new();
            let mut task_states = BTreeMap::new();
            for so in report::session_outcomes(store, false, sid)? {
                let (req, adv) = report::task_session_spend(store, prices, &so.task_id, sid)?;
                let mut a = req.clone();
                a.add(&adv);
                if let Ok(o) = report::task_outcome(store, &so.task_id) {
                    task_states.insert(so.task_id.clone(), o);
                }
                per.push((so, req, a));
            }
            let (n, att): (i64, i64) = store.conn.query_row(
                "SELECT count(*), count(*) FILTER (WHERE phase <> 'unattributed') FROM attributions WHERE session_id = ?",
                params![sid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let unattr =
                report::unattributed_by_reason(store, prices, "WHERE a.session_id = ?", &[sid])?;
            let (segs, advisor_by_phase) = split_rows(&detail);
            let sids = vec![sid.to_string()];
            let (tl, tl_n) = timeline(store, prices, "a.session_id = ?", sid)?;
            Ok(Model {
                title_chars: None,
                models: models_used(store, "a.session_id = ?", sid)?,
                timeline: tl,
                timeline_n: tl_n,
                task_mode: false,
                id: sid.to_string(),
                asof: prices.meta.as_of.clone(),
                sessions: sess_info(store, &sids)?,
                outcome: None,
                per,
                by_phase: run
                    .phases
                    .iter()
                    .map(|(p, a)| (PHASES[*p].to_string(), a.clone()))
                    .collect(),
                run: Some(run),
                detail,
                total,
                advisor,
                all,
                segs,
                advisor_by_phase,
                unattr,
                coverage: vec![(sid.to_string(), n, att, n)],
                join: report::join_stats(store, Some(&sids))?,
                task_states,
                commit,
            })
        }
    }
}

// ---- judgements (fixed rules, fixed wording) ----------------------------------------------

const ATTRIBUTION_YELLOW: f64 = 0.95;
const ADVISOR_FLAG: f64 = 0.20;

impl Model {
    fn coverage_share(&self) -> (i64, i64, Option<f64>) {
        let n: i64 = self.coverage.iter().map(|c| c.1).sum();
        let att: i64 = self.coverage.iter().map(|c| c.2).sum();
        (n, att, share(att as f64, n as f64))
    }
    fn advisor_share(&self) -> Option<f64> {
        if self.all.unpriced > 0 {
            None
        } else {
            share(self.advisor.usd, self.all.usd)
        }
    }
    fn unattr_reasons(&self) -> Vec<(String, i64)> {
        let mut m: BTreeMap<String, i64> = BTreeMap::new();
        for (r, role, a) in &self.unattr {
            if role != ADVISOR_ROLE {
                *m.entry(r.clone()).or_default() += a.reqs;
            }
        }
        let mut v: Vec<_> = m.into_iter().collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        v
    }
    /// the session with the lowest attribution coverage (for a copyable command)
    fn worst_session(&self) -> String {
        self.coverage
            .iter()
            .min_by(|x, y| {
                let a = x.2 as f64 / x.1.max(1) as f64;
                let b = y.2 as f64 / y.1.max(1) as f64;
                a.total_cmp(&b)
            })
            .map(|c| c.0.clone())
            .unwrap_or_else(|| "<session-id>".into())
    }
    fn rework(&self) -> i64 {
        match (&self.outcome, &self.run) {
            (Some(o), _) => o.rework_rounds,
            (None, Some(r)) => r.rework_rounds,
            _ => 0,
        }
    }
    fn check_runs(&self) -> i64 {
        match (&self.outcome, &self.run) {
            (Some(o), _) => o.check_runs,
            (None, Some(r)) => r.check_runs,
            _ => 0,
        }
    }
    /// bar segments: requests by phase · role, then all advisor calls as one segment
    fn bar(&self) -> Vec<(String, String, &Agg)> {
        let mut v: Vec<(String, String, &Agg)> = self
            .segs
            .iter()
            .map(|s| (s.phase.clone(), s.role.clone(), &s.agg))
            .collect();
        if self.advisor.reqs > 0 {
            v.push((ADVISOR_ROLE.into(), ADVISOR_ROLE.into(), &self.advisor));
        }
        v
    }
}

fn seg_label(phase: &str, role: &str, lang: Lang) -> String {
    if phase == ADVISOR_ROLE {
        tr("seg_advisor_all", lang).into()
    } else if phase == role {
        phase_name(phase, lang)
    } else {
        format!("{} · {}", phase_name(phase, lang), role_name(role, lang))
    }
}

fn health(m: &Model, lang: Lang) -> Vec<Item> {
    let mut items = Vec::new();
    let t = |k: &str| tr(k, lang).to_string();
    // data source
    {
        let fixture = m.sessions.iter().any(|s| s.fixture);
        let unknown_commit = m.commit == "unknown";
        let list: Vec<String> = m
            .sessions
            .iter()
            .map(|s| {
                let mut h = s.label();
                if s.fixture {
                    h = format!("{h}, {}", t("src_fixture"));
                }
                fill(
                    tr("src_session", lang),
                    &[("id", &short_id(&s.id)), ("harness", &h)],
                )
            })
            .collect();
        let st = if fixture || unknown_commit {
            St::Yellow
        } else {
            St::Green
        };
        let (mut means, mut todo) = (Vec::new(), Vec::new());
        if fixture {
            means.push(t("hm_data_source_fixture"));
            todo.push(t("ht_data_source_fixture"));
        }
        if unknown_commit {
            means.push(t("hm_data_source_commit"));
            todo.push(t("ht_data_source_commit"));
        }
        if means.is_empty() {
            means.push(t("hm_data_source_green"));
        }
        items.push(Item {
            key: "data_source",
            st,
            value: fill(
                tr("hv_data_source", lang),
                &[
                    ("version", env!("CARGO_PKG_VERSION")),
                    ("commit", &m.commit),
                    ("asof", &m.asof),
                    ("sessions", &list.join(tr("semi", lang))),
                ],
            ),
            threshold: t("hth_data_source"),
            means: means.join(" "),
            todo: todo.join(" "),
        });
    }
    // OTel join and token mismatches
    {
        let j = &m.join;
        let all_dsh = !m.sessions.is_empty() && m.sessions.iter().all(|s| s.is_dsh());
        let total = j.joined + j.otel_only + j.transcript_only;
        let not_joinable = j.no_rid_events + j.no_rid_spans;
        let (st, value) = if all_dsh {
            (St::Grey, t("hv_otel_dsh"))
        } else if j.otel == 0 && not_joinable == 0 {
            (St::Grey, t("hv_otel_none"))
        } else {
            let st = if j.joined == total && not_joinable == 0 && total > 0 {
                St::Green
            } else {
                St::Yellow
            };
            (
                st,
                fill(
                    tr("hv_otel_join", lang),
                    &[
                        ("joined", &int(j.joined)),
                        ("total", &int(total)),
                        ("share", &pct(share(j.joined as f64, total as f64))),
                        ("oo", &int(j.otel_only)),
                        ("to", &int(j.transcript_only)),
                        ("ne", &int(j.no_rid_events)),
                        ("ns", &int(j.no_rid_spans)),
                    ],
                ),
            )
        };
        items.push(Item {
            key: "otel_join",
            st,
            value,
            threshold: t("hth_otel_join"),
            means: t(&format!("hm_otel_join_{}", st.key())),
            todo: match st {
                St::Yellow => t("ht_otel_join_yellow"),
                St::Grey if !all_dsh => t("ht_otel_join_grey"),
                _ => String::new(),
            },
        });
        let mm = j.mismatches.len() as i64;
        let st = if j.joined == 0 {
            St::Grey
        } else if mm > 0 {
            St::Red
        } else {
            St::Green
        };
        items.push(Item {
            key: "token_mismatch",
            st,
            value: if st == St::Grey {
                "—".into()
            } else {
                fill(tr("hv_token_mismatch", lang), &[("n", &int(mm))])
            },
            threshold: t("hth_token_mismatch"),
            means: t(&format!("hm_token_mismatch_{}", st.key())),
            todo: if st == St::Red {
                t("ht_token_mismatch_red")
            } else {
                String::new()
            },
        });
    }
    // attribution coverage
    {
        let (n, att, sh) = m.coverage_share();
        let reasons = m.unattr_reasons();
        let rs: Vec<String> = reasons
            .iter()
            .take(3)
            .map(|(r, k)| format!("{} × {}", reason_words(r, lang), int(*k)))
            .collect();
        let st = match sh {
            None => St::Grey,
            Some(x) if x < ATTRIBUTION_YELLOW => St::Yellow,
            _ => St::Green,
        };
        let sep = if lang == Lang::Zh { "：" } else { ": " };
        items.push(Item {
            key: "attribution",
            st,
            value: fill(
                tr("hv_attribution", lang),
                &[
                    ("att", &int(att)),
                    ("n", &int(n)),
                    ("share", &pct(sh)),
                    ("un", &int(n - att)),
                    (
                        "reasons",
                        &if rs.is_empty() {
                            String::new()
                        } else {
                            format!("{sep}{}", rs.join(tr("semi", lang)))
                        },
                    ),
                ],
            ),
            threshold: t("hth_attribution"),
            means: if st == St::Grey {
                String::new()
            } else {
                t(&format!("hm_attribution_{}", st.key()))
            },
            todo: if st == St::Yellow {
                fill(
                    tr("ht_attribution_yellow", lang),
                    &[(
                        "cmd",
                        &format!("hl report coverage --session {}", m.worst_session()),
                    )],
                )
            } else {
                String::new()
            },
        });
    }
    // unpriced
    {
        let u = m.all.unpriced;
        let models: Vec<String> = m.all.unpriced_models.iter().cloned().collect();
        let st = if u > 0 { St::Red } else { St::Green };
        items.push(Item {
            key: "unpriced",
            st,
            value: fill(
                tr("hv_unpriced", lang),
                &[
                    ("n", &int(u)),
                    (
                        "models",
                        &if models.is_empty() {
                            String::new()
                        } else {
                            format!(" ({})", models.join(tr("semi", lang)))
                        },
                    ),
                ],
            ),
            threshold: t("hth_unpriced"),
            means: t(&format!("hm_unpriced_{}", st.key())),
            todo: if u > 0 {
                t("ht_unpriced_red")
            } else {
                String::new()
            },
        });
    }
    // manifest
    {
        let recorded: Vec<&serde_json::Value> = m
            .sessions
            .iter()
            .filter_map(|s| s.manifest.as_ref())
            .collect();
        let flags: Vec<String> = recorded
            .iter()
            .flat_map(|v| v["consistency"].as_array().cloned().unwrap_or_default())
            .map(|f| f["check"].as_str().unwrap_or("?").to_string())
            .collect();
        let st = if recorded.is_empty() {
            St::Grey
        } else if flags.is_empty() {
            St::Green
        } else {
            St::Yellow
        };
        items.push(Item {
            key: "manifest",
            st,
            value: if recorded.is_empty() {
                t("hv_manifest_none")
            } else {
                fill(
                    tr("hv_manifest", lang),
                    &[
                        ("k", &int(recorded.len() as i64)),
                        ("n", &int(m.sessions.len() as i64)),
                        ("f", &int(flags.len() as i64)),
                        (
                            "names",
                            &if flags.is_empty() {
                                String::new()
                            } else {
                                format!(" ({})", flags.join(tr("sep", lang)))
                            },
                        ),
                    ],
                ) + &manifest_summaries(m, lang)
            },
            threshold: t("hth_manifest"),
            means: t(&format!("hm_manifest_{}", st.key())),
            todo: match st {
                St::Yellow => fill(
                    tr("ht_manifest_yellow", lang),
                    &[(
                        "cmd",
                        &format!(
                            "hl manifest diff <declared.toml> {}",
                            m.sessions
                                .iter()
                                .find(|s| s.manifest.is_some())
                                .map(|s| s.id.as_str())
                                .unwrap_or("<session-id>")
                        ),
                    )],
                ),
                St::Grey => fill(
                    tr("ht_manifest_grey", lang),
                    &[(
                        "cmd",
                        &format!(
                            "hl manifest {}",
                            m.sessions
                                .iter()
                                .find(|s| s.manifest.is_none())
                                .map(|s| s.id.as_str())
                                .unwrap_or("<session-id>")
                        ),
                    )],
                ),
                _ => String::new(),
            },
        });
    }
    items
}

/// One line per recorded manifest: counts only, never names or paths.
fn manifest_summaries(m: &Model, lang: Lang) -> String {
    let count = |v: &serde_json::Value| -> String {
        match v {
            serde_json::Value::Array(a) => int(a.len() as i64),
            serde_json::Value::Object(o) => int(o.len() as i64),
            _ => "—".into(),
        }
    };
    let mut out = String::new();
    for s in &m.sessions {
        let Some(v) = &s.manifest else { continue };
        let adv = match v["advisor"]["tool_available"].as_bool() {
            Some(true) => tr("yes", lang),
            Some(false) => tr("no", lang),
            None => "—",
        };
        out.push_str(tr("semi", lang));
        out.push_str(&fill(
            tr("hv_manifest_sum", lang),
            &[
                ("sid", &short_id(&s.id)),
                ("plugins", &count(&v["plugins"])),
                ("hooks", &count(&v["hooks"])),
                ("agents", &count(&v["agents"])),
                ("skills", &count(&v["skills"])),
                ("adv", adv),
            ],
        ));
    }
    out
}

/// Ingest warnings need the store; kept apart so `health` stays a function of the model.
fn ingest_item(store: &Store, m: &Model, lang: Lang) -> Result<Item> {
    let ids: Vec<String> = m.sessions.iter().map(|s| s.id.clone()).collect();
    let count = |table: &str| -> Result<i64> {
        let mut n = 0;
        for id in &ids {
            n += store.conn.query_row(
                &format!("SELECT count(*) FROM {table} WHERE session_id = ?"),
                params![id],
                |r| r.get::<_, i64>(0),
            )?;
        }
        Ok(n)
    };
    let w = count("ingest_warnings")?;
    let d = count("ingest_duplicates")?;
    let (b, u, c) = m
        .sessions
        .iter()
        .filter_map(|s| s.dsh)
        .fold((0, 0, 0), |a, x| (a.0 + x.0, a.1 + x.1, a.2 + x.2));
    let st = if w + d + b + u + c > 0 {
        St::Yellow
    } else {
        St::Green
    };
    Ok(Item {
        key: "ingest",
        st,
        value: fill(
            tr("hv_ingest", lang),
            &[
                ("w", &int(w)),
                ("d", &int(d)),
                ("b", &int(b)),
                ("u", &int(u)),
                ("c", &int(c)),
            ],
        ),
        threshold: tr("hth_ingest", lang).into(),
        means: tr(&format!("hm_ingest_{}", st.key()), lang).into(),
        todo: if st == St::Yellow {
            tr("ht_ingest_yellow", lang).into()
        } else {
            String::new()
        },
    })
}

/// Two segments closer than this share of the total are reported as roughly tied.
const NEAR_TIE: f64 = 0.02;

/// Index of the largest value and, when the runner-up is within [`NEAR_TIE`] of the total,
/// the runner-up's index. Ties on the value go to the earlier segment.
fn leader(vals: &[f64], total: f64) -> Option<(usize, Option<usize>)> {
    let mut idx: Vec<usize> = (0..vals.len()).collect();
    idx.sort_by(|x, y| vals[*y].total_cmp(&vals[*x]).then(x.cmp(y)));
    let first = *idx.first()?;
    let second = idx
        .get(1)
        .copied()
        .filter(|&j| total > 0.0 && (vals[first] - vals[j]) / total < NEAR_TIE);
    Some((first, second))
}

/// The bottom line's "where the money went" sentences for segments (label, $, tokens), and
/// the indices of the segments they name.
fn where_lines(
    segs: &[(String, f64, i64)],
    total_usd: f64,
    total_tok: i64,
    priced: bool,
    lang: Lang,
) -> (Vec<String>, Vec<usize>) {
    let f = |k: &str, a: &[(&str, &str)]| fill(tr(k, lang), a);
    let toks: Vec<f64> = segs.iter().map(|s| s.2 as f64).collect();
    let usds: Vec<f64> = segs.iter().map(|s| s.1).collect();
    let tt = total_tok as f64;
    let ts = |i: usize| pct(share(toks[i], tt));
    let us = |i: usize| pct(share(usds[i], total_usd));
    let Some(tl) = leader(&toks, tt) else {
        return (vec![tr("where_none", lang).to_string()], vec![]);
    };
    let mut named = vec![tl.0];
    named.extend(tl.1);
    let tok_line = |with_usd: bool| match tl.1 {
        Some(j) => f(
            "w_tok_tie",
            &[
                ("seg", &segs[tl.0].0),
                ("ts", &ts(tl.0)),
                ("seg2", &segs[j].0),
                ("ts2", &ts(j)),
            ],
        ),
        None if with_usd => f(
            "w_tok",
            &[("seg", &segs[tl.0].0), ("ts", &ts(tl.0)), ("us", &us(tl.0))],
        ),
        None => f("w_tok_only", &[("seg", &segs[tl.0].0), ("ts", &ts(tl.0))]),
    };
    if !priced {
        return (
            vec![tok_line(false), tr("w_unpriced", lang).to_string()],
            named,
        );
    }
    let ul = leader(&usds, total_usd).unwrap_or((tl.0, None));
    if ul.1.is_none() && tl.1.is_none() && ul.0 == tl.0 {
        let i = ul.0;
        return (
            vec![f(
                "where_same",
                &[("seg", &segs[i].0), ("us", &us(i)), ("ts", &ts(i))],
            )],
            named,
        );
    }
    let usd_line = match ul.1 {
        Some(j) => f(
            "w_usd_tie",
            &[
                ("seg", &segs[ul.0].0),
                ("us", &us(ul.0)),
                ("seg2", &segs[j].0),
                ("us2", &us(j)),
            ],
        ),
        None => f(
            "w_usd",
            &[("seg", &segs[ul.0].0), ("us", &us(ul.0)), ("ts", &ts(ul.0))],
        ),
    };
    for i in std::iter::once(ul.0).chain(ul.1) {
        if !named.contains(&i) {
            named.push(i);
        }
    }
    (vec![usd_line, tok_line(true)], named)
}

/// A sentence for each token class whose tokens come mostly (>= 90%) from advisor calls.
fn advisor_dominance(m: &Model, lang: Lang) -> Vec<String> {
    if m.advisor.reqs == 0 {
        return Vec::new();
    }
    let (a, adv) = (&m.all, &m.advisor);
    let classes = [
        ("input", a.t.input, adv.t.input),
        ("cache_read", a.t.cache_read, adv.t.cache_read),
        ("cache_write", a.t.cache_write(), adv.t.cache_write()),
        ("output", a.t.output, adv.t.output),
    ];
    let mut out = Vec::new();
    for (i, (k, n, an)) in classes.into_iter().enumerate() {
        if n > 0 && an as f64 / n as f64 >= 0.9 {
            let us = if a.unpriced == 0 {
                pct(share(adv.usd_class[i], a.usd_class[i]))
            } else {
                "—".into()
            };
            out.push(fill(
                tr("cl_adv_dom", lang),
                &[
                    ("cls", tr(&format!("cls_{k}"), lang)),
                    ("share", &pct(share(an as f64, n as f64))),
                    ("n", &int(an)),
                    ("total", &int(n)),
                    ("us", &us),
                ],
            ));
        }
    }
    out
}

// ---- bottom line --------------------------------------------------------------------------

struct Bottom {
    badge: Option<(&'static str, &'static str)>, // (css class, string key)
    done: Vec<String>,                           // first: answer; then: check line
    cost: Vec<String>,
    where_: Vec<String>,
    unusual: Vec<String>,
    unusual_terms: String,
    next: Vec<String>,
    data: String,
    overall: St,
}

fn bottom(m: &Model, items: &[Item], lang: Lang) -> Bottom {
    let t = |k: &str| tr(k, lang).to_string();
    let f = |k: &str, a: &[(&str, &str)]| fill(tr(k, lang), a);
    let mut b = Bottom {
        badge: None,
        done: Vec::new(),
        cost: Vec::new(),
        where_: Vec::new(),
        unusual: Vec::new(),
        unusual_terms: String::new(),
        next: Vec::new(),
        data: String::new(),
        overall: St::Green,
    };
    // completed?
    let mut ac_gap = None;
    let mut open = false;
    if let Some(o) = &m.outcome {
        let status = o.status.clone().unwrap_or_else(|| t("unknown"));
        let (c, tt) = (o.ac_checked, o.ac_total);
        if o.archived {
            match (c, tt) {
                (Some(c), Some(tt)) if tt > 0 && c < tt => {
                    b.badge = Some(("inconc", "badge_unclear"));
                    b.done.push(f(
                        "done_ac_gap",
                        &[
                            ("status", &status),
                            ("ac_c", &c.to_string()),
                            ("ac_t", &tt.to_string()),
                        ],
                    ));
                    ac_gap = Some((c, tt));
                }
                (_, Some(0)) | (_, None) => {
                    b.badge = Some(("adopt", "badge_done"));
                    b.done.push(f("done_no_ac", &[("status", &status)]));
                }
                (_, Some(tt)) => {
                    b.badge = Some(("adopt", "badge_done"));
                    b.done.push(f(
                        "done_full",
                        &[("status", &status), ("ac_t", &tt.to_string())],
                    ));
                }
            }
        } else {
            open = true;
            b.badge = Some(("blocked", "badge_open"));
            b.done.push(f(
                "done_open",
                &[("status", &status), ("ac", &ac_text(c, tt, lang))],
            ));
        }
        b.done.push(if o.check_runs > 0 {
            f(
                "check_line",
                &[
                    ("n", &o.check_runs.to_string()),
                    (
                        "status",
                        &last_check_words(
                            o.last_check.as_deref().or(m
                                .per
                                .iter()
                                .rev()
                                .find_map(|(so, _, _)| so.last_check.as_deref())),
                            lang,
                        ),
                    ),
                ],
            )
        } else {
            t("check_none")
        });
    } else if let Some(r) = &m.run {
        let s = &m.sessions[0];
        let bench = match (&r.run_id, &r.variant) {
            (None, None) => String::new(),
            (run, var) => f(
                "ran_bench",
                &[
                    ("run", run.as_deref().unwrap_or("—")),
                    ("variant", var.as_deref().unwrap_or("—")),
                ],
            ),
        };
        let tasks: Vec<String> = r
            .tasks
            .iter()
            .map(|id| {
                let state = match m.task_states.get(id) {
                    Some(o) if o.archived => f(
                        "state_done",
                        &[("ac", &ac_text(o.ac_checked, o.ac_total, lang))],
                    ),
                    Some(o) => f(
                        "state_open",
                        &[
                            ("status", o.status.as_deref().unwrap_or(tr("unknown", lang))),
                            ("ac", &ac_text(o.ac_checked, o.ac_total, lang)),
                        ],
                    ),
                    None => t("unknown"),
                };
                f("ran_task", &[("id", id), ("state", &state)])
            })
            .collect();
        b.done.push(f(
            "ran_line",
            &[
                ("harness", &s.label()),
                ("bench", &bench),
                (
                    "tasks",
                    &if tasks.is_empty() {
                        t("none")
                    } else {
                        tasks.join(tr("semi", lang))
                    },
                ),
                ("im", &r.implement_runs.to_string()),
                ("ch", &r.check_runs.to_string()),
                ("rw", &r.rework_rounds.to_string()),
            ],
        ));
    }
    // cost
    let a = &m.all;
    let n_req = int(m.total.reqs);
    if a.unpriced > 0 && a.usd == 0.0 {
        b.cost.push(f(
            "cost_unpriced_all",
            &[("n", &int(m.total.reqs + m.advisor.reqs))],
        ));
    } else if a.unpriced > 0 {
        b.cost.push(f(
            "cost_unpriced",
            &[
                ("u", &int(a.unpriced)),
                ("n", &int(m.total.reqs + m.advisor.reqs)),
                ("part", &dollars(a.usd)),
            ],
        ));
    } else {
        b.cost.push(if m.advisor.reqs > 0 {
            f(
                "cost_total",
                &[
                    ("all", &dollars(a.usd)),
                    ("req", &dollars(m.total.usd)),
                    ("n", &n_req),
                    ("adv", &dollars(m.advisor.usd)),
                    ("k", &int(m.advisor.reqs)),
                ],
            )
        } else {
            f(
                "cost_total_noadv",
                &[("all", &dollars(a.usd)), ("n", &n_req)],
            )
        });
        let anthropic =
            !a.price_keys.is_empty() && a.price_keys.iter().all(|k| k.starts_with("anthropic/"));
        b.cost.push(if a.has_off_peak {
            f(
                "basis_offpeak",
                &[("asof", &m.asof), ("off", &dollars(a.usd_off_peak))],
            )
        } else if anthropic {
            f("basis_anthropic", &[("asof", &m.asof)])
        } else {
            f("basis_generic", &[("asof", &m.asof)])
        });
    }
    // where
    let bar = m.bar();
    let priced = a.unpriced == 0 && a.usd > 0.0;
    let segs: Vec<(String, f64, i64)> = bar
        .iter()
        .map(|(p, r, x)| (seg_label(p, r, lang), x.usd, x.tokens()))
        .collect();
    let (lines, named) = where_lines(&segs, a.usd, a.tokens(), priced, lang);
    b.where_.extend(lines);
    if priced {
        let class_usd: f64 = a.usd_class.iter().sum();
        b.where_.push(f(
            "where_cache",
            &[
                ("ts", &pct(share(a.t.cache_read as f64, a.tokens() as f64))),
                ("us", &pct(share(a.usd_class[1], class_usd))),
            ],
        ));
    }
    b.where_.extend(advisor_dominance(m, lang));
    // define the terms the bottom line uses, where it uses them
    let mut cost_terms = vec![t("def_request")];
    if m.advisor.reqs > 0 {
        cost_terms.push(format!(
            "{} = {}",
            role_name(ADVISOR_ROLE, lang),
            role_def(ADVISOR_ROLE, lang)
        ));
    }
    b.cost
        .push(f("terms", &[("items", &cost_terms.join(tr("semi", lang)))]));
    let mut where_terms: Vec<String> = Vec::new();
    for (phase, role, _) in named.iter().map(|i| &bar[*i]) {
        let items = if phase == ADVISOR_ROLE {
            vec![format!(
                "{} = {}",
                role_name(ADVISOR_ROLE, lang),
                role_def(ADVISOR_ROLE, lang)
            )]
        } else {
            vec![
                format!(
                    "{} = {}",
                    phase_name(phase, lang),
                    tr(&format!("phd_{phase}"), lang)
                ),
                format!("{} = {}", role_name(role, lang), role_def(role, lang)),
            ]
        };
        for x in items {
            if !where_terms.contains(&x) {
                where_terms.push(x);
            }
        }
    }
    if !where_terms.is_empty() {
        b.where_.push(f(
            "terms",
            &[("items", &where_terms.join(tr("semi", lang)))],
        ));
    }
    b.unusual_terms = f("terms", &[("items", &t("def_attributed"))]);
    // unusual
    let rework = m.rework();
    let (_, _, cov) = m.coverage_share();
    let adv_share = m.advisor_share();
    let low_cov = cov.is_some_and(|c| c < ATTRIBUTION_YELLOW);
    let adv_flag = adv_share.is_some_and(|s| s > ADVISOR_FLAG);
    let no_check = m.outcome.is_some() && m.check_runs() == 0;
    if a.unpriced > 0 {
        b.unusual.push(f("un_unpriced", &[("n", &int(a.unpriced))]));
    }
    if rework > 0 {
        b.unusual
            .push(f("un_rework", &[("n", &rework.to_string())]));
    }
    if low_cov {
        b.unusual.push(f("un_unattr", &[("cov", &pct(cov))]));
    }
    if adv_flag {
        b.unusual
            .push(f("un_advisor", &[("share", &pct(adv_share))]));
    }
    if let Some((c, tt)) = ac_gap {
        b.unusual.push(f(
            "un_ac_gap",
            &[("c", &c.to_string()), ("t", &tt.to_string())],
        ));
    }
    if no_check {
        b.unusual.push(t("un_no_check"));
    }
    if b.unusual.is_empty() {
        b.unusual.push(f(
            "un_none",
            &[("cov", &pct(cov)), ("adv", &pct(adv_share.or(Some(0.0))))],
        ));
    }
    // data health
    let overall = items
        .iter()
        .map(|i| i.st)
        .filter(|s| *s != St::Grey)
        .max()
        .unwrap_or(St::Green);
    let problems: Vec<String> = items
        .iter()
        .filter(|i| matches!(i.st, St::Yellow | St::Red))
        .map(|i| t(&format!("hk_{}", i.key)))
        .collect();
    b.overall = overall;
    b.data = f(
        "data_line",
        &[
            ("status", &t(&format!("overall_{}", overall.key()))),
            (
                "problems",
                &if problems.is_empty() {
                    String::new()
                } else {
                    f(
                        "data_problems",
                        &[("items", &problems.join(tr("sep", lang)))],
                    )
                },
            ),
        ],
    );
    // next, in priority order
    let st_of = |k: &str| items.iter().find(|i| i.key == k).map(|i| i.st);
    if a.unpriced > 0 {
        let models: Vec<String> = a.unpriced_models.iter().cloned().collect();
        b.next.push(f(
            "nx_unpriced",
            &[("models", &models.join(tr("semi", lang)))],
        ));
    }
    if st_of("token_mismatch") == Some(St::Red) {
        b.next.push(t("nx_mismatch"));
    }
    if open {
        let mut cmds =
            vec!["hl ingest trellis <repo>/.trellis/tasks --repo <repo-name>".to_string()];
        if m.sessions.iter().any(|s| !s.is_dsh()) {
            cmds.push("hl ingest cc <session.jsonl>".into());
        }
        if m.sessions.iter().any(|s| s.is_dsh()) {
            cmds.push("hl ingest dsh <dsh-session-dir>".into());
        }
        cmds.push(format!(
            "hl report html --task {} --lang {} --out <page.html>",
            m.id,
            if lang == Lang::Zh { "zh" } else { "en" }
        ));
        b.next
            .push(f("nx_open", &[("cmds", &cmds.join(tr("semi", lang)))]));
    }
    if let Some((c, tt)) = ac_gap {
        b.next.push(f(
            "nx_ac_gap",
            &[("c", &c.to_string()), ("t", &tt.to_string())],
        ));
    }
    if no_check {
        b.next.push(t("nx_no_check"));
    }
    if rework > 0 {
        let sid = m
            .per
            .iter()
            .find(|(so, _, _)| so.rework_rounds > 0)
            .map(|(so, _, _)| so.session_id.clone())
            .unwrap_or_else(|| m.worst_session());
        b.next.push(f(
            "nx_rework",
            &[("cmd", &format!("hl report coverage --session {sid}"))],
        ));
    }
    if adv_flag {
        b.next.push(f("nx_advisor", &[("share", &pct(adv_share))]));
    }
    if low_cov {
        b.next.push(t("nx_unattr"));
    }
    if b.next.is_empty() {
        b.next.push(if m.task_mode {
            f("nx_compare_task", &[("id", &m.id)])
        } else {
            t("nx_compare_session")
        });
    }
    if m.sessions.iter().any(|s| s.fixture) {
        b.next.push(t("nx_fixture"));
    }
    b
}

// ---- HTML -----------------------------------------------------------------------------------

const PHASE_COLORS: [(&str, &str); 8] = [
    ("planning", "#cfe3f6"),
    ("orchestration", "#ffe1a8"),
    ("implement", "#c6e8c1"),
    ("check", "#d9cdf3"),
    ("rework", "#f7c6c6"),
    ("finish", "#e3e3e3"),
    ("advisor", "#f4a259"),
    ("unattributed", "#ffffff"),
];

fn color(phase: &str) -> &'static str {
    PHASE_COLORS
        .iter()
        .find(|(p, _)| *p == phase)
        .map(|(_, c)| *c)
        .unwrap_or("#eeeeee")
}

fn short_phase(p: &str) -> &str {
    match p {
        "orchestration" => "orch.",
        "unattributed" => "unattr.",
        "planning" => "plan",
        x => x,
    }
}

/// Same stylesheet as ahb report, plus `.n2` for compact numeric tables.
const CSS: &str = r#"
*{box-sizing:border-box}body{font:15px/1.5 -apple-system,"Segoe UI","PingFang SC","Microsoft YaHei",sans-serif;color:#1d1d1f;
background:#fff;max-width:1060px;margin:24px auto;padding:0 20px}h1{font-size:24px;margin:0 0 4px}h2{font-size:19px;margin:30px 0 8px;
border-bottom:1px solid #ddd;padding-bottom:4px}.sub{color:#666;font-size:13px}.g{color:#777;font-size:12px;font-weight:normal}
.box{border:2px solid #333;border-radius:8px;padding:12px 16px;margin:14px 0;background:#fafafa}.how{border:1px solid #bbb;background:#fdfdf6}
.box p{margin:6px 0}.badge{display:inline-block;font-weight:700;font-size:13px;padding:1px 8px;border-radius:4px;border:2px solid;margin-right:6px;white-space:nowrap}
.adopt{background:#e3f5e1;border-color:#2e7d32;color:#1b5e20}.reject{background:#fde4e4;border-color:#c62828;color:#8e0000}
.inconc{background:#fff4d6;border-color:#b7791f;color:#7a4f00}.blocked{background:#e8e8e8;border-color:#555;color:#222}
.st{display:inline-block;font-weight:700;font-size:12px;padding:0 6px;border-radius:3px;white-space:nowrap}
.st-green{background:#e3f5e1;color:#1b5e20}.st-yellow{background:#fff4d6;color:#7a4f00}.st-red{background:#fde4e4;color:#8e0000}
.st-grey{background:#eee;color:#444}table{border-collapse:collapse;margin:8px 0;width:100%}th,td{border:1px solid #ccc;padding:4px 7px;
text-align:left;vertical-align:top;font-size:13.5px}th{background:#f2f2f2}td.n{text-align:right;font-variant-numeric:tabular-nums;white-space:nowrap}
.cmp{border-left:5px solid #999;padding:4px 12px;margin:10px 0}.cmp.adopt-l{border-color:#2e7d32}.cmp.reject-l{border-color:#c62828}
.cmp.inconc-l{border-color:#b7791f}.cmp.blocked-l{border-color:#555}ul{margin:6px 0 6px 20px;padding:0}li{margin:3px 0}
svg text{font:12px sans-serif;fill:#1d1d1f}details{margin:10px 0}summary{cursor:pointer;font-weight:600}.mono{font-family:ui-monospace,Menlo,monospace;font-size:12px}
@media print{body{margin:0;max-width:none}.box{break-inside:avoid}h2{break-after:avoid}details{display:block}}
.n2 td,.n2 th{font-size:12.5px;padding:3px 5px}ol{margin:6px 0 6px 22px;padding:0}tr.sum td{font-weight:600;background:#fafafa}
"#;

fn swatch(phase: &str) -> String {
    let border = match phase {
        "advisor" => "2px solid #9a4a0a",
        "unattributed" => "1px dashed #666",
        _ => "1px solid #666",
    };
    format!(
        "<span style=\"display:inline-block;width:11px;height:11px;border:{border};background:{};margin-right:5px\"></span>",
        color(phase)
    )
}

fn svg_bars(m: &Model, lang: Lang) -> String {
    let bar = m.bar();
    if bar.is_empty() {
        return String::new();
    }
    let (left, width, bar_h, gap) = (90.0, 600.0, 26.0, 14.0);
    let priced = m.all.unpriced == 0 && m.all.usd > 0.0;
    let mut o = String::new();
    let h = 20.0 + 2.0 * (bar_h + gap);
    let _ = write!(
        o,
        "<svg viewBox=\"0 0 {} {h}\" width=\"100%\" role=\"img\" aria-label=\"{}\">",
        left + width + 120.0,
        esc(&format!(
            "{} / {}",
            tr("chart_usd", lang),
            tr("chart_tokens", lang)
        ))
    );
    let mut y = 10.0;
    for metric in ["usd", "tokens"] {
        let label = tr(&format!("chart_{metric}"), lang);
        let _ = write!(
            o,
            "<text x=\"{}\" y=\"{}\" text-anchor=\"end\" font-weight=\"bold\">{}</text>",
            left - 8.0,
            y + 17.0,
            esc(label)
        );
        if metric == "usd" && !priced {
            let _ = write!(
                o,
                "<text x=\"{left}\" y=\"{}\">{}</text>",
                y + 17.0,
                esc(tr("chart_unpriced", lang))
            );
            y += bar_h + gap;
            continue;
        }
        let total = if metric == "usd" {
            m.all.usd
        } else {
            m.all.tokens() as f64
        };
        let mut x = left;
        for (phase, role, a) in &bar {
            let v = if metric == "usd" {
                a.usd
            } else {
                a.tokens() as f64
            };
            let w = if total > 0.0 { width * v / total } else { 0.0 };
            if w <= 0.0 {
                continue;
            }
            let key = if phase == ADVISOR_ROLE {
                "advisor"
            } else {
                phase.as_str()
            };
            let stroke = match key {
                "advisor" => "stroke=\"#9a4a0a\" stroke-width=\"2.5\"",
                "unattributed" => "stroke=\"#666\" stroke-dasharray=\"4 3\"",
                _ => "stroke=\"#fff\"",
            };
            let sh = share(v, total);
            let tip = format!(
                "{}: {} ({})",
                seg_label(phase, role, lang),
                if metric == "usd" {
                    dollars(v)
                } else {
                    int(v as i64)
                },
                pct(sh)
            );
            let _ = write!(
                o,
                "<rect x=\"{x:.1}\" y=\"{y}\" width=\"{w:.1}\" height=\"{bar_h}\" fill=\"{}\" {stroke}><title>{}</title></rect>",
                color(key),
                esc(&tip)
            );
            let lbl = format!("{} {:.0}%", short_phase(key), sh.unwrap_or(0.0) * 100.0);
            if w > 6.6 * lbl.chars().count() as f64 + 6.0 {
                let _ = write!(
                    o,
                    "<text x=\"{:.1}\" y=\"{}\">{}</text>",
                    x + 4.0,
                    y + 17.0,
                    esc(&lbl)
                );
            }
            x += w;
        }
        let tot = if metric == "usd" {
            dollars(total)
        } else {
            int(total as i64)
        };
        let _ = write!(
            o,
            "<text x=\"{:.1}\" y=\"{}\" font-weight=\"bold\">{}</text>",
            x + 6.0,
            y + 17.0,
            esc(&tot)
        );
        y += bar_h + gap;
    }
    o.push_str("</svg>");
    let mut seen: Vec<&str> = Vec::new();
    for (phase, _, _) in &bar {
        let k = if phase == ADVISOR_ROLE {
            "advisor"
        } else {
            phase.as_str()
        };
        if !seen.contains(&k) {
            seen.push(k);
        }
    }
    let legend: Vec<String> = seen
        .iter()
        .map(|k| {
            let name = if *k == "advisor" {
                tr("seg_advisor_all", lang).to_string()
            } else {
                phase_name(k, lang)
            };
            let sh = short_phase(k);
            let label = if sh != *k {
                format!("{sh} = {name}")
            } else {
                name
            };
            format!(
                "<span style=\"white-space:nowrap;margin-right:10px\">{}{}</span>",
                swatch(k),
                esc(&label)
            )
        })
        .collect();
    format!("{o}<div class=\"g\">{}</div>", legend.join(" "))
}

fn col_val(a: &Agg, c: &str) -> i64 {
    match c {
        "reqs" => a.reqs,
        "input" => a.t.input,
        "cache_read" => a.t.cache_read,
        "cache_write_5m" => a.t.cache_write_5m,
        "cache_write_1h" => a.t.cache_write_1h,
        "cache_write_unknown" => a.t.cache_write_unknown,
        "output" => a.t.output,
        _ => 0,
    }
}

fn th(label: &str, unit: Option<&str>) -> String {
    match unit {
        Some(u) => format!("<th>{}<br><span class=g>{}</span></th>", esc(label), esc(u)),
        None => format!("<th>{}</th>", esc(label)),
    }
}

fn rate_cells(r: &crate::price::Rate) -> String {
    [
        r.input,
        r.cache_read,
        r.cache_write_5m,
        r.cache_write_1h,
        r.output,
    ]
    .iter()
    .map(|x| format!("<td class=n>{x}</td>"))
    .collect()
}

/// Models used on the page and the price row each was priced with.
fn models_table(m: &Model, prices: &Prices, lang: Lang) -> String {
    let t = |k: &str| tr(k, lang).to_string();
    let mut o = format!(
        "<h3 style=\"font-size:15px;margin:14px 0 2px\">{}</h3><p class=g>{}</p><table class=n2><tr>{}{}{}{}{}{}{}{}{}</tr>\n",
        esc(&t("md_title")),
        esc(&t("md_note")),
        th(&t("md_model"), None),
        th(&t("md_uses"), None),
        th(&t("md_row"), None),
        th(&t("cls_input"), Some("US$/M")),
        th(&t("cls_cache_read"), Some("US$/M")),
        th(&t("d_cw5"), Some("US$/M")),
        th(&t("d_cw1h"), Some("US$/M")),
        th(&t("cls_output"), Some("US$/M")),
        th(&t("md_asof"), None),
    );
    for (p, model, n, a) in &m.models {
        let name = match p {
            Some(p) if !p.is_empty() => format!("{p} {model}"),
            _ => model.clone(),
        };
        let uses = fill(tr("md_uses_v", lang), &[("r", &int(*n)), ("a", &int(*a))]);
        match prices.keyed_entry_for(p.as_deref(), model) {
            Some((k, e)) => {
                let off = e
                    .off_peak
                    .as_ref()
                    .map(|op| {
                        let r = &op.rate;
                        format!(
                            "<br><span class=g>{}</span>",
                            esc(&fill(
                                tr("md_offpeak", lang),
                                &[(
                                    "rate",
                                    &format!(
                                        "{} / {} / {} / {} / {}",
                                        r.input,
                                        r.cache_read,
                                        r.cache_write_5m,
                                        r.cache_write_1h,
                                        r.output
                                    ),
                                )],
                            ))
                        )
                    })
                    .unwrap_or_default();
                let _ = writeln!(
                    o,
                    "<tr data-model=\"{}\"><td class=mono>{}</td><td>{}</td><td class=mono>{}{off}</td>{}<td>{}</td></tr>",
                    esc(&name),
                    esc(&name),
                    esc(&uses),
                    esc(k),
                    rate_cells(&e.rate),
                    esc(e.as_of.as_deref().unwrap_or(&prices.meta.as_of)),
                );
            }
            None => {
                let _ = writeln!(
                    o,
                    "<tr data-model=\"{}\"><td class=mono>{}</td><td>{}</td><td colspan=7>{}</td></tr>",
                    esc(&name),
                    esc(&name),
                    esc(&uses),
                    esc(&t("md_none")),
                );
            }
        }
    }
    o.push_str("</table>\n");
    o
}

/// Every request in time order, collapsed (no script: a `<details>` element).
fn timeline_html(m: &Model, lang: Lang) -> String {
    let t = |k: &str| tr(k, lang).to_string();
    if m.timeline.is_empty() {
        return String::new();
    }
    let cap = if m.timeline_n > m.timeline.len() {
        fill(tr("tl_cap", lang), &[("k", &int(m.timeline.len() as i64))])
    } else {
        String::new()
    };
    let mut o = format!(
        "<details id=\"timeline\"><summary>{}</summary><p class=g>{}</p><table class=n2><tr>{}{}{}{}{}{}{}</tr>\n",
        esc(&fill(
            tr("tl_title", lang),
            &[("n", &int(m.timeline_n as i64)), ("cap", &cap)]
        )),
        esc(&t("tl_note")),
        th(&t("tl_time"), None),
        th(&t("d_phase"), None),
        th(&t("d_role"), None),
        th(&t("md_model"), None),
        th(&t("seg_tokens"), None),
        th(&t("d_usd"), None),
        th(&t("tl_adv"), None),
    );
    let money = |x: Option<f64>| x.map(dollars).unwrap_or_else(|| t("unpriced"));
    for r in &m.timeline {
        let ts = r.ts.replace('T', " ");
        let ts = ts.split('.').next().unwrap_or(&ts).trim_end_matches('Z');
        let _ = writeln!(
            o,
            "<tr><td class=mono>{}</td><td>{}</td><td>{}</td><td class=mono>{}</td><td class=n>{}</td><td class=n>{}</td><td class=n>{}</td></tr>",
            esc(ts),
            esc(&r.phase),
            esc(&r.role),
            esc(&r.model),
            int(r.tokens),
            esc(&money(r.usd)),
            esc(&r.adv_usd.map(money).unwrap_or_default()),
        );
    }
    o.push_str("</table></details>\n");
    o
}

fn render(store: &Store, prices: &Prices, m: &Model, lang: Lang) -> Result<Page> {
    let t = |k: &str| tr(k, lang).to_string();
    let f = |k: &str, a: &[(&str, &str)]| fill(tr(k, lang), a);
    let mut items = health(m, lang);
    items.push(ingest_item(store, m, lang)?);
    let b = bottom(m, &items, lang);
    let mut o = String::new();
    let title = if m.task_mode {
        f("title_task", &[("id", &m.id)])
    } else {
        f("title_session", &[("id", &m.id)])
    };
    let _ = writeln!(
        o,
        "<!doctype html>\n<html lang=\"{}\"><head><meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\n<title>{}</title><style>{CSS}</style></head><body>",
        if lang == Lang::Zh { "zh-CN" } else { "en" },
        esc(&title)
    );
    let _ = writeln!(o, "<h1>{}</h1>", esc(&title));
    let subtitle = if m.task_mode {
        f(
            "subtitle_task",
            &[
                ("sessions", &int(m.sessions.len() as i64)),
                ("requests", &int(m.total.reqs)),
                ("asof", &m.asof),
            ],
        )
    } else {
        f(
            "subtitle_session",
            &[
                ("harness", &m.sessions[0].label()),
                ("requests", &int(m.total.reqs)),
                (
                    "tasks",
                    &int(m.run.as_ref().map(|r| r.tasks.len()).unwrap_or(0) as i64),
                ),
                ("asof", &m.asof),
            ],
        )
    };
    let _ = writeln!(
        o,
        "<div class=\"sub\">{}</div>\n<div class=\"sub\">{}</div>",
        esc(&subtitle),
        esc(&t("sub_hl"))
    );

    // bottom line
    let _ = writeln!(
        o,
        "<section class=\"box\" id=\"bottom-line\"><h2 style=\"margin-top:4px\">{}</h2>",
        esc(&t("h_bottom"))
    );
    let badge = b
        .badge
        .map(|(c, k)| format!("<span class=\"badge {c}\">{}</span>", esc(&t(k))))
        .unwrap_or_default();
    let q = if m.task_mode { "bl_done" } else { "bl_ran" };
    let _ = write!(
        o,
        "<p data-k=\"done\">{badge}<b>{}</b> {}",
        esc(&t(q)),
        esc(b.done.first().map(String::as_str).unwrap_or(""))
    );
    for x in b.done.iter().skip(1) {
        let _ = write!(o, "<br><span class=g>{}</span>", esc(x));
    }
    o.push_str("</p>\n");
    let _ = write!(
        o,
        "<p data-k=\"cost\"><b>{}</b>{}",
        esc(&(t("bl_cost") + &t("colon"))),
        esc(&b.cost[0])
    );
    for x in b.cost.iter().skip(1) {
        let _ = write!(o, "<br><span class=g>{}</span>", esc(x));
    }
    o.push_str("</p>\n");
    let _ = write!(
        o,
        "<p data-k=\"where\"><b>{}</b>{}",
        esc(&(t("bl_where") + &t("colon"))),
        esc(&b.where_[0])
    );
    for x in b.where_.iter().skip(1) {
        let _ = write!(o, "<br><span class=g>{}</span>", esc(x));
    }
    o.push_str("</p>\n");
    let _ = writeln!(
        o,
        "<p data-k=\"unusual\"><b>{}</b> {}<br><span class=g>{}</span></p>",
        esc(&t("bl_unusual")),
        esc(&b.unusual.join(" ")),
        esc(&b.unusual_terms)
    );
    let _ = write!(
        o,
        "<div data-k=\"next\"><b>{}</b><ol>",
        esc(&(t("bl_next") + &t("colon")))
    );
    for x in &b.next {
        let _ = write!(o, "<li>{}</li>", esc(x));
    }
    o.push_str("</ol></div>\n");
    let _ = writeln!(
        o,
        "<p><span class=\"st st-{}\">{}</span> {}</p></section>",
        b.overall.key(),
        esc(&t(&format!("st_{}", b.overall.key()))),
        esc(&b.data)
    );

    // how to read
    let _ = write!(
        o,
        "<section class=\"box how\" id=\"how-to-read\"><h2 style=\"margin-top:4px\">{}</h2><ul>",
        esc(&t("h_how"))
    );
    for k in [
        if m.task_mode {
            "how_1"
        } else {
            "how_1_session"
        },
        "how_2",
        "how_3",
        "how_4",
        "how_5",
        "how_6",
        "how_7",
    ] {
        let _ = write!(o, "<li>{}</li>", t(k));
    }
    o.push_str("</ul></section>\n");

    // 1. outcome
    if let Some(oc) = &m.outcome {
        let _ = writeln!(
            o,
            "<section id=\"outcome\"><h2>{}</h2><table><tr><th>{}</th><th>{}</th><th>{}</th></tr>",
            esc(&t("h_outcome")),
            esc(&t("o_item")),
            esc(&t("o_value")),
            esc(&t("o_def"))
        );
        let yn = |x: bool| t(if x { "yes" } else { "no" });
        let ac = match (oc.ac_checked, oc.ac_total) {
            (Some(c), Some(tt)) => format!("{c} / {tt}"),
            _ => "—".into(),
        };
        let rows: Vec<(&str, &str, String)> = vec![
            (
                "status",
                "o_status",
                oc.status.clone().unwrap_or_else(|| "—".into()),
            ),
            (
                "title",
                "o_title",
                m.title_chars
                    .map(|n| f("title_value", &[("n", &int(n))]))
                    .unwrap_or_else(|| "—".into()),
            ),
            ("archived", "o_archived", yn(oc.archived)),
            ("ac", "o_ac", ac),
            ("check_runs", "o_check_runs", oc.check_runs.to_string()),
            (
                "last_check",
                "o_last_check",
                match oc.last_check.as_deref() {
                    None => "—".into(),
                    x => last_check_words(x, lang),
                },
            ),
            (
                "verdict",
                "o_verdict",
                if oc.verdict == "unknown" {
                    t("unknown")
                } else {
                    oc.verdict.clone()
                },
            ),
            ("implement_runs", "o_impl", oc.implement_runs.to_string()),
            ("rework_rounds", "o_rework", oc.rework_rounds.to_string()),
            ("wall", "o_wall", wall_text(oc.wall_s, &oc.wall_basis, lang)),
            ("sessions", "o_sessions", oc.sessions.to_string()),
        ];
        for (k, label, v) in rows {
            let def = format!("od{}", &label[1..]);
            let _ = writeln!(
                o,
                "<tr><td>{}</td><td data-k=\"{k}\">{}</td><td class=g>{}</td></tr>",
                esc(&t(label)),
                esc(&v),
                esc(&t(&def))
            );
        }
        o.push_str("</table>\n");
        let _ = writeln!(
            o,
            "<h3 style=\"font-size:15px;margin:14px 0 2px\">{}</h3><table class=n2><tr>{}{}{}{}{}{}{}{}{}{}{}{}{}</tr>",
            esc(&t("ps_title")),
            th(&t("ps_session"), None),
            th(&t("ps_harness"), None),
            th(&t("ps_impl"), Some(&t("pu_impl"))),
            th(&t("ps_check"), Some(&t("pu_impl"))),
            th(&t("ps_rework"), Some(&t("pu_rework"))),
            th(&t("ps_last"), Some(&t("pu_last"))),
            th(&t("ps_reqs"), Some(&t("pu_reqs"))),
            th(&t("ps_usd"), None),
            th(&t("ps_usd_all"), None),
            th(&t("ps_active"), Some(&t("pu_active"))),
            th(&t("ps_wall"), Some(&t("pu_wall"))),
            th(&t("ps_start"), Some(&t("pu_start"))),
            th(&t("ps_dur"), Some(&t("pu_dur"))),
        );
        for (so, req, all) in &m.per {
            let si = m.sessions.iter().find(|s| s.id == so.session_id);
            let h = m
                .sessions
                .iter()
                .find(|s| s.id == so.session_id)
                .map(|s| s.label())
                .unwrap_or_else(|| "—".into());
            let _ = writeln!(
                o,
                "<tr data-session=\"{}\"><td class=mono>{}</td><td>{}</td><td class=n>{}</td><td class=n>{}</td><td class=n>{}</td><td>{}</td><td class=n>{}</td><td class=n>{}</td><td class=n>{}</td><td class=n>{}</td><td>{}</td><td class=mono>{}</td><td>{}</td></tr>",
                esc(&so.session_id),
                esc(&so.session_id),
                esc(&h),
                so.implement_runs,
                so.check_runs,
                so.rework_rounds,
                esc(&last_check_words(so.last_check.as_deref(), lang)),
                int(so.requests),
                usd_cell(req, lang),
                usd_cell(all, lang),
                esc(&so
                    .active_s
                    .map(|s| wall_text(Some(s), "", lang))
                    .unwrap_or_else(|| "—".into())),
                esc(&wall_text(so.wall_s, &so.wall_basis, lang)),
                esc(si.and_then(|s| s.started.as_deref()).unwrap_or("—")),
                esc(&si.map(|s| s.duration(lang)).unwrap_or_else(|| "—".into())),
            );
        }
        let _ = writeln!(
            o,
            "</table><p class=g>{}</p></section>",
            esc(&t("ps_scope"))
        );
    } else if let Some(r) = &m.run {
        let s = &m.sessions[0];
        let _ = writeln!(
            o,
            "<section id=\"outcome\"><h2>{}</h2><table><tr><th>{}</th><th>{}</th><th>{}</th></tr>",
            esc(&t("h_outcome_session")),
            esc(&t("o_item")),
            esc(&t("o_value")),
            esc(&t("o_def"))
        );
        let rows: Vec<(&str, &str, String)> = vec![
            ("harness", "so_harness", s.label()),
            (
                "bench",
                "so_bench",
                format!(
                    "{} · {}",
                    r.run_id.as_deref().unwrap_or("—"),
                    r.variant.as_deref().unwrap_or("—")
                ),
            ),
            (
                "time",
                "so_time",
                format!(
                    "{} → {} ({})",
                    s.started.as_deref().unwrap_or("—"),
                    s.ended.as_deref().unwrap_or("—"),
                    s.duration(lang)
                ),
            ),
            (
                "counts",
                "so_counts",
                format!(
                    "{} · {} · {}",
                    r.implement_runs, r.check_runs, r.rework_rounds
                ),
            ),
        ];
        for (k, label, v) in rows {
            let def = format!("sod{}", &label[2..]);
            let _ = writeln!(
                o,
                "<tr><td>{}</td><td data-k=\"{k}\">{}</td><td class=g>{}</td></tr>",
                esc(&t(label)),
                esc(&v),
                esc(&t(&def))
            );
        }
        o.push_str("</table>\n");
        let _ = write!(
            o,
            "<h3 style=\"font-size:15px;margin:14px 0 2px\">{}</h3>",
            esc(&t("so_tasks_title"))
        );
        if m.per.is_empty() {
            let _ = write!(o, "<p>{}</p>", esc(&t("so_no_tasks")));
        } else {
            let _ = writeln!(
                o,
                "<table class=n2><tr>{}{}{}{}{}{}{}{}{}{}{}{}</tr>",
                th(&t("so_task"), None),
                th(&t("o_status"), None),
                th(&t("o_archived"), None),
                th(&t("o_ac"), None),
                th(&t("ps_impl"), Some(&t("pu_impl"))),
                th(&t("ps_check"), Some(&t("pu_impl"))),
                th(&t("ps_rework"), Some(&t("pu_rework"))),
                th(&t("ps_last"), Some(&t("pu_last"))),
                th(&t("ps_reqs"), Some(&t("pu_reqs"))),
                th(&t("ps_usd"), None),
                th(&t("ps_usd_all"), None),
                th(&t("ps_wall"), Some(&t("pu_wall"))),
            );
            for (so, req, all) in &m.per {
                let st = m.task_states.get(&so.task_id);
                let _ = writeln!(
                    o,
                    "<tr data-task=\"{}\"><td class=mono>{}</td><td>{}</td><td>{}</td><td class=n>{}</td><td class=n>{}</td><td class=n>{}</td><td class=n>{}</td><td>{}</td><td class=n>{}</td><td class=n>{}</td><td class=n>{}</td><td>{}</td></tr>",
                    esc(&so.task_id),
                    esc(&so.task_id),
                    esc(st.and_then(|x| x.status.as_deref()).unwrap_or("—")),
                    esc(&st.map(|x| t(if x.archived { "yes" } else { "no" })).unwrap_or_else(|| "—".into())),
                    esc(&st
                        .and_then(|x| x.ac_checked.zip(x.ac_total))
                        .map(|(c, tt)| format!("{c} / {tt}"))
                        .unwrap_or_else(|| "—".into())),
                    so.implement_runs,
                    so.check_runs,
                    so.rework_rounds,
                    esc(&last_check_words(so.last_check.as_deref(), lang)),
                    int(so.requests),
                    usd_cell(req, lang),
                    usd_cell(all, lang),
                    esc(&wall_text(so.wall_s, &so.wall_basis, lang)),
                );
            }
            o.push_str("</table>");
        }
        o.push_str("</section>\n");
    }

    // 2. where the money and tokens go
    let _ = writeln!(
        o,
        "<section id=\"where\"><h2>{}</h2><p class=g>{}</p>",
        esc(&t("h_where")),
        esc(&t(if m.task_mode {
            "where_intro_task"
        } else {
            "where_intro_session"
        }))
    );
    o.push_str(&svg_bars(m, lang));
    let a = &m.all;
    let tok_all = a.tokens() as f64;
    let priced = a.unpriced == 0;
    let ushare = |x: &Agg| {
        if priced {
            pct(share(x.usd, a.usd))
        } else {
            "—".into()
        }
    };
    let _ = writeln!(
        o,
        "\n<table><tr>{}{}{}{}{}{}</tr>",
        th(&t("seg_col"), None),
        th(&t("seg_reqs"), Some(&t("segu_reqs"))),
        th(&t("seg_tokens"), Some(&t("segu_tokens"))),
        th(&t("seg_tshare"), None),
        th(&t("seg_usd"), Some(&t("segu_usd"))),
        th(&t("seg_ushare"), None),
    );
    let row = |o: &mut String, key: &str, label: String, ag: &Agg| {
        let _ = writeln!(
            o,
            "<tr data-seg=\"{}\"><td>{}{}</td><td class=n>{}</td><td class=n>{}</td><td class=n>{}</td><td class=n>{}</td><td class=n>{}</td></tr>",
            esc(key),
            swatch(key.split('|').next().unwrap_or("")),
            esc(&label),
            int(ag.reqs),
            int(ag.tokens()),
            pct(share(ag.tokens() as f64, tok_all)),
            usd_cell(ag, lang),
            ushare(ag)
        );
    };
    for s in &m.segs {
        row(
            &mut o,
            &format!("{}|{}", s.phase, s.role),
            seg_label(&s.phase, &s.role, lang),
            &s.agg,
        );
    }
    for (p, ag) in &m.advisor_by_phase {
        row(
            &mut o,
            &format!("advisor|{p}"),
            f("seg_advisor", &[("phase", &phase_name(p, lang))]),
            ag,
        );
    }
    let _ = writeln!(
        o,
        "<tr class=sum><td>{}</td><td class=n>{}</td><td class=n>{}</td><td class=n>100.0%</td><td class=n data-k=\"usd-all\">{}</td><td class=n>{}</td></tr></table>",
        esc(&t("seg_total")),
        int(m.total.reqs + m.advisor.reqs),
        int(a.tokens()),
        usd_cell(a, lang),
        if priced { "100.0%" } else { "—" }
    );
    // legends: define each phase and role where it appears
    let mut phases: Vec<&str> = m.segs.iter().map(|s| s.phase.as_str()).collect();
    phases.dedup();
    let mut roles: Vec<&str> = m.segs.iter().map(|s| s.role.as_str()).collect();
    if m.advisor.reqs > 0 {
        roles.push(ADVISOR_ROLE);
    }
    let roles: Vec<&str> = roles
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let pl: Vec<String> = phases
        .iter()
        .map(|p| {
            format!(
                "{} = {}",
                phase_name(p, lang),
                tr(&format!("phd_{p}"), lang)
            )
        })
        .collect();
    let rl: Vec<String> = roles
        .iter()
        .map(|r| format!("{} = {}", role_name(r, lang), role_def(r, lang)))
        .collect();
    let _ = writeln!(
        o,
        "<p class=g>{}<br>{}</p>",
        esc(&f(
            "phases_legend",
            &[("items", &pl.join(tr("semi", lang)))]
        )),
        esc(&f("roles_legend", &[("items", &rl.join(tr("semi", lang)))]))
    );
    // by class: requests and advisor calls together, with the advisor part beside it
    let class_usd: f64 = a.usd_class.iter().sum();
    let adv = &m.advisor;
    let with_adv = adv.reqs > 0;
    let _ = writeln!(
        o,
        "<h3 style=\"font-size:15px;margin:14px 0 2px\">{}</h3><table><tr>{}{}{}{}{}{}</tr>",
        esc(&t("cl_title")),
        th(&t("cl_col"), None),
        th(&t("seg_tokens"), None),
        th(&t("seg_tshare"), None),
        th(&t("seg_usd"), Some(&t("segu_usd"))),
        th(&t("seg_ushare"), None),
        if with_adv {
            th(&t("cl_adv_tokens"), None) + &th(&t("cl_adv_usd"), None)
        } else {
            String::new()
        },
    );
    let classes = [
        ("input", a.t.input, adv.t.input, 0),
        ("cache_read", a.t.cache_read, adv.t.cache_read, 1),
        ("cache_write", a.t.cache_write(), adv.t.cache_write(), 2),
        ("output", a.t.output, adv.t.output, 3),
    ];
    let mut zero_classes = Vec::new();
    for (k, n, an, i) in classes {
        if n == 0 {
            zero_classes.push(t(&format!("cls_{k}")));
            continue;
        }
        let (u, us, au) = if priced {
            (
                dollars(a.usd_class[i]),
                pct(share(a.usd_class[i], class_usd)),
                dollars(adv.usd_class[i]),
            )
        } else {
            ("—".into(), "—".into(), "—".into())
        };
        let adv_cells = if with_adv {
            format!("<td class=n>{}</td><td class=n>{au}</td>", int(an))
        } else {
            String::new()
        };
        let _ = writeln!(
            o,
            "<tr data-class=\"{k}\"><td>{}<br><span class=g>{}</span></td><td class=n>{}</td><td class=n>{}</td><td class=n>{}</td><td class=n>{}</td>{adv_cells}</tr>",
            esc(&t(&format!("cls_{k}"))),
            esc(&t(&format!("clsd_{k}"))),
            int(n),
            pct(share(n as f64, tok_all)),
            u,
            us
        );
    }
    if a.reasoning > 0 {
        let _ = writeln!(
            o,
            "<tr data-class=\"reasoning\"><td>{}<br><span class=g>{}</span></td><td class=n>{}</td><td class=n>({})</td><td class=n>—</td><td class=n>—</td>{}</tr>",
            esc(&t("cls_reasoning")),
            esc(&t("clsd_reasoning")),
            int(a.reasoning),
            pct(share(a.reasoning as f64, tok_all)),
            if with_adv { "<td class=n>—</td><td class=n>—</td>" } else { "" },
        );
    }
    o.push_str("</table>");
    for x in advisor_dominance(m, lang) {
        let _ = write!(o, "<p data-k=\"adv-dom\">{}</p>", esc(&x));
    }
    if !zero_classes.is_empty() {
        let _ = write!(
            o,
            "<p class=g>{}</p>",
            esc(&f(
                "cl_hidden",
                &[("items", &zero_classes.join(tr("sep", lang)))]
            ))
        );
    }
    let _ = writeln!(o, "<p class=g>{}</p></section>", esc(&t("cl_note")));

    // 3. details
    let cmd = if m.task_mode {
        format!("hl report task {}", m.id)
    } else {
        "hl report runs".to_string()
    };
    // token columns that are zero everywhere on the page (totals are sums of non-negative rows)
    let cols: Vec<(&str, &str, Option<&str>)> = [
        ("reqs", "d_reqs", Some("segu_reqs")),
        ("input", "d_input", None),
        ("cache_read", "d_cache_read", None),
        ("cache_write_5m", "d_cw5", Some("du_cw5")),
        ("cache_write_1h", "d_cw1h", Some("du_cw1h")),
        ("cache_write_unknown", "d_cwu", Some("du_cwu")),
        ("output", "d_output", None),
    ]
    .into_iter()
    .filter(|(c, _, _)| *c == "reqs" || col_val(&m.all, c) != 0)
    .collect();
    let hidden: Vec<String> = [
        ("input", "d_input"),
        ("cache_read", "d_cache_read"),
        ("cache_write_5m", "dh_cw5"),
        ("cache_write_1h", "dh_cw1h"),
        ("cache_write_unknown", "dh_cwu"),
        ("output", "d_output"),
    ]
    .into_iter()
    .filter(|(c, _)| col_val(&m.all, c) == 0)
    .map(|(_, k)| t(k))
    .collect();
    let head: String = cols
        .iter()
        .map(|(_, k, u)| th(&t(k), u.map(&t).as_deref()))
        .collect();
    let _ = writeln!(
        o,
        "<section id=\"details\"><h2>{}</h2><h3 style=\"font-size:15px;margin:14px 0 2px\">{}</h3><p class=g>{}{}</p>\n<table class=n2><tr>{}{}{}{head}{}</tr>",
        esc(&t("h_details")),
        esc(&t("d_rows_title")),
        esc(&f(
            if m.task_mode {
                "d_rows_note"
            } else {
                "d_rows_note_session"
            },
            &[("cmd", &cmd)]
        )),
        if hidden.is_empty() {
            String::new()
        } else {
            format!(" {}", esc(&f("d_hidden", &[("items", &hidden.join(tr("sep", lang)))])))
        },
        th(&t("d_phase"), None),
        th(&t("d_role"), None),
        th(&t("d_agent"), Some(&t("du_agent"))),
        th(&t("d_usd"), None),
    );
    let drow = |o: &mut String, key: &str, cls: &str, c: [String; 3], a: &Agg| {
        let nums: String = cols
            .iter()
            .map(|(k, _, _)| format!("<td class=n data-c=\"{k}\">{}</td>", int(col_val(a, k))))
            .collect();
        let _ = writeln!(
            o,
            "<tr data-row=\"{}\"{cls}><td>{}</td><td>{}</td><td class=mono>{}</td>{nums}<td class=n data-c=\"usd\">{}</td></tr>",
            esc(key),
            c[0],
            c[1],
            c[2],
            usd_cell(a, lang)
        );
    };
    for (phase, role, agent, a) in &m.detail {
        drow(
            &mut o,
            &format!("{phase}|{role}|{agent}"),
            "",
            [esc(phase), esc(role), esc(agent)],
            a,
        );
    }
    for (phase, a) in &m.by_phase {
        drow(
            &mut o,
            &format!("{phase}|*"),
            " class=sum",
            [esc(phase), esc(&t("d_phase_all")), String::new()],
            a,
        );
    }
    drow(
        &mut o,
        "TOTAL|requests",
        " class=sum",
        [esc(&t("d_total_req")), String::new(), String::new()],
        &m.total,
    );
    if m.advisor.reqs > 0 {
        drow(
            &mut o,
            "TOTAL|advisor",
            " class=sum",
            [
                esc(&t("d_total_adv")),
                String::new(),
                format!("<span class=g>{}</span>", esc(&t("du_total_adv"))),
            ],
            &m.advisor,
        );
    }
    drow(
        &mut o,
        "TOTAL|all",
        " class=sum",
        [esc(&t("d_total_all")), String::new(), String::new()],
        &m.all,
    );
    o.push_str("</table>\n");
    // unattributed
    let _ = write!(
        o,
        "<h3 style=\"font-size:15px;margin:14px 0 2px\">{}</h3>",
        esc(&t(if m.task_mode {
            "d_unattr_title_task"
        } else {
            "d_unattr_title_session"
        }))
    );
    if m.unattr.is_empty() {
        let _ = writeln!(o, "<p>{}</p>", esc(&t("d_unattr_none")));
    } else {
        let _ = writeln!(
            o,
            "<table class=n2><tr>{}{}{}{}{}{}</tr>",
            th(&t("d_reason"), None),
            th(&t("d_code"), None),
            th(&t("d_role"), None),
            th(&t("d_reqs"), Some(&t("segu_reqs"))),
            th(&t("seg_tokens"), None),
            th(&t("d_usd"), None),
        );
        for (r, role, a) in &m.unattr {
            let _ = writeln!(
                o,
                "<tr data-reason=\"{}|{}\"><td>{}</td><td class=mono>{}</td><td>{}</td><td class=n>{}</td><td class=n>{}</td><td class=n>{}</td></tr>",
                esc(r),
                esc(role),
                esc(&reason_words(r, lang)),
                esc(r),
                esc(&role_name(role, lang)),
                int(a.reqs),
                int(a.tokens()),
                usd_cell(a, lang)
            );
        }
        o.push_str("</table>\n");
    }
    // coverage per session
    let _ = writeln!(
        o,
        "<h3 style=\"font-size:15px;margin:14px 0 2px\">{}</h3><table class=n2><tr>{}{}{}{}{}</tr>",
        esc(&t("d_cov_title")),
        th(&t("ps_session"), None),
        th(&t("ps_reqs"), None),
        th(&t("d_cov_att"), None),
        th(&t("d_cov_share"), None),
        th(&t("d_cov_this"), None),
    );
    for (sid, n, att, this) in &m.coverage {
        let _ = writeln!(
            o,
            "<tr data-cov=\"{}\"><td class=mono>{}</td><td class=n>{}</td><td class=n>{}</td><td class=n>{}</td><td class=n>{}</td></tr>",
            esc(sid),
            esc(sid),
            int(*n),
            int(*att),
            pct(share(*att as f64, *n as f64)),
            if m.task_mode { int(*this) } else { "—".into() }
        );
    }
    let _ = writeln!(o, "</table><p class=g>{}</p>", esc(&t("d_cov_note")));
    o.push_str(&models_table(m, prices, lang));
    o.push_str(&timeline_html(m, lang));
    o.push_str("</section>\n");

    // 4. data health
    let _ = writeln!(
        o,
        "<section id=\"health\"><h2>{}</h2><p><span class=\"st st-{}\">{}</span> {}</p><table><tr><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th></tr>",
        esc(&t("h_health")),
        b.overall.key(),
        esc(&t(&format!("st_{}", b.overall.key()))),
        esc(&t(&format!("overall_{}", b.overall.key()))),
        esc(&t("h_check")),
        esc(&t("h_status")),
        esc(&t("h_value")),
        esc(&t("h_means")),
        esc(&t("h_todo")),
    );
    for it in &items {
        let def = format!("hkd_{}", it.key);
        let def = if strings::STRINGS.iter().any(|(k, _, _)| *k == def) {
            format!("<br><span class=g>{}</span>", esc(&t(&def)))
        } else {
            String::new()
        };
        let _ = writeln!(
            o,
            "<tr data-health=\"{}\"><td>{}{def}</td><td><span class=\"st st-{}\">{}</span></td><td>{} <span class=g>[{}]</span></td><td>{}</td><td>{}</td></tr>",
            it.key,
            esc(&t(&format!("hk_{}", it.key))),
            it.st.key(),
            esc(&t(&format!("st_{}", it.st.key()))),
            esc(&it.value),
            esc(&it.threshold),
            esc(&it.means),
            esc(&it.todo)
        );
    }
    o.push_str("</table></section>\n");

    // 5. glossary
    let _ = write!(
        o,
        "<section id=\"glossary\"><h2>{}</h2><ul>",
        esc(&t("h_glossary"))
    );
    for k in [
        "g_hl",
        "g_session",
        "g_transcript",
        "g_otel",
        "g_request",
        "g_tokens",
        "g_classes",
        "g_advisor",
        "g_phase",
        "g_role",
        "g_attributed",
        "g_ac",
        "g_check",
        "g_rework",
        "g_wall",
        "g_usd",
    ] {
        let _ = write!(o, "<li>{}</li>", t(k));
    }
    o.push_str("</ul></section>\n");

    // 6. method and sources
    let _ = writeln!(
        o,
        "<section id=\"method\"><h2>{}</h2><p>{}</p><p>{}</p><p>{}</p><p>{}</p><p>{} {}</p></section>\n</body></html>",
        esc(&t("h_method")),
        esc(&f("m_prices", &[("asof", &m.asof)])),
        esc(&t("m_attr")),
        esc(&f("m_same", &[("cmd", &cmd)])),
        esc(&f(
            "m_hl",
            &[("version", env!("CARGO_PKG_VERSION")), ("commit", &m.commit)]
        )),
        esc(&t("m_privacy")),
        esc(&t("m_determ")),
    );

    let mut summary = vec![title];
    let q = |k: &str| t(k);
    summary.push(format!(
        "{} {}",
        q(q_key(m.task_mode)),
        b.done.first().cloned().unwrap_or_default()
    ));
    let c = q("colon");
    summary.push(format!("{}{c}{}", q("bl_cost"), b.cost[0]));
    summary.push(format!("{}{c}{}", q("bl_where"), b.where_[0]));
    summary.push(format!("{} {}", q("bl_unusual"), b.unusual.join(" ")));
    for x in &b.next {
        summary.push(format!("{}{c}{x}", q("bl_next")));
    }
    summary.push(format!(
        "[{}] {}",
        t(&format!("st_{}", b.overall.key())),
        b.data
    ));
    Ok(Page { html: o, summary })
}

fn q_key(task_mode: bool) -> &'static str {
    if task_mode {
        "bl_done"
    } else {
        "bl_ran"
    }
}

/// Build the page for a task or a session.
pub fn page(store: &Store, prices: &Prices, target: Target, lang: Lang) -> Result<Page> {
    let m = build(store, prices, &target)?;
    render(store, prices, &m, lang)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leader_reports_near_ties() {
        // 30% vs 29%: within 2 points of the total
        assert_eq!(
            leader(&[30.0, 29.0, 41.0 - 30.0], 100.0),
            Some((0, Some(1)))
        );
        assert_eq!(leader(&[30.0, 20.0, 50.0], 100.0), Some((2, None)));
        // exactly 2 points apart is not a tie
        assert_eq!(leader(&[40.0, 38.0], 100.0), Some((0, None)));
        assert_eq!(leader(&[], 0.0), None);
    }

    fn segs(v: &[(&str, f64, i64)]) -> Vec<(String, f64, i64)> {
        v.iter().map(|(l, u, t)| (l.to_string(), *u, *t)).collect()
    }

    #[test]
    fn where_lines_say_roughly_tied_instead_of_one_winner() {
        // $ near-tied (40.0% vs 39.0%), tokens clear
        let s = segs(&[
            ("implement", 0.40, 100),
            ("check", 0.39, 600),
            ("finish", 0.21, 300),
        ]);
        let (l, named) = where_lines(&s, 1.0, 1000, true, Lang::En);
        assert_eq!(
            l[0],
            "Most $: implement (40.0% of $) and check (39.0% of $) are roughly tied (less than 2 points apart)."
        );
        assert_eq!(l[1], "Most tokens: check (60.0% of tokens, 39.0% of $).");
        assert_eq!(named, vec![1, 0]);
        // tokens near-tied too
        let s = segs(&[("a", 0.6, 500), ("b", 0.4, 490), ("c", 0.0, 10)]);
        let (l, _) = where_lines(&s, 1.0, 1000, true, Lang::En);
        assert_eq!(l[0], "Most $: a (60.0% of $, 50.0% of tokens).");
        assert!(l[1].contains("a (50.0% of tokens) and b (49.0% of tokens) are roughly tied"));
        let (l, _) = where_lines(&s, 1.0, 1000, true, Lang::Zh);
        assert!(l[1].contains("大致持平"), "{}", l[1]);
        // a clear single winner keeps the one-line form
        let s = segs(&[("a", 0.7, 700), ("b", 0.3, 300)]);
        let (l, _) = where_lines(&s, 1.0, 1000, true, Lang::En);
        assert_eq!(
            l,
            vec!["Most $ and most tokens: a (70.0% of $, 70.0% of tokens).".to_string()]
        );
        // unpriced: tokens only
        let (l, _) = where_lines(&s, 0.0, 1000, false, Lang::En);
        assert_eq!(l[0], "Most tokens: a (70.0% of tokens).");
    }
}
