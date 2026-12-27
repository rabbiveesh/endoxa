async () => {
  const D = [
"Genuine grammar ambiguities (e.g. preinc vs postinc, both prec 24) are resolved at PARSE TIME via declared GLR conflicts, not by structural exclusion: because `_term` includes `preinc_expression`, the parser DOES attempt `++$x` as a postinc whose operand is the preinc, and that branch just fails when no trailing `++` arrives. tree-sitter has NO rule-order tiebreaker — a same-precedence conflict with conflicting associativity is a build error, not a silently-ordered choice.",
"VERDICT: FALSE — not a bug. The 23-line comment at scanner.c:240 documents the overwrite as INTENTIONAL graceful degradation. HEREDOC_START needs no re-arming because the FSM is already in heredoc mode (START was set when count first hit 1); overflow just retargets the final terminator. Bounded-but-wrong by design, no desync.",
"VERDICT: FALSE on the tiebreaker. tree-sitter has NO rule-order tiebreaker anywhere. A single active reduce's associativity resolves a shift/reduce cleanly, but if two same- precedence alternatives with conflicting associativity are both active reduces, the `_ => {}` arm in build_parse_table.rs fires (does nothing) and the conflict is left UNRESOLVED — a grammar build error, not an order-decided pick.",
"VERDICT: the conclusion is right but the reasoning is FALSE. postinc_expression is NOT structurally impossible for `++$x`: since `_term` includes `preinc_expression`, the GLR parser actively pursues a postinc whose operand is the whole preinc `++$x`, waiting for a trailing `++`/`--`; it fails only because none arrives. The conflict declaration at line 197 exists precisely because the ambiguity is real and must be resolved at runtime.",
"The external scanner queues pending heredocs in a bounded FIFO (HEREDOC_QUEUE_MAX = 8). On overflow it deliberately OVERWRITES the last slot rather than dropping — a DOCUMENTED graceful degradation: the first MAX-1 bodies parse correctly, the last greedily swallows the overflow (wrong but BOUNDED), and code after the block stays in sync. HEREDOC_START is primed only when the first heredoc is enqueued (count==1).",
"tree-sitter-perl is the tree-sitter grammar for Perl: a generated parser from grammar.js plus a hand-written C external scanner (src/scanner.c) for the context-sensitive bits (heredocs, POD, quote-like, regex). perl-lsp is built on it (via the ts-parser-perl crate)."
];
  const Q = [
"too many heredocs on one line",
"how does the parser choose when two rules tie",
"editor folding queries"
];
  let h = 2166136261;
  for (const c of D.join("\n") + "\n" + Q.join("\n")) { h = Math.imul(h ^ c.codePointAt(0), 16777619) >>> 0; }
  if (h !== 165662466) return { corpus: "tree-sitter-perl", error: "text differs from the file", hash: h };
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
  return { corpus: "tree-sitter-perl", gemma: enc(gq, gd), qwen: enc(wq, wd), ms: { gemmaDocs: gdMs, qwenDocs: wdMs, gemma: gMs, qwen: wMs } };
}
