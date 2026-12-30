//! Moving a database to `tenant_id` and back, one step at a time, while servers go on answering (docs/hosting.md).
//!
//! There are three states. *Alone*: no table knows of tenants, which is how every database starts and what a deploy
//! leaves as it is. *Both*: every table has the column, with a default, and both sets of keys, so servers that know
//! of it and servers that don't can work side by side. *Split*: the old keys and the default are gone, and an insert
//! that doesn't say whose it is fails. `on` and `off` go to *both*, and after the servers have been restarted,
//! `finish` goes on from there. Every step can be run again after one that was cut off.

// This file changes the tables themselves, for every store at once, so it goes past the check in `know` by using the
// connection's own client.
use super::{Pg, Result, SPLIT};
use std::time::Duration;

/// The unique keys: an id is made from what a memory says, so two stores can have the same one.
const KEYS: [(&str, &str, &str, &str); 6] = [
    ("log", "log_pkey", "PRIMARY KEY", "id"),
    ("beliefs", "beliefs_pkey", "PRIMARY KEY", "id"),
    ("terms", "terms_pkey", "PRIMARY KEY", "term, belief"),
    ("embeddings", "embeddings_pkey", "PRIMARY KEY", "model, belief"),
    ("notes", "notes_pkey", "PRIMARY KEY", "name"),
    ("jobs", "jobs_kind_ref_key", "UNIQUE", "kind, ref"),
];
/// The other indexes of `schema.sql`. They keep their names, so that it finds them there.
const INDEXES: [(&str, &str, &str, &str); 10] = [
    ("beliefs_slug", "beliefs", "slug", ""),
    ("beliefs_scope", "beliefs", "scope", " WHERE content"),
    ("edges_carrier", "edges", "carrier", ""),
    ("edges_subject", "edges", "subject", ""),
    ("edges_object", "edges", "object", ""),
    ("saves_key", "saves", "key, id", ""),
    ("jobs_due", "jobs", "kind, due", ""),
    ("notes_at", "notes", "at", ""),
    ("lines_log", "lines", "log, id", ""),
    ("lines_at", "lines", "log, at", ""),
];
const TABLES: &str = "log beliefs edges terms embeddings saves jobs notes lines";

/// What a connection says it is, in `pg_stat_activity`: whether it works alone or split. One from before there were
/// tenants says nothing.
pub(super) const ALONE: &str = "mem alone";
pub(super) const SPLIT_UP: &str = "mem split";

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum State {
    Alone,
    /// Every table has the column and both sets of keys. A server that starts now is split when this is true.
    Both(bool),
    Split,
}

impl Pg {
    fn step(&self, what: &str, sql: &str) -> Result<()> {
        // One table at a time, and never long in the line for its lock: everybody who comes after waits behind us.
        // `CONCURRENTLY` waits for others without anybody waiting for it.
        let patience = if sql.contains("CONCURRENTLY") { "0" } else { "2s" };
        let t = std::time::Instant::now();
        for again in 0.. {
            let r = self.with(|c| {
                c.client.batch_execute(&format!("SET statement_timeout = 0; SET lock_timeout = '{patience}'"))?;
                let r = c.client.batch_execute(sql);
                if r.is_err() {
                    let _ = c.client.batch_execute("ROLLBACK");
                }
                c.client.batch_execute("RESET statement_timeout; RESET lock_timeout")?;
                r
            });
            match r {
                Ok(()) => break,
                // Out of patience, or in each other's way.
                Err(e) if again < 20 && (e.starts_with("55P03") || e.starts_with("40P01")) => std::thread::sleep(Duration::from_millis(500)),
                Err(e) => return Err(format!("{what}: {e}. What was done so far does no harm: run it again")),
            }
        }
        println!("  {what} ({:.1} s)", t.elapsed().as_secs_f32());
        Ok(())
    }

    pub(super) fn empty(&self) -> Result<bool> {
        self.yes("SELECT NOT EXISTS (SELECT 1 FROM log)")
    }

    fn yes(&self, sql: &str) -> Result<bool> {
        self.with(|c| Ok(c.client.query_one(sql, &[])?.get(0)))
    }

