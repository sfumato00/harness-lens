//! Deterministic text reports. Output depends only on store contents and the price table:
//! fixed sort orders, fixed decimals, no run timestamps.

use crate::model::{Tokens, PHASES};
use crate::price::Prices;
use crate::store::Store;
use anyhow::{bail, Result};
use duckdb::params;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

pub(crate) fn phase_idx(p: &str) -> usize {
    PHASES.iter().position(|x| *x == p).unwrap_or(PHASES.len())
}

/// Requests (or advisor iterations) summed: token classes and $ at the peak list rate.
/// Every report, text, JSON and HTML, is built from these sums.
#[derive(Default, Clone)]
pub(crate) struct Agg {
    pub reqs: i64,
    pub t: Tokens,
    pub usd: f64,
    /// rows without a price entry; `usd` is then only the priced part
    pub unpriced: i64,
    /// reasoning tokens as reported by the log: a subset of `output`, never added to totals
    pub reasoning: i64,
    /// $ if every priced row were billed at its off-peak rate (peak where none exists)
    pub usd_off_peak: f64,
    /// some priced row has an off-peak rate
    pub has_off_peak: bool,
    /// $ by class [input, cache read, cache write, output] (for shares; the total is `usd`)
    pub usd_class: [f64; 4],
    /// models without a price entry (`<provider> <model>` for rows that carry a provider)
    pub unpriced_models: BTreeSet<String>,
    /// price-table keys (`<namespace>/<model>`) of the priced rows
    pub price_keys: BTreeSet<String>,
}

impl Agg {
    pub(crate) fn add(&mut self, o: &Agg) {
        self.reqs += o.reqs;
        self.t.add(&o.t);
        self.usd += o.usd;
        self.unpriced += o.unpriced;
        self.reasoning += o.reasoning;
        self.usd_off_peak += o.usd_off_peak;
        self.has_off_peak |= o.has_off_peak;
        for (a, b) in self.usd_class.iter_mut().zip(o.usd_class) {
            *a += b;
        }
        self.unpriced_models
            .extend(o.unpriced_models.iter().cloned());
        self.price_keys.extend(o.price_keys.iter().cloned());
    }
    /// all six token classes (reasoning is inside output)
    pub(crate) fn tokens(&self) -> i64 {
        self.t.total_input() + self.t.output
    }
    pub(crate) fn usd_str(&self) -> String {
        if self.unpriced > 0 {
            format!("{:.4}*", self.usd)
        } else {
            format!("{:.4}", self.usd)
        }
    }
}

const HEADER_CLASSES: &str =
    "reqs        input   cache_read  cache_w_5m  cache_w_1h cache_w_unk      output          usd";

fn class_cols(a: &Agg) -> String {
    format!(
        "{:>4} {:>12} {:>12} {:>11} {:>11} {:>11} {:>11} {:>12}",
        a.reqs,
        a.t.input,
        a.t.cache_read,
        a.t.cache_write_5m,
        a.t.cache_write_1h,
        a.t.cache_write_unknown,
        a.t.output,
        a.usd_str()
    )
}

/// The role under which server-side advisor iterations are reported. Their tokens are
/// not part of any request's usage (nor of OTel), so they are always separate rows.
pub const ADVISOR_ROLE: &str = "advisor";

/// phase, role, agent_id, `extra`, sums
type PricedGroup = (String, String, String, String, Agg);

/// Priced groups of (phase, role, agent_id, `extra`) for the given filter, in query order.
/// Requests are grouped by the attributed role; server-side iterations of those requests
/// appear as role `advisor` (count = iterations), priced with the iteration's own model.
/// `extra` is an SQL expression over the attribution columns (`''` for none).
fn query_priced(
    store: &Store,
    prices: &Prices,
    extra: &str,
    where_sql: &str,
    args: &[&str],
) -> Result<Vec<PricedGroup>> {
    let sql = format!(
        "WITH x AS (
           SELECT a.phase, a.role, a.agent_id, a.task_id, a.session_id, a.reason, {rm} AS model,
                  r.input, r.cache_read, r.cache_write_5m, r.cache_write_1h, r.cache_write_unknown, r.output,
                  r.provider, r.reasoning
           FROM attributions a JOIN llm_requests r USING (request_key)
           UNION ALL
           SELECT a.phase, '{ADVISOR_ROLE}', a.agent_id, a.task_id, a.session_id, a.reason, {sm},
                  s.input, s.cache_read, s.cache_write_5m, s.cache_write_1h, s.cache_write_unknown, s.output,
                  NULL, NULL
           FROM attributions a JOIN server_iterations s USING (request_key))
         SELECT a.phase, a.role, a.agent_id, a.model, count(*), sum(a.input), sum(a.cache_read),
                sum(a.cache_write_5m), sum(a.cache_write_1h), sum(a.output), sum(a.cache_write_unknown),
                a.provider, sum(COALESCE(a.reasoning, 0)), {extra}
         FROM x a
         {where_sql}
         GROUP BY ALL ORDER BY ALL",
        rm = prices.priced_model_sql("r"),
        sm = prices.priced_model_sql("s"),
    );
    let mut st = store.conn.prepare(&sql)?;
    type Raw = (String, String, String, String, Option<String>, String, Agg);
    let map = |r: &duckdb::Row| -> duckdb::Result<Raw> {
        let t = Tokens {
            input: r.get::<_, Option<i64>>(5)?.unwrap_or(0),
            cache_read: r.get::<_, Option<i64>>(6)?.unwrap_or(0),
            cache_write_5m: r.get::<_, Option<i64>>(7)?.unwrap_or(0),
            cache_write_1h: r.get::<_, Option<i64>>(8)?.unwrap_or(0),
            output: r.get::<_, Option<i64>>(9)?.unwrap_or(0),
            cache_write_unknown: r.get::<_, Option<i64>>(10)?.unwrap_or(0),
        };
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get(11)?,
            r.get::<_, Option<String>>(13)?.unwrap_or_default(),
            Agg {
                reqs: r.get(4)?,
                t,
                reasoning: r.get::<_, Option<i64>>(12)?.unwrap_or(0),
                ..Default::default()
            },
        ))
    };
    let raw: Vec<Raw> = st
        .query_map(duckdb::params_from_iter(args.iter()), map)?
        .collect::<Result<_, _>>()?;
    Ok(raw
        .into_iter()
        .map(|(phase, role, agent, model, provider, extra, mut agg)| {
            // dsh rows carry their provider; Claude Code rows have none
            match prices.cost_for(provider.as_deref(), &model, &agg.t) {
                Some(c) => {
                    agg.usd = c;
                    agg.usd_off_peak = c;
                    if let Some(o) = prices.cost_off_peak(provider.as_deref(), &model, &agg.t) {
                        agg.usd_off_peak = o;
                        agg.has_off_peak = true;
                    }
                    if let Some((k, e)) = prices.keyed_entry_for(provider.as_deref(), &model) {
                        let (r, t) = (&e.rate, &agg.t);
                        agg.usd_class = [
                            t.input as f64 * r.input / 1e6,
                            t.cache_read as f64 * r.cache_read / 1e6,
                            ((t.cache_write_5m + t.cache_write_unknown) as f64 * r.cache_write_5m
                                + t.cache_write_1h as f64 * r.cache_write_1h)
                                / 1e6,
                            t.output as f64 * r.output / 1e6,
                        ];
                        agg.price_keys.insert(k.clone());
                    }
                }
                None => {
                    agg.unpriced = agg.reqs;
                    agg.unpriced_models.insert(match provider.as_deref() {
                        Some(p) if !p.is_empty() => format!("{p} {model}"),
                        _ => model.clone(),
                    });
                }
            }
            (phase, role, agent, extra, agg)
        })
        .collect())
}

