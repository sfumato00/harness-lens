//! Extraction of Trellis structural markers from transcript strings.
//! Each function returns names/ids/status words only, never surrounding text.

use regex::Regex;
use std::sync::OnceLock;

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).expect("valid regex"))
}

/// Marker argument of a `task.py` command whose task reference is a shell expression that
/// the command text does not resolve (`start $T` with `T=$(…)`, a `for t in …` loop, `$2`).
pub const UNRESOLVED: &str = "<unresolved>";

/// A task reference after shell expansion may only hold path/id characters.
pub fn is_plain_ref(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))
}

/// Expand `$VAR` / `${VAR}` in a task reference using only literal assignments that come
/// earlier in the same command text (`T=.trellis/tasks/10-05-x && … start $T`). A variable
/// assigned from a command substitution, assigned two different values, bound by a
/// `for VAR in` loop, or a positional parameter is not resolvable: returns None.
fn expand_vars(arg: &str, before: &str) -> Option<String> {
    static VAR: OnceLock<Regex> = OnceLock::new();
    let var = re(&VAR, r"\$\{?([A-Za-z0-9_]+)\}?");
    let mut out = String::new();
    let mut last = 0;
    for c in var.captures_iter(arg) {
        let m = c.get(0)?;
        let name = &c[1];
        if name.starts_with(|ch: char| ch.is_ascii_digit()) {
            return None; // positional parameter
        }
        let lp = Regex::new(&format!(r"\bfor\s+{name}\s+in\b")).ok()?;
        if lp.is_match(before) {
            return None;
        }
        let asg = Regex::new(&format!(
            r#"(?:^|[\s;&|(])(?:export\s+)?{name}=('[^']*'|"[^"]*"|[^\s;&|]*)"#
        ))
        .ok()?;
        let vals: std::collections::BTreeSet<String> = asg
            .captures_iter(before)
            .map(|a| a[1].trim_matches(|q| q == '\'' || q == '"').to_string())
            .collect();
        let v = match vals.len() {
            1 => vals.into_iter().next()?,
            _ => return None,
        };
        if !is_plain_ref(&v) {
            return None; // `$(…)`, backticks, other variables: not a literal
        }
        out.push_str(&arg[last..m.start()]);
        out.push_str(&v);
        last = m.end();
    }
    out.push_str(&arg[last..]);
    Some(out)
}

/// A task reference as written, resolved through literal assignments in the command when it
/// uses shell variables; `UNRESOLVED` when it cannot be resolved from the command text.
fn task_ref(raw: &str, before: &str) -> String {
    let raw = raw.trim_matches(|c| c == '\'' || c == '"');
    let v = if raw.contains('$') {
        expand_vars(raw, before)
    } else {
        Some(raw.to_string())
    };
    match v {
        Some(v) if is_plain_ref(&v) => v,
        _ => UNRESOLVED.to_string(),
    }
}

