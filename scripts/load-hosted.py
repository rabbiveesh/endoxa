#!/usr/bin/env python3
"""Load test for the hosted store: many sessions saving and recalling over /mcp at once, on a machine
that is only given Fly's share of the CPU. It replays what jammed the live server on 2026-12-27.

    sudo scripts/load-hosted.py target/release/mem            # about 20 minutes
    sudo scripts/load-hosted.py target/release/mem --quick    # about 6
    sudo scripts/load-hosted.py target/release/mem --cloudflare '{"slow": 0.05}'   # embeddings from Cloudflare

Exits 1 when a caller was left hanging, a save was lost or stored twice, or recalls were too slow.

The server and its embedding model run in a CPU cgroup held to a Fly shared machine's quota: 5 ms in
every 80 per vCPU, plus a burst allowance that is spent first (docs.fly.io/machines/cpu-performance).
Root is needed for that. The model is a stand-in that burns CPU for as long as nomic does. The judge is
one too, outside the cgroup, because the real one is an API that answers after a few seconds. So is the
one for Cloudflare (cloudflare-standin.py), whose troubles --cloudflare takes as JSON ({} for none). The store
and what is saved are made up. Not covered: the real model, Claude's rate limits, Google sign-in, Fly's
proxy, disk speed, and memory running out (the peak is printed).
"""
import argparse, collections, glob, http.client, json, os, random, shutil, signal, socket, subprocess, sys, tempfile, threading, time, urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

REPO = "someone/parser"
EMBED, CHAT, MEM, CLOUD = (int(os.environ.get("LOAD_PORT", 9911)) + i for i in range(4))
CLOUD_MODEL = "cloudflare:@cf/qwen/qwen3-embedding-0.6b"


class Quiet(BaseHTTPRequestHandler):
    def log_message(self, *a): pass

    def body(self):
        return json.loads(self.rfile.read(int(self.headers["Content-Length"])))

    def reply(self, o):
        b = json.dumps(o).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(b)))
        self.end_headers()
        try: self.wfile.write(b)
        except OSError: pass

    def gone(self):
        try: return self.connection.recv(1, socket.MSG_PEEK | socket.MSG_DONTWAIT) == b""
        except BlockingIOError: return False
        except OSError: return True


class Listen(ThreadingHTTPServer):
    request_queue_size, daemon_threads = 512, True


def serve_model(cost):
    """One text at a time, `cost` seconds of CPU each. Texts that share words point the same way."""
    turn = threading.Lock()

    class H(Quiet):
        def do_GET(self): self.reply({"version": "stand-in"})

        def do_POST(self):
            texts, out = self.body()["input"], []
            for t in [texts] if isinstance(texts, str) else texts:
                with turn:
                    if self.gone(): return  # like ollama, which drops a call nobody waits for
                    end = time.thread_time() + cost
                    while time.thread_time() < end: pass
                v = [0.02] * 768
                for w in t.split(": ", 1)[-1].lower().replace(".", "").split():
                    v[random.Random(w).randrange(768)] += 1.0
                out.append(v)
            self.reply({"embeddings": out})
    Listen(("127.0.0.1", EMBED), H).serve_forever()


def serve_judge(secs):
    ok = json.dumps({"single_claim": True, "claims": [], "reason": "", "aspects": {"kind": "finding"}, "scopes": ["repo"], "relation": "none"})

    class H(Quiet):
        def do_POST(self):
            self.body()
            time.sleep(random.uniform(0.6, 1.6) * secs)
            self.reply({"stop_reason": "end_turn", "content": [{"type": "text", "text": ok}]})
    Listen(("127.0.0.1", CHAT), H).serve_forever()