/// Rows of (phase, role, agent_id, Agg) for the given filter, in phase order. Requests are
/// grouped by the attributed role; server-side iterations of those requests appear as role
/// `advisor` (count = iterations), priced with the iteration's own model.
pub(crate) fn rows(
    store: &Store,
    prices: &Prices,
    where_sql: &str,
    args: &[&str],
) -> Result<Vec<(String, String, String, Agg)>> {
    let mut merged: BTreeMap<(usize, String, String), Agg> = BTreeMap::new();
    for (phase, role, agent, _, agg) in query_priced(store, prices, "''", where_sql, args)? {
        merged
            .entry((phase_idx(&phase), role, agent))
            .or_default()
            .add(&agg);
    }
    Ok(merged
        .into_iter()
        .map(|((p, role, agent), a)| {
            (
                PHASES.get(p).copied().unwrap_or("?").to_string(),
                role,
                agent,
                a,
            )
        })
        .collect())
}

/// Unattributed requests (and their advisor iterations, role `advisor`) for the given filter,
/// as (reason, role, Agg) sorted by reason and role.
pub(crate) fn unattributed_by_reason(
    store: &Store,
    prices: &Prices,
    where_sql: &str,
    args: &[&str],
) -> Result<Vec<(String, String, Agg)>> {
    let w = if where_sql.is_empty() {
        "WHERE a.phase = 'unattributed'".to_string()
    } else {
        format!("{where_sql} AND a.phase = 'unattributed'")
    };
    let mut merged: BTreeMap<(String, String), Agg> = BTreeMap::new();
    for (_, role, _, reason, agg) in
        query_priced(store, prices, "COALESCE(a.reason, '-')", &w, args)?
    {
        merged.entry((reason, role)).or_default().add(&agg);
    }
    Ok(merged.into_iter().map(|((r, ro), a)| (r, ro, a)).collect())
}

/// One task's outcome (`outcomes` row plus the task.json status).
pub(crate) struct TaskOutcome {
    pub verdict: String,
    pub check_runs: i64,
    pub last_check: Option<String>,
    pub implement_runs: i64,
    pub rework_rounds: i64,
    pub archived: bool,
    pub wall_s: Option<i64>,
    pub wall_basis: String,
    pub ac_checked: Option<i64>,
    pub ac_total: Option<i64>,
    pub sessions: i64,
    pub status: Option<String>,
}

pub(crate) fn task_outcome(store: &Store, task_id: &str) -> Result<TaskOutcome> {
    let outcome = store.conn.query_row(
        "SELECT check_verdict, check_runs, last_check_status, implement_runs, rework_rounds, archived, wall_s, wall_basis, ac_checked, ac_total, COALESCE(sessions, 0)
         FROM outcomes WHERE task_id = ?",
        params![task_id],
        |r| {
            Ok(TaskOutcome {
                verdict: r.get(0)?,
                check_runs: r.get(1)?,
                last_check: r.get(2)?,
                implement_runs: r.get(3)?,
                rework_rounds: r.get(4)?,
                archived: r.get(5)?,
                wall_s: r.get(6)?,
                wall_basis: r.get(7)?,
                ac_checked: r.get(8)?,
                ac_total: r.get(9)?,
                sessions: r.get(10)?,
                status: None,
            })
        },
    );
    let Ok(mut out) = outcome else {
        bail!("unknown task: {task_id} (run `hl ingest trellis` and `hl ingest cc` first)");
    };
    out.status = store
        .conn
        .query_row(
            "SELECT status FROM trellis_tasks WHERE task_id = ?",
            params![task_id],
            |r| r.get(0),
        )
        .ok()
        .flatten();
    Ok(out)
}

/// One `session_outcomes` row.
pub(crate) struct SessionOutcome {
    pub session_id: String,
    pub task_id: String,
    pub implement_runs: i64,
    pub check_runs: i64,
    pub rework_rounds: i64,
    pub last_check: Option<String>,
    pub wall_s: Option<i64>,
    pub wall_basis: String,
    pub requests: i64,
    pub active_s: Option<i64>,
}