/// `.trellis/scripts/task.py <verb> <arg>` invocations, anchored on the script path so that
/// strings like `'task.py start'` inside a heredoc do not count.
/// Returns (verb, task reference) where the reference may be empty (bare `finish`) or
/// `UNRESOLVED` (a shell expression the command text does not resolve).
pub fn task_commands(cmd: &str) -> Vec<(String, String)> {
    static R: OnceLock<Regex> = OnceLock::new();
    static SLUG: OnceLock<Regex> = OnceLock::new();
    let r = re(
        &R,
        r"(?:^|[\s;&|(])(?:python3?\s+)?(?:\./)?\.trellis/scripts/task\.py\s+(create|start|finish|archive)\b([^;&|\n]*)",
    );
    let slug = re(&SLUG, r#"--slug[ =](\S+)"#);
    let mut out = Vec::new();
    for c in r.captures_iter(cmd) {
        let verb = c[1].to_string();
        let rest = &c[2];
        let before = &cmd[..c.get(0).map(|m| m.start()).unwrap_or(0)];
        // a real invocation has whitespace (or nothing) after the verb; `start','x` is a
        // string literal inside a heredoc, not a command
        if !(rest.is_empty() || rest.starts_with(char::is_whitespace)) {
            continue;
        }
        // `task.py create --help` only prints usage (seen in a8d3f9da)
        if rest.split_whitespace().any(|t| t == "--help" || t == "-h") {
            continue;
        }
        let arg = if verb == "create" {
            slug.captures(rest)
                .map(|s| match task_ref(&s[1], before) {
                    r if r == UNRESOLVED => r,
                    r => format!("--slug {r}"),
                })
                .unwrap_or_default()
        } else {
            rest.split_whitespace()
                .take_while(|t| !t.contains('>') && !t.starts_with('<'))
                .find(|t| !t.starts_with('-')) // `archive --no-commit <task>`
                .map(|t| task_ref(t, before))
                .unwrap_or_default()
        };
        out.push((verb, arg));
    }
    out
}

/// The task whose folder a tool call works in: `file` of a file tool, or a Bash command that
/// names files of exactly one task. Only the dated task id is returned.
pub fn task_of_files(file: Option<&str>, cmd: Option<&str>) -> Option<String> {
    static R: OnceLock<Regex> = OnceLock::new();
    let r = re(
        &R,
        r"\.trellis/tasks/(?:archive/[0-9-]+/)?([0-9]{2}-[0-9]{2}-[a-z0-9][a-z0-9-]*)/",
    );
    let text = file.or(cmd)?;
    let mut ids = r.captures_iter(text).map(|c| c[1].to_string());
    let first = ids.next()?;
    ids.all(|i| i == first).then_some(first)
}

/// Command text without the bodies of here-documents, which hold data (often docs that show
/// commands), not commands.
fn without_heredocs(cmd: &str) -> String {
    static R: OnceLock<Regex> = OnceLock::new();
    let r = re(&R, r#"(?:^|[^<])<<-?\s*['"\\]?([A-Za-z_][A-Za-z0-9_]*)"#);
    let mut ends: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for line in cmd.lines() {
        if let Some(end) = ends.first() {
            if line.trim() == end {
                ends.remove(0);
            }
            continue;
        }
        ends.extend(r.captures_iter(line).map(|c| c[1].to_string()));
        out.push(line);
    }
    out.join("\n")
}

/// Start of a simple command: line start or a separator, then shell keywords, assignments
/// and the ways to call `ph` (`ph`, `~/.local/bin/ph`, `python3 scripts/ph`).
const PH: &str = r#"(?:^|[;&|(\n])\s*(?:(?:do|then|else|time|command)\s+)?(?:[A-Za-z_][A-Za-z0-9_]*=(?:'[^']*'|"[^"]*"|[^\s;&|]*)\s+)*(?:python3?(?:\.\d+)?\s+(?:[^\s;&|]*/)?scripts/ph|(?:[^\s;&|"'(]*/)?ph)\s+"#;

/// Whether the output of `ph task land` says that it refused. The exit code is not enough: a
/// pipe (`ph task land x | tail`) hides it.
pub fn land_refused(output: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    re(
        &R,
        r#"(?m)^## Blocking Reasons|"blocking_reasons":\s*\[\s*[^\s\]]"#,
    )
    .is_match(output)
}

/// Whether the command runs `ph` with any subcommand.
pub fn runs_ph(cmd: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, &format!("{PH}[a-z]")).is_match(&without_heredocs(cmd))
}

/// One `ph` lifecycle command, in the terms of the `task.py` one it corresponds to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhCommand {
    pub verb: String,
    pub arg: String,
    /// `ph task land`: it refuses a task that is not complete, so a failed one ends nothing
    pub is_land: bool,
}

