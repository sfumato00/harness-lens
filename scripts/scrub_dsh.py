#!/usr/bin/env python3
"""Scrub a dsh session log into a committable fixture (allowlist).

Usage: scrub_dsh.py <session dir> <out sessions root> [--plant-sentinel TOKEN] [--zstd]

Every generation file of the session dir (`session[.vN].jsonl[.zstd]`) is scrubbed into
`<out root>/--fixture--/<session dir name>/` with the same file name (`--zstd` re-compresses
with the `zstd` CLI; otherwise `.zstd` is dropped and plain JSONL is written).

Allowlist: numbers, booleans, nulls, object keys and list lengths are kept. A string value
is kept only under a key in KEEP (ids, enums, provider/model/tool/skill names); every other
string becomes `<len:N>` (N = its length in characters). Tool `arguments` are reduced:
  * bash `command`: only Trellis `task.py <verb> <ref>` / `get_context.py --mode phase
    --step X.Y` invocations are kept (see scrub_fixture.reduce_bash), plus `<len:N>`;
  * skill `name` and subagent type fields are kept; a prompt keeps only a first line
    `Active task: <path>`;
  * an argument object with nothing kept becomes `<len:N>` of the original JSON string.
The header `cwd` is scrubbed too (`<len:N>`).

Sentinel: with --plant-sentinel, TOKEN is appended to the first placeholder of each content
class (user prompt text, reasoning text, assistant text, tool arguments, tool result text,
tool result meta path, system prompt, tool description, session title, error message,
title-request message, todo content). hl must never store it.
"""
import json
import os
import re
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from scrub_fixture import L, reduce_bash  # noqa: E402

KEEP = {
    "type", "id", "version", "createdAt", "agentPreset", "parentSession", "surfaceOp",
    "role", "kind", "form", "plugin", "name", "provider", "model", "api", "stopReason",
    "blockType", "code", "callId", "toolCallId", "subCallId", "parentCallId", "rootCallId",
    "preset", "mode", "policy", "reasoningEffort", "reason", "outcome", "target", "action",
    "status", "titleProvider", "apiVersion", "policyKey", "retryId", "compactionId",
    "sourceCommandId", "commandId",
}
ACTIVE_TASK = re.compile(r"^Active task:\s*(\S+)")
SUBAGENT_KEYS = {"subagent_type", "agent", "persona", "type", "agentType"}
PROMPT_KEYS = {"prompt", "task", "message", "instructions"}
GEN = re.compile(r"^session(?:\.v(\d+))?\.jsonl(\.zstd)?$")


def scrub(v, key=None):
    if isinstance(v, dict):
        return {k: scrub_args(x) if k == "arguments" else scrub(x, k) for k, x in v.items()}
    if isinstance(v, list):
        return [scrub(x, key) for x in v]
    if isinstance(v, str):
        return v if key in KEEP else L(v)
    return v


def reduce_args(a):
    """Reduced tool arguments (dict) or None when nothing is kept."""
    if not isinstance(a, dict):
        return None
    out = {}
    if isinstance(a.get("command"), str):
        r = reduce_bash(a["command"])
        if not r.startswith("<len:"):
            # `; <len:N>`: the length placeholder must not read as a task.py argument
            # (a bare `task.py start` would otherwise get the argument `<len:N>`)
            out["command"] = re.sub(r" (<len:\d+>)$", r" ; \1", r)
    if isinstance(a.get("name"), str) and re.fullmatch(r"[A-Za-z0-9:_.@/-]{1,96}", a["name"]):
        out["name"] = a["name"]
    for k in SUBAGENT_KEYS:
        if isinstance(a.get(k), str) and re.fullmatch(r"[A-Za-z0-9:_.-]{1,64}", a[k]):
            out[k] = a[k]
    for k in PROMPT_KEYS:
        if isinstance(a.get(k), str):
            m = ACTIVE_TASK.match(a[k].split("\n", 1)[0].strip())
            if m:
                out[k] = "Active task: %s\n%s" % (m.group(1), L(a[k]))
    return out or None