/// `session_outcomes` rows of one task (`by_task`) or one session, ordered by session, task.
pub(crate) fn session_outcomes(
    store: &Store,
    by_task: bool,
    id: &str,
) -> Result<Vec<SessionOutcome>> {
    let col = if by_task { "task_id" } else { "session_id" };
    let mut st = store.conn.prepare(&format!(
        "SELECT session_id, task_id, implement_runs, check_runs, rework_rounds, last_check_status,
                wall_s, wall_basis, requests, active_s
         FROM session_outcomes WHERE {col} = ? ORDER BY session_id, task_id"
    ))?;
    let rows = st
        .query_map(params![id], |r| {
            Ok(SessionOutcome {
                session_id: r.get(0)?,
                task_id: r.get(1)?,
                implement_runs: r.get(2)?,
                check_runs: r.get(3)?,
                rework_rounds: r.get(4)?,
                last_check: r.get(5)?,
                wall_s: r.get(6)?,
                wall_basis: r.get(7)?,
                requests: r.get(8)?,
                active_s: r.get(9)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

/// A task's spend in one session: (requests attributed to it, their advisor iterations).
/// `hl report runs` gives the whole session's spend.
pub(crate) fn task_session_spend(
    store: &Store,
    prices: &Prices,
    task_id: &str,
    session_id: &str,
) -> Result<(Agg, Agg)> {
    let (mut req, mut adv) = (Agg::default(), Agg::default());
    for (_, role, _, a) in rows(
        store,
        prices,
        "WHERE a.task_id = ? AND a.session_id = ?",
        &[task_id, session_id],
    )? {
        if role == ADVISOR_ROLE {
            adv.add(&a)
        } else {
            req.add(&a)
        }
    }
    Ok((req, adv))
}

/// Attribution coverage of the sessions touching a task:
/// (session, requests, attributed, attributed to this task).
pub(crate) fn task_coverage(store: &Store, task_id: &str) -> Result<Vec<(String, i64, i64, i64)>> {
    let mut st = store.conn.prepare(
        "SELECT a.session_id, count(*), count(*) FILTER (WHERE a.phase <> 'unattributed'),
                count(*) FILTER (WHERE a.task_id = ?)
         FROM attributions a
         WHERE a.session_id IN (SELECT session_id FROM attributions WHERE task_id = ?)
         GROUP BY ALL ORDER BY ALL",
    )?;
    let cov = st
        .query_map(params![task_id, task_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<Result<_, _>>()?;
    Ok(cov)
}

/// session_id, started_at, run_id, variant
type RunBase = (String, Option<String>, Option<String>, Option<String>);

fn opt<T: ToString>(v: Option<T>) -> String {
    v.map(|x| x.to_string()).unwrap_or_else(|| "-".into())
}

pub fn task(store: &Store, prices: &Prices, task_id: &str) -> Result<String> {
    let mut o = String::new();
    let TaskOutcome {
        verdict,
        check_runs,
        last_check,
        implement_runs: impl_runs,
        rework_rounds: rework,
        archived,
        wall_s,
        wall_basis,
        ac_checked: ac_c,
        ac_total: ac_t,
        sessions,
        status,
    } = task_outcome(store, task_id)?;
    writeln!(o, "task {task_id}")?;
    writeln!(o, "prices as_of {}", prices.meta.as_of)?;
    writeln!(o)?;
    writeln!(o, "outcome")?;
    writeln!(o, "  status             {}", opt(status))?;
    writeln!(
        o,
        "  archived           {}",
        if archived { "yes" } else { "no" }
    )?;
    let ac = match (ac_c, ac_t) {
        (Some(c), Some(t)) => format!("{c}/{t}"),
        _ => "-".into(),
    };
    writeln!(o, "  ac_checked/total   {ac}")?;
    writeln!(o, "  check_runs         {check_runs}")?;
    writeln!(o, "  last_check_status  {}", opt(last_check))?;
    writeln!(o, "  check_verdict      {verdict}")?;
    writeln!(o, "  implement_runs     {impl_runs}")?;
    writeln!(o, "  rework_rounds      {rework}")?;
    writeln!(o, "  wall_s             {} ({wall_basis})", opt(wall_s))?;
    writeln!(
        o,
        "  sessions           {sessions} (runs, rework and checks above are sums over sessions)"
    )?;
    writeln!(o)?;
    writeln!(
        o,
        "outcome per session (dispatch order and rework are per session)"
    )?;
    for so in session_outcomes(store, true, task_id)? {
        let (req, adv) = task_session_spend(store, prices, task_id, &so.session_id)?;
        let mut all = req.clone();
        all.add(&adv);
        writeln!(
            o,
            "  session {}  implement_runs {}  check_runs {}  rework_rounds {}  last_check_status {}  requests {}  usd {}  usd_incl_advisor {}  active_s {}  wall_s {} ({})",
            so.session_id,
            so.implement_runs,
            so.check_runs,
            so.rework_rounds,
            opt(so.last_check),
            so.requests,
            req.usd_str(),
            all.usd_str(),
            opt(so.active_s),
            opt(so.wall_s),
            so.wall_basis
        )?;
    }
    writeln!(o)?;

    writeln!(o, "coverage of sessions touching this task")?;
    let cov = task_coverage(store, task_id)?;
    for (sid, n, att, this) in cov {
        writeln!(
            o,
            "  session {sid}  requests {n}  attributed {att} ({:.2}%)  to this task {this}",
            100.0 * att as f64 / n.max(1) as f64
        )?;
    }
    writeln!(o)?;

    let rs = rows(store, prices, "WHERE a.task_id = ?", &[task_id])?;
    writeln!(
        o,
        "{:<14} {:<13} {:<36} {HEADER_CLASSES}",
        "phase", "role", "agent"
    )?;
    let mut total = Agg::default();
    let mut advisor = Agg::default();
    let mut by_phase: BTreeMap<usize, Agg> = BTreeMap::new();
    for (phase, role, agent, a) in &rs {
        writeln!(
            o,
            "{:<14} {:<13} {:<36} {}",
            phase,
            role,
            agent,
            class_cols(a)
        )?;
        if role == ADVISOR_ROLE {
            advisor.add(a);
        } else {
            total.add(a);
            by_phase.entry(phase_idx(phase)).or_default().add(a);
        }
    }
    writeln!(o)?;
    for (p, a) in &by_phase {
        writeln!(
            o,
            "{:<14} {:<13} {:<36} {}",
            PHASES[*p],
            "*",
            "*",
            class_cols(a)
        )?;
    }
    writeln!(
        o,
        "{:<14} {:<13} {:<36} {}",
        "TOTAL",
        "requests",
        "",
        class_cols(&total)
    )?;
    writeln!(
        o,
        "total_input {}  output {}",
        total.t.total_input(),
        total.t.output
    )?;
    if advisor.reqs > 0 {
        let mut all = total.clone();
        all.add(&advisor);
        writeln!(
            o,
            "{:<14} {:<13} {:<36} {}",
            "TOTAL",
            ADVISOR_ROLE,
            "(server-side, not in usage/OTel)",
            class_cols(&advisor)
        )?;
        writeln!(o, "usd incl. advisor {}", all.usd_str())?;
    }
    if total.unpriced > 0 {
        writeln!(
            o,
            "* {} requests have no price entry; their cost is excluded",
            total.unpriced
        )?;
    }
    Ok(o)
}

pub fn phase(store: &Store, prices: &Prices, task_id: Option<&str>) -> Result<String> {
    let rs = match task_id {
        Some(t) => rows(store, prices, "WHERE a.task_id = ?", &[t])?,
        None => rows(store, prices, "", &[])?,
    };
    let mut agg: BTreeMap<(usize, String), Agg> = BTreeMap::new();
    for (phase, role, _, a) in &rs {
        agg.entry((phase_idx(phase), role.clone()))
            .or_default()
            .add(a);
    }
    let mut o = String::new();
    writeln!(
        o,
        "phases {}",
        task_id.unwrap_or("(all tasks and unattributed)")
    )?;
    writeln!(o, "prices as_of {}", prices.meta.as_of)?;
    writeln!(o, "{:<14} {:<13} {HEADER_CLASSES}", "phase", "role")?;
    let mut total = Agg::default();
    for ((p, role), a) in &agg {
        writeln!(o, "{:<14} {:<13} {}", PHASES[*p], role, class_cols(a))?;
        total.add(a);
    }
    writeln!(o, "{:<14} {:<13} {}", "TOTAL", "", class_cols(&total))?;
    Ok(o)
}

pub fn compare(store: &Store, prices: &Prices, a: &str, b: &str) -> Result<String> {
    let mut per: BTreeMap<usize, (Agg, Agg)> = BTreeMap::new();
    for (side, t) in [(0, a), (1, b)] {
        for (phase, _, _, x) in rows(store, prices, "WHERE a.task_id = ?", &[t])? {
            let e = per.entry(phase_idx(&phase)).or_default();
            if side == 0 {
                e.0.add(&x)
            } else {
                e.1.add(&x)
            }
        }
    }
    let mut o = String::new();
    writeln!(o, "compare A={a} B={b}")?;
    writeln!(o, "prices as_of {}", prices.meta.as_of)?;
    writeln!(
        o,
        "{:<14} {:>6} {:>14} {:>12}   {:>6} {:>14} {:>12}",
        "phase", "A_reqs", "A_tokens", "A_usd", "B_reqs", "B_tokens", "B_usd"
    )?;
    let (mut ta, mut tb) = (Agg::default(), Agg::default());
    for (p, (x, y)) in &per {
        writeln!(
            o,
            "{:<14} {:>6} {:>14} {:>12}   {:>6} {:>14} {:>12}",
            PHASES[*p],
            x.reqs,
            x.t.total_input() + x.t.output,
            x.usd_str(),
            y.reqs,
            y.t.total_input() + y.t.output,
            y.usd_str()
        )?;
        ta.add(x);
        tb.add(y);
    }
    writeln!(
        o,
        "{:<14} {:>6} {:>14} {:>12}   {:>6} {:>14} {:>12}",
        "TOTAL",
        ta.reqs,
        ta.t.total_input() + ta.t.output,
        ta.usd_str(),
        tb.reqs,
        tb.t.total_input() + tb.t.output,
        tb.usd_str()
    )?;
    if ta.unpriced > 0 || tb.unpriced > 0 {
        writeln!(
            o,
            "cost ratio B/A not computed: {} + {} requests have no price entry",
            ta.unpriced, tb.unpriced
        )?;
    } else if ta.usd > 0.0 {
        writeln!(o, "cost ratio B/A {:.4}", tb.usd / ta.usd)?;
    }
    for t in [a, b] {
        let r = store.conn.query_row(
            "SELECT rework_rounds, check_runs, ac_checked, ac_total, archived FROM outcomes WHERE task_id = ?",
            params![t],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<i64>>(2)?, r.get::<_, Option<i64>>(3)?, r.get::<_, bool>(4)?)),
        );
        if let Ok((rw, cr, c, n, ar)) = r {
            writeln!(
                o,
                "outcome {t}: rework_rounds {rw} check_runs {cr} ac {}/{} archived {}",
                opt(c),
                opt(n),
                if ar { "yes" } else { "no" }
            )?;
        }
    }
    Ok(o)
}

/// Attribution coverage per session, per task within session, and every unattributed request.
pub fn coverage(store: &Store, session: Option<&str>) -> Result<String> {
    let filter = if session.is_some() {
        "WHERE session_id = ?"
    } else {
        ""
    };
    let q = |sql: &str| -> Result<Vec<Vec<String>>> {
        let sql = sql.replace("{F}", filter);
        let mut st = store.conn.prepare(&sql)?;
        let map = |r: &duckdb::Row| -> duckdb::Result<Vec<String>> {
            (0..r.as_ref().column_count())
                .map(|i| {
                    r.get::<_, Option<String>>(i)
                        .map(|v| v.unwrap_or_else(|| "-".into()))
                })
                .collect()
        };
        Ok(match session {
            Some(s) => st.query_map(params![s], map)?.collect::<Result<_, _>>()?,
            None => st.query_map([], map)?.collect::<Result<_, _>>()?,
        })
    };
    let mut o = String::new();
    writeln!(
        o,
        "coverage per session (attributed = task and phase known)"
    )?;
    for r in q(
        "SELECT session_id, CAST(count(*) AS VARCHAR), CAST(count(*) FILTER (WHERE phase <> 'unattributed') AS VARCHAR),
                printf('%.2f', 100.0 * count(*) FILTER (WHERE phase <> 'unattributed') / count(*))
         FROM attributions {F} GROUP BY ALL ORDER BY ALL",
    )? {
        writeln!(o, "  {}  requests {}  attributed {} ({}%)", r[0], r[1], r[2], r[3])?;
    }
    writeln!(o, "requests per session x task x phase x role x evidence")?;
    for r in q(
        "SELECT session_id, COALESCE(task_id, '-'), phase, role, evidence, CAST(count(*) AS VARCHAR)
         FROM attributions {F} GROUP BY ALL ORDER BY ALL",
    )? {
        writeln!(o, "  {}  {:<32} {:<14} {:<13} {:<44} {}", r[0], r[1], r[2], r[3], r[4], r[5])?;
    }
    writeln!(o, "unattributed requests")?;
    for r in q(
        "SELECT a.session_id, a.request_key, a.role, COALESCE(r.ts, '-'), COALESCE(a.reason, '-')
         FROM attributions a JOIN llm_requests r USING (request_key)
         WHERE a.phase = 'unattributed' {AND}
         ORDER BY a.session_id, r.ts, a.request_key"
            .replace(
                "{AND}",
                if session.is_some() {
                    "AND a.session_id = ?"
                } else {
                    ""
                },
            )
            .replace("{F}", "")
            .as_str(),
    )? {
        writeln!(o, "  {}  {}  {:<13} {}  {}", r[0], r[1], r[2], r[3], r[4])?;
    }
    writeln!(
        o,
        "duplicate ids skipped at ingest (first copy kept; see table ingest_duplicates)"
    )?;
    for r in q("SELECT session_id, kind, CAST(count(*) AS VARCHAR) FROM ingest_duplicates {F} GROUP BY ALL ORDER BY ALL")? {
        writeln!(o, "  {}  {:<10} {}", r[0], r[1], r[2])?;
    }
    writeln!(o, "ingest warnings (see table ingest_warnings)")?;
    for r in q("SELECT session_id, kind, detail FROM ingest_warnings {F} ORDER BY ALL")? {
        writeln!(o, "  {}  {}  {}", r[0], r[1], r[2])?;
    }
    Ok(o)
}

/// OTel <-> transcript join counts, for the whole store or a set of sessions.
#[derive(Default)]
pub(crate) struct JoinStats {
    pub otel: i64,
    pub events: i64,
    pub spans: i64,
    /// api_request events / llm_request spans without request_id: not joinable
    pub no_rid_events: i64,
    pub no_rid_spans: i64,
    pub joined: i64,
    pub otel_only: i64,
    /// transcript-only requests in sessions with OTel data
    pub transcript_only: i64,
    pub sub_rows: i64,
    pub sub_bad: i64,
    pub main_bad: i64,
    /// joined requests whose token classes differ: request_id and (transcript, OTel) pairs
    /// of input, cache_read, cache_write, output
    pub mismatches: Vec<(String, Vec<Option<i64>>)>,
    pub otel_only_keys: Vec<String>,
}

/// `AND <col> IN (...)` for a session filter (ids are quoted; empty filter = no rows).
fn session_in(col: &str, sessions: Option<&[String]>) -> String {
    match sessions {
        None => String::new(),
        Some(ss) => {
            let list: Vec<String> = ss
                .iter()
                .map(|s| format!("'{}'", s.replace('\'', "''")))
                .collect();
            if list.is_empty() {
                " AND false".into()
            } else {
                format!(" AND {col} IN ({})", list.join(","))
            }
        }
    }
}

pub(crate) fn join_stats(store: &Store, sessions: Option<&[String]>) -> Result<JoinStats> {
    let one = |sql: &str| -> Result<i64> { Ok(store.conn.query_row(sql, [], |r| r.get(0))?) };
    let f = |col: &str| session_in(col, sessions);
    let mut j = JoinStats {
        otel: one(&format!(
            "SELECT count(*) FROM otel_requests WHERE true{}",
            f("session_id")
        ))?,
        events: one(&format!(
            "SELECT count(*) FROM otel_requests WHERE has_event{}",
            f("session_id")
        ))?,
        spans: one(&format!(
            "SELECT count(*) FROM otel_requests WHERE has_span{}",
            f("session_id")
        ))?,
        joined: one(&format!(
            "SELECT count(*) FROM llm_requests WHERE source_mask = 3{}",
            f("session_id")
        ))?,
        otel_only: one(&format!(
            "SELECT count(*) FROM llm_requests WHERE source_mask = 2{}",
            f("session_id")
        ))?,
        transcript_only: one(&format!(
            "SELECT count(*) FROM llm_requests WHERE source_mask = 1 AND session_id IN (SELECT DISTINCT session_id FROM otel_requests){}",
            f("session_id")
        ))?,
        ..Default::default()
    };
    // events/spans without request_id cannot join (Claude Code against a non-Anthropic
    // endpoint such as DeepSeek's gets no request id); counted so they never vanish silently
    let no_rid = |k: &str| -> Result<i64> {
        one(&format!(
            "SELECT COALESCE(sum(CAST(json_extract(json, '$.no_request_id.{k}') AS BIGINT)), 0) FROM session_env WHERE true{}",
            f("session_id")
        ))
    };
    j.no_rid_events = no_rid("events")?;
    j.no_rid_spans = no_rid("spans")?;
    // OTel agent_id is absent on the main thread and equals the transcript agentId on subagents
    j.sub_rows = one(&format!(
        "SELECT count(*) FROM cc_requests c JOIN otel_requests o ON c.request_id = o.request_id
         WHERE c.agent_id <> c.session_id{}",
        f("c.session_id")
    ))?;
    j.sub_bad = one(&format!(
        "SELECT count(*) FROM cc_requests c JOIN otel_requests o ON c.request_id = o.request_id
         WHERE c.agent_id <> c.session_id AND o.agent_id IS DISTINCT FROM c.agent_id{}",
        f("c.session_id")
    ))?;
    j.main_bad = one(&format!(
        "SELECT count(*) FROM cc_requests c JOIN otel_requests o ON c.request_id = o.request_id
         WHERE c.agent_id = c.session_id AND o.agent_id IS NOT NULL{}",
        f("c.session_id")
    ))?;
    let mut st = store.conn.prepare(&format!(
        "SELECT request_id, input, otel_input, cache_read, otel_cache_read, cache_write_5m + cache_write_1h + cache_write_unknown, otel_cache_creation, output, otel_output
         FROM llm_requests WHERE source_mask = 3 AND (
           input IS DISTINCT FROM otel_input OR cache_read IS DISTINCT FROM otel_cache_read OR
           cache_write_5m + cache_write_1h + cache_write_unknown IS DISTINCT FROM otel_cache_creation OR output IS DISTINCT FROM otel_output){}
         ORDER BY request_id",
        f("session_id")
    ))?;
    j.mismatches = st
        .query_map([], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                (1..9)
                    .map(|i| r.get::<_, Option<i64>>(i))
                    .collect::<duckdb::Result<Vec<_>>>()?,
            ))
        })?
        .collect::<Result<_, _>>()?;
    j.otel_only_keys = store
        .conn
        .prepare(&format!(
            "SELECT request_key FROM llm_requests WHERE source_mask = 2{} ORDER BY 1",
            f("session_id")
        ))?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<_, _>>()?;
    Ok(j)
}

/// OTel <-> transcript join status: 1:1 matching on request_id and token equality.
pub fn join(store: &Store) -> Result<String> {
    let j = join_stats(store, None)?;
    let mut o = String::new();
    writeln!(
        o,
        "otel requests {} (api_request events {}, llm_request spans {})",
        j.otel, j.events, j.spans
    )?;
    writeln!(
        o,
        "without request_id (not joinable) api_request events {}, llm_request spans {}",
        j.no_rid_events, j.no_rid_spans
    )?;
    writeln!(o, "joined 1:1 with transcript {}", j.joined)?;
    writeln!(o, "otel-only {}", j.otel_only)?;
    writeln!(
        o,
        "transcript-only in sessions with otel data {}",
        j.transcript_only
    )?;
    writeln!(
        o,
        "agent_id agreement: subagent rows {} (otel agent_id differs {}), main-thread rows with otel agent_id {}",
        j.sub_rows, j.sub_bad, j.main_bad
    )?;
    writeln!(o, "token mismatches among joined {}", j.mismatches.len())?;
    for (_, b) in &j.mismatches {
        writeln!(o, "  {:?}", b)?;
    }
    for k in &j.otel_only_keys {
        writeln!(o, "  otel-only {k}")?;
    }
    Ok(o)
}

type SessionRow = (String, String, String, i64, i64, Option<i64>, Option<i64>);

/// One line per session: start, CLI version, request count, OTel presence, and the first
/// request's total input (the session-start context; used for the observer-effect check).
pub fn sessions(store: &Store) -> Result<String> {
    let mut st = store.conn.prepare(
        "WITH first AS (
           SELECT session_id, input + cache_read + cache_write_5m + cache_write_1h + cache_write_unknown AS total_input, output,
                  row_number() OVER (PARTITION BY session_id ORDER BY seq NULLS LAST, ts, request_key) AS n
           FROM llm_requests WHERE agent_id = session_id)
         SELECT s.session_id, COALESCE(s.started_at, '-'), COALESCE(s.cli_version, '-'),
                (SELECT count(*) FROM llm_requests r WHERE r.session_id = s.session_id),
                (SELECT count(*) FROM otel_requests o WHERE o.session_id = s.session_id),
                f.total_input, f.output
         FROM sessions s LEFT JOIN first f ON f.session_id = s.session_id AND f.n = 1
         ORDER BY 2, 1",
    )?;
    let rows: Vec<SessionRow> = st
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })?
        .collect::<Result<_, _>>()?;
    let mut o = String::new();
    writeln!(
        o,
        "{:<36} {:<24} {:<9} {:>5} {:>5} {:>18} {:>12}",
        "session", "started_at", "cli", "reqs", "otel", "first_total_input", "first_output"
    )?;
    for (sid, ts, cli, n, otel, ti, out) in rows {
        writeln!(
            o,
            "{sid:<36} {ts:<24} {cli:<9} {n:>5} {otel:>5} {:>18} {:>12}",
            opt(ti),
            opt(out)
        )?;
    }
    Ok(o)
}

