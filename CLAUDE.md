# endoxa — repo guide for Claude

**endoxa** is a *belief*-based agentic memory: it stores **beliefs** (propositions held with
provenance, an epistemic envelope, and justification edges) rather than facts. The canonical "fact"
is never stored — it is the output of an **agentic reduction** over a context-resolved neighborhood
of beliefs, computed *relative to a world* (a git-like frontier of the belief DAG). Public repo:
`github.com/rabbiveesh/endoxa` (renamed from `agentic-memory`; the CLI/crates/store still use the
old name on disk). Dual-licensed MIT OR Apache-2.0.

The load-bearing rule: **the layout is never the storage.** L0 belief files are the only source of
truth; every index/neighborhood/reduction above them is derived and disposable.

## Layer model (deps point downward only; L0 imports nothing)

```
L5 Surfacing       inject-to-agent · show-to-human
L4 Reduction cache (world, context-sig, input-heads) → reduced output   [disposable]
L3 Reduction       agentic: neighborhood → consensus belief (LLM reducer)
L2 Neighborhood    (context, world, indices) → belief-set   ← the "lens" layer
L1 Indexing        embeddings · temporal · author · edge-graph   [derivable]
L0 Belief Log      append-only Merkle DAG · provenance · justification  [SOURCE OF TRUTH]
```

## Where things live

