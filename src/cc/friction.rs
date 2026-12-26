//! Category of a failed tool call. The error text and the command are read in memory and
//! dropped; only one of the fixed names in [`CATEGORIES`] is ever stored.
//!
//! The rules and their order are those of the one-time hindsight mining (`classify_bash_failure`
//! in personal-harness, 2026-12-23), so that the two sets of numbers can be compared.

use crate::cc::markers;
use regex::Regex;
use std::sync::OnceLock;

pub const CATEGORIES: [&str; 17] = [
    "hook_or_guard_blocked",
    "user_rejected_or_interrupt",
    "timeout_or_killed",
    "zsh_glob_no_matches",
    "permission_or_sandbox_error",
    "command_or_path_not_found",
    "test_lint_or_typecheck_failure",
    "git_state_or_conflict",
    "python_runtime_or_import_error",
    "database_or_sql_error",
    "ssh_network_or_remote_error",
    "build_or_dependency_error",
    "ph_or_trellis_cli_error",
    "gh_or_external_cli_error",
    "syntax_or_cli_usage_error",
    "search_or_probe_no_match",
    "nonzero_empty_or_other",
];

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).expect("valid regex"))
}

/// Program name of the first command, after `cd …`, `set -…`, `setopt …`, `export …` and
/// variable assignments. Never stored: only compared with fixed names.
fn first_program(cmd: &str) -> String {
    static PREAMBLE: OnceLock<Regex> = OnceLock::new();
    static PROGRAM: OnceLock<Regex> = OnceLock::new();
    let preamble = re(
        &PREAMBLE,
        r#"^(?:cd\s+(?:'[^']*'|"[^"]*"|\S+)|set\s+-[a-zA-Z]+|setopt\s+[^;&|]+|export\s+[^;&|]+)\s*(?:&&|;)\s*(.+)$"#,
    );
    let program = re(
        &PROGRAM,
        r#"^(?:[A-Za-z_][A-Za-z0-9_]*=(?:'[^']*'|"[^"]*"|\S+)\s+)*([^\s;|&()<>]+)"#,
    );
    let mut s = cmd
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .take(4)
        .collect::<Vec<_>>()
        .join(" && ");
    for _ in 0..6 {
        match preamble.captures(&s).map(|c| c[1].trim().to_string()) {
            Some(rest) => s = rest,
            None => break,
        }
    }
    program
        .captures(&s)
        .map(|c| c[1].rsplit('/').next().unwrap_or("").to_lowercase())
        .unwrap_or_default()
}

