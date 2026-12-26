#!/usr/bin/env python3
"""Independent de-duplicated token sum over Claude Code transcripts (stdlib only).

Written separately from hl's Rust parser so the two can check each other.

Rules (see tests/fixtures/README.md):
  * every assistant line with a message.id is one content block of an LLM request;
  * lines sharing a message.id are one request; the LAST line (file order) carries the
    final usage (earlier lines are streaming snapshots with partial output_tokens);
  * model "<synthetic>" lines are client-side placeholders, not API requests: skipped;
  * cache writes: the total is cache_creation_input_tokens. The TTL split comes from
    usage.cache_creation.ephemeral_{5m,1h}_input_tokens, except when usage.iterations exists:
    then it is the sum over the iterations of type "message" (the top-level object describes
    only the first iteration). No split at all -> everything counts as 5m. A split that does
    not add up -> the remainder is cache_write_unknown;
  * iterations of any other type (e.g. advisor_message) are server-side sub-inferences that
    are NOT in the request's usage; they are summed separately under "advisor".

Usage: independent_sum.py <main.jsonl>...   -> JSON on stdout
  per session: "session" totals, per-agent totals, "advisor" totals of server-side
  iterations, and "requests": {message.id: [input, cache_read, cache_write_5m,
  cache_write_1h, cache_write_unknown, output]}
"""
import glob
import json
import os
import sys

CLASSES = ("input", "cache_read", "cache_write_5m", "cache_write_1h", "cache_write_unknown", "output")


def split_of(obj):
    cc = obj.get("cache_creation")
    if not isinstance(cc, dict):
        return None
    return (cc.get("ephemeral_5m_input_tokens") or 0, cc.get("ephemeral_1h_input_tokens") or 0)


def classes(usage):
    total = usage.get("cache_creation_input_tokens") or 0
    its = [i for i in (usage.get("iterations") or []) if i.get("type") == "message"]
    if its:
        parts = [split_of(i) for i in its]
        split = None if any(p is None for p in parts) else (sum(p[0] for p in parts), sum(p[1] for p in parts))
    else:
        split = split_of(usage)
    if split is None:
        w5, w1, wu = total, 0, 0
    elif split[0] + split[1] == total:
        w5, w1, wu = split[0], split[1], 0
    elif split[0] + split[1] < total:
        w5, w1, wu = split[0], split[1], total - split[0] - split[1]
    else:
        w5, w1, wu = 0, 0, total
    return {
        "input": usage.get("input_tokens") or 0,
        "cache_read": usage.get("cache_read_input_tokens") or 0,
        "cache_write_5m": w5,
        "cache_write_1h": w1,
        "cache_write_unknown": wu,
        "output": usage.get("output_tokens") or 0,
    }


def file_requests(path):
    last = {}
    with open(path) as f:
        for raw in f:
            if not raw.strip():
                continue
            d = json.loads(raw)
            if d.get("type") != "assistant":
                continue
            m = d.get("message") or {}
            if m.get("model") == "<synthetic>" or not m.get("id"):
                continue
            last[m["id"]] = m.get("usage") or {}  # later lines overwrite earlier
    return last


def session_sum(main):
    sid = os.path.basename(main)[: -len(".jsonl")]
    files = [("main", main)]
    for p in sorted(glob.glob(os.path.join(os.path.dirname(main), sid, "subagents", "agent-*.jsonl"))):
        files.append((os.path.basename(p)[len("agent-"): -len(".jsonl")], p))
    seen = {}
    agents = {}
    per_request = {}
    advisor = {c: 0 for c in CLASSES}
    advisor["iterations"] = 0
    for agent, path in files:
        usages = file_requests(path)
        reqs = {}
        for mid, u in usages.items():
            if mid in seen:
                sys.exit("message.id %s appears in both %s and %s" % (mid, seen[mid], agent))
            seen[mid] = agent
            reqs[mid] = classes(u)
            per_request[mid] = [reqs[mid][c] for c in CLASSES]
            for it in u.get("iterations") or []:
                if it.get("type") != "message":
                    ic = classes(it)
                    for c in CLASSES:
                        advisor[c] += ic[c]
                    advisor["iterations"] += 1
        tot = {c: sum(r[c] for r in reqs.values()) for c in CLASSES}
        tot["requests"] = len(reqs)
        agents[sid if agent == "main" else agent] = tot
    session = {c: sum(a[c] for a in agents.values()) for c in CLASSES + ("requests",)}
    return sid, {"session": session, "agents": agents, "advisor": advisor, "requests": per_request}


def main(argv):
    if len(argv) < 2:
        sys.exit(__doc__)
    out = {}
    for main_path in argv[1:]:
        sid, s = session_sum(main_path)
        out[sid] = s
    json.dump(out, sys.stdout, indent=2, sort_keys=True)
    sys.stdout.write("\n")


if __name__ == "__main__":
    main(sys.argv)
