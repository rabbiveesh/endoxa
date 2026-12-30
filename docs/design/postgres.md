# Postgres as a home for beliefs

Status: built (2026-12). Supersedes the verdict in [storage-backends.md](storage-backends.md), which
weighed embedded engines for a store that was always local. What changed is the hosted server: many
sessions write to one store, and it should be able to outgrow memory.

## The choice

**Local installs keep files. A hosted server uses Postgres. One interface (`crates/memory-store`)
covers both, and a store lives in exactly one of them.**

- A laptop's store is a few hundred to a few thousand beliefs. Reading all of it takes milliseconds,
  there is nothing to run, and the files are greppable and easy to back up. Requiring a database
  there would cost something and buy nothing.
- A server has concurrent writers, wants transactions and managed backups, and has no use for files.
- There is no sync between the two. `mem db import` and `mem db export` move a store across,
  losslessly, in either direction.

`MEM_DATABASE_URL` selects Postgres, in a binary built with `--features postgres` (off by default, so
a local build pulls in no database client). It is not `DATABASE_URL`, because `mem` runs inside other
projects' checkouts. If the URL can't be used, `mem` stops rather than falling back to files, which
would split the memory in two. `MEM_DATABASE_SCHEMA` (default `endoxa`) puts several stores in one database.

## What is stored

"The layout is never the storage" still holds. `log` keeps each belief's markdown, byte for byte, and a
trigger refuses UPDATE, DELETE and TRUNCATE. `beliefs`, `edges` and `terms` are derived from it in
the same transaction and can be rebuilt (`mem db reindex`; it also happens by itself when a build
derives them differently, see `DERIVED` in `pg.rs`). `embeddings` is a cache keyed by model.

What used to lie beside the beliefs is in there too, through `memory_store::side()`: `notes` (sign-ins, scope map,
worlds, sweep vetoes, recent recalls) and `lines` (the event log). So are `saves` and `jobs`, the queue of a hosted
server ([hosted.md](hosted.md)). None of it is derived from `log`; the export writes it out again, except the sign-ins.

## Reading less than everything

The old read path parsed the whole store, then ranked. On Postgres, `recall` and `ask` do this:

1. SQL picks candidates in scope: the 200 nearest by cosine and the 200 best by BM25.
2. SQL adds their **closure**: every edge touching them, then, to a fixpoint, every edge that can
   defeat, justify or merge anything already picked.
3. Rust builds a `Graph` from that and runs the same scope view, `defeated()`, confidence, fold and
   ranking as always. If too few candidates are still current, it asks for four times as many.

SQL never decides what is true. `defeated()` stays the only frontier resolver, and it gives each
candidate the same answer on the closure as on the whole store, because the closure contains
everything it reads. `tests/pg.rs` checks this on random graphs with verdicts on verdicts, cycles
and duplicate clusters, and on every committed corpus. The one exception is a belief that retracts
itself, directly or around a loop: `defeated()` never settles there, and unrelated beliefs already
change its answer in memory.

`expand`, `link`, `forget` and `remember` read the closure of the beliefs they name. Everything else
(viewer lists, hook recall, reduce, promote, debt) still loads the whole
graph. Those work, but they are what to convert next as a store grows.

Differences from files that are visible, all in `recall`:
- A keyword's rarity counts superseded beliefs too. With keywords off, only ties can come out
  differently; with them on, near-ties too (`tests/postgres.rs` holds this to 98% shared hits).
- "N superseded dropped" counts among the candidates and what they link to, not the whole scope.

## Why these parts

- **Our own BM25 postings, not an extension.** Fly's Managed Postgres offers `vector` and `pg_trgm` but no
  BM25 extension, and none of them would split `search_v2` and `searchV2` the way `keyword::tokens` does.
- **Exact vector scan, no HNSW index yet.** It is about 3 ms per 5,000 vectors in scope, kept in half
  precision and in the row (7 and 15 ms per 2,500 without either). Past about 50,000 in one scope, add an HNSW index; pgvector 0.8+ scans iteratively, which filtered queries need.
- **Recursive CTEs, not SQL/PGQ.** Property graph queries were pulled from Postgres 19 during beta.
  Our traversal is two joins per step anyway.
- **DuckDB** 2.0 (October 2026) added a server mode, so it is a more serious runner-up than when we
  spiked it. Postgres still wins here: many small transactional writes, managed backups on the host we
  are using, and a vector index that isn't flagged experimental.

## Numbers

Synthetic stores over the corpora's vocabulary, 20 repos, one edge per three beliefs, 768-dim vectors;
release build, 4 vCPU, Postgres 18.7 + pgvector 0.8.6 on the same machine. Whole `mem recall` command,
"elsewhere" pass included, warm:

| beliefs | files | Postgres | files, peak memory of `mem` | Postgres, same |
|---|---|---|---|---|
| 10,000 | 0.36–0.44 s | 0.15–0.18 s | 108 MB | 12 MB |
| 100,000 | 4.2–4.4 s | 0.42–0.48 s | 1,024 MB | 13 MB |

`mem remember` at 100,000: 12.8 s on files (it rewrites the whole vector cache), 0.06 s on Postgres.
Import: 3.4 s and 40 s. On disk, 100,000 beliefs take about 750 MB, over half of it vectors.

At today's size (hundreds of beliefs) files are as fast or faster. The database is for the server and for growth.

## Running it

    cargo build --release -p memory-cli --features postgres
    export MEM_DATABASE_URL='postgres://…'       # sslmode=disable only on a private network
    mem db import <copy of a store>              # repeatable: skips what is there, never overwrites
    mem db status

- pgvector must be available; the first connection creates the extension, schema and tables.
- Use `sslmode=require` off a private network: the default, `prefer`, goes unencrypted if the server offers
  no TLS. When TLS is used, the certificate is checked against public roots.
- A cluster that pauses when idle may take a while to wake, so connecting waits up to 30 s.
- The client is the blocking `postgres` crate. Don't call the store from inside an async runtime.
- Tests need `MEM_TEST_DATABASE_URL`; without it they skip, except in CI.

## Several stores in one database

`tenant_id` is the first column of every key and index (`pg/tenants.rs`), rather than a schema for each store: a change to the
tables is made once, and a store more costs one row and one small table. There is no row-level security. Every statement goes
through `know` in `pg.rs`, which refuses one that names a table without saying whose rows it means, and `seen_by`, which
turns `@beliefs` into this store's rows that the reader may see. Without tenants, `alone` turns the same statement into what
it was before there were any.

A pgvector index can't have the tenant in it, so `embeddings` is partitioned by tenant and each partition has an HNSW
index per model, made when its first vectors come. Measured with 157,000 vectors of public commit subjects at 1,024
numbers, `shared_buffers` 256 MB, in a container:

| Searched | All compared | By index | 10 best found |
| --- | --- | --- | --- |
| a repo of 5,000 | 22 ms | not used | 100% |
| a repo of 14,000 | 61 ms | 45 ms | 99.4% |
| a repo of 29,000 | 104 ms | 19 ms | 99.6% |
| all 157,000 | 366 ms | 20 ms | 99.0% |

- Up to 5,000 candidates are all compared (`MANY`): as fast, and none is missed.
- The index knows nothing of scopes. Without iterative scans the repo of 14,000 got 43% of the 200 candidates asked for,
  with them 97%.
- Building it over 157,000 takes 673 s of CPU, and more memory than a small database has. Letting it grow costs a save
  10 ms of CPU and 220 kB of log.
- It takes 2.7 kB a memory, beside as much for the vector itself.