    fn has(&self, name: &str) -> Result<bool> {
        self.yes(&format!("SELECT to_regclass('{}.{name}') IS NOT NULL", self.0.schema))
    }

    /// An index beside the ones in use. One that was cut off is there and invalid.
    fn index(&self, unique: &str, name: &str, on: &str, rest: &str) -> Result<()> {
        if self.yes(&format!("SELECT EXISTS (SELECT 1 FROM pg_index WHERE indexrelid = to_regclass('{}.{name}') AND NOT indisvalid)", self.0.schema))? {
            self.step(&format!("{name}: remove one that was cut off"), &format!("DROP INDEX CONCURRENTLY {name}"))?;
        }
        if !self.has(name)? {
            self.step(&format!("index {name}"), &format!("CREATE {unique} INDEX CONCURRENTLY {name} ON {on} {rest}"))?;
        }
        Ok(())
    }

    pub fn state(&self) -> Result<State> {
        let (tables, column) = (self.has("tenants")?, self.0.schema.as_str());
        if !tables {
            return Ok(State::Alone);
        }
        // The default is the last thing to go on the way there, and the first to come back.
        let default = self.yes(&format!("SELECT EXISTS (SELECT 1 FROM information_schema.columns WHERE table_schema = '{column}' AND table_name = 'log' AND column_name = 'tenant_id' AND column_default IS NOT NULL)"))?;
        let on = self.yes("SELECT EXISTS (SELECT 1 FROM meta WHERE key = 'tenants' AND value = 'on')")?;
        let done = self.yes("SELECT EXISTS (SELECT 1 FROM meta WHERE key = 'moved' AND value = '1')")?;
        Ok(if on && done && !default { State::Split } else { State::Both(on) })
    }

    /// The stores in this database and how many memories each has.
    pub fn tenants(&self) -> Result<Vec<(String, i64)>> {
        if self.state()? == State::Alone {
            return Ok(Vec::new());
        }
        self.with(|c| Ok(c.client.query("SELECT t.name, (SELECT count(*) FROM log WHERE tenant_id = t.id) FROM tenants t ORDER BY t.id", &[])?.iter().map(|r| (r.get(0), r.get(1))).collect()))
    }

    /// From *alone* to *both*, with new servers split.
    pub fn tenants_on(&self) -> Result<()> {
        if self.state()? == State::Split {
            return Err("the tables have tenants already".into());
        }
        self.step("table of stores", "CREATE TABLE IF NOT EXISTS tenants (id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name text NOT NULL UNIQUE)")?;
        let name = crate::home();
        self.with(|c| c.client.execute("INSERT INTO tenants (name) SELECT $1 WHERE NOT EXISTS (SELECT 1 FROM tenants)", &[&name]).map(|_| ()))?;
        for t in TABLES.split(' ') {
            // With a default this touches no row.
            self.step(&format!("column in {t}"), &format!("ALTER TABLE {t} ADD COLUMN IF NOT EXISTS tenant_id integer NOT NULL DEFAULT 1"))?;
        }
        let parted = self.has("embeddings_1")?;
        for (t, _, _, cols) in KEYS {
            if t != "embeddings" || !parted {
                self.index("UNIQUE", &format!("{t}_by_tenant"), t, &format!("(tenant_id, {cols})"))?;
            }
        }
        for (name, t, cols, only) in INDEXES {
            self.index("", &format!("{name}_by_tenant"), t, &format!("(tenant_id, {cols}){only}"))?;
        }
        self.index("", "log_seq", "log", "(tenant_id, seq)")?;
        // For memories tagged into a place from elsewhere: without it a question about the smallest repo reads the
        // whole store.
        self.index("", "beliefs_also", "beliefs", "USING gin (also_in) WHERE content")?;
        if !parted {
            // A vector index can't have the tenant in it, so each store's vectors are a table of their own.
            self.step("vectors: check the column", "ALTER TABLE embeddings DROP CONSTRAINT IF EXISTS one_tenant; ALTER TABLE embeddings ADD CONSTRAINT one_tenant CHECK (tenant_id = 1) NOT VALID")?;
            self.step("vectors: read them for it", "ALTER TABLE embeddings VALIDATE CONSTRAINT one_tenant")?;
            self.step(
                "vectors: a table per store",
                "BEGIN;
                 ALTER TABLE embeddings RENAME TO embeddings_1;
                 ALTER TABLE embeddings_1 DROP CONSTRAINT embeddings_pkey;
                 ALTER TABLE embeddings_1 ADD CONSTRAINT embeddings_1_pkey PRIMARY KEY USING INDEX embeddings_by_tenant;
                 CREATE TABLE embeddings (LIKE embeddings_1 INCLUDING DEFAULTS INCLUDING STORAGE) PARTITION BY LIST (tenant_id);
                 ALTER TABLE embeddings ADD CONSTRAINT embeddings_pkey PRIMARY KEY (tenant_id, model, belief);
                 ALTER TABLE embeddings ATTACH PARTITION embeddings_1 FOR VALUES IN (1);
                 ALTER TABLE embeddings_1 DROP CONSTRAINT one_tenant;
                 COMMIT",
            )?;
        }
        self.count()?;
        let split = self.as_split(true);
        let models: Vec<(String, i32)> = self.with(|c| Ok(c.client.query("SELECT DISTINCT model, vector_dims(vec) FROM embeddings_1", &[])?.iter().map(|r| (r.get(0), r.get(1))).collect()))?;
        for (model, dims) in models {
            split.index_vectors(&model, dims as usize)?;
            println!("  vector index for {model}");
        }
        self.step("servers that start now know of tenants", "INSERT INTO meta VALUES ('tenants', 'on') ON CONFLICT (key) DO UPDATE SET value = 'on'")
    }

