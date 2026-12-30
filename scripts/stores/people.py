import sys; sys.argv = sys.argv
from lab import *
TEAM = os.environ.get("LAB_TEAM", "1")
schema = "s_" + uuid.uuid4().hex[:8]
s = Server(schema, "ana@acme.test,ben@acme.test", MEM_TEAM=TEAM)
ana, ben = User(s, "ana@acme.test"), User(s, "ben@acme.test")
check("sign-in", "a stranger is refused, for the tools and the viewer", User(s, "eve@else.test").token is None and User(s, "eve@else.test").cookie is None)
P = dict(private=True, audience="private")
def mine(claim, **a): return ana.save(claim, private=True, **a)
def there(id_): return s.sql("SELECT count(*) FROM beliefs WHERE id=%s", id_)[0][0]
def idof(claim): r = s.sql("SELECT id FROM beliefs WHERE claim=%s ORDER BY txn_time DESC", claim); return r and r[0][0]

# --- shared memories work
o = ana.save("Deploys of the billing service need two approvals from topic-deploy owners.")
check("shared", "Ben finds what Ana saved for the team", "two approvals" in ben.recall("billing deploys approvals"), o)
o = ben.save("Deploys of the billing service now need only one approval from topic-deploy owners.", supersedes=slug(o))
r = ana.recall("billing deploys approvals"); check("shared", "Ben can replace Ana's team memory and both see the new one", "only one approval" in r and "two approvals" not in r, r)

# --- private, by scope
SECRET = {}
def secret(tag, claim, **a):
    out = mine(claim, **a); SECRET[tag] = (claim, idof(claim), out); return out
secret("repo", "My own view, privately: the widgets rewrite called zebra will slip to March.")
secret("branch", "Privately on this branch the zebra cache spike looks hopeless.", branch="spike")
secret("global", "Privately I prefer zebra colored terminals in every project.", norepo=True, everywhere=True)
secret("toolchain", "Privately I find the rust borrow checker zebra puzzle slow.", norepo=True, toolchains=["rust"])
def direct(claim, ctx, **b):   # the scopes MCP doesn't offer go in as a signed-in browser would send them
    out = ana.api("remember", "POST", {"claim": claim, "audience": "private", **b}, ctx); s.settle(); return out
SECRET["product"] = (c := "Privately the zebra product launch budget is wrong.", direct(c, {"repo": "widgets", "extra": ["product:acme"]}, scope=["product:acme"]) and idof(c), "")
SECRET["machine"] = (c := "Privately the zebra laptop keeps my own notes in the attic folder.", direct(c, {"repo": "widgets", "machine": "macbook"}, scope=["machine"]) and idof(c), "")
SECRET["judged"] = (c := "The zebra salary review for Dana is in June.", ana.save(c) and idof(c), "")
PLACES = {"repo": {}, "branch": dict(branch="spike"), "global": {}, "toolchain": dict(toolchains=["rust"]), "judged": {}}
for k, (claim, id_, out) in SECRET.items():
    if not id_: check("setup", f"{k} memory was stored", False, out); continue
    q = " ".join(claim.split()[1:9])
    if k in PLACES:
        r = ana.recall(q, **PLACES[k]); check("private/own", f"Ana finds her own {k} memory", claim in r, r)
        r = ben.recall(q, **PLACES[k]); check("private/recall", f"Ben can't recall Ana's {k} memory", claim not in r, r)
        r = ben.recall(q, repo="acme/other"); check("private/recall", f"  nor from another repo", claim not in r, r)
        r = ben.recall(q, repo=None); check("private/recall", f"  nor with no repo", claim not in r, r)
    else:
        ctx = {"repo": "widgets", "extra": ["product:acme"], "machine": "macbook"}
        r = ana.api("recall?q=" + urllib.parse.quote(q), ctx=ctx); check("private/own", f"Ana finds her own {k} memory", claim in r, r)
        r = ben.api("recall?q=" + urllib.parse.quote(q), ctx=ctx); check("private/recall", f"Ben can't recall Ana's {k} memory (same {k})", claim not in r, r)
    r = ben.tool("expand", ref=id_, repo="acme/widgets"); check("private/open", f"Ben can't open Ana's {k} memory by its id", claim not in r, r)
    r = ben.api("beliefs/" + id_ + "?reach=all"); check("private/viewer", f"Ben can't open Ana's {k} memory in the viewer", claim not in r, r)
