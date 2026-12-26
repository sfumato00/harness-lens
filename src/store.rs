//! DuckDB store: schema, idempotent writes, and the derived `llm_requests` table.
//!
//! Source tables (`cc_requests` from transcripts, `otel_requests` from OTel) are written
//! per source and never merged in place. `llm_requests`, `attributions`, `phase_spans` and
//! `outcomes` are rebuilt from them after every ingest, so ingest order does not matter and
//! re-ingesting the same input leaves the store unchanged.

use crate::cc::transcript::ParsedSession;
use crate::model::*;
use anyhow::{bail, Context, Result};
use duckdb::{params, AccessMode, Config, Connection};
use std::collections::HashMap;
use std::path::Path;

pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS sessions(
  session_id VARCHAR PRIMARY KEY, harness VARCHAR, cli_version VARCHAR, cwd VARCHAR,
  started_at VARCHAR, ended_at VARCHAR, manifest_hash VARCHAR, source_path VARCHAR);
CREATE TABLE IF NOT EXISTS agents(
  agent_id VARCHAR PRIMARY KEY, session_id VARCHAR, parent_agent_id VARCHAR, role VARCHAR,
  agent_type VARCHAR, tool_use_id VARCHAR, resolved_model VARCHAR, spawn_depth BIGINT);
CREATE TABLE IF NOT EXISTS cc_requests(
  request_key VARCHAR PRIMARY KEY, request_id VARCHAR, session_id VARCHAR, agent_id VARCHAR,
  seq BIGINT, ts VARCHAR, model VARCHAR, effort VARCHAR,
  input BIGINT, cache_read BIGINT, cache_write_5m BIGINT, cache_write_1h BIGINT, cache_write_unknown BIGINT, output BIGINT,
  ttl_unknown BOOLEAN, lines BIGINT);
CREATE TABLE IF NOT EXISTS otel_requests(
  request_id VARCHAR PRIMARY KEY, session_id VARCHAR, agent_id VARCHAR, parent_agent_id VARCHAR,
  ts VARCHAR, model VARCHAR, effort VARCHAR, query_source VARCHAR,
  input BIGINT, cache_read BIGINT, cache_creation BIGINT, output BIGINT,
  duration_ms BIGINT, cost_usd DOUBLE, has_event BOOLEAN, has_span BOOLEAN);
CREATE TABLE IF NOT EXISTS llm_requests(
  request_key VARCHAR PRIMARY KEY, request_id VARCHAR, session_id VARCHAR, agent_id VARCHAR,
  seq BIGINT, ts VARCHAR, model VARCHAR, effort VARCHAR, query_source VARCHAR,
  input BIGINT, cache_read BIGINT, cache_write_5m BIGINT, cache_write_1h BIGINT, cache_write_unknown BIGINT, output BIGINT,
  ttl_unknown BOOLEAN, duration_ms BIGINT, agent_cost_usd DOUBLE, source_mask INTEGER,
  otel_input BIGINT, otel_cache_read BIGINT, otel_cache_creation BIGINT, otel_output BIGINT);
CREATE INDEX IF NOT EXISTS llm_requests_request_id ON llm_requests(request_id);
CREATE TABLE IF NOT EXISTS tool_calls(
  tool_use_id VARCHAR PRIMARY KEY, session_id VARCHAR, agent_id VARCHAR, request_key VARCHAR,
  ts_start VARCHAR, ts_end VARCHAR, name VARCHAR, status VARCHAR,
  input_chars BIGINT, result_chars BIGINT, subagent_type VARCHAR);
CREATE TABLE IF NOT EXISTS hooks(
  session_id VARCHAR, agent_id VARCHAR, seq BIGINT, ts VARCHAR, kind VARCHAR,
  hook_event VARCHAR, hook_name VARCHAR, exit_code BIGINT, duration_ms BIGINT, output_chars BIGINT,
  PRIMARY KEY(session_id, agent_id, seq));
CREATE TABLE IF NOT EXISTS markers(
  session_id VARCHAR, agent_id VARCHAR, seq BIGINT, sub BIGINT, ts VARCHAR,
  kind VARCHAR, value VARCHAR, ref_id VARCHAR,
  PRIMARY KEY(session_id, agent_id, seq, sub));
