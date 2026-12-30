"""Several signed-in users against one hosted endoxa, with a scripted Google, judge and embedding model.
Usage: lab.py <mem binary> <label>. Made-up memories only."""
import base64, hashlib, http.client, http.server, json, os, re, socket, subprocess, sys, threading, time, urllib.parse, uuid
import psycopg
BIN, LABEL = sys.argv[1], sys.argv[2]
DB = os.environ.get("LAB_DB", "postgres://veesh:x@127.0.0.1:5432/spike?sslmode=disable")
PROMPTS = []
JUDGE_SECS = float(os.environ.get("LAB_JUDGE_SECS", 0))
def words(t): return re.findall(r"[a-z0-9]+", t.lower())
def embed(t):
    v = [0.0] * 256
    for w in words(t): v[int(hashlib.md5(w.encode()).hexdigest(), 16) % 256] += 1
    n = sum(x * x for x in v) ** .5 or 1
    return [x / n for x in v]
def judge(sys_, user):
    if "gatekeep writes" in sys_:
        claim = next((l[7:] for l in user.splitlines() if l.startswith("CLAIM: ")), "")
        mine = bool(re.search(r"\b(salary|privately|my own)\b", claim))
        return {"single_claim": True, "claims": [], "reason": "", "scopes": ["repo"], "aspects": {"kind": "finding", "audience": "private" if mine else "team"}}
    # A newer memory about the same "topic-N" always replaces an older one. The judge sees everything it is given.
    pair = lambda a, b: re.findall(r"topic-\w+", a)[:1] == re.findall(r"topic-\w+", b)[:1] != []
    if user.startswith("A: "):
        a, b = user[3:].split("\nB: ", 1)
        if "carry_over" in sys_ or "OBSOLETE" in sys_: return {"outdated": pair(a, b), "carry_over": "detail kept from: " + b}
        return {"relation": "supersedes" if pair(a, b) else "none", "confidence": "strong", "rationale": "newer than: " + b}
    if user.startswith("OLDER"):
        a, b = user.split("\n\nNEWER")
        return {"verdict": ("SUPERSEDES" if "RETRACTED" not in sys_ else "MISLEADING") if pair(a, b) else "INDEPENDENT", "why": "newer"}
    return {"answer": "reduced", "cited": [], "conflicts": [], "gaps": []}
class Fake(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self): self.do_POST()
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length") or 0)).decode()
        me = f"http://127.0.0.1:{self.server.server_port}"
        if self.path == "/client.json": out = {"client_id": me + "/client.json", "redirect_uris": ["http://localhost/callback"]}
        elif self.path == "/google":
            email, nonce = urllib.parse.parse_qs(body)["code"][0].split("|")
            c = {"iss": "https://accounts.google.com", "aud": "gid", "exp": 4102444800, "nonce": nonce, "email": email, "email_verified": "true"}
            out = {"id_token": "e30." + base64.urlsafe_b64encode(json.dumps(c).encode()).decode().rstrip("=") + ".sig"}
        elif "embed" in self.path:
            i = json.loads(body)["input"]; out = {"embeddings": [embed(x) for x in ([i] if isinstance(i, str) else i)]}
        else:
            time.sleep(JUDGE_SECS); m = json.loads(body)["messages"]; PROMPTS.append((m[0]["content"], m[1]["content"]))
            out = {"message": {"content": json.dumps(judge(m[0]["content"], m[1]["content"]))}}
        d = json.dumps(out).encode()
        self.send_response(200); self.send_header("Content-Length", str(len(d))); self.end_headers(); self.wfile.write(d)
FAKE = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Fake); threading.Thread(target=FAKE.serve_forever, daemon=True).start()
FURL = f"http://127.0.0.1:{FAKE.server_port}"
def freeport():
    s = socket.socket(); s.bind(("127.0.0.1", 0)); return s.getsockname()[1]
