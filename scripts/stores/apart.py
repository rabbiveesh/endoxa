"""Contests, forgetting, branches, mixed traffic on shared connections, two stores in one cluster, and what the wall costs."""
from lab import *
import concurrent.futures as cf, random, statistics as st
TEAM = os.environ.get("LAB_TEAM", "1"); schema = "s_" + uuid.uuid4().hex[:8]
s = Server(schema, ",".join(f"{n}@acme.test" for n in ("ana", "ben", "cy", "dee")), MEM_TEAM=TEAM, MEM_STORE="personal")
U = {n: User(s, f"{n}@acme.test") for n in ("ana", "ben", "cy", "dee")}; ana, ben, cy = U["ana"], U["ben"], U["cy"]
idof = lambda c: (s.sql("SELECT id FROM beliefs WHERE claim=%s ORDER BY txn_time DESC", c) or [[None]])[0][0]
ctx = {"repo": "widgets", "branch": "", "machine": "m1"}
line = lambda r, w: " ".join(l for l in r.splitlines() if w in l and re.match(r"\d+\.", l)).lower()
def post(u, claim, **b): r = u.api("remember", "POST", {"claim": claim, **b}, b.pop("ctx", ctx)); s.settle(); return r

# contests
T = "The importer called heron retries failed rows three times."; ana.save(T)
c1 = "The importer called heron never retries, I read the source."; post(ben, c1, about=idof(T), rel="attacks", audience="team")
r = ana.recall("importer heron retries failed rows"); check("contest", "a teammate's open contest shows on the memory", "contested" in line(r, "heron retries"), r)
T2 = "The exporter called stork writes gzip files."; ana.save(T2)
p1 = "I privately doubt that the exporter called stork writes gzip."; post(ben, p1, about=idof(T2), rel="attacks", audience="private")
r = ana.recall("exporter stork gzip files") + ana.tool("expand", ref=idof(T2), repo="acme/widgets") + ana.api("beliefs/" + idof(T2) + "?reach=all")
check("contest", "a private doubt neither shows nor marks the memory contested for others", p1 not in r and idof(p1) not in r and "contested" not in line(r, "stork writes") and '"contested":true' not in r, r)
r = ben.recall("exporter stork gzip files"); check("contest", "  but its author sees it", "contest" in r.lower() or p1 in r, r)
P = "Privately the plan for the plover service is to delete it."; ana.save(P, private=True)
r = post(ben, "The plover service stays, whatever anybody plans.", about=idof(P), rel="attacks", audience="team")
check("contest", "nobody can attach a contest to a private memory they can't see", P not in r and "contest" not in line(ana.recall("plover service plan delete"), "plover") and "error" in r, r)
r2 = post(ben, "The plover service stays, whatever people plan.", about="b_000000000000", rel="attacks", audience="team")
norm = lambda x: re.sub(r"b_[0-9a-f]+", "ID", json.loads(x).get("error", x)); check("contest", "  and the refusal reads the same as for an id that doesn't exist", norm(r) == norm(r2), (r, r2))

# forgetting (the server's own command; there is no tool for it)
a = ana.save(P2 := "Privately I will hand over the puffin project in spring.", private=True); s.cli("forget", idof(P2)); s.settle()
check("forget", "a forgotten private memory is gone for its owner", P2 not in ana.recall("puffin project spring"), a)
r = ben.api("beliefs?reach=all&limit=500"); check("forget", "  and forgetting it shows nobody else a trace", "puffin" not in r and idof(P2) not in r, r)
s.cli("forget", idof(c1)); s.settle(); r = ana.recall("importer heron retries failed rows"); check("forget", "a withdrawn contest stops counting", "contested" not in line(r, "heron retries"), r)

# branches
B = "On this branch the toucan parser accepts tabs."; ana.save(B, branch="tabs")
Bp = "Privately, the toucan branch is not worth merging."; ana.save(Bp, branch="tabs", private=True)
r = ben.recall("toucan parser branch tabs", branch="tabs"); check("branch", "a teammate on the branch finds its team memory, not the private one", B in r and Bp not in r, r)
r = ben.recall("toucan parser branch tabs", branch="other"); check("branch", "from another branch the private one stays hidden", Bp not in r, r)
r = ana.recall("toucan branch merging", branch="other"); check("branch", "its owner still sees it from another branch", Bp in r, r)
r = ben.api("context", ctx=ctx) + ben.api("worlds", ctx=ctx); check("viewer", "the viewer's front-page counts and lists quote no private text", not any(c in r for c in (P, Bp, P2)), r)

