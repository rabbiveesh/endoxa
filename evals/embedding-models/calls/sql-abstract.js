async () => {
  const D = [
"The `array_datatypes => 1` constructor option changes the meaning of arrayrefs in INSERT/UPDATE: they are passed directly to DBI as array-type bind values instead of being interpreted as `[$sql, @bind]` literal SQL.",
"If the first element of an arrayref value is `-and` or `-or`, it overrides the logic for that list: `{ col => ['-and', {'>'=>1}, {'<'=>5}] }` generates `col > ? AND col < ?`.",
"Passing an arrayref as the value of a WHERE hash key generates OR-joined conditions: `{ col => ['a','b'] }` yields `col = ? OR col = ?`.",
"Since August 2024 (commit be2ee60), `belch` and `puke` are method-style calls (`$self->belch(...)`) not plain function calls. Old code calling them as `belch(...)` still works due to the blessed-object check at the start.",
"`-between` requires exactly an arrayref of two defined values, or a single scalar/arrayref literal. Any other combination (one value, three values, undef in the pair) throws a fatal error.",
"SQL::Abstract has multiple DBIx::Class-specific compatibility shims: detecting `$class->isa('DBIx::Class::SQLMaker')` to set special flags like `warn_once_on_nest`, `disable_old_special_ops`, and a custom `select.where` clause renderer.",
"A reference-to-arrayref (\\[\\$sql, @bind]) embeds literal SQL with placeholders: `{ col => \\[\"= func(?)\", $val] }` yields `col = func(?)` with $val bound.",
"An empty arrayref value `{ col => [] }` generates the SQL false literal (default `0=1`), not broken SQL or an error.",
"VERDICT: inverted. _dwim_op_to_is() returns 0 for an inequality op, and the ternary is `... ? sqlfalse : sqltrue`, so 0 selects sqltrue — an empty `!=` array generates SQL TRUE (1=1), not FALSE. (The result is unintuitive, but the opposite of the claim.)",
"The sole public API entry point is lib/SQL/Abstract.pm; all other files under lib/ are helpers, formatters, or test utilities.",
"The v2 extension system allows registering custom expanders (expr->AQT) and renderers (AQT->SQL) per node type, op, or clause via `expander()`, `op_expander()`, `clause_expander()`, and their wrap_ variants.",
"A hashref with more than one key in the WHERE position is always treated as AND regardless of the `logic` constructor option.",
"The `case => 'lower'` constructor option likely causes ALL SQL keywords to be lowercased, not just a subset.",
"The `convert` option wraps both the column identifier AND the bind value in the specified SQL function, enabling symmetric case-insensitive comparisons.",
"The `-in` operator takes an arrayref: `{ col => { -in => [1,2,3] } }` yields `col IN (?,?,?)`. An empty arrayref generates sqlfalse (0=1); `-not_in => []` generates sqltrue (1=1).",
"Before v1.75, SQL::Abstract silently generated incorrect SQL when an -in list contained undef. This was a known incorrect behavior.",
"Using a multi-element arrayref with an inequality operator (!=, <>) without `-and` generates a warning because it produces an always-true 1=1.",
"SQL::Abstract has an injection_guard check that throws an exception if a function name or unquoted column name matches a regex containing semicolons or `GO` keywords.",
"When insert() or update() is given a hashref, keys are sorted alphabetically to produce deterministic SQL and bind order. The `values()` method returns binds in the same sorted order.",
"The module is dual-licensed under the same terms as Perl itself (Artistic License or GPL), as declared in Makefile.PL.",
"The Perl package is SQL::Abstract, version 2.000001 as of the latest release.",
"The `-nest` operator is deprecated and should not be used in new code. It was undocumented in 2010 and emits a warning when used.",
"When a scalar-ref (literal SQL) is passed to `-in`, the module strips outer parentheses before re-wrapping them to avoid double-parens that confuse SQLite (`col IN ( (SELECT ...) )` vs `col IN (SELECT ...)`).",
"VERDICT: FALSE — it does the OPPOSITE. _open_outer_paren iteratively STRIPS outer parens: it matches `^\\s*\\((.*)\\)\\s*$` and sets sql=inner, repeating until no full wrapper remains, so `(SELECT id FROM t)` becomes `SELECT id FROM t`. The name means 'opening up' (unwrapping), never adding.",
"In SQL::Abstract v1.x, hashrefs in WHERE clauses used OR as the default inter-key logic (matching the constructor default `logic => 'OR'`).",
"From 2019 onward, SQL::Abstract adopted an internal expr->AQT (Abstract Query Tree) two- phase architecture: expand_expr() produces a normalized AQT, render_aqt() turns it into SQL+bind.",
"The `quote_char` option accepts either a single character (used on both sides) or an arrayref of two characters [left, right] for databases like SQL Server that use `[column]` style quoting.",
"Arrayref values in WHERE clauses are joined with OR by default.",
"The `equality_op`/`inequality_op` regex pair is a temporary quickfix introduced in 2007/2008 that should eventually be replaced by a more seasoned API, but has not been.",
"Guarding against parentheses in column names inside injection_guard would break many existing user hacks and is therefore not safe to add.",
"The injection_guard should detect parentheses in column names to prevent SQL injection via crafted column-name strings.",
"SQL::Abstract ORDER BY only supports -asc/-desc; no NULLS placement control is provided.",
"Despite being ISO/ANSI SQL, NULLS FIRST/LAST is not supported by enough databases to include in the default SQLA behavior; the feature should be reverted.",
"The `case` option uses an inverted boolean: a truthy `case` means lowercase SQL, and the absence of `case` (or any non-'lower' value) means uppercase SQL.",
"The SQL literals for boolean true and false default to '1=1' and '0=1' respectively, and are configurable but unlikely to change in typical usage.",
"Unconditional parenthesis unrolling in unparse() makes exact roundtrip testing impossible without monkey-patching, representing accumulated technical debt.",
"Automatic parenthesis unrolling in SQL::Abstract::Tree's unparse() is necessary for pretty-printing and should run unconditionally.",
"Calling `_recurse_where` in scalar context is deprecated and emits a warning. DBIx::Class historically did this; the behavior is preserved but discouraged.",
"The consistent rule throughout SQL::Abstract is: arrayrefs = OR, hashrefs = AND. This is the single mental model that explains all WHERE clause behavior, with `-and`/`-or` modifiers as the escape hatch.",
"There are two forms of literal SQL: bare scalarref `\\$sql` (no bind, no injection protection) and ref-to-arrayref `\\[$sql, @bind]` (with bind values). Both bypass the injection_guard. The `-value` and `-ident` operators are the safe alternatives for column comparisons.",
"The canonical upstream repository is at https://github.com/dbsrgits/sql-abstract.git (GitHub mirror of shadowcat.co.uk git).",
"A scalar reference (\\$sql) in a value position injects literal SQL without placeholders: `{ col => \\\"NOW()\" }` yields `col = NOW()`.",
"Before October 2019, calling `$sqla->expander('name')` (singular, one arg) as a read operation silently fell through to the plural setter path and did nothing useful instead of returning the current value.",
"The coderef comparison using `ne` in subclass detection was buggy — commit de47ae7 fixed subsequent errors caused by the f8769bf refactor, revealing the ne comparison was fragile and led to mistakes.",
"A hashref value of undef generates `IS NULL`: `{ col => undef }` yields `col IS NULL`. Similarly `{ col => {'!=', undef} }` yields `col IS NOT NULL`."
];
  const Q = [
"filter by a list of values, any may match",
"how to write a null check",
"empty list in a where condition",
"range query with only one bound",
"raw SQL fragment with bound values",
"protection against malicious column names",
"order of columns in generated insert statements",
"sorting with nulls at the end",
"SQL Server square bracket identifiers",
"postgres array columns",
"-nest operator",
"adding a custom operator or syntax",
"not equal to several values always true",
"connection pooling",
"window functions partition by",
"database migrations",
"query timeout",
"kubernetes deployment rollout"
];
  let h = 2166136261;
  for (const c of D.join("\n") + "\n" + Q.join("\n")) { h = Math.imul(h ^ c.codePointAt(0), 16777619) >>> 0; }
  if (h !== 1017580841) return { corpus: "sql-abstract", error: "text differs from the file", hash: h };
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
  return { corpus: "sql-abstract", gemma: enc(gq, gd), qwen: enc(wq, wd), ms: { gemmaDocs: gdMs, qwenDocs: wdMs, gemma: gMs, qwen: wMs } };
}
