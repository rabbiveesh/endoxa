# The hosted store under load

Status: built (2026-12), after 44 cloud sessions saving at once had jammed a server that did everything inside the
request. How to set one up: [hosting.md](../hosting.md). What Postgres holds: [postgres.md](postgres.md).

What it is for: dozens of unattended sessions in several projects, saving in bursts (342 saves and 129 recalls in 15
minutes on 2026-12-27), each with a client that hangs up after 60 s and retries.

```
sessions ── /mcp ──> mem serve (0–3, no disk) ──> Postgres <── daily clean-up (own machine)
                        │ Claude, embeddings                        └──> bucket (nightly copy)
```

## A save

1. **Stored first.** `serve/saves.rs` writes the request to `saves` and a `check` job to `jobs`, in one transaction.
   From then on it is safe, whatever dies. The key is a hash of what was sent, so a retry finds the first one.
2. **The verdict, if it is quick.** The call waits 4 s for the check. In time, the answer is the usual one. Late,
   the caller hears that it is stored and still being checked, and can stop thinking about it.
3. **Late rejections.** A client that speaks MCP tasks (`io.modelcontextprotocol/tasks`) gets a task and polls it. For
   others, a save that packs several claims is split by the server after an hour, in the judge's words.
4. **Filed.** The belief and its next jobs are one transaction again: `embed`, then `link` (edges to its neighbours).

A job is a row taken with `FOR UPDATE SKIP LOCKED` and a 20 s lease that its server keeps renewing. When the server
dies the lease runs out and another takes it. A failed job waits 5, 10, 20 s … up to 5 minutes. When Claude is away
for 10 minutes, saves are filed unchecked and noted; the clean-up checks them again.

## A recall

It reads only what is near the question (`gather.rs`). It waits up to 3 s for the question's vector and then matches on words, and says so.
It never waits behind a save's work: jobs have their own lanes (`LANES` in `backlog.rs`), and what is slow about them
is waiting for a model, not the CPU.

## Failing fast

A call that can't be served says within about 2 s whether anything was saved and when to come back. Work whose caller
gave up is dropped, except an accepted save. Past 500 open connections a server answers 503 at once.

## The daily clean-up

`mem __worker --cleanup` (`clean.rs`), on its own machine so that it takes no CPU from recalls. It shares only the
database, so it goes easy on that: it reads one memory's neighbourhood at a time, rests as long as each read took, and
stands back for 30 s after a read over 1 s. In order: the copy to the bucket (`export.rs`), saves filed unchecked, pairs
that may have gone stale (300 a day), dreaming (12 memories a week), old records. It stops after 2 hours and goes on
the next day. Its job row is also its lock.

## No disk

What used to be files beside the beliefs goes through `memory_store::side()`: sign-ins, worlds, scope names, logs, and
what recall and the sweep remember. On files they are the same files as ever. In Postgres they are the tables `notes` and
`lines`, with one note per session or recall, so servers don't wait for each other.

## Knowing that it works

The `status` tool (`health.rs`) turns the numbers into sentences: jobs waiting over 5 minutes, failing jobs, unchecked
saves, calls turned away, recalls by words only, slow recalls, a clean-up or copy older than 48 hours. It is meant for
a check that runs outside, because a server that is down can't say so.

## Left out

- **A vector index.** Up to about 10,000 memories reading every vector in scope is a few ms.
- **A queue service or Redis.** The queue has to commit together with the memory, so it lives where the memory does.
- **Two databases.** Fly's Basic plan has one node and backups. A minute without a database is a minute without saves,
  which callers are told.

## Rehearsal