- **`crates/memory-core`** — the deterministic, no-LLM heart. `Graph` (THE backend seam; fields
  private, all access via `iter/content/relations/by_id/get/current_content/adjacency`),
  `Belief::parse` (hand-rolled zero-dep frontmatter parser), `EdgeKind` + `Semantic` registry, and
  **`defeated()`** — the frontier resolver (alternating fixpoint; two defeat modes: `supersedes` is
  monotonic version-chain, `adjudicates`/`retracts` are non-monotonic verdicts → verdict-of-a-verdict
  reinstates). **Worlds machinery**: `World` + `defeated_with(suppress)`/`defeated_in(world)`
  (suppress-then-refixpoint — V3's load-bearing op), `as_of(txn_time)` (bitemporal replay),
  `frontier_flips` (world/relive diff). The `Linker` trait + value types live here (impls in
  `memory-consolidate`).
  - `src/bin/eval.rs` — deterministic keystone eval: frontier vs naive refuted-list (no LLM).
  - `src/bin/recall.rs` — recall harness.
- **`crates/memory-cli`** (`mem`) — the user surface. Subcommands: `remember`, `recall`, `expand`,
  `ask` (the one LLM-on-read path), `forget` (reified `retracts` edge, non-destructive), `promote`
  (lift a branch's beliefs into repo canon), `scope [adopt|rename|unrename|renames|join|leave]` (scope = typed tags, `src/context.rs`,
  `docs/design/scopes.md`: a belief has a home `scope` + `also_in` tags — `product:`/`machine:`/`toolchain:`/
  `repo:`/`repo:@branch`/`global` — and shows where ANY tag is active; `remember --scope`, the prejudge
  picks otherwise; other branches are soft (discounted, their defeats shown as `⚑` contests) in reads,
  strict in edge-writing passes; `plan [resolve]` (`src/plan.rs`: open leads from Claude Code plans (Task tools, TodoWrite,
  ExitPlanMode, and the desktop app's `update_plan`, whose `advance`/`done`/`start` calls refer to
  positions in the list kept per session), fed by the plugin in `plugins/endoxa` via `mem plan hook`; investigative plan items → `lead`/`hypothesis`
  beliefs, closing one asks once for its outcome, `resolve` supersedes the lead with a dead end/finding/drop;
  steps stay in `.plan-state.json`); repo id = main checkout name via the git
  common dir; `adopt` maps old per-worktree ids through `scope-aliases.json` in the store; `rename <old> <new>` makes two repo ids one, as a `renamed-to`
  edge-belief between the scope names (`Graph::renames`, resolved in `home_scope`); `src/promote.rs`
  also holds the worker's auto-promotion pass: reads in a repo kick `mem __worker --promote` every
  `worker.promote_interval_mins`, merged branches promote, closed/gone ones are mentioned once;
  merge evidence lives in `memory_onboard::MergeIndex`; `MEM_NO_GH=1` = local git only), `consolidate` (LLM judge draws edges; detached by
  default, `--fg` = inline), **`sweep`** (V8 staleness sweep: double-verified auto-supersession over
  unlinked near-duplicate pairs; verdict ledger makes vetoes durable), `reduce`
  (duplicate `same-as` fold), `dream` (REM/novelty bridge pass), `review` (frontier-adjudication queue
  for candidate `depends_on`), `link <s> <kind> <o>` (author a durable `frontier@1` edge), `debt`
  (known-debt query + `blocked_on` auto-resurface), `onboard [--tier2]`, **`world [list|show|diff]`**
  (parallel realities from `worlds.json` in/beside the store — corpus format verbatim), **`relive
  <as-of-time>`** (bitemporal replay diffed vs now), **`ask --world <w>`** (world-relative reduction:
  suppress→refixpoint + the world's assumption threaded into the prompt), `worker [--now]` (the lazy
  background tier, `src/worker.rs`: writes trip a due-check that kicks a detached `mem __worker` —
  consolidate + weekly dream piggyback + daily V8 sweep piggyback; `recall`/`ask` surface a one-line summary; every pass is
  metered into `.worker-metrics.jsonl` — wall/chat/embed costs via `memory_embed::counters()`, BOTH
  chat providers included; kill switch `MEM_NO_BG=1` / `worker.enabled=false`). Runs per-invocation in a repo
  so it sees LOCAL git state → derives the active scope. Commands print the next step (legible without
  docs). `src/bin/eval-qa.rs` is the **template harness** for any corpus+LLM evaluation.
  `src/bin/eval-worlds.rs` is the **worlds keystone**: deterministic V3-reachability re-proof over
  every worlds.json corpus (CI-able, no LLM), plus `--llm` for the N6 fixture-divergence graduation gate.
- **Recall ranking** (`rank()` in main.rs + `memory_core::keyword`): score = nomic cosine + `recall.keyword`
  (0.15) × BM25 scaled to the query's best match, over claims tokenized with identifier splitting
  and a light stem. The floor and the elsewhere bar still judge plain cosine. Without embeddings the
  same BM25 is the lexical fallback. Hook auto-recall (`hooks::quick_recall`) stays cosine-only: its
  bars are absolute and were calibrated on cosine.
- **`mem serve`** (`src/serve.rs`) — the memory viewer: a dependency-free HTTP API over the store
  (scoped reads like `recall`, `?aud=` view-as, `reach=all` outside a repo) plus the bundled web UI.
  Viewer writes go through `remember_core` (prejudge included) as `human:<MEM_AUTHOR|git user.name>`,
  source `viewer`, optionally with a durable edge to the memory being inspected. Loopback by default;
  any other host needs `MEM_SERVE_TOKEN`. `remember_core`/`recall_core` in main.rs are the shared
  cores the CLI and the viewer both call (`ask_core` too). Reads take `?world=`/`?as_of=`. With `MEM_URL`
  (+ `MEM_TOKEN`) set, `mem` is a thin client of a hosted `mem serve` (`src/client.rs`: remember, recall,
  expand, ask, rate, world; place in `X-Mem-Context`). See `docs/design/viewer.md`.
- **`/mcp`** (`src/serve/mcp.rs`, `src/serve/oauth.rs`, `docs/hosting.md`): the hosted store for Claude's
  cloud sessions. Six tools (recall, expand, ask, remember, rate, status; no delete), each a synthesized
  request to the viewer API's own handler with `X-Mem-Via: mcp`, so nothing about storage or ranking
  lives there. The caller names `repo` (`owner/name`) and
  `branch`. `MEM_PUBLIC_URL` = hosted: Google sign-in for `MEM_ALLOWED_EMAILS`, for the viewer (a session cookie) and for `/mcp` (our own OAuth
  server), both hashed in `.oauth.json`, and the worker consolidates each repo recently written to
  (`worker::hosted_places`), since a server has no "here". With `MEM_IDLE_EXIT_SECS`
  it finishes due background work and exits when idle; the host wakes it on the next request. `Dockerfile` + `fly.toml` package it.
- **`mem mcp`** (`src/local_mcp.rs`): this machine's store as MCP tools on stdin/stdout, for Claude Code here. Each call runs the
  matching `mem` command in the session's folder, so nothing but the route differs. **The surface test** (`experiment = "surface"`,
  `docs/design/surface-test.md`) gives a session these tools or the command. Any text that tells an agent to run `mem` must go
  through `route::say(cli, tools)`, or the arms are told different things.
