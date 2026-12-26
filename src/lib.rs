//! harness-lens (`hl`): local-first, Trellis-aware observability for Claude Code sessions.

pub mod agy;
pub mod cc;
pub mod codex;
pub mod cursor;
pub mod dsh;
pub mod export;
pub mod html;
pub mod ingest;
pub mod manifest;
pub mod model;
pub mod price;
pub mod report;
pub mod store;
pub mod summary;
pub mod trellis;
pub mod util;

/// The git commit this hl was built from (`build.rs`: `$HL_GIT_COMMIT`, `.hl-commit`, the
/// checkout's own `git rev-parse`, else `unknown`).
pub const COMMIT: &str = env!("HL_COMMIT");

/// `hl --version`: `<version> (commit <sha>)`; agent-harness-bench parses the commit from it.
pub const VERSION_LINE: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (commit ",
    env!("HL_COMMIT"),
    ")"
);

/// `{"version", "commit"}` of this build, for JSON reports.
pub fn build_info() -> serde_json::Value {
    serde_json::json!({"version": env!("CARGO_PKG_VERSION"), "commit": COMMIT})
}
