//! `hl export otlp`: llm_requests as OTLP/JSON spans with OTel GenAI attribute names plus
//! Trellis attribution, for viewing in Phoenix/Langfuse/Jaeger. Contains no content.

use crate::model::Tokens;
use crate::price::Prices;
use crate::store::Store;
use crate::util::{parse_ts_ms, sha256_hex};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::io::{Read, Write};

fn kv(k: &str, v: Value) -> Value {
    let any = match v {
        Value::String(s) => json!({"stringValue": s}),
        Value::Number(n) if n.is_i64() => json!({"intValue": n.as_i64().unwrap().to_string()}),
        Value::Number(n) => json!({"doubleValue": n.as_f64()}),
        Value::Bool(b) => json!({"boolValue": b}),
        _ => return Value::Null,
    };
    json!({"key": k, "value": any})
}

pub fn build(store: &Store, prices: &Prices) -> Result<Value> {
    let mut st = store.conn.prepare(
        "SELECT r.request_key, r.request_id, r.session_id, r.agent_id, r.ts, COALESCE(r.model, ''), r.effort,
                r.input, r.cache_read, r.cache_write_5m, r.cache_write_1h, r.output, r.duration_ms,
                a.task_id, a.phase, a.role, r.cache_write_unknown, r.provider
         FROM llm_requests r LEFT JOIN attributions a USING (request_key)
         ORDER BY r.session_id, r.ts, r.request_key",
    )?;
    let rows = st.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, Option<String>>(6)?,
            Tokens {
                input: r.get(7)?,
                cache_read: r.get(8)?,
                cache_write_5m: r.get(9)?,
                cache_write_1h: r.get(10)?,
                cache_write_unknown: r.get(16)?,
                output: r.get(11)?,
            },
            r.get::<_, Option<i64>>(12)?,
            r.get::<_, Option<String>>(13)?,
            r.get::<_, Option<String>>(14)?,
            r.get::<_, Option<String>>(15)?,
            r.get::<_, Option<String>>(17)?,
        ))
    })?;
    let mut spans = Vec::new();
    for row in rows {
        let (key, rid, sid, aid, ts, model, effort, t, dur, task, phase, role, provider) = row?;
        let start_ms = ts.as_deref().and_then(parse_ts_ms).unwrap_or(0);
        let end_ms = start_ms + dur.unwrap_or(0);
        let mut attrs = vec![
            // dsh records its provider id; Claude Code transcripts name none
            kv(
                "gen_ai.provider.name",
                json!(provider.as_deref().unwrap_or("anthropic")),
            ),
            kv("gen_ai.operation.name", json!("chat")),
            kv("gen_ai.request.model", json!(model)),
            // GenAI semconv: input_tokens includes cached tokens
            kv("gen_ai.usage.input_tokens", json!(t.total_input())),
            kv("gen_ai.usage.output_tokens", json!(t.output)),
            kv("gen_ai.usage.cache_read.input_tokens", json!(t.cache_read)),
            kv(
                "gen_ai.usage.cache_creation.input_tokens",
                json!(t.cache_write()),
            ),
            kv("hl.usage.cache_write_5m", json!(t.cache_write_5m)),
            kv("hl.usage.cache_write_1h", json!(t.cache_write_1h)),
            kv("hl.usage.cache_write_unknown", json!(t.cache_write_unknown)),
            kv("session.id", json!(sid)),
            kv("agent_id", json!(aid)),
        ];
        if let Some(r) = rid {
            attrs.push(kv("gen_ai.response.id", json!(r)));
        }
        if let Some(e) = effort {
            attrs.push(kv("effort", json!(e)));
        }
        match prices.request_cost(provider.as_deref(), &model, &t) {
            Some(c) => attrs.push(kv("hl.cost_usd", json!(c))),
            // no price entry: flagged, never a silent 0
            None => attrs.push(kv("hl.cost_unpriced", json!(true))),
        }
        for (k, v) in [
            ("trellis.task_id", task),
            ("trellis.phase", phase),
            ("trellis.role", role),
        ] {
            if let Some(v) = v {
                attrs.push(kv(k, json!(v)));
            }
        }
        spans.push(json!({
            "traceId": &sha256_hex(sid.as_bytes())[..32],
            "spanId": &sha256_hex(key.as_bytes())[..16],
            "name": format!("chat {model}"),
            "kind": 3,
            "startTimeUnixNano": (start_ms as i128 * 1_000_000).to_string(),
            "endTimeUnixNano": (end_ms as i128 * 1_000_000).to_string(),
            "attributes": attrs,
        }));
    }
    Ok(json!({"resourceSpans": [{
        "resource": {"attributes": [kv("service.name", json!("harness-lens"))]},
        "scopeSpans": [{"scope": {"name": "harness-lens", "version": env!("CARGO_PKG_VERSION")}, "spans": spans}]
    }]}))
}

/// POST an OTLP/JSON document to `http://host:port/v1/traces` (plain HTTP, local use).
pub fn post(endpoint: &str, doc: &Value) -> Result<String> {
    let rest = endpoint
        .strip_prefix("http://")
        .context("only http:// endpoints are supported")?;
    let (hostport, base) = rest
        .split_once('/')
        .map(|(h, p)| (h, format!("/{p}")))
        .unwrap_or((rest, String::new()));
    let path = format!("{}/v1/traces", base.trim_end_matches('/'));
    let body = doc.to_string();
    let mut s =
        std::net::TcpStream::connect(hostport).with_context(|| format!("connect {hostport}"))?;
    write!(
        s,
        "POST {path} HTTP/1.1\r\nHost: {hostport}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    let mut resp = String::new();
    s.read_to_string(&mut resp)?;
    let status = resp.lines().next().unwrap_or("").to_string();
    if !status.contains(" 200") && !status.contains(" 202") {
        bail!("export failed: {status}");
    }
    Ok(status)
}
