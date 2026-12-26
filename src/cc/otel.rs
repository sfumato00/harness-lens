//! OTLP/HTTP-JSON receiver (`hl collect serve`) and OTel ingest (`hl ingest otel`).
//!
//! The receiver binds 127.0.0.1 only and appends each request body as one NDJSON line to
//! `<out>/v1_logs.ndjson` / `<out>/v1_traces.ndjson`. Identity attributes (`user.*`,
//! `organization.id`) and prompt/tool content attributes are dropped before anything is
//! written, and dropped again on ingest.

use crate::model::OtelRequest;
use anyhow::{Context, Result};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Attribute keys never written or stored.
pub fn is_private_key(k: &str) -> bool {
    k.starts_with("user.")
        // OTel GenAI content attributes (message bodies, instructions, tool arguments/results)
        || k.starts_with("gen_ai.prompt")
        || k.starts_with("gen_ai.completion")
        || k.starts_with("gen_ai.input.")
        || k.starts_with("gen_ai.output.")
        || matches!(
            k,
            "gen_ai.system_instructions"
                | "gen_ai.tool.call.arguments"
                | "gen_ai.tool.call.result"
                | "gen_ai.tool.definitions"
        )
        || matches!(
            k,
            "organization.id"
                | "prompt"
                | "prompt_text"
                | "user_prompt"
                | "tool_input"
                | "tool_parameters"
                | "tool_output"
                | "tool_result"
                | "tool_content"
                | "response"
                | "completion"
        )
}

/// Remove private attributes from every `attributes` array in an OTLP JSON document.
pub fn strip_private(v: &mut Value) {
    match v {
        Value::Object(o) => {
            if let Some(Value::Array(attrs)) = o.get_mut("attributes") {
                attrs.retain(|a| {
                    a.get("key")
                        .and_then(|k| k.as_str())
                        .is_none_or(|k| !is_private_key(k))
                });
            }
            for (_, x) in o.iter_mut() {
                strip_private(x);
            }
        }
        Value::Array(a) => a.iter_mut().for_each(strip_private),
        _ => {}
    }
}

/// OTLP AnyValue -> plain JSON. `intValue` may arrive as a string.
pub fn any_value(v: &Value) -> Value {
    if let Some(s) = v.get("stringValue") {
        return s.clone();
    }
    if let Some(i) = v.get("intValue") {
        return match i {
            Value::String(s) => s.parse::<i64>().map(Value::from).unwrap_or(Value::Null),
            other => other.clone(),
        };
    }
    if let Some(d) = v.get("doubleValue") {
        return d.clone();
    }
    if let Some(b) = v.get("boolValue") {
        return b.clone();
    }
    if let Some(a) = v.get("arrayValue") {
        let vals = a
            .get("values")
            .and_then(|x| x.as_array())
            .cloned()
            .unwrap_or_default();
        return Value::Array(vals.iter().map(any_value).collect());
    }
    Value::Null
}

pub fn attrs(list: Option<&Value>) -> BTreeMap<String, Value> {
    let mut m = BTreeMap::new();
    for a in list.and_then(|x| x.as_array()).into_iter().flatten() {
        if let (Some(k), Some(v)) = (a.get("key").and_then(|k| k.as_str()), a.get("value")) {
            if !is_private_key(k) {
                m.insert(k.to_string(), any_value(v));
            }
        }
    }
    m
}

fn get_s(m: &BTreeMap<String, Value>, k: &str) -> Option<String> {
    m.get(k).and_then(|v| match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    })
}

fn get_i(m: &BTreeMap<String, Value>, k: &str) -> Option<i64> {
    m.get(k).and_then(|v| match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.parse().ok(),
        _ => None,
    })
}

fn get_f(m: &BTreeMap<String, Value>, k: &str) -> Option<f64> {
    m.get(k).and_then(|v| match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    })
}

fn nanos_to_ts(n: &Value) -> Option<String> {
    let n: i64 = match n {
        Value::String(s) => s.parse().ok()?,
        Value::Number(x) => x.as_i64()?,
        _ => return None,
    };
    Some(crate::util::format_ts_ms(n / 1_000_000))
}

