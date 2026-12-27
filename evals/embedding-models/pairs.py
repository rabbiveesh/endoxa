#!/usr/bin/env python3
"""How alike two memories look to each model, for the near-duplicate thresholds in `memory-embed`.

    ./pairs.py            writes calls/pairs.js (run it in the Cloudflare plugin's execute tool, save its
                          answer as scores/pairs-qwen.json) and scores/pairs-nomic.json (needs a local ollama)

Every pair within a corpus, outdated memories included, since those are the near-duplicates. Each answer
holds the closest 500 pairs as "corpus.i.j": thousandths of cosine, with i and j positions in set.json's docs
of that corpus. `percentiles` is all pairs, from the closest down."""
import json, math, pathlib, urllib.request
here = pathlib.Path(__file__).parent
docs = json.load(open(here / "set.json"))["docs"]
corpora = sorted({d["corpus"] for d in docs})
texts = [[d["text"] for d in docs if d["corpus"] == c] for c in corpora]

h = 2166136261
for ch in "\n".join("\n".join(t) for t in texts):
    h = ((h ^ ord(ch)) * 16777619) & 0xFFFFFFFF
(here / "calls" / "pairs.js").write_text("""async () => {
  const D = %s;
  let h = 2166136261;
  for (const c of D.map((x) => x.join("\\n")).join("\\n")) { h = Math.imul(h ^ c.codePointAt(0), 16777619) >>> 0; }
  if (h !== %d) return { error: "text differs from the file", hash: h };
  const out = [];
  for (const [k, docs] of D.entries()) {
    const v = [];
    for (let i = 0; i < docs.length; i += 32) {
      const r = await cloudflare.request({ method: "POST", path: `/accounts/${accountId}/ai/run/@cf/qwen/qwen3-embedding-0.6b`, body: { documents: docs.slice(i, i + 32) } });
      v.push(...(r.result ?? r).data.map((x) => x.embedding ?? x));
    }
    for (let i = 0; i < v.length; i++) for (let j = 0; j < i; j++)
      out.push([`${k}.${i}.${j}`, Math.round(1000 * v[i].reduce((a, x, n) => a + x * v[j][n], 0) / Math.hypot(...v[i]) / Math.hypot(...v[j]))]);
  }
  out.sort((a, b) => b[1] - a[1]);
  return { pairs: out.length, top: Object.fromEntries(out.slice(0, 500)), percentiles: Array.from({ length: 100 }, (_, p) => out[Math.floor(out.length * p / 100)][1]) };
}
""" % (json.dumps(texts, ensure_ascii=False, indent=0), h))

out = []
for k, t in enumerate(texts):
    r = urllib.request.Request("http://localhost:11434/api/embed", json.dumps({"model": "nomic-embed-text", "input": ["search_document: " + x for x in t]}).encode(), {"Content-Type": "application/json"})
    v = json.load(urllib.request.urlopen(r, timeout=180))["embeddings"]
    v = [[x / math.hypot(*a) for x in a] for a in v]
    out += [(f"{k}.{i}.{j}", round(1000 * sum(a * b for a, b in zip(v[i], v[j])))) for i in range(len(v)) for j in range(i)]
out.sort(key=lambda x: -x[1])
json.dump({"pairs": len(out), "top": dict(out[:500]), "percentiles": [out[len(out) * p // 100][1] for p in range(100)]}, open(here / "scores" / "pairs-nomic.json", "w"))
print("wrote", len(out), "pairs")
