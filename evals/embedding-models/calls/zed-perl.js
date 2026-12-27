async () => {
  const D = [
"ARM64 (aarch64) and 32-bit x86 are explicitly unsupported architectures; the extension returns an error for them.",
"The `asset_name` variable is constructed WITHOUT the `.zip` suffix, but the asset lookup searches for `{asset_name}.zip`; the binary path inside the zip uses the bare asset_name as a subdirectory.",
"The Rust crate compiles to a cdylib, which Zed loads as a WebAssembly extension.",
"The Zed extension id is 'perl' and the extension name is 'Perl'.",
"The extension version in extension.toml was bumped from 0.1.0 to 0.1.1 in the last commit (f0292b8), but Cargo.toml still reads 0.1.0.",
"The vscode-oniguruma directory-copy hack (move_oniguruma_super_evil) was an incorrect workaround that the maintainer explicitly labeled evil and removed.",
"The injections.scm file may not be actively used by Zed since it still carries an nvim- treesitter comment, and Zed may require different injection syntax.",
"VERDICT: the effect is right (the pair does express 'exactly one e'), but the REASON is fabricated. There is NO separate `ee` injection rule — `ee` is simply left unhandled. The two predicates exist only because tree-sitter regex predicates can't count or use lookaheads, so 'exactly one e' needs match-at-least-one + not-match-two.",
"The language server is registered under the id 'perlnavigator-server' in both extension.toml and the Zed JSON settings key.",
"PerlNavigator is always started with a single `--stdio` argument and no special environment variables.",
"The project is MIT licensed, copyright Avishai 'Veesh' Goldman 2024.",
"After downloading a new version, the extension deletes all sibling directories that are not the newly downloaded version_dir.",
"The outline.scm only surfaces package declarations and subroutine declarations as outline items; no methods, classes, or variables.",
"Before downloading PerlNavigator from GitHub, the extension checks if `perlnavigator` is already on the user's PATH via `worktree.which()`.",
"The binary resolution strategy is: (1) check PATH via worktree.which, (2) check in- memory cache, (3) download from GitHub releases. Only the download path updates the cache.",
"From 2024-09-08 (88471b7) onward, the extension downloads PerlNavigator from GitHub binary releases instead of npm, using `zed::latest_github_release(\"bscan/PerlNavigator\")`.",
"On Windows the binary path appends `.exe`; on macOS and Linux no extension is appended.",
"The language_server_workspace_configuration method was not written by the original author; it was contributed by Yusei Ueno in PR #3.",
"The initial highlights.scm used Neovim/generic tree-sitter capture names like `@include`, `@conditional`, `@repeat` rather than Zed's namespaced forms.",
"VERDICT: wrong about the bug. Pre-011deca, asset_name DID embed '.zip' and was compared with `== asset_name`, so the asset SEARCH was correct (no '.zip.zip'). The real bug: that same '.zip'-bearing asset_name was reused to build the binary_path directory, so it looked for a literal 'perlnavigator-linux-x86_64.zip/' subdir in the archive. The fix split the extension out and appended it only in the find call."
];
  const Q = [
"does it run on Apple silicon",
"how does it find the language server program",
"leftover old downloads",
"what shows up in the symbol outline",
"perlnavigator --stdio arguments",
"version numbers disagree between manifests",
"highlight names copied from another editor",
"debug adapter configuration",
"code snippets support",
"telemetry opt out"
];
  let h = 2166136261;
  for (const c of D.join("\n") + "\n" + Q.join("\n")) { h = Math.imul(h ^ c.codePointAt(0), 16777619) >>> 0; }
  if (h !== 564768876) return { corpus: "zed-perl", error: "text differs from the file", hash: h };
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
  return { corpus: "zed-perl", gemma: enc(gq, gd), qwen: enc(wq, wd), ms: { gemmaDocs: gdMs, qwenDocs: wdMs, gemma: gMs, qwen: wMs } };
}