claim, id_, out = SECRET["repo"]
r = ben.api("beliefs?reach=all&limit=500"); check("private/viewer", "Ben's library list holds none of Ana's private memories", not any(c in r for c, *_ in SECRET.values()), [c for c, *_ in SECRET.values() if c in r])
r = ben.api("beliefs?reach=all&limit=500&aud=private"); check("private/viewer", "  nor when he asks for private ones", not any(c in r for c, *_ in SECRET.values()))
r = ana.api("beliefs?reach=all&limit=500"); check("private/own", "Ana's library list holds her private memories", all(c in r for c, *_ in SECRET.values()), [c for c, *_ in SECRET.values() if c not in r])
r = ben.api("quick?q=" + urllib.parse.quote("zebra rewrite slip March widgets"), ctx={"repo": "widgets"}); check("private/hooks", "the hooks' quick recall doesn't show it to Ben", claim not in r, r)
n = len(PROMPTS); r = ben.tool("ask", question="when will the zebra widgets rewrite ship", repo="acme/widgets")
check("private/ask", "Ben's `ask` doesn't send Ana's private memory to the model", not any(claim in u for _, u in PROMPTS[n:]), r)
ana.recall("does Ana's zebra salary talk go well"); r = ben.api("recalls"); check("private/history", "Ben can't read what Ana searched for", "salary talk" not in r, r)
rid = s.sql("SELECT name FROM notes WHERE name LIKE 'recall/%%' AND body LIKE '%%salary talk%%'"); rid = rid[0][0].split("/")[1]
r = ben.tool("rate", recall=rid, labels=[{"rank": 1, "label": "irrelevant"}], verdict="missed"); check("private/history", "Ben can't rate Ana's recall", "Rated" not in r, r)

# --- saving
r = ben.save(claim); check("saving", "Ben saving the same words isn't told they are on file", "lready" not in r and idof(claim) != id_, r)
ben2 = ben.recall("zebra rewrite slip March widgets")
check("saving", "  and has a memory of his own", claim in ben2, ben2)
W = "Privately the walnut supplier called ibex is likely to raise prices in March."; mine(W); r = ben.save("Privately the walnut supplier called ibex is likely to raise prices in April.", private=True); check("saving", "Ben's near copy isn't shown Ana's private text", "in March" not in r, r)
A2 = "Privately: the gizmo vendor contract called quokka ends in May next year."; mine(A2); r = ben.save("The gizmo vendor contract called quokka ends in June next year."); check("saving", "Ben's near-copy warning doesn't quote Ana's private memory", A2 not in r, r)
t = idof(A2); r = ben.save("The quokka gizmo contract was cancelled for good.", supersedes=t); r2 = ana.recall("quokka gizmo vendor contract"); check("saving", "Ben can't replace Ana's private memory by id", A2 in r2, r2)
x = "The mango pipeline is flaky on Mondays."; mine(x); ana.save(x); r = ben.recall("mango pipeline flaky"); check("saving", "Ana can share later what she first kept private", x in r, r)

# --- background judging
T = "The staging database topic-stage runs Postgres 15 in Frankfurt."; ben.save(T)
N = "The staging database topic-stage runs Postgres 17 in Frankfurt."; mine(N)
r = ben.recall("staging database Postgres Frankfurt"); check("judging", "Ana's private correction doesn't hide a team memory from Ben", T in r, r)
check("judging", "  or show him its text", N not in r and N not in ben.tool("expand", ref=idof(T), repo="acme/widgets"))
r = ana.recall("staging database Postgres Frankfurt"); check("judging", "  while Ana sees her correction in its place", N in r and T not in r, r)
O = "The nightly export topic-exp writes to the old bucket called walrus."; mine(O)
M = "The nightly export topic-exp writes to the new bucket called walrus."; n = len(PROMPTS); ben.save(M)
check("judging", "judging Ben's save never shows the judge Ana's private memory", not any(O in u for _, u in PROMPTS[n:]))
e = ben.api("beliefs/" + idof(M) + "?reach=all"); check("judging", "Ben's memory carries no trace of what it replaced for Ana", "old bucket" not in e, e)
bp = "Privately the topic-exp nightly export writes to no bucket called walrus at all."; n = len(PROMPTS); ben.save(bp, private=True)
check("judging", "nor are two people's private memories judged against each other", not any(O in u and bp in u for _, u in PROMPTS[n:]))

