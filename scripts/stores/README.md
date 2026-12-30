# Several people, several stores

Whole servers with made-up people signing in, saving shared and private memories in every scope, and trying to get at each
other's. The Google sign-in, the judge and the embedding model are scripted, so this says nothing about how well a real judge
tells what is private.

    cargo build -p memory-cli --features postgres
    python3 people.py target/debug/mem a            # MEM_TEAM=1: private memories in every scope; LAB_TEAM=0 for a server without
    python3 apart.py  target/debug/mem b            # corrections, branches, many at once, a second database in the cluster
    python3 stores.py target/debug/mem c            # MEM_STORES: two stores in one server, and a burst in one (CROWD=240)
    python3 move.py <mem from before> 10000 target/debug/mem    # to several stores and back, while people save

Needs `psycopg`, a git repository at /tmp/widgets, and Postgres with pgvector 0.8 on 127.0.0.1:5432 with a database `spike` that
`schema_admin` may create in, `CREATE EXTENSION vector`, and these roles (password `x`), set up the way Fly's managed Postgres
does it: `postgres` (superuser), `schema_admin` (no login; member of pg_read_all_data and pg_write_all_data), `veesh` and
`swim` (`ALTER ROLE … SET role = 'schema_admin'`), `_pgexplorer` (member of pg_read_all_data).

Dec 30 2026: `people.py` 74 of 74, `apart.py` 19 of 23, `stores.py` 18 of 18. The four that fail in `apart.py` always will: they
ask whether a second login, or a database browser, is kept from the first store's rows, and on Fly neither is. A server from
before this (b1d6d40) holds 21 of the 74 and 11 of the 23.

Known gaps: named worlds are everybody's in a store; no tool withdraws a memory; saving again what the judge had marked
private can store it twice.
