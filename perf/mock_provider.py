#!/usr/bin/env python3
"""Deterministic OpenAI-compatible mock provider for performance runs (standard library only).

It replaces the language model and the embedding model so that a run measures the engine, its databases and the
network hop to a provider, with no model cost and no model latency. Results obtained with it are NOT end-to-end
model latency.

  POST /v1/chat/completions
    - classification requests (a message whose JSON content has "candidate_fact"): always {"operation": "add"}
    - extraction requests: one fact, the newest benchmark note in the request, stored as written
  POST /v1/embeddings
    - 1,536-dimension (or the request's "dimensions") unit vectors from a signed bag-of-words hash: texts that share
      words are similar, unrelated texts are nearly orthogonal; the same text always gives the same vector
  GET /stats  per-route request counts and service-time totals (ms), to report the mock's own share of the time

Usage: python mock_provider.py [--port 9000] [--delay-ms 0]
"""
from __future__ import annotations

import argparse
import hashlib
import json
import math
import re
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

NOTE = re.compile(r"([A-Z][^\"\\\n]{10,400}? \(note \d+\))")
WORD = re.compile(r"[a-z0-9]+")
TYPES = {"prefer": "preference", "favourite": "preference", "volunteer": "profile", "building": "project",
         "remind": "task", "learn": "goal", "told": "knowledge", "repair": "skill"}

STATS: dict[str, list[float]] = {}
LOCK = threading.Lock()
DELAY_S = 0.0


def embed(text: str, dims: int) -> list[float]:
    v = [0.0] * dims
    for w in WORD.findall(text.lower()):
        h = hashlib.blake2b(w.encode(), digest_size=8).digest()
        i = int.from_bytes(h[:4], "little") % dims
        v[i] += 1.0 if h[4] & 1 else -1.0
    norm = math.sqrt(sum(x * x for x in v)) or 1.0
    return [round(x / norm, 6) for x in v]


def chat_reply(body: dict) -> str:
    texts = [m.get("content") for m in body.get("messages", []) if isinstance(m.get("content"), str)]
    for t in texts:
        try:
            payload = json.loads(t)
        except ValueError:
            continue
        if isinstance(payload, dict) and "candidate_fact" in payload:
            return json.dumps({"operation": "add", "target_fact_id": None, "reason": "benchmark", "confidence": 0.9})
    notes = [m for t in texts for m in NOTE.findall(t)]
    if not notes:
        return json.dumps({"facts": []})
    fact = notes[-1]
    first = fact.split()[0:6]
    memory_type = next((v for k, v in TYPES.items() if any(k in w.lower() for w in first)), "other")
    return json.dumps({"facts": [{"content": fact, "memory_type": memory_type, "subject": "user",
                                  "event_time": None, "confidence": 0.9, "importance": 0.6}]})


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args: object) -> None:  # quiet
        pass

    def _send(self, code: int, obj: object) -> None:
        data = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self) -> None:
        if self.path == "/stats":
            with LOCK:
                self._send(200, {k: {"count": len(v), "total_ms": round(sum(v), 1),
                                     "mean_ms": round(sum(v) / len(v), 3) if v else 0} for k, v in STATS.items()})
        else:
            self._send(404, {"error": "not found"})

    def do_POST(self) -> None:
        t0 = time.perf_counter()
        body = json.loads(self.rfile.read(int(self.headers.get("content-length", 0))) or b"{}")
        if self.path.endswith("/embeddings"):
            inputs = body.get("input")
            inputs = [inputs] if isinstance(inputs, str) else list(inputs or [])
            dims = int(body.get("dimensions") or 1536)
            out = {"object": "list", "model": body.get("model", "mock-embedding"),
                   "data": [{"object": "embedding", "index": i, "embedding": embed(t, dims)} for i, t in enumerate(inputs)],
                   "usage": {"prompt_tokens": sum(len(t.split()) for t in inputs),
                             "total_tokens": sum(len(t.split()) for t in inputs)}}
            route = "embeddings"
        elif self.path.endswith("/chat/completions"):
            content = chat_reply(body)
            route = "classification" if '"operation"' in content else "extraction"
            out = {"id": "mock", "object": "chat.completion", "model": body.get("model", "mock-chat"),
                   "choices": [{"index": 0, "message": {"role": "assistant", "content": content},
                                "finish_reason": "stop"}],
                   "usage": {"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120}}
        else:
            self._send(404, {"error": "not found"})
            return
        if DELAY_S:
            time.sleep(DELAY_S)
        self._send(200, out)
        with LOCK:
            STATS.setdefault(route, []).append((time.perf_counter() - t0) * 1000)


def main() -> None:
    global DELAY_S
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, default=9000)
    ap.add_argument("--delay-ms", type=float, default=0.0)
    args = ap.parse_args()
    DELAY_S = args.delay_ms / 1000
    server = ThreadingHTTPServer(("0.0.0.0", args.port), Handler)
    server.daemon_threads = True
    print(f"mock provider on :{args.port}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