def scrub_args(v):
    if isinstance(v, str):
        try:
            a = json.loads(v)
        except ValueError:
            return L(v)
        r = reduce_args(a)
        return json.dumps(r) if r else L(v)
    if isinstance(v, dict):
        r = reduce_args(v)
        if not r:
            return {k: scrub(x, k) for k, x in v.items()}
        return {k: r.get(k, scrub(x, k)) for k, x in v.items()}
    return scrub(v)


# content classes for the sentinel: (event type, path predicate on the key path)
SENTINEL_CLASSES = [
    ("user/message", ("content", "text")),
    ("reasoning-chunks", ("texts",)),
    ("text-chunks", ("texts",)),
    ("assistant/message", ("content", "text")),
    ("tool/call", ("arguments",)),
    ("tool/result", ("content", "content", "text")),
    ("tool/result", ("meta", "path")),
    ("request/header", ("header", "system")),
    ("request/header", ("tools", "description")),
    ("session/title", ("title",)),
    ("llm/retry", ("failure", "message")),
    ("turn/end", ("error", "message")),
    ("session/title-llm-request", ("messages", "content", "text")),
    ("todo/write", ("todos", "content")),
]


def plant(rec, token, done):
    """Append token to the first placeholder of each not-yet-planted class in rec."""
    t = rec.get("type")
    for i, (et, path) in enumerate(SENTINEL_CLASSES):
        if i in done or et != t:
            continue

        # find the first string placeholder whose key path ends with `path` (list hops ignored)
        def find(v, keys):
            if isinstance(v, dict):
                for k, x in v.items():
                    if find(x, keys + [k]):
                        return True
                    if isinstance(x, str) and x.startswith("<len:") and tuple((keys + [k])[-len(path):]) == path:
                        v[k] = x + token
                        return True
            elif isinstance(v, list):
                for j, x in enumerate(v):
                    if isinstance(x, str) and x.startswith("<len:") and tuple(keys[-len(path):]) == path:
                        v[j] = x + token
                        return True
                    if find(x, keys):
                        return True
            return False

        if find(rec.get("data"), []):
            done.add(i)


def read(path):
    if path.endswith(".zstd"):
        return subprocess.run(["zstd", "-dc", path], capture_output=True, check=True).stdout
    with open(path, "rb") as f:
        return f.read()


def scrub_file(src, dst, token, compress):
    raw = read(src)
    out = []
    done = set()
    for n, line in enumerate(raw.split(b"\n")):
        if not line.strip():
            out.append(line.decode("utf-8", "replace"))
            continue
        rec = json.loads(line)
        if n == 0 or "agentPreset" in rec or "delegationDepth" in rec:
            rec = {k: (L(v) if k == "cwd" and isinstance(v, str) else v) for k, v in rec.items()}
        else:
            rec = scrub(rec)
            if token:
                plant(rec, token, done)
        out.append(json.dumps(rec, ensure_ascii=False, separators=(",", ":")))
    text = "\n".join(out).encode("utf-8")
    if compress:
        subprocess.run(["zstd", "-q", "-f", "-19", "-o", dst], input=text, check=True)
    else:
        with open(dst, "wb") as f:
            f.write(text)
    return len(done)


def main(argv):
    if len(argv) < 3:
        sys.exit(__doc__)
    src_dir, root = argv[1], argv[2]
    token = argv[argv.index("--plant-sentinel") + 1] if "--plant-sentinel" in argv else None
    compress = "--zstd" in argv
    dst_dir = os.path.join(root, "--fixture--", os.path.basename(os.path.normpath(src_dir)))
    os.makedirs(dst_dir, exist_ok=True)
    for n in sorted(os.listdir(src_dir)):
        if not GEN.match(n):
            continue
        dn = n if compress else n[: -len(".zstd")] if n.endswith(".zstd") else n
        planted = scrub_file(os.path.join(src_dir, n), os.path.join(dst_dir, dn), token, compress)
        if token:
            print("%s: sentinel planted in %d content classes" % (dn, planted), file=sys.stderr)


if __name__ == "__main__":
    main(sys.argv)
