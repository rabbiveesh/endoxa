#!/usr/bin/env python3
"""Write calls/<corpus>.js: the code that Cloudflare's MCP `execute` tool runs for one corpus.

That code can't fetch files, so the public sample claims and the questions are pasted into it. It
returns every question-claim cosine, two base-36 digits each (cosine x 1000)."""
import json, pathlib
here = pathlib.Path(__file__).parent
data = json.load(open(here / "set.json"))
JS = """async () => {
  const D = %s;
  const Q = %s;
  let h = 2166136261;
  for (const c of D.join("\\n") + "\\n" + Q.join("\\n")) { h = Math.imul(h ^ c.codePointAt(0), 16777619) >>> 0; }
  if (h !== %d) return { corpus: "%s", error: "text differs from the file", hash: h };
  const run = async (model, body) => {
    const r = await cloudflare.request({ method: "POST", path: `/accounts/${accountId}/ai/run/${model}`, body });
    return (r.result ?? r).data.map((x) => x.embedding ?? x);
  };
  const timed = async (f) => { const t = Date.now(); const v = await f(); return [v, Date.now() - t]; };
  const enc = (qs, ds) => qs.map((q) => ds.map((d) => {
    const s = Math.round(1000 * q.reduce((a, x, i) => a + x * d[i], 0) / Math.hypot(...q) / Math.hypot(...d));
    return Math.max(0, Math.min(1295, s)).toString(36).padStart(2, "0");
  }).join(""));
  const G = "@cf/google/embeddinggemma-2", W = "@cf/qwen/qwen3-embedding-0.6b";
  const [gd, gdMs] = await timed(() => run(G, { input: D.map((t) => "title: none | text: " + t) }));
  const [wd, wdMs] = await timed(() => run(W, { documents: D }));
  const gq = [], wq = [], gMs = [], wMs = [];
  for (const q of Q) {
    const [g, a] = await timed(() => run(G, { input: ["task: search result | query: " + q] }));
    const [w, b] = await timed(() => run(W, { queries: [q] }));
    gq.push(g[0]); wq.push(w[0]); gMs.push(a); wMs.push(b);
  }
  return { corpus: "%s", gemma: enc(gq, gd), qwen: enc(wq, wd), ms: { gemmaDocs: gdMs, qwenDocs: wdMs, gemma: gMs, qwen: wMs } };
}
"""
def fnv(s):
    h = 2166136261
    for c in s:
        h = ((h ^ ord(c)) * 16777619) & 0xFFFFFFFF
    return h
for c in sorted({d["corpus"] for d in data["docs"]}):
    ds = [d["text"] for d in data["docs"] if d["corpus"] == c and d["cur"]]
    qs = [q["text"] for q in data["queries"] if q["corpus"] == c]
    js = lambda xs: "[\n" + ",\n".join(json.dumps(x, ensure_ascii=False) for x in xs) + "\n]"
    (here / "calls" / f"{c}.js").write_text(JS % (js(ds), js(qs), fnv("\n".join(ds) + "\n" + "\n".join(qs)), c, c))
