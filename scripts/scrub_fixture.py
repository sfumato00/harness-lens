#!/usr/bin/env python3
"""Scrub Claude Code transcripts and Trellis task dirs into committable fixtures.

Allowlist scrubber: every string value is replaced by "<len:N>" (N = original length
in characters) unless its key is on an explicit structural allowlist below. Numbers,
booleans and nulls are kept (usage, exit codes, durations). The JSON structure (keys,
list lengths, block types) is kept so the parser exercises the real shapes.

A few structural markers that Trellis attribution needs are kept in reduced form; see
tests/fixtures/README.md for the exact list. Everything else is length-only.

Usage:
  scrub_fixture.py session <main.jsonl> <out_dir> [--plant-sentinel TOKEN]
      writes <out_dir>/<sid>.jsonl and <out_dir>/<sid>/subagents/agent-*.{jsonl,meta.json}
      (tool-results/ is never copied)
  scrub_fixture.py task <task_dir> <out_dir>
      writes <out_dir>/<task_id>/task.json (scrubbed) and prd.md (AC checkboxes only)
"""
import json
import os
import re
import sys

# ---- allowlists ---------------------------------------------------------------------

# String values kept verbatim at the top level of a transcript line.
TOP_KEEP = {
    "type", "uuid", "parentUuid", "sessionId", "session_id", "agentId", "timestamp",
    "requestId", "version", "effort", "perTurnEffort", "subtype", "cwd", "gitBranch",
    "entrypoint", "userType", "promptId", "permissionMode", "mode", "messageId",
    "leafUuid", "sourceToolAssistantUUID", "sourceToolUseID", "toolUseID",
    "renderedRole", "advisorModel", "level",
}
# Line types hl skips entirely: only these keys survive.
SKIP_TYPES = {
    "file-history-snapshot", "file-history-delta", "frame-link", "artifact-comment-monitor",
    "artifact-autoreact-ledger", "pr-link", "ai-title", "last-prompt", "atis-latch",
    "queue-operation", "cost-state",
}
SKIP_KEEP = {"type", "sessionId", "timestamp", "uuid"}

MESSAGE_KEEP = {"id", "model", "role", "type", "stop_reason"}
USAGE_KEEP_ALL = True  # usage holds numbers and enum strings (service_tier, speed)
BLOCK_KEEP = {"type", "id", "name", "tool_use_id"}
TOOL_INPUT_KEEP = {"subagent_type", "skill", "model"}
TOOL_RESULT_KEEP = {"agentId", "resolvedModel", "status", "agentType"}
ATTACHMENT_KEEP = {"type", "hookName", "hookEvent", "toolUseID", "commandMode", "model"}
# attachment list fields whose string items are names (structure, not text)
ATTACHMENT_NAME_LISTS = {
    "names", "addedTypes", "builtInTypes", "removedTypes", "addedNames", "removedNames",
}
META_KEEP = {"agentType", "toolUseId", "requestShape"}

# ---- marker extraction --------------------------------------------------------------

TASK_PY = re.compile(
    r"(?:python3?\s+)?(?:\./)?\.trellis/scripts/task\.py\s+(create|start|finish|archive)\b([^;&|\n]*)"
)
GET_CTX = re.compile(r"(?:python3?\s+)?(?:\./)?\.trellis/scripts/get_context\.py\s+--mode\s+phase\s+--step\s+([0-9]+(?:\.[0-9]+)?)")
ACTIVE_TASK = re.compile(r"^Active task:\s*(\S+)")
STATE_BLOCK = re.compile(r"<(workflow-state|task-status)>(.*?)(?:</\1>|$)", re.S)
STATUS_LINE = re.compile(r"^(Task:\s*\S+\s*\([^)]*\)|Status:\s*[A-Za-z_ ]+?)\s*$", re.M)
COMMAND_NAME = re.compile(r"<command-name>(/[A-Za-z0-9:_\-]+)</command-name>")
NOTIF_TAGS = re.compile(r"<(task-id|tool-use-id|status)>([^<]{0,80})</\1>")


def L(s):
    return "<len:%d>" % len(s)


def task_arg(verb, rest):
    """Reduce the args of a task.py invocation to the task reference only."""
    if verb == "create":
        m = re.search(r"--slug[ =](\S+)", rest)
        return "--slug " + m.group(1).strip("'\"") if m else ""
    toks = [t for t in rest.strip().split() if not t.startswith("2>") and t not in (">", "2>&1")]
    return toks[0].strip("'\"") if toks else ""


def reduce_bash(cmd):
    kept = []
    for m in TASK_PY.finditer(cmd):
        rest = m.group(2)
        if rest and not rest[0].isspace():
            continue  # e.g. "task.py start','x" inside a string literal, not an invocation
        if any(t in ("--help", "-h") for t in rest.split()):
            continue  # usage output, not a lifecycle command
        arg = task_arg(m.group(1), rest)
        kept.append(("python3 ./.trellis/scripts/task.py %s %s" % (m.group(1), arg)).strip())
    for m in GET_CTX.finditer(cmd):
        kept.append("python3 ./.trellis/scripts/get_context.py --mode phase --step " + m.group(1))
    if not kept:
        return L(cmd)
    return " ; ".join(kept) + " " + L(cmd)