/// One run = one session. Everything the session spent is included: requests of every
/// phase (unattributed too) and the server-side advisor iterations.
#[derive(Clone, Default)]
pub(crate) struct Run {
    pub session_id: String,
    pub started_at: Option<String>,
    pub run_id: Option<String>,
    pub variant: Option<String>,
    pub tasks: Vec<String>,
    pub phases: BTreeMap<usize, Agg>,
    pub advisor: Agg,
    pub implement_runs: i64,
    pub check_runs: i64,
    pub rework_rounds: i64,
}

pub(crate) fn load_runs(store: &Store, prices: &Prices) -> Result<Vec<Run>> {
    run_bases(store, None)?
        .into_iter()
        .map(|b| build_run(store, prices, b))
        .collect()
}

/// The run of one session (None when the session has no attributed requests).
pub(crate) fn load_run(store: &Store, prices: &Prices, session_id: &str) -> Result<Option<Run>> {
    run_bases(store, Some(session_id))?
        .into_iter()
        .next()
        .map(|b| build_run(store, prices, b))
        .transpose()
}

fn run_bases(store: &Store, session_id: Option<&str>) -> Result<Vec<RunBase>> {
    let mut st = store.conn.prepare(&format!(
        "SELECT a.session_id, any_value(s.started_at), any_value(b.run_id), any_value(b.variant)
         FROM attributions a LEFT JOIN sessions s USING (session_id) LEFT JOIN session_bench b USING (session_id)
         {}
         GROUP BY a.session_id ORDER BY 2 NULLS LAST, 1",
        if session_id.is_some() {
            "WHERE a.session_id = ?"
        } else {
            ""
        }
    ))?;
    let map = |r: &duckdb::Row| -> duckdb::Result<RunBase> {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    };
    let base = match session_id {
        Some(sid) => st.query_map(params![sid], map)?.collect::<Result<_, _>>()?,
        None => st.query_map([], map)?.collect::<Result<_, _>>()?,
    };
    Ok(base)
}