fn request_from(m: &BTreeMap<String, Value>, ts: Option<String>) -> Option<OtelRequest> {
    let rid = get_s(m, "request_id")?;
    Some(OtelRequest {
        request_id: rid,
        session_id: get_s(m, "session.id"),
        agent_id: get_s(m, "agent_id"),
        parent_agent_id: get_s(m, "parent_agent_id"),
        ts: get_s(m, "event.timestamp").or(ts),
        model: get_s(m, "model").or_else(|| get_s(m, "gen_ai.request.model")),
        effort: get_s(m, "effort"),
        query_source: get_s(m, "query_source").or_else(|| get_s(m, "query_source_safe")),
        input: get_i(m, "input_tokens"),
        cache_read: get_i(m, "cache_read_tokens"),
        cache_creation: get_i(m, "cache_creation_tokens"),
        output: get_i(m, "output_tokens"),
        duration_ms: get_i(m, "duration_ms"),
        cost_usd: get_f(m, "cost_usd"),
        has_event: false,
        has_span: false,
    })
}

/// Fill blanks of `a` from `b`.
fn merge(a: &mut OtelRequest, b: OtelRequest) {
    macro_rules! fill {
        ($($f:ident),*) => { $( if a.$f.is_none() { a.$f = b.$f; } )* };
    }
    fill!(
        session_id,
        agent_id,
        parent_agent_id,
        ts,
        model,
        effort,
        query_source,
        input,
        cache_read,
        cache_creation,
        output,
        duration_ms,
        cost_usd
    );
    a.has_event |= b.has_event;
    a.has_span |= b.has_span;
}

#[derive(Default)]
pub struct OtelData {
    pub requests: BTreeMap<String, OtelRequest>,
    /// session.id -> environment evidence (allow-listed attributes only)
    pub env: BTreeMap<String, SessionEnv>,
    /// lines that are not UTF-8 or not JSON (skipped, counted)
    pub bad_lines: i64,
}

/// Environment events per session. Each entry is the allow-listed attribute set (canonical
/// JSON) with the number of times it was seen.
#[derive(Default)]
pub struct SessionEnv {
    pub cli_version: BTreeSet<String>,
    /// allow-listed resource attributes (`service.name`, `bench.*`) -> values seen
    pub resource: BTreeMap<String, BTreeSet<String>>,
    /// log event name -> count (evidence that the exporter ran, and what it sent)
    pub events: BTreeMap<String, i64>,
    /// span name -> count
    pub spans: BTreeMap<String, i64>,
    pub plugins_loaded: BTreeMap<String, i64>,
    pub hooks_registered: BTreeMap<String, i64>,
    pub mcp_connections: BTreeMap<String, i64>,
    /// `api_request` events / `llm_request` spans without `request_id`: not joinable to the
    /// transcript (Claude Code against a non-Anthropic endpoint, e.g. DeepSeek's, gets no
    /// request id). Counted, never dropped silently.
    pub no_request_id_events: i64,
    pub no_request_id_spans: i64,
}

const PLUGIN_KEYS: [&str; 10] = [
    "plugin_id_hash",
    "plugin.name",
    "plugin.scope",
    "enabled_via",
    "has_hooks",
    "has_mcp",
    "skill_path_count",
    "command_path_count",
    "agent_path_count",
    "marketplace.name",
];
const HOOK_KEYS: [&str; 4] = ["hook_event", "hook_type", "hook_source", "plugin_id_hash"];
const MCP_KEYS: [&str; 5] = [
    "status",
    "transport_type",
    "server_scope",
    "is_plugin",
    "plugin_id_hash",
];

/// Resource attributes kept per session. `OTEL_RESOURCE_ATTRIBUTES` can carry identity, so
/// only these keys are kept: the service name and the bench run labels.
fn is_kept_resource_key(k: &str) -> bool {
    k == "service.name" || k.starts_with("bench.")
}

fn pick(m: &BTreeMap<String, Value>, keys: &[&str]) -> String {
    let mut o = Map::new();
    for k in keys {
        if let Some(v) = m.get(*k) {
            o.insert((*k).to_string(), v.clone());
        }
    }
    Value::Object(o).to_string()
}

