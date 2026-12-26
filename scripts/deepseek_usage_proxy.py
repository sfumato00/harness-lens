#!/usr/bin/env python3
"""Usage-only tee proxy in front of https://api.deepseek.com.

Forwards every request unchanged and streams the response back. It records, per response, only:
time, path, status, the request's `model` field, and the response's id, model and usage objects
(OpenAI chat-completions SSE/JSON and Anthropic messages SSE/JSON). It never records headers,
request bodies or response content.
Usage: deepseek_usage_proxy.py <port> <out.ndjson>   (docs/verification.md, DS/DSH live steps)
"""
import http.client
import json
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

UPSTREAM = "api.deepseek.com"
PORT = int(sys.argv[1])
OUT = sys.argv[2]
LOCK = threading.Lock()
HOP = {"connection", "keep-alive", "transfer-encoding", "content-length", "proxy-connection", "upgrade", "te", "trailer"}


def record(rec):
    with LOCK, open(OUT, "a") as f:
        f.write(json.dumps(rec, sort_keys=True) + "\n")


class Acc:
    """Accumulates usage/model/id from SSE events or a JSON body (OpenAI or Anthropic shapes)."""

    def __init__(self):
        self.id = None
        self.model = None
        self.usage_events = []  # every usage object seen, in order
        self.stop = None

    def take(self, obj):
        if not isinstance(obj, dict):
            return
        msg = obj.get("message") if isinstance(obj.get("message"), dict) else None  # anthropic message_start
        for src in (obj, msg):
            if not src:
                continue
            if isinstance(src.get("id"), str):
                self.id = src["id"]
            if isinstance(src.get("model"), str):
                self.model = src["model"]
            if isinstance(src.get("usage"), dict):
                self.usage_events.append({"event": obj.get("type") or obj.get("object"), "usage": src["usage"]})
        d = obj.get("delta")
        if isinstance(d, dict) and isinstance(d.get("stop_reason"), str):
            self.stop = d["stop_reason"]
        for ch in obj.get("choices") or []:
            if isinstance(ch, dict) and isinstance(ch.get("finish_reason"), str):
                self.stop = ch["finish_reason"]


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def log_message(self, *a):
        pass

    def _go(self):
        n = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(n) if n else None
        req_model = None
        if body:
            try:
                j = json.loads(body)
                req_model = j.get("model") if isinstance(j, dict) else None
            except Exception:
                pass
        hdrs = {k: v for k, v in self.headers.items() if k.lower() not in HOP | {"host", "accept-encoding"}}
        hdrs["Host"] = UPSTREAM
        hdrs["Accept-Encoding"] = "identity"
        c = http.client.HTTPSConnection(UPSTREAM, timeout=900)
        t0 = time.time()
        c.request(self.command, self.path, body=body, headers=hdrs)
        r = c.getresponse()
        self.send_response(r.status, r.reason)
        for k, v in r.getheaders():
            if k.lower() not in HOP:
                self.send_header(k, v)
        self.send_header("Connection", "close")
        self.end_headers()
        ctype = (r.getheader("Content-Type") or "").lower()
        acc, buf, whole = Acc(), b"", []
        sse = "event-stream" in ctype
        client_gone = False
        while True:
            try:
                chunk = r.read1(65536) if hasattr(r, "read1") else r.read(65536)
            except Exception:
                break
            if not chunk:
                break
            if not client_gone:
                try:
                    self.wfile.write(chunk)
                    self.wfile.flush()
                except Exception:
                    # client closed early: keep draining upstream so the billed usage is still recorded
                    client_gone = True
            if sse:
                buf += chunk
                while b"\n" in buf:
                    line, buf = buf.split(b"\n", 1)
                    line = line.strip()
                    if line.startswith(b"data:"):
                        p = line[5:].strip()
                        if p and p != b"[DONE]":
                            try:
                                acc.take(json.loads(p))
                            except Exception:
                                pass
            elif "json" in ctype:
                whole.append(chunk)
        if whole:
            try:
                acc.take(json.loads(b"".join(whole)))
            except Exception:
                pass
        if acc.usage_events or self.path.rstrip("/").endswith(("messages", "completions")):
            record({"t": round(t0, 3), "dur_s": round(time.time() - t0, 3), "method": self.command,
                    "path": self.path.split("?")[0], "status": r.status, "req_model": req_model,
                    "id": acc.id, "model": acc.model, "stop": acc.stop, "usage_events": acc.usage_events,
                    "client_gone": client_gone})
        c.close()

    do_GET = do_POST = do_PUT = do_DELETE = _go


ThreadingHTTPServer(("127.0.0.1", PORT), H).serve_forever()