    /// Postgres never counts a table with partitions by itself, and guesses badly about a new column.
    fn count(&self) -> Result<()> {
        self.step("count the rows", &format!("ANALYZE {}", TABLES.replace(' ', ", ")))
    }

    /// From *split* or *both* to *both*, with new servers alone.
    pub fn tenants_off(&self) -> Result<()> {
        if self.state()? == State::Alone {
            return Err("the tables have no tenants".into());
        }
        let others: Vec<String> = self.tenants()?.into_iter().skip(1).filter(|t| t.1 > 0).map(|(n, k)| format!("`{n}` ({k} records)")).collect();
        if !others.is_empty() {
            return Err(format!("only one store fits without tenants, and this database also holds {}: export and empty it first", others.join(", ")));
        }
        for t in TABLES.split(' ') {
            self.step(&format!("default in {t}"), &format!("ALTER TABLE {t} ALTER tenant_id SET DEFAULT 1"))?;
        }
        self.index("UNIQUE", "embeddings_alone", "embeddings_1", "(model, belief)")?;
        // On the way there the old ones went last. If they never did, they are still in place.
        if self.yes("SELECT EXISTS (SELECT 1 FROM meta WHERE key = 'moved' AND value = '1')")? {
            for (t, _, _, cols) in KEYS.into_iter().filter(|k| k.0 != "embeddings") {
                self.index("UNIQUE", &format!("{t}_alone"), t, &format!("({cols})"))?;
            }
            for (name, t, cols, only) in INDEXES {
                self.index("", &format!("{name}_alone"), t, &format!("({cols}){only}"))?;
            }
        }
        // A `mem` from before private memories would show them to everybody.
        self.step(
            "servers that start now work alone",
            "BEGIN; INSERT INTO meta VALUES ('tenants', 'off') ON CONFLICT (key) DO UPDATE SET value = 'off';
             UPDATE meta SET value = '4' WHERE key = 'schema' AND NOT EXISTS (SELECT 1 FROM meta WHERE key = 'team'); COMMIT",
        )
    }