fn build_run(store: &Store, prices: &Prices, base: RunBase) -> Result<Run> {
    let (sid, started_at, run_id, variant) = base;
    let mut run = Run {
        session_id: sid.clone(),
        started_at,
        run_id,
        variant,
        ..Default::default()
    };
    for (phase, role, _, a) in rows(store, prices, "WHERE a.session_id = ?", &[&sid])? {
        if role == ADVISOR_ROLE {
            run.advisor.add(&a);
        } else {
            run.phases.entry(phase_idx(&phase)).or_default().add(&a);
        }
    }
    // counts come from every per-session outcome row, so they always add up to the
    // task outcomes; a task is listed only when requests were attributed to it
    for so in session_outcomes(store, false, &sid)? {
        if so.requests > 0 {
            run.tasks.push(so.task_id);
        }
        run.implement_runs += so.implement_runs;
        run.check_runs += so.check_runs;
        run.rework_rounds += so.rework_rounds;
    }
    Ok(run)
}

fn usd6(x: f64) -> serde_json::Value {
    serde_json::json!((x * 1e6).round() / 1e6)
}

fn agg_json(a: &Agg) -> serde_json::Value {
    serde_json::json!({
        "requests": a.reqs,
        "input": a.t.input,
        "cache_read": a.t.cache_read,
        "cache_write_5m": a.t.cache_write_5m,
        "cache_write_1h": a.t.cache_write_1h,
        "cache_write_unknown": a.t.cache_write_unknown,
        "output": a.t.output,
        "usd": usd_or_null(a),
        "usd_priced_part": usd6(a.usd),
        "unpriced": a.unpriced,
    })
}

