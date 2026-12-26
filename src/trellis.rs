//! Trellis semantic layer: task loading, AC parsing, attribution of every request to
//! (task, phase, role), phase spans and per-task outcomes.
//!
//! Evidence used (strongest first; see README "Attribution rules"):
//! * subagent: `meta.json` agentType (role) + the parent's Agent tool_use prompt first line
//!   `Active task: <path>` (task); phase from dispatch order (implement before the task's
//!   first check dispatch, rework after it, check for check agents);
//! * main thread: `task.py create|start|finish|archive` Bash calls, hook-injected
//!   `<workflow-state>`/`<task-status>` status lines, `/trellis:finish-work` commands,
//!   `trellis-update-spec` skill and `get_context.py --step 3.x` (finish hints).
//!
//! Anything without evidence stays `unattributed` with a reason.

use crate::cc::markers::{is_dated_id, is_plain_ref, task_ref_name, State, UNRESOLVED};
use crate::model::*;
use crate::store::{ReqRow, Store};
use crate::util::{parse_ts_ms, sha256_hex};
use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::Path;

// ---------------------------------------------------------------------------------------
// Task dirs and AC parsing

/// (checked, total) checkboxes under the `Acceptance Criteria` heading of a prd.md.
/// Only that section counts; nested checkboxes inside it count too.
pub fn parse_ac(prd: &str) -> (i64, i64) {
    let mut inside = false;
    let mut level = 0usize;
    let (mut checked, mut total) = (0, 0);
    let mut in_fence = false;
    for line in prd.lines() {
        let t = line.trim_start();
        if t.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if t.starts_with('#') && line.starts_with('#') {
            let lvl = t.chars().take_while(|c| *c == '#').count();
            let title = t[lvl..].trim();
            if lvl <= 6 && (t.len() == lvl || t[lvl..].starts_with(' ')) {
                if inside && lvl <= level {
                    inside = false;
                }
                let lower = title.to_lowercase();
                if lower.contains("acceptance criteria") || title.contains("验收") {
                    inside = true;
                    level = lvl;
                }
                continue;
            }
        }
        if !inside {
            continue;
        }
        let rest = t
            .strip_prefix("- ")
            .or_else(|| t.strip_prefix("* "))
            .or_else(|| t.strip_prefix("+ "));
        if let Some(rest) = rest {
            if rest.starts_with("[ ]") {
                total += 1;
            } else if rest.starts_with("[x]") || rest.starts_with("[X]") {
                total += 1;
                checked += 1;
            }
        }
    }
    (checked, total)
}

fn read_task(dir: &Path, archived: bool, repo: Option<&str>) -> Result<Option<TrellisTask>> {
    let tj = dir.join("task.json");
    if !tj.is_file() {
        return Ok(None);
    }
    let v: Value = serde_json::from_str(&fs::read_to_string(&tj)?)
        .with_context(|| format!("parse {}", tj.display()))?;
    let task_id = dir
        .file_name()
        .and_then(|x| x.to_str())
        .unwrap_or("")
        .to_string();
    let (ac_checked, ac_total) = fs::read_to_string(dir.join("prd.md"))
        .map(|p| parse_ac(&p))
        .unwrap_or((0, 0));
    let st = |k: &str| v.get(k).and_then(|x| x.as_str()).map(String::from);
    Ok(Some(TrellisTask {
        task_id,
        repo: repo.map(String::from),
        title_chars: st("title").map(|t| crate::util::char_len(&t)).unwrap_or(0),
        status: st("status"),
        parent: st("parent"),
        created_at: st("createdAt"),
        completed_at: st("completedAt"),
        archived,
        ac_checked,
        ac_total,
    }))
}

