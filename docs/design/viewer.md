# The memory viewer (`mem serve`)

A web UI for reading and adding to the belief store. Picked from three mockups on 2026-12-19:
the **Library** is the base, every memory can be **inspected as a graph**, and **Recall** shows
what an agent would get back, with recent recalls to rate.

```
mem serve [--port N] [--host 127.0.0.1] [--world NAME] [--store DIR] [--open]
```

Without `--port` it takes 7316, or the next free port up to 7335, so two viewers (two stores,
two worlds) can run side by side, and the second says which port it moved to. `--world` opens
it reading in that world (checked against worlds.json at startup). `--store DIR` serves another
store than `$MEMORY_DIR`, e.g. a corpus. When the store has worlds, the header has a World
picker beside "View as"; with none chosen it reads the default world (`main`, else the first).

## Shape

- **One binary, one API.** `mem serve` (`crates/memory-cli/src/serve.rs`) is a small HTTP/1.1
  server on std's `TcpListener` (no HTTP crate, a thread per connection, `Connection: close`). It
  serves a JSON API and the bundled UI. A laptop serves its own `$MEMORY_DIR`. The hosted store
  (the cloud direction since 2026-11-24) runs the same binary, and the thin `mem` client will use
  the same API, so the viewer looks the same wherever the store lives.
- **Reads are the CLI's reads.** The list and detail use the same scoped view as `recall`:
  this repo and branch, other branches soft (weighted by merge status, their defeats shown as `⚑`
  contests), filtered by audience. `reach=all` reads the whole store, and is the default outside
  a repo (a hosted store has no "here"). `?aud=` lowers the configured clearance and never raises
  it ("view as").