class Server:
    def __init__(self, schema, allowed, db=DB, **env):
        self.port, self.schema, self.db = freeport(), schema, db
        self.env = {**{k: v for k, v in os.environ.items() if "proxy" not in k.lower()}, "MEMORY_DIR": f"/tmp/lab-{schema}", "MEM_DATABASE_URL": db, "MEM_DATABASE_SCHEMA": schema,
            "MEM_PUBLIC_URL": f"http://127.0.0.1:{self.port}", "MEM_SERVE_TOKEN": "sekrit", "MEM_ALLOWED_EMAILS": allowed,
            "MEM_GOOGLE_CLIENT_ID": "gid", "MEM_GOOGLE_CLIENT_SECRET": "s", "MEM_GOOGLE_TOKEN_URL": FURL + "/google", "MEM_OAUTH_CLIENTS": FURL,
            "OLLAMA_URL": FURL, "PREJUDGE_MODEL": "fake", "JUDGE_MODEL": "fake", "SWEEP_MODEL": "fake", "ASK_MODEL": "fake", "MEM_REMEMBER_PREJUDGE": "true",
            "XDG_CONFIG_HOME": "/tmp/lab-config", "MEM_NO_GH": "1", "MEM_MACHINE": "server", "NO_PROXY": "127.0.0.1", **env}
        self.start()
    def start(self):
        self.p = subprocess.Popen([BIN, "serve", "--port", str(self.port)], env=self.env, stdout=subprocess.DEVNULL, stderr=open(f"/tmp/lab-{self.schema}.err", "a"))
        for _ in range(200):
            try: socket.create_connection(("127.0.0.1", self.port)).close(); return
            except OSError: time.sleep(.05)
        raise SystemExit("server never came up: " + open(f"/tmp/lab-{self.schema}.err").read())
    def stop(self): self.p.kill(); self.p.wait()
    def http(self, method, path, headers={}, body=None):
        c = http.client.HTTPConnection("127.0.0.1", self.port, timeout=60); c.request(method, path, body, headers); r = c.getresponse()
        return r.status, dict((k.lower(), v) for k, v in r.getheaders()), r.read().decode()
    def cli(self, *a, **env):
        r = subprocess.run([BIN, *a], env={**self.env, "MEM_PUBLIC_URL": "", **env}, capture_output=True, text=True, cwd="/tmp/widgets"); return r.stdout + r.stderr
    def sql(self, q, *a):
        with psycopg.connect("host=127.0.0.1 dbname=spike user=postgres password=x") as c:
            c.execute(f"SET search_path TO {self.schema}, public"); cur = c.execute(q, a or None); return cur.fetchall() if cur.description else None
    def settle(self):
        for _ in range(400):
            if self.sql("SELECT count(*) FROM jobs WHERE kind <> 'embed_all'")[0][0] == 0: return
            time.sleep(.05)
        raise SystemExit("jobs stuck: " + str(self.sql("SELECT kind, ref, error FROM jobs")))
V = "a-verifier-long-enough-to-be-one-0123456789"
class User:
    def __init__(self, srv, email): self.s, self.email = srv, email; self.token = self.mcp_sign_in(); self.cookie = self.browser()
    def google(self, url, cookie):
        q = urllib.parse.parse_qs(urllib.parse.urlparse(url).query)
        return self.s.http("GET", f"/oauth/callback?state={q['state'][0]}&code={self.email}%7C{q['nonce'][0]}", {"Cookie": cookie})
    def mcp_sign_in(self):
        ch = base64.urlsafe_b64encode(hashlib.sha256(V.encode()).digest()).decode().rstrip("="); cid = FURL + "/client.json"
        st, h, t = self.s.http("GET", "/authorize?" + urllib.parse.urlencode({"response_type": "code", "client_id": cid, "redirect_uri": "http://localhost:4567/callback", "code_challenge": ch, "code_challenge_method": "S256", "state": "x"}))
        ck = h["set-cookie"].split(";")[0]; rid = t.split('name="request" value="')[1].split('"')[0]
        go = self.s.http("POST", "/oauth/google", {"Cookie": ck}, "request=" + rid); end = self.google(go[1]["location"], ck)
        if end[0] != 303: return None
        code = urllib.parse.parse_qs(urllib.parse.urlparse(end[1]["location"]).query)["code"][0]
        return json.loads(self.s.http("POST", "/token", {}, urllib.parse.urlencode({"grant_type": "authorization_code", "code": code, "code_verifier": V, "redirect_uri": "http://localhost:4567/callback", "client_id": cid}))[2])["access_token"]
    def browser(self):
        go = self.s.http("POST", "/signin"); ck = go[1]["set-cookie"].split(";")[0]; end = self.google(go[1]["location"], ck)
        return end[1].get("set-cookie", "").split(";")[0] if end[0] == 303 else None
    def tool(self, name, **a):
        if name == "remember": a.setdefault("session", "cse_01abcdefghijkl")
        body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": a}})
        st, _, t = self.s.http("POST", "/mcp", {"Authorization": f"Bearer {self.token}", "MCP-Protocol-Version": "2025-11-25", "Mcp-Session-Id": self.email}, body)
        return json.loads(t)["result"]["content"][0]["text"] if st == 200 else f"HTTP {st}"
    def save(self, claim, **a):
        a.setdefault("repo", "acme/widgets") if not a.pop("norepo", False) else None
        out = self.tool("remember", claim=claim, **a); self.s.settle(); return out
    def recall(self, q, repo="acme/widgets", **a): return self.tool("recall", query=q, **({"repo": repo} if repo else {}), **a)
    def api(self, path, method="GET", body=None, ctx=None):
        h = {"Cookie": self.cookie, "Sec-Fetch-Site": "same-origin"}
        if ctx: h["X-Mem-Context"] = json.dumps(ctx)
        return self.s.http(method, "/api/" + path, h, body and json.dumps(body))[2]
ROWS = []
def check(area, what, ok, note=""):
    ROWS.append((area, what, bool(ok))); print(("ok    " if ok else "FAIL  ") + f"{area}: {what}" + (f"  [{str(note)[:260]}]" if note and not ok else ""), flush=True)
def slug(out): return re.search(r"\[([^\]]+)\]", out).group(1)