/// Load `<root>/<id>/task.json` and `<root>/archive/<YYYY-MM>/<id>/task.json`.
pub fn load_tasks(root: &Path, repo: Option<&str>) -> Result<Vec<TrellisTask>> {
    let mut out = Vec::new();
    let mut dirs: Vec<_> = fs::read_dir(root)
        .with_context(|| format!("read {}", root.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    for d in dirs {
        if d.file_name().and_then(|x| x.to_str()) == Some("archive") {
            let mut months: Vec<_> = fs::read_dir(&d)?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.is_dir())
                .collect();
            months.sort();
            for m in months {
                let mut ts: Vec<_> = fs::read_dir(&m)?
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| p.is_dir())
                    .collect();
                ts.sort();
                for t in ts {
                    out.extend(read_task(&t, true, repo)?);
                }
            }
        } else {
            out.extend(read_task(&d, false, repo)?);
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------
// Attribution

#[derive(Debug, Clone, Default)]
pub struct PhaseSpan {
    pub span_id: String,
    pub task_id: Option<String>,
    pub phase: String,
    pub agent_id: String,
    pub session_id: String,
    pub ts_start: Option<String>,
    pub ts_end: Option<String>,
    pub requests: i64,
    pub evidence: String,
}

/// Outcome of one task within one session (one run). Dispatch order, rework rounds and
/// phases are computed per session: a rerun of the same task in another session does not
/// see this session's checks.
#[derive(Debug, Clone, Default)]
pub struct SessionOutcome {
    pub session_id: String,
    pub task_id: String,
    pub implement_runs: i64,
    pub check_runs: i64,
    pub rework_rounds: i64,
    pub last_check_status: Option<String>,
    /// `task.py start` -> `task.py archive`, both in this session
    pub wall_s: Option<i64>,
    pub wall_basis: String,
    /// requests attributed to the task in this session (all agents)
    pub requests: i64,
    /// first -> last request attributed to the task in this session
    pub active_s: Option<i64>,
}

/// Task-level outcome: an aggregate over every session that touched the task.
#[derive(Debug, Clone, Default)]
pub struct Outcome {
    pub task_id: String,
    /// pass | fail | unknown. M1 stores no check text, so this is `unknown` unless a
    /// structural verdict marker exists (none in Claude Code transcripts today).
    pub check_verdict: String,
    pub check_runs: i64,
    /// run status of the last check agent from its `<task-notification>` (completed/failed/stopped)
    pub last_check_status: Option<String>,
    pub implement_runs: i64,
    pub rework_rounds: i64,
    pub archived: bool,
    pub wall_s: Option<i64>,
    pub wall_basis: String,
    pub ac_checked: Option<i64>,
    pub ac_total: Option<i64>,
    /// number of sessions the aggregate spans (sessions with requests or dispatches for it)
    pub sessions: i64,
}

#[derive(Debug, Clone, Default)]
pub struct Derived {
    pub attributions: Vec<Attribution>,
    pub spans: Vec<PhaseSpan>,
    pub outcomes: Vec<Outcome>,
    pub session_outcomes: Vec<SessionOutcome>,
}

/// (session_id, task_id)
type SessTask = (String, String);

struct Resolver {
    dated: Vec<String>,
}

impl Resolver {
    fn resolve(&self, r: &str) -> Option<String> {
        let n = task_ref_name(r);
        // a shell expression (`$T`, `$(ls`) or the UNRESOLVED marker is never a task id
        if n.is_empty() || !is_plain_ref(&n) {
            return None;
        }
        if is_dated_id(&n) {
            return Some(n);
        }
        let m: Vec<&String> = self.dated.iter().filter(|id| id[6..] == *n).collect();
        Some(if m.len() == 1 { m[0].clone() } else { n })
    }
}

#[derive(Debug, Clone)]
struct Dispatch {
    tool_use_id: String,
    session_id: String,
    ts_ms: i64,
    subagent_type: String,
    task: Option<String>,
    /// main-thread task at the dispatch point (fallback when the prompt has no Active task)
    context_task: Option<String>,
}

/// Main-thread context at one request.
#[derive(Debug, Clone, Default)]
struct MainCtx {
    cur: Option<(String, String)>,
    /// the last lifecycle command named a task that the command text does not resolve
    /// (`task.py start $T`); cleared by the next state block or resolved lifecycle command
    unknown_task: bool,
    after_finish: Option<String>,
    finish_hint: Option<String>,
    turn_cmd: Option<String>,
    last_finished: Option<String>,
    lookahead: Option<(String, String)>,
    /// evidence label of a create/start lookahead (which planning anchor admitted it)
    lookahead_ev: Option<String>,
    /// the turn is `/trellis:continue <task>` resuming that task in Phase 2
    continue_2x: Option<String>,
    /// next finish/archive, set only at or after the turn's finish evidence
    lookahead_fin: Option<(String, String)>,
    /// a lifecycle lookahead exists but the request precedes its anchor: the reason it
    /// stays unattributed (`before_finish_evidence`, `before_planning_evidence`, ...)
    pending_reason: Option<String>,
    /// the next lifecycle command names this task, and the session had opened files of the
    /// task's folder by the end of the current turn: (verb, task, phase)
    task_files: Option<(String, String, &'static str)>,
}

fn is_planning_marker(m: &Marker) -> bool {
    (m.kind == "step" && m.value.starts_with("1."))
        || (m.kind == "skill" && m.value.ends_with("brainstorm"))
}

fn ms(ts: &Option<String>) -> i64 {
    ts.as_deref().and_then(parse_ts_ms).unwrap_or(i64::MIN)
}

/// Run the main-thread state machine for one session. Returns per-request context and,
/// for each dispatch tool_use_id, the task current at that point.
fn main_contexts(
    reqs: &[&ReqRow],
    marks: &[&Marker],
    res: &Resolver,
) -> (HashMap<String, MainCtx>, HashMap<String, Option<String>>) {
    // merged event list: (seq, order, kind) — at equal seq a request precedes markers,
    // because a line's tool_use markers happen after the request that produced them.
    enum Ev<'a> {
        Req(&'a ReqRow),
        Mark(&'a Marker),
    }
    let mut evs: Vec<(i64, i64, Ev)> = Vec::new();
    for r in reqs {
        if let Some(s) = r.seq {
            evs.push((s, -1, Ev::Req(r)));
        }
    }
    for m in marks {
        evs.push((m.seq, m.sub, Ev::Mark(m)));
    }
    evs.sort_by_key(|(s, o, _)| (*s, *o));

    // Turn index of every event, and the turn's finish anchor: the event index from which
    // the turn's activity is finish work.
    // * a `/trellis:finish-work` turn is finish work from its start;
    // * a `/trellis:continue` turn whose first workflow marker (step or dispatch) is a 3.x
    //   step resumed the task at its finish step, so it is finish work from its start;
    // * otherwise the anchor is the turn's first finish marker (step 3.x,
    //   `trellis-update-spec`, `finish-work` skill). Requests before it are not finish work
    //   by any evidence (e.g. hours of inline work in a `/goal` turn that ends in step 3.4).
    let mut turn_of = vec![0usize; evs.len()];
    let mut anchor: Vec<Option<usize>> = vec![None];
    // per turn: kind of the turn marker (prompt | command:<x> | notification)
    let mut turn_kind: Vec<String> = vec!["none".into()];
    // per turn: (turn marker index, is a continue turn, first workflow marker seen)
    let mut turn_info: Vec<(usize, bool, bool)> = vec![(0, false, false)];
    // per turn: the task a `/trellis:continue <task>` turn names, and whether the turn
    // resumed that task in Phase 2 (first workflow marker a 2.x step, or an implement/check
    // dispatch for that task): such a turn is orchestration of the task from its start
    let mut cont_task: Vec<Option<String>> = vec![None];
    let mut cont_2x: Vec<Option<String>> = vec![None];
    for (i, (_, _, e)) in evs.iter().enumerate() {
        if let Ev::Mark(m) = e {
            let cur = anchor.len() - 1;
            if (m.kind == "step" || m.kind == "dispatch") && !turn_info[cur].2 {
                if let Some(t) = cont_task[cur].clone() {
                    let resumes = if m.kind == "step" {
                        m.value.starts_with("2.")
                    } else {
                        let (st, at) = m.value.split_once('|').unwrap_or((m.value.as_str(), ""));
                        matches!(role_for_agent_type(st).as_str(), "implement" | "check")
                            && res.resolve(at).as_deref() == Some(t.as_str())
                    };
                    if resumes {
                        cont_2x[cur] = Some(t);
                    }
                }
            }
            match m.kind.as_str() {
                "continue_task" => cont_task[cur] = res.resolve(&m.value),
                "turn" => {
                    let fin = m.value.ends_with("finish-work");
                    anchor.push(fin.then_some(i));
                    turn_kind.push(m.value.clone());
                    turn_info.push((i, m.value.ends_with("trellis:continue"), false));
                    cont_task.push(None);
                    cont_2x.push(None);
                }
                "step" | "dispatch" => {
                    let fin_step = m.kind == "step" && m.value.starts_with("3.");
                    let (start, is_continue, seen) = turn_info[cur];
                    if !seen && is_continue && fin_step && anchor[cur].is_none() {
                        anchor[cur] = Some(start);
                    }
                    turn_info[cur].2 = true;
                    if fin_step && anchor[cur].is_none() {
                        anchor[cur] = Some(i);
                    }
                }
                "skill"
                    if (m.value == "trellis-update-spec" || m.value.ends_with("finish-work"))
                        && anchor[cur].is_none() =>
                {
                    anchor[cur] = Some(i);
                }
                _ => {}
            }
        }
        turn_of[i] = anchor.len() - 1;
    }

    // lookahead (reverse pass):
    // * `look`: the next lifecycle command (create/start/finish/archive) with a known task,
    //   cut by a bare `finish` or an active-task block;
    // * `look_fin`: the next `finish|archive <task>`, skipping creates of other tasks
    //   (a finish turn may create a follow-up task before archiving), cut by a start, a
    //   bare finish or an active-task block.
    //   A plain finish/archive lookahead applies only within the command's own user turn
    //   (activity in earlier turns may be the task's main work, e.g. after `set-current`).
    let mut look: Vec<Option<(String, String)>> = vec![None; evs.len()];
    // event index of the command `look` points to
    let mut look_at: Vec<Option<usize>> = vec![None; evs.len()];
    let mut look_fin: Vec<Option<(String, String)>> = vec![None; evs.len()];
    let mut next: Option<(String, String, usize, usize)> = None;
    let mut next_fin: Option<(String, String)> = None;
    for (i, (_, _, e)) in evs.iter().enumerate().rev() {
        if let Some((verb, t, turn, at)) = next.clone() {
            let same_turn = turn == turn_of[i];
            if verb == "create" || verb == "start" || same_turn {
                look[i] = Some((verb, t));
                look_at[i] = Some(at);
            }
        }
        look_fin[i] = next_fin.clone();
        if let Ev::Mark(m) = e {
            match m.kind.as_str() {
                "task_cmd" => {
                    let (verb, arg) = m.value.split_once(' ').unwrap_or((m.value.as_str(), ""));
                    // an unresolved command keeps its window, with an unknown target
                    let target = if arg == UNRESOLVED {
                        Some((verb.to_string(), UNRESOLVED.to_string()))
                    } else {
                        res.resolve(arg).map(|t| (verb.to_string(), t))
                    };
                    next = target.clone().map(|(v, t)| (v, t, turn_of[i], i));
                    let target = target.filter(|(_, t)| t != UNRESOLVED);
                    match verb {
                        "finish" | "archive" => next_fin = target,
                        "start" => next_fin = None,
                        _ => {}
                    }
                }
                "state" => {
                    if let Some(State::Task { .. }) = State::decode(&m.value) {
                        next = None;
                        next_fin = None;
                    }
                }
                _ => {}
            }
        }
    }

    // Work in a task's folder. A session can work on a task without making it the active one:
    // it opens the task's files and only later (or never) runs `start`. Two signs together name
    // the task of such a request: the next lifecycle command is about it, and its files were
    // opened in this turn or before. As with planning evidence, the evidence anchors the turn it
    // occurs in. Checked on a month of sessions (2026-12-24): where a state block states the
    // task, this names the same one for 99 % of the requests before `archive` and 89 % before
    // `start`, but 42 % before `create`, which is therefore left out.
    let mut opened: HashMap<String, usize> = HashMap::new();
    for (i, (_, _, e)) in evs.iter().enumerate() {
        if let Ev::Mark(m) = e {
            if m.kind == "task_files" {
                if let Some(t) = res.resolve(&m.value) {
                    opened.entry(t).or_insert(turn_of[i]);
                }
            }
        }
    }
    // the next lifecycle command about a known task, in any later turn, unless a state block
    // names another task before it
    let mut look_far: Vec<Option<(String, String, usize)>> = vec![None; evs.len()];
    let mut far: Option<(String, String, usize)> = None;
    for (i, (_, _, e)) in evs.iter().enumerate().rev() {
        look_far[i] = far.clone();
        let Ev::Mark(m) = e else { continue };
        if m.kind == "task_cmd" {
            let (verb, arg) = m.value.split_once(' ').unwrap_or((m.value.as_str(), ""));
            far = Some(arg)
                .filter(|a| *a != UNRESOLVED)
                .and_then(|a| res.resolve(a))
                .map(|t| (verb.to_string(), t, i));
        } else if m.kind == "state" {
            if let Some(State::Task { slug, .. }) = State::decode(&m.value) {
                if res.resolve(&slug).as_ref() != far.as_ref().map(|(_, t, _)| t) {
                    far = None;
                }
            }
        }
    }

    // Planning anchor of every create/start command: the turn from which the activity
    // before it is planning work. Earlier activity is unattributed.
    // * planning evidence (step 1.x, the brainstorm skill) inside the command's lookahead
    //   window anchors the turn it occurs in (the earliest such turn wins);
    // * a create also anchors its own turn and the user turn immediately before it (the
    //   task-creation consent exchange), skipping notification turns in between;
    // * a start alone anchors nothing, and a start whose own turn ran a 2.x/3.x step
    //   before it gets no anchor at all: re-running `task.py start` on a task that is
    //   already in progress is not planning (bench reruns, 2026-10-05).
    let prev_user_turn =
        |t: usize| -> Option<usize> { (1..t).rev().find(|&u| turn_kind[u] != "notification") };
    let mut plan_anchor: HashMap<usize, usize> = HashMap::new();
    for (i, (_, _, e)) in evs.iter().enumerate() {
        if let (Some(k), Ev::Mark(m)) = (look_at[i], e) {
            if is_planning_marker(m) {
                let a = plan_anchor.entry(k).or_insert(turn_of[i]);
                *a = (*a).min(turn_of[i]);
            }
        }
    }
    for (k, (_, _, e)) in evs.iter().enumerate() {
        let Ev::Mark(m) = e else { continue };
        let tk = turn_of[k];
        if m.kind == "task_cmd" && m.value.starts_with("create ") {
            let own = prev_user_turn(tk).unwrap_or(tk);
            let a = plan_anchor.entry(k).or_insert(own);
            *a = (*a).min(own);
        } else if m.kind == "task_cmd" && m.value.starts_with("start ") {
            let exec_before = evs[..k].iter().enumerate().any(|(j, (_, _, e))| {
                turn_of[j] == tk
                    && matches!(e, Ev::Mark(x) if x.kind == "step"
                        && (x.value.starts_with("2.") || x.value.starts_with("3.")))
            });
            if exec_before {
                plan_anchor.remove(&k);
            }
        }
    }

    let mut ctx = MainCtx::default();
    let mut out = HashMap::new();
    let mut dispatch_ctx = HashMap::new();
    for (i, (_, _, e)) in evs.iter().enumerate() {
        match e {
            Ev::Req(r) => {
                let mut c = ctx.clone();
                c.lookahead = look[i].clone();
                c.continue_2x = cont_2x[turn_of[i]].clone();
                if let (Some((verb, _)), Some(k)) = (&look[i], look_at[i]) {
                    if verb == "create" || verb == "start" {
                        let (t, tk) = (turn_of[i], turn_of[k]);
                        match plan_anchor.get(&k) {
                            Some(&a) if t >= a => {
                                c.lookahead_ev = Some(if verb == "create" && t >= tk {
                                    "before_create".into()
                                } else if verb == "create" && t >= prev_user_turn(tk).unwrap_or(tk)
                                {
                                    "before_create+consent_turn".into()
                                } else {
                                    format!("before_{verb}+planning_evidence")
                                });
                            }
                            _ => {
                                c.lookahead = None;
                                c.pending_reason = Some(if verb == "create" {
                                    "before_planning_evidence".into()
                                } else {
                                    "before_start_no_planning_evidence".into()
                                });
                            }
                        }
                    }
                }
                match anchor[turn_of[i]] {
                    Some(a) if i > a => c.lookahead_fin = look_fin[i].clone(),
                    Some(_) => {
                        // the turn's finish evidence comes later: no finish lookahead here
                        let fin_look = c
                            .lookahead
                            .as_ref()
                            .is_some_and(|(v, _)| v == "finish" || v == "archive");
                        if fin_look {
                            c.lookahead = None;
                        }
                        if fin_look || look_fin[i].is_some() {
                            c.pending_reason = Some("before_finish_evidence".into());
                        }
                    }
                    None => {
                        // no finish evidence in the turn: the same-turn finish/archive
                        // command itself is the anchor, and nothing before it is finish work
                        if let Some((verb, _)) = c
                            .lookahead
                            .as_ref()
                            .filter(|(v, _)| v == "finish" || v == "archive")
                        {
                            c.pending_reason = Some(format!("before_{verb}_no_finish_evidence"));
                            c.lookahead = None;
                        }
                    }
                }
                // the window rules admitted this request to the next lifecycle command, but
                // that command names a task the command text does not resolve
                if c.lookahead.as_ref().is_some_and(|(_, t)| t == UNRESOLVED) {
                    c.lookahead = None;
                    c.lookahead_ev = None;
                    c.pending_reason = Some("unresolved_task_ref".into());
                }
                let known = look_far[i].clone().filter(|(verb, _, _)| verb != "create");
                c.task_files = known.and_then(|(verb, t, k)| {
                    let opened_by_now = opened.get(&t).is_some_and(|&o| o <= turn_of[i]);
                    // before `start` it is planning, unless the task was already being worked on
                    let started = evs[..k].iter().enumerate().any(|(j, (_, _, e))| {
                        matches!(e, Ev::Mark(m)
                            if (m.kind == "step" && turn_of[j] == turn_of[k] && !m.value.starts_with("1."))
                                || (m.kind == "task_cmd"
                                    && m.value.strip_prefix("start ").and_then(|a| res.resolve(a)).as_ref() == Some(&t)))
                    });
                    let phase = if verb == "start" && !started {
                        "planning"
                    } else {
                        "orchestration"
                    };
                    opened_by_now.then_some((verb, t, phase))
                });
                out.insert(r.request_key.clone(), c);
            }
            Ev::Mark(m) => match m.kind.as_str() {
                "turn" => {
                    ctx.after_finish = None;
                    ctx.finish_hint = None;
                    ctx.turn_cmd = m.value.strip_prefix("command:").map(String::from);
                }
                "state" => match State::decode(&m.value) {
                    Some(State::NoTask) => {
                        ctx.cur = None;
                        ctx.unknown_task = false;
                    }
                    Some(State::Task { slug, status }) => {
                        let next = res.resolve(&slug).map(|t| (t, status));
                        // a finish hint belongs to the task it was seen under
                        if next.as_ref().map(|n| &n.0) != ctx.cur.as_ref().map(|c| &c.0) {
                            ctx.finish_hint = None;
                        }
                        ctx.cur = next;
                        ctx.unknown_task = false;
                    }
                    None => {}
                },
                "task_cmd" => {
                    let (verb, arg) = m.value.split_once(' ').unwrap_or((m.value.as_str(), ""));
                    let target = res.resolve(arg);
                    if arg == UNRESOLVED {
                        // which task this command acts on is unknown: no current task, and
                        // no finish hint or after-finish state may leak into another task.
                        // An unresolved archive/finish does not fall back to the current task.
                        ctx.unknown_task = true;
                        ctx.cur = None;
                        ctx.finish_hint = None;
                        ctx.after_finish = None;
                        continue;
                    }
                    ctx.unknown_task = false;
                    match verb {
                        // a new or started task does not inherit the finish hint of the
                        // task finished earlier in the same turn
                        "create" => {
                            ctx.finish_hint = None;
                            ctx.cur = target.map(|t| (t, "planning".into()));
                        }
                        "start" => {
                            ctx.finish_hint = None;
                            ctx.cur = target.map(|t| (t, "in_progress".into()));
                        }
                        "finish" | "archive" => {
                            let t = target.or_else(|| ctx.cur.as_ref().map(|c| c.0.clone()));
                            if let Some(t) = t {
                                if ctx.cur.as_ref().map(|c| &c.0) == Some(&t) {
                                    ctx.cur = None;
                                }
                                ctx.after_finish = Some(t.clone());
                                ctx.last_finished = Some(t);
                            }
                        }
                        _ => {}
                    }
                }
                "skill" if m.value == "trellis-update-spec" || m.value.ends_with("finish-work") => {
                    ctx.finish_hint = Some(format!("skill:{}", m.value));
                }
                "step" if m.value.starts_with("3.") => {
                    ctx.finish_hint = Some(format!("step:{}", m.value));
                }
                "dispatch" => {
                    if let Some(id) = &m.ref_id {
                        dispatch_ctx.insert(id.clone(), ctx.cur.as_ref().map(|c| c.0.clone()));
                    }
                }
                _ => {}
            },
        }
    }
    (out, dispatch_ctx)
}

/// dsh runs Trellis implement/check **inline** in the main session (no agents, no hooks):
/// the workflow loads `trellis-before-dev` for step 2.1 and `trellis-check` for step 2.2
/// (Trellis 0.6.17 workflow.md, "DeepSeek Harness"). For each main-thread request, the inline
/// phase opened by the latest such marker **in the same user turn**, with its evidence.
/// A turn boundary, any `task.py` lifecycle command and any Phase 3 marker close it, so a
/// later turn without its own marker is not implement/check work by any evidence.
fn inline_phases(reqs: &[&ReqRow], marks: &[&Marker]) -> HashMap<String, (&'static str, String)> {
    let mut evs: Vec<(i64, i64, Option<&ReqRow>, Option<&Marker>)> = Vec::new();
    for r in reqs {
        if let Some(sq) = r.seq {
            evs.push((sq, -1, Some(r), None));
        }
    }
    for m in marks {
        evs.push((m.seq, m.sub, None, Some(m)));
    }
    evs.sort_by_key(|(sq, o, _, _)| (*sq, *o));
    let mut cur: Option<(&'static str, String)> = None;
    let mut out = HashMap::new();
    for (_, _, r, m) in evs {
        if let Some(r) = r {
            if let Some(c) = &cur {
                out.insert(r.request_key.clone(), c.clone());
            }
            continue;
        }
        let Some(m) = m else { continue };
        match (m.kind.as_str(), m.value.as_str()) {
            ("turn", _) | ("task_cmd", _) => cur = None,
            ("skill", "trellis-before-dev") => {
                cur = Some(("implement", "inline:skill:trellis-before-dev".into()))
            }
            ("skill", "trellis-check") => {
                cur = Some(("check", "inline:skill:trellis-check".into()))
            }
            ("step", "2.1") => cur = Some(("implement", "inline:step:2.1".into())),
            ("step", "2.2") => cur = Some(("check", "inline:step:2.2".into())),
            ("step", v) if v.starts_with("3.") => cur = None,
            ("skill", v) if v == "trellis-update-spec" || v.ends_with("finish-work") => cur = None,
            _ => {}
        }
    }
    out
}

fn main_attribution(
    c: &MainCtx,
    session_id: &str,
    ts_ms: i64,
    last_check: &HashMap<SessTask, i64>,
) -> (Option<String>, &'static str, String, Option<String>) {
    let finish_cmd = c
        .turn_cmd
        .as_deref()
        .is_some_and(|t| t.ends_with("finish-work"));
    if let Some((t, status)) = &c.cur {
        let p = match status.as_str() {
            "planning" | "" => ("planning", format!("state:{status}")),
            "completed" | "done" | "archived" => ("finish", format!("state:{status}")),
            _ => {
                if finish_cmd {
                    ("finish", "command:/trellis:finish-work".to_string())
                } else if let Some(h) = &c.finish_hint {
                    ("finish", h.clone())
                } else if last_check
                    .get(&(session_id.to_string(), t.clone()))
                    .is_some_and(|&lc| ts_ms > lc)
                {
                    ("finish", "after_last_check".to_string())
                } else {
                    ("orchestration", format!("state:{status}"))
                }
            }
        };
        return (Some(t.clone()), p.0, p.1, None);
    }
    if c.unknown_task {
        return (
            None,
            "unattributed",
            "none".into(),
            Some("unresolved_task_ref".into()),
        );
    }
    if let Some(t) = &c.after_finish {
        return (Some(t.clone()), "finish", "after_task_finish".into(), None);
    }
    if finish_cmd {
        if let Some(t) = &c.last_finished {
            return (
                Some(t.clone()),
                "finish",
                "finish_work_after_task_finish".into(),
                None,
            );
        }
    }
    // finish evidence earlier in the turn (step 3.x, finish-work) followed by a
    // finish/archive command: finish work, also inside a resumed continue turn
    if let Some((verb, t)) = &c.lookahead_fin {
        return (
            Some(t.clone()),
            "finish",
            format!("finish_turn+before_{verb}"),
            None,
        );
    }
    // `/trellis:continue <task>` resuming Phase 2: explicit evidence that the task is
    // executing, so a `task.py start` of it inside the turn opens no planning window
    if let Some(t) = &c.continue_2x {
        return (Some(t.clone()), "orchestration", "continue_2x".into(), None);
    }
    if let Some((verb, t)) = &c.lookahead {
        let phase = if verb == "create" || verb == "start" {
            "planning"
        } else {
            "finish"
        };
        let ev = c
            .lookahead_ev
            .clone()
            .unwrap_or_else(|| format!("before_{verb}"));
        return (Some(t.clone()), phase, ev, None);
    }
    if let Some((verb, t, phase)) = &c.task_files {
        return (
            Some(t.clone()),
            phase,
            format!("task_files+before_{verb}"),
            None,
        );
    }
    if let Some(reason) = &c.pending_reason {
        return (None, "unattributed", "none".into(), Some(reason.clone()));
    }
    (
        None,
        "unattributed",
        "none".into(),
        Some("no_active_task".into()),
    )
}

/// Attribute every request in the store. Pure function of store contents.
pub fn derive(store: &Store) -> Result<Derived> {
    let reqs = store.requests()?;
    let agents = store.agents()?;
    let marks = store.markers()?;
    let tool_req = store.tool_requests()?;
    let tasks = store.tasks()?;

    let mut dated: BTreeSet<String> = tasks
        .iter()
        .map(|t| t.task_id.clone())
        .filter(|t| is_dated_id(t))
        .collect();
    for m in &marks {
        let refs: Vec<&str> = match m.kind.as_str() {
            "task_cmd" => vec![m.value.split_once(' ').map(|x| x.1).unwrap_or("")],
            "dispatch" => vec![m.value.split_once('|').map(|x| x.1).unwrap_or("")],
            _ => vec![],
        };
        for r in refs {
            let n = task_ref_name(r);
            if is_dated_id(&n) {
                dated.insert(n);
            }
        }
    }
    let res = Resolver {
        dated: dated.into_iter().collect(),
    };

    let agent_by_id: HashMap<&str, &Agent> =
        agents.iter().map(|a| (a.agent_id.as_str(), a)).collect();

    // A dispatch belongs to the session that owns its tool call. A resumed or forked
    // session copies history, so the same dispatch marker can sit in several sessions while
    // ingest kept only the first copy of the tool call (`ingest_duplicates`). A copy must
    // not move the dispatch (and the per-session dispatch order) to the other session.
    let req_session: HashMap<&str, &str> = reqs
        .iter()
        .map(|r| (r.request_key.as_str(), r.session_id.as_str()))
        .collect();
    let dispatch_owner = |id: &str| -> Option<&str> {
        tool_req
            .get(id)
            .and_then(|k| req_session.get(k.as_str()))
            .copied()
    };

    // dsh sessions: Trellis runs implement/check inline (see `inline_phases`)
    let dsh_sessions: BTreeSet<String> = {
        let mut st = store
            .conn
            .prepare("SELECT session_id FROM sessions WHERE harness = 'dsh'")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<Result<_, _>>()?
    };
    let mut inline: HashMap<String, (&'static str, String)> = HashMap::new();

    // per-session main-thread contexts
    let mut main_ctx: HashMap<String, MainCtx> = HashMap::new();
    let mut dispatch_ctx: HashMap<String, Option<String>> = HashMap::new();
    let sessions: BTreeSet<&str> = reqs.iter().map(|r| r.session_id.as_str()).collect();
    for sid in &sessions {
        let rs: Vec<&ReqRow> = reqs
            .iter()
            .filter(|r| r.session_id == *sid && r.agent_id == *sid)
            .collect();
        let ms_: Vec<&Marker> = marks
            .iter()
            .filter(|m| m.session_id == *sid && m.agent_id == *sid)
            .collect();
        let (c, d) = main_contexts(&rs, &ms_, &res);
        main_ctx.extend(c);
        if dsh_sessions.contains(*sid) {
            inline.extend(inline_phases(&rs, &ms_));
        }
        for (id, t) in d {
            match dispatch_owner(&id) {
                Some(o) if o != *sid => {}
                Some(_) => {
                    dispatch_ctx.insert(id, t);
                }
                None => {
                    dispatch_ctx.entry(id).or_insert(t);
                }
            }
        }
    }

    // dispatches: the owner's copy, else the first copy (sessions in id order)
    let mut dispatches: HashMap<String, Dispatch> = HashMap::new();
    for m in marks.iter().filter(|m| m.kind == "dispatch") {
        let id = match &m.ref_id {
            Some(i) => i.clone(),
            None => continue,
        };
        match dispatch_owner(&id) {
            Some(o) if o != m.session_id => continue,
            None if dispatches.contains_key(&id) => continue,
            _ => {}
        }
        let (st, task) = m.value.split_once('|').unwrap_or((m.value.as_str(), ""));
        dispatches.insert(
            id.clone(),
            Dispatch {
                tool_use_id: id.clone(),
                session_id: m.session_id.clone(),
                ts_ms: ms(&m.ts),
                subagent_type: st.to_string(),
                task: res.resolve(task),
                context_task: dispatch_ctx.get(&id).cloned().flatten(),
            },
        );
    }
    let dispatch_task = |d: &Dispatch| d.task.clone().or_else(|| d.context_task.clone());
    // check dispatch order per (session, task): reruns of a task in other sessions do not
    // turn this session's implement into rework
    let mut first_check: HashMap<SessTask, i64> = HashMap::new();
    let mut last_check: HashMap<SessTask, i64> = HashMap::new();
    for d in dispatches
        .values()
        .filter(|d| role_for_agent_type(&d.subagent_type) == "check")
    {
        if let Some(t) = dispatch_task(d) {
            let k = (d.session_id.clone(), t);
            let f = first_check.entry(k.clone()).or_insert(d.ts_ms);
            *f = (*f).min(d.ts_ms);
            let l = last_check.entry(k).or_insert(d.ts_ms);
            *l = (*l).max(d.ts_ms);
        }
    }

    // main-thread attributions
    let mut attr: HashMap<String, Attribution> = HashMap::new();
    // dsh inline work: (session, task) that had inline check work so far (implement after
    // it is rework), the previous main-thread inline phase per session, and inline runs
    let mut inline_checked: BTreeSet<SessTask> = BTreeSet::new();
    let mut prev_inline: HashMap<String, Option<(String, String)>> = HashMap::new();
    let mut inline_runs: HashMap<SessTask, (i64, i64, i64)> = HashMap::new();
    for r in reqs.iter().filter(|r| r.agent_id == r.session_id) {
        let mut a = match main_ctx.get(&r.request_key) {
            Some(c) => {
                let (task, phase, evidence, reason) =
                    main_attribution(c, &r.session_id, ms(&r.ts), &last_check);
                Attribution {
                    request_key: r.request_key.clone(),
                    session_id: r.session_id.clone(),
                    agent_id: r.agent_id.clone(),
                    task_id: task,
                    phase: phase.into(),
                    role: "orchestrator".into(),
                    evidence,
                    reason,
                }
            }
            None => unattributed(r, "orchestrator", "no_transcript_position"),
        };
        // dsh: Trellis implement/check work whose task the log does not name (e.g. a session
        // that resumes a task started elsewhere: the entry skills read the active task from
        // `get_context.py` output, which hl never reads)
        if inline.contains_key(&r.request_key) && a.reason.as_deref() == Some("no_active_task") {
            a.reason = Some("inline_without_task".into());
        }
        // dsh: work inside an inline implement/check window of the task in progress
        let mut this_inline = None;
        if let (Some((kind, ev)), Some(t), "orchestration") = (
            inline.get(&r.request_key),
            a.task_id.clone(),
            a.phase.as_str(),
        ) {
            let k = (r.session_id.clone(), t.clone());
            let phase = match *kind {
                "check" => {
                    inline_checked.insert(k.clone());
                    "check"
                }
                _ if inline_checked.contains(&k) => "rework",
                _ => "implement",
            };
            a.evidence = format!("{ev}+{}", a.evidence);
            a.phase = phase.into();
            a.role = if phase == "check" {
                "check"
            } else {
                "implement"
            }
            .into();
            this_inline = Some((t, phase.to_string()));
        }
        if dsh_sessions.contains(&r.session_id) {
            let prev = prev_inline.entry(r.session_id.clone()).or_default();
            if let Some((t, p)) = &this_inline {
                if prev.as_ref() != Some(&(t.clone(), p.clone())) {
                    let e = inline_runs
                        .entry((r.session_id.clone(), t.clone()))
                        .or_default();
                    match p.as_str() {
                        "check" => e.1 += 1,
                        "rework" => {
                            e.0 += 1;
                            e.2 += 1;
                        }
                        _ => e.0 += 1,
                    }
                }
            }
            *prev = this_inline;
        }
        attr.insert(r.request_key.clone(), a);
    }

    // subagent attributions, parents first (agents are ordered by spawn_depth)
    for ag in agents.iter().filter(|a| a.agent_id != a.session_id) {
        let d = ag.tool_use_id.as_ref().and_then(|t| dispatches.get(t));
        // dsh child sessions carry no agent type: the dispatching call's type names the role
        let role = match d {
            Some(d)
                if ag.role == "subagent"
                    && dsh_sessions.contains(&ag.session_id)
                    && !d.subagent_type.is_empty() =>
            {
                role_for_agent_type(&d.subagent_type)
            }
            _ => ag.role.clone(),
        };
        let (task, phase, evidence, reason): (Option<String>, String, String, Option<String>) =
            match d {
                None => (
                    None,
                    "unattributed".into(),
                    "none".into(),
                    Some("no_dispatch_found".into()),
                ),
                Some(d) => {
                    let task = dispatch_task(d);
                    let task_ev = if d.task.is_some() {
                        "active_task"
                    } else {
                        "dispatch_context"
                    };
                    let parent_attr = tool_req
                        .get(&d.tool_use_id)
                        .and_then(|k| attr.get(k))
                        .cloned();
                    match (&task, role.as_str()) {
                        (None, _) => (
                            None,
                            "unattributed".into(),
                            "none".into(),
                            Some("dispatch_without_task".into()),
                        ),
                        (Some(_), "check") => (
                            task.clone(),
                            "check".into(),
                            format!("agent_type+{task_ev}"),
                            None,
                        ),
                        (Some(t), "implement") => {
                            let rework = first_check
                                .get(&(d.session_id.clone(), t.clone()))
                                .is_some_and(|&fc| d.ts_ms > fc);
                            let p = if rework { "rework" } else { "implement" };
                            (
                                task.clone(),
                                p.into(),
                                format!("agent_type+{task_ev}+dispatch_order"),
                                None,
                            )
                        }
                        (Some(t), _) => match parent_attr {
                            Some(pa)
                                if pa.phase != "unattributed"
                                    && pa.task_id.as_deref() == Some(t.as_str()) =>
                            {
                                (
                                    task.clone(),
                                    pa.phase.clone(),
                                    format!("{task_ev}+dispatcher_phase"),
                                    None,
                                )
                            }
                            _ => (
                                None,
                                "unattributed".into(),
                                "none".into(),
                                Some("no_phase_evidence".into()),
                            ),
                        },
                    }
                }
            };
        for r in reqs.iter().filter(|r| r.agent_id == ag.agent_id) {
            attr.insert(
                r.request_key.clone(),
                Attribution {
                    request_key: r.request_key.clone(),
                    session_id: r.session_id.clone(),
                    agent_id: r.agent_id.clone(),
                    task_id: if phase == "unattributed" {
                        None
                    } else {
                        task.clone()
                    },
                    phase: phase.clone(),
                    role: role.clone(),
                    evidence: evidence.clone(),
                    reason: reason.clone(),
                },
            );
        }
    }
    // requests whose agent is unknown (e.g. OTel-only subagent requests)
    for r in &reqs {
        if !attr.contains_key(&r.request_key) {
            let role = agent_by_id
                .get(r.agent_id.as_str())
                .map(|a| a.role.clone())
                .unwrap_or_else(|| "unknown".into());
            attr.insert(
                r.request_key.clone(),
                unattributed(r, &role, "unknown_agent"),
            );
        }
    }

    let mut attributions: Vec<Attribution> = attr.into_values().collect();
    attributions.sort_by(|a, b| a.request_key.cmp(&b.request_key));

    let spans = build_spans(&reqs, &attributions);
    let (outcomes, session_outcomes) = build_outcomes(
        &tasks,
        &reqs,
        &attributions,
        &dispatches,
        &agents,
        &marks,
        &res,
        &first_check,
        &inline_runs,
    );
    Ok(Derived {
        attributions,
        spans,
        outcomes,
        session_outcomes,
    })
}

fn unattributed(r: &ReqRow, role: &str, reason: &str) -> Attribution {
    Attribution {
        request_key: r.request_key.clone(),
        session_id: r.session_id.clone(),
        agent_id: r.agent_id.clone(),
        task_id: None,
        phase: "unattributed".into(),
        role: role.into(),
        evidence: "none".into(),
        reason: Some(reason.into()),
    }
}

fn build_spans(reqs: &[ReqRow], attrs: &[Attribution]) -> Vec<PhaseSpan> {
    let by_key: HashMap<&str, &Attribution> =
        attrs.iter().map(|a| (a.request_key.as_str(), a)).collect();
    let mut per_agent: BTreeMap<(&str, &str), Vec<&ReqRow>> = BTreeMap::new();
    for r in reqs {
        per_agent
            .entry((r.session_id.as_str(), r.agent_id.as_str()))
            .or_default()
            .push(r);
    }
    let mut spans = Vec::new();
    for ((sid, aid), mut rs) in per_agent {
        rs.sort_by(|a, b| (a.seq, &a.ts, &a.request_key).cmp(&(b.seq, &b.ts, &b.request_key)));
        let mut cur: Option<PhaseSpan> = None;
        for r in rs {
            let a = by_key[r.request_key.as_str()];
            let same = cur
                .as_ref()
                .is_some_and(|c| c.task_id == a.task_id && c.phase == a.phase);
            if same {
                let c = cur.as_mut().unwrap();
                c.ts_end = r.ts.clone();
                c.requests += 1;
            } else {
                if let Some(c) = cur.take() {
                    spans.push(c);
                }
                cur = Some(PhaseSpan {
                    span_id: sha256_hex(format!("{aid}\u{0}{}", r.request_key).as_bytes())[..16]
                        .to_string(),
                    task_id: a.task_id.clone(),
                    phase: a.phase.clone(),
                    agent_id: aid.to_string(),
                    session_id: sid.to_string(),
                    ts_start: r.ts.clone(),
                    ts_end: r.ts.clone(),
                    requests: 1,
                    evidence: a.evidence.clone(),
                });
            }
        }
        if let Some(c) = cur {
            spans.push(c);
        }
    }
    spans
}

#[allow(clippy::too_many_arguments)]
fn build_outcomes(
    tasks: &[TrellisTask],
    reqs: &[ReqRow],
    attrs: &[Attribution],
    dispatches: &HashMap<String, Dispatch>,
    agents: &[Agent],
    marks: &[Marker],
    res: &Resolver,
    first_check: &HashMap<SessTask, i64>,
    inline_runs: &HashMap<SessTask, (i64, i64, i64)>,
) -> (Vec<Outcome>, Vec<SessionOutcome>) {
    let mut ids: BTreeSet<String> = tasks.iter().map(|t| t.task_id.clone()).collect();
    ids.extend(attrs.iter().filter_map(|a| a.task_id.clone()));
    let task_by_id: HashMap<&str, &TrellisTask> =
        tasks.iter().map(|t| (t.task_id.as_str(), t)).collect();
    let agent_by_tool: HashMap<&str, &Agent> = agents
        .iter()
        .filter_map(|a| a.tool_use_id.as_deref().map(|t| (t, a)))
        .collect();
    let ts_by_key: HashMap<&str, i64> = reqs
        .iter()
        .map(|r| (r.request_key.as_str(), ms(&r.ts)))
        .collect();
    // last notification status per agent id
    let mut notif: HashMap<&str, &str> = HashMap::new();
    for m in marks.iter().filter(|m| m.kind == "notification") {
        if let Some(r) = &m.ref_id {
            notif.insert(r.as_str(), m.value.as_str());
        }
    }
    let check_status = |d: &Dispatch| -> Option<String> {
        agent_by_tool.get(d.tool_use_id.as_str()).map(|a| {
            notif
                .get(a.agent_id.as_str())
                .copied()
                .unwrap_or("unknown")
                .to_string()
        })
    };
    // lifecycle timestamps per task, overall and per session
    let mut start: HashMap<String, i64> = HashMap::new();
    let mut archive: HashMap<String, i64> = HashMap::new();
    let mut s_start: HashMap<SessTask, i64> = HashMap::new();
    let mut s_archive: HashMap<SessTask, i64> = HashMap::new();
    for m in marks.iter().filter(|m| m.kind == "task_cmd") {
        let (verb, arg) = m.value.split_once(' ').unwrap_or((m.value.as_str(), ""));
        if let Some(t) = res.resolve(arg) {
            let ts = ms(&m.ts);
            let k = (m.session_id.clone(), t.clone());
            match verb {
                "start" => {
                    let e = start.entry(t).or_insert(ts);
                    *e = (*e).min(ts);
                    let e = s_start.entry(k).or_insert(ts);
                    *e = (*e).min(ts);
                }
                "archive" => {
                    let e = archive.entry(t).or_insert(ts);
                    *e = (*e).max(ts);
                    let e = s_archive.entry(k).or_insert(ts);
                    *e = (*e).max(ts);
                }
                _ => {}
            }
        }
    }
    // per (session, task): dispatches and attributed requests
    let mut s_disp: BTreeMap<SessTask, Vec<&Dispatch>> = BTreeMap::new();
    for d in dispatches.values() {
        if let Some(t) = d.task.as_ref().or(d.context_task.as_ref()) {
            s_disp
                .entry((d.session_id.clone(), t.clone()))
                .or_default()
                .push(d);
        }
    }
    let mut s_reqs: BTreeMap<SessTask, (i64, i64, i64)> = BTreeMap::new();
    for a in attrs {
        if let Some(t) = &a.task_id {
            let ts = ts_by_key
                .get(a.request_key.as_str())
                .copied()
                .unwrap_or(i64::MIN);
            let e =
                s_reqs
                    .entry((a.session_id.clone(), t.clone()))
                    .or_insert((0, i64::MAX, i64::MIN));
            e.0 += 1;
            if ts != i64::MIN {
                e.1 = e.1.min(ts);
                e.2 = e.2.max(ts);
            }
        }
    }
    let mut keys: BTreeSet<SessTask> = s_disp.keys().cloned().collect();
    keys.extend(s_reqs.keys().cloned());
    keys.extend(inline_runs.keys().cloned());

    let mut per_session = Vec::new();
    for k in &keys {
        let mut ds = s_disp.get(k).cloned().unwrap_or_default();
        ds.sort_by_key(|d| (d.ts_ms, d.tool_use_id.clone()));
        let checks: Vec<&Dispatch> = ds
            .iter()
            .copied()
            .filter(|d| role_for_agent_type(&d.subagent_type) == "check")
            .collect();
        let impls: Vec<&Dispatch> = ds
            .iter()
            .copied()
            .filter(|d| role_for_agent_type(&d.subagent_type) == "implement")
            .collect();
        let fc = first_check.get(k).copied();
        let rework = impls
            .iter()
            .filter(|d| fc.is_some_and(|f| d.ts_ms > f))
            .count() as i64;
        let (wall_s, wall_basis) = wall(s_start.get(k), s_archive.get(k), "in this session");
        let (n, first, last) = s_reqs.get(k).copied().unwrap_or((0, i64::MAX, i64::MIN));
        // dsh inline runs: implement/check windows opened by skill or step markers
        let (ii, ic, ir) = inline_runs.get(k).copied().unwrap_or((0, 0, 0));
        per_session.push(SessionOutcome {
            session_id: k.0.clone(),
            task_id: k.1.clone(),
            implement_runs: impls.len() as i64 + ii,
            check_runs: checks.len() as i64 + ic,
            rework_rounds: rework + ir,
            last_check_status: checks
                .last()
                .and_then(|d| check_status(d))
                .or_else(|| (ic > 0).then(|| "inline".to_string())),
            wall_s,
            wall_basis,
            requests: n,
            active_s: (last >= first).then(|| (last - first) / 1000),
        });
    }

    let mut out = Vec::new();
    for id in ids {
        let rows: Vec<&SessionOutcome> = per_session.iter().filter(|o| o.task_id == id).collect();
        let sum = |f: fn(&SessionOutcome) -> i64| rows.iter().map(|o| f(o)).sum::<i64>();
        // the last check of the task overall, across sessions
        let last_check_status = dispatches
            .values()
            .filter(|d| {
                role_for_agent_type(&d.subagent_type) == "check"
                    && d.task.as_ref().or(d.context_task.as_ref()) == Some(&id)
            })
            .max_by_key(|d| (d.ts_ms, d.tool_use_id.clone()))
            .and_then(check_status);
        let t = task_by_id.get(id.as_str());
        let archived = t.is_some_and(|t| t.archived) || archive.contains_key(&id);
        let (wall_s, wall_basis) =
            wall(start.get(&id), archive.get(&id), "in ingested transcripts");
        out.push(Outcome {
            task_id: id.clone(),
            check_verdict: "unknown".into(),
            check_runs: sum(|o| o.check_runs),
            last_check_status,
            implement_runs: sum(|o| o.implement_runs),
            rework_rounds: sum(|o| o.rework_rounds),
            archived,
            wall_s,
            wall_basis,
            ac_checked: t.map(|t| t.ac_checked),
            ac_total: t.map(|t| t.ac_total),
            sessions: rows.len() as i64,
        });
    }
    (out, per_session)
}

fn wall(start: Option<&i64>, archive: Option<&i64>, scope: &str) -> (Option<i64>, String) {
    match (start, archive) {
        (Some(s), Some(a)) if a >= s => (
            Some((a - s) / 1000),
            "task.py start -> task.py archive".to_string(),
        ),
        (Some(_), Some(_)) => (
            None,
            format!("task.py archive before task.py start {scope}"),
        ),
        (Some(_), None) => (None, format!("no task.py archive {scope}")),
        (None, Some(_)) => (None, format!("no task.py start {scope}")),
        _ => (None, format!("no task.py start/archive {scope}")),
    }
}

/// Ingest helper: rebuild derived tables after any source change.
pub fn rebuild(store: &mut Store) -> Result<()> {
    store.rebuild_requests()?;
    let d = derive(store)?;
    store.replace_derived(&d)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ac_counts_only_the_acceptance_section() {
        let prd = "# T\n\n## Requirements\n- [x] not an AC\n- [ ] nor this\n\n## Acceptance Criteria\n\n- [x] a\n- [ ] b\n  - [X] nested\n* [x] star\n```\n- [ ] in a code fence\n```\n### Sub heading inside\n- [ ] c\n## Out of Scope\n- [ ] no\n";
        assert_eq!(parse_ac(prd), (3, 5));
        assert_eq!(parse_ac("## 验收标准\n- [x] 一\n- [ ] 二\n"), (1, 2));
        assert_eq!(parse_ac("no section\n- [x] a\n"), (0, 0));
    }

    #[test]
    fn resolver_maps_slugs_to_dated_ids() {
        let r = Resolver {
            dated: vec![
                "10-02-plp-browse-bar".into(),
                "10-04-a".into(),
                "10-05-a".into(),
            ],
        };
        assert_eq!(
            r.resolve("plp-browse-bar").as_deref(),
            Some("10-02-plp-browse-bar")
        );
        assert_eq!(
            r.resolve(".trellis/tasks/10-03-x").as_deref(),
            Some("10-03-x")
        );
        // ambiguous slug stays a slug
        assert_eq!(r.resolve("a").as_deref(), Some("a"));
        assert_eq!(r.resolve(""), None);
    }
}
