#!/usr/bin/env python3
"""The same cosines from nomic-embed-text in a local ollama. Writes scores/nomic.json."""
import json, math, pathlib, time, urllib.request
here = pathlib.Path(__file__).parent
data = json.load(open(here / "set.json"))
def embed(texts):
    r = urllib.request.Request("http://localhost:11434/api/embed", json.dumps({"model": "nomic-embed-text", "input": texts}).encode(), {"Content-Type": "application/json"})
    return json.load(urllib.request.urlopen(r, timeout=180))["embeddings"]
def cos(a, b):
    return sum(x * y for x, y in zip(a, b)) / math.sqrt(sum(x * x for x in a) * sum(y * y for y in b))
embed(["warm"])
out = {}
for c in sorted({d["corpus"] for d in data["docs"]}):
    ds = embed(["search_document: " + d["text"] for d in data["docs"] if d["corpus"] == c and d["cur"]])
    rows, ms = [], []
    for q in (q for q in data["queries"] if q["corpus"] == c):
        t = time.time(); v = embed(["search_query: " + q["text"]])[0]; ms.append(round(1000 * (time.time() - t)))
        rows.append([round(cos(v, d), 4) for d in ds])
    out[c] = {"scores": rows, "ms": ms}
json.dump(out, open(here / "scores" / "nomic.json", "w"))
print("wrote", sum(len(x["scores"]) for x in out.values()), "questions")
