async () => {
  const D = [
"The Assoc enum (used to map cursor positions through ChangeSet edits) has special AfterWord and BeforeWord variants that snap to word boundaries during insertions, in addition to the plain Before/After/Sticky variants.",
"The compiled binary is named `hx`, not `helix`.",
"The project uses CalVer (YY.MM.0) since at least version 23.03. The workspace version at HEAD is 24.7.0.",
"A ChangeSet is a sequence of three operations: Retain(n), Delete(n), and Insert(Tendril). It tracks both the required input length and the resulting output length.",
"CI runs on GitHub Actions; workflows are defined in .github/workflows/.",
"The Compositor is a layered UI system where each UI element implements the Component trait (handle_event, render, cursor, required_size). EventResult can carry a deferred Callback closure.",
"User configuration is loaded from a platform-specific config directory via `helix_loader::initialize_config_file`; there is no hard-coded path like `~/.config/helix` in main.rs.",
"New documents default to tab-based indentation; the constant DEFAULT_INDENT is IndentStyle::Tabs.",
"The Editor stores all open Documents in a BTreeMap keyed by DocumentId, and the layout tree in a separate Tree struct.",
"Synchronous hooks in helix-event run immediately on the calling thread and can modify editor state in-place. They cannot store their own state. For stateful or async needs, AsyncHook is required.",
"The correct `find_completion_range` in replace mode extends `end` by counting word chars starting from the cursor position without any skip or +1 adjustment.",
"Since July 2024 helix-lsp uses its own helix-lsp-types crate instead of the third-party lsp-types crate, giving the project control over LSP type definitions.",
"The helix-stdx crate (stdlib extensions for rope, path, and env utilities) was carved out from helix-core in January 2024.",
"Undo history is a branching tree of Revisions, not a flat stack. Each Revision has a parent index and a `last_child` pointer, enabling `:earlier`/`:later` time-travel navigation.",
"The Mode enum in helix-view has exactly three variants (Normal, Select, Insert); there is no separate Command or Pending mode unlike some other modal editors.",
"Injection layer computation is likely the dominant cost during incremental re-parse of large files with many embedded languages (e.g. HTML with embedded JS and CSS).",
"The jumplist backward-at-capacity bug was confirmed by a code review fix: `push_impl` now returns the number of entries removed from the front, and `backward` applies `saturating_sub` to keep `self.current` aligned.",
"Each View's JumpList has a fixed capacity of 30 entries. When full and a new jump is pushed, the oldest entry is silently discarded.",
"LanguageConfiguration structs are deserialized with `deny_unknown_fields`, so adding an unrecognized key to a `[[language]]` block in languages.toml causes a hard config parse error.",
"Helix is licensed under the Mozilla Public License 2.0, not MIT or Apache-2.",
"The default LSP offset encoding is UTF-16, as mandated by the LSP specification base. The OffsetEncoding enum defaults to Utf16.",
"LSP text edits are stable-sorted by start position before being applied, because some servers (notably Omnisharp) send them in reverse order and stable sort preserves equal- position edit ordering.",
"The file/symbol picker uses the nucleo crate (v0.5.0) for fuzzy matching, not a home- grown algorithm or the older skim library.",
"Each Document stores a separate Selection per ViewId, not one global selection. A document open in two splits can have independent cursor positions.",
"Backspace on an empty command-prompt line should only delete (no-op at empty), never abort the prompt",
"The backspace-aborts-empty-prompt change was wrong: the old no-op behaviour was less surprising, and Ctrl-C / Esc are sufficient abort paths",
"Corroborated by two independent observations (Cargo.toml [workspace] + the helix-* directory layout): Helix is a multi-crate Cargo workspace (helix-core / -view / -term / -lsp / -tui / ...).",
"Helix is a Cargo workspace; its members are declared in the root Cargo.toml [workspace] list (helix-core, helix-view, helix-term, helix-lsp, helix-tui, and more).",
"Helix's code is split across multiple crates: the helix-* directories at the repo root (helix-core, helix-view, helix-term, helix-lsp, helix-tui, ...) are the workspace's member crates.",
"Diagnostics display should use a single global handler; non-focused views should simply not apply cursor-line-specific rendering",
"Each View currently carries its own DiagnosticsHandler because a global handler would require an entity-component refactor of View and Document that is too large to do now",
"Helix should fully comply with the LSP spec for line terminators (\\n, \\r\\n, \\r only), mapping positions correctly for all LSP servers",
"Helix does not fully comply with the LSP spec for line terminators because its unicode- linebreak feature recognises additional line-break characters beyond \\n/\\r\\n/\\r",
"Helix communicates with language servers by spawning each server as a child process and driving the JSON-RPC protocol asynchronously over the process stdin/stdout pipes",
"Helix uses the ropey crate as its sole text-storage data structure; text is never stored as a plain String or byte Vec during editing",
"Selections are the primary editing construct in helix: even a single cursor is an empty single-range Selection with anchor and head positions",
"Helix uses tree-sitter with incremental re-parsing on every edit: edits are translated to InputEdit structs and the tree is updated in-place rather than re-parsed from scratch",
"The helix-core data model is: documents are Ropes; edits are ChangeSets composed of Retain/Delete/Insert operations; the Selection is a non-empty list of (anchor,head) Ranges with gap indexing; and all three are unified into Transactions for atomic application.",
"Helix's LSP integration sorts server edits into start-position order (stable since 2024-07), uses UTF-16 offset encoding by default, and owns its own lsp-types crate (helix-lsp-types) since July 2024 for long-term LSP protocol control.",
"The correct implementation of `RopeSliceExt::starts_with` slices the first `text.len()` bytes (not `len - text.len()`) and compares to the input `text`.",
"Text content is stored as a ropey::Rope with SIMD acceleration enabled. helix-core re- exports it directly: `pub use ropey::{Rope, RopeBuilder, RopeSlice}`.",
"Since December 2023 the project has a formal async hook/event system in the helix-event crate, replacing ad-hoc polling patterns for LSP completion, signature help, etc.",
"Range anchor and head positions use gap (between-char) indexing: index 0 is before the first char, index N is after the last char. Ranges are inclusive-left, exclusive-right.",
"A Selection always contains at least one Range (the primary). The SmallVec is allocated inline for the common single-selection case.",
"The Syntax struct stores injection layers in a HopSlotMap keyed by LayerId. The root layer is always present; child injection layers are added for embedded languages.",
"The Tendril type used in ChangeSet Inserts is SmartString<LazyCompact>, not the tendril crate. This provides inline small-string optimization.",
"A Transaction combines a ChangeSet with an optional explicit Selection override. Applying a Transaction only changes the Rope content; it does NOT automatically update the Selection.",
"Query cursors are limited to 256 matches (`TREE_SITTER_MATCH_LIMIT = 256`) to prevent catastrophic backtracking in complex queries on large files.",
"Tree-sitter parses are capped at 500ms (500,000 microseconds). If the timeout fires, the parse aborts and the syntax tree is left in a partial state.",
"The tree-sitter Parser is stored as a thread-local RefCell (PARSER), not in any shared state. This avoids locks but means the parser is single-use per thread."
];
  const Q = [
"name of the executable",
"how are releases numbered",
"how does undo work",
"how many jumps are remembered per window",
"unknown key in languages.toml",
"which character encoding do language server positions use",
"fuzzy file finder library",
"tabs or spaces by default",
"can a selection be empty",
"time limit for parsing big files",
"TREE_SITTER_MATCH_LIMIT",
"data structure holding the buffer text",
"what should backspace do on an empty prompt",
"same file open in two splits, separate cursors",
"where does the user config file live",
"hooks that need to keep state between events",
"does applying an edit move the cursor",
"servers sending edits in reverse order",
"remote editing over ssh",
"plugin scripting language",
"spell checking",
"mouse scroll speed setting",
"customer invoice due dates"
];
  let h = 2166136261;
  for (const c of D.join("\n") + "\n" + Q.join("\n")) { h = Math.imul(h ^ c.codePointAt(0), 16777619) >>> 0; }
  if (h !== 2256580716) return { corpus: "helix", error: "text differs from the file", hash: h };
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
  return { corpus: "helix", gemma: enc(gq, gd), qwen: enc(wq, wd), ms: { gemmaDocs: gdMs, qwenDocs: wdMs, gemma: gMs, qwen: wMs } };
}