CREATE TABLE IF NOT EXISTS server_iterations(
  request_key VARCHAR, idx BIGINT, session_id VARCHAR, kind VARCHAR, model VARCHAR,
  input BIGINT, cache_read BIGINT, cache_write_5m BIGINT, cache_write_1h BIGINT,
  cache_write_unknown BIGINT, output BIGINT,
  PRIMARY KEY(request_key, idx));
CREATE TABLE IF NOT EXISTS manifests(manifest_hash VARCHAR PRIMARY KEY, json VARCHAR);
CREATE TABLE IF NOT EXISTS ingest_duplicates(
  session_id VARCHAR, kind VARCHAR, key VARCHAR, kept_in VARCHAR);
CREATE TABLE IF NOT EXISTS session_env(session_id VARCHAR PRIMARY KEY, json VARCHAR);
CREATE TABLE IF NOT EXISTS trellis_tasks(
  task_id VARCHAR PRIMARY KEY, repo VARCHAR, title_chars BIGINT, status VARCHAR, parent VARCHAR,
  created_at VARCHAR, completed_at VARCHAR, archived BOOLEAN, ac_checked BIGINT, ac_total BIGINT);
CREATE TABLE IF NOT EXISTS attributions(
  request_key VARCHAR PRIMARY KEY, session_id VARCHAR, agent_id VARCHAR, task_id VARCHAR,
  phase VARCHAR, role VARCHAR, evidence VARCHAR, reason VARCHAR);
CREATE TABLE IF NOT EXISTS phase_spans(
  span_id VARCHAR PRIMARY KEY, task_id VARCHAR, phase VARCHAR, agent_id VARCHAR, session_id VARCHAR,
  ts_start VARCHAR, ts_end VARCHAR, requests BIGINT, evidence VARCHAR);
CREATE TABLE IF NOT EXISTS outcomes(
  task_id VARCHAR PRIMARY KEY, check_verdict VARCHAR, check_runs BIGINT, last_check_status VARCHAR,
  implement_runs BIGINT, rework_rounds BIGINT, archived BOOLEAN, wall_s BIGINT, wall_basis VARCHAR,
  ac_checked BIGINT, ac_total BIGINT, sessions BIGINT);
ALTER TABLE outcomes ADD COLUMN IF NOT EXISTS sessions BIGINT;
CREATE TABLE IF NOT EXISTS session_outcomes(
  session_id VARCHAR, task_id VARCHAR, implement_runs BIGINT, check_runs BIGINT, rework_rounds BIGINT,
  last_check_status VARCHAR, wall_s BIGINT, wall_basis VARCHAR, requests BIGINT, active_s BIGINT,
  PRIMARY KEY(session_id, task_id));
CREATE TABLE IF NOT EXISTS session_bench(session_id VARCHAR PRIMARY KEY, run_id VARCHAR, variant VARCHAR);
ALTER TABLE cc_requests ADD COLUMN IF NOT EXISTS provider VARCHAR;
ALTER TABLE cc_requests ADD COLUMN IF NOT EXISTS reasoning BIGINT;
ALTER TABLE cc_requests ADD COLUMN IF NOT EXISTS kind VARCHAR;
CREATE TABLE IF NOT EXISTS ingest_warnings(session_id VARCHAR, kind VARCHAR, detail VARCHAR);
ALTER TABLE llm_requests ADD COLUMN IF NOT EXISTS provider VARCHAR;
ALTER TABLE llm_requests ADD COLUMN IF NOT EXISTS reasoning BIGINT;
ALTER TABLE llm_requests ADD COLUMN IF NOT EXISTS kind VARCHAR;
ALTER TABLE cc_requests ADD COLUMN IF NOT EXISTS source_generation BIGINT;
ALTER TABLE llm_requests ADD COLUMN IF NOT EXISTS source_generation BIGINT;
CREATE TABLE IF NOT EXISTS dsh_sessions(
  session_id VARCHAR PRIMARY KEY, file VARCHAR, format_version BIGINT, generations VARCHAR,
  agent_preset VARCHAR, delegation_depth BIGINT, parent_session VARCHAR, input_semantics VARCHAR,
  semantics_contradictions BIGINT, unmetered_failed_attempts BIGINT, unmetered_title_calls BIGINT,
  unmetered_web_search_calls BIGINT, bad_lines BIGINT, steps BIGINT);
CREATE TABLE IF NOT EXISTS dsh_usage_raw(
  request_key VARCHAR PRIMARY KEY, session_id VARCHAR, input_tokens BIGINT, output_tokens BIGINT,
  cache_read_tokens BIGINT, cache_write_tokens BIGINT, reasoning_tokens BIGINT, total_tokens BIGINT);