class Machine:
    """A cgroup with a Fly shared machine's CPU: `vcpus` with a sixteenth of each, and `burst` seconds
    above that before the quota bites."""
    PERIOD = 80_000

    def __init__(self, vcpus, burst):
        self.vcpus, self.balance, self.starved, self.v1 = vcpus, burst, 0.0, os.path.isdir("/sys/fs/cgroup/cpu")
        self.dir = f"/sys/fs/cgroup/{'cpu/' if self.v1 else ''}mem-load-{os.getpid()}"
        self.acct = f"/sys/fs/cgroup/cpuacct/mem-load-{os.getpid()}"
        os.makedirs(self.dir, exist_ok=True)
        if self.v1: os.makedirs(self.acct, exist_ok=True)
        self.quota(vcpus)
        threading.Thread(target=self.watch, daemon=True).start()

    def quota(self, cores):
        q = int(cores * self.PERIOD)
        files = [("cpu.cfs_period_us", self.PERIOD), ("cpu.cfs_quota_us", q)] if self.v1 else [("cpu.max", f"{q} {self.PERIOD}")]
        for f, v in files: open(f"{self.dir}/{f}", "w").write(str(v))

    def used(self):
        if self.v1: return int(open(f"{self.acct}/cpuacct.usage").read()) / 1e9
        return int(open(f"{self.dir}/cpu.stat").read().split()[1]) / 1e6

    def watch(self):
        base, last, t, tight = self.vcpus / 16, self.used(), time.time(), False
        while True:
            time.sleep(0.2)
            try: u, n = self.used(), time.time()
            except OSError: return  # the run is over
            self.balance = min(500, self.balance + base * (n - t) - (u - last))
            if tight: self.starved += n - t
            last, t = u, n
            if (self.balance <= 0) != tight and (not tight or self.balance > 1):
                tight = not tight
                self.quota(base if tight else self.vcpus)

    def enter(self):
        for d in {self.dir, self.acct if self.v1 else self.dir}: open(f"{d}/cgroup.procs", "w").write(str(os.getpid()))


def made_up_store(d, n, cloud):
    vec = {}
    for i in range(n):
        id, r = f"b_{i:012x}", random.Random(i)
        scope = "repo:parser" if i % 4 == 0 else f"repo:other{i % 9}"
        open(f"{d}/{id}.md", "w").write(
            f"---\nid: {id}\nslug: old{i}\nscope: {scope}\nclaim:\n  kind: text\n  text: >-\n    Old finding {i} about widget {i * 7} and gadget {i * 13}, "
            f"in a few more words to be of usual length.\nprovenance:\n  txn_time: 2026-01-01T00:00:00.000Z\nedges: []\n---\n" + "detail " * 60)
        vec[id] = [r.gauss(0, .03) for _ in range(1024 if cloud else 768)]
    name = "cf-qwen-qwen3-embedding-0.6b." if cloud else ""
    json.dump({"model": CLOUD_MODEL if cloud else "nomic-embed-text", "vectors": vec}, open(f"{d}/.embeddings.{name}json", "w"))


