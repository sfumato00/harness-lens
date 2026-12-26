#!/usr/bin/env python3
"""Scrub an OTLP/HTTP-JSON NDJSON capture (from `hl collect serve`) into a committable fixture.

Allowlist scrubber for attribute values:
  * identity keys (user.*, organization.id)                       -> "<pii>"
  * prompt/response content (prompt, prompt_text, user_prompt, response) -> "<REDACTED>"
  * string values of keys on KEEP                                  -> kept
  * any other string value                                         -> "<len:N>"
Numbers and booleans are kept. Log bodies are kept only if they are a claude_code.* event name.
Optionally keeps only records/spans whose session.id is in --session.

Usage: scrub_otel.py <in.ndjson> <out.ndjson> [--session SID ...]
"""
import json
import sys

PII_PREFIX = "user."
PII = {"organization.id"}
REDACT = {"prompt", "prompt_text", "user_prompt", "response"}
KEEP = {
    # identity of the request / session / agent (ids only)
    "session.id", "prompt.id", "request_id", "client_request_id", "gen_ai.response.id",
    "agent_id", "parent_agent_id", "message.uuid", "tool_use_id", "gen_ai.tool.call.id",
    # event and span classification
    "event.name", "event.timestamp", "span.type", "llm_request.context", "query_source",
    "query_source_safe", "parent.source", "stop_reason", "terminal.type",
    # model / effort / speed
    "model", "gen_ai.request.model", "gen_ai.system", "effort", "speed", "final_model",
    # agents, skills, tools (names and classes)
    "agent.name", "agent.source", "agent_type", "skill.name", "skill.source",
    "invocation_trigger", "tool_name", "tool_name_safe", "tool_source", "decision", "source",
    "bash_argv0", "bash_command_class", "error_class", "error_type",
    "command_name", "command_source",
    # hooks, plugins, MCP (names, scopes, hashes)
    "hook_event", "hook_name", "hook_source", "hook_type", "managed_only", "safe_mode",
    "plugin.name", "plugin.scope", "plugin_id_hash", "marketplace.name", "enabled_via",
    "status", "transport_type", "server_scope",
    "managed_settings.trigger", "managed_settings.source_behavior",
    "managed_settings.helper.state", "managed_settings.helper.applied",
    # resource
    "host.arch", "os.type", "os.version", "service.name", "service.version",
}


def scrub_value(key, v):
    if key.startswith(PII_PREFIX) or key in PII:
        return {"stringValue": "<pii>"}
    if key in REDACT:
        return {"stringValue": "<REDACTED>"}
    if "stringValue" in v:
        s = v["stringValue"]
        return v if key in KEEP else {"stringValue": "<len:%d>" % len(s)}
    if "arrayValue" in v:
        vals = v["arrayValue"].get("values") or []
        return {"arrayValue": {"values": [scrub_value(key, x) for x in vals]}}
    if "kvlistValue" in v:
        return {"stringValue": "<len:%d>" % len(json.dumps(v))}
    return v  # int, double, bool


def scrub_attrs(attrs):
    return [{"key": a["key"], "value": scrub_value(a["key"], a.get("value") or {})} for a in attrs or []]


def session_of(attrs):
    for a in attrs or []:
        if a.get("key") == "session.id":
            return (a.get("value") or {}).get("stringValue")
    return None


def scrub_doc(d, sessions):
    keep = (lambda attrs: True) if not sessions else (lambda attrs: session_of(attrs) in sessions)
    out = {}
    if "resourceLogs" in d:
        rls = []
        for rl in d["resourceLogs"]:
            sls = []
            for sl in rl.get("scopeLogs", []):
                recs = []
                for r in sl.get("logRecords", []):
                    if not keep(r.get("attributes")):
                        continue
                    r = dict(r)
                    r["attributes"] = scrub_attrs(r.get("attributes"))
                    body = (r.get("body") or {}).get("stringValue", "")
                    if not body.startswith("claude_code."):
                        r["body"] = {"stringValue": "<len:%d>" % len(body)}
                    recs.append(r)
                if recs:
                    sls.append(dict(sl, logRecords=recs))
            if sls:
                res = dict(rl.get("resource", {}), attributes=scrub_attrs(rl.get("resource", {}).get("attributes")))
                rls.append(dict(rl, resource=res, scopeLogs=sls))
        if rls:
            out["resourceLogs"] = rls
    if "resourceSpans" in d:
        rss = []
        for rs in d["resourceSpans"]:
            sss = []
            for ss in rs.get("scopeSpans", []):
                spans = []
                for s in ss.get("spans", []):
                    if not keep(s.get("attributes")):
                        continue
                    s = dict(s)
                    s["attributes"] = scrub_attrs(s.get("attributes"))
                    s["events"] = [dict(e, attributes=scrub_attrs(e.get("attributes"))) for e in s.get("events", [])]
                    if "status" in s and isinstance(s["status"], dict) and "message" in s["status"]:
                        s["status"] = dict(s["status"], message="<len:%d>" % len(s["status"]["message"]))
                    spans.append(s)
                if spans:
                    sss.append(dict(ss, spans=spans))
            if sss:
                res = dict(rs.get("resource", {}), attributes=scrub_attrs(rs.get("resource", {}).get("attributes")))
                rss.append(dict(rs, resource=res, scopeSpans=sss))
        if rss:
            out["resourceSpans"] = rss
    return out


def main(argv):
    if len(argv) < 3:
        sys.exit(__doc__)
    sessions = set(argv[argv.index("--session") + 1:]) if "--session" in argv else set()
    with open(argv[1]) as f, open(argv[2], "w") as g:
        for line in f:
            if not line.strip():
                continue
            out = scrub_doc(json.loads(line), sessions)
            if out:
                g.write(json.dumps(out, ensure_ascii=False, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    main(sys.argv)
