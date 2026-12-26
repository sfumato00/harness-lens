//! Records the git commit hl is built from as `HL_COMMIT` (shown on `hl report html` pages).
//! Order: `$HL_GIT_COMMIT`, then a `.hl-commit` file next to Cargo.toml (for builds from a
//! `git archive` export; agent-harness-bench reads the same file), then `git rev-parse` when
//! this directory is the top of a git checkout, else `unknown`. The build never needs git.

use std::path::Path;
use std::process::Command;

fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".into());
    let root = Path::new(&dir);
    println!("cargo:rerun-if-env-changed=HL_GIT_COMMIT");
    if root.join(".hl-commit").exists() {
        println!("cargo:rerun-if-changed=.hl-commit");
    }
    let git = root.join(".git");
    if git.is_dir() {
        // only paths that exist: a missing one would rerun this script on every build
        for p in [".git/HEAD", ".git/refs/heads", ".git/packed-refs"] {
            if root.join(p).exists() {
                println!("cargo:rerun-if-changed={p}");
            }
        }
    }
    let clean = |s: &str| {
        let s = s.trim();
        (!s.is_empty()
            && s.len() <= 64
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.+".contains(c)))
        .then(|| s.to_string())
    };
    let commit = std::env::var("HL_GIT_COMMIT")
        .ok()
        .and_then(|s| clean(&s))
        .or_else(|| {
            std::fs::read_to_string(root.join(".hl-commit"))
                .ok()
                .and_then(|s| clean(&s))
        })
        .or_else(|| {
            // only this checkout's own commit, never that of an enclosing repository
            if !git.exists() {
                return None;
            }
            let out = Command::new("git")
                .args(["-C", &dir, "rev-parse", "--short=7", "HEAD"])
                .output()
                .ok()?;
            out.status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).to_string())
                .and_then(|s| clean(&s))
        })
        .unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=HL_COMMIT={commit}");
}
