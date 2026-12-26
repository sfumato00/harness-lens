#!/usr/bin/env python3
"""Independent token sum for dsh session logs (stdlib only, no hl code).

Usage: independent_sum_dsh.py <session dir | session file> ...

A session dir is `<root>/--<cwd>--/<session-id>/`; its highest canonical generation
(`session.jsonl[.zstd]` = v0, `session.vN.jsonl[.zstd]` = vN) is the one read, as dsh's
runtime does. `.zstd` files are decoded with the `zstd` CLI. A directory that holds
several session dirs (or project dirs) is walked.

Billed unit = one provider attempt (dsh-token-meter rule):
  * `assistant/message` (settled attempt): its `data.usage`;
  * `assistant/attempt` (failed/retried/cancelled attempt, v1+): last usage chunk of its
    embedded `stream`, or unmetered when it has none;
  * v0 packed streaming rows: an `assistant/chunk` usage chunk opens an attempt scope for
    (turn, step); a later `assistant/message` for that step replaces it; `llm/retry-started`
    or `step/end` without a message closes it as a failed attempt with that usage. A
    `finish` chunk with reason `error` and no usage chunk is an unmetered attempt;
  * `compaction/summary`: its `data.usage` (kind `compaction`);
  * `session/title-llm-request` and `web/deepseek-search-llm-request` carry no usage:
    counted as unmetered calls.

Counts are DISJOINT (dsh-llm TokenUsage): input = inputTokens (uncached), cache_read =
cacheReadTokens, cache_write = cacheWriteTokens, output = outputTokens, reasoning =
reasoningTokens (a subset of output, never added to totals).

Lower generations: a billed call found in a lower generation but not in the highest one
(identity: message id, else kind + turn + step + usage numbers) is added once, keyed
`<session id>#v<gen>:<line>` unless it is a message.

Attempt and compaction keys are `<session id>#<raw line index>`; settled messages use
the message id.

Output: JSON with per-session totals, per-kind counts, unmetered counts and every request.
"""
import json
import os
import re
import subprocess
import sys

GEN = re.compile(r"^session(?:\.v(\d+))?\.jsonl(\.zstd)?$")


def generations(d):
    out = []
    for n in os.listdir(d):
        m = GEN.match(n)
        if m:
            out.append((int(m.group(1) or 0), n))
    return sorted(out)


def session_files(paths):
    """[(highest generation file, [(gen, lower generation file), ...]), ...]"""
    files = []
    for p in paths:
        if os.path.isfile(p):
            d = os.path.dirname(p)
            m = GEN.match(os.path.basename(p))
            me = int(m.group(1) or 0) if m else None
            low = [(g, os.path.join(d, n)) for g, n in generations(d) if me is not None and g < me]
            files.append((p, low))
            continue
        gens = generations(p)
        if gens:
            files.append((os.path.join(p, gens[-1][1]),
                          [(g, os.path.join(p, n)) for g, n in gens[:-1]]))
            continue
        for n in sorted(os.listdir(p)):
            q = os.path.join(p, n)
            if os.path.isdir(q):
                files.extend(session_files([q]))
    return files


def read_lines(path):
    if path.endswith(".zstd"):
        raw = subprocess.run(["zstd", "-dc", path], capture_output=True, check=False).stdout
    else:
        with open(path, "rb") as f:
            raw = f.read()
    out = []  # (raw line index, record)
    bad = 0
    for i, line in enumerate(raw.split(b"\n")):
        if not line.strip():
            continue
        try:
            v = json.loads(line.decode("utf-8"))
        except (UnicodeDecodeError, ValueError):
            bad += 1
            continue
        if isinstance(v, dict):
            out.append((i, v))
        else:
            bad += 1
    return out, bad


def usage(u):
    u = u if isinstance(u, dict) else {}
    g = lambda k: u.get(k) if isinstance(u.get(k), int) else 0
    return {
        "input": g("inputTokens"),
        "cache_read": g("cacheReadTokens"),
        "cache_write": g("cacheWriteTokens"),
        "output": g("outputTokens"),
        "reasoning": g("reasoningTokens"),
    }


CLASSES = ["input", "cache_read", "cache_write", "output", "reasoning"]


def ident(kind, k, u, key):
    """Billed-call identity across log generations: a settled message by its id, any other
    call by kind, turn, step and its raw usage numbers."""
    if kind == "message":
        return "message:%s" % key
    u = u if isinstance(u, dict) else {}
    return "%s:%r:%r:%r" % (kind, k[0], k[1], [u.get(c) for c in (
        "inputTokens", "outputTokens", "cacheReadTokens", "cacheWriteTokens", "reasoningTokens")])