- **Worlds and relive are lenses too.** `?world=<name>` resolves the frontier in that world
  (suppress, then refixpoint), and `?as_of=<date or time>` reads the store as it stood then (later
  beliefs don't exist, so later defeats un-happen). Either one adds a `baseline` to rows whose
  status differs from the normal reading (the default world, now), so the Library can list what
  reads differently, and the inspector says how.
- **Writes are the CLI's writes.** `POST /api/remember` goes through `remember_core`, the
  one-claim prejudge included. A rejected bundle comes back as `422 {claims, reason}` and the UI
  offers to save the split, or "Save as one anyway" (`keep_bundle`).

## Ids, not slugs

A slug is a claim's first words and a tag of the whole claim, so a branch copy and its promoted
twin share one. Slugs from before 2026-12-28 have no tag, and different claims can share those: the
API then gives the id where the slug would go, and answers 409 with the candidates for the slug.
The page navigates by belief id; a slug in a URL still resolves, and the inspector then rewrites
the URL to the id.

## Human provenance

Every viewer write is authored `human:<id>`, where id is `MEM_AUTHOR`, else git's `user.name`,
else `$USER`, lowercased to a slug. The source is `viewer`, and the session names the view it came
from (`graph of <slug>`, `inspector of <slug>`, `recall`, `library`). Opened from a memory, the
new one can carry an edge to it: supports, attacks, supersedes or adjudicates. It is committed
through the Consolidator with the human as linker, so it is a durable anchor that re-linking never
redraws (edge-assignment.md).

The author is what the writer says. What the server saw of it (route, sign-in, account) is in the memory's
`received` block, `received` and `saved_by` in the API ([hosting.md](../hosting.md)). A recall's hits carry `contested_by`: current memories that
contradict them.

## API

| | |
|---|---|
| `GET /api/context` | repo, branch, write home, active scope tags and why, other branches with weights, store path, author, hosted? |
| `GET /api/beliefs?aud=&reach=here\|all` | rows: claim, scope, status (current, contested, defeated), branch, ⚑ flags, aspects, author |
| `GET /api/beliefs/{slug-or-id}` | the row plus body, valid window, a `why` sentence, and edges both ways (reified and inline) |
| `GET /api/recall?q=&limit=&aud=` | the CLI's ranking; logged as a recall `via: viewer` |
| `GET /api/ask?q=&world=&limit=&aud=` | `mem ask` as JSON: the reduced answer, cited slugs, conflicts the model saw, live `attacks` between the hits (always), gaps; with no model reachable, `answer: null`, the `error`, and the hits it would have reduced |
| `GET /api/worlds?reach=` | worlds.json: each world's assumption, suppress list, live count, and the beliefs that flip against the default world |
| `POST /api/worlds` | create or edit a world in worlds.json (`name`, `assumption`, `suppress`, or `add`/`remove` one ref); creates the file, with `main` as default, if the store has none |
| `GET /api/recalls` | the last 50 recalls from the CLI, hooks and the viewer (`.recent-recalls.json` in the store) |
| `POST /api/remember` | claim, body, aspects, scope, negative, about + rel, view, keep_bundle |
| `POST /api/rate` | recall id, labels by rank, verdict; only recent recalls can be rated |

`.recent-recalls.json` is a derived, bounded sidecar beside the memories it points at. The
analytics log is never read by a command; the viewer's recall list does not come from it.

## The thin client (`MEM_URL`)

With `MEM_URL=https://…` (and `MEM_TOKEN`, the server's `MEM_SERVE_TOKEN`), `mem` is a client of
a hosted `mem serve` (`src/client.rs`): `remember`, `recall`, `expand`, `ask`, `rate` and
`world` go over the API; the store, embeddings, judge and background worker stay on the server.

- The client sends where it is in `X-Mem-Context` (repo, branch, machine, toolchains, extra tags);
  the server rebuilds the scope from it (products come from the server's scope map), so a recall
  from a repo checkout scopes exactly as it would locally. It sends `X-Mem-Session` and
  `X-Mem-Via: cli`, so the server logs the caller's session, repo and branch, not its own.
- Writes from a client are authored as the agent CLI (`agent/cli`), like a local `mem remember`;
  the prejudge runs on the server.
- HTTP goes through curl with its config on stdin, so the token never appears on a command line.
- `mem rate 1:used` remembers the client's last recall in `$XDG_STATE_HOME/endoxa/client.json`.
- Store maintenance (consolidate, sweep, dream, promote, onboard, plan, forget, link…) refuses
  with a pointer to the server. The hooks' fast recall (failure recall, per-prompt recall) asks
  the server too (`GET /api/quick`, a 4 s budget, silent on failure); the session-end judge and
  the cwd-scope prompt still use local state.

## MCP

`/mcp` offers the same reads and writes to Claude as tools, and with `MEM_PUBLIC_URL` set it takes
sign-ins with Google, for `/mcp` and for the viewer. See [hosting.md](../hosting.md).

## Size and screens

The library asks for every memory at once and filters in the page, so what a row costs is multiplied by the store: work
that looks at all edges is done once per read (`attacks` in `serve.rs`), never per row. The page draws 200 rows and more as
you scroll. Under 820 px it shows one thing at a time (the list, its filters or the open memory), and the graph reads
downwards.

## Safety

- It binds to 127.0.0.1 by default. Any other host needs `MEM_SERVE_TOKEN`, sent as
  `Authorization: Bearer <token>`, or once as `/?token=…`, which sets an HttpOnly cookie.
  Tokens are compared in constant time.
- On a hosted server a browser signs in with Google instead. Its session cookie is `SameSite=Lax`, because the way back
  from Google is a cross-site navigation, so API calls that another site makes the browser send are refused
  (`Sec-Fetch-Site`).
- A POST whose `Origin` doesn't match `Host` is refused, so another site can't write into a
  local store through the browser.
- Static paths never escape the bundle (`..` is refused).

## Packaging

- The Svelte 5 source lives in `crates/endoxa-ui/ui` (a plain Vite SPA, no SvelteKit; the graph
  is hand-rolled SVG). The `endoxa-ui` crate embeds the built files.
- Its `build.rs` runs `npm run build` when `ui/node_modules` exists (run `npm ci` there once),
  and re-runs when the UI source changes. If that build fails, the cargo build fails with npm's
  output (node_modules means the UI was wanted; a silent placeholder hid a too-old Node once).
  Vite 8 needs Node >= 20.19: `ui/package.json` declares it, `ui/.npmrc` makes `npm ci` enforce it,
  and `ui/.node-version` says 22. Without Node it embeds a prebuilt `ui/dist` if there
  is one, else a placeholder page that says how to build. `cargo build` never touches the network.
- `ENDOXA_UI_SKIP_BUILD=1` skips the npm step. `MEM_UI_DIR=<dist>` serves files from disk
  instead of the embedded bundle (for UI work: `npm run dev` proxies `/api` to `mem serve`).
- CI installs Node and runs `npm ci` before `cargo test`, so tests run against the real bundle.
- crates.io comes later: `memory-core` is taken there, so the internal crates need renaming first.

## Analytics

`serve` (loopback?, which UI), `view` (list or detail, count, reach), and recall, remember and
rate with `via: viewer`. A remember also logs the author kind, source, view and edge kind.
`mem stats` prints a `viewer` line: page reads, recalls, memories written (with an edge), ratings, sign-ins.

## Not yet

- The session-end judge and cwd-scope prompt through `MEM_URL`.

- Branch weights on a hosted store: merge status comes from local git and `gh`, which a server
  without the repo doesn't have, so other branches count at full weight there.