- **A hosted store in Postgres** (`docs/design/hosted.md`): a save is committed to `saves` with a job, answered, and checked,
  embedded and linked by jobs (`serve/saves.rs`, `src/backlog.rs`, `memory_store::queue()`) that outlive a server. Servers have no disk:
  read and write anything beside the beliefs through `memory_store::side(dir)`, never `fs`. `src/clean.rs` = the daily
  clean-up on its own machine, `src/export.rs` = the nightly copy to a bucket, `src/health.rs` = the `status` tool.
  `deploy/ship.sh` deploys. `touch .paused` in a store of files refuses saves while it is moved.
- **Settling** (`src/settle.rs`, `docs/design/settling.md`): `rate` hands back a memory called stale or wrong that still stands, and a recall says how to
  settle contested ones: `supersedes`, or `both_hold` when they don't clash, which retracts the `attacks` edge in the new memory's name. `/mcp` refuses a
  replacing save without `evidence` or `refs`. Nothing here may hide a memory by itself. A decision of the user's (`Belief::users_call`) is only replaced by
  the user's word: `heed_user` turns any other supersedes into `attacks`, and reads say to go by the newer side and ask the user afterwards (`settle::users_to_settle`). Draw a new kind of supersedes through it.
- **Several people, several stores** (`docs/hosting.md`, off by default): `MEM_TEAM=1` = private memories, seen by their saver only; `MEM_STORES` = several
  stores in one server, by sign-in. Who reads and which store are the thread's (`memory_store::viewing`, `within_store`; a new thread has neither, so
  hand them on). In `pg.rs` write `FROM @beliefs`, `@all_beliefs` for a whole store, and `tenant_id = @tenant` in a write: anything else is refused before it runs.
  Anything a server keeps in memory about a store is kept per `store_here()`. `mem db tenants on|off|finish` moves a database (`pg/tenants.rs`); a new
  index or key in `schema.sql` goes in its lists too. `scripts/stores` runs whole servers with several people.
- **Who waits** (`memory_store::answering()`/`waited_for()`): a request's thread has its own database connections and its own
  turns at reading (`backlog::turn()`); jobs have theirs. Never let background work use a caller's.
- **Load on a server** (`src/backlog.rs`): a call that can't get a turn in 2 s is told the server is busy and
  whether its save was stored; saves are embedded after the answer; a repeated save stores nothing new.
  `scripts/load-hosted.py <mem>` replays 44 sessions under Fly's CPU quota (needs root): run it before and after
  any change to how a server saves or recalls. `--database URL --machines 3 --cleanup --restart --outages` does it with Postgres. `--cloudflare '{…}'` takes embeddings from
  `scripts/cloudflare-standin.py` (slow calls, rate limits, a used-up allowance).
