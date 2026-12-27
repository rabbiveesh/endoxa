# Scopes: beliefs that hold in several worlds

Status: implemented (`crates/memory-cli/src/context.rs`). Follows from the soft-worlds proposal in
`aspects.md` and the finding there that the branch wall was wrong for 71% of branch beliefs.

## The problem

A belief used to have one scope: `global`, `repo:<id>` or `repo:<id>@<branch>`. Real knowledge
doesn't fit one of three boxes:

- **Products span repos.** A rule about the business (refund windows, how the admin and the app
  talk) holds in every repo of the product. Filed under one repo, the others never see it; filed
  global, every unrelated project sees it.
- **Machines aren't global.** "ollama listens on 11500 here" is true on one computer, from any
  project. Once you use two computers, global is wrong.
- **Toolchains cut across projects.** "cargo test runs doc tests" belongs to every Rust project and
  no other.
- **Branches were a wall.** A belief written on a feature branch was invisible elsewhere until
  promoted, though most of it was repo-wide, and a failed spike's lesson vanished with the branch.

## The model

Scope is a set of typed tags. A belief has a home `scope` (where it's filed; old binaries keep
reading it) plus optional `also_in` tags:

```yaml
scope: repo:Swimply_Admin@feat/refunds
also_in: [product:swimply]
```

| tag | active when |
|---|---|
| `global` | always |
| `machine:<host>` | on that computer (hostname up to the first dot, lowercased; `MEM_MACHINE` overrides) |
| `toolchain:<t>` | the repo root (or the folder, outside a repo) has a marker file: `Cargo.toml` → rust, `package.json` → node, `pyproject.toml` → python, `go.mod` → go, … |
| `product:<p>` | this repo is in product `p` (`mem scope join <p>`) |
| `repo:<id>` | inside that repo, on any branch |
| `repo:<id>@<branch>` | on that branch; softly elsewhere in the repo (below) |

`MEM_SCOPES="product:swimply,toolchain:rust"` adds tags by hand: outside a repo, or from a tool that
knows the context better than git does (the planned Claude Code mod).

**Visibility: any tag matches.** A belief shows when any of its tags is active here. `mem scope`
lists the active tags and where each came from.

**The repo boundary is hard.** A repo tag only matches its own repo, so a belief reaches another
repo only through a tag both share: a product, a toolchain, this machine, or global. Writing is
guarded the same way: `--scope repo:<other>` is refused, and so is `--scope product:<p>` when this
repo isn't in `p` (it wouldn't even show here). A product is an explicit, shared declaration
(`scope-map.json` in the store, beside `scope-aliases.json`), never inferred.

**A repo can change its name.** Memories saved from a checkout folder named `perl-tree-sitter-lsp` sit
under that name, while a cloud session asks for `perl-lsp`. `mem scope rename <old> <new>` says the two
are one repo: everything under the old name, branches included, shows under the new one, and a checkout
that still has the old name sees the new one's. The rename is an edge-belief in the store, kind
`renamed-to` between two scope names (`Graph::renames`). So no memory is edited, `mem scope unrename
<old>` retracts it, and `mem db import` carries it along. Every read of the store brings the renames
with it; there is no file or table of their own. (`mem scope adopt` is older and keeps its map of
worktree names in `scope-aliases.json`.)

## Writing

`mem remember` files a belief by, in order of precedence:

1. `--scope` (repeatable) and `--global`. Bare names take the active value: `--scope product` is
   this repo's product, `--scope toolchain` the detected one, `--scope machine` this computer,
   `--scope repo` this branch/repo. `type:value` names one explicitly (`--scope toolchain:zig`).
2. The prejudge. It is shown the choices active here (`repo, product:swimply, toolchain:rust,
   machine:xps, global`) and picks where the claim holds. Its answer is filtered to those choices,
   so a judge can't file into a repo or product that isn't this one's.
3. Otherwise, as before: this branch, this repo, or global outside a repo.

Tags are stored narrowest first; the first is the home. `global` swallows the rest.

## Branches are a weight, not a wall

Reads that a person or agent looks at (recall, expand, ask, debt, link/forget's lookup) see the
other branches of this repo:

- **Visible, discounted.** A belief from another branch shows with `⎇ <branch> (<status>)` and its
  score multiplied by its branch's merge status: merged 1.0, open 0.85, closed or gone unmerged
  0.6. Merge status comes from local git plus the PR states the worker last cached (no network on
  the read path). `generality: branch` keeps a belief on its branch.
- **Defeats stay home.** A supersede or retraction authored on `feat/x` defeats only on `feat/x`
  (and between `feat/x`'s own beliefs). Elsewhere the canon belief stays current and shows
  `⚑ superseded on feat/x by [slug]`, with the branch's belief beside it. When the branch merges,
  promotion carries the edge into canon and the contest becomes a plain supersede.
- **Promoted beliefs show once.** A branch belief whose canon copy exists is hidden off-branch.

Maintenance passes that write edges in the background (consolidate, sweep, reduce, dream, review)
keep the strict view: only the active tags, no other branches. A stale spike should be visible to a
reader, not judged against canon by the worker.

`recall.branches = "strict"` (or `MEM_RECALL_BRANCHES=strict`) restores the old wall.

## Not done yet

- Back-filling tags for existing beliefs. Old beliefs keep their single scope; the 80 global
  beliefs the aspects experiment found to be about one repo still show everywhere. A derived
  `.scopes.json` sidecar written by the worker (like the planned `.aspects.json`) is the natural
  place, since belief files are immutable.
- Measuring the prejudge's scope picks. The prompt was written but not yet replayed against real
  memories; that needs a machine with `claude` signed in.
- Forget on a branch still writes the retraction in the target's home scope, so it takes effect
  everywhere at once. Making it branch-local needs edge ids that include the scope, since today a
  branch retraction and a later canon one would share an id.