/// The category of a failed tool call. `cmd` is the Bash command, empty for other tools.
pub fn classify(error: &str, cmd: &str) -> &'static str {
    static TESTS: OnceLock<Regex> = OnceLock::new();
    static RC1: OnceLock<Regex> = OnceLock::new();
    let low = error.to_lowercase();
    let cmd_low = cmd.to_lowercase();
    let prog = first_program(cmd);
    let prog = prog.as_str();
    let has = |ks: &[&str]| ks.iter().any(|k| low.contains(k));

    let is_test_cmd = matches!(
        prog,
        "pytest" | "vitest" | "jest" | "ruff" | "mypy" | "eslint" | "tsc"
    ) || re(
        &TESTS,
        r"\b(pytest|unittest|verify\.py|cargo\s+test|pnpm\s+test|npm\s+test)\b",
    )
    .is_match(&cmd_low);
    let has_test_markers = has(&[
        "pytest",
        "unittest",
        "assertionerror",
        "failures=",
        "errors=",
        "failed (",
        "test failed",
        "vitest",
        "jest",
        "cargo test",
        "eslint",
        "mypy",
        "ruff",
        "flake8",
        "error ts",
    ]);
    let has_python_tb = has(&[
        "traceback (most recent call last)",
        "modulenotfounderror",
        "importerror",
        "keyerror",
        "typeerror",
        "valueerror",
        "attributeerror",
        "nameerror",
        "indexerror",
        "runtimeerror",
        "jsondecodeerror",
        "syntaxerror:",
        "indentationerror",
    ]);
    let is_test_or_py = is_test_cmd || has_test_markers || has_python_tb;

    if has(&["pretooluse"])
        || (has(&["hook"]) && has(&["block", "denied", "refus", "error", "prevent"]))
        || has(&["use ctx_execute", "instead of bash", "dedicated tool"])
        || (has(&["context-mode", "ctx_execute"])
            && has(&[
                "block",
                "redirect",
                "deny",
                "denied",
                "hook",
                "pretooluse",
                "instead",
                "use ",
                "prefer ",
                "forbid",
                "prohibit",
            ]))
        || (has(&["blocked"])
            && has(&[
                "credential",
                "secret",
                "vault",
                ".env",
                "policy",
                "guard",
                "ph ",
            ]))
    {
        return "hook_or_guard_blocked";
    }
    if has(&[
        "user doesn't want",
        "tool use was rejected",
        "rejected by user",
        "keyboardinterrupt",
        "sigint",
        "interrupted by user",
    ]) || (has(&["interrupted", "cancelled"]) && !is_test_or_py)
    {
        return "user_rejected_or_interrupt";
    }
    if has(&[
        "timed out",
        "sigterm",
        "sigkill",
        "exit code 124",
        "exit code 137",
        "exit code 143",
        "command exited with code 124",
        "command exited with code 137",
        "command exited with code 143",
        "command killed",
        "process killed",
    ]) || (has(&["timeout", "killed"]) && !is_test_or_py)
    {
        return "timeout_or_killed";
    }
    if has(&["no matches found"]) {
        return "zsh_glob_no_matches";
    }
    if has(&[
        "permission denied",
        "operation not permitted",
        "eacces",
        "eperm",
        "read-only file system",
        "sandbox",
    ]) {
        return "permission_or_sandbox_error";
    }
    if has(&[
        "command not found",
        "no such file or directory",
        "cannot access",
        "filenotfounderror",
        "exit code 127",
    ]) || (has(&["pathspec"]) && has(&["did not match"]))
        || (has(&["not found"])
            && has(&[
                "sh:", "bash:", "zsh:", "enoent", "ls:", "cat:", "stat:", "cd:",
            ]))
    {
        return "command_or_path_not_found";
    }
    if has_test_markers || is_test_cmd {
        return "test_lint_or_typecheck_failure";
    }
    if prog == "git"
        || has(&[
            "fatal:",
            "exit code 128",
            "merge conflict",
            "non-fast-forward",
            "cannot lock ref",
            "untracked working tree",
        ])
    {
        return "git_state_or_conflict";
    }
    if has_python_tb {
        return "python_runtime_or_import_error";
    }
    if has(&[
        "sqlite",
        "database is locked",
        "operationalerror",
        "postgres",
        "duckdb",
        "no such table",
        "no such column",
    ]) {
        return "database_or_sql_error";
    }
    if matches!(prog, "ssh" | "scp" | "rsync" | "curl" | "wget")
        || has(&[
            "ssh:",
            "exit code 255",
            "econnrefused",
            "eaddrinuse",
            "enotfound",
            "could not resolve host",
            "connection refused",
            "connection reset",
            "connection closed",
            "http error",
            "ssl",
            "tls",
            "curl:",
        ])
    {
        return "ssh_network_or_remote_error";
    }
    if matches!(
        prog,
        "cargo"
            | "rustc"
            | "npm"
            | "pnpm"
            | "yarn"
            | "pip"
            | "pip3"
            | "uv"
            | "swift"
            | "make"
            | "cmake"
    ) || has(&[
        "error[e",
        "npm err!",
        "build failed",
        "compilation failed",
        "cannot find module",
        "module not found",
    ]) {
        return "build_or_dependency_error";
    }
    if markers::runs_ph(cmd)
        || ["task.py", "get_context.py", "trellis-loop"]
            .iter()
            .any(|k| cmd_low.contains(k))
        || has(&["completion-verdict"])
    {
        return "ph_or_trellis_cli_error";
    }
    if matches!(
        prog,
        "gh" | "docker"
            | "container"
            | "brew"
            | "launchctl"
            | "kubectl"
            | "terraform"
            | "wrangler"
            | "cf"
    ) {
        return "gh_or_external_cli_error";
    }
    if has(&[
        "syntax error",
        "unexpected eof",
        "unterminated",
        "parse error",
        "invalid option",
        "illegal option",
        "unrecognized arguments",
        "unknown flag",
        "usage:",
        "jq:",
        "sed:",
        "awk:",
    ]) || (matches!(prog, "sed" | "awk" | "jq") && has(&["exit code"]))
    {
        return "syntax_or_cli_usage_error";
    }
    if matches!(
        prog,
        "grep"
            | "rg"
            | "egrep"
            | "fgrep"
            | "diff"
            | "test"
            | "["
            | "pgrep"
            | "pkill"
            | "which"
            | "find"
    ) || re(&RC1, r"^\s*exit code\s+1\s*$").is_match(&low)
        || (has(&["exit code 1"]) && matches!(prog, "cat" | "ls" | "head" | "tail" | "wc" | "for"))
    {
        return "search_or_probe_no_match";
    }
    "nonzero_empty_or_other"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_case_for_every_category() {
        // the same cases as the check of the hindsight mining, one per category, in order
        let cases = [
            ("PreToolUse:Bash stopped it", "cat a"),
            ("Tool use was rejected", "cat a"),
            ("Command timed out", "cat a"),
            ("zsh: no matches found: *.q", "ls *.q"),
            ("Permission denied", "cat a"),
            ("zsh: command not found: foo", "foo"),
            ("Exit code 1", "python3 -m unittest"),
            ("fatal: bad revision", "git log x"),
            ("KeyError: 'x'", "python3 a.py"),
            ("Error: no such table: t", "duck q"),
            ("Exit code 7", "curl localhost"),
            ("Exit code 101", "cargo build"),
            ("Exit code 2", "ph status"),
            ("Exit code 4", "gh pr list"),
            ("jq: bad filter", "jq x"),
            ("Exit code 2", "grep a b"),
            ("Exit code 9", "foo"),
        ];
        let got: Vec<&str> = cases.iter().map(|(e, c)| classify(e, c)).collect();
        assert_eq!(got, CATEGORIES);
    }

    #[test]
    fn the_program_is_found_after_cd_and_assignments() {
        assert_eq!(first_program("cd /a/b && X='1 2' /usr/bin/git log"), "git");
        assert_eq!(first_program("# note\n\nset -e; grep x y"), "grep");
        assert_eq!(first_program(""), "");
    }

    #[test]
    fn context_mode_guard_requires_guard_context() {
        assert_eq!(
            classify("Use ctx_execute instead of running raw cat", "cat big.log"),
            "hook_or_guard_blocked"
        );
        assert_eq!(
            classify("context-mode hook blocked raw bash", "cat big.log"),
            "hook_or_guard_blocked"
        );
        assert_eq!(
            classify(
                "AssertionError: context-mode fixture mismatch",
                "pytest tests/test_ctx.py"
            ),
            "test_lint_or_typecheck_failure"
        );
        assert_eq!(
            classify("KeyError: 'ctx_execute'", "python3 script.py"),
            "python_runtime_or_import_error"
        );
    }

    #[test]
    fn test_and_python_failures_not_hijacked_by_bare_timeout_or_interrupt() {
        assert_eq!(
            classify(
                "FAILED tests/test_net.py::test_timeout_cancelled - AssertionError: killed worker",
                "pytest tests/test_net.py"
            ),
            "test_lint_or_typecheck_failure"
        );
        assert_eq!(
            classify(
                "Traceback (most recent call last):\n  File \"a.py\", line 1\nValueError: request timeout was interrupted",
                "python3 a.py"
            ),
            "python_runtime_or_import_error"
        );
        // Strong signals still take precedence even on test commands.
        assert_eq!(
            classify("Command exited with code 124\npytest timed out", "pytest"),
            "timeout_or_killed"
        );
        assert_eq!(
            classify("KeyboardInterrupt\npytest", "pytest"),
            "user_rejected_or_interrupt"
        );
        assert_eq!(
            classify("Operation cancelled", "some_tool"),
            "user_rejected_or_interrupt"
        );
        assert_eq!(
            classify("Process timeout", "some_tool"),
            "timeout_or_killed"
        );
    }
}