- **`crates/endoxa-ui`** — the viewer's Svelte 5 + Vite SPA in `ui/`, embedded by `build.rs`: it runs
  `npm run build` when `ui/node_modules` exists (`npm ci` once), else embeds a prebuilt `ui/dist` or
  a "UI not built" placeholder. Never fetches. `ENDOXA_UI_SKIP_BUILD=1` skips npm; `MEM_UI_DIR=<dist>`
  serves from disk for UI work (`npm run dev` proxies `/api` to port 7316).
- **`crates/memory-store`** — where beliefs live: `Files` (default) or `Pg` (`--features postgres` +
  `MEM_DATABASE_URL`, for the hosted server), chosen by `memory_store::open(dir)`. **Read and write beliefs
  and vectors only through it**, never `Graph::load_dir` or `fs::write` in `memory-cli`. `load` = whole
  graph; `gather`/`around` = a query's likeliest answers' (`Query::most`) or a belief's neighbourhood, on which `defeated()` gives the same answers
  (`memory-cli/src/gather.rs` is the caller). `mem db status|import|export|reindex|tenants`. Changing the tokenizer
  or edge semantics means bumping `DERIVED` in `pg.rs`. See `docs/design/postgres.md`.
- **`crates/memory-embed`** — embeddings (shells to `curl`; only a server, built with `postgres`, keeps connections open with `ureq` for model calls, see `model_call`) + on-disk
  vector cache (per model) + **the pluggable chat-provider seam**. `chat_json(url,model,system,user)`,
  `load_cache(dir,model)` / `save_cache`. **`Embedder::from_env()`** (`src/embed.rs`): `.docs(texts, limit)`,
  `.query(text, limit)`, `EmbedError` by what a caller can do about it, and `.tuning()`. `EMBED_MODEL` picks:
  ollama (default `nomic-embed-text`) or `cloudflare:@cf/qwen/qwen3-embedding-0.6b` (a server; `docs/hosting.md`).
  Never write a prefix like `search_document: ` or a cosine threshold at a call site: both belong to the model,
  and every threshold is in its `Tuning`. `mem embed` fills in a new model's vectors before switching to it.
  **Chat providers dispatch on the model ref** (`parse_model_ref`): `claude:sonnet` /
  `claude-code[:m]` → the Claude Code CLI (`claude -p`, tools off, neutral cwd, `CLAUDE_BIN`/
  `CLAUDE_CHAT_ARGS` env); `anthropic:sonnet|haiku|opus|<id>` → the Claude API (for servers: `ANTHROPIC_API_KEY`, else
  the Fly machine's identity traded for a short-lived token, `ANTHROPIC_FEDERATION_RULE_ID`);
  `ollama:<m>` or any bare ref (e.g. `qwen2.5:7b`) → ollama. Since every
  LLM call goes through `chat_json` and every caller reads its model from env, a provider switch
  is just e.g. `JUDGE_MODEL=claude:sonnet` / `ASK_MODEL=claude:opus` — no code changes. Embeddings
  don't go through it. `claude -p` runs in `--safe-mode`, or
  every connector on the account rides along with each call. Defaults: saves are judged by
  `claude:sonnet` (`PREJUDGE_MODEL`), background passes by `claude:haiku` (`background_judge()`,
  `JUDGE_MODEL`); why is in `docs/design/judges.md`.
- **`crates/memory-consolidate`** — Linker impls (proximity heuristic + LLM judge), Reducer
  (duplicate fold), NoveltyDreamer, the `Consolidator` (SOLE edge writer — linkers only *propose*).
- **`crates/memory-onboard`** — deterministic git-history harvest → lead files → judge-drafted claims.

## Data (for evaluation)

- **Corpora** `corpus/<name>/beliefs/*.md` — hand-authored, gold-edged belief sets for: composr (25),
  helix (56), perl-lsp (42), perl-openapi-client (41), private-crm (105, **gitignored** — private),
  robot-game (53), sql-abstract (50), tree-sitter-perl (9), tree-sitter-pod (35), zed-perl (26).
  ~442 committable content beliefs. Per-corpus embedding cache at `corpus/<name>/.embeddings.json`.
  - **`worlds.json`** (helix + composr only): `{ worlds:{name:{default?,assumption,suppress?:[slug]}},
    reduction_fixtures:[{query,neighborhood:[slug],expected_by_world:{world:text},status}] }`. A
    world suppresses defeating edges from `suppress` slugs and recomputes the frontier → parallel
    realities. `reduction_fixtures` are the GOLD divergent answers — **DEMONSTRATED 2026-08-03**:
    `eval-worlds --llm` passed 6/6 fixture×world cells with `ASK_MODEL=claude:sonnet` (blind
    LLM-judge grading; see next-experiments.md N6 for caveats). The deterministic substrate
    (dissent beliefs reachable per world) is verified in-tree by `eval-worlds` (in CI).
    Reference resolver: `corpus/_worlds.py` (NB: it is simplified — no `retracts`, and
    non-monotonic supersedes; core's `defeated()` is the truth).
  - Corpora are append-only: never patch a belief, append a correction that defeats it.
- **Real fact store** `~/.local/share/agentic-memory/beliefs/` (= `$MEMORY_DIR`, default) — the
  user's LIVE 330 beliefs + `.embeddings.json`. **READ-ONLY in experiments.** Real beliefs are
  sparser-enveloped than the corpus (mostly `asserted: null`, `source_weight≈0.8`,
  `directness: stated`), so **currency (defeated-vs-current) is the usable label there**, not asserted.

## Gold / oracle

- `g.defeated()` is the label source: a belief in it LOST a verdict / was superseded (loser); the
  current source of a defeating edge is the winner. Derive winner/loser pairs programmatically.
- **Do NOT use the naive refuted-list** (any incoming `adjudicates`) — it's wrong for chains. Use
  `defeated()`.
- `observation_count` is in frontmatter but **not parsed into `Belief`** — use incoming-`supports`
  count (the system's real entrenchment signal) or extend the parser.

## Build / run / LLM

- `cargo build --workspace` ; `cargo run -q -p memory-core --bin eval` (deterministic, fast).
- LLM evals need a chat provider: **ollama** (`qwen2.5:7b` better ~seconds/call on CPU,
  `qwen2.5:3b` faster) or **Claude Code** via provider-prefixed model refs (`claude:sonnet`,
  `claude:haiku`, bare `claude` = CLI default). `JUDGE_MODEL`/`ASK_MODEL`/`TIER2_MODEL`/
  `GRADE_MODEL` env take either form. Embeddings need ollama (`nomic-embed-text`) unless `EMBED_MODEL` says Cloudflare.
- CI: `cargo test` on push/PR (`.github/workflows/ci.yml`), with a pgvector service. The Postgres tests need
  `--features memory-cli/postgres,memory-store/postgres` and `MEM_TEST_DATABASE_URL`; without the URL they skip.

## Usage analytics (local only) — LOG EVERYTHING RELEVANT

`src/analytics.rs` keeps an append-only event log at `$MEMORY_DIR/.events.jsonl`. It never leaves
the machine: no network call reads or sends it, ever. It is how we prove a change made endoxa
better instead of guessing, so **anything a change does that could matter must be logged.**

- **What's there.** Every line has `at`, `t` (epoch secs), `cmd`, `session`, `arm`, `repo`, `branch`,
  `ms`, `store` (`postgres`; absent = files), plus per-command fields:
  - recall: `recall` (id `rXXXXXX`), `hits` (ids in printed rank order, in-scope then elsewhere),
    `mode` (semantic|lexical), `top`, `dropped`, `words`, `asked`, `floor` (0 = off), `floored`
    (hits cut because even the top was under the floor), `below` (that top's score), `elsewhere`
    (ids shown from scopes not active here), `keyword` (the BM25 share the ranking ran with, 0 = off
    or lexical), `contested` (hosted: shown hits that another current memory contradicts; the command logs it too), `worded` (with `below`: ids kept under the floor for holding every word asked for), `lifted` (shown in-scope ids that embeddings alone would have left out of the list).
    `top` is the first hit's plain cosine. `embedder` = the embedding model; `no_vector` = why the query got none
    (busy|spent|down|refused|setup). `vector_ms`/`store_ms` = the part of `ms` spent waiting for the query's vector and
    reading an indexed store (absent on files).
    `by_index` = how many of its searches went through the vector index, which can miss one (absent = none).
  - expand: `id`, `neighbors`, `from` (hit|neighbor|cold), `rank`, `depth`, `recall`.
    These chain into drill-downs.
  - remember: `scope`, `kind`, `prejudge` (accepted|rejected|unavailable), `linked`, `supersedes`,
    `alike` (ids of current memories that say nearly the same, which the author was told of; absent = it didn't look), `waited` (ms in line for its turns), `again` (the same memory was already on file, so nothing was written), `resolves` (`mem plan resolve` made it),
    `replaced` (ids the author named to replace, copies included), `both_hold` (contradictions it settled as both holding),
    `kept` (how many decisions of the user's it named and didn't get to overrule).
  - `via` = `mcp-local` on any of these when `mem mcp` ran it (absent = the command). mcp_local (a session's server starting): `offers`.
  - `tokens` on any of these: what its Claude API calls used, `{model: [in, out]}` (absent = none, or another provider).
  - `busy` on a recall, remember or ask: a server turned it away (`backlog.rs`). `mem stats` counts it as neither
    a recall nor a memory written.
  - embed (a server's vectors for saved memories, made after the answer, or `mem embed`): `embedder`, `embedded`,
    `refused` (texts the model won't take), `failed`, `why` (as `no_vector`, or store).
  - rate: `recall`, `labels` [{rank,id,label}], `verdict`, `note`, `settle` (ids rated stale or wrong that still stood and were handed back to the rater).
  - hook: `event`, `fired`, `held`, `chars`, `source` (SessionStart: startup|resume|clear|compact|fork), `worked` (Stop: it has used a tool that isn't endoxa's), plus per feature; the plan hook adds `leads` (lead ids
    filed by this call) and `asked` (lead ids whose closing asked what came of it).
  - accept (a save stored by a hosted server, before its check): `stored` (yes|already|no|unknown), `save`, `stored_ms`, `state` (checking = the verdict was late),
    `named` (an agent said which conversation it is), `named_by` (cloud|local|chat, before = the name this conversation gave on an earlier save, or app when only Claude's app said it), `app_session` (the form of what Claude's app said: cloud|local|chat|unknown|empty|absent, `object(keys)`, `untrusted` from another app), `sent` (names of the headers and `_meta` keys that came with it, never values). The `remember` it leads to
    has `save`, `tries`, `age`, and `retry`/`part`/`recheck` when it isn't the first.
  - link (a saved memory's edges): `ok`, `edges`. job_failed: `kind`, `tries`.
  - `ask_user` on a recall, expand, view or ask: how many conflicts with a decision of the user's it showed.
  - cleanup: `swept`, `pairs`, `stale`, `clashes` (pairs left for the user to settle), `dreamt`, `bridges`, `rechecked`, `split`, `errors`, `slow`, `exported` (bytes), `left` (memories not looked at yet).
  - db: `action` (status|import|export|reindex|tenants), `step`/`state` (tenants), `added`/`skipped`/`conflicts`/`unreadable`/`vectors`, `failed`.
  - resolve (`mem plan resolve`): `outcome` (dead_end|confirmed|dropped), `id` (the lead), `settled`
    (it already was), `found`/`empty` on the error exits.
  - shared_name (a ref that is the name of several memories, sent back with their ids): `on` (replace|expand|forget|link|resolve|settle), `sharing`.
  - ask, forget (`copies`: how many were retracted; `restored`: how many memories hold again because of it).
  - scope (`mem scope rename|unrename`): `action`, `changed`, `memories` (how many moved), `replaced`.
  - mcp: any of the above from `/mcp` has `via: mcp`. A call refused before its tool ran is `mcp`
    (`tool`, `refused`: repo|no_place|no_session|no_evidence). `signin` has `ok` and `why` (expired|declined|google|not_allowed|store);
    a browser's has `via: viewer`, and so has its `signout` (`ok`).
  - sleep (a hosted server stopping itself when idle): `up` (seconds it ran), `served` (requests that kept it up).
  - claude_signin (a hosted server signing in to the Claude API as its Fly machine, at startup): `ok`.
- **Sessions and arms.** The session id comes from `MEM_SESSION`, else `CLAUDE_SESSION_ID`, else
  `CLAUDE_CODE_SESSION_ID`. Set `[analytics] experiment = "<name>"` and each session gets the arm
  "on" or "off" from a hash of its id (`surface`: "mcp" or "cli"). `MEM_ARM` forces the arm. A feature under A/B test reads
  `analytics::arm()` and acts only on "on".
- **Rating.** Recall asks for a rating on 1 recall in `[analytics] every` (default 3, 1 = every
  recall, 0 = never). It asks only where an agent is reading: a session id is set or `CLAUDECODE` is.
  The rating is `mem rate [rXXXXXX] 1:used 2:irrelevant *:stale --verdict answered|partial|missed`.
  The labels are used · relevant · irrelevant · stale · wrong.
- **Report.** `mem stats [--by arm|session|week|repo] [--since DAYS] [--repo ID]` shows:
  - recall: count, p50/p90 ms, zero-hit %, lexical-fallback %, re-query % (another recall within
    120 s in the same session)
  - drill-downs: expanded-after-recall %, expands from a hit / deeper / cold, mean hit rank, max depth
  - rating: rated precision ((used+relevant)/labeled), used %, stale/wrong, verdicts
  - floor: % of recalls that came back "nothing on file", hits left out, recalls that kept hits on their words, recalls/hits from
    elsewhere and how those were rated
  - keywords: % of recalls where keywords lifted a hit into the list, and the rated precision of
    lifted hits vs the rest
  - plan: leads filed, closings that asked for an outcome, resolutions by outcome
  - remember: count, prejudge rejected/unavailable %, told of a near copy, sent again to replace one
  - mcp: calls by tool, refused calls, sign-ins
  - viewer: page reads, recalls, asks, memories written, ratings, sign-ins
  - server: times it slept, hours awake
  - load: calls turned away busy, repeated saves, recalls by words only, memories embedded afterwards, model failures
  - embedder: recalls whose query got no vector, by why
  - claude: startup sign-ins as the Fly machine, failures
  - savers: agent saves that named their conversation, how many of those a chat, saves sent back for not naming it
  - saves: accepted, late, not stored; jobs that failed; clean-ups and what they found
  - ask user: reads that showed a conflict with a decision of the user's, saves that didn't get to overrule one, conflicts the clean-up found
  - settling: memories handed back to their rater, replaced since, contradictions settled as both holding
  - names: refs that named several memories, by what was asked for
  - tokens: the Claude API's, by command and model
  - ask and forget counts
  - with `--by arm`, the surface test: how many sessions are in, and once 110 are, MCP against CLI by its rule

Rules when you change `mem`:
- **New user-facing command:** start an `analytics::Event` at the top. Set fields as you go. The
  line is written on drop. Call `ev.finish()` before any `process::exit`, because exit skips drops.
- **New feature, hook, nudge, pass or fallback:** log that it fired, what it surfaced (ids, scores,
  counts), what it skipped and why, and which arm it ran in. If you can't measure it, you can't
  calibrate it.
- **New outcome worth tracking:** add it to `mem stats`, and add it to `tests/analytics.rs`.
- **Cost:** a command never reads `.events.jsonl`. Anything it needs from earlier calls, such as the
  rating default or drill-down chaining, goes in the bounded `.analytics-state.json`. Only
  `mem stats` reads the log.
- **Privacy:** log ids, numbers and enums only. Query and belief text go in only through
  `ev.text()`, which keeps them only when `[analytics] text = true`. The store can hold private
  memory, and so can the log.
- **Schema:** add fields, and never rename or repurpose one. The stats reader treats a missing
  field as absent, so old logs keep working.
- **Evidence:** a PR that claims an improvement quotes `mem stats` before and after, or explains
  why it can't. A/B claims use `--by arm`.

## Design docs & open questions

- **`docs/design/belief-memory.md`** is the main design doc (the thesis, layers, edge taxonomy,
  worlds, recall, confidence, benchmarks). Open questions are marked `HOLE §N`.
- `docs/design/edge-assignment.md` — the Linker mechanism (author-local, memory-maintains-global;
  every assertional edge reifies into its own defeasible edge-belief; edges are a regenerable derived
  layer, human edges are durable anchors).
- `docs/design/storage-backends.md` + `spike-{lbug,duckdb}.md` — DB-as-derived-index decision
  (verdict: flat files win today; binary vector sidecar first, DuckDB+vss past a few thousand beliefs).
- `docs/design/postgres.md` — Postgres for the hosted server: what is stored, how reads avoid loading everything, numbers.
- `docs/design/open-questions-eval.md` — the empirical settlement of the HOLEs (the experiment map +
  verdicts V1–V6). Read this before re-opening any HOLE.
- `docs/design/viewer.md` — `mem serve`: the API, human provenance, packaging, auth.
- `docs/design/aspects.md` — named belief aspects (`memory_core::Aspects`, written by `mem remember` flags +
  the write-time prejudge in `src/prejudge.rs`; `recall.audience` filters reads by security context) — kind, grounding, force, temporality, generality…
  from a judge pass over two live stores, plus the soft-worlds proposal (branch = weight, not wall).
- `docs/design/next-experiments.md` — the ordered action queue the verdicts force (implement winners
  N1–N4, close gaps N5–N7, run the Linker A/B N8). The "what to do next" doc.

## Conventions

- Memories with the very same claim are copies of one: replacing or forgetting one does it to all in view (`copies`), and a recall gives them one row.
- A memory's name (`slugify`) is its first six words plus a tag of the whole claim. Memories saved before 2026-12-28 lack the tag
  and can share a name: resolve refs with `Graph::resolve_ref`/`shared_name` and show `Graph::name`, never `b.slug`, wherever it may be typed back.
- Append-only by construction: beliefs are never mutated or deleted, only superseded/retracted by a
  new belief (non-destructive — prior worlds stay relivable).
- Provenance is two things: `author`/`source`/`refs` are the writer's word; `received` is what this `mem` saw for itself
  (`Req.seen`, `Author.received`) and is never filled from what an agent writes. Its `conversation` is what Claude's app sent (`app_session()`).
  `/mcp` refuses a conversation's first save unless the agent names it (`conversation()` in mcp.rs); `whose()` puts that name on its later ones. The plugin's PreToolUse hook (`hooks/session.sh`) fills it in. Every value in a belief file goes through `one_line`.
- A verdict on a belief also stops what it superseded from being hidden (`defeated_with`); being superseded doesn't.
  A reified verdict falls the same way with the belief it speaks for, unless that is its own target (`forget`).
- Edges reify: an assertional edge is its own defeasible belief authored by a *Linker* (not the
  proposition's author). Only `derived_from` (self-provenance) stays inline.
- Compare two beliefs' ages by `Belief::said()`, never `txn_time`, after `memory_store::date_copies`: a promoted copy is
  dated with its promotion, and looks newer than its own correction.
- Frontier-relative everything: "current" means "undefeated along this world's frontier."