def billed(path):
    evs, bad = read_lines(path)
    hdr = evs[0][1] if evs else {}
    sid = hdr.get("id", os.path.basename(os.path.dirname(path)))
    reqs = []
    unmetered = {"failed_attempt": 0, "title": 0, "web_search": 0}
    steps = 0  # `step/end` records (dsh-session-stats counts steps the same way)
    pending = {}  # (turn, step) -> (line, usage) of the open v0 streaming attempt
    errored = {}  # (turn, step) -> line of a finish:error chunk without usage

    def close(k, kind):
        if k in pending:
            n, u = pending.pop(k)
            reqs.append({"key": "%s#%d" % (sid, n), "kind": kind, "line": n,
                         "id": ident(kind, k, u, None), **usage(u)})
            errored.pop(k, None)
        elif k in errored:
            errored.pop(k)
            unmetered["failed_attempt"] += 1

    for n, e in evs[1:]:
        t = e.get("type")
        d = e.get("data") if isinstance(e.get("data"), dict) else {}
        k = (d.get("turn"), d.get("step"))
        if t == "assistant/chunk":
            c = d.get("chunk") or {}
            if isinstance(c.get("usage"), dict):
                pending[k] = (n, c["usage"])
            if c.get("type") == "finish" and (c.get("reason") or {}).get("kind") == "error":
                if k not in pending:
                    errored[k] = n
        elif t == "assistant/message":
            pending.pop(k, None)
            errored.pop(k, None)
            mid = (d.get("message") or {}).get("id")
            reqs.append({"key": mid, "kind": "message", "line": n,
                         "id": ident("message", k, None, mid), **usage(d.get("usage"))})
        elif t == "assistant/attempt":
            us = [s["chunk"]["usage"] for s in d.get("stream") or []
                  if isinstance(s.get("chunk"), dict) and isinstance(s["chunk"].get("usage"), dict)]
            if us:
                reqs.append({"key": "%s#%d" % (sid, n), "kind": "attempt", "line": n,
                             "id": ident("attempt", k, us[-1], None), **usage(us[-1])})
            else:
                unmetered["failed_attempt"] += 1
        elif t in ("llm/retry-started", "step/end"):
            steps += t == "step/end"
            close(k, "attempt")
        elif t == "compaction/summary" and isinstance(d.get("usage"), dict):
            reqs.append({"key": "%s#%d" % (sid, n), "kind": "compaction", "line": n,
                         "id": ident("compaction", (-1, -1) if k == (None, None) else k, d["usage"], None),
                         **usage(d["usage"])})
        elif t == "session/title-llm-request":
            unmetered["title"] += 1
        elif t == "web/deepseek-search-llm-request":
            unmetered["web_search"] += 1
    for k in list(pending) + list(errored):
        close(k, "attempt")
    return sid, hdr, reqs, unmetered, steps, bad


def session(path, lower):
    sid, hdr, reqs, unmetered, steps, bad = billed(path)
    # a lower generation should be contained in the highest; billed calls it holds that the
    # highest lacks are added once (keyed `<sid>#v<gen>:<line>` unless a message id)
    have = {}
    for r in reqs:
        have[r["id"]] = have.get(r["id"], 0) + 1
    added = 0
    for gen, lp in lower:
        for r in billed(lp)[2]:
            if have.get(r["id"], 0) > 0:
                have[r["id"]] -= 1
                continue
            if r["kind"] != "message":
                r["key"] = "%s#v%d:%d" % (sid, gen, r["line"])
            reqs.append(r)
            added += 1
    totals = {c: sum(r[c] for r in reqs) for c in CLASSES}
    kinds = {}
    for r in reqs:
        kinds[r["kind"]] = kinds.get(r["kind"], 0) + 1
    return sid, {
        "file": os.path.basename(path),
        "format_version": hdr.get("version"),
        "requests": len(reqs),
        "added_from_lower_generations": added,
        "steps": steps,
        "kinds": kinds,
        "totals": totals,
        "unmetered": unmetered,
        "bad_lines": bad,
        "by_request": {r["key"]: [r[c] for c in CLASSES] for r in reqs},
    }


def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    out = {}
    for f, lower in session_files(sys.argv[1:]):
        sid, s = session(f, lower)
        if sid in out:
            sys.exit("session %s appears twice" % sid)
        out[sid] = s
    json.dump({"classes": CLASSES, "sessions": out}, sys.stdout, indent=1, sort_keys=True)
    sys.stdout.write("\n")


if __name__ == "__main__":
    main()