/// $ of an aggregate for JSON consumers: null when any of its requests has no price entry
/// (a partial sum must never pass for the cost; it is given as `usd_priced_part`).
fn usd_or_null(a: &Agg) -> serde_json::Value {
    if a.unpriced > 0 {
        serde_json::Value::Null
    } else {
        usd6(a.usd)
    }
}

/// `hl report runs`: one row per session (run) with its bench labels, tasks, tokens and $
/// per phase, advisor $ and per-session outcome counts. `json = true` gives a stable JSON
/// document (sorted keys, $ rounded to 6 decimals) for agent-harness-bench.
pub fn runs(store: &Store, prices: &Prices, json: bool) -> Result<String> {
    let rs = load_runs(store, prices)?;
    if json {
        let runs: Vec<serde_json::Value> = rs
            .iter()
            .map(|r| {
                let mut total = Agg::default();
                let mut phases = serde_json::Map::new();
                for (p, a) in &r.phases {
                    total.add(a);
                    phases.insert(PHASES[*p].to_string(), agg_json(a));
                }
                let mut all = total.clone();
                all.add(&r.advisor);
                serde_json::json!({
                    "session_id": r.session_id,
                    "started_at": r.started_at,
                    "run_id": r.run_id,
                    "variant": r.variant,
                    "task": (r.tasks.len() == 1).then(|| r.tasks[0].clone()),
                    "tasks": r.tasks,
                    "phases": phases,
                    "requests": agg_json(&total),
                    "advisor": agg_json(&r.advisor),
                    // null when any request is unpriced; the priced part is kept separately
                    "usd": usd_or_null(&total),
                    "advisor_usd": usd_or_null(&r.advisor),
                    "usd_incl_advisor": usd_or_null(&all),
                    "usd_incl_advisor_priced_part": usd6(all.usd),
                    "unpriced": all.unpriced,
                    "implement_runs": r.implement_runs,
                    "check_runs": r.check_runs,
                    "rework_rounds": r.rework_rounds,
                })
            })
            .collect();
        let doc = serde_json::json!({
            "hl": crate::build_info(),
            "prices_as_of": prices.meta.as_of,
            "runs": runs,
        });
        return Ok(serde_json::to_string_pretty(&doc)? + "\n");
    }
    let mut o = String::new();
    writeln!(
        o,
        "runs (one per session; totals include unattributed requests and advisor iterations)"
    )?;
    writeln!(o, "prices as_of {}", prices.meta.as_of)?;
    for r in &rs {
        let mut total = Agg::default();
        for a in r.phases.values() {
            total.add(a);
        }
        let mut all = total.clone();
        all.add(&r.advisor);
        writeln!(o)?;
        writeln!(
            o,
            "run {}  variant {}  session {}  task {}",
            r.run_id.as_deref().unwrap_or("-"),
            r.variant.as_deref().unwrap_or("-"),
            r.session_id,
            if r.tasks.is_empty() {
                "-".to_string()
            } else {
                r.tasks.join(",")
            }
        )?;
        writeln!(
            o,
            "  implement_runs {}  check_runs {}  rework_rounds {}  usd {}  advisor_usd {}  usd_incl_advisor {}",
            r.implement_runs,
            r.check_runs,
            r.rework_rounds,
            total.usd_str(),
            r.advisor.usd_str(),
            all.usd_str()
        )?;
        writeln!(o, "  {:<14} {HEADER_CLASSES}", "phase")?;
        for (p, a) in &r.phases {
            writeln!(o, "  {:<14} {}", PHASES[*p], class_cols(a))?;
        }
        if r.advisor.reqs > 0 {
            writeln!(o, "  {:<14} {}", ADVISOR_ROLE, class_cols(&r.advisor))?;
        }
    }
    Ok(o)
}