def reduce_state_text(s):
    """Keep only the status line of <workflow-state>/<task-status> blocks."""
    out = []
    for tag, body in STATE_BLOCK.findall(s):
        body = body.replace("\\n", "\n")
        m = STATUS_LINE.search(body)
        if m:
            out.append("<%s>\n%s\n</%s>" % (tag, m.group(1).strip(), tag))
    if not out:
        return L(s)
    return "\n".join(out) + "\n" + L(s)


def reduce_user_text(s):
    kept = ["<command-name>%s</command-name>" % c for c in COMMAND_NAME.findall(s)]
    if s.lstrip().startswith("<task-notification>"):
        tags = "".join("<%s>%s</%s>" % (t, v, t) for t, v in NOTIF_TAGS.findall(s))
        kept.append("<task-notification>%s</task-notification>" % tags)
    m = ACTIVE_TASK.match(s)
    if m:
        kept.append("Active task: " + m.group(1))
    return ("\n".join(kept) + "\n" + L(s)) if kept else L(s)


def scrub_any(v):
    """Replace every string leaf with its length; keep structure."""
    if isinstance(v, str):
        return L(v)
    if isinstance(v, list):
        return [scrub_any(x) for x in v]
    if isinstance(v, dict):
        return {k: scrub_any(x) for k, x in v.items()}
    return v


def scrub_tool_input(name, inp):
    if not isinstance(inp, dict):
        return scrub_any(inp)
    out = {}
    for k, v in inp.items():
        if k in TOOL_INPUT_KEEP and isinstance(v, str):
            out[k] = v
        elif name == "Bash" and k == "command" and isinstance(v, str):
            out[k] = reduce_bash(v)
        elif name in ("Agent", "Task") and k == "prompt" and isinstance(v, str):
            first, _, rest = v.partition("\n")
            m = ACTIVE_TASK.match(first)
            out[k] = ("Active task: %s\n%s" % (m.group(1), L(rest))) if m else L(v)
        else:
            out[k] = scrub_any(v)
    return out


def scrub_block(b, first_user_line):
    if not isinstance(b, dict):
        return scrub_any(b)
    out = {}
    for k, v in b.items():
        if k in BLOCK_KEEP and isinstance(v, str):
            out[k] = v
        elif k == "input":
            out[k] = scrub_tool_input(b.get("name"), v)
        elif k == "text" and isinstance(v, str) and b.get("type") == "text" and first_user_line:
            out[k] = reduce_user_text(v)
        elif k == "content":
            out[k] = scrub_content(v, False)
        else:
            out[k] = scrub_any(v)
    return out


def scrub_content(c, user_text):
    if isinstance(c, str):
        return reduce_user_text(c) if user_text else L(c)
    if isinstance(c, list):
        return [scrub_block(b, user_text) for b in c]
    return scrub_any(c)


def scrub_message(m, role_is_user):
    out = {}
    for k, v in m.items():
        if k in MESSAGE_KEEP and isinstance(v, str):
            out[k] = v
        elif k == "usage":
            out[k] = v if USAGE_KEEP_ALL else scrub_any(v)
        elif k == "content":
            out[k] = scrub_content(v, role_is_user)
        else:
            out[k] = scrub_any(v)
    return out


def scrub_attachment(a):
    out = {}
    for k, v in a.items():
        if k in ATTACHMENT_KEEP and isinstance(v, str):
            out[k] = v
        elif k in ATTACHMENT_NAME_LISTS and isinstance(v, list):
            out[k] = [x if isinstance(x, str) else scrub_any(x) for x in v]
        elif k in ("content", "stdout") and isinstance(v, str):
            out[k] = reduce_state_text(v)
        elif k == "content" and isinstance(v, list):
            out[k] = [reduce_state_text(x) if isinstance(x, str) else scrub_any(x) for x in v]
        elif k == "prompt" and isinstance(v, str):
            out[k] = reduce_user_text(v)
        else:
            out[k] = scrub_any(v)
    return out


def scrub_tool_use_result(r):
    if isinstance(r, dict):
        return {k: (v if k in TOOL_RESULT_KEEP and isinstance(v, str) else scrub_any(v)) for k, v in r.items()}
    return scrub_any(r)


def scrub_line(d):
    t = d.get("type")
    if t in SKIP_TYPES:
        return {k: d[k] for k in d if k in SKIP_KEEP}
    out = {}
    for k, v in d.items():
        if k in TOP_KEEP and isinstance(v, str):
            out[k] = v
        elif k == "message" and isinstance(v, dict):
            out[k] = scrub_message(v, t == "user")
        elif k == "attachment" and isinstance(v, dict):
            out[k] = scrub_attachment(v)
        elif k == "toolUseResult":
            out[k] = scrub_tool_use_result(v)
        else:
            out[k] = scrub_any(v)
    return out


# ---- sentinel planting --------------------------------------------------------------