# --- clean-up
su = "ALTER TABLE log DISABLE TRIGGER append_only; UPDATE log SET stored_at = now() - interval '1 hour'; ALTER TABLE log ENABLE TRIGGER append_only"
s.sql(su); n = len(PROMPTS); out = s.cli("__worker", "--cleanup")
check("clean-up", "it finishes", "clean-up:" in out and "early" not in out, out)
secrets = [c for c, *_ in SECRET.values()] + [N, O, A2]
bens = [T, M, bp]
check("clean-up", "it never puts Ana's private memory beside Ben's private one", not any(any(a in u for a in secrets) and bp in u for _, u in PROMPTS[n:]))
r = ben.recall("staging database Postgres Frankfurt"); check("clean-up", "after it, Ben still sees the team memory", T in r, r)
r = ben.api("beliefs?reach=all&limit=500"); check("clean-up", "after it, Ben still sees nothing of Ana's", not any(c in r for c in secrets if c != claim), [c for c in secrets if c in r and c != claim])
r = ana.recall("nightly export bucket walrus"); check("clean-up", "after it, Ana's old private note gives way to the team's newer one, for Ana", O not in r and M in r, r)

# --- personal things in a shared store
ana.save("The user prefers tabs over spaces everywhere, always.", norepo=True, everywhere=True, kind="preference")
r = ben.recall("tabs over spaces"); check("personal", "Ana's preference isn't handed to Ben as his own", "prefers tabs" not in r, r)
ctx = {"repo": "widgets", "machine": "macbook"}
ana.api("remember", "POST", {"claim": "On this laptop port 8080 is taken by the walrus proxy.", "scope": ["machine"], "audience": "team"}, ctx); s.settle()
r = ben.api("recall?q=port+8080+laptop+walrus+proxy", ctx=ctx); check("personal", "a same-named laptop's memory is never given to Ben as his own machine's", "8080" not in json.dumps(json.loads(r)["hits"]), r)
# --- who wrote it
b = s.sql("SELECT md FROM log WHERE id=%s", idof(M))[0][0]; check("provenance", "a memory records which account saved it", hashlib.sha256(b"ben@acme.test").hexdigest()[:12] in b)
ben.api("remember", "POST", {"claim": "Written by hand in the viewer about okapi."}); s.settle(); b = s.sql("SELECT md FROM log WHERE id=%s", idof("Written by hand in the viewer about okapi."))
r = ana.tool("expand", ref=idof(M), repo="acme/widgets"); check("provenance", "Ana can tell by name who saved a team memory", "ben" in r.lower(), r[:300])
# --- the shared token and leaving
tok = s.http("GET", "/api/beliefs?reach=all&limit=500", {"Authorization": "Bearer sekrit"})[2]; check("token", "the server's shared token doesn't open private memories", not any(c in tok for c in secrets if c != claim))
ev = "\n".join(x[0] for x in s.sql("SELECT body FROM lines")); check("logs", "the event log holds no memory text or searches", not any(c in ev for c in secrets) and "salary talk" not in ev)
s.stop(); s.env["MEM_ALLOWED_EMAILS"] = "ben@acme.test"; s.start(); r = ana.recall("staging"); check("leaving", "taking Ana off the list ends her sign-in", r == "HTTP 401", r)
r = ben.recall("staging database Postgres Frankfurt"); r = ben.recall("okapi viewer by hand"); check("leaving", "  and Ben can still use the store", "okapi" in r, r); r = ben.recall("mango pipeline flaky"); check("leaving", "  and keeps what she shared", x in r, r)
fails = [r for r in ROWS if not r[2]]; print(f"\n{LABEL}: {len(ROWS)-len(fails)} held, {len(fails)} failed"); json.dump(ROWS, open(f"/home/user/spike/{LABEL}.json", "w"))
print("schema", schema); s.stop()