def call(tool, args):
    """(what happened, seconds): ok, busy, hung (past the client's limit) or gone (no server)."""
    t = time.time()
    try:
        c = http.client.HTTPConnection("127.0.0.1", MEM, timeout=60)
        c.request("POST", "/mcp", json.dumps({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": args}}), {"Authorization": "Bearer t"})
        r = json.loads(c.getresponse().read())["result"]
        text = r["content"][0]["text"]
        how = "ok" if not r.get("isError") else "busy" if "busy" in text or "still saving" in text else "error: " + text[:90]
        if how == "ok" and "words only" in text: how = "ok by words"
    except TimeoutError: how = "hung"
    except (OSError, http.client.HTTPException, ValueError): how = "gone"
    return how, time.time() - t


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("mem")
    p.add_argument("--sessions", type=int, default=44)
    p.add_argument("--pace", type=float, default=25, help="seconds a session works between calls, on average")
    p.add_argument("--vcpus", type=int, default=2)
    p.add_argument("--burst", type=float, default=30, help="CPU seconds before the quota bites")
    p.add_argument("--embed-cost", type=float, default=0.3, help="CPU seconds per text")
    p.add_argument("--judge", type=float, default=2.5, help="seconds the judge takes")
    p.add_argument("--store", type=int, default=1900)
    p.add_argument("--restart", action="store_true", help="kill the server half way and start it again")
    p.add_argument("--minutes", type=float, default=30, help="give up on what isn't saved by then")
    p.add_argument("--cloudflare", metavar="JSON", type=json.loads, help="embeddings come from Cloudflare's stand-in, with these settings")
    p.add_argument("--quick", action="store_true")
    a = p.parse_args()
    if a.quick: a.burst, a.minutes = a.burst / 3, a.minutes / 3
    random.seed(1)
    root = tempfile.mkdtemp(prefix="mem-load-")
    store = f"{root}/store"
    os.makedirs(store)
    made_up_store(store, a.store, a.cloudflare is not None)
    machine = Machine(a.vcpus, a.burst)
    me = [sys.executable, os.path.abspath(__file__)]
    if a.cloudflare is None: embedder = subprocess.Popen(me + ["--model", str(a.embed_cost)], preexec_fn=machine.enter)
    else: embedder = subprocess.Popen([sys.executable, os.path.join(os.path.dirname(me[1]), "cloudflare-standin.py"), "--port", str(CLOUD)] + [x for k, v in a.cloudflare.items() for x in ("--" + k.replace("_", "-"), str(v))])
    kids = [embedder, subprocess.Popen(me + ["--judge-server", str(a.judge)])]
    os.makedirs(f"{root}/bin")  # the image has curl and no git
    os.symlink("/usr/bin/curl", f"{root}/bin/curl")
    env = dict(os.environ, PATH=f"{root}/bin", MEMORY_DIR=store, HOME=root, XDG_CONFIG_HOME=root, NO_PROXY="127.0.0.1", OLLAMA_URL=f"http://127.0.0.1:{EMBED}", MALLOC_ARENA_MAX="2",
               ANTHROPIC_BASE_URL=f"http://127.0.0.1:{CHAT}", ANTHROPIC_API_KEY="x", PREJUDGE_MODEL="anthropic:sonnet", JUDGE_MODEL="anthropic:haiku",
               MEM_CHAT_SECS="20", MEM_SERVE_TOKEN="t")
    if a.cloudflare is not None: env.update(EMBED_MODEL=CLOUD_MODEL, CLOUDFLARE_BASE_URL=f"http://127.0.0.1:{CLOUD}", CLOUDFLARE_ACCOUNT_ID="test", CLOUDFLARE_API_TOKEN="test")
    for k in ("MEM_NO_BG", "MEM_URL", "MEM_DATABASE_URL"): env.pop(k, None)
    srv = []

    def boot():
        srv.append(subprocess.Popen([os.path.abspath(a.mem), "serve", "--port", str(MEM)], env=env, stdout=open(f"{root}/log", "a"), stderr=subprocess.STDOUT, preexec_fn=machine.enter))
    boot()
    time.sleep(2)

    peak, how, secs, claims, lock = [0], collections.Counter(), {"save": [], "recall": []}, [], threading.Lock()
    over = threading.Event()

    def watch():
        while not over.is_set():
            try: peak[0] = max(peak[0], int(next(l for l in open(f"/proc/{srv[-1].pid}/status") if l.startswith("VmRSS")).split()[1]) // 1024)
            except (OSError, StopIteration): pass
            time.sleep(.1)

    def tell(kind, tool, args):
        for attempt in range(8):
            if time.time() > t0 + a.minutes * 60: return False
            h, s = call(tool, args)
            with lock:
                how[f"{kind} {h}"] += 1
                secs[kind].append(s)
            if h.startswith("ok"): return True
            time.sleep(random.uniform(5, 15) * (attempt + 1) ** 0.5)
        return False

    lost = []

    def session(n):
        r = random.Random(n)
        time.sleep(r.uniform(0, a.pace))
        for i in range(r.randint(6, 20) // (3 if a.quick else 1)):
            claim = f"Session{n} step{i} found that rule{r.randrange(10**6)} of the parser needs node{r.randrange(10**6)}."
            with lock: claims.append(claim)
            if not tell("save", "remember", {"claim": claim, "evidence": f"Seen in run {n}.{i}.", "repo": REPO}):
                with lock: lost.append(claim)
            time.sleep(r.expovariate(1 / a.pace))
            if i % 2 == 0:
                tell("recall", "recall", {"query": f"parser rule{r.randrange(10**6)} node", "repo": REPO, "limit": r.choice([1, 8])})
                time.sleep(r.expovariate(1 / a.pace))

    threading.Thread(target=watch, daemon=True).start()
    t0 = time.time()
    ts = [threading.Thread(target=session, args=(n,)) for n in range(a.sessions)]
    for t in ts: t.start()
    if a.restart:
        time.sleep(a.pace * 5)
        srv[-1].send_signal(signal.SIGKILL)
        srv[-1].wait()
        time.sleep(3)
        boot()
    for t in ts: t.join()
    took = time.time() - t0
    time.sleep(3)
    over.set()

    texts = [open(f).read() for f in glob.glob(f"{store}/*.md")]
    stored = collections.Counter(c for t in texts for c in [t.split("text: >-\n    ", 1)[1].split("\n", 1)[0]] if c.startswith("Session"))
    missing, twice = [c for c in claims if not stored[c]], [c for c in claims if stored[c] > 1]
    q = lambda k, x: sorted(secs[k])[min(len(secs[k]) - 1, int(len(secs[k]) * x))]
    print(f"{a.sessions} sessions, {len(claims)} memories, {len(secs['recall'])} recalls in {took:.0f}s; the CPU quota bit for {machine.starved:.0f}s of it; peak memory of `mem serve` {peak[0]} MB")
    for k in secs: print(f"  {k:7} p50 {q(k, .5):5.1f}s  p95 {q(k, .95):5.1f}s  max {q(k, 1):5.1f}s   " + ", ".join(f"{h.split(' ', 1)[1]} {n}" for h, n in sorted(how.items()) if h.startswith(k)))
    print(f"  stored once {len(claims) - len(missing) - len(twice)}, not stored {len(missing)}, stored twice {len(twice)}; still running: {srv[-1].poll() is None}")
    if a.cloudflare is not None:
        vecs = open(f"{store}/.embeddings.cf-qwen-qwen3-embedding-0.6b.bin", "rb").read(1000)
        n = int.from_bytes(vecs[8:12], "little")
        have = int.from_bytes(vecs[12 + n:16 + n], "little") - a.store
        print(f"  embedded {have} of {len(claims) - len(missing)} by the end; Cloudflare's stand-in: {json.load(urllib.request.urlopen(f'http://127.0.0.1:{CLOUD}/_stats'))['calls']}")
    bad = [w for w, x in [
        ("calls hung past the client's 60 s", how["save hung"] + how["recall hung"]),
        ("memories were never stored", len(missing)), ("memories were stored twice", len(twice)),
        ("callers were never told their memory was stored", len(lost)),
        ("the server died", srv[-1].poll() is not None), ("answers took over 30 s at p95", max(q("save", .95), q("recall", .95)) > 30),
        ("recalls took over 10 s at p95", q("recall", .95) > 10),
        ("calls failed", sum(n for h, n in how.items() if "error" in h)),
        ("the CPU quota never bit, so this proved nothing", a.cloudflare is None and machine.starved < took / 4),
    ] if x]
    for h in how:
        if "error" in h: print("  ", h)
    for x in srv + kids: x.kill()
    print(f"FAILED: {'; '.join(bad)}  (log: {root}/log)" if bad else "passed")
    if not bad: shutil.rmtree(root)
    for d in {machine.dir, machine.acct}:
        try: time.sleep(.5); os.rmdir(d)
        except OSError: pass
    sys.exit(bool(bad))


if len(sys.argv) == 3 and sys.argv[1] == "--model": serve_model(float(sys.argv[2]))
elif len(sys.argv) == 3 and sys.argv[1] == "--judge-server": serve_judge(float(sys.argv[2]))
else: main()
