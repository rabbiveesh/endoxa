"""One server, two stores, told apart by tenant_id: do they stay apart, and does a burst in one hold up the other?"""
from lab import *
import lab, concurrent.futures as cf, statistics as st, threading
b = "s_" + uuid.uuid4().hex[:8]; HOME, WORK = "home", "work"
s = Server(b, "nobody@else.test", MEM_TEAM="1", MEM_STORE=HOME, MEM_STORES=f"{HOME}=cy@home.test;{WORK}=ana@acme.test,ben@acme.test");
cy, ana, ben = User(s, "cy@home.test"), User(s, "ana@acme.test"), User(s, "ben@acme.test")
check("stores", "somebody in neither store is refused, and so is the old list", User(s, "eve@x.test").token is None and User(s, "nobody@else.test").token is None)
T = {n: i for i, n in s.sql("SELECT id, name FROM tenants")}
ids = lambda n, c: [r[0] for r in s.sql(f"SELECT id FROM beliefs WHERE tenant_id={T[n]} AND claim=%s", c)]
H, W = "The home router called otter restarts at four.", "The work router called otter restarts at noon."
cy.save(H); ana.save(W)
check("stores", "each memory is its own store's row and nobody else's", (len(ids(HOME, H)), len(ids(WORK, H)), len(ids(HOME, W)), len(ids(WORK, W))) == (1, 0, 0, 1))
rc, ra, rb = (u.recall("router otter restarts") for u in (cy, ana, ben))
check("stores", "each person's recall finds their store only", H in rc and W not in rc and W in ra and H not in ra and W in rb and H not in rb, (rc, ra))
h, w = ids(HOME, H)[0], ids(WORK, W)[0]
r = ana.tool("expand", ref=h, repo="acme/widgets") + ana.api(f"beliefs/{h}?reach=all"); check("stores", "an id from the other store opens nothing", H not in r, r)
r = ana.save("The otter router was sold.", supersedes=h) ; r2 = cy.recall("router otter restarts"); check("stores", "  and can't be replaced", H in r2, r2)
for path in ("beliefs?reach=all&limit=500", "recalls", "context", "worlds", "quick?q=otter+router+restarts"):
    x, y = cy.api(path), ana.api(path); check("viewer", f"{path.split('?')[0]} shows one store", "work router" not in x and "home router" not in y and h not in y and w not in x, (x[:200], y[:200]))
r = [s.http("GET", "/api/beliefs?reach=all", {"Authorization": "Bearer sekrit"})[0], s.http("POST", "/mcp", {"Authorization": "Bearer sekrit"}, '{"jsonrpc":"2.0","id":1,"method":"tools/list"}')[0]]
check("stores", "the server's shared token opens neither", r == [401, 401], r)
# the same words and numbers in both at once: saves and jobs are numbered per store
both = [f"The shared phrase called heron number {i} holds here." for i in range(20)]
with cf.ThreadPoolExecutor(16) as ex: out = list(ex.map(lambda j: (j, j[0].tool("remember", claim=j[1], repo="acme/widgets")), [(u, c) for c in both for u in (cy, ana)]))
s.settle(); check("stores", "40 saves of the same words in both stores at once: each store has its 20", all(len(ids(n, c)) == 1 for c in both for n in (HOME, WORK)) and all("Saved" in o for _, o in out), [o for _, o in out if "Saved" not in o][:2])
# a repo renamed in one store keeps its name in the other
ren = s.cli("scope", "rename", "gadgets", "widgets", MEM_STORES="", MEM_IN_STORE=WORK); G = "The gadgets team calls its cache lynx."
ana.save(G, repo="acme/gadgets"); cy.save(G, repo="acme/gadgets"); a, c = ana.recall("cache lynx gadgets"), cy.recall("cache lynx gadgets")
check("stores", "a repo renamed in one store is not renamed in the other", G in a.split("From other places")[0] and (G not in c or "From other places" in c), (ren, a, c))
# judging and clean-up
n = len(PROMPTS); cy.save("The nightly topic-sync job runs at one."); ana.save("The nightly topic-sync job runs at two.")
r = cy.recall("nightly topic-sync job"); check("judging", "a newer memory in one store doesn't replace one in the other", "runs at one" in r and "at two" not in r, r)
s.sql("ALTER TABLE log DISABLE TRIGGER append_only; UPDATE log SET stored_at = now() - interval '1 hour'; ALTER TABLE log ENABLE TRIGGER append_only")
out = s.cli("__worker", "--cleanup"); check("clean-up", "it runs for both stores", out.count("clean-up:") == 2 and "early" not in out, out)
check("judging", "no judge was ever shown both stores' memories", not any(("home router" in u and "work router" in u) or ("runs at one" in u and "runs at two" in u) for _, u in PROMPTS))
time.sleep(1.2); lh, lw = ("\n".join(x[0] for x in s.sql(f"SELECT body FROM lines WHERE tenant_id={T[n]}")) for n in (HOME, WORK))
check("logs", "each store logs its own calls", h in lh and w not in lh and w in lw and h not in lw)
s.stop(); s.env["MEM_STORES"] = f"{HOME}=cy@home.test,ana@acme.test;{WORK}=ben@acme.test"; s.start(); r = ana.recall("router otter restarts")
check("stores", "somebody moved to the other store sees that one and no longer the first", H in r and W not in r, r)
s.stop(); s.env["MEM_STORES"] = f"{HOME}=cy@home.test;{WORK}=ana@acme.test,ben@acme.test"; s.start()
# a burst at work while somebody works at home
def feel(secs):
    rec, sav, busy, end, i = [], [], 0, time.time() + secs, 0
    while time.time() < end:
        t = time.time(); x = cy.recall("router otter restarts"); rec.append((time.time() - t) * 1000); busy += H not in x
        if i % 5 == 0: t = time.time(); x = cy.tool("remember", claim=f"Home note {uuid.uuid4().hex[:6]} about the marten.", repo="acme/widgets"); sav.append((time.time() - t) * 1000); busy += "Saved" not in x
        i += 1; time.sleep(.05)
    return f"recall median {st.median(rec):.0f} ms, worst {max(rec):.0f}; save median {st.median(sav):.0f} ms, worst {max(sav):.0f}; {len(rec)} recalls, {len(sav)} saves, {busy} turned away or late"
lab.JUDGE_SECS = .5
print("quiet:", feel(6), flush=True); stop = time.time() + 14; did = [0, 0]
def push(k):
    i = 0
    while time.time() < stop:
        x = ana.tool("remember", claim=f"Work burst {k}-{i} {uuid.uuid4().hex[:6]} about the badger.", repo="acme/widgets") if k % 2 else ben.recall(f"router otter badger {i}")
        did[k % 2] += 1; i += 1
ts = [threading.Thread(target=push, args=(k,)) for k in range(int(os.environ.get("CROWD", 80)))]; [t.start() for t in ts]; time.sleep(1.5)
print("during a burst at work:", feel(11), flush=True); [t.join() for t in ts]; print(f"  the burst: {did[0]} recalls and {did[1]} saves in 14 s")
f = [r for r in ROWS if not r[2]]; print(f"\n{LABEL}: {len(ROWS)-len(f)} held, {len(f)} failed"); s.stop()