ALTER TABLE sessions ADD COLUMN IF NOT EXISTS compactions BIGINT;
ALTER TABLE tool_calls ADD COLUMN IF NOT EXISTS error_category VARCHAR;
ALTER TABLE sessions ADD COLUMN IF NOT EXISTS token_coverage VARCHAR;
CREATE TABLE IF NOT EXISTS compaction_events(
  event_id VARCHAR PRIMARY KEY, session_id VARCHAR, harness VARCHAR, ts VARCHAR);
"#;

pub const TABLES: [&str; 22] = [
    "agents",
    "attributions",
    "cc_requests",
    "compaction_events",
    "dsh_sessions",
    "dsh_usage_raw",
    "hooks",
    "ingest_duplicates",
    "ingest_warnings",
    "llm_requests",
    "manifests",
    "markers",
    "otel_requests",
    "outcomes",
    "phase_spans",
    "server_iterations",
    "session_bench",
    "session_env",
    "session_outcomes",
    "sessions",
    "tool_calls",
    "trellis_tasks",
];

pub struct Store {
    pub conn: Connection,
}

/// A request row as needed by attribution.
#[derive(Debug, Clone)]
pub struct ReqRow {
    pub request_key: String,
    pub session_id: String,
    pub agent_id: String,
    pub seq: Option<i64>,
    pub ts: Option<String>,
}

fn is_lock_conflict(err: &duckdb::Error) -> bool {
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("conflicting lock") || msg.contains("could not set lock")
}

fn open_with_lock_retry<F>(mut open_fn: F) -> std::result::Result<Connection, duckdb::Error>
where
    F: FnMut() -> std::result::Result<Connection, duckdb::Error>,
{
    const DELAYS_MS: [u64; 4] = [100, 200, 400, 800];
    let jitter = (std::process::id() as u64) % 31;
    for &base_ms in &DELAYS_MS {
        match open_fn() {
            Ok(conn) => return Ok(conn),
            Err(e) if is_lock_conflict(&e) => {
                std::thread::sleep(std::time::Duration::from_millis(base_ms + jitter));
            }
            Err(e) => return Err(e),
        }
    }
    open_fn()
}