/// One (session, provider, model, kind) group of `hl report usage`.
#[derive(Default, Clone)]
struct UsageGroup {
    reqs: i64,
    t: Tokens,
    reasoning: i64,
    usd: Option<f64>,
    usd_off_peak: Option<f64>,
}

/// `hl report usage`: per session, every billed call grouped by provider, model and kind,
/// with all token classes (reasoning as its own column: a subset of output, never added to
/// totals), $ at the peak list rate, the off-peak sensitivity where the table has one, and
/// unpriced groups with their reason. dsh sessions also list the calls their log records
/// without usage (totals are then a lower bound).
pub fn usage(store: &Store, prices: &Prices, json: bool) -> Result<String> {
    let mut st = store.conn.prepare(&format!(
        "SELECT r.session_id, COALESCE(s.harness, '-'), r.provider, {}, COALESCE(r.kind, 'message'),
                count(*), sum(r.input), sum(r.cache_read), sum(r.cache_write_5m), sum(r.cache_write_1h),
                sum(r.cache_write_unknown), sum(r.output), sum(COALESCE(r.reasoning, 0))
         FROM llm_requests r LEFT JOIN sessions s USING (session_id)
         GROUP BY ALL ORDER BY ALL",
        prices.priced_model_sql("r")
    ))?;
    type Row = (String, String, Option<String>, String, String, UsageGroup);
    let rows: Vec<Row> = st
        .query_map([], |r| {
            let t = Tokens {
                input: r.get(6)?,
                cache_read: r.get(7)?,
                cache_write_5m: r.get(8)?,
                cache_write_1h: r.get(9)?,
                cache_write_unknown: r.get(10)?,
                output: r.get(11)?,
            };
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                UsageGroup {
                    reqs: r.get(5)?,
                    t,
                    reasoning: r.get(12)?,
                    ..Default::default()
                },
            ))
        })?
        .collect::<Result<_, _>>()?;
    type DshRow = (String, i64, i64, i64, i64, i64);
    let mut unmetered: BTreeMap<String, DshRow> = BTreeMap::new();
    {
        let mut st = store.conn.prepare(
            "SELECT session_id, input_semantics, unmetered_failed_attempts, unmetered_title_calls,
                    unmetered_web_search_calls, semantics_contradictions, steps FROM dsh_sessions",
        )?;
        for r in st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                (
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ),
            ))
        })? {
            let (k, v) = r?;
            unmetered.insert(k, v);
        }
    }
    // dsh `totalTokens` (prompt + completion incl. cache, when the adapter reports it) tells
    // the two readings of `inputTokens` apart: disjoint => input + cache_read + output = total;
    // inclusive => input + output = total
    let mut total_check: BTreeMap<String, (i64, i64, i64)> = BTreeMap::new();
    {
        let mut st = store.conn.prepare(
            "SELECT session_id, count(*),
                    count(*) FILTER (WHERE COALESCE(input_tokens,0) + COALESCE(cache_read_tokens,0) + COALESCE(output_tokens,0) = total_tokens),
                    count(*) FILTER (WHERE COALESCE(input_tokens,0) + COALESCE(output_tokens,0) = total_tokens)
             FROM dsh_usage_raw WHERE total_tokens IS NOT NULL GROUP BY 1",
        )?;
        for r in st.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, (r.get(1)?, r.get(2)?, r.get(3)?)))
        })? {
            let (k, v) = r?;
            total_check.insert(k, v);
        }
    }
    let mut sessions: BTreeMap<String, (String, Vec<serde_json::Value>, UsageGroup, i64)> =
        BTreeMap::new();
    for (sid, harness, provider, model, kind, mut g) in rows {
        g.usd = prices.cost_for(provider.as_deref(), &model, &g.t);
        g.usd_off_peak = prices.cost_off_peak(provider.as_deref(), &model, &g.t);
        let e = sessions
            .entry(sid)
            .or_insert_with(|| (harness.clone(), Vec::new(), UsageGroup::default(), 0));
        e.2.reqs += g.reqs;
        e.2.t.add(&g.t);
        e.2.reasoning += g.reasoning;
        e.2.usd = Some(e.2.usd.unwrap_or(0.0) + g.usd.unwrap_or(0.0));
        if g.usd.is_none() {
            e.3 += g.reqs;
        }
        e.1.push(serde_json::json!({
            "provider": provider,
            "model": model,
            "kind": kind,
            "requests": g.reqs,
            "input": g.t.input,
            "cache_read": g.t.cache_read,
            "cache_write": g.t.cache_write(),
            "output": g.t.output,
            "reasoning": g.reasoning,
            "usd": g.usd.map(usd6),
            "usd_off_peak": g.usd_off_peak.map(usd6),
            "unpriced_reason": g.usd.is_none().then(|| crate::price::unpriced_reason(provider.as_deref(), &model)),
        }));
    }
    // sessions with no billed call at all are listed too
    {
        let mut st = store
            .conn
            .prepare("SELECT session_id, harness FROM sessions")?;
        for r in st.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })? {
            let (sid, h) = r?;
            sessions.entry(sid).or_insert_with(|| {
                (
                    h.unwrap_or_else(|| "-".into()),
                    Vec::new(),
                    UsageGroup::default(),
                    0,
                )
            });
        }
    }
    let docs: Vec<serde_json::Value> = sessions
        .iter()
        .map(|(sid, (harness, groups, tot, unpriced))| {
            let um = unmetered.get(sid);
            serde_json::json!({
                "session_id": sid,
                "harness": harness,
                "requests": tot.reqs,
                "input": tot.t.input,
                "cache_read": tot.t.cache_read,
                "cache_write": tot.t.cache_write(),
                "output": tot.t.output,
                "reasoning": tot.reasoning,
                "usd_priced_part": usd6(tot.usd.unwrap_or(0.0)),
                "unpriced_requests": unpriced,
                "steps": um.map(|u| u.5),
                "input_semantics": um.map(|u| u.0.clone()),
                "semantics_contradictions": um.map(|u| u.4),
                "unmetered": um.map(|u| serde_json::json!({
                    "failed_attempts": u.1, "title_calls": u.2, "web_search_calls": u.3,
                })),
                "total_tokens_check": total_check.get(sid).map(|(n, dj, inc)| serde_json::json!({
                    "rows_with_total": n, "match_disjoint": dj, "match_inclusive": inc,
                })),
                "groups": groups,
            })
        })
        .collect();
    if json {
        let doc = serde_json::json!({"hl": crate::build_info(), "prices_as_of": prices.meta.as_of, "sessions": docs});
        return Ok(serde_json::to_string_pretty(&doc)? + "\n");
    }
    let mut o = String::new();
    writeln!(
        o,
        "billed calls per session (reasoning is part of output; $ at peak list rate, * = some groups unpriced)"
    )?;
    writeln!(o, "prices as_of {}", prices.meta.as_of)?;
    for d in &docs {
        writeln!(o)?;
        let star = match d["unpriced_requests"].as_i64() {
            Some(n) if n > 0 => format!(" + {n} unpriced requests"),
            _ => String::new(),
        };
        writeln!(
            o,
            "{} {}  requests {}  input {}  cache_read {}  cache_write {}  output {}  reasoning {}  usd {:.4}{star}",
            d["harness"].as_str().unwrap_or("-"),
            d["session_id"].as_str().unwrap_or("-"),
            d["requests"],
            d["input"],
            d["cache_read"],
            d["cache_write"],
            d["output"],
            d["reasoning"],
            d["usd_priced_part"].as_f64().unwrap_or(0.0)
        )?;
        if let Some(u) = d["unmetered"].as_object() {
            writeln!(
                o,
                "  steps {}  unmetered calls (no usage in the log; totals are a lower bound): failed attempts {}, title {}, web search {}  input semantics {} (contradictions {})",
                d["steps"], u["failed_attempts"], u["title_calls"], u["web_search_calls"],
                d["input_semantics"].as_str().unwrap_or("-"), d["semantics_contradictions"]
            )?;
        }
        if let Some(c) = d["total_tokens_check"].as_object() {
            writeln!(
                o,
                "  totalTokens check: rows {}  input+cache_read+output=total {}  input+output=total {}",
                c["rows_with_total"], c["match_disjoint"], c["match_inclusive"]
            )?;
        }
        for g in d["groups"].as_array().into_iter().flatten() {
            let usd = match g["usd"].as_f64() {
                Some(x) => format!("{x:.4}"),
                None => format!(
                    "unpriced ({})",
                    g["unpriced_reason"].as_str().unwrap_or("-")
                ),
            };
            let off = g["usd_off_peak"]
                .as_f64()
                .map(|x| format!("  off-peak {x:.4}"))
                .unwrap_or_default();
            writeln!(
                o,
                "  {:<18} {:<30} {:<10} {:>5} {:>12} {:>12} {:>9} {:>10} {:>10}  {usd}{off}",
                g["provider"].as_str().unwrap_or("-"),
                g["model"].as_str().unwrap_or("-"),
                g["kind"].as_str().unwrap_or("-"),
                g["requests"],
                g["input"],
                g["cache_read"],
                g["cache_write"],
                g["output"],
                g["reasoning"]
            )?;
        }
    }
    Ok(o)
}
