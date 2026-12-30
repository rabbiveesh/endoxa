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
   others, a save that packs several claims is split by the server after ten minutes, in the judge's words.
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
that may have gone stale (4,000 a day, `MEM_CLEANUP_PAIRS`; the newest memories first, then the ones it hasn't reached yet), dreaming (12 memories a week), old records. It stops after 2 hours and goes on
the next day. Its job row is also its lock.

## No disk

What used to be files beside the beliefs goes through `memory_store::side()`: sign-ins, worlds, scope names, logs, and
what recall and the sweep remember. On files they are the same files as ever. In Postgres they are the tables `notes` and
`lines`, with one note per session or recall, so servers don't wait for each other.

## Knowing that it works

The `status` tool (`health.rs`) turns the numbers into sentences: jobs waiting over 5 minutes, failing jobs, unchecked
saves, more memories waiting for that check than the day before, calls turned away, recalls by words only, slow recalls, a clean-up or copy older than 48 hours. It is meant for
a check that runs outside, because a server that is down can't say so.

## Left out

- **A vector index.** Up to about 10,000 memories reading every vector in scope is a few ms.
- **A queue service or Redis.** The queue has to commit together with the memory, so it lives where the memory does.
- **Two databases.** Fly's Basic plan has one node and backups. A minute without a database is a minute without saves,
  which callers are told.

## Rehearsal

`scripts/load-hosted.py`, on 2026-12-28, with 1,900 made-up memories on file and stand-ins for Claude (2.5 s a call)
and Cloudflare (0.33 s). "Here" is a container that holds each server, and Postgres, to the CPU of Fly's
`shared-cpu-2x`. Dec 27 was about 0.4 saves a second.

| | saves p50 / p95 / max | recalls p50 / p95 / max | |
|---|---|---|---|
| here, 1 server, 44 sessions, 1.4 saves/s, clean-up running | 2.8 / 3.9 / 4.0 s | 0.4 / 0.5 / 0.5 s | 589 saves, each stored once, none turned away |
| here, 3 servers, 440 sessions, about ten times Dec 27, every trouble below | 2.8 / 4.0 / 4.1 s | 0.4 / 0.6 / 3.1 s | 1,777 saves, each stored once; 101 calls turned away and 20 cut off, all saves of which went through on retry |
| Fly, 3 servers and Basic Postgres, 44 sessions, 1.3 saves/s | 3.1 / 4.1 / 4.2 s | 0.9 / 1.1 / 2.5 s | 589 saves, each stored once, none turned away |
| Fly, 3 servers, 440 sessions, every trouble below, first try: **failed** | 4.1 / 8.8 / 17.5 s | 4.4 / 9.1 / 60 s | 1,652 saves stored once, 51 never accepted; most recalls turned away, 50 hung; Postgres restarted by itself |
| Fly, the same again after all fixes, on a rested database, without a database outage: **passed** | 3.2 / 4.1 / 4.5 s | 0.6 / 0.8 / 3.3 s | 1,768 saves, each stored once; none turned away; Postgres stayed up; killed servers were back in 4 s |
| Fly, straight after that, with the clean-up running beside it for 20 minutes | 3.2 / 4.1 / 4.8 s | 0.7 / 1.1 / 5.2 s | 1,800 saves, each stored once; none turned away |
| Fly, 44 sessions, every database connection cut twice, clean-up running | p95 4.1 s | p95 0.9, max 1.4 s | 590 saves, each stored once; no call failed |
| here, 3 servers, 440 sessions, every trouble below, a database with almost no CPU saved up, after the first fixes | 5.6 / 8.4 / 10.1 s | 5.5 / 11.4 / 16.5 s | 1,768 saves, each stored once; 705 recalls answered but 3,589 turned away |
| here, 3 servers, 130 sessions at the same rate for 5 minutes, a database with none saved up, after all fixes | 4.3 / 5.9 / 8.5 s | 5.3 / 8.1 / 11.1 s | 502 saves, each stored once; 268 recalls answered, 73 calls turned away and served later |

What the failed run taught: jobs and callers shared the database's connections, and two places for reading the store
that dated from files, so background work starved recalls. Now jobs have 4 connections and callers 6, a read gives up
after about 5 s, jobs run few at a time while the database is slow, and links wait. Fewer recalls go in at once then, too:
with six a server most ran out of time half way, with two they finish. A recall's second search, over other repos, ends
after its first query when nothing there beats the best hit. Fly doesn't show Postgres's log, so
why it restarted isn't proven. Its settings allowed each sort 64 MB on a machine with 1 GB; ours now take 8 MB.

The troubles: a clean-up beside the traffic, every server killed in turn, then 40 s each without Claude, without
embeddings and without the database, and 3% of embedding calls hanging throughout.

What limits it is the database's CPU: Fly's Basic plan has an eighth of a core for good, and more only in bursts. At
about thirty times Dec 27 that ran out, and calls were turned away for as long as it lasted.

**Not covered:** a clean-up that runs to its end on Fly, a database that stays away for a while there (here it did), how good recalls are with Qwen3, Cloudflare's real speed and limits from Fly, Claude's rate limits,
and MCP tasks with a real client.


## The first real burst

Dec 28, 20 perl-lsp sessions, 110 saves a minute, all to one server. Nothing was lost, but:

- **Commits stood still for 2 to 3 s, twice**, while reads went on. Every recall commits a note of what it showed before it
  answers, and all 20 sessions share one such note, so recalls queued behind it and one was turned away. Now only a
  save waits for the disk (`synchronous_commit`): that is the one thing a caller is told has been stored. A crash of the
  database can cost the last moment of notes, logs and finished jobs; those jobs run again.
- **The server used three to four times the CPU it may use for good** (6.25% of its two cores), at 6 to 8 calls at once, and Fly would only have woken a second one
  at 25. Now it does at 4.
- **Each model call started curl with a new TLS connection**, several for each save. A server now keeps them open
  (`memory-embed`'s `kept` feature). The rehearsal's stand-ins spoke plain HTTP, so it never showed this cost.
- **Then recalls ran the database out of CPU.** 99 in a minute, in a repo with 1,640 memories, used 8.5 s of the 7.5 s a minute
  the plan sustains. More than half went into reading up to 400 candidates, each with everything that decides its standing (some
  1,800 memories), to show 8. Now all are still scored, and the 96 likeliest are read; of other repos' memories, only
  those that beat the best hit. The reading for 96 took 12 ms on the live database where 300 took 33.
