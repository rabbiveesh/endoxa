async () => {
  const D = [
"The ADVANCE_C macro both calls lexer->advance and updates the local variable 'c' to lexer->lookahead as a side effect.",
"TOKEN_DATA_SECTION must be checked before TOKEN_START_COMMAND in the scanner because inside a begin_paragraph the grammar expects _data_section first, and '=end' at column 0 would otherwise be consumed as a new command paragraph.",
"The grammar entry point is grammar.js; it defines all rules and declares the 10 external tokens consumed by scanner.c.",
"E<...> is parsed as a distinct escape_sequence node (not interior_sequence) because its content is a plain entity name or number, not nested POD markup.",
"The generated C parser (src/parser.c and src/grammar.json) is .gitignored; developers must run 'npx tree-sitter generate' after grammar changes.",
"Nesting interior sequences beyond 8 levels is silently mishandled: chevron_count_top returns 1 (not the actual opening count) for depth >= MAX_NESTED_CHEVRONS.",
"=cut probably causes the parser to stop consuming POD nodes when embedded in a Perl source file, but the grammar comment says 'we don't really stop at =cut'.",
"at_end_command() peeks forward using lexer->advance without calling mark_end first, which means the consumed characters are not rolled back; callers must have already called mark_end if they care about the token boundary.",
"The project is licensed under Artistic-2.0 (not MIT); it was originally started without any formal license file.",
"Interior sequences support multiple opening chevrons (e.g. C<< inner->arrows >>) where the closing delimiter must be the same number of '>' chars.",
"=over/=item/=back are NOT nested into a list sub-tree; they appear as sibling command_paragraph nodes at the top level of the pod tree.",
"The scanner intentionally allows a =cmd directive to follow a plain paragraph without an intervening blank line, even though the POD spec requires one.",
"The scanner deliberately accepts commands that are not preceded by a blank line because so many real-world POD documents omit the blank line",
"Per the POD specification, a blank line is required before a command paragraph (=head1, =over, etc.) that follows a plain paragraph",
"The `_content` rule uses `repeat1` (not `repeat`) to guarantee at least one content token; empty content is structurally absent, not an empty node",
"POD parsing requires an external scanner (not pure grammar rules) for line-level disambiguation of paragraph types",
"=over/=item/=back can be structured as a nested indented_block sub-tree in the grammar",
"Nesting =over/=item/=back in a sub-tree is wrong because POD can split these directives across sections when embedded in a Perl file",
"The maximum tracked nesting depth for multiple-chevron interior sequences is exactly 8, stored as a fixed-size stack in LexerState",
"This scanner uses a recurring pattern to prevent infinite loops: whenever it might emit a zero-width token, it either returns false or sets a guard flag (did_zw_data) to refuse the second emission.",
"The repository is named tree-sitter-pod and lives under the tree-sitter-perl GitHub org.",
"The Rust crate is named ts-parser-pod, not tree-sitter-pod.",
"In January 2023 the grammar only handled specific named paragraphs (=head1..=head6, =over, =item, =back, =encoding) as distinct typed nodes; any other =cmd was unparsed.",
"Before March 2026 the grammar had no support for =begin/=end data regions or =for paragraphs.",
"A run of '>' characters shorter than the opening count does NOT close the interior sequence; only an exact count (or more) closes it.",
"The assumption that verbatim paragraphs were correctly excluding interior sequences was wrong before 2023-02-25; the scanner emitted INTSEQ_LETTER unconditionally on any uppercase letter followed by '<'.",
"Verbatim paragraphs (lines starting with whitespace) do not parse interior sequences; B<bold> inside a verbatim block is treated as literal text.",
"An empty =begin/=end block (no content between the two delimiters) would cause an infinite loop because TOKEN_DATA_SECTION could be emitted zero-width on every scan call.",
"If TOKEN_CONTENT_PLAIN is emitted at the start of a line beginning with '=' (with got_plain=false), tree-sitter will spin forever because it receives a zero-width token at the same position."
];
  const Q = [
"parser hangs forever on empty content",
"formatting codes inside code blocks",
"are lists nested in the tree",
"missing blank line before a directive",
"do I commit the generated parser",
"crates.io package name",
"C<< code >> with double brackets",
"exporting to HTML",
"performance benchmarks on large documents"
];
  let h = 2166136261;
  for (const c of D.join("\n") + "\n" + Q.join("\n")) { h = Math.imul(h ^ c.codePointAt(0), 16777619) >>> 0; }
  if (h !== 1713788585) return { corpus: "tree-sitter-pod", error: "text differs from the file", hash: h };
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
  return { corpus: "tree-sitter-pod", gemma: enc(gq, gd), qwen: enc(wq, wd), ms: { gemmaDocs: gdMs, qwenDocs: wdMs, gemma: gMs, qwen: wMs } };
}