impl Store {
    pub fn open(path: &Path) -> Result<Store> {
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)?;
            }
        }
        let conn = open_with_lock_retry(|| Connection::open(path))
            .with_context(|| format!("open {}", path.display()))?;
        conn.execute_batch(SCHEMA)?;
        Ok(Store { conn })
    }

    /// Open an existing store for reports: DuckDB refuses every write, nothing is created and
    /// no schema statement runs. Several readers can have the store open at once.
    pub fn open_read_only(path: &Path) -> Result<Store> {
        if !path.is_file() {
            bail!("no store at {} (run an ingest first)", path.display());
        }
        let conn = open_with_lock_retry(|| {
            let config = Config::default().access_mode(AccessMode::ReadOnly)?;
            Connection::open_with_flags(path, config)
        })
        .with_context(|| format!("open {} read-only", path.display()))?;
        let current: i64 = conn.query_row(
            "SELECT count(*) FROM information_schema.columns
             WHERE (table_name = 'sessions' AND column_name = 'compactions')
                OR (table_name = 'tool_calls' AND column_name = 'error_category')",
            [],
            |r| r.get(0),
        )?;
        if current != 2 {
            bail!(
                "{} was written by an older hl: run any ingest once to upgrade it",
                path.display()
            );
        }
        Ok(Store { conn })
    }

    pub fn open_in_memory() -> Result<Store> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        Ok(Store { conn })
    }

    /// Replace everything derived from one transcript session (delete + insert in one transaction).
    ///
    /// An id that another stored session already owns (a request, tool call or agent copied
    /// into a resumed or forked session) is not inserted again: the stored copy is kept, and
    /// the dropped one is recorded in `ingest_duplicates`. Returns the session's duplicates
    /// (within its own files and against other sessions).
    pub fn replace_session(&mut self, p: &ParsedSession) -> Result<Vec<Duplicate>> {
        let sid = &p.session.session_id;
        let tx = self.conn.transaction()?;
        let manifest_hash: Option<String> = tx
            .query_row(
                "SELECT manifest_hash FROM sessions WHERE session_id = ?",
                params![sid],
                |r| r.get(0),
            )
            .ok()
            .flatten();
        for t in [
            "sessions",
            "agents",
            "cc_requests",
            "compaction_events",
            "server_iterations",
            "tool_calls",
            "hooks",
            "markers",
            "ingest_duplicates",
            "dsh_sessions",
            "dsh_usage_raw",
            "ingest_warnings",
        ] {
            tx.execute(
                &format!("DELETE FROM {t} WHERE session_id = ?"),
                params![sid],
            )?;
        }
        // ids owned by other stored sessions: key -> owning session
        let owned = |table: &str, col: &str, keys: Vec<&str>| -> Result<HashMap<String, String>> {
            if keys.is_empty() {
                return Ok(HashMap::new());
            }
            let sql = format!(
                "SELECT k, t.session_id FROM (SELECT unnest(string_split(?, chr(10))) AS k) JOIN {table} t ON t.{col} = k"
            );
            let mut st = tx.prepare(&sql)?;
            let rows = st.query_map(params![keys.join("\n")], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        };
        let req_taken = owned(
            "cc_requests",
            "request_key",
            p.requests.iter().map(|r| r.request_key.as_str()).collect(),
        )?;
        let tool_taken = owned(
            "tool_calls",
            "tool_use_id",
            p.tool_calls
                .iter()
                .map(|t| t.tool_use_id.as_str())
                .collect(),
        )?;
        let agent_taken = owned(
            "agents",
            "agent_id",
            p.agents.iter().map(|a| a.agent_id.as_str()).collect(),
        )?;
        let comp_taken = owned(
            "compaction_events",
            "event_id",
            p.compaction_events
                .iter()
                .map(|c| c.event_id.as_str())
                .collect(),
        )?;
        let mut dups = p.duplicates.clone();
        for (kind, taken) in [
            ("agent", &agent_taken),
            ("compaction", &comp_taken),
            ("request", &req_taken),
            ("tool_call", &tool_taken),
        ] {
            let mut keys: Vec<(&String, &String)> = taken.iter().collect();
            keys.sort();
            for (k, owner) in keys {
                dups.push(Duplicate {
                    session_id: sid.clone(),
                    kind: kind.into(),
                    key: k.clone(),
                    kept_in: format!("session:{owner}"),
                });
            }
        }
        let owned_compactions = if p.compaction_events.is_empty() {
            p.session.compactions
        } else {
            (p.compaction_events.len() - comp_taken.len()) as i64
        };
        {
            let s = &p.session;
            let cov = s.token_coverage.as_deref().unwrap_or("full");
            tx.execute(
                "INSERT INTO sessions VALUES (?,?,?,?,?,?,?,?,?,?)",
                params![
                    s.session_id,
                    s.harness,
                    s.cli_version,
                    s.cwd,
                    s.started_at,
                    s.ended_at,
                    manifest_hash,
                    s.source_path,
                    owned_compactions,
                    cov
                ],
            )?;
            let mut a = tx.appender("compaction_events")?;
            for c in p
                .compaction_events
                .iter()
                .filter(|c| !comp_taken.contains_key(&c.event_id))
            {
                a.append_row(params![c.event_id, c.session_id, c.harness, c.ts])?;
            }
            a.flush()?;
            let mut a = tx.appender("agents")?;
            for g in p
                .agents
                .iter()
                .filter(|g| !agent_taken.contains_key(&g.agent_id))
            {
                a.append_row(params![
                    g.agent_id,
                    g.session_id,
                    g.parent_agent_id,
                    g.role,
                    g.agent_type,
                    g.tool_use_id,
                    g.resolved_model,
                    g.spawn_depth
                ])?;
            }
            a.flush()?;
            let mut a = tx.appender("cc_requests")?;
            for r in p
                .requests
                .iter()
                .filter(|r| !req_taken.contains_key(&r.request_key))
            {
                let t = &r.tokens;
                a.append_row(params![
                    r.request_key,
                    r.request_id,
                    r.session_id,
                    r.agent_id,
                    r.seq,
                    r.ts,
                    r.model,
                    r.effort,
                    t.input,
                    t.cache_read,
                    t.cache_write_5m,
                    t.cache_write_1h,
                    t.cache_write_unknown,
                    t.output,
                    r.ttl_unknown,
                    r.lines,
                    r.provider,
                    r.reasoning,
                    r.kind,
                    r.source_generation
                ])?;
            }
            a.flush()?;
            let mut a = tx.appender("server_iterations")?;
            for it in p
                .server_iterations
                .iter()
                .filter(|it| !req_taken.contains_key(&it.request_key))
            {
                let t = &it.tokens;
                a.append_row(params![
                    it.request_key,
                    it.idx,
                    p.session.session_id,
                    it.kind,
                    it.model,
                    t.input,
                    t.cache_read,
                    t.cache_write_5m,
                    t.cache_write_1h,
                    t.cache_write_unknown,
                    t.output
                ])?;
            }
            a.flush()?;
            let mut a = tx.appender("tool_calls")?;
            for c in p
                .tool_calls
                .iter()
                .filter(|c| !tool_taken.contains_key(&c.tool_use_id))
            {
                a.append_row(params![
                    c.tool_use_id,
                    c.session_id,
                    c.agent_id,
                    c.request_key,
                    c.ts_start,
                    c.ts_end,
                    c.name,
                    c.status,
                    c.input_chars,
                    c.result_chars,
                    c.subagent_type,
                    c.error_category
                ])?;
            }
            a.flush()?;
            let mut a = tx.appender("hooks")?;
            for h in &p.hooks {
                a.append_row(params![
                    h.session_id,
                    h.agent_id,
                    h.seq,
                    h.ts,
                    h.kind,
                    h.hook_event,
                    h.hook_name,
                    h.exit_code,
                    h.duration_ms,
                    h.output_chars
                ])?;
            }
            a.flush()?;
            let mut a = tx.appender("markers")?;
            for m in &p.markers {
                a.append_row(params![
                    m.session_id,
                    m.agent_id,
                    m.seq,
                    m.sub,
                    m.ts,
                    m.kind,
                    m.value,
                    m.ref_id
                ])?;
            }
            a.flush()?;
            let mut a = tx.appender("ingest_duplicates")?;
            for d in &dups {
                a.append_row(params![d.session_id, d.kind, d.key, d.kept_in])?;
            }
            a.flush()?;
            let mut a = tx.appender("ingest_warnings")?;
            for w in &p.warnings {
                a.append_row(params![w.session_id, w.kind, w.detail])?;
            }
            a.flush()?;
            if let Some(d) = &p.dsh {
                tx.execute(
                    "INSERT INTO dsh_sessions VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
                    params![
                        sid,
                        d.file,
                        d.format_version,
                        d.generations,
                        d.agent_preset,
                        d.delegation_depth,
                        d.parent_session,
                        d.input_semantics,
                        d.semantics_contradictions,
                        d.unmetered_failed_attempts,
                        d.unmetered_title_calls,
                        d.unmetered_web_search_calls,
                        d.bad_lines,
                        d.steps
                    ],
                )?;
            }
            let mut a = tx.appender("dsh_usage_raw")?;
            for u in p
                .dsh_usage
                .iter()
                .filter(|u| !req_taken.contains_key(&u.request_key))
            {
                a.append_row(params![
                    u.request_key,
                    sid,
                    u.input_tokens,
                    u.output_tokens,
                    u.cache_read_tokens,
                    u.cache_write_tokens,
                    u.reasoning_tokens,
                    u.total_tokens
                ])?;
            }
            a.flush()?;
        }
        tx.commit()?;
        Ok(dups)
    }

    pub fn upsert_otel(&mut self, reqs: &[OtelRequest], env: &[(String, String)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut st = tx.prepare(
                "INSERT OR REPLACE INTO otel_requests VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            )?;
            for r in reqs {
                st.execute(params![
                    r.request_id,
                    r.session_id,
                    r.agent_id,
                    r.parent_agent_id,
                    r.ts,
                    r.model,
                    r.effort,
                    r.query_source,
                    r.input,
                    r.cache_read,
                    r.cache_creation,
                    r.output,
                    r.duration_ms,
                    r.cost_usd,
                    r.has_event,
                    r.has_span
                ])?;
            }
            let mut st = tx.prepare("INSERT OR REPLACE INTO session_env VALUES (?,?)")?;
            for (sid, json) in env {
                st.execute(params![sid, json])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn upsert_tasks(&mut self, tasks: &[TrellisTask]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut st =
                tx.prepare("INSERT OR REPLACE INTO trellis_tasks VALUES (?,?,?,?,?,?,?,?,?,?)")?;
            for t in tasks {
                st.execute(params![
                    t.task_id,
                    t.repo,
                    t.title_chars,
                    t.status,
                    t.parent,
                    t.created_at,
                    t.completed_at,
                    t.archived,
                    t.ac_checked,
                    t.ac_total
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn put_manifest(&mut self, session_id: &str, hash: &str, json: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO manifests VALUES (?,?)",
            params![hash, json],
        )?;
        self.conn.execute(
            "UPDATE sessions SET manifest_hash = ? WHERE session_id = ?",
            params![hash, session_id],
        )?;
        Ok(())
    }

    /// Rebuild `llm_requests` = transcript requests FULL OUTER JOIN OTel requests on request_id.
    /// Tokens come from the transcript when present (it carries the cache TTL split); OTel
    /// tokens are kept in `otel_*` columns for the 1:1 equality check. OTel-only fields
    /// (effort, query_source, duration, cost) fill blanks; effort prefers OTel.
    pub fn rebuild_requests(&mut self) -> Result<()> {
        self.conn.execute_batch(
            r#"
            DELETE FROM llm_requests;
            INSERT INTO llm_requests
            SELECT
              COALESCE(c.request_key, o.request_id),
              COALESCE(c.request_id, o.request_id),
              COALESCE(c.session_id, o.session_id),
              COALESCE(c.agent_id, o.agent_id, o.session_id),
              c.seq,
              COALESCE(c.ts, o.ts),
              COALESCE(c.model, o.model),
              COALESCE(o.effort, c.effort),
              o.query_source,
              COALESCE(c.input, o.input, 0),
              COALESCE(c.cache_read, o.cache_read, 0),
              COALESCE(c.cache_write_5m, 0),
              COALESCE(c.cache_write_1h, 0),
              CASE WHEN c.request_key IS NOT NULL THEN c.cache_write_unknown ELSE COALESCE(o.cache_creation, 0) END,
              COALESCE(c.output, o.output, 0),
              CASE WHEN c.request_key IS NOT NULL THEN c.ttl_unknown ELSE TRUE END,
              o.duration_ms,
              o.cost_usd,
              (CASE WHEN c.request_key IS NOT NULL THEN 1 ELSE 0 END) + (CASE WHEN o.request_id IS NOT NULL THEN 2 ELSE 0 END),
              o.input, o.cache_read, o.cache_creation, o.output,
              c.provider, c.reasoning, c.kind, c.source_generation
            FROM cc_requests c FULL OUTER JOIN otel_requests o ON c.request_id = o.request_id;
            "#,
        )?;
        Ok(())
    }

    pub fn requests(&self) -> Result<Vec<ReqRow>> {
        let mut st = self.conn.prepare(
            "SELECT request_key, session_id, agent_id, seq, ts FROM llm_requests ORDER BY session_id, agent_id, seq NULLS LAST, ts, request_key",
        )?;
        let rows = st.query_map([], |r| {
            Ok(ReqRow {
                request_key: r.get(0)?,
                session_id: r.get(1)?,
                agent_id: r.get(2)?,
                seq: r.get(3)?,
                ts: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn agents(&self) -> Result<Vec<Agent>> {
        let mut st = self.conn.prepare(
            "SELECT agent_id, session_id, parent_agent_id, role, agent_type, tool_use_id, resolved_model, spawn_depth FROM agents ORDER BY spawn_depth, agent_id",
        )?;
        let rows = st.query_map([], |r| {
            Ok(Agent {
                agent_id: r.get(0)?,
                session_id: r.get(1)?,
                parent_agent_id: r.get(2)?,
                role: r.get(3)?,
                agent_type: r.get(4)?,
                tool_use_id: r.get(5)?,
                resolved_model: r.get(6)?,
                spawn_depth: r.get::<_, Option<i64>>(7)?.unwrap_or(0),
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn markers(&self) -> Result<Vec<Marker>> {
        let mut st = self.conn.prepare(
            "SELECT session_id, agent_id, seq, sub, ts, kind, value, ref_id FROM markers ORDER BY session_id, agent_id, seq, sub",
        )?;
        let rows = st.query_map([], |r| {
            Ok(Marker {
                session_id: r.get(0)?,
                agent_id: r.get(1)?,
                seq: r.get(2)?,
                sub: r.get(3)?,
                ts: r.get(4)?,
                kind: r.get(5)?,
                value: r.get(6)?,
                ref_id: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// tool_use_id -> request_key of the request that issued it
    pub fn tool_requests(&self) -> Result<std::collections::HashMap<String, String>> {
        let mut st = self
            .conn
            .prepare("SELECT tool_use_id, request_key FROM tool_calls")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn tasks(&self) -> Result<Vec<TrellisTask>> {
        let mut st = self.conn.prepare(
            "SELECT task_id, repo, title_chars, status, parent, created_at, completed_at, archived, ac_checked, ac_total FROM trellis_tasks ORDER BY task_id",
        )?;
        let rows = st.query_map([], |r| {
            Ok(TrellisTask {
                task_id: r.get(0)?,
                repo: r.get(1)?,
                title_chars: r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                status: r.get(3)?,
                parent: r.get(4)?,
                created_at: r.get(5)?,
                completed_at: r.get(6)?,
                archived: r.get::<_, Option<bool>>(7)?.unwrap_or(false),
                ac_checked: r.get::<_, Option<i64>>(8)?.unwrap_or(0),
                ac_total: r.get::<_, Option<i64>>(9)?.unwrap_or(0),
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn replace_derived(&mut self, d: &crate::trellis::Derived) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute_batch(
            "DELETE FROM attributions; DELETE FROM phase_spans; DELETE FROM outcomes;
             DELETE FROM session_outcomes; DELETE FROM session_bench;",
        )?;
        {
            let mut a = tx.appender("attributions")?;
            for x in &d.attributions {
                a.append_row(params![
                    x.request_key,
                    x.session_id,
                    x.agent_id,
                    x.task_id,
                    x.phase,
                    x.role,
                    x.evidence,
                    x.reason
                ])?;
            }
            a.flush()?;
            let mut a = tx.appender("phase_spans")?;
            for s in &d.spans {
                a.append_row(params![
                    s.span_id,
                    s.task_id,
                    s.phase,
                    s.agent_id,
                    s.session_id,
                    s.ts_start,
                    s.ts_end,
                    s.requests,
                    s.evidence
                ])?;
            }
            a.flush()?;
            let mut a = tx.appender("outcomes")?;
            for o in &d.outcomes {
                a.append_row(params![
                    o.task_id,
                    o.check_verdict,
                    o.check_runs,
                    o.last_check_status,
                    o.implement_runs,
                    o.rework_rounds,
                    o.archived,
                    o.wall_s,
                    o.wall_basis,
                    o.ac_checked,
                    o.ac_total,
                    o.sessions
                ])?;
            }
            a.flush()?;
            let mut a = tx.appender("session_outcomes")?;
            for o in &d.session_outcomes {
                a.append_row(params![
                    o.session_id,
                    o.task_id,
                    o.implement_runs,
                    o.check_runs,
                    o.rework_rounds,
                    o.last_check_status,
                    o.wall_s,
                    o.wall_basis,
                    o.requests,
                    o.active_s
                ])?;
            }
            a.flush()?;
        }
        // bench run attributes come from OTel resource attributes (session_env), so they
        // are derived here and ingest order does not matter
        let env: Vec<(String, String)> = {
            let mut st = tx.prepare("SELECT session_id, json FROM session_env ORDER BY 1")?;
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<Result<_, _>>()?
        };
        {
            let mut a = tx.appender("session_bench")?;
            for (sid, json) in env {
                let v: serde_json::Value = serde_json::from_str(&json).unwrap_or_default();
                // several distinct values for one session are kept, comma-joined
                let get = |k: &str| -> Option<String> {
                    let vals: Vec<&str> = v["resource"][k]
                        .as_array()?
                        .iter()
                        .filter_map(|x| x.as_str())
                        .collect();
                    (!vals.is_empty()).then(|| vals.join(","))
                };
                let (run, variant) = (get("bench.run_id"), get("bench.variant"));
                if run.is_some() || variant.is_some() {
                    a.append_row(params![sid, run, variant])?;
                }
            }
            a.flush()?;
        }
        tx.commit()?;
        Ok(())
    }

    /// All (table, column) pairs of VARCHAR type, for privacy scans.
    pub fn string_columns(&self) -> Result<Vec<(String, String)>> {
        let mut st = self.conn.prepare(
            "SELECT table_name, column_name FROM information_schema.columns WHERE data_type = 'VARCHAR' ORDER BY table_name, column_name",
        )?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Count of rows whose string columns contain `needle` anywhere in the store.
    pub fn count_containing(&self, needle: &str) -> Result<Vec<(String, String, i64)>> {
        let mut hits = Vec::new();
        for (t, c) in self.string_columns()? {
            let n: i64 = self.conn.query_row(
                &format!("SELECT count(*) FROM \"{t}\" WHERE strpos(\"{c}\", ?) > 0"),
                params![needle],
                |r| r.get(0),
            )?;
            if n > 0 {
                hits.push((t, c, n));
            }
        }
        Ok(hits)
    }

    /// Deterministic text dump of every table (sorted rows), for idempotence checks.
    pub fn dump(&self) -> Result<String> {
        let mut out = String::new();
        for t in TABLES {
            out.push_str(&format!("== {t}\n"));
            let sql = format!("SELECT CAST(COLUMNS(*) AS VARCHAR) FROM {t} ORDER BY ALL");
            let mut st = self.conn.prepare(&sql)?;
            let mut rows = st.query([])?;
            while let Some(r) = rows.next()? {
                let n = r.as_ref().column_count();
                let vals: Vec<String> = (0..n)
                    .map(|i| {
                        r.get::<_, Option<String>>(i)
                            .ok()
                            .flatten()
                            .unwrap_or_else(|| "NULL".into())
                    })
                    .collect();
                out.push_str(&vals.join("\t"));
                out.push('\n');
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compaction_events_dedup_across_sessions() {
        let mut store = Store::open_in_memory().unwrap();
        let s1 = ParsedSession {
            session: Session {
                session_id: "s1".into(),
                harness: "claude-code".into(),
                compactions: 2,
                token_coverage: Some("full".into()),
                ..Default::default()
            },
            compaction_events: vec![
                CompactionEvent {
                    event_id: "uuid-shared".into(),
                    session_id: "s1".into(),
                    harness: "claude-code".into(),
                    ts: Some("2026-12-20T00:00:00.000Z".into()),
                },
                CompactionEvent {
                    event_id: "uuid-s1-only".into(),
                    session_id: "s1".into(),
                    harness: "claude-code".into(),
                    ts: Some("2026-12-21T00:00:00.000Z".into()),
                },
            ],
            ..Default::default()
        };
        let s2 = ParsedSession {
            session: Session {
                session_id: "s2".into(),
                harness: "claude-code".into(),
                compactions: 2,
                token_coverage: Some("full".into()),
                ..Default::default()
            },
            compaction_events: vec![
                CompactionEvent {
                    event_id: "uuid-shared".into(),
                    session_id: "s2".into(),
                    harness: "claude-code".into(),
                    ts: Some("2026-12-20T00:00:00.000Z".into()),
                },
                CompactionEvent {
                    event_id: "uuid-s2-only".into(),
                    session_id: "s2".into(),
                    harness: "claude-code".into(),
                    ts: Some("2026-12-24T00:00:00.000Z".into()),
                },
            ],
            ..Default::default()
        };
        assert!(store.replace_session(&s1).unwrap().is_empty());
        let dups = store.replace_session(&s2).unwrap();
        assert_eq!(dups.len(), 1);
        assert_eq!(dups[0].kind, "compaction");
        assert_eq!(dups[0].key, "uuid-shared");
        assert_eq!(dups[0].kept_in, "session:s1");

        let total_events: i64 = store
            .conn
            .query_row("SELECT count(*) FROM compaction_events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(total_events, 3);

        let s2_comp: i64 = store
            .conn
            .query_row(
                "SELECT compactions FROM sessions WHERE session_id = 's2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(s2_comp, 1);
    }

    #[test]
    fn open_with_lock_retry_retries_transient_lock_and_fails_fast_on_other_errors() {
        let mut attempts = 0;
        let conn = open_with_lock_retry(|| {
            attempts += 1;
            if attempts < 3 {
                Err(duckdb::Error::DuckDBFailure(
                    duckdb::ffi::Error::new(1),
                    Some("IO Error: Could not set lock on file: Conflicting lock is held".into()),
                ))
            } else {
                Connection::open_in_memory()
            }
        })
        .unwrap();
        drop(conn);
        assert_eq!(attempts, 3);

        let mut fast_attempts = 0;
        let err = open_with_lock_retry(|| {
            fast_attempts += 1;
            Err(duckdb::Error::DuckDBFailure(
                duckdb::ffi::Error::new(1),
                Some("IO Error: No such file or directory".into()),
            ))
        });
        assert!(err.is_err());
        assert_eq!(fast_attempts, 1);
    }
}
