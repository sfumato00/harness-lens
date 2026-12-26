//! `hl report summary` and `hl report requests`: totals and per-request numbers for other
//! programs. Neither prints a path, a session id or any text of a session.

use crate::model::Tokens;
use crate::price::Prices;
use crate::store::Store;
use crate::util::{format_ts_ms, sha256_hex};
use anyhow::Result;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

/// Requests counted by a report: all, or those from a point in time on.
pub struct Window {
    label: String,
    /// ISO UTC time (or date), compared as text with the times of the transcripts
    from: Option<String>,
}

impl Window {
    pub fn since(date: &str) -> Window {
        Window {
            label: format!("since {date}"),
            from: Some(date.to_string()),
        }
    }

    /// `24h`, `7d` or `30d` before now; anything else means everything.
    pub fn back_from_now(name: &str) -> Window {
        let hours = match name {
            "24h" => 24,
            "7d" => 7 * 24,
            "30d" => 30 * 24,
            _ => {
                return Window {
                    label: "all".into(),
                    from: None,
                }
            }
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        Window {
            label: name.into(),
            from: Some(format_ts_ms(now - hours * 3_600_000)),
        }
    }

    /// SQL parameter: every time is `>= ''`.
    fn lower_bound(&self) -> &str {
        self.from.as_deref().unwrap_or("")
    }
}

/// One request or one server-side (advisor) iteration of a request.
struct Row {
    key: String,
    /// `None` for the request itself, else the index of the iteration
    iteration: Option<i64>,
    session: String,
    harness: String,
    cwd: Option<String>,
    ts: Option<String>,
    provider: Option<String>,
    model: String,
    t: Tokens,
    task: Option<String>,
    phase: String,
    role: String,
    reason: Option<String>,
}

/// Derive an R7-sanitized repo slug from a session `cwd`.
/// Never emits host-absolute paths, usernames, or path separators; returns `"unknown"`
/// when `cwd` is `None`, empty, a root/home directory, or otherwise unresolvable.
pub fn repo_slug_from_cwd(cwd: Option<&str>) -> String {
    let raw = match cwd {
        Some(s) => s.trim(),
        None => return "unknown".into(),
    };
    if raw.is_empty() {
        return "unknown".into();
    }
    let segments: Vec<&str> = raw
        .split(['/', '\\'])
        .filter(|seg| !seg.is_empty())
        .collect();
    if segments.is_empty() {
        return "unknown".into();
    }
    // Never leak usernames when cwd is a user's home directory (/Users/<user>, /home/<user>, C:\Users\<user>).
    if segments.len() == 2
        && (segments[0].eq_ignore_ascii_case("users") || segments[0].eq_ignore_ascii_case("home"))
    {
        return "unknown".into();
    }
    if segments.len() == 3
        && segments[0].len() == 2
        && segments[0].ends_with(':')
        && segments[1].eq_ignore_ascii_case("users")
    {
        return "unknown".into();
    }
    let last = segments[segments.len() - 1];
    if last == "." || last == ".." || (last.len() == 2 && last.ends_with(':')) {
        return "unknown".into();
    }
    let mut slug = String::with_capacity(last.len().min(64));
    let mut prev_dash = false;
    for ch in last.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' {
            slug.push(ch);
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
        if slug.len() >= 64 {
            break;
        }
    }
    let trimmed = slug.trim_matches(|c| c == '-' || c == '.');
    if trimmed.is_empty() {
        "unknown".into()
    } else {
        trimmed.to_string()
    }
}

