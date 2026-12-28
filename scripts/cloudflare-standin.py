#!/usr/bin/env python3
"""A stand-in for Cloudflare Workers AI's embedding call, for testing without an account.

    scripts/cloudflare-standin.py --port 9930
    CLOUDFLARE_BASE_URL=http://127.0.0.1:9930 CLOUDFLARE_ACCOUNT_ID=test CLOUDFLARE_API_TOKEN=test \\
      EMBED_MODEL=cloudflare:@cf/qwen/qwen3-embedding-0.6b mem recall ...

It answers POST /accounts/<id>/ai/run/@cf/qwen/qwen3-embedding-0.6b as Cloudflare does: `documents` or
`queries` in, 1,024 numbers per text out, texts that share words pointing the same way. Defaults follow what
was measured from a laptop (evals/embedding-models): about 0.33 s a call. The error bodies follow
developers.cloudflare.com/workers-ai/platform/errors; they haven't been compared with real failures.

What goes wrong can be set at the start or changed while it runs:

    curl -X POST localhost:9930/_set -d '{"allowance": 0}'          # the day's free allowance is used up
    curl -X POST localhost:9930/_set -d '{"per_minute": 60, "retry_after": 5}'
    curl -X POST localhost:9930/_set -d '{"slow": 0.1, "slow_secs": 30}'   # 1 call in 10 hangs
    curl localhost:9930/_stats
"""
import argparse, collections, json, random, socket, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

MODEL = "@cf/qwen/qwen3-embedding-0.6b"
KNOBS = {
    "delay": (0.33, "seconds a call takes, give or take a third"),
    "slow": (0.0, "share of calls that take `slow_secs` instead"),
    "slow_secs": (30.0, "how long those take"),
    "fail": (0.0, "share of calls answered with a 500"),
    "per_minute": (3000, "requests a minute before 429s"),
    "retry_after": (0, "seconds to put in the 429's Retry-After header (0 = no header)"),
    "allowance": (10_000.0, "neurons before the day's allowance is used up"),
}
NEURONS_PER_TOKEN = 1075 / 1e6


def vector(text):
    v = [0.01] * 1024
    for w in text.lower().replace(".", " ").replace(",", " ").split():
        v[random.Random(w).randrange(1024)] += 1.0
    n = sum(x * x for x in v) ** 0.5
    return [round(x / n, 6) for x in v]


def serve(port, host="127.0.0.1", **knobs):
    k = {name: knobs.get(name, default) for name, (default, _) in KNOBS.items()}
    lock, recent, stats = threading.Lock(), collections.deque(), collections.Counter()
    used = [0.0]

    class H(BaseHTTPRequestHandler):
        def log_message(self, *a): pass

        def reply(self, status, o, headers=()):
            b = json.dumps(o).encode()
            try:
                self.send_response(status)
                for h, v in [("Content-Type", "application/json"), ("Content-Length", str(len(b))), *headers]: self.send_header(h, v)
                self.end_headers()
                self.wfile.write(b)
            except OSError: stats["hung up on"] += 1

        def error(self, status, code, message, headers=()):
            with lock: stats[f"{status} {code}"] += 1
            self.reply(status, {"result": {}, "success": False, "errors": [{"code": code, "message": message}], "messages": []}, headers)

        def do_GET(self):
            self.reply(200, {"calls": dict(stats), "neurons": round(used[0], 3), "knobs": k})

        def do_POST(self):
            body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
            try: body = json.loads(body)
            except ValueError: return self.error(400, 3003, "Incomplete request")
            if self.path == "/_set":
                k.update({n: v for n, v in body.items() if n in KNOBS})
                return self.reply(200, k)
            parts = self.path.strip("/").split("/", 4)
            if len(parts) != 5 or parts[0] != "accounts" or parts[2:4] != ["ai", "run"]: return self.error(404, 7000, "No route for that URI")
            if not (self.headers.get("Authorization") or "").startswith("Bearer "): return self.error(401, 10000, "Authentication error")
            if parts[4] != MODEL: return self.error(400, 5007, "No such model")
            texts = body.get("documents") or body.get("queries")
            texts = [texts] if isinstance(texts, str) else texts
            if not texts or not all(isinstance(t, str) and t for t in texts): return self.error(400, 5006, "Invalid input")
            now, tokens = time.time(), sum(len(t) / 4 for t in texts)
            if max(map(len, texts)) / 4 > 8192: return self.error(400, 5006, "Input is longer than the context")
            with lock:
                while recent and recent[0] < now - 60: recent.popleft()
                full = len(recent) >= k["per_minute"]
                spent = not full and used[0] + tokens * NEURONS_PER_TOKEN > k["allowance"]
                if not full: recent.append(now)
                if not full and not spent: used[0] += tokens * NEURONS_PER_TOKEN
            if full: return self.error(429, 971, "Rate limit exceeded", [("Retry-After", str(k["retry_after"]))] if k["retry_after"] else ())
            if spent: return self.error(429, 3036, "You have used up your daily free allocation of 10,000 neurons")
            time.sleep(k["slow_secs"] if random.random() < k["slow"] else k["delay"] * random.uniform(0.67, 1.33))
            if random.random() < k["fail"]: return self.error(500, 0, "Internal server error")
            with lock:
                stats["ok"] += 1
                stats["texts"] += len(texts)
            self.reply(200, {"result": {"data": [vector(t) for t in texts], "shape": [len(texts), 1024]}, "success": True, "errors": [], "messages": []})

    class Listen(ThreadingHTTPServer):
        request_queue_size, daemon_threads = 512, True
        address_family = socket.AF_INET6 if ":" in host else socket.AF_INET
    Listen((host, port), H).serve_forever()


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--port", type=int, default=9930)
    p.add_argument("--host", default="127.0.0.1", help="where to listen; :: for other machines")
    for name, (default, what) in KNOBS.items(): p.add_argument("--" + name.replace("_", "-"), type=type(default), default=default, help=what)
    a = vars(p.parse_args())
    serve(a.pop("port"), **a)