impl OtelData {
    fn add(&mut self, r: OtelRequest) {
        match self.requests.get_mut(&r.request_id) {
            Some(existing) => {
                // event values win over span values: merge the lower-priority one into the other
                if r.has_event && !existing.has_event {
                    let old = std::mem::take(existing);
                    *existing = r;
                    merge(existing, old);
                } else {
                    merge(existing, r);
                }
            }
            None => {
                self.requests.insert(r.request_id.clone(), r);
            }
        }
    }

    fn note_resource(&mut self, sid: &str, res: &BTreeMap<String, Value>) {
        let e = self.env.entry(sid.to_string()).or_default();
        if let Some(v) = get_s(res, "service.version") {
            e.cli_version.insert(v);
        }
        for (k, _) in res.iter().filter(|(k, _)| is_kept_resource_key(k)) {
            if let Some(v) = get_s(res, k) {
                e.resource.entry(k.clone()).or_default().insert(v);
            }
        }
    }

    pub fn add_document(&mut self, doc: &Value) {
        for rl in doc
            .get("resourceLogs")
            .and_then(|x| x.as_array())
            .into_iter()
            .flatten()
        {
            let res = attrs(rl.pointer("/resource/attributes"));
            for sl in rl
                .get("scopeLogs")
                .and_then(|x| x.as_array())
                .into_iter()
                .flatten()
            {
                for rec in sl
                    .get("logRecords")
                    .and_then(|x| x.as_array())
                    .into_iter()
                    .flatten()
                {
                    let a = attrs(rec.get("attributes"));
                    let ts = rec.get("timeUnixNano").and_then(nanos_to_ts);
                    let name = get_s(&a, "event.name").unwrap_or_default();
                    let sid = get_s(&a, "session.id");
                    if let Some(sid) = &sid {
                        self.note_resource(sid, &res);
                        *self
                            .env
                            .entry(sid.clone())
                            .or_default()
                            .events
                            .entry(name.clone())
                            .or_default() += 1;
                    }
                    match name.as_str() {
                        "api_request" => match request_from(&a, ts) {
                            Some(mut r) => {
                                r.has_event = true;
                                self.add(r);
                            }
                            None => {
                                self.env
                                    .entry(sid.clone().unwrap_or_default())
                                    .or_default()
                                    .no_request_id_events += 1
                            }
                        },
                        "plugin_loaded" | "hook_registered" | "mcp_server_connection" => {
                            if let Some(sid) = sid {
                                let e = self.env.entry(sid).or_default();
                                match name.as_str() {
                                    "plugin_loaded" => {
                                        *e.plugins_loaded
                                            .entry(pick(&a, &PLUGIN_KEYS))
                                            .or_default() += 1
                                    }
                                    "hook_registered" => {
                                        *e.hooks_registered
                                            .entry(pick(&a, &HOOK_KEYS))
                                            .or_default() += 1
                                    }
                                    _ => {
                                        *e.mcp_connections
                                            .entry(pick(&a, &MCP_KEYS))
                                            .or_default() += 1
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        for rs in doc
            .get("resourceSpans")
            .and_then(|x| x.as_array())
            .into_iter()
            .flatten()
        {
            let res = attrs(rs.pointer("/resource/attributes"));
            for ss in rs
                .get("scopeSpans")
                .and_then(|x| x.as_array())
                .into_iter()
                .flatten()
            {
                for sp in ss
                    .get("spans")
                    .and_then(|x| x.as_array())
                    .into_iter()
                    .flatten()
                {
                    let a = attrs(sp.get("attributes"));
                    let name = sp.get("name").and_then(|n| n.as_str()).unwrap_or("");
                    if let Some(sid) = get_s(&a, "session.id") {
                        self.note_resource(&sid, &res);
                        *self
                            .env
                            .entry(sid)
                            .or_default()
                            .spans
                            .entry(name.to_string())
                            .or_default() += 1;
                    }
                    if name != "claude_code.llm_request" {
                        continue;
                    }
                    let ts = sp.get("startTimeUnixNano").and_then(nanos_to_ts);
                    match request_from(&a, ts) {
                        Some(mut r) => {
                            r.has_span = true;
                            // span duration is the client-side span, prefer event duration
                            self.add(r);
                        }
                        None => {
                            self.env
                                .entry(get_s(&a, "session.id").unwrap_or_default())
                                .or_default()
                                .no_request_id_spans += 1
                        }
                    }
                }
            }
        }
    }

    pub fn env_json(&self) -> Vec<(String, String)> {
        self.env
            .iter()
            .map(|(sid, e)| {
                let parse = |s: &BTreeMap<String, i64>| -> Vec<Value> {
                    s.iter()
                        .filter_map(|(x, n)| {
                            let mut v: Value = serde_json::from_str(x).ok()?;
                            v["count"] = json!(n);
                            Some(v)
                        })
                        .collect()
                };
                let v = json!({
                    "cli_version": e.cli_version.iter().collect::<Vec<_>>(),
                    "resource": e.resource,
                    "events": e.events,
                    "spans": e.spans,
                    "plugins_loaded": parse(&e.plugins_loaded),
                    "hooks_registered": parse(&e.hooks_registered),
                    "mcp_connections": parse(&e.mcp_connections),
                    "no_request_id": {"events": e.no_request_id_events, "spans": e.no_request_id_spans},
                });
                (sid.clone(), v.to_string())
            })
            .collect()
    }
}

/// Read every `*.ndjson` file in `dir` (OTLP JSON documents, one per line).
impl OtelData {
    /// (api_request events, llm_request spans) without a `request_id`, over all sessions.
    pub fn no_request_id(&self) -> (i64, i64) {
        self.env.values().fold((0, 0), |(e, s), x| {
            (e + x.no_request_id_events, s + x.no_request_id_spans)
        })
    }
}

pub fn read_dir(dir: &Path) -> Result<OtelData> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .with_context(|| format!("read {}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("ndjson"))
        .collect();
    files.sort();
    let mut data = OtelData::default();
    for f in files {
        let file = fs::File::open(&f).with_context(|| format!("open {}", f.display()))?;
        for raw in BufReader::new(file).split(b'\n') {
            let raw = raw.with_context(|| format!("read {}", f.display()))?;
            let Ok(line) = std::str::from_utf8(&raw) else {
                data.bad_lines += 1;
                continue;
            };
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(line) {
                Ok(mut doc) => {
                    strip_private(&mut doc);
                    data.add_document(&doc);
                }
                Err(_) => data.bad_lines += 1,
            }
        }
    }
    Ok(data)
}

// ---------------------------------------------------------------------------------------
// Receiver

struct Sink {
    dir: PathBuf,
    lock: Mutex<()>,
}

impl Sink {
    fn append(&self, file: &str, line: &str) -> std::io::Result<()> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join(file))?;
        f.write_all(line.as_bytes())?;
        f.write_all(b"\n")
    }
}

/// Validate, strip and compact one OTLP JSON body into an NDJSON line.
pub fn body_to_line(body: &[u8]) -> Result<String> {
    let mut v: Value = serde_json::from_slice(body).context("body is not OTLP JSON")?;
    strip_private(&mut v);
    Ok(v.to_string())
}

async fn handle(
    sink: Arc<Sink>,
    file: Option<&'static str>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> (axum::http::StatusCode, &'static str) {
    use axum::http::StatusCode;
    if headers
        .get("content-encoding")
        .is_some_and(|v| v != "identity")
    {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "compression not supported; unset OTEL_EXPORTER_OTLP_COMPRESSION",
        );
    }
    if headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.contains("protobuf"))
    {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "use OTEL_EXPORTER_OTLP_PROTOCOL=http/json",
        );
    }
    let Some(file) = file else {
        return (StatusCode::OK, "{}"); // metrics: accepted and ignored in M1
    };
    match body_to_line(&body) {
        Ok(line) => match sink.append(file, &line) {
            Ok(()) => (StatusCode::OK, "{}"),
            Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "write failed"),
        },
        Err(_) => (StatusCode::BAD_REQUEST, "invalid OTLP JSON"),
    }
}

pub fn router(out: PathBuf) -> axum::Router {
    use axum::routing::post;
    let sink = Arc::new(Sink {
        dir: out,
        lock: Mutex::new(()),
    });
    let (s1, s2, s3) = (sink.clone(), sink.clone(), sink);
    axum::Router::new()
        .route(
            "/v1/logs",
            post(move |h, b| handle(s1, Some("v1_logs.ndjson"), h, b)),
        )
        .route(
            "/v1/traces",
            post(move |h, b| handle(s2, Some("v1_traces.ndjson"), h, b)),
        )
        .route("/v1/metrics", post(move |h, b| handle(s3, None, h, b)))
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024))
}

pub async fn serve_on(listener: tokio::net::TcpListener, out: PathBuf) -> Result<()> {
    fs::create_dir_all(&out)?;
    axum::serve(listener, router(out)).await?;
    Ok(())
}

/// Blocking entry point for `hl collect serve`. Binds 127.0.0.1 only.
pub fn serve(port: u16, out: PathBuf) -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async move {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
        eprintln!(
            "hl collect serve: listening on http://{} , writing {}",
            listener.local_addr()?,
            out.display()
        );
        tokio::select! {
            r = serve_on(listener, out) => r,
            _ = tokio::signal::ctrl_c() => Ok(()),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_identity_and_prompt_attributes() {
        let body = br#"{"resourceLogs":[{"resource":{"attributes":[{"key":"service.version","value":{"stringValue":"2.1.290"}}]},
          "scopeLogs":[{"logRecords":[{"attributes":[
            {"key":"user.email","value":{"stringValue":"someone@example.invalid"}},
            {"key":"user.account_uuid","value":{"stringValue":"u"}},
            {"key":"organization.id","value":{"stringValue":"o"}},
            {"key":"prompt","value":{"stringValue":"secret prompt"}},
            {"key":"prompt_length","value":{"intValue":"13"}},
            {"key":"event.name","value":{"stringValue":"user_prompt"}}]}]}]}]}"#;
        let line = body_to_line(body).unwrap();
        for bad in [
            "user.email",
            "someone@example.invalid",
            "organization.id",
            "account_uuid",
            "secret prompt",
            "\"prompt\"",
        ] {
            assert!(!line.contains(bad), "{bad} leaked: {line}");
        }
        assert!(line.contains("prompt_length") && line.contains("2.1.290"));
        assert!(body_to_line(b"not json").is_err());
    }

    #[test]
    fn denylist_drops_only_identity_and_content_keys_of_the_live_capture() {
        // every attribute key Claude Code 2.1.290 sent in the live run (logs + traces)
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/live/otel");
        let mut keys = BTreeSet::new();
        fn walk(v: &Value, keys: &mut BTreeSet<String>) {
            match v {
                Value::Object(o) => {
                    for a in o
                        .get("attributes")
                        .and_then(|x| x.as_array())
                        .into_iter()
                        .flatten()
                    {
                        if let Some(k) = a.get("key").and_then(|k| k.as_str()) {
                            keys.insert(k.to_string());
                        }
                    }
                    o.values().for_each(|x| walk(x, keys));
                }
                Value::Array(a) => a.iter().for_each(|x| walk(x, keys)),
                _ => {}
            }
        }
        for f in ["v1_logs.ndjson", "v1_traces.ndjson"] {
            for l in fs::read_to_string(dir.join(f)).unwrap().lines() {
                walk(&serde_json::from_str(l).unwrap(), &mut keys);
            }
        }
        let dropped: Vec<&String> = keys.iter().filter(|k| is_private_key(k)).collect();
        assert_eq!(
            dropped,
            [
                "organization.id",
                "prompt",
                "prompt_text",
                "response",
                "user.account_id",
                "user.account_uuid",
                "user.email",
                "user.id",
                "user_prompt"
            ]
        );
        // the keys hl reads survive
        for k in [
            "request_id",
            "session.id",
            "input_tokens",
            "cache_creation_tokens",
            "gen_ai.request.model",
            "gen_ai.response.id",
            "effort",
            "query_source",
        ] {
            assert!(keys.contains(k) && !is_private_key(k), "{k}");
        }
        for k in [
            "gen_ai.input.messages",
            "gen_ai.output.messages",
            "gen_ai.prompt.0.content",
            "gen_ai.system_instructions",
            "gen_ai.tool.call.arguments",
        ] {
            assert!(is_private_key(k), "{k}");
        }
    }

    #[test]
    fn any_value_handles_string_ints() {
        assert_eq!(any_value(&json!({"intValue":"42"})), json!(42));
        assert_eq!(any_value(&json!({"intValue":7})), json!(7));
        assert_eq!(any_value(&json!({"boolValue":true})), json!(true));
        assert_eq!(
            any_value(&json!({"arrayValue":{"values":[{"stringValue":"a"}]}})),
            json!(["a"])
        );
    }

    #[test]
    fn read_dir_counts_bad_lines_and_strips_raw_identity() {
        // a raw NDJSON written by another collector (not the receiver) still loses identity
        let dir = tempfile::tempdir().unwrap();
        let good = r#"{"resourceLogs":[{"scopeLogs":[{"logRecords":[{"attributes":[
            {"key":"event.name","value":{"stringValue":"api_request"}},
            {"key":"request_id","value":{"stringValue":"req_1"}},
            {"key":"user.email","value":{"stringValue":"someone@example.invalid"}},
            {"key":"input_tokens","value":{"intValue":"3"}}]}]}]}]}"#
            .replace('\n', "");
        let mut body = Vec::new();
        body.extend_from_slice(good.as_bytes());
        body.extend_from_slice(b"\n{\"resourceLogs\":[\n\xff\xfe\n\n{\"resourceLogs\":7}\n");
        fs::write(dir.path().join("x.ndjson"), body).unwrap();
        let d = read_dir(dir.path()).unwrap();
        assert_eq!(d.bad_lines, 2);
        assert_eq!(d.requests.len(), 1);
        assert_eq!(d.requests["req_1"].input, Some(3));
    }

    #[test]
    fn requests_without_request_id_are_counted_not_dropped() {
        // live 2026-10-06: Claude Code 2.1.291 against DeepSeek's Anthropic endpoint emits
        // api_request events and llm_request spans with no request_id (attribute set as captured)
        let dir = tempfile::tempdir().unwrap();
        let ev = r#"{"resourceLogs":[{"scopeLogs":[{"logRecords":[{"attributes":[
            {"key":"event.name","value":{"stringValue":"api_request"}},
            {"key":"session.id","value":{"stringValue":"s1"}},
            {"key":"model","value":{"stringValue":"deepseek-flash"}},
            {"key":"input_tokens","value":{"intValue":"226"}},
            {"key":"cache_read_tokens","value":{"intValue":"17792"}},
            {"key":"cache_creation_tokens","value":{"intValue":"0"}},
            {"key":"output_tokens","value":{"intValue":"2"}}]}]}]}]}"#
            .replace('\n', "");
        let sp = r#"{"resourceSpans":[{"scopeSpans":[{"spans":[{"name":"claude_code.llm_request","attributes":[
            {"key":"session.id","value":{"stringValue":"s1"}},
            {"key":"model","value":{"stringValue":"deepseek-flash"}}]}]}]}]}"#
            .replace('\n', "");
        fs::write(dir.path().join("x.ndjson"), format!("{ev}\n{sp}\n")).unwrap();
        let d = read_dir(dir.path()).unwrap();
        assert!(d.requests.is_empty());
        assert_eq!(d.no_request_id(), (1, 1));
        let env = d.env_json();
        let v: Value = serde_json::from_str(&env[0].1).unwrap();
        assert_eq!(v["no_request_id"], json!({"events": 1, "spans": 1}));
    }

    #[tokio::test]
    async fn receiver_appends_stripped_ndjson() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().to_path_buf();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(serve_on(listener, out.clone()));
        let body = r#"{"resourceSpans":[{"scopeSpans":[{"spans":[{"name":"claude_code.llm_request","attributes":[{"key":"user.id","value":{"stringValue":"pii"}},{"key":"request_id","value":{"stringValue":"req_1"}}]}]}]}]}"#;
        for path in ["/v1/traces", "/v1/metrics"] {
            let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
            let req = format!(
                "POST {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            s.write_all(req.as_bytes()).await.unwrap();
            let mut resp = String::new();
            s.read_to_string(&mut resp).await.unwrap();
            assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        }
        server.abort();
        let written = fs::read_to_string(out.join("v1_traces.ndjson")).unwrap();
        assert_eq!(written.lines().count(), 1);
        assert!(
            written.contains("req_1") && !written.contains("user.id") && !written.contains("pii")
        );
        assert!(!out.join("v1_metrics.ndjson").exists());
    }
}