    /// Give up the keys that only the servers from before the restart needed.
    pub fn tenants_finish(&self) -> Result<()> {
        let on = match self.state()? {
            State::Both(on) => on,
            _ => return Err("nothing is half-way".into()),
        };
        // A mistake here stops every save, so look who is there. A connection from before there were tenants is nameless.
        let theirs = if on { format!("application_name IN ('', '{ALONE}')") } else { format!("application_name = '{SPLIT_UP}'") };
        let count = format!("SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND usename = current_user AND pid <> pg_backend_pid() AND {theirs}");
        let mut left = 1i64;
        // One that has just ended is still there for a moment.
        for _ in 0..20 {
            left = self.with(|c| Ok(c.client.query_one(&count, &[])?.get(0)))?;
            if left == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if left > 0 {
            return Err(format!("{left} connection(s) are from servers that haven't been restarted, and those couldn't save any more: restart them first"));
        }
        if on { self.finish_on() } else { self.finish_off() }
    }

    pub(super) fn finish_on(&self) -> Result<()> {
        self.swap("by_tenant", "alone")?;
        for t in TABLES.split(' ') {
            self.step(&format!("no default in {t}"), &format!("ALTER TABLE {t} ALTER tenant_id DROP DEFAULT"))?;
        }
        self.step(
            "a `mem` that knows of no tenants stays out",
            &format!("INSERT INTO meta VALUES ('schema', '{SPLIT}'), ('moved', '1') ON CONFLICT (key) DO UPDATE SET value = excluded.value"),
        )
    }

    fn finish_off(&self) -> Result<()> {
        if self.has("embeddings_1")? {
            let sql = "SELECT i.relname FROM pg_index x JOIN pg_class i ON i.oid = x.indexrelid JOIN pg_am a ON a.oid = i.relam WHERE a.amname = 'hnsw' AND x.indrelid = 'embeddings_1'::regclass";
            let vectors: Vec<String> = self.with(|c| Ok(c.client.query(sql, &[])?.iter().map(|r| r.get(0)).collect()))?;
            for name in vectors {
                self.step(&format!("vector index {name}"), &format!("DROP INDEX {name}"))?;
            }
            // Only the vectors of other stores go, and those stores are empty.
            self.step(
                "vectors: one table",
                "BEGIN;
                     ALTER TABLE embeddings DETACH PARTITION embeddings_1;
                     DROP TABLE embeddings;
                     ALTER TABLE embeddings_1 RENAME TO embeddings;
                     ALTER TABLE embeddings DROP CONSTRAINT embeddings_1_pkey, ADD CONSTRAINT embeddings_pkey PRIMARY KEY USING INDEX embeddings_alone;
                     COMMIT",
            )?;
        }
        self.swap("alone", "by_tenant")?;
        self.step("indexes that only tenants need", "DROP INDEX IF EXISTS log_seq, beliefs_also")?;
        for t in TABLES.split(' ') {
            self.step(&format!("no column in {t}"), &format!("ALTER TABLE {t} DROP COLUMN IF EXISTS tenant_id"))?;
        }
        self.count()?;
        self.step("no table of stores", "BEGIN; DELETE FROM meta WHERE key IN ('tenants', 'moved'); DROP TABLE tenants; COMMIT")
    }

    /// Put the keys and indexes whose names end in `new` in the place of those in use, or drop those that end in
    /// `old` if the ones in use are the ones to keep.
    fn swap(&self, new: &str, old: &str) -> Result<()> {
        for (t, key, kind, _) in KEYS {
            if self.has(&format!("{t}_{new}"))? {
                self.step(&format!("key of {t}"), &format!("ALTER TABLE {t} DROP CONSTRAINT {key}, ADD CONSTRAINT {key} {kind} USING INDEX {t}_{new}"))?;
            }
            self.step(&format!("other key of {t}"), &format!("DROP INDEX IF EXISTS {t}_{old}"))?;
        }
        for (name, ..) in INDEXES {
            if self.has(&format!("{name}_{new}"))? {
                self.step(&format!("index {name}"), &format!("BEGIN; DROP INDEX IF EXISTS {name}; ALTER INDEX {name}_{new} RENAME TO {name}; COMMIT"))?;
            }
            self.step(&format!("other index {name}"), &format!("DROP INDEX IF EXISTS {name}_{old}"))?;
        }
        Ok(())
    }
}
