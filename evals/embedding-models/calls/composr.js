async () => {
  const D = [
"Smaller objective README defect: the README shows the git-hook templates and says they're 'exactly what install-hooks writes', but the shown templates omit the `# managed by composr install-hooks` marker line that the real constants (src/main.rs, HOOK_MARKER) write as line 2 — the marker is load-bearing (it's how re-running install-hooks recognizes and overwrites its own hooks).",
"VERDICT: the content hash must match composer's PHP-specific key normalization + serialization to be compatible — a plain byte hash mismatched. composr had to implement a PHP-compatible composer.json content hash.",
"After the first run, zip extraction (~14s, parallelized via rayon) DOMINATES cold-cold wall-clock — bound by disk metadata throughput and the largest single archive. Classmap walking is off the critical path once the cache is warm.",
"HARD correctness bar: composr's output (vendor tree, autoload bootstrap, packages.php, plugin artifacts) must be BYTE-EQUIVALENT to composer's, verified by golden tests against a real composer in the integration suite.",
"composr deliberately targets the COLD-START install path — the dist-download + autoload- bootstrap + Laravel package:discover that composer spends ~30-70s on — not a general composer reimplementation. It speeds up the slow parts and defers the rest.",
"Hybrid mode: composr does NOT reimplement composer's EventDispatcher. When a script event contains a class-method handler (Foo\\Bar::baz), it shells out to `composer run- script <event>` for that one event — correctness over coverage.",
"composr generates the full autoload bootstrap natively when missing (autoload.php, ClassLoader.php, autoload_real.php, autoload_static.php, the four data files, platform_check.php, LICENSE), and bundles composer/composer's InstalledVersions.php (MIT). When the bootstrap is already in place it fast-paths and just patches the classmap.",
"Two narrowing exceptions handle Laravel natively: ComposerScripts::postAutoloadDump (the known clearCompiled handler) is skipped, and `@php artisan package:discover` is replaced by native `composr discover`. When those fire and the rest are plain shell/php, post- autoload-dump runs with ZERO composer subprocesses.",
"VERDICT: pest-plugin is NOT inert. Without writing vendor/pest-plugins.json, Pest's runtime Loader returns [] and EVERY Pest plugin (Coverage, Bail, Cache, Retry, Snapshot, Parallel, pest-plugin-arch, …) SILENTLY no-ops. composr had to natively replicate the codegen.",
"composr classifies composer-plugins three ways: NATIVELY-REPLICATED (pest-plugin, tbachert/spi — byte-equal codegen ported to Rust, gated on config.allow-plugins), INERT (install files only — php-http/discovery, pest sub-plugins, phpstan/extension- installer), and UNKNOWN (force a per-event `composer run-script` delegation). `--strict- plugins` refuses any plugin in the lock.",
"composr's trajectory: a one-shot `dump-autoload -o` speedup -> a full lock-driven `composer install` replacement (native autoload + Laravel discover) -> native plugin replication -> a published 1.0 crate. The unchanging throughline: kill cold-start composer subprocess calls while staying byte-equivalent to composer.",
"When it grew past dump-autoload the tool was renamed autoload-dumpr -> composr ('vowels not included'); the bare `composr` command stays an alias for `dump-autoload` for back- compat, and the autoload-dumpr binary alias was dropped at 0.3.0.",
"Current scope: a PUBLISHED 1.0 crate on crates.io with publish-on-tag CI — a production tool that installs two real production-shape Laravel codebases byte-equivalently to composer, with 0 composer subprocess calls on a cold install.",
"Extraction dropped the huge/small partition for a single LPT par_iter, and further trims overhead: dedup parent mkdirs, skip chmod for 0o644 entries, async-trash old install dirs in a detached child.",
"Two classmap caches stack: a PER-PACKAGE shared cache keyed (package_name, dist.reference) at $XDG_CACHE_HOME/composr/classmap/... that survives `rm -rf vendor`, and a PER-FILE mtime cache (vendor/composer/.classmap-cache.bin) for the root + uncacheable (path/no-reference) packages. Together a changed-one-file install is sub- second.",
"VERDICT: FALSE. The default for UNKNOWN plugins is to DELEGATE each lifecycle event to `composer run-script` (so their subscribers fire) — not to install them as inert files. The README's own 'Plugin policy' section says exactly this; the parenthetical on the `--strict-plugins` line contradicts it and the code (src/install.rs unknown-plugin delegation path)."
];
  const Q = [
"what is slowest on a fresh install",
"does it reimplement every script event or call the original tool",
"composer.json content hash mismatch",
"how close must the output be to the original tool",
"what happens to an unrecognised plugin",
"pest plugins stop working after install",
"cache that survives deleting vendor",
"old name of the project before the rename",
"install-hooks HOOK_MARKER README",
"parallel zip unpacking, thread partitioning",
"windows support and path separators",
"private repository authentication tokens",
"how do we handle git submodules",
"react component re-renders"
];
  let h = 2166136261;
  for (const c of D.join("\n") + "\n" + Q.join("\n")) { h = Math.imul(h ^ c.codePointAt(0), 16777619) >>> 0; }
  if (h !== 3708367650) return { corpus: "composr", error: "text differs from the file", hash: h };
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
  return { corpus: "composr", gemma: enc(gq, gd), qwen: enc(wq, wd), ms: { gemmaDocs: gdMs, qwenDocs: wdMs, gemma: gMs, qwen: wMs } };
}
