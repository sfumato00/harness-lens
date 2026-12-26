//! Normalized, OTel-shaped records. No prompt or tool content is ever held here:
//! only ids, names, lengths, timestamps, usage and structural markers.

/// Token classes, OTel GenAI style. `total_input = input + cache_read + cache_write`, where
/// `cache_write = cache_write_5m + cache_write_1h + cache_write_unknown`.
/// `cache_write_unknown` holds cache writes whose TTL the transcript does not reveal (the
/// remainder when per-iteration TTL splits do not add up to the request total).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tokens {
    pub input: i64,
    pub cache_read: i64,
    pub cache_write_5m: i64,
    pub cache_write_1h: i64,
    pub cache_write_unknown: i64,
    pub output: i64,
}

impl Tokens {
    pub fn cache_write(&self) -> i64 {
        self.cache_write_5m + self.cache_write_1h + self.cache_write_unknown
    }
    pub fn total_input(&self) -> i64 {
        self.input + self.cache_read + self.cache_write()
    }
    pub fn add(&mut self, o: &Tokens) {
        self.input += o.input;
        self.cache_read += o.cache_read;
        self.cache_write_5m += o.cache_write_5m;
        self.cache_write_1h += o.cache_write_1h;
        self.cache_write_unknown += o.cache_write_unknown;
        self.output += o.output;
    }
}

/// A server-side sub-inference reported in `usage.iterations` with a type other than
/// `message` (e.g. `advisor_message`). Its tokens are NOT part of the request's usage nor
/// of OTel `api_request`, but are real spend.
#[derive(Debug, Clone, Default)]
pub struct ServerIteration {
    pub request_key: String,
    pub idx: i64,
    pub kind: String,
    pub model: Option<String>,
    pub tokens: Tokens,
}

#[derive(Debug, Clone, Default)]
pub struct Session {
    pub session_id: String,
    pub harness: String,
    pub cli_version: Option<String>,
    pub cwd: Option<String>,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    pub source_path: String,
    /// context compactions in the session's files (Claude Code `compact_boundary` lines)
    pub compactions: i64,
    /// `full` | `partial` | `unmetered` (None treated as `full` for legacy rows)
    pub token_coverage: Option<String>,
}

/// One context compaction event with a stable ID and timestamp, for cross-session deduplication
/// and time-windowed summary reporting.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompactionEvent {
    pub event_id: String,
    pub session_id: String,
    pub harness: String,
    pub ts: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Agent {
    pub agent_id: String,
    pub session_id: String,
    pub parent_agent_id: Option<String>,
    /// orchestrator | implement | check | research | <agent_type>
    pub role: String,
    pub agent_type: Option<String>,
    pub tool_use_id: Option<String>,
    pub resolved_model: Option<String>,
    pub spawn_depth: i64,
}

/// One LLM request as seen in a transcript (content-block lines merged on `message.id`).
#[derive(Debug, Clone, Default)]
pub struct CcRequest {
    pub request_key: String,
    pub request_id: Option<String>,
    pub session_id: String,
    pub agent_id: String,
    /// line index (0-based) of the first line of this request in its file
    pub seq: i64,
    pub ts: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub tokens: Tokens,
    /// usage.cache_creation was absent; all cache writes were counted as 5m
    pub ttl_unknown: bool,
    /// number of transcript lines merged into this request
    pub lines: i64,
    /// provider id as the harness recorded it on the request (dsh); None for Claude Code,
    /// whose transcript does not name the provider
    pub provider: Option<String>,
    /// reasoning tokens, a subset of `tokens.output` (never added to totals or priced
    /// separately); None when the harness does not report them
    pub reasoning: Option<i64>,
    /// dsh billed-call kind: `message` (settled attempt), `attempt` (failed/retried attempt),
    /// `compaction` (compaction summary call); None for Claude Code
    pub kind: Option<String>,
    /// dsh: set when the call was read from a lower log generation because the highest
    /// generation does not contain it (see `ingest_warnings`); None otherwise
    pub source_generation: Option<i64>,
}

/// A problem found while ingesting a session that does not stop the ingest (counts only).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IngestWarning {
    pub session_id: String,
    pub kind: String,
    pub detail: String,
}

/// dsh usage exactly as logged (`TokenUsage`), kept so that the token classes can be
/// recomputed under either reading of `inputTokens` (see `DshInputSemantics`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DshUsageRaw {
    pub request_key: String,
    pub session_id: String,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_write_tokens: Option<i64>,
    pub reasoning_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
}

/// How dsh's `inputTokens` relates to `cacheReadTokens`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DshInputSemantics {
    /// `inputTokens` is uncached input only (dsh-llm `TokenUsage` contract: "Counts are
    /// DISJOINT"; the DeepSeek adapter subtracts cache hits from `prompt_tokens`). Default.
    #[default]
    Disjoint,
    /// `inputTokens` includes cache reads (the alternative reading, kept for the live
    /// check). A row whose cache reads exceed its input contradicts it.
    Inclusive,
}

impl DshInputSemantics {
    pub fn as_str(&self) -> &'static str {
        match self {
            DshInputSemantics::Disjoint => "disjoint",
            DshInputSemantics::Inclusive => "inclusive",
        }
    }
    pub fn parse(s: &str) -> Option<DshInputSemantics> {
        match s {
            "disjoint" => Some(DshInputSemantics::Disjoint),
            "inclusive" => Some(DshInputSemantics::Inclusive),
            _ => None,
        }
    }
}