/// `ph task create|start|land|archive` and `ph resume <task>` invocations. `land` archives the
/// task; `resume` makes it the current task again, as `start` does. Previews (`--dry-run`) and
/// `--help` do nothing, and a `ph resume` without a task does not say which one it means.
pub fn ph_commands(cmd: &str) -> Vec<PhCommand> {
    static R: OnceLock<Regex> = OnceLock::new();
    static SLUG: OnceLock<Regex> = OnceLock::new();
    const WITH_VALUE: [&str; 11] = [
        "--format",
        "--repo",
        "--state-root",
        "--host-id",
        "--project-id",
        "--worktree-key",
        "--capabilities-file",
        "--target-revision",
        "--audit-base",
        "--to",
        "--reason",
    ];
    let r = re(
        &R,
        &format!(r"{PH}(?:task\s+(create|start|land|archive)|(resume))([^;&|\n]*)"),
    );
    let slug = re(&SLUG, r#"--slug[ =](\S+)"#);
    let text = without_heredocs(cmd);
    let mut out = Vec::new();
    for c in r.captures_iter(&text) {
        let name = c.get(1).or(c.get(2)).map_or("", |m| m.as_str());
        let rest = &c[3];
        if !(rest.is_empty() || rest.starts_with([' ', '\t', ')'])) {
            continue; // `ph task start-…` or a quoted string
        }
        let words: Vec<&str> = rest.split_whitespace().collect();
        if words
            .iter()
            .any(|w| matches!(*w, "--help" | "-h" | "--dry-run"))
        {
            continue;
        }
        let before = &text[..c.get(1).or(c.get(2)).map_or(0, |m| m.start())];
        let arg = if name == "create" {
            slug.captures(rest)
                .map(|s| match task_ref(&s[1], before) {
                    r if r == UNRESOLVED => r,
                    r => format!("--slug {r}"),
                })
                .unwrap_or_default()
        } else {
            let mut it = words.iter();
            let mut found = None;
            while let Some(w) = it.next() {
                if WITH_VALUE.contains(w) {
                    it.next();
                } else if w.contains('>') || w.starts_with('<') {
                    break; // redirection
                } else if !w.starts_with('-') {
                    found = Some(task_ref(w.trim_end_matches(')'), before));
                    break;
                }
            }
            match found {
                Some(a) => a,
                None => continue,
            }
        };
        let verb = match name {
            "land" => "archive",
            "resume" => "start",
            other => other,
        };
        out.push(PhCommand {
            verb: verb.into(),
            arg,
            is_land: name == "land",
        });
    }
    out
}

/// `get_context.py --mode phase --step X.Y` and `ph context --mode phase --step X.Y`.
pub fn phase_steps(cmd: &str) -> Vec<String> {
    static R: OnceLock<Regex> = OnceLock::new();
    let r = re(
        &R,
        r"\.trellis/scripts/get_context\.py\s+--mode\s+phase\s+--step\s+([0-9]+(?:\.[0-9]+)?)",
    );
    static P: OnceLock<Regex> = OnceLock::new();
    let p = re(
        &P,
        &format!(r"{PH}context\s+--mode[ =]phase\s+--step[ =]([0-9]+(?:\.[0-9]+)?)"),
    );
    r.captures_iter(cmd)
        .chain(p.captures_iter(&without_heredocs(cmd)))
        .map(|c| c[1].to_string())
        .collect()
}

/// `Active task: <path>` on the first line of a dispatch prompt.
pub fn active_task(prompt: &str) -> Option<String> {
    let first = prompt.lines().next()?;
    let rest = first.trim().strip_prefix("Active task:")?;
    rest.split_whitespace().next().map(|s| s.to_string())
}

/// Workflow state from hook-injected `<workflow-state>` / `<task-status>` / `<ph-state>` blocks.
/// Trellis writes the task in the body (`Task: x (status)`); `ph` writes it in attributes
/// (`<workflow-state status="in_progress" task="x" …>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    NoTask,
    Task { slug: String, status: String },
}

impl State {
    pub fn encode(&self) -> String {
        match self {
            State::NoTask => "no_task".into(),
            State::Task { slug, status } => format!("task:{slug}:{status}"),
        }
    }
    pub fn decode(s: &str) -> Option<State> {
        if s == "no_task" {
            return Some(State::NoTask);
        }
        let rest = s.strip_prefix("task:")?;
        let (slug, status) = rest.rsplit_once(':')?;
        Some(State::Task {
            slug: slug.into(),
            status: status.into(),
        })
    }
}

