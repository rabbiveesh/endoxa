async () => {
  const D = [
"perl-lsp is four layers, data flows DOWN only: LSP adapter (symbols.rs/backend.rs) -> cross-file (module_index/_resolver/_cache) -> builder (builder.rs) -> data model (file_analysis.rs).",
"VERDICT (soundness review, fixed 2026-06-03): the coarse memo key was UNSOUND. ReturnExpr::Receiver substitutes the FULL receiver, so one shared MethodOnClass{Parent, m} attachment reached with ClassName('Foo') then ClassName('Bar') served Foo's memoized answer to Bar — a SILENT wrong type. The cycle-guard could share the coarse key (collision→None, conservative) but a memo returning a substantive value on it could not. Fix: key the receiver on full structural identity.",
"CodeRef carries a return_edge so sub-literal callable types survive variable rebinding; `\\&foo` and `$cb->()` are first-class typed expressions.",
"VERDICT: FALSE — no such bug. key_for_sort normalizes BOTH FileKey::Path(p) and FileKey::Url(u) to the same PathBuf (u.to_file_path(), falling back to PathBuf::from(u.as_str())), so Url/Path for one file sort ADJACENTLY and file_key_eq (also via key_for_sort) treats them equal; dedup_by removes them correctly.",
"README.md states `cargo test  # 317 unit tests`, but the figure is stale: `cargo test -- --list` enumerates far more (~801 reported by a sweep). A hardcoded count in prose drifts the moment a test is added — a TRUE observation that the documented number is wrong.",
"Bag invariant: mirror facts between attachments via Edge(target), NEVER re-push a materialized InferredType onto an edge-reachable attachment as a 'cache' — the registry's edge-chase IS the canonical flow; a parallel materialized store drifts.",
"perl-lsp degrades gracefully on broken parses: it recovers structural declarations from tree-sitter ERROR nodes and keeps a STABLE outline across parse degradation — because mid-typing you routinely bork the tree.",
"Framework intelligence ships as bundled Rhai plugins with EMIT hooks (on_use / on_function_call / on_method_call — parse-time, declarative, return Vec<EmitAction>) and QUERY hooks (on_signature_help / on_completion — cursor-time, imperative). Plugin sources are fingerprinted, so editing one invalidates the cross-file cache.",
"VERDICT: guessing a dispatch target when the invocant is unresolved produced WRONG go- to-definition jumps. NAV now records an HONEST-MISS instead — a wrong jump is worse than no jump, so 'best-effort guess' was actively harmful.",
"VERDICT: FALSE. The fold has a `debug_assert!` (dev-only) AND a separate unconditional `if iters >= MAX_FOLD_ITERATIONS { eprintln!(\"...bailing out...\"); break; }` that runs in RELEASE too — the code's own comment even calls it 'the all-builds safety net'. CLAUDE.md's 'debug-only' contradicts the code and the code's comment.",
"Navigation stores a resolved dispatch-target edge on MethodCall refs (invocant->target) and records an HONEST-MISS when it cannot resolve — it does not guess a target.",
"DBIC ResultSet column completion resolves through resultset_class discovery + RowOf projection emission — and the rule lives on InferredType::hash_key_class() (a property of the type), NOT a method-name allowlist like {search, find}.",
"Standing rule for tree-sitter-perl work: inspect the CST with `perl-lsp --parse <file|-->` (reads stdin with --) instead of guessing node kinds/fields.",
"VERDICT: FALSE. The stdin sentinel is a SINGLE dash: `cli_parse` does `if path == \"-\"` (src/main.rs:1105), and the binary's own usage help even prints \"(`-` reads from stdin)\" (line 150). `--parse --` would try to open a file literally named `--`. CLAUDE.md is wrong about its own debugging command.",
"perl-gen/ reads an Import::Base kit's @IMPORT_MODULES / %IMPORT_BUNDLES tables and emits a ready-to-commit Rhai plugin, so the LSP understands shop-specific `use Co::Base -Class` import boilerplate.",
"Plugin-synthesized content is owned by PluginNamespace, NOT Perl classes; cross-file lookup goes through ModuleIndex::for_each_entity_bridged_to(class, ...) — no parallel reverse indexes (the retired class_content_index / modules_with_class_content were exactly that mistake).",
"Adversarial-harvest finding (18 snippets, 36 claims, both perl-lsp and tree-sitter- perl): the underpowered model was CORRECT ~83% even on deliberately tricky code. Its errors clustered not in local reasoning but where the trap needed knowledge OUTSIDE the snippet — a skip in a different phase, a normalization in a different fn, tree-sitter's GLR conflict semantics. Failure modes seen: right-answer-wrong-mechanism (0.99 conf), under-counting work, and TWO invented-bugs-that-don't-exist (0.98/0.95 conf).",
"perl-lsp's trajectory: single-file LSP -> cross-file -> typed -> framework-aware -> extensible Rhai-plugin platform -> navigation/graph-walking platform. Each era strictly expanded scope, while a few hard rules (single tree-sitter consumer, witness-bag- canonical, no special-casing) kept the core from sprawling as features piled on.",
"VERDICT: FALSE. A not-open workspace module is scanned TWICE — once in the WORKSPACE phase (covered_paths only excludes OPEN files) and again in the DEPENDENCY phase, which has no covered_paths skip. Both phases run collect_from_analysis independently.",
"HARD RULE: all tree-sitter CST traversal happens inside build() — builder.rs is the ONLY tree-sitter consumer. Nothing else walks nodes, calls child_by_field_name, or uses TreeCursor; everyone else queries FileAnalysis.",
"Comment discipline (Veesh's, in CLAUDE.md): comments explain WHY — invariants, ordering constraints, trade-offs, ADR pointers — and NEVER narrate history ('used to be X', 'D3 added', 'the staircase deleted'). Git remembers; describe what is, not what changed.",
"HARD-WON RULE: never special-case for a particular shape — method-name allowlists, base- class equality checks, real-vs-synthetic branches, per-name lookup tables in core — you are ALWAYS wrong, because the enumerated list is always incomplete. Encode the 'wants behavior X' property on the type/value/witness itself so consumers ask the value, never the shape.",
"Current scope: a NAVIGATION / graph-walking platform — unified role-tagged FileStore + `refs_to` resolution, stored dispatch-target edges on method calls, export-surface folding (%EXPORT_TAGS), and perl-gen for Import::Base kit plugins — on top of the CLI analysis toolkit and editor distribution (VS Code auto-download).",
"Cross-file resolution is backed by a per-project SQLite cache at ~/.cache/perl- lsp/<hash>/modules.db (bincode+zstd FileAnalysis blobs, schema v9). An EXTRACT_VERSION bump triggers priority re-resolution without dropping the table; nuke it via `perl-lsp --clear-cache [<root>]`, never rm -rf.",
"VERDICT: subprocess isolation was REMOVED (#14). The IPC + serialization overhead was real and the crash-isolation worry never materialized; in-process parsing with Rayon (274-file Mojolicious in 204ms) is both faster and simpler.",
"VERDICT: partly wrong — the COUNT is right (21 out, depth=21) but the MECHANISM is wrong: with no grandparents the stack empties after 21 pops, so `while let Some(p) = stack.pop()` ends normally; the `if depth > 20 { break; }` guard NEVER fires here. Right answer, wrong reason — at 0.99 confidence.",
"Type inference has ONE source of truth: the witness bag. Production is bag.push(...); consumption is a ReducerRegistry query. There is no second source. Adding type behavior = adding a reducer; never write InferredType directly or build a parallel query helper."
];
  const Q = [
"where do we resolve modules across files, on-disk cache",
"jump to definition when the object type is unknown",
"how should code comments be written",
"who is allowed to walk the syntax tree",
"supporting web frameworks through plugins",
"why was parsing in a separate process dropped",
"single source of truth for type inference",
"hardcoding a list of method names",
"DBIC resultset column completion",
"reading source from standard input for debugging",
"does the outline survive while typing broken code",
"number of tests in the README is out of date",
"MAX_FOLD_ITERATIONS release build",
"rename refactoring across files undo",
"integration with perltidy formatting",
"debugger breakpoints support",
"memory usage limits for huge workspaces",
"preferred lunch place"
];
  let h = 2166136261;
  for (const c of D.join("\n") + "\n" + Q.join("\n")) { h = Math.imul(h ^ c.codePointAt(0), 16777619) >>> 0; }
  if (h !== 2919806985) return { corpus: "perl-lsp", error: "text differs from the file", hash: h };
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
  return { corpus: "perl-lsp", gemma: enc(gq, gd), qwen: enc(wq, wd), ms: { gemmaDocs: gdMs, qwenDocs: wdMs, gemma: gMs, qwen: wMs } };
}
