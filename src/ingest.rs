//! Ingest entry points shared by the CLI and tests. Every ingest ends with a rebuild of
//! the derived tables, so the store is always consistent.

use crate::cc::{otel, transcript};
use crate::model::DshInputSemantics;
use crate::store::Store;
use crate::trellis;
use crate::{agy, codex, cursor, dsh};
use anyhow::Result;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Default)]
pub struct Summary {
    pub sessions: usize,
    /// sessions left out by the date filter
    pub skipped: usize,
    pub requests: usize,
    pub bad_lines: i64,
    /// ids dropped because an earlier file already had them (first copy kept)
    pub duplicates: usize,
    /// non-fatal ingest warnings (table `ingest_warnings`)
    pub warnings: usize,
    /// OTel `api_request` events and `llm_request` spans without `request_id` (not joinable)
    pub otel_no_request_id: (i64, i64),
}

/// Which sessions `ingest cc` takes. A session is always taken whole. Dates are UTC, as in the
/// transcripts: `2026-11-24` or a longer prefix of an ISO time.
#[derive(Debug, Default, Clone)]
pub struct Since {
    /// last activity on or after this date
    pub active: Option<String>,
    /// first activity on or after this date
    pub started: Option<String>,
}

impl Since {
    fn takes(&self, s: &crate::model::Session) -> bool {
        // ISO times in UTC order like text; a session without any time matches no date
        let on_or_after = |ts: &Option<String>, d: &Option<String>| match (ts, d) {
            (_, None) => true,
            (Some(t), Some(d)) => t.as_str() >= d.as_str(),
            (None, Some(_)) => false,
        };
        on_or_after(&s.ended_at, &self.active) && on_or_after(&s.started_at, &self.started)
    }
}

pub fn cc(store: &mut Store, paths: &[PathBuf]) -> Result<Summary> {
    cc_since(store, paths, &Since::default())
}

pub fn cc_since(store: &mut Store, paths: &[PathBuf], since: &Since) -> Result<Summary> {
    ingest_parsed_files(
        store,
        transcript::discover(paths)?,
        transcript::parse_session,
        since,
    )
}

pub fn codex(store: &mut Store, paths: &[PathBuf]) -> Result<Summary> {
    codex_since(store, paths, &Since::default())
}

pub fn codex_since(store: &mut Store, paths: &[PathBuf], since: &Since) -> Result<Summary> {
    ingest_parsed_files(store, codex::discover(paths)?, codex::parse_session, since)
}

pub fn agy(store: &mut Store, paths: &[PathBuf]) -> Result<Summary> {
    agy_since(store, paths, &Since::default())
}

pub fn agy_since(store: &mut Store, paths: &[PathBuf], since: &Since) -> Result<Summary> {
    ingest_parsed_files(store, agy::discover(paths)?, agy::parse_session, since)
}

pub fn cursor(store: &mut Store, paths: &[PathBuf]) -> Result<Summary> {
    cursor_since(store, paths, &Since::default())
}

pub fn cursor_since(store: &mut Store, paths: &[PathBuf], since: &Since) -> Result<Summary> {
    ingest_parsed_files(
        store,
        cursor::discover(paths)?,
        cursor::parse_session,
        since,
    )
}

fn ingest_parsed_files(
    store: &mut Store,
    files: Vec<PathBuf>,
    parse: fn(&Path) -> Result<transcript::ParsedSession>,
    since: &Since,
) -> Result<Summary> {
    let mut s = Summary::default();
    // a session id seen twice in one run (the same session file under two paths): the
    // first path in sorted order is kept. Across runs a re-ingest replaces the session.
    let mut seen: HashMap<String, PathBuf> = HashMap::new();
    for p in files {
        let parsed = parse(&p)?;
        if !since.takes(&parsed.session) {
            s.skipped += 1;
            continue;
        }
        let sid = parsed.session.session_id.clone();
        if let Some(first) = seen.get(&sid) {
            eprintln!(
                "hl: duplicate session {sid}: kept {}, skipped {}",
                first.display(),
                p.display()
            );
            s.duplicates += 1;
            continue;
        }
        seen.insert(sid, p.clone());
        s.sessions += 1;
        s.bad_lines += parsed.bad_lines;
        let dups = store.replace_session(&parsed)?;
        let taken = dups
            .iter()
            .filter(|d| d.kind == "request" && d.kept_in.starts_with("session:"))
            .count();
        s.requests += parsed.requests.len() - taken;
        s.duplicates += dups.len();
    }
    trellis::rebuild(store)?;
    Ok(s)
}

/// dsh session logs: session dirs, project dirs or a sessions root (each session dir
/// contributes its highest canonical generation), or individual log files.
pub fn dsh(store: &mut Store, paths: &[PathBuf], sem: DshInputSemantics) -> Result<Summary> {
    let mut s = Summary::default();
    let files = dsh::log::discover(paths)?;
    let mut seen: HashMap<String, String> = HashMap::new();
    for parsed in dsh::log::parse_all(&files, sem)? {
        let sid = parsed.session.session_id.clone();
        if let Some(first) = seen.get(&sid) {
            eprintln!(
                "hl: duplicate session {sid}: kept {first}, skipped {}",
                parsed.session.source_path
            );
            s.duplicates += 1;
            continue;
        }
        seen.insert(sid, parsed.session.source_path.clone());
        s.sessions += 1;
        s.bad_lines += parsed.bad_lines;
        s.warnings += parsed.warnings.len();
        for w in &parsed.warnings {
            eprintln!("hl: warning {} {}: {}", w.kind, w.session_id, w.detail);
        }
        let dups = store.replace_session(&parsed)?;
        let taken = dups
            .iter()
            .filter(|d| d.kind == "request" && d.kept_in.starts_with("session:"))
            .count();
        s.requests += parsed.requests.len() - taken;
        s.duplicates += dups.len();
    }
    trellis::rebuild(store)?;
    Ok(s)
}

pub fn otel_dir(store: &mut Store, dir: &Path) -> Result<Summary> {
    let data = otel::read_dir(dir)?;
    let reqs: Vec<_> = data.requests.values().cloned().collect();
    store.upsert_otel(&reqs, &data.env_json())?;
    trellis::rebuild(store)?;
    Ok(Summary {
        sessions: data.env.len(),
        skipped: 0,
        requests: reqs.len(),
        bad_lines: data.bad_lines,
        duplicates: 0,
        warnings: 0,
        otel_no_request_id: data.no_request_id(),
    })
}

pub fn trellis_tasks(store: &mut Store, root: &Path, repo: Option<&str>) -> Result<usize> {
    let tasks = trellis::load_tasks(root, repo)?;
    store.upsert_tasks(&tasks)?;
    trellis::rebuild(store)?;
    Ok(tasks.len())
}