fn load(store: &Store, w: &Window) -> Result<Vec<Row>> {
    let mut st = store.conn.prepare(
        "WITH r AS (
           SELECT q.request_key, NULL::BIGINT AS idx, q.session_id, q.ts, q.provider, q.model, q.input, q.cache_read,
                  q.cache_write_5m, q.cache_write_1h, q.cache_write_unknown, q.output
           FROM llm_requests q
           UNION ALL
           SELECT i.request_key, i.idx, q.session_id, q.ts, NULL, i.model, i.input, i.cache_read,
                  i.cache_write_5m, i.cache_write_1h, i.cache_write_unknown, i.output
           FROM server_iterations i JOIN llm_requests q USING (request_key))
         SELECT r.request_key, r.idx, r.session_id, COALESCE(s.harness, '-'), r.ts, r.provider, COALESCE(r.model, ''),
                COALESCE(r.input, 0), COALESCE(r.cache_read, 0), COALESCE(r.cache_write_5m, 0),
                COALESCE(r.cache_write_1h, 0), COALESCE(r.cache_write_unknown, 0), COALESCE(r.output, 0),
                a.task_id, COALESCE(a.phase, 'unattributed'), COALESCE(a.role, 'unknown'), a.reason, s.cwd
         FROM r LEFT JOIN sessions s USING (session_id) LEFT JOIN attributions a USING (request_key)
         WHERE COALESCE(r.ts, '') >= ?
         ORDER BY r.ts NULLS FIRST, r.request_key, r.idx NULLS FIRST",
    )?;
    let rows = st
        .query_map([w.lower_bound()], |r| {
            Ok(Row {
                key: r.get(0)?,
                iteration: r.get(1)?,
                session: r.get(2)?,
                harness: r.get(3)?,
                cwd: r.get(17)?,
                ts: r.get(4)?,
                provider: r.get(5)?,
                model: r.get(6)?,
                t: Tokens {
                    input: r.get(7)?,
                    cache_read: r.get(8)?,
                    cache_write_5m: r.get(9)?,
                    cache_write_1h: r.get(10)?,
                    cache_write_unknown: r.get(11)?,
                    output: r.get(12)?,
                },
                task: r.get(13)?,
                phase: r.get(14)?,
                role: r.get(15)?,
                reason: r.get(16)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

/// Sums over requests, and over the advisor iterations inside them.
#[derive(Default)]
struct Sums {
    requests: i64,
    iterations: i64,
    t: Tokens,
    usd: f64,
    priced: i64,
    unpriced: i64,
}

impl Sums {
    fn add(&mut self, r: &Row, usd: Option<f64>) {
        match r.iteration {
            None => self.requests += 1,
            Some(_) => self.iterations += 1,
        }
        self.t.add(&r.t);
        match usd {
            Some(c) => {
                self.usd += c;
                self.priced += 1;
            }
            None => self.unpriced += 1,
        }
    }

    /// `usd` covers the priced rows only; `unpriced` says how many are missing from it.
    fn json(&self) -> Value {
        json!({
            "requests": self.requests,
            "advisor_iterations": self.iterations,
            "input": self.t.input,
            "cache_read": self.t.cache_read,
            "cache_write": self.t.cache_write(),
            "output": self.t.output,
            "usd": (self.usd * 1e6).round() / 1e6,
            "unpriced": self.unpriced,
        })
    }
}

fn pct(part: i64, whole: i64) -> Value {
    if whole == 0 {
        return Value::Null; // nothing to cover is not full coverage
    }
    json!((part as f64 / whole as f64 * 1e4).round() / 100.0)
}

fn provider_namespace(prices: &Prices, r: &Row) -> String {
    if let Some(p) = r.provider.as_deref().filter(|p| !p.is_empty()) {
        return prices
            .providers
            .get(p)
            .map(String::as_str)
            .unwrap_or(p)
            .to_string();
    }
    if let Some((key, _)) = prices.keyed_entry_for(None, &r.model) {
        if let Some((ns, _)) = key.split_once('/') {
            return ns.to_string();
        }
    }
    match r.harness.as_str() {
        "claude-code" => "anthropic".into(),
        "codex" => "openai".into(),
        "dsh" => "deepseek".into(),
        "cursor" => "cursor".into(),
        _ => "unknown".into(),
    }
}

fn unmetered_reason(harness: &str) -> &'static str {
    match harness {
        "antigravity" => "local_transcript_omits_provider_tokens",
        "cursor" => "cursor_ide_transcript_omits_usage",
        _ => "no_provider_usage_recorded",
    }
}

/// Totals of a window. Times are request times (or session/tool times for unmetered harnesses);
/// compactions and rework rounds have no time of their own and count for every session in the
/// window.
fn build(store: &Store, prices: &Prices, w: &Window) -> Result<Value> {
    let rows = load(store, w)?;
    let mut total = Sums::default();
    let mut sessions: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut active_sessions: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut harness_covs: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut harness_compactions: BTreeMap<String, i64> = BTreeMap::new();
    let mut repo_sessions: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut repo_active_sessions: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut repo_covs: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut repo_compactions: BTreeMap<String, i64> = BTreeMap::new();
    let mut by_repo_sums: BTreeMap<String, Sums> = BTreeMap::new();
    let mut by_harness: BTreeMap<String, Sums> = BTreeMap::new();
    let mut by_provider: BTreeMap<String, Sums> = BTreeMap::new();
    let mut by_model: BTreeMap<&str, Sums> = BTreeMap::new();
    let mut by_phase: BTreeMap<&str, Sums> = BTreeMap::new();
    let mut by_task: BTreeMap<&str, Sums> = BTreeMap::new();
    let mut unpriced_models: BTreeSet<&str> = BTreeSet::new();
    let mut reasons: BTreeMap<&str, i64> = BTreeMap::new();
    let (mut attributed, mut no_task) = (0i64, 0i64);
    for r in &rows {
        let usd = prices.request_cost(r.provider.as_deref(), &r.model, &r.t);
        if usd.is_none() {
            unpriced_models.insert(&r.model);
        }
        let repo = repo_slug_from_cwd(r.cwd.as_deref());
        sessions
            .entry(r.harness.clone())
            .or_default()
            .insert(r.session.clone());
        active_sessions
            .entry(r.harness.clone())
            .or_default()
            .insert(r.session.clone());
        repo_sessions
            .entry(repo.clone())
            .or_default()
            .insert(r.session.clone());
        repo_active_sessions
            .entry(repo.clone())
            .or_default()
            .insert(r.session.clone());
        total.add(r, usd);
        by_repo_sums.entry(repo).or_default().add(r, usd);
        by_harness.entry(r.harness.clone()).or_default().add(r, usd);
        let prov = provider_namespace(prices, r);
        by_provider.entry(prov).or_default().add(r, usd);
        by_model.entry(&r.model).or_default().add(r, usd);
        by_phase.entry(&r.phase).or_default().add(r, usd);
        if let Some(t) = &r.task {
            by_task.entry(t).or_default().add(r, usd);
        }
        if r.iteration.is_none() {
            if r.phase != "unattributed" {
                attributed += 1;
            } else {
                let reason = r.reason.as_deref().unwrap_or("unknown");
                no_task += i64::from(reason == "no_active_task");
                *reasons.entry(reason).or_default() += 1;
            }
        }
    }
    let active = total.requests - no_task;

    // Query sessions directly so unmetered harnesses (Antigravity, Cursor IDE) appear even
    // when they have zero llm_requests rows. Compatible with pre-C3 DBs lacking token_coverage.
    let has_token_cov: bool = store.conn.query_row(
        "SELECT count(*) > 0 FROM information_schema.columns
         WHERE table_name = 'sessions' AND column_name = 'token_coverage'",
        [],
        |r| r.get(0),
    )?;
    let cov_expr = if has_token_cov {
        "COALESCE(token_coverage, 'full')"
    } else {
        "'full'"
    };
    let has_compaction_events: bool = store.conn.query_row(
        "SELECT count(*) > 0 FROM information_schema.tables
         WHERE table_name = 'compaction_events'",
        [],
        |r| r.get(0),
    )?;
    let in_window_sql = "(session_id IN (SELECT session_id FROM llm_requests WHERE COALESCE(ts, '') >= ?)
        OR (session_id NOT IN (SELECT session_id FROM llm_requests)
            AND (COALESCE(ended_at, started_at, '') >= ?
                 OR session_id IN (SELECT session_id FROM tool_calls WHERE COALESCE(ts_start, '') >= ?))))";
    let lb = w.lower_bound();
    let mut sess_st = store.conn.prepare(&format!(
        "SELECT session_id, COALESCE(harness, '-'), COALESCE(compactions, 0)::BIGINT, {cov_expr}, cwd
         FROM sessions WHERE {in_window_sql}"
    ))?;
    let sess_rows: Vec<(String, String, i64, String, Option<String>)> = sess_st
        .query_map([lb, lb, lb], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<Result<_, _>>()?;
    let mut compactions = 0i64;
    for (sid, h, comp, cov, cwd) in sess_rows {
        let repo = repo_slug_from_cwd(cwd.as_deref());
        sessions.entry(h.clone()).or_default().insert(sid.clone());
        harness_covs
            .entry(h.clone())
            .or_default()
            .insert(cov.clone());
        repo_sessions.entry(repo.clone()).or_default().insert(sid);
        repo_covs.entry(repo.clone()).or_default().insert(cov);
        if !has_compaction_events {
            *harness_compactions.entry(h).or_default() += comp;
            *repo_compactions.entry(repo).or_default() += comp;
            compactions += comp;
        }
    }
    if has_compaction_events {
        let mut ce_st = store.conn.prepare(
            "SELECT COALESCE(harness, '-'), count(DISTINCT event_id)::BIGINT
             FROM compaction_events WHERE COALESCE(ts, '') >= ? GROUP BY 1",
        )?;
        for row in ce_st.query_map([lb], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
            let (h, c) = row?;
            *harness_compactions.entry(h).or_default() += c;
            compactions += c;
        }
        let mut rce_st = store.conn.prepare(
            "SELECT s.cwd, count(DISTINCT ce.event_id)::BIGINT
             FROM compaction_events ce LEFT JOIN sessions s USING (session_id)
             WHERE COALESCE(ce.ts, '') >= ? GROUP BY 1",
        )?;
        for row in rce_st.query_map([lb], |r| {
            Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)?))
        })? {
            let (cwd, c) = row?;
            let repo = repo_slug_from_cwd(cwd.as_deref());
            *repo_compactions.entry(repo).or_default() += c;
        }
        // Mixed-DB fallback for un-migrated legacy sessions lacking compaction_events rows.
        let mut leg_st = store.conn.prepare(&format!(
            "SELECT COALESCE(harness, '-'), COALESCE(sum(COALESCE(compactions, 0)), 0)::BIGINT
             FROM sessions
             WHERE {in_window_sql}
               AND COALESCE(compactions, 0) > 0
               AND session_id NOT IN (SELECT DISTINCT session_id FROM compaction_events)
             GROUP BY 1"
        ))?;
        for row in leg_st.query_map([lb, lb, lb], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })? {
            let (h, c) = row?;
            *harness_compactions.entry(h).or_default() += c;
            compactions += c;
        }
        let mut rleg_st = store.conn.prepare(&format!(
            "SELECT cwd, COALESCE(sum(COALESCE(compactions, 0)), 0)::BIGINT
             FROM sessions
             WHERE {in_window_sql}
               AND COALESCE(compactions, 0) > 0
               AND session_id NOT IN (SELECT DISTINCT session_id FROM compaction_events)
             GROUP BY 1"
        ))?;
        for row in rleg_st.query_map([lb, lb, lb], |r| {
            Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)?))
        })? {
            let (cwd, c) = row?;
            let repo = repo_slug_from_cwd(cwd.as_deref());
            *repo_compactions.entry(repo).or_default() += c;
        }
    }

    let mut active_st = store.conn.prepare(&format!(
        "SELECT session_id, COALESCE(harness, '-'), cwd
         FROM sessions
         WHERE {in_window_sql}
           AND (session_id IN (SELECT session_id FROM llm_requests)
                OR session_id IN (SELECT session_id FROM tool_calls))"
    ))?;
    for row in active_st.query_map([lb, lb, lb], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    })? {
        let (sid, h, cwd) = row?;
        active_sessions.entry(h).or_default().insert(sid.clone());
        repo_active_sessions
            .entry(repo_slug_from_cwd(cwd.as_deref()))
            .or_default()
            .insert(sid);
    }

    let rework: i64 = store.conn.query_row(
        &format!(
            "SELECT COALESCE(sum(rework_rounds), 0)::BIGINT FROM session_outcomes
             WHERE session_id IN (SELECT session_id FROM sessions WHERE {in_window_sql})
                OR session_id IN (SELECT session_id FROM llm_requests WHERE COALESCE(ts, '') >= ?)"
        ),
        [lb, lb, lb, lb],
        |r| r.get(0),
    )?;
    let calls: i64 = store.conn.query_row(
        "SELECT count(*) FROM tool_calls WHERE COALESCE(ts_start, '') >= ?",
        [lb],
        |r| r.get(0),
    )?;
    let mut st = store.conn.prepare(
        "SELECT COALESCE(error_category, 'unclassified'), count(*) FROM tool_calls
         WHERE status = 'error' AND COALESCE(ts_start, '') >= ? GROUP BY 1 ORDER BY 1",
    )?;
    let errors: BTreeMap<String, i64> = st
        .query_map([lb], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;

    let mut tc_by_harness: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    let mut htc_st = store.conn.prepare(
        "SELECT COALESCE(s.harness, '-'), count(*),
                COALESCE(sum(CASE WHEN tc.status = 'error' THEN 1 ELSE 0 END), 0)::BIGINT
         FROM tool_calls tc LEFT JOIN sessions s USING (session_id)
         WHERE COALESCE(tc.ts_start, '') >= ?
         GROUP BY 1",
    )?;
    for row in htc_st.query_map([lb], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })? {
        let (h, c, e) = row?;
        tc_by_harness.insert(h, (c, e));
    }

    let mut tc_by_repo: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    let mut rtc_st = store.conn.prepare(
        "SELECT s.cwd, count(*),
                COALESCE(sum(CASE WHEN tc.status = 'error' THEN 1 ELSE 0 END), 0)::BIGINT
         FROM tool_calls tc LEFT JOIN sessions s USING (session_id)
         WHERE COALESCE(tc.ts_start, '') >= ?
         GROUP BY 1",
    )?;
    for row in rtc_st.query_map([lb], |r| {
        Ok((
            r.get::<_, Option<String>>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })? {
        let (cwd, c, e) = row?;
        let repo = repo_slug_from_cwd(cwd.as_deref());
        let entry = tc_by_repo.entry(repo).or_default();
        entry.0 += c;
        entry.1 += e;
    }

    let mut all_repos: BTreeSet<String> = BTreeSet::new();
    all_repos.extend(repo_sessions.keys().cloned());
    all_repos.extend(tc_by_repo.keys().cloned());
    all_repos.extend(repo_compactions.keys().cloned());

    let mut by_repo_json = Map::new();
    for repo in all_repos {
        let sums = by_repo_sums.get(&repo);
        let covs = repo_covs.get(&repo);
        let has_metered = sums.is_some_and(|s| s.requests > 0 || s.iterations > 0);
        let all_unmetered = !has_metered
            && covs.is_some_and(|c| !c.is_empty() && c.iter().all(|x| x == "unmetered"));
        let token_coverage = if all_unmetered {
            "unmetered"
        } else if covs.is_some_and(|c| c.iter().any(|x| x != "full")) {
            "partial"
        } else {
            "full"
        };
        let r_sessions = repo_sessions.get(&repo).map_or(0, BTreeSet::len);
        let r_active = repo_active_sessions.get(&repo).map_or(0, BTreeSet::len);
        let (r_calls, r_errs) = tc_by_repo.get(&repo).copied().unwrap_or((0, 0));
        let r_comp = repo_compactions.get(&repo).copied().unwrap_or(0);
        let r_requests = if token_coverage == "unmetered" {
            0
        } else {
            sums.map_or(0, |s| s.requests)
        };
        let metered_usd = if token_coverage == "unmetered" {
            Value::Null
        } else {
            match sums {
                Some(s) if s.priced > 0 => json!((s.usd * 1e6).round() / 1e6),
                _ => Value::Null,
            }
        };
        by_repo_json.insert(
            repo,
            json!({
                "sessions": r_sessions,
                "active_sessions": r_active,
                "tool_calls": r_calls,
                "tool_errors": r_errs,
                "compactions": r_comp,
                "requests": r_requests,
                "metered_usd": metered_usd,
                "token_coverage": token_coverage,
            }),
        );
    }

    let mut by_harness_json = Map::new();
    for (h, sids) in &sessions {
        let sums = by_harness.get(h);
        let covs = harness_covs.get(h);
        let has_metered = sums.is_some_and(|s| s.requests > 0 || s.iterations > 0);
        let all_unmetered = !has_metered
            && covs.is_some_and(|c| !c.is_empty() && c.iter().all(|x| x == "unmetered"));
        let token_coverage = if all_unmetered {
            "unmetered"
        } else if covs.is_some_and(|c| c.iter().any(|x| x != "full")) {
            "partial"
        } else {
            "full"
        };
        let (h_calls, h_errs) = tc_by_harness.get(h).copied().unwrap_or((0, 0));
        let h_comp = harness_compactions.get(h).copied().unwrap_or(0);
        let h_active = active_sessions.get(h).map_or(0, BTreeSet::len);
        let entry = if token_coverage == "unmetered" {
            json!({
                "token_coverage": "unmetered",
                "unmetered_reason": unmetered_reason(h),
                "sessions": sids.len(),
                "active_sessions": h_active,
                "requests": 0,
                "advisor_iterations": 0,
                "input": Value::Null,
                "cache_read": Value::Null,
                "cache_write": Value::Null,
                "output": Value::Null,
                "usd": Value::Null,
                "unpriced": 0,
                "tool_calls": h_calls,
                "tool_errors": h_errs,
                "compactions": h_comp,
            })
        } else {
            let mut v = sums
                .map(Sums::json)
                .unwrap_or_else(|| Sums::default().json());
            if let Some(m) = v.as_object_mut() {
                m.insert("token_coverage".into(), json!(token_coverage));
                m.insert("sessions".into(), json!(sids.len()));
                m.insert("active_sessions".into(), json!(h_active));
                m.insert("tool_calls".into(), json!(h_calls));
                m.insert("tool_errors".into(), json!(h_errs));
                m.insert("compactions".into(), json!(h_comp));
            }
            v
        };
        by_harness_json.insert(h.clone(), entry);
    }

    let totals_json = if by_provider.len() > 1 {
        json!({
            "requests": total.requests,
            "advisor_iterations": total.iterations,
            "input": Value::Null,
            "cache_read": Value::Null,
            "cache_write": Value::Null,
            "output": Value::Null,
            "usd": (total.usd * 1e6).round() / 1e6,
            "unpriced": total.unpriced,
            "cross_provider_tokens_omitted": true,
        })
    } else {
        total.json()
    };

    let group_str = |m: &BTreeMap<String, Sums>| -> Value {
        Value::Object(
            m.iter()
                .map(|(k, s)| (k.clone(), s.json()))
                .collect::<Map<_, _>>(),
        )
    };
    let group = |m: &BTreeMap<&str, Sums>| -> Value {
        Value::Object(
            m.iter()
                .map(|(k, s)| (k.to_string(), s.json()))
                .collect::<Map<_, _>>(),
        )
    };
    Ok(json!({
        "hl": crate::build_info(),
        "prices_as_of": prices.meta.as_of,
        "window": w.label,
        "from": w.from,
        "first_request_at": rows.iter().find_map(|r| r.ts.clone()),
        "latest_request_at": rows.iter().rev().find_map(|r| r.ts.clone()),
        "sessions": sessions.values().map(BTreeSet::len).sum::<usize>(),
        "active_sessions": active_sessions.values().map(BTreeSet::len).sum::<usize>(),
        "sessions_by_harness": sessions
            .iter()
            .map(|(k, v)| (k.clone(), json!(v.len())))
            .collect::<Map<_, _>>(),
        "totals": totals_json,
        "unpriced_models": unpriced_models,
        "compactions": compactions,
        "rework_rounds": rework,
        "attribution": {
            "active_task_requests": active,
            "attributed": attributed,
            "coverage_pct": pct(attributed, active),
            "no_active_task_requests": no_task,
            "unattributed_by_reason": reasons,
        },
        "tool_friction": {
            "calls": calls,
            "errors": errors.values().sum::<i64>(),
            "errors_by_category": errors,
        },
        "by_harness": Value::Object(by_harness_json),
        "by_repo": Value::Object(by_repo_json),
        "by_provider": group_str(&by_provider),
        "by_model": group(&by_model),
        "by_phase": group(&by_phase),
        "by_task": group(&by_task),
    }))
}

pub fn report(store: &Store, prices: &Prices, w: &Window, json: bool) -> Result<String> {
    let v = build(store, prices, w)?;
    if json {
        return Ok(serde_json::to_string_pretty(&v)? + "\n");
    }
    let mut o = String::new();
    writeln!(o, "summary ({})", w.label)?;
    writeln!(o, "prices as_of {}", prices.meta.as_of)?;
    let text = |x: &Value| x.as_str().unwrap_or("-").to_string();
    writeln!(
        o,
        "requests from {} to {}",
        text(&v["first_request_at"]),
        text(&v["latest_request_at"])
    )?;
    writeln!(o, "sessions {}", v["sessions"])?;
    let line = |s: &Value| {
        if s["token_coverage"].as_str() == Some("unmetered") {
            return format!(
                "unknown (unmetered)  sessions {}  tool_calls {}  errors {}  compactions {}",
                s["sessions"], s["tool_calls"], s["tool_errors"], s["compactions"]
            );
        }
        if s["cross_provider_tokens_omitted"].as_bool() == Some(true) {
            return format!(
                "requests {}  advisor {}  tokens omitted (multi-provider; see by_provider)  usd {:.4}  unpriced {}",
                s["requests"],
                s["advisor_iterations"],
                s["usd"].as_f64().unwrap_or(0.0),
                s["unpriced"]
            );
        }
        format!(
            "requests {}  advisor {}  input {}  cache_read {}  cache_write {}  output {}  usd {:.4}  unpriced {}",
            s["requests"],
            s["advisor_iterations"],
            s["input"],
            s["cache_read"],
            s["cache_write"],
            s["output"],
            s["usd"].as_f64().unwrap_or(0.0),
            s["unpriced"]
        )
    };
    writeln!(o, "total  {}", line(&v["totals"]))?;
    for g in [
        "by_harness",
        "by_provider",
        "by_model",
        "by_phase",
        "by_task",
    ] {
        writeln!(o, "{}", g.replace('_', " "))?;
        for (k, s) in v[g].as_object().into_iter().flatten() {
            writeln!(o, "  {k:<36} {}", line(s))?;
        }
    }
    writeln!(o, "by repo")?;
    for (k, s) in v["by_repo"].as_object().into_iter().flatten() {
        let usd_part = match s["metered_usd"].as_f64() {
            Some(u) => format!("metered_usd {u:.4}"),
            None => "metered_usd unknown (unmetered)".to_string(),
        };
        writeln!(
            o,
            "  {k:<36} sessions {}  active {}  requests {}  tool_calls {}  errors {}  compactions {}  {}  coverage {}",
            s["sessions"],
            s["active_sessions"],
            s["requests"],
            s["tool_calls"],
            s["tool_errors"],
            s["compactions"],
            usd_part,
            s["token_coverage"].as_str().unwrap_or("unknown")
        )?;
    }
    let a = &v["attribution"];
    writeln!(
        o,
        "attributed {} of {} requests with an active task ({}%); {} without a task",
        a["attributed"], a["active_task_requests"], a["coverage_pct"], a["no_active_task_requests"]
    )?;
    for (k, n) in a["unattributed_by_reason"]
        .as_object()
        .into_iter()
        .flatten()
    {
        writeln!(o, "  {k:<36} {n}")?;
    }
    let f = &v["tool_friction"];
    writeln!(o, "failed tool calls {} of {}", f["errors"], f["calls"])?;
    for (k, n) in f["errors_by_category"].as_object().into_iter().flatten() {
        writeln!(o, "  {k:<36} {n}")?;
    }
    writeln!(
        o,
        "compactions {}  rework rounds {} (whole sessions with a request in the window)",
        v["compactions"], v["rework_rounds"]
    )?;
    Ok(o)
}

/// Every request and iteration, ids hashed (SHA-256), in time order.
pub fn requests(store: &Store, prices: &Prices) -> Result<String> {
    let rows: Vec<Value> = load(store, &Window::back_from_now("all"))?
        .iter()
        .map(|r| {
            json!({
                "key": sha256_hex(r.key.as_bytes()),
                "iteration": r.iteration,
                "session": sha256_hex(r.session.as_bytes()),
                "ts": r.ts,
                "model": r.model,
                "input": r.t.input,
                "cache_read": r.t.cache_read,
                "cache_write_5m": r.t.cache_write_5m,
                "cache_write_1h": r.t.cache_write_1h,
                "cache_write_unknown": r.t.cache_write_unknown,
                "output": r.t.output,
                "usd": prices.request_cost(r.provider.as_deref(), &r.model, &r.t),
                "task": r.task,
                "phase": r.phase,
                "role": r.role,
                "reason": r.reason,
            })
        })
        .collect();
    Ok(serde_json::to_string(&json!({
        "hl": crate::build_info(),
        "prices_as_of": prices.meta.as_of,
        "requests": rows,
    }))? + "\n")
}

#[cfg(test)]
mod tests {
    use super::repo_slug_from_cwd;

    #[test]
    fn repo_slug_sanitizes_paths_and_falls_back_to_unknown() {
        assert_eq!(repo_slug_from_cwd(None), "unknown");
        assert_eq!(repo_slug_from_cwd(Some("")), "unknown");
        assert_eq!(repo_slug_from_cwd(Some("   ")), "unknown");
        assert_eq!(repo_slug_from_cwd(Some("/")), "unknown");
        assert_eq!(repo_slug_from_cwd(Some("\\")), "unknown");
        assert_eq!(repo_slug_from_cwd(Some("C:\\")), "unknown");
        assert_eq!(repo_slug_from_cwd(Some("/Users/secretuser")), "unknown");
        assert_eq!(repo_slug_from_cwd(Some("/home/secretuser/")), "unknown");
        assert_eq!(repo_slug_from_cwd(Some("C:\\Users\\secretuser")), "unknown");
        assert_eq!(
            repo_slug_from_cwd(Some("/Users/secretuser/repos/personal-harness")),
            "personal-harness"
        );
        assert_eq!(
            repo_slug_from_cwd(Some("/Users/secretuser/repos/personal-harness/")),
            "personal-harness"
        );
        assert_eq!(
            repo_slug_from_cwd(Some("C:\\Users\\secretuser\\repos\\my_app\\")),
            "my_app"
        );
        assert_eq!(repo_slug_from_cwd(Some("/tmp/my repo! 123")), "my-repo-123");
        assert_eq!(repo_slug_from_cwd(Some("/Users/dev/.dotfiles")), "dotfiles");
        assert_eq!(repo_slug_from_cwd(Some("/Users/dev/...")), "unknown");
    }
}
