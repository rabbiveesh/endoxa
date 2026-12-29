"""Take a store in use from today's `mem` to several stores in one database, and all the way back, while people recall and save.
move.py <old mem> <rows> <new mem>   Made-up memories; prints the longest anybody waited in each part."""
import sys; ROWS_ = int(sys.argv[2]); OLD, NEW = sys.argv[1], sys.argv[3]; sys.argv = [sys.argv[0], OLD, "migrate"]
from lab import *
import random, statistics as st, pathlib
HERE = pathlib.Path(__file__).parent; R = random.Random(7); schema = "s_" + uuid.uuid4().hex[:8]; W = ["w%04d" % i for i in range(3000)]
s = Server(schema, "ana@acme.test"); ana = User(s, "ana@acme.test"); ana.save("The seed memory called kestrel is here."); s.stop()
db = psycopg.connect("host=127.0.0.1 dbname=spike user=postgres password=x", autocommit=True); db.execute(f"SET search_path TO {schema}, public")
# Rows shaped like the live store's: 1,024 half-precision numbers and about 9 words a memory, 60% as many edges, a queue's history.
db.execute("CREATE TEMP TABLE seed AS SELECT md FROM log LIMIT 1")
db.execute(f"""INSERT INTO log (id, md) SELECT 'b_'||substr(md5(g::text),1,12), (SELECT replace(md, 'kestrel', 'k'||g) FROM seed) FROM generate_series(1,{ROWS_}) g;
INSERT INTO beliefs (id, slug, claim, scope, also_in, txn_time, content, branch_only, audience, terms) SELECT 'b_'||substr(md5(g::text),1,12), 'm-'||g, 'memory number '||g||' '||repeat('some words here ', 9), 'repo:r'||(g%40), '{{}}', '2026-12-28T00:00:00Z', true, false, 1, 9 FROM generate_series(1,{ROWS_}) g;
INSERT INTO edges (carrier, subject, object, kind, semantic) SELECT 'e'||g, 'b_'||substr(md5(g::text),1,12), 'b_'||substr(md5((g/2)::text),1,12), 'supports', 'justify' FROM generate_series(1,{ROWS_*6//10}) g;
INSERT INTO terms (term, belief, tf) SELECT 'w'||(('x'||substr(md5(g::text||'/'||n::text),1,6))::bit(24)::int % 3000), 'b_'||substr(md5(g::text),1,12), 1 FROM generate_series(1,{ROWS_}) g, generate_series(1,9) n ON CONFLICT DO NOTHING;
INSERT INTO saves (key, req, state) SELECT md5(g::text), '{{"claim":"x"}}', 'filed' FROM generate_series(1,{ROWS_}) g;
INSERT INTO lines (log, body) SELECT '.events.jsonl', repeat('x', 300) FROM generate_series(1,{ROWS_*2}) g;""")
db.execute(f"INSERT INTO embeddings (model, belief, vec) SELECT 'qwen', 'b_'||substr(md5(g::text),1,12), (SELECT array_agg(('x'||substr(md5((g%977)::text||'/'||n),1,6))::bit(24)::int / 16777216.0 - 0.5)::real[]::halfvec FROM generate_series(1,1024) n) FROM generate_series(1,{min(ROWS_, 977)}) g")
db.execute(f"INSERT INTO embeddings (model, belief, vec) SELECT 'qwen', 'b_'||substr(md5(g::text),1,12), e.vec FROM generate_series(978,{ROWS_}) g JOIN embeddings e ON e.model = 'qwen' AND e.belief = 'b_'||substr(md5((g%977+1)::text),1,12) ON CONFLICT DO NOTHING")
db.execute("VACUUM ANALYZE"); db = psycopg.connect("host=127.0.0.1 dbname=spike user=veesh password=x", autocommit=True); db.execute(f"SET search_path TO {schema}, public"); mb = db.execute("SELECT sum(pg_total_relation_size(oid))/1e6 FROM pg_class WHERE relkind='r' AND relnamespace=%s::regnamespace", (schema,)).fetchone()[0]
print(f"{ROWS_} memories, {mb:.0f} MB", flush=True); s.start()
stop = False; seen = {"recall": [], "save": []}; bad = []
import lab
who = {"now": ana}
def user(kind, i):
    n = 0
    while not stop:
        me = who["now"]; t = time.time(); n += 1
        try: out = me.recall(" ".join(R.choices(W, k=4)), repo="r%d/r%d" % (i, i)) if kind == "recall" else me.tool("remember", claim=f"Memory {schema} {i} {n} {R.random()} was saved during the move.", repo="acme/widgets")
        except Exception as e: out = "failed: " + str(e)
        seen[kind].append((t, time.time() - t))
        if re.search(r"HTTP|busy|error|(?i:not (stored|saved))|couldn't|failed", out): bad.append((part, kind, round(t - T0, 1), out[:160]))
        elif kind == "save": said.append(out)
        time.sleep(.2)
said, part = [], "before"
T0 = time.time(); ts = [threading.Thread(target=user, args=(k, i), daemon=True) for k, n in (("recall", 4), ("save", 2)) for i in range(n)]; [t.start() for t in ts]
def during(a, b): return ", ".join(f"{k} median {st.median(x)*1000:.0f} ms, longest {max(x)*1000:.0f}" for k, v in seen.items() if (x := [d for t, d in v if t + d > a and t < b]))
def then(what, f):
    global part; part = what; a = time.time(); f(); took = time.time() - a; time.sleep(3); print(f"{what}: {took:.1f} s; {during(a, time.time())}", flush=True)
now = [s]
def restart(binary):
    """The new server starts beside the old one, which goes on until its callers have moved and its answers are out."""
    lab.BIN = binary; n = Server(schema, "ana@acme.test"); u = User(n, "ana@acme.test"); who["now"] = u; time.sleep(2.5); now[0].stop(); now[0] = n
def tenants(step):
    lab.BIN = NEW; out = now[0].cli("db", "tenants", step)
    if "mem db" in out and "error" in out or f"mem db tenants:" in out: raise SystemExit(out[-900:])
    slow = sorted(((float(m[2]), m[1]) for m in re.finditer(r"  (.*) \(([\d.]+) s\)", out)), reverse=True)[:2]; print("   slowest steps:", slow)
then("before", lambda: time.sleep(3))
then("deploy the new version", lambda: restart(NEW))
for way in ("on", "off"):
    then(way, lambda: tenants(way)); then("restart", lambda: restart(NEW)); then("finish", lambda: tenants("finish"))
then("deploy the old version again", lambda: restart(OLD))
stop = True; [t.join() for t in ts]; now[0].settle()
print("calls that failed:", len(bad), bad[:3]); print(f"saves accepted {len(said)}, on file {now[0].sql("SELECT count(*) FROM beliefs WHERE content AND claim LIKE 'Memory %%during the move.'")[0][0]}, all memories {now[0].sql('SELECT count(*) FROM log')[0][0]}"); now[0].stop()