class Planter:
    """Append a sentinel to one scrubbed placeholder in each of several code paths."""

    def __init__(self, token):
        self.token = token
        self.todo = {"assistant_text", "tool_input", "tool_result", "attachment", "user_prompt"} if token else set()

    def _tag(self, s):
        return s + " " + self.token

    def plant(self, d):
        if not self.todo:
            return
        t = d.get("type")
        msg = d.get("message") or {}
        content = msg.get("content")
        if t == "assistant" and isinstance(content, list):
            for b in content:
                if b.get("type") == "text" and "assistant_text" in self.todo:
                    b["text"] = self._tag(b["text"]); self.todo.discard("assistant_text")
                if b.get("type") == "tool_use" and b.get("name") == "Bash" and "tool_input" in self.todo:
                    cmd = b["input"].get("command", "")
                    if "task.py" not in cmd and "get_context" not in cmd:
                        b["input"]["command"] = self._tag(cmd); self.todo.discard("tool_input")
        if t == "user" and isinstance(content, str) and "user_prompt" in self.todo and not d.get("isMeta"):
            msg["content"] = self._tag(content); self.todo.discard("user_prompt")
        if t == "user" and isinstance(d.get("toolUseResult"), dict) and "tool_result" in self.todo:
            r = d["toolUseResult"]
            for k, v in r.items():
                if isinstance(v, str) and v.startswith("<len:"):
                    r[k] = self._tag(v); self.todo.discard("tool_result"); break
        if t == "attachment" and "attachment" in self.todo:
            a = d["attachment"]
            if a.get("type") == "skill_listing" and isinstance(a.get("content"), str):
                a["content"] = self._tag(a["content"]); self.todo.discard("attachment")


# ---- drivers ------------------------------------------------------------------------

def scrub_file(src, dst, planter=None):
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    with open(src) as f, open(dst, "w") as g:
        for line in f:
            if not line.strip():
                continue
            d = scrub_line(json.loads(line))
            if planter:
                planter.plant(d)
            g.write(json.dumps(d, ensure_ascii=False, separators=(",", ":")) + "\n")


def scrub_session(main, out_dir, sentinel=None):
    sid = os.path.basename(main)[: -len(".jsonl")]
    planter = Planter(sentinel) if sentinel else None
    scrub_file(main, os.path.join(out_dir, sid + ".jsonl"), planter)
    sub = os.path.join(os.path.dirname(main), sid, "subagents")
    if os.path.isdir(sub):
        for name in sorted(os.listdir(sub)):
            src = os.path.join(sub, name)
            dst = os.path.join(out_dir, sid, "subagents", name)
            if name.endswith(".meta.json"):
                meta = json.load(open(src))
                meta = {k: (v if k in META_KEEP or not isinstance(v, str) else L(v)) for k, v in meta.items()}
                os.makedirs(os.path.dirname(dst), exist_ok=True)
                with open(dst, "w") as g:
                    json.dump(meta, g, sort_keys=True)
                    g.write("\n")
            elif name.endswith(".jsonl"):
                scrub_file(src, dst)
    if planter and planter.todo:
        sys.exit("sentinel not planted in: %s" % sorted(planter.todo))


TASK_KEEP = {
    "id", "name", "status", "priority", "createdAt", "completedAt", "branch", "base_branch",
    "parent", "commit", "dev_type", "scope", "package",
}
AC_HEADING = re.compile(r"acceptance criteria|验收", re.I)


def scrub_task(task_dir, out_dir):
    task_id = os.path.basename(os.path.normpath(task_dir))
    dst = os.path.join(out_dir, task_id)
    os.makedirs(dst, exist_ok=True)
    tj = json.load(open(os.path.join(task_dir, "task.json")))
    tj = {k: (v if k in TASK_KEEP or not isinstance(v, (str, dict)) else scrub_any(v)) for k, v in tj.items()}
    with open(os.path.join(dst, "task.json"), "w") as g:
        json.dump(tj, g, indent=2, ensure_ascii=False)
        g.write("\n")
    lines = open(os.path.join(task_dir, "prd.md")).read().split("\n")
    out = ["# " + L(lines[0]) if lines else "#"]
    inside, level = False, 0
    for line in lines:
        h = re.match(r"^(#{1,6})\s+(.*)", line)
        if h:
            if inside and len(h.group(1)) <= level:
                inside = False
            if AC_HEADING.search(h.group(2)):
                inside, level = True, len(h.group(1))
                out += ["", "## Acceptance Criteria", ""]
            continue
        c = re.match(r"^(\s*[-*+]\s+\[[ xX]\]\s*)(.*)$", line)
        if c and inside:
            out.append(c.group(1) + L(c.group(2)))
    with open(os.path.join(dst, "prd.md"), "w") as g:
        g.write("\n".join(out) + "\n")


def main(argv):
    if len(argv) >= 4 and argv[1] == "session":
        sentinel = None
        if "--plant-sentinel" in argv:
            sentinel = argv[argv.index("--plant-sentinel") + 1]
        scrub_session(argv[2], argv[3], sentinel)
    elif len(argv) == 4 and argv[1] == "task":
        scrub_task(argv[2], argv[3])
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main(sys.argv)