impl DshUsageRaw {
    /// Token classes under one reading of `inputTokens`, and whether the row contradicts
    /// that reading (inclusive with cache reads above input: input is clamped to 0).
    /// dsh reports cache writes without a TTL, so they are `cache_write_unknown`.
    pub fn tokens(&self, sem: DshInputSemantics) -> (Tokens, bool) {
        let g = |x: Option<i64>| x.unwrap_or(0);
        let (i, c) = (g(self.input_tokens), g(self.cache_read_tokens));
        let (input, contradiction) = match sem {
            DshInputSemantics::Disjoint => (i, false),
            DshInputSemantics::Inclusive => ((i - c).max(0), c > i),
        };
        (
            Tokens {
                input,
                cache_read: c,
                cache_write_5m: 0,
                cache_write_1h: 0,
                cache_write_unknown: g(self.cache_write_tokens),
                output: g(self.output_tokens),
            },
            contradiction,
        )
    }
}

/// Session-level facts of one dsh session log (no content).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DshSession {
    pub session_id: String,
    /// log file actually read (the highest canonical generation)
    pub file: String,
    pub format_version: Option<i64>,
    /// every generation file present in the session dir, comma-joined
    pub generations: String,
    pub agent_preset: Option<String>,
    pub delegation_depth: i64,
    pub parent_session: Option<String>,
    pub input_semantics: String,
    /// rows that contradict `input_semantics` (only possible for `inclusive`)
    pub semantics_contradictions: i64,
    /// billed calls the log records without usage: failed attempts, title, web search
    pub unmetered_failed_attempts: i64,
    pub unmetered_title_calls: i64,
    pub unmetered_web_search_calls: i64,
    /// agent-loop steps (`step/end` records; dsh-session-stats counts steps the same way)
    pub steps: i64,
    pub bad_lines: i64,
}

/// One LLM request as seen by OTel (`api_request` event and/or `claude_code.llm_request` span).
#[derive(Debug, Clone, Default)]
pub struct OtelRequest {
    pub request_id: String,
    pub session_id: Option<String>,
    pub agent_id: Option<String>,
    pub parent_agent_id: Option<String>,
    pub ts: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub query_source: Option<String>,
    pub input: Option<i64>,
    pub cache_read: Option<i64>,
    pub cache_creation: Option<i64>,
    pub output: Option<i64>,
    pub duration_ms: Option<i64>,
    pub cost_usd: Option<f64>,
    pub has_event: bool,
    pub has_span: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ToolCall {
    pub tool_use_id: String,
    pub session_id: String,
    pub agent_id: String,
    pub request_key: String,
    pub ts_start: Option<String>,
    pub ts_end: Option<String>,
    pub name: String,
    /// ok | error | pending
    pub status: String,
    pub input_chars: i64,
    pub result_chars: Option<i64>,
    pub subagent_type: Option<String>,
    /// why a Claude Code call failed: one of `friction::CATEGORIES`, never the error text
    pub error_category: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Hook {
    pub session_id: String,
    pub agent_id: String,
    pub seq: i64,
    pub ts: Option<String>,
    /// attachment type, e.g. hook_success, hook_additional_context, hook_non_blocking_error
    pub kind: String,
    pub hook_event: Option<String>,
    pub hook_name: Option<String>,
    pub exit_code: Option<i64>,
    pub duration_ms: Option<i64>,
    /// length of injected context / stdout, never the text
    pub output_chars: i64,
}

/// Structural evidence for Trellis attribution, extracted from a transcript line.
/// `value` holds only names, ids, status words and step numbers (never free text).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Marker {
    pub session_id: String,
    pub agent_id: String,
    pub seq: i64,
    /// sub-index for several markers on one line
    pub sub: i64,
    pub ts: Option<String>,
    /// turn | state | task_cmd | step | skill | dispatch | notification | continue_task
    pub kind: String,
    pub value: String,
    /// tool_use_id for dispatch markers, agent/task id for notifications
    pub ref_id: Option<String>,
}

/// An id seen in more than one transcript file (e.g. history copied into a resumed or
/// forked session). The first copy is kept; every later copy is dropped and recorded here.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Duplicate {
    /// session whose copy was dropped
    pub session_id: String,
    /// request | tool_call | agent | session
    pub kind: String,
    pub key: String,
    /// where the kept copy lives: `session:<id>` or `agent:<id>`
    pub kept_in: String,
}

#[derive(Debug, Clone, Default)]
pub struct TrellisTask {
    pub task_id: String,
    pub repo: Option<String>,
    pub title_chars: i64,
    pub status: Option<String>,
    pub parent: Option<String>,
    pub created_at: Option<String>,
    pub completed_at: Option<String>,
    pub archived: bool,
    pub ac_checked: i64,
    pub ac_total: i64,
}

#[derive(Debug, Clone, Default)]
pub struct Attribution {
    pub request_key: String,
    pub session_id: String,
    pub agent_id: String,
    pub task_id: Option<String>,
    /// planning | implement | check | rework | finish | orchestration | unattributed
    pub phase: String,
    pub role: String,
    /// which evidence decided it, or `none`
    pub evidence: String,
    /// why it is unattributed (None when attributed)
    pub reason: Option<String>,
}

pub const PHASES: [&str; 7] = [
    "planning",
    "implement",
    "check",
    "rework",
    "finish",
    "orchestration",
    "unattributed",
];

pub fn role_for_agent_type(agent_type: &str) -> String {
    match agent_type {
        "trellis-implement" | "ph-implement" => "implement".into(),
        "trellis-check" | "ph-check" | "ph-review" => "check".into(),
        "trellis-research" | "ph-research" => "research".into(),
        other => other.to_string(),
    }
}