pub fn states(text: &str) -> Vec<State> {
    static BLOCK: OnceLock<Regex> = OnceLock::new();
    static TASK: OnceLock<Regex> = OnceLock::new();
    static STATUS: OnceLock<Regex> = OnceLock::new();
    let block = re(
        &BLOCK,
        r"(?s)<(?:workflow-state|task-status|ph-state)((?:\s[^<>]*)?)>(.*?)(?:</(?:workflow-state|task-status|ph-state)>|$)",
    );
    static ATTR: OnceLock<Regex> = OnceLock::new();
    let attr = re(&ATTR, r#"\b(status|task|source)=\\?"([^"\\]*)\\?""#);
    let task = re(&TASK, r"(?m)^\s*Task:\s*(\S+)\s*\(([^)]*)\)\s*$");
    let status = re(&STATUS, r"(?m)^\s*Status:\s*(.+?)\s*$");
    let text = text.replace("\\n", "\n");
    let mut out = Vec::new();
    for c in block.captures_iter(&text) {
        let attrs: std::collections::HashMap<&str, String> = attr
            .captures_iter(c.get(1).map_or("", |m| m.as_str()))
            .map(|a| (a.get(1).map_or("", |m| m.as_str()), a[2].to_string()))
            .collect();
        if let Some(status) = attrs.get("status") {
            match attrs.get("task") {
                // Only the session's own task counts. The other sources (`ph_focus`,
                // `branch_match`, `sole_active`) are guesses about the checkout: with several
                // sessions in it, the task named is often that of another one.
                Some(slug)
                    if is_plain_ref(slug)
                        && attrs.get("source").map(String::as_str) == Some("trellis_session") =>
                {
                    out.push(State::Task {
                        slug: slug.clone(),
                        status: status.clone(),
                    })
                }
                Some(_) => {}
                None => out.extend(status_state(status)),
            }
            continue;
        }
        let body = &c[2];
        // whichever status line comes first in the block wins
        let t = task.captures(body).map(|m| (m.get(0).unwrap().start(), m));
        let s = status
            .captures(body)
            .map(|m| (m.get(0).unwrap().start(), m));
        let st = match (t, s) {
            (Some((tp, tm)), Some((sp, _))) if tp < sp => Some(task_state(&tm)),
            (Some((_, tm)), None) => Some(task_state(&tm)),
            (_, Some((_, sm))) => status_state(&sm[1]),
            (None, None) => None,
        };
        if let Some(st) = st {
            out.push(st);
        }
    }
    out
}

fn task_state(m: &regex::Captures) -> State {
    State::Task {
        slug: m[1].to_string(),
        status: m[2].trim().to_string(),
    }
}

fn status_state(s: &str) -> Option<State> {
    let l = s.to_ascii_lowercase().replace([' ', '-'], "_");
    if l.contains("no_task") || l.contains("no_active_task") {
        Some(State::NoTask)
    } else {
        None
    }
}

/// Slash command names (`<command-name>/trellis:finish-work</command-name>`).
pub fn command_names(text: &str) -> Vec<String> {
    static R: OnceLock<Regex> = OnceLock::new();
    let r = re(&R, r"<command-name>(/[A-Za-z0-9:_\-]+)</command-name>");
    r.captures_iter(text).map(|c| c[1].to_string()).collect()
}

/// Task reference given as the first argument of a slash command
/// (`<command-args>10-05-calc-ops — …</command-args>`). Only a dated task id or a
/// `.trellis/tasks/…` path is returned; any other first word is free text and is dropped.
pub fn command_task_arg(text: &str) -> Option<String> {
    static R: OnceLock<Regex> = OnceLock::new();
    let r = re(&R, r"(?s)<command-args>(.*?)</command-args>");
    let args = r.captures(text)?.get(1)?.as_str();
    let first = args.split_whitespace().next()?;
    let first = first.trim_matches(|c: char| c == '\'' || c == '"' || c == ',' || c == ':');
    let name = task_ref_name(first);
    let path_like = first.contains(".trellis/tasks/");
    let clean = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.');
    (clean && (is_dated_id(&name) || path_like)).then_some(name)
}

/// `<task-notification>` agent id and run status.
pub fn notification(text: &str) -> Option<(String, String)> {
    if !text.trim_start().starts_with("<task-notification>") {
        return None;
    }
    static ID: OnceLock<Regex> = OnceLock::new();
    static ST: OnceLock<Regex> = OnceLock::new();
    let id = re(&ID, r"<task-id>([A-Za-z0-9_\-]+)</task-id>");
    let st = re(&ST, r"<status>([A-Za-z_\-]+)</status>");
    let i = id.captures(text)?[1].to_string();
    let s = st
        .captures(text)
        .map(|c| c[1].to_string())
        .unwrap_or_else(|| "unknown".into());
    Some((i, s))
}

/// Task id from a reference: `.trellis/tasks/10-03-x`, `.trellis/tasks/archive/2026-10/10-03-x`,
/// `10-03-x`, or `--slug x` / bare slug (returned as the slug).
pub fn task_ref_name(r: &str) -> String {
    let r = r.trim().trim_end_matches('/');
    if let Some(s) = r.strip_prefix("--slug ") {
        return s.trim().to_string();
    }
    r.rsplit('/').next().unwrap_or(r).to_string()
}

pub fn is_dated_id(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() > 6
        && b[0].is_ascii_digit()
        && b[1].is_ascii_digit()
        && b[2] == b'-'
        && b[3].is_ascii_digit()
        && b[4].is_ascii_digit()
        && b[5] == b'-'
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ph(cmd: &str) -> Vec<(String, String)> {
        ph_commands(cmd)
            .into_iter()
            .map(|c| (c.verb, c.arg))
            .collect()
    }

    #[test]
    fn ph_lifecycle_commands_map_to_task_py_verbs() {
        let one = |v: &str, a: &str| vec![(v.to_string(), a.to_string())];
        assert_eq!(ph("ph task start 12-24-x"), one("start", "12-24-x"));
        assert_eq!(
            ph("cd r && ph task create \"T\" -d \"d\" --slug my-x --json 2>&1 | head"),
            one("create", "--slug my-x")
        );
        assert_eq!(
            ph("python3 scripts/ph task archive 12-24-x"),
            one("archive", "12-24-x")
        );
        assert_eq!(
            ph("X=1 ~/.local/bin/ph resume --format md 12-24-x --adopt"),
            one("start", "12-24-x")
        );
        assert_eq!(
            ph("T=12-24-x; ph task land $T --target-revision main"),
            one("archive", "12-24-x")
        );
        assert_eq!(
            ph("for t in a b; do ph task land $t; done"),
            one("archive", UNRESOLVED)
        );
        assert_eq!(ph("(ph task start 12-24-x)"), one("start", "12-24-x"));
        assert!(ph_commands("ph task land 12-24-x")[0].is_land);
        assert!(!ph_commands("ph task archive 12-24-x")[0].is_land);
    }

    #[test]
    fn text_that_only_mentions_ph_is_not_a_command() {
        for c in [
            "ph task land 12-24-x --dry-run",
            "ph task start --help",
            "ph resume",
            "ph resume --json 2>&1 | head",
            "ph task list",
            "git commit -m 'then run ph task start 12-24-x'",
            "echo ph task start 12-24-x",
            "graph task start 12-24-x",
            "cat > a.md <<'EOF'\nph task start 12-24-x\nEOF",
            "rg 'ph task start' docs",
        ] {
            assert!(ph(c).is_empty(), "{c}");
        }
        // commands after a here-document count
        assert_eq!(
            ph("cat > a <<EOF\nph task start a\nEOF\nph task start 12-24-x").len(),
            1
        );
        assert!(runs_ph("cd r && ph status"));
        assert!(!runs_ph("cat <<E\nph status\nE"));
    }

    #[test]
    fn options_before_the_task_are_not_the_task() {
        let c = |s: &str| task_commands(&format!("python3 .trellis/scripts/task.py {s}"));
        let one = |v: &str, a: &str| vec![(v.to_string(), a.to_string())];
        assert_eq!(c("archive --no-commit 12-24-x"), one("archive", "12-24-x"));
        assert_eq!(c("finish 2>&1 | tail"), one("finish", ""));
        assert_eq!(c("finish > /tmp/log"), one("finish", ""));
    }

    #[test]
    fn a_tool_call_works_in_one_task_folder_or_in_none() {
        let f = |p: &str| task_of_files(Some(p), None);
        let b = |c: &str| task_of_files(None, Some(c));
        assert_eq!(
            f("/r/.trellis/tasks/12-24-x/prd.md").as_deref(),
            Some("12-24-x")
        );
        assert_eq!(
            f(".trellis/tasks/archive/2026-12/12-24-x/a/b.md").as_deref(),
            Some("12-24-x")
        );
        assert_eq!(f("/r/src/12-24-x/a.rs"), None);
        let one = "cd .trellis/tasks/12-24-x/ && cat .trellis/tasks/12-24-x/prd.md";
        assert_eq!(b(one).as_deref(), Some("12-24-x"));
        assert_eq!(b(&format!("{one} .trellis/tasks/12-24-y/prd.md")), None);
        assert_eq!(b("ls .trellis/tasks/"), None);
    }

    #[test]
    fn a_refused_landing_is_seen_in_its_output() {
        assert!(land_refused(
            "# Task Finalizer\n\n## Blocking Reasons\n\n- x"
        ));
        assert!(land_refused("{\"blocking_reasons\": [\n  \"x\"]}"));
        assert!(!land_refused("{\"blocking_reasons\": []}"));
        assert!(!land_refused("# Task Finalizer\n- **Archived To:** x"));
    }

    #[test]
    fn ph_steps_and_states() {
        assert_eq!(
            phase_steps("ph context --mode phase --step 2.1 --json"),
            vec!["2.1"]
        );
        let t = |s: &str, st: &str| State::Task {
            slug: s.into(),
            status: st.into(),
        };
        assert_eq!(
            states("<workflow-state status=\"in_progress\" task=\"12-24-x\" source=\"trellis_session\">\nStatus: no_task\n</workflow-state>"),
            vec![t("12-24-x", "in_progress")]
        );
        // a guess about the checkout says nothing about this session
        assert_eq!(
            states("<workflow-state status=\"in_progress\" task=\"12-24-y\" source=\"ph_focus\">\nx\n</workflow-state>"),
            vec![]
        );
        assert_eq!(
            states("<workflow-state status=\"no_task\" platform=\"claude-code\">\nx\n</workflow-state>"),
            vec![State::NoTask]
        );
        assert_eq!(
            states("<ph-state>\nTask: 12-24-x (planning)\n</ph-state>"),
            vec![t("12-24-x", "planning")]
        );
    }

    #[test]
    fn task_py_is_anchored_on_script_path() {
        let c = "cd x && python3 ./.trellis/scripts/task.py start .trellis/tasks/10-02-plp-browse-bar 2>&1 | tail -5";
        assert_eq!(
            task_commands(c),
            vec![("start".into(), ".trellis/tasks/10-02-plp-browse-bar".into())]
        );
        // a string literal mentioning task.py inside a heredoc is not an invocation
        let lit = "python3 - <<'EOF'\ns=s.replace('task.py start','status')\nEOF";
        assert!(task_commands(lit).is_empty());
        // real case (b8efc4f7): the full script path inside a Python string literal
        let lit2 = "tick('`python3 ./.trellis/scripts/task.py start','status -> in_progress')";
        assert!(task_commands(lit2).is_empty());
        let create = r#"python3 ./.trellis/scripts/task.py create "Title: x" --slug architecture-diagrams --description "d""#;
        assert_eq!(
            task_commands(create),
            vec![("create".into(), "--slug architecture-diagrams".into())]
        );
        assert_eq!(
            task_commands("python3 ./.trellis/scripts/task.py finish 2>&1"),
            vec![("finish".into(), "".into())]
        );
        assert!(
            task_commands("python3 ./.trellis/scripts/task.py create --help 2>&1 | head")
                .is_empty()
        );
        assert!(task_commands("python3 ./.trellis/scripts/task.py archive -h").is_empty());
        // shell variables resolve only through a literal assignment in the same command
        let t = |c: &str| task_commands(c);
        let pair = |v: &str, a: &str| vec![(v.to_string(), a.to_string())];
        assert_eq!(
            t("T=.trellis/tasks/10-05-x && python3 ./.trellis/scripts/task.py start $T 2>&1"),
            pair("start", ".trellis/tasks/10-05-x")
        );
        assert_eq!(
            t("T=10-05-x; python3 .trellis/scripts/task.py start .trellis/tasks/${T}"),
            pair("start", ".trellis/tasks/10-05-x")
        );
        assert_eq!(
            t("export T='.trellis/tasks/10-05-y'; python3 .trellis/scripts/task.py archive \"$T\""),
            pair("archive", ".trellis/tasks/10-05-y")
        );
        for c in [
            // command substitution, loop variable, positional, unassigned, two values
            "T=$(ls x | grep d); python3 .trellis/scripts/task.py start .trellis/tasks/$T",
            "for t in 10-01-a 10-01-b; do python3 ./.trellis/scripts/task.py archive $t; done",
            "python3 ./.trellis/scripts/task.py start $T",
            "T=a-1; T=b-2; python3 ./.trellis/scripts/task.py start $T",
            "python3 .trellis/scripts/task.py start .trellis/tasks/$(ls .trellis/tasks | grep x)",
        ] {
            assert_eq!(
                t(c),
                pair(
                    c.split("task.py ")
                        .nth(1)
                        .unwrap()
                        .split(' ')
                        .next()
                        .unwrap(),
                    UNRESOLVED
                ),
                "{c}"
            );
        }
        // an assignment after the command does not count
        assert_eq!(
            t("python3 ./.trellis/scripts/task.py start $T; T=10-05-z"),
            pair("start", UNRESOLVED)
        );
        assert_eq!(
            t(r#"mk(){ python3 ./.trellis/scripts/task.py create "$1" --slug "$2" --parent $P; }"#),
            pair("create", UNRESOLVED)
        );
        assert_eq!(
            task_commands("python3 ./.trellis/scripts/task.py archive 10-03-home-interludes 2>&1"),
            vec![("archive".into(), "10-03-home-interludes".into())]
        );
    }

    #[test]
    fn steps_and_active_task() {
        assert_eq!(
            phase_steps("python3 ./.trellis/scripts/get_context.py --mode phase --step 1.4 --platform claude; python3 ./.trellis/scripts/get_context.py --mode phase --step 2.1"),
            vec!["1.4", "2.1"]
        );
        assert_eq!(
            active_task("Active task: .trellis/tasks/10-04-a\n\nmore").as_deref(),
            Some(".trellis/tasks/10-04-a")
        );
        assert_eq!(active_task("# Research Agent Task\nActive task: x"), None);
    }

    #[test]
    fn workflow_states() {
        let s =
            "<workflow-state>\nTask: plp-browse-bar (in_progress)\nTools: ...\n</workflow-state>";
        assert_eq!(
            states(s),
            vec![State::Task {
                slug: "plp-browse-bar".into(),
                status: "in_progress".into()
            }]
        );
        assert_eq!(
            states("<task-status>\\nStatus: NO ACTIVE TASK\\nNext-Action: x</task-status>"),
            vec![State::NoTask]
        );
        assert_eq!(
            states("<workflow-state>\nStatus: no_task\nNo active task.\n</workflow-state>"),
            vec![State::NoTask]
        );
        let st = State::Task {
            slug: "a".into(),
            status: "planning".into(),
        };
        assert_eq!(State::decode(&st.encode()), Some(st));
    }

    #[test]
    fn commands_and_notifications() {
        assert_eq!(
            command_names("<command-message>x</command-message>\n<command-name>/trellis:finish-work</command-name>"),
            vec!["/trellis:finish-work"]
        );
        assert_eq!(
            notification("<task-notification><task-id>a0d4</task-id><status>completed</status></task-notification>"),
            Some(("a0d4".into(), "completed".into()))
        );
        assert_eq!(
            task_ref_name(".trellis/tasks/archive/2026-10/10-03-x/"),
            "10-03-x"
        );
        assert_eq!(task_ref_name("--slug foo"), "foo");
        assert!(is_dated_id("10-03-x") && !is_dated_id("plp-browse-bar"));
        let c = "<command-name>/trellis:continue</command-name>\n<command-args>10-05-calc-ops — the plan is approved</command-args>";
        assert_eq!(command_task_arg(c).as_deref(), Some("10-05-calc-ops"));
        assert_eq!(
            command_task_arg("<command-args>.trellis/tasks/10-02-x/ go</command-args>").as_deref(),
            Some("10-02-x")
        );
        // free text as the first word is never kept
        assert_eq!(
            command_task_arg("<command-args>please continue</command-args>"),
            None
        );
        assert_eq!(command_task_arg("<command-name>/x</command-name>"), None);
    }
}