# many people at once over the same few database connections
NAMES = list(U); jobs = [(n, i) for i in range(12) for n in NAMES]; random.Random(4).shuffle(jobs)
with cf.ThreadPoolExecutor(12) as ex: list(ex.map(lambda j: U[j[0]].tool("remember", claim=f"Privately {j[0]} keeps falcon note number {j[1]} here.", private=True, repo="acme/widgets"), jobs))
s.settle(); n = s.sql("SELECT count(*) FROM beliefs WHERE claim LIKE 'Privately % keeps falcon%'")[0][0]; check("crowd", "48 private saves from four people at once are all stored", n == 48, n)
bad, empty, busy = [], 0, 0
def look(j):
    n = j[0]; return n, U[n].recall(f"falcon note number {j[1]} keeps") + U[n].api("beliefs?reach=all&limit=200")
with cf.ThreadPoolExecutor(12) as ex:
    for n, t in ex.map(look, jobs * 4):
        seen = set(re.findall(r"Privately (\w+) keeps falcon", t)); bad += [(n, seen)] if seen - {n} else []; empty += not seen; busy += "busy" in t
check("crowd", "384 mixed reads at once: nobody ever sees another's note", not bad, bad[:3]); check("crowd", "  and everybody finds their own", empty == 0, (empty, busy))

# one cluster, two stores, separate logins, set up as Fly does it
adm = "host=127.0.0.1 user=postgres password=x dbname="
with psycopg.connect(adm + "postgres", autocommit=True) as c:
    c.execute(f"DROP DATABASE IF EXISTS w{schema} WITH (FORCE)"); c.execute(f"CREATE DATABASE w{schema}"); c.execute(f"REVOKE ALL ON DATABASE w{schema} FROM PUBLIC"); c.execute(f"GRANT ALL ON DATABASE w{schema} TO schema_admin")
with psycopg.connect(adm + "w" + schema, autocommit=True) as c: c.execute("CREATE EXTENSION vector"); c.execute("GRANT ALL ON SCHEMA public TO schema_admin")
WDB = f"postgres://swim:x@127.0.0.1:5432/w{schema}?sslmode=disable"
w = Server(schema, "ana@acme.test", db=WDB, MEM_TEAM=TEAM, MEM_STORE="work"); wa = User(w, "ana@acme.test")
Wc = "The work store's albatross job runs at dawn."; wa.tool("remember", claim=Wc, repo="acme/widgets"); time.sleep(1.5)
check("two stores", "each server only finds its own store's memories", Wc in wa.recall("albatross job dawn") and Wc not in ana.recall("albatross job dawn") and "failed rows" not in wa.recall("importer heron retries"))
code = lambda srv, tok: srv.http("POST", "/mcp", {"Authorization": f"Bearer {tok}", "MCP-Protocol-Version": "2025-11-25"}, '{"jsonrpc":"2.0","id":1,"method":"tools/list"}')[0]
check("two stores", "a sign-in to one server is refused by the other", (code(w, wa.token), code(s, wa.token), code(w, ana.token)) == (200, 401, 401), (code(s, wa.token), code(w, ana.token)))
check("two stores", "a person allowed on one is refused by the other", User(w, "ben@acme.test").token is None)
def sees(login, db, viewer=None):
    try:
        with psycopg.connect(f"host=127.0.0.1 user={login} password=x dbname={db}") as c:
            if viewer: c.execute(f"SET mem.viewer='{viewer}'")
            return c.execute(f"SELECT count(*), count(*) FILTER (WHERE md LIKE '%rivately%') FROM {schema}.log").fetchone()
    except psycopg.Error as e: return str(e).splitlines()[0]
r = sees("swim", "spike"); check("cluster", "the work login can't read the personal database", isinstance(r, str), r)
r = sees("veesh", "w" + schema); check("cluster", "the personal login can't read the work database", isinstance(r, str), r)
r = sees("_pgexplorer", "spike"); check("cluster", "a database browser shows no private memory by default", not isinstance(r, str) and r[1] == 0, r)
r = sees("_pgexplorer", "spike", "*"); check("cluster", "  even when it asks to be everyone", not isinstance(r, str) and r[1] == 0, r)
w.stop(); wrong = None
try: wrong = Server(schema, "ana@acme.test", db=DB, MEMORY_DIR="/tmp/lab-wrong", MEM_TEAM=TEAM, MEM_STORE="work"); check("two stores", "a server pointed at the other store's database refuses to start", False, "it started and serves the other store")
except SystemExit as e: check("two stores", "a server pointed at the other store's database refuses to start", True)
if wrong: wrong.stop()

# speed: 6,000 more memories, a third of them private, then the same recalls
ts = []
for i in range(60): t = time.time(); ana.recall(f"falcon note number {i % 12}"); ts.append((time.time() - t) * 1000)
print(f"recall at {s.sql('SELECT count(*) FROM beliefs')[0][0]} memories: median {st.median(ts):.0f} ms", flush=True)
f = [r for r in ROWS if not r[2]]; print(f"\n{LABEL}: {len(ROWS)-len(f)} held, {len(f)} failed"); json.dump(ROWS, open(f"/home/user/spike/{LABEL}.json", "w")); print("schema", schema); s.stop()
