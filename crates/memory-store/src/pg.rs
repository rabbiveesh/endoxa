//! The Postgres home. `log` holds the belief texts; the rest is an index over them, written in the
//! same transaction as each belief, so a reader never sees one without the other.
//!
//! Uses the blocking client, which must not be called from inside an async runtime.

use crate::{note_renames, Neighborhood, Query, Result, Scope, Store};
use memory_core::{content_id, keyword, Aspects, Belief, Graph, Id, Semantic, RENAMED_TO};
use postgres::types::ToSql;
use postgres::{Client, Config, NoTls, Row, Statement, Transaction};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

mod queue;
mod tenants;
pub use tenants::State;
mod side;

const SCHEMA_SQL: &str = include_str!("schema.sql");
/// Whose a memory is alone (`view.rs`); null: everyone's. A server that doesn't know of the column isn't disturbed by it.
const OWNER_SQL: [&str; 4] = [
    "ALTER TABLE beliefs ADD COLUMN IF NOT EXISTS owner text",
    "ALTER TABLE edges ADD COLUMN IF NOT EXISTS owner text",
    "ALTER TABLE terms ADD COLUMN IF NOT EXISTS owner text",
    "ALTER TABLE embeddings ADD COLUMN IF NOT EXISTS owner text",
];
/// Bump when `schema.sql` changes shape.
const SCHEMA: &str = "4";
/// The same for a database that a `mem` from before tenants and private memories has to stay out of.
const SPLIT: &str = "5";
/// Bump when what we derive from a belief's text changes (tokenizer, edge semantics, columns): the
/// next connection rebuilds the derived tables.
const DERIVED: &str = "1";

/// One store: a tenant of the database, and the connections it shares with the other stores of this server.
#[derive(Clone)]
pub struct Pg(Arc<Inner>, Tenant);

#[derive(Clone)]
struct Tenant {
    id: i32,
    name: Arc<str>,
}

struct Inner {
    config: Config,
    tls: bool,
    schema: String,
    /// The tables have a `tenant_id` (`tenants.rs`). Without, there is one store and the SQL is as if there were none.
    split: bool,
    lines: [Line; 2],
}

/// Connections for one kind of work, so that jobs can never hold the ones a waiting caller needs.
#[derive(Default)]
struct Line {
    pool: Mutex<Pool>,
    freed: Condvar,
}

/// Who waits for the answer: the work behind the answers (and the command line), or a caller.
/// Connections at once, how long to wait for one, and how long a statement may take.
/// A small database slows down for everyone well before it runs out of connections.
const LIMITS: [(usize, Duration, &str); 2] = [(4, Duration::from_secs(30), "8s"), (6, PATIENCE, "3s")];
/// How long a caller waits for a connection, and for a database that stopped answering.
const PATIENCE: Duration = Duration::from_secs(2);

/// A connection that remembers what it has prepared. A new statement costs a round trip more than one the
/// database knows, and a recall is some twenty statements.
struct Conn {
    client: Client,
    /// Whose rows it reads and writes now; 0 where there are no tenants. Set before every use, because connections
    /// pass between stores.
    tenant: i32,
    known: HashMap<String, Known>,
}

#[derive(Clone)]
struct Known {
    statement: Statement,
    /// The arguments we add: the store, and who reads.
    tenant: bool,
    who: bool,
}

/// The tables that hold memories or what is made from them, and the rest of what a store has.
const MEMORIES: [&str; 5] = ["log", "beliefs", "edges", "terms", "embeddings"];
const WORKING: [&str; 4] = ["saves", "jobs", "notes", "lines"];

fn ours(t: &str) -> bool {
    MEMORIES.contains(&t) || WORKING.contains(&t)
}

/// Every statement goes through here before the database sees it.
///
/// `FROM @beliefs b` is what the reader may see of this store's `beliefs`: what is everyone's and what is theirs.
/// `FROM @all_beliefs` is all of this store's, for the few that mean that. `@tenant` is the store. Returns the SQL,
/// and whether it takes the store and the reader as arguments after its own.
fn seen_by(sql: &str) -> (String, bool, bool) {
    let last = sql.split('$').skip(1).map(|p| p.chars().take_while(char::is_ascii_digit).collect::<String>().parse().unwrap_or(0)).max().unwrap_or(0);
    let tenant = format!("${}::int4", last + 1);
    let who = format!("${}", last + 2);
    let tenant_place = format!("${}", last + 1);
    let may = format!("(owner IS NULL OR owner = {who} OR {who} = '*')");
    let mut parts = sql.split('@');
    let mut out = parts.next().unwrap_or("").to_string();
    let (mut asks, mut asks_who) = (false, false);
    for part in parts {
        let end = part.find(|c: char| !c.is_ascii_lowercase() && c != '_').unwrap_or(part.len());
        let (name, rest) = part.split_at(end);
        match name.strip_prefix("all_").filter(|t| ours(t)) {
            Some(t) => out.push_str(&format!("(SELECT * FROM {t} WHERE tenant_id = {tenant})")),
            None if name == "tenant" => out.push_str(&tenant),
            // Where there are no tenants, only the reader (`alone`).
            None if name.starts_with("own_") => {
                let (t, may) = (&name[4..], format!("(owner IS NULL OR owner = {tenant_place} OR {tenant_place} = '*')"));
                out.push_str(&if t == "log" {
                    format!("(SELECT * FROM log l0 WHERE EXISTS (SELECT 1 FROM beliefs b0 WHERE b0.id = l0.id AND {may}))")
                } else {
                    format!("(SELECT * FROM {t} WHERE {may})")
                });
                out.push_str(rest);
                asks_who = true;
                continue;
            }
            // The record itself can't be changed, so whose it is stands beside it.
            None if name == "log" => {
                asks_who = true;
                out.push_str(&format!("(SELECT * FROM log l0 WHERE l0.tenant_id = {tenant} AND EXISTS (SELECT 1 FROM beliefs b0 WHERE b0.tenant_id = {tenant} AND b0.id = l0.id AND {may}))"));
            }
            None if MEMORIES.contains(&name) => {
                asks_who = true;
                out.push_str(&format!("(SELECT * FROM {name} WHERE tenant_id = {tenant} AND {may})"));
            }
            None if WORKING.contains(&name) => out.push_str(&format!("(SELECT * FROM {name} WHERE tenant_id = {tenant})")),
            None => {
                out.push('@');
                out.push_str(part);
                continue;
            }
        }
        asks = true;
        out.push_str(rest);
    }
    (out, asks, asks_who)
}

/// The same statement for tables that know of no tenants. When nothing can be private either, it is word for word
/// what it was before there were any.
fn alone(sql: &str, team: bool) -> String {
    let mut s = sql.replace("(tenant_id, ", "(").replace("VALUES (@tenant, ", "VALUES (").replace("SELECT @tenant, ", "SELECT ");
    for x in ["tenant_id", "e.tenant_id"] {
        s = s.replace(&format!("WHERE {x} = @tenant AND "), "WHERE ").replace(&format!(" WHERE {x} = @tenant"), "");
    }
    s = s.replace("@tenant", "1");
    for t in MEMORIES.iter().chain(&WORKING) {
        s = s.replace(&format!("@all_{t}"), t);
        if WORKING.contains(t) || !team {
            s = s.replace(&format!("@{t}"), t);
        } else {
            s = s.replace(&format!("@{t}"), &format!("@own_{t}"));
        }
    }
    s
}

/// Why a statement may not run: it touches a table without saying which store's rows it means, or it reads
/// memories without saying who for.
fn past_the_check(sql: &str) -> Option<String> {
    let spaced = sql.replace('(', " ( ").replace(')', " ) ").replace(',', " , ").replace(';', " ; ").replace('=', " = ");
    let w: Vec<&str> = spaced.split_whitespace().collect();
    let at = |i: usize| w.get(i).copied().unwrap_or("");
    // An `OR` outside of brackets would undo the store that a WHERE names.
    let mut depth = 0;
    let undone = w.iter().any(|x| {
        depth += (*x == "(") as i32 - (*x == ")") as i32;
        depth == 0 && x.eq_ignore_ascii_case("or")
    });
    let mine = |i: usize| !undone && at(i).eq_ignore_ascii_case("where") && at(i + 1).ends_with("tenant_id") && at(i + 2) == "=" && at(i + 3) == "@tenant";
    for (i, word) in w.iter().enumerate() {
        let t = at(i + 1).trim_matches('"');
        let t = t.rsplit('.').next().unwrap_or(t);
        if !ours(t) {
            continue;
        }
        let ok = match word.to_ascii_lowercase().as_str() {
            "from" if i > 0 && at(i - 1).eq_ignore_ascii_case("delete") => mine(i + 2),
            // `FOR UPDATE` has to name its table: through a subquery it would lock every row of it.
            "from" => WORKING.contains(&t) && mine(i + 2),
            "join" | "using" | "only" | "truncate" | "table" | "copy" => false,
            // In a list of tables, not of columns.
            "," => !w[..i]
                .iter()
                .rev()
                .map(|x| x.to_ascii_lowercase())
                .find(|x| ["select", "from", "truncate", "where", "by", "set", "into", "values"].contains(&x.as_str()))
                .is_some_and(|x| x == "from" || x == "truncate"),
            "update" => (i + 2..w.len()).any(mine),
            "into" => at(i + 2) == "(" && at(i + 3) == "tenant_id" && sql.contains("@tenant"),
            _ => true,
        };
        if !ok {
            return Some(format!("`{word} {t}` doesn't say whose rows it means: read `@{t}`, write with `tenant_id = @tenant`"));
        }
    }
    None
}

type Asked<T> = std::result::Result<T, postgres::Error>;
type Args<'a> = &'a [&'a (dyn ToSql + Sync)];

/// The statement for `sql`, checked and prepared once a connection.
fn know(known: &mut HashMap<String, Known>, split: bool, sql: &str, prepare: impl FnOnce(&str) -> Asked<Statement>) -> Asked<Known> {
    if let Some(k) = known.get(sql) {
        return Ok(k.clone());
    }
    // Better no answer than somebody else's memory in it.
    if let Some(why) = past_the_check(sql) {
        panic!("{why}");
    }
    let (text, tenant, who) = if split { seen_by(sql) } else { seen_by(&alone(sql, crate::team())) };
    let k = Known { statement: prepare(&text)?, tenant, who };
    known.insert(sql.to_string(), k.clone());
    Ok(k)
}

impl Known {
    fn ask<T>(&self, tenant: i32, args: Args, f: impl FnOnce(&Statement, Args) -> T) -> T {
        let who = crate::viewer();
        let mut args = args.to_vec();
        if self.tenant {
            args.push(&tenant);
        }
        if self.who {
            args.push(&who);
        }
        f(&self.statement, &args)
    }
}

/// The ways to ask, the same in and out of a transaction.
macro_rules! asking {
    ($through:ident) => {
        fn known(&mut self, sql: &str) -> Asked<Known> {
            know(&mut self.known, self.tenant != 0, sql, |s| self.$through.prepare(s))
        }
        fn query(&mut self, sql: &str, args: Args) -> Asked<Vec<Row>> {
            self.known(sql)?.ask(self.tenant, args, |st, args| self.$through.query(st, args))
        }
        fn query_one(&mut self, sql: &str, args: Args) -> Asked<Row> {
            self.known(sql)?.ask(self.tenant, args, |st, args| self.$through.query_one(st, args))
        }
        fn query_opt(&mut self, sql: &str, args: Args) -> Asked<Option<Row>> {
            self.known(sql)?.ask(self.tenant, args, |st, args| self.$through.query_opt(st, args))
        }
        fn execute(&mut self, sql: &str, args: Args) -> Asked<u64> {
            self.known(sql)?.ask(self.tenant, args, |st, args| self.$through.execute(st, args))
        }
    };
}

impl Conn {
    asking!(client);
    fn transaction(&mut self) -> Asked<Tx<'_>> {
        Ok(Tx { t: self.client.transaction()?, tenant: self.tenant, known: &mut self.known })
    }
    /// One snapshot for every read.
    fn snapshot(&mut self) -> Asked<Tx<'_>> {
        let t = self.client.build_transaction().isolation_level(postgres::IsolationLevel::RepeatableRead).read_only(true).start()?;
        Ok(Tx { t, tenant: self.tenant, known: &mut self.known })
    }
}

/// A transaction that can only ask what a connection can.
struct Tx<'a> {
    t: Transaction<'a>,
    tenant: i32,
    known: &'a mut HashMap<String, Known>,
}

impl Tx<'_> {
    asking!(t);
    fn commit(self) -> Asked<()> {
        self.t.commit()
    }
    /// Tables and settings, which belong to no store. Nothing else.
    fn set_up(&mut self, sql: &str) -> Asked<()> {
        self.t.batch_execute(sql)
    }
}

#[derive(Default)]
struct Pool {
    idle: Vec<Conn>,
    out: usize,
}

/// A place in a line, given back however its holder ends.
struct Place<'a>(&'a Line);

impl Line {
    fn pool(&self) -> std::sync::MutexGuard<'_, Pool> {
        self.pool.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn place(&self, most: usize, patience: Duration) -> Result<(Place<'_>, Option<Conn>)> {
        let (mut p, _) = self.freed.wait_timeout_while(self.pool(), patience, |p| p.out >= most).unwrap_or_else(|e| e.into_inner());
        if p.out >= most {
            return Err(format!("{BUSY}: every connection to the database is in use"));
        }
        p.out += 1;
        Ok((Place(self), p.idle.pop()))
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        self.0.pool().out -= 1;
        self.0.freed.notify_one();
    }
}

/// How an error for want of a free connection starts.
pub const BUSY: &str = "busy";

/// The store this thread works in, over the process's one set of connections to `MEM_DATABASE_URL`. Set up on
/// first use.
pub fn shared(url: &str) -> Result<Pg> {
    static READY: Mutex<Vec<Pg>> = Mutex::new(Vec::new());
    let Some(name) = crate::store_here() else { return Err(NO_STORE.into()) };
    let mut ready = READY.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(p) = ready.iter().find(|p| *p.1.name == *name) {
        return Ok(p.clone());
    }
    if ready.is_empty() {
        ready.push(Pg::connect(url, &std::env::var("MEM_DATABASE_SCHEMA").unwrap_or_else(|_| "endoxa".into()))?);
    }
    let home = ready[0].clone();
    if *home.1.name == *name {
        return Ok(home);
    }
    let p = home.beside_it(&name)?;
    ready.push(p.clone());
    Ok(p)
}

/// A thread of a server with several stores asked for memories without having been told whose.
pub const NO_STORE: &str = "no store: nothing says which one this is for";

fn say(e: postgres::Error) -> String {
    match e.as_db_error() {
        Some(d) => format!("{}: {}", d.code().code(), d.message()),
        None => {
            // The driver's own text says only "error connecting to server"; the cause says why.
            let mut s = e.to_string();
            let mut src = std::error::Error::source(&e);
            while let Some(x) = src {
                s = format!("{s}: {x}");
                src = x.source();
            }
            s
        }
    }
}

impl Pg {
    /// Connect, create or upgrade `schema`, and rebuild the derived tables if this build derives
    /// them differently.
    pub fn connect(url: &str, schema: &str) -> Result<Pg> {
        if schema.is_empty() || !schema.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_') {
            return Err(format!("bad schema name '{schema}' (lowercase letters, digits and _ only)"));
        }
        let mut config: Config = url.parse().map_err(say)?;
        if config.get_connect_timeout().is_none() {
            config.connect_timeout(Duration::from_secs(30)); // a paused cluster takes a while to wake
        }
        let tls = config.get_ssl_mode() != postgres::config::SslMode::Disable;
        let schema = schema.to_string();
        // What a database held before it knew of tenants is the first one's.
        let home = Tenant { id: 1, name: crate::home().into() };
        let first = Pg(Arc::new(Inner { config: config.clone(), tls, schema: schema.clone(), split: false, lines: Default::default() }), home.clone());
        first.migrate()?;
        let split = matches!(first.state()?, State::Both(true) | State::Split);
        first.as_split(split).check_name()?.settle_in()?;
        // It answered, so from here on a slow connection is an outage, and a caller should hear so.
        config.connect_timeout(PATIENCE);
        // A database host that vanished says nothing. Without these a query waits minutes for it.
        config.tcp_user_timeout(Duration::from_secs(5)).keepalives_idle(Duration::from_secs(3)).keepalives_interval(Duration::from_secs(1)).keepalives_retries(3);
        Ok(Pg(Arc::new(Inner { config, tls, schema, split, lines: Default::default() }), home))
    }

    fn as_split(&self, split: bool) -> Pg {
        let i = &self.0;
        Pg(Arc::new(Inner { config: i.config.clone(), tls: i.tls, schema: i.schema.clone(), split, lines: Default::default() }), self.1.clone())
    }

    /// A new connection. `connect_timeout` only covers reaching the host, and an overloaded database takes the
    /// call and then says nothing, so a caller doesn't wait for it here.
    fn client(&self, who: usize) -> Result<Conn> {
        if who == 0 {
            return self.dial(who);
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let me = self.clone();
        std::thread::spawn(move || tx.send(me.dial(who)));
        rx.recv_timeout(PATIENCE).unwrap_or_else(|_| Err(format!("{BUSY}: the database takes too long to connect")))
    }

    fn dial(&self, who: usize) -> Result<Conn> {
        let mut c = if self.0.tls {
            let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
            let conf = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
                .with_safe_default_protocol_versions()
                .map_err(|e| e.to_string())?
                .with_root_certificates(roots)
                .with_no_client_auth();
            self.0.config.connect(tokio_postgres_rustls::MakeRustlsConnect::new(conf)).map_err(say)?
        } else {
            self.0.config.connect(NoTls).map_err(say)?
        };
        // An import, an export or the clean-up may read everything; nobody waits for those.
        let limit = if who == 0 && !crate::SERVING.load(std::sync::atomic::Ordering::SeqCst) { "2min" } else { LIMITS[who].2 };
        // A save waits until the disk has it, and nothing else does. What a server's jobs write can be lost with a
        // crash of the database only together with everything after it, their being done included, so the
        // jobs run again.
        let wait = if who == 0 && crate::SERVING.load(std::sync::atomic::Ordering::SeqCst) { "off" } else { "on" };
        // Little memory each and no helpers: some 30 of us share a database that has 1 GB, and its own settings
        // would let every sort take 64 MB of it.
        c.batch_execute(&format!(
            "SET search_path TO {}, public; SET jit TO off; SET plan_cache_mode TO force_custom_plan; SET work_mem TO '8MB';
             SET max_parallel_workers_per_gather TO 0; SET statement_timeout TO '{limit}'; SET synchronous_commit TO {wait}; SET application_name TO '{}'",
            self.0.schema,
            if self.0.split { tenants::SPLIT_UP } else { tenants::ALONE }
        ))
        .map_err(say)?;
        Ok(Conn { client: c, tenant: 0, known: HashMap::new() })
    }

    /// Run `f` on a pooled connection. A connection that died while idle (the server restarted, or
    /// paused) is replaced once; everything we run is safe to run twice.
    fn with<T>(&self, mut f: impl FnMut(&mut Conn) -> std::result::Result<T, postgres::Error>) -> Result<T> {
        let who = usize::from(crate::waited_for());
        if crate::too_late() {
            return Err(format!("{BUSY}: the database is too slow to answer in time"));
        }
        let line = &self.0.lines[who];
        let (_place, pooled) = line.place(LIMITS[who].0, LIMITS[who].1)?;
        let reused = pooled.is_some();
        let mut c = match pooled {
            Some(c) => c,
            None => self.client(who)?,
        };
        let tenant = if self.0.split { self.1.id } else { 0 };
        c.tenant = tenant;
        let mut r = f(&mut c);
        if r.is_err() && reused && c.client.is_closed() {
            line.pool().idle.clear();
            c = self.client(who)?;
            c.tenant = tenant;
            r = f(&mut c);
        }
        if r.is_err() {
            c.known.clear(); // a table that was changed meanwhile needs them prepared again
        }
        if !c.client.is_closed() {
            line.pool().idle.push(c);
        }
        r.map_err(say)
    }

    fn migrate(&self) -> Result<()> {
        let schema = &self.0.schema;
        let current = self.with(|c| {
            let there: bool = c.query_one("SELECT to_regclass($1) IS NOT NULL", &[&format!("{schema}.meta")])?.get(0);
            if !there {
                return Ok(None);
            }
            let rows = c.query("SELECT key, value FROM meta", &[])?;
            Ok(Some(rows.iter().map(|r| (r.get(0), r.get(1))).collect::<HashMap<String, String>>()))
        })?;
        let is = |k: &str, v: &str| current.as_ref().and_then(|m| m.get(k)).is_some_and(|x| x == v);
        if let Some(v) = current.as_ref().and_then(|m| m.get("schema")) {
            if v.parse::<u32>().unwrap_or(0) > SPLIT.parse().unwrap() {
                return Err(format!("the database was set up by a newer `mem` (schema {v}, this build knows {SPLIT})"));
            }
        }
        if !is("schema", SCHEMA) && !is("schema", SPLIT) {
            self.with(|c| {
                let mut t = c.transaction()?;
                set_timeout(&mut t, "0")?;
                lock(&mut t)?;
                t.set_up(&format!("CREATE SCHEMA IF NOT EXISTS {schema}"))?;
                if t.query_opt("SELECT 1 FROM pg_extension WHERE extname = 'vector'", &[])?.is_none() {
                    t.set_up("CREATE EXTENSION vector SCHEMA public")?;
                }
                t.set_up("CREATE TABLE IF NOT EXISTS meta (key text PRIMARY KEY, value text NOT NULL)")?;
                t.set_up(SCHEMA_SQL)?;
                set_meta(&mut t, "schema", SCHEMA)?;
                t.commit()
            })
            .map_err(|e| format!("setting up the schema failed: {e} (pgvector must be installed, or enabled for this database)"))?;
        }
        if !is("owner", "1") {
            for sql in OWNER_SQL {
                // Never long in the line for the lock: everybody who comes after waits behind us.
                for again in 0.. {
                    match self.with(|c| c.client.batch_execute(&format!("SET lock_timeout TO '1500ms'; {sql}; RESET lock_timeout"))) {
                        Err(e) if again < 20 && e.starts_with("55P03") => std::thread::sleep(Duration::from_millis(500)),
                        r => {
                            r?;
                            break;
                        }
                    }
                }
            }
            self.with(|c| c.execute("INSERT INTO meta VALUES ('owner', '1') ON CONFLICT DO NOTHING", &[]).map(|_| ()))?;
        }
        // Several stores in a database that holds nothing yet: there is nobody to wait for.
        if !crate::stores().is_empty() && self.state()? == State::Alone && self.empty()? {
            self.tenants_on()?;
            self.finish_on()?;
        }
        Ok(())
    }

    /// Which store this is, so that a server given the other store's database stops instead of mixing them.
    fn check_name(self) -> Result<Pg> {
        let name = &*self.1.name;
        let held: Option<String> = self.with(|c| {
            if self.0.split {
                return Ok(c.query_opt("SELECT name FROM tenants WHERE id = 1", &[])?.map(|r| r.get(0)));
            }
            if std::env::var("MEM_STORE").is_ok_and(|n| !n.is_empty()) {
                c.execute("INSERT INTO meta VALUES ('store', $1) ON CONFLICT DO NOTHING", &[&name])?;
            }
            Ok(c.query_opt("SELECT value FROM meta WHERE key = 'store'", &[])?.map(|r| r.get(0)))
        })?;
        match held {
            Some(held) if held != name => Err(format!("this database holds the store `{held}`, not `{name}`: check MEM_DATABASE_URL and MEM_STORE")),
            _ => Ok(self),
        }
    }

    /// Another store in the same database, made on first use when this server is to hold it.
    pub fn beside_it(&self, name: &str) -> Result<Pg> {
        if !self.0.split {
            return Err(format!("the store `{name}` needs tables that keep stores apart: run `mem db tenants on` first (docs/hosting.md)"));
        }
        let make = crate::stores().iter().any(|s| s.0 == name);
        let id: Option<i32> = self.with(|c| {
            let find = "SELECT id FROM tenants WHERE name = $1";
            if make && c.query_opt(find, &[&name])?.is_none() {
                c.execute("INSERT INTO tenants (name) VALUES ($1) ON CONFLICT DO NOTHING", &[&name])?;
            }
            let id: Option<i32> = c.query_opt(find, &[&name])?.map(|r| r.get(0));
            if let Some(id) = id {
                // Its vectors' own table. Attached, not made in place, because that would stop everybody's recalls to do it.
                let mut t = c.transaction()?;
                lock(&mut t)?;
                if !t.query_one("SELECT to_regclass($1) IS NOT NULL", &[&format!("embeddings_{id}")])?.get::<_, bool>(0) {
                    t.set_up(&format!(
                        "CREATE TABLE embeddings_{id} (LIKE embeddings INCLUDING STORAGE);
                         ALTER TABLE embeddings_{id} ADD CONSTRAINT embeddings_{id}_pkey PRIMARY KEY (tenant_id, model, belief);
                         ALTER TABLE embeddings ATTACH PARTITION embeddings_{id} FOR VALUES IN ({id})"
                    ))?;
                }
                t.commit()?;
            }
            Ok(id)
        })?;
        let id = id.ok_or_else(|| format!("this database has no store `{name}`"))?;
        let p = Pg(self.0.clone(), Tenant { id, name: name.into() });
        p.settle_in()?;
        Ok(p)
    }

    /// Bring what is derived for this store up to this build.
    fn settle_in(&self) -> Result<()> {
        let (derived, team) = (self.mark("derived"), self.mark("team"));
        let marks: HashMap<String, String> = self.with(|c| Ok(c.query("SELECT key, value FROM meta", &[])?.iter().map(|r| (r.get(0), r.get(1))).collect()))?;
        let is = |k: &str, v: &str| marks.get(k).is_some_and(|x| x == v);
        let new_team = crate::team() && !is(&team, "1");
        if !crate::team() && is(&team, "1") {
            return Err("this store has private memories: set MEM_TEAM=1".into());
        }
        if new_team || !is(&derived, DERIVED) {
            self.reindex()?;
        }
        if new_team {
            // A `mem` from before would show them to everybody.
            self.with(|c| {
                let mut t = c.transaction()?;
                set_meta(&mut t, &team, "1")?;
                set_meta(&mut t, "schema", SPLIT)?;
                t.commit()
            })?;
        }
        Ok(())
    }

    /// The name in `meta` of something about this store. The first one's are as they were when it was alone.
    fn mark(&self, what: &str) -> String {
        if self.1.id == 1 { what.into() } else { format!("{what}/{}", self.1.id) }
    }

    /// Rebuild every derived table from `log`. Vectors stay: they depend on the claim and the model,
    /// and neither changes.
    pub fn reindex(&self) -> Result<usize> {
        self.with(|c| {
            let mut t = c.transaction()?;
            set_timeout(&mut t, "0")?;
            lock(&mut t)?;
            for sql in ["DELETE FROM beliefs WHERE tenant_id = @tenant", "DELETE FROM edges WHERE tenant_id = @tenant", "DELETE FROM terms WHERE tenant_id = @tenant"] {
                t.execute(sql, &[])?;
            }
            let mut n = 0;
            let mut last = 0i64;
            loop {
                let rows = t.query("SELECT seq, md FROM @all_log WHERE seq > $1 ORDER BY seq LIMIT 1000", &[&last])?;
                let Some(l) = rows.last() else { break };
                last = l.get(0);
                let batch: Vec<Belief> = rows.iter().filter_map(|r| Belief::parse(r.get(1))).collect();
                n += batch.len();
                derive(&mut t, &batch)?;
            }
            t.execute("UPDATE embeddings e SET owner = b.owner FROM @all_beliefs b WHERE e.tenant_id = @tenant AND b.id = e.belief AND e.owner IS DISTINCT FROM b.owner", &[])?;
            set_meta(&mut t, &self.mark("derived"), DERIVED)?;
            t.commit()?;
            Ok(n)
        })
    }

    /// Record many beliefs at once. Returns (added, ids already there with DIFFERENT text).
    pub fn put_all(&self, items: &[(String, String)]) -> Result<(usize, Vec<Id>)> {
        let (mut added, mut differ) = (0, Vec::new());
        for chunk in items.chunks(500) {
            let ids: Vec<&str> = chunk.iter().map(|x| x.0.as_str()).collect();
            let mds: Vec<&str> = chunk.iter().map(|x| x.1.as_str()).collect();
            let (new, diff) = self.with(|c| {
                let mut t = c.transaction()?;
                share(&mut t)?;
                let new: HashSet<String> = t
                    .query(
                        "INSERT INTO log (tenant_id, id, md) SELECT @tenant, * FROM unnest($1::text[], $2::text[]) ON CONFLICT (tenant_id, id) DO NOTHING RETURNING id",
                        &[&ids, &mds],
                    )?
                    .iter()
                    .map(|r| r.get(0))
                    .collect();
                let diff: Vec<String> = t
                    .query("SELECT l.id FROM @all_log l JOIN unnest($1::text[], $2::text[]) AS n(id, md) USING (id) WHERE l.md <> n.md", &[&ids, &mds])?
                    .iter()
                    .map(|r| r.get(0))
                    .collect();
                let mut seen = HashSet::new();
                let batch: Vec<Belief> = chunk
                    .iter()
                    .filter(|(id, _)| new.contains(id) && seen.insert(id.clone()))
                    .filter_map(|(_, md)| Belief::parse(md))
                    .collect();
                derive(&mut t, &batch)?;
                t.commit()?;
                Ok((new.len(), diff))
            })?;
            added += new;
            differ.extend(diff);
        }
        Ok((added, differ))
    }

    /// Every belief's id and text, in the order they were recorded.
    pub fn texts(&self) -> Result<Vec<(Id, String)>> {
        self.with(|c| Ok(c.query("SELECT id, md FROM @log ORDER BY seq", &[])?.iter().map(|r| (r.get(0), r.get(1))).collect()))
    }

    /// Rows per table and bytes on disk, for `mem db status`.
    pub fn status(&self) -> Result<Vec<(String, i64, i64)>> {
        self.with(|c| {
            let mut out = Vec::new();
            for t in ["log", "beliefs", "edges", "terms", "embeddings", "saves", "jobs", "notes", "lines"] {
                let r = c.query_one(&format!("SELECT count(*), pg_total_relation_size('{t}'::regclass) FROM @all_{t}"), &[])?;
                out.push((t.to_string(), r.get(0), r.get(1)));
            }
            Ok(out)
        })
    }

    /// The reads that don't load everything fetch the repo renames on the side.
    fn read_renames(&self) -> Result<()> {
        let g = self.with(|c| {
            let ids: Vec<Id> = c.query("SELECT carrier FROM @edges WHERE kind = $1", &[&RENAMED_TO])?.iter().map(|r| r.get(0)).collect();
            if ids.is_empty() { Ok(graph(std::iter::empty())) } else { closure(c, &ids) }
        })?;
        note_renames(&g);
        Ok(())
    }

    /// The `k` beliefs in scope at one end of the ranking by likeness to `id`, `id` itself, and whatever
    /// decides their standing.
    /// The vector index for one store and one model, made when the first vectors come, so that it only ever grows:
    /// building it over 157,000 takes minutes and more memory than a small database has.
    pub fn index_vectors(&self, model: &str, dims: usize) -> Result<()> {
        if !self.0.split {
            return Ok(());
        }
        static MADE: Mutex<Option<HashSet<(String, i32, String)>>> = Mutex::new(None);
        let key = (self.0.schema.clone(), self.1.id, model.to_string());
        if MADE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default().contains(&key) {
            return Ok(());
        }
        let table = format!("embeddings_{}", self.1.id);
        let name = format!("{table}_{}", &content_id(&format!("{model}|{dims}"))[2..]);
        let made = self.with(|c| {
            // One server at a time. The others go on without: a question finds the same, only slower.
            if !c.query_one("SELECT pg_try_advisory_lock($1::int8 - @tenant)", &[&LOCK])?.get::<_, bool>(0) {
                return Ok(false);
            }
            let is = "SELECT i.indisvalid FROM pg_index i WHERE i.indexrelid = to_regclass($1)";
            let there: Option<bool> = c.query_opt(is, &[&name])?.map(|r| r.get(0));
            let made = if there == Some(true) {
                Ok(())
            } else {
                // In a store with many vectors already, saves mustn't wait for it: `CONCURRENTLY`, which waits itself until
                // every older transaction in the database is over. One that was cut off is left invalid, and made again.
                let many: bool = c.query_one("SELECT count(*) > 5000 FROM (SELECT FROM @embeddings WHERE model = $1 LIMIT 5001) x", &[&model])?.get(0);
                let beside = if many { "CONCURRENTLY" } else { "" };
                [
                    format!("SET statement_timeout = {}", if many { "0" } else { "'10s'" }),
                    format!("DROP INDEX {beside} IF EXISTS {name}"),
                    format!("CREATE INDEX {beside} {name} ON {table} USING hnsw ((vec::halfvec({dims})) halfvec_cosine_ops) WHERE model = '{}'", model.replace('\'', "''")),
                ]
                .iter()
                .try_for_each(|sql| c.client.batch_execute(sql))
            };
            c.client.batch_execute("RESET statement_timeout")?;
            c.query_one("SELECT pg_advisory_unlock($1::int8 - @tenant)", &[&LOCK])?;
            made.map(|_| true)
        })?;
        if made {
            MADE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default().insert(key);
        }
        Ok(())
    }

    fn beside(&self, scope: &Scope, model: &str, id: &str, k: usize, order: &str) -> Result<(Graph, HashMap<Id, Vec<f32>>)> {
        let seen = visible(false);
        let sql = |vec: &str| {
            format!(
                // The vectors are only fetched for those that made it: converting all of them took longer than comparing.
                "WITH near AS MATERIALIZED (
                   SELECT e.belief FROM @embeddings e JOIN @beliefs b ON b.id = e.belief
                   WHERE e.model = $5 AND b.id <> $6 AND {seen} ORDER BY e.{vec} <=> (SELECT {vec} FROM @embeddings WHERE model = $5 AND belief = $6) {order} LIMIT $7
                 )
                 SELECT belief, vec::real[] FROM @embeddings WHERE model = $5 AND belief IN (SELECT belief FROM near UNION ALL SELECT $6)"
            )
        };
        let private = Aspects::audience_rank("private") as i16;
        self.with(|c| {
            let mut t = c.snapshot()?;
            let how = format!(
                "SELECT (SELECT count(*) FROM (SELECT FROM @beliefs b WHERE {seen} LIMIT {MANY} + 1) x) > {MANY}, (SELECT vector_dims(vec) FROM @embeddings WHERE model = $5 AND belief = $6)"
            );
            let row = t.query_one(&how, &[&scope.home, &scope.tags, &scope.soft, &private, &model, &id])?;
            // The index only knows what is near.
            let sql = match row.get::<_, Option<i32>>(1) {
                Some(dims) if self.0.split && order == "ASC" && row.get::<_, bool>(0) => {
                    t.set_up(BY_INDEX)?;
                    sql(&format!("vec::halfvec({dims})"))
                }
                _ => sql("vec"),
            };
            let rows = t.query(&sql, &[&scope.home, &scope.tags, &scope.soft, &private, &model, &id, &(k as i64)])?;
            t.commit()?;
            let vectors: HashMap<Id, Vec<f32>> = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
            let seeds: Vec<Id> = vectors.keys().cloned().chain([id.to_string()]).collect();
            Ok((closure(c, &seeds)?, vectors))
        })
    }

    pub fn put_vectors(&self, model: &str, items: &[(&str, &[f32])]) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        self.with(|c| {
            let mut t = c.transaction()?;
            let sql = "INSERT INTO embeddings (tenant_id, model, belief, vec, owner)
                 SELECT @tenant, $1, $2, $3::real[]::halfvec, CASE WHEN b.id IS NULL THEN '!' ELSE b.owner END
                 FROM (SELECT) AS one LEFT JOIN @all_beliefs b ON b.id = $2 ON CONFLICT DO NOTHING";
            for (id, v) in items {
                t.execute(sql, &[&model, id, v])?;
            }
            t.commit()
        })?;
        // Without it a question only takes longer, so failing to make it doesn't fail the save.
        if let Err(e) = self.index_vectors(model, items[0].1.len()) {
            eprintln!("couldn't make the vector index: {e}");
        }
        Ok(())
    }
}

/// Writers of beliefs share this lock; a rebuild takes it alone, so no belief lands half-indexed.
const LOCK: i64 = 0x656e646f7861;
fn lock(t: &mut Tx) -> std::result::Result<(), postgres::Error> {
    t.execute("SELECT pg_advisory_xact_lock($1::int8 + @tenant - 1)", &[&LOCK]).map(|_| ())
}
fn share(t: &mut Tx) -> std::result::Result<(), postgres::Error> {
    t.execute("SELECT pg_advisory_xact_lock_shared($1::int8 + @tenant - 1)", &[&LOCK]).map(|_| ())
}

fn set_timeout(t: &mut Tx, limit: &str) -> std::result::Result<(), postgres::Error> {
    t.set_up(&format!("SET LOCAL statement_timeout = '{limit}'"))
}

fn set_meta(t: &mut Tx, k: &str, v: &str) -> std::result::Result<(), postgres::Error> {
    t.execute("INSERT INTO meta VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = $2", &[&k, &v]).map(|_| ())
}

fn semantic(s: Semantic) -> &'static str {
    match s {
        Semantic::Defeat => "defeat",
        Semantic::Justify => "justify",
        Semantic::Collapse => "collapse",
        Semantic::Annotate => "annotate",
    }
}

/// Whose each of these is, for those that are somebody's. An edge is as private as what it touches, so what they
/// touch is looked up too.
fn owners(t: &mut Tx, beliefs: &[Belief]) -> std::result::Result<HashMap<Id, String>, postgres::Error> {
    if !crate::team() {
        return Ok(HashMap::new());
    }
    let ends: Vec<&str> = beliefs.iter().filter_map(|b| b.relation.as_ref()).flat_map(|r| [r.subject.as_str(), r.object.as_str()]).collect();
    let rows = t.query("SELECT id, owner FROM @all_beliefs WHERE id = ANY($1) AND owner IS NOT NULL", &[&ends])?;
    let mut of: HashMap<Id, String> = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
    let (content, edges): (Vec<&Belief>, Vec<&Belief>) = beliefs.iter().partition(|b| b.relation.is_none());
    for b in content.into_iter().chain(edges) {
        if let Some(o) = crate::view::owner(b, &of) {
            of.insert(b.id.clone(), o);
        }
    }
    Ok(of)
}

/// Write the derived rows for beliefs that have none yet.
fn derive(t: &mut Tx, beliefs: &[Belief]) -> std::result::Result<(), postgres::Error> {
    if beliefs.is_empty() {
        return Ok(());
    }
    let belief = "INSERT INTO beliefs (tenant_id, id, slug, claim, scope, also_in, txn_time, content, branch_only, audience, terms, owner)
                  VALUES (@tenant, $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)";
    let of = owners(t, beliefs)?;
    let (mut e_owner, mut t_owner): (Vec<Option<&str>>, Vec<Option<&str>>) = (vec![], vec![]);
    let (mut e_carrier, mut e_subject, mut e_object, mut e_kind, mut e_sem) = (vec![], vec![], vec![], vec![], vec![]);
    let (mut t_term, mut t_belief, mut t_tf): (Vec<String>, Vec<&str>, Vec<i32>) = (vec![], vec![], vec![]);
    for b in beliefs {
        let content = b.relation.is_none();
        let owner = of.get(&b.id).map(String::as_str);
        let toks = if content { keyword::tokens(&b.claim) } else { Vec::new() };
        t.execute(
            belief,
            &[
                &b.id,
                &b.slug,
                &b.claim,
                &b.scope,
                &b.also_in,
                &b.txn_time,
                &content,
                &(b.aspects.generality.as_deref() == Some("branch")),
                &(Aspects::audience_rank(b.aspects.audience()) as i16),
                &(toks.len() as i32),
                &owner,
            ],
        )?;
        let inline = b.edges.iter().map(|e| (&b.id, &e.target, &e.kind));
        let reified = b.relation.iter().map(|r| (&r.subject, &r.object, &r.kind));
        for (s, o, k) in inline.chain(reified) {
            e_owner.push(owner);
            e_carrier.push(b.id.as_str());
            e_subject.push(s.as_str());
            e_object.push(o.as_str());
            e_kind.push(k.as_str());
            e_sem.push(semantic(k.semantic()));
        }
        let mut tf: HashMap<String, i32> = HashMap::new();
        for w in toks {
            *tf.entry(w).or_default() += 1;
        }
        for (w, n) in tf {
            t_owner.push(owner);
            t_term.push(w);
            t_belief.push(&b.id);
            t_tf.push(n);
        }
    }
    t.execute(
        "INSERT INTO edges (tenant_id, carrier, subject, object, kind, semantic, owner) SELECT @tenant, * FROM unnest($1::text[], $2::text[], $3::text[], $4::text[], $5::text[], $6::text[])",
        &[&e_carrier, &e_subject, &e_object, &e_kind, &e_sem, &e_owner],
    )?;
    t.execute("INSERT INTO terms (tenant_id, term, belief, tf, owner) SELECT @tenant, * FROM unnest($1::text[], $2::text[], $3::int[], $4::text[])", &[&t_term, &t_belief, &t_tf, &t_owner])?;
    Ok(())
}

/// Leave the `most` candidates that will rank highest, and the top quarter of that by either score alone. True
/// if any had to go. The caller's own ranking adds a little for confidence, so `most` is to be several times
/// what it shows.
fn keep_best(cosine: &mut HashMap<Id, f32>, bm25: &mut HashMap<Id, f32>, most: usize, keyword: f32) -> bool {
    let ids: HashSet<&Id> = cosine.keys().chain(bm25.keys()).collect();
    if ids.len() <= most {
        return false;
    }
    let top = |m: &HashMap<Id, f32>| m.values().copied().fold(0.0, f32::max);
    let (closest, best) = (top(cosine), top(bm25));
    let words = |id: &Id| if best > 0.0 { bm25.get(id).copied().unwrap_or(0.0) / best } else { 0.0 };
    // One without a vector yet goes by its words, as in the caller's ranking.
    let blended = |id: &Id| cosine.get(id).map_or((closest + keyword) * words(id), |c| c + keyword * words(id));
    let first = |score: &dyn Fn(&Id) -> f32, n: usize| -> Vec<Id> {
        let mut v: Vec<(f32, &Id)> = ids.iter().map(|id| (score(id), *id)).collect();
        v.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        v.into_iter().take(n).map(|x| x.1.clone()).collect()
    };
    let mut keep: HashSet<Id> = first(&blended, most).into_iter().collect();
    keep.extend(first(&words, most / 4));
    keep.extend(first(&|id| cosine.get(id).copied().unwrap_or(0.0), most / 4));
    cosine.retain(|id, _| keep.contains(id));
    bm25.retain(|id, _| keep.contains(id));
    true
}

fn graph(texts: impl Iterator<Item = String>) -> Graph {
    let mut beliefs: Vec<Belief> = texts.filter_map(|md| Belief::parse(&md)).collect();
    beliefs.sort_by(|a, b| a.slug.cmp(&b.slug)); // as Graph::load_dir does
    Graph::from_beliefs(beliefs)
}

/// The beliefs in `seeds`, every edge touching them with its endpoints, and then, to a fixpoint,
/// whatever can change the standing of anything already in the set: edges that defeat it, edges
/// that justify it, and its duplicate cluster. That is exactly what `Graph::defeated()` reads, so
/// resolving this graph gives each seed the same answer as resolving the whole store.
const CLOSURE: &str = "
WITH RECURSIVE near AS (
  SELECT unnest($1::text[]) AS id
  UNION
  SELECT x.id FROM unnest($1::text[]) AS s(id) CROSS JOIN LATERAL (
    SELECT unnest(ARRAY[e.carrier, e.object]) FROM @edges e WHERE e.subject = s.id
    UNION ALL
    SELECT unnest(ARRAY[e.carrier, e.subject]) FROM @edges e WHERE e.object = s.id
    UNION ALL
    SELECT unnest(ARRAY[e.subject, e.object]) FROM @edges e WHERE e.carrier = s.id
  ) AS x(id)
), seen AS (
  SELECT id FROM near
  UNION
  SELECT x.id FROM seen s CROSS JOIN LATERAL (
    SELECT unnest(ARRAY[e.carrier, e.subject]) FROM @edges e WHERE e.object = s.id AND e.semantic IN ('defeat', 'collapse')
    UNION ALL
    SELECT unnest(ARRAY[e.carrier, e.object]) FROM @edges e WHERE e.subject = s.id AND e.semantic IN ('justify', 'collapse')
  ) AS x(id)
)
-- OFFSET 0 keeps this one index lookup per belief: the planner can't tell how small `seen` is and
-- would otherwise read the whole log to join it.
SELECT l.md FROM seen CROSS JOIN LATERAL (SELECT md FROM @log WHERE id = seen.id OFFSET 0) l";

fn closure(c: &mut Conn, seeds: &[Id]) -> std::result::Result<Graph, postgres::Error> {
    Ok(graph(c.query(CLOSURE, &[&seeds])?.iter().map(|r| r.get(0))))
}

/// With more candidates than this, the vector index finds the nearest. With fewer, comparing them all is as fast and
/// misses none, and a small repo in a big store is always few.
const MANY: i64 = 5000;
/// The index doesn't know scopes or readers, so it has to go on looking until it has enough that pass (pgvector 0.8).
/// Without that, a repo with a tenth of the memories got 37% to 85% of what it asked for.
const BY_INDEX: &str = "SET LOCAL hnsw.iterative_scan = relaxed_order; SET LOCAL hnsw.ef_search = 400";

/// The content beliefs a read looks at, as SQL over `beliefs b`. Uses $1..$4.
fn visible(outside: bool) -> String {
    let inside = "(b.scope = ANY($1) OR b.also_in && $2 OR (b.scope = ANY($3) AND NOT b.branch_only))";
    let which = if outside { format!("(NOT {inside} AND NOT b.branch_only)") } else { inside.into() };
    format!("b.content AND b.audience <= $4 AND {which}")
}

impl Store for Pg {
    fn kind(&self) -> &'static str {
        "postgres"
    }

    fn load(&self) -> Result<Graph> {
        let g = self.with(|c| Ok(graph(c.query("SELECT md FROM @log ORDER BY seq", &[])?.iter().map(|r| r.get(0)))))?;
        note_renames(&g);
        Ok(g)
    }

    fn put(&self, id: &str, md: &str) -> Result<bool> {
        Ok(self.put_all(&[(id.to_string(), md.to_string())])?.0 == 1)
    }

    fn vectors(&self, model: &str) -> HashMap<Id, Vec<f32>> {
        self.with(|c| Ok(c.query("SELECT belief, vec::real[] FROM @embeddings WHERE model = $1", &[&model])?.iter().map(|r| (r.get(0), r.get(1))).collect()))
            .unwrap_or_else(|e| {
                eprintln!("(couldn't read vectors: {e})");
                HashMap::new()
            })
    }

    fn save_vectors(&self, model: &str, all: &HashMap<Id, Vec<f32>>, new: &[Id]) -> Result<()> {
        let items: Vec<(&str, &[f32])> = new.iter().filter_map(|id| all.get(id).map(|v| (id.as_str(), v.as_slice()))).collect();
        self.put_vectors(model, &items)
    }

    fn around(&self, refs: &[&str]) -> Result<Graph> {
        self.read_renames()?;
        self.with(|c| {
            let seeds: Vec<Id> = c.query("SELECT id FROM @beliefs WHERE id = ANY($1) OR slug = ANY($1)", &[&refs])?.iter().map(|r| r.get(0)).collect();
            closure(c, &seeds)
        })
    }

    fn owner(&self, id: &str) -> Result<Option<String>> {
        if !crate::team() {
            return Ok(None);
        }
        self.with(|c| Ok(c.query_opt("SELECT owner FROM @all_beliefs WHERE id = $1", &[&id])?.and_then(|r| r.get(0))))
    }

    fn claim(&self, id: &str) -> Result<Option<String>> {
        self.with(|c| Ok(c.query_opt("SELECT claim FROM @beliefs WHERE id = $1 AND content", &[&id])?.map(|r| r.get(0))))
    }

    fn indexed(&self) -> bool {
        true
    }

    fn scopes(&self) -> Result<Vec<String>> {
        self.read_renames()?;
        // One index lookup per scope. DISTINCT reads every row, on every recall.
        let sql = "WITH RECURSIVE s AS (
                     (SELECT scope FROM @beliefs WHERE content ORDER BY scope LIMIT 1)
                     UNION ALL
                     SELECT (SELECT scope FROM @beliefs WHERE content AND scope > s.scope ORDER BY scope LIMIT 1) FROM s WHERE s.scope IS NOT NULL
                   ) SELECT scope FROM s WHERE scope IS NOT NULL";
        self.with(|c| Ok(c.query(sql, &[])?.iter().map(|r| r.get(0)).collect()))
    }

    fn near(&self, scope: &Scope, model: &str, id: &str, k: usize) -> Result<(Graph, HashMap<Id, Vec<f32>>)> {
        self.beside(scope, model, id, k, "ASC")
    }

    fn far(&self, scope: &Scope, model: &str, id: &str, k: usize) -> Result<(Graph, HashMap<Id, Vec<f32>>)> {
        self.beside(scope, model, id, k, "DESC")
    }

    fn after(&self, seq: i64, max: usize) -> Result<Vec<(i64, Id)>> {
        // A row takes its number before it commits, so the newest few seconds may still have gaps.
        let sql = "SELECT l.seq, l.id FROM @all_log l JOIN @beliefs b USING (id) WHERE l.seq > $1 AND b.content AND l.stored_at < now() - interval '1 minute' ORDER BY l.seq LIMIT $2";
        self.with(|c| Ok(c.query(sql, &[&seq, &(max as i64)])?.iter().map(|r| (r.get(0), r.get(1))).collect()))
    }

    fn latest(&self, after: i64, upto: i64, max: usize) -> Result<Vec<(i64, Id)>> {
        let sql = "SELECT l.seq, l.id FROM @all_log l JOIN @beliefs b USING (id) WHERE l.seq > $1 AND l.seq <= $2 AND b.content AND l.stored_at < now() - interval '1 minute' ORDER BY l.seq DESC LIMIT $3";
        self.with(|c| Ok(c.query(sql, &[&after, &upto, &(max as i64)])?.iter().map(|r| (r.get(0), r.get(1))).collect()))
    }

    fn stored(&self, after: i64, upto: i64) -> Result<usize> {
        let sql = "SELECT count(*) FROM @all_log l JOIN @beliefs b USING (id) WHERE l.seq > $1 AND l.seq <= $2 AND b.content AND l.stored_at < now() - interval '1 minute'";
        self.with(|c| Ok(c.query_one(sql, &[&after, &upto])?.get::<_, i64>(0) as usize))
    }

    fn claimed(&self, claim: &str) -> Result<Graph> {
        self.read_renames()?;
        self.with(|c| {
            let ids: Vec<Id> = c.query("SELECT id FROM @beliefs WHERE content AND claim = $1", &[&claim])?.iter().map(|r| r.get(0)).collect();
            if ids.is_empty() { Ok(graph(std::iter::empty())) } else { closure(c, &ids) }
        })
    }

    fn alike(&self, scope: &Scope, claim: &str, least: f32, k: usize) -> Result<Graph> {
        let mut words = keyword::tokens(claim);
        words.sort();
        words.dedup();
        // Two texts can't overlap by `least` with fewer words in common than this, however short the other is.
        let common = (least * words.len() as f32 / (2.0 - least)).ceil().max(1.0) as i64;
        let private = Aspects::audience_rank("private") as i16;
        let sql = format!(
            "SELECT b.id FROM @terms t JOIN @beliefs b ON b.id = t.belief WHERE t.term = ANY($5) AND {}
             GROUP BY b.id, b.terms HAVING count(*) >= $6 ORDER BY count(*)::float8 / ($7::int8 + b.terms) DESC, b.id LIMIT $8",
            visible(false)
        );
        self.with(|c| {
            let rows = c.query(&sql, &[&scope.home, &scope.tags, &scope.soft, &private, &words, &common, &(words.len() as i64), &(k as i64)])?;
            let ids: Vec<Id> = rows.iter().map(|r| r.get(0)).collect();
            if ids.is_empty() { Ok(graph(std::iter::empty())) } else { closure(c, &ids) }
        })
    }

    fn missing(&self, model: &str, max: usize) -> Result<Vec<(Id, String)>> {
        let sql = "SELECT b.id, b.claim FROM @beliefs b WHERE b.content AND NOT EXISTS (SELECT 1 FROM @embeddings e WHERE e.model = $1 AND e.belief = b.id) ORDER BY b.txn_time DESC LIMIT $2";
        self.with(|c| Ok(c.query(sql, &[&model, &(max as i64)])?.iter().map(|r| (r.get(0), r.get(1))).collect()))
    }

    fn unembedded(&self, scope: &Scope, outside: bool, model: &str, max: usize) -> Result<Vec<(Id, String)>> {
        let sql = format!(
            "SELECT b.id, b.claim FROM @beliefs b WHERE {} AND NOT EXISTS (SELECT 1 FROM @embeddings e WHERE e.model = $5 AND e.belief = b.id) LIMIT $6",
            visible(outside)
        );
        let private = Aspects::audience_rank("private") as i16;
        // Usually nothing is missing, and two counts say so much faster than the join does.
        let all = "SELECT (SELECT count(*) FROM @embeddings WHERE model = $1) >= (SELECT count(*) FROM @beliefs WHERE content)";
        if self.with(|c| Ok(c.query_one(all, &[&model])?.get::<_, bool>(0)))? {
            return Ok(Vec::new());
        }
        self.with(|c| Ok(c.query(&sql, &[&scope.home, &scope.tags, &scope.soft, &private, &model, &(max as i64)])?.iter().map(|r| (r.get(0), r.get(1))).collect()))
    }

    fn gather(&self, q: &Query) -> Result<Neighborhood> {
        let seen = visible(q.outside);
        let clearance = q.clearance as i16;
        let k = q.k as i64;
        let mut words = keyword::tokens(q.text);
        words.sort();
        words.dedup();
        let split = self.0.split;
        // One snapshot for every statement: a belief written meanwhile is in all of them or none.
        self.with(|c| {
            let counts = format!(
                "SELECT count(*), coalesce(avg(b.terms), 0)::float8, min(nullif(b.txn_time, '')), max(b.txn_time) FROM @beliefs b WHERE {seen}"
            );
            let nearest = format!(
                "SELECT e.belief, (e.vec <=> $6::real[]::halfvec)::float4 AS d FROM @embeddings e JOIN @beliefs b ON b.id = e.belief
                 WHERE e.model = $5 AND {seen} ORDER BY d LIMIT $7"
            );
            let dims = q.vector.map_or(0, |v| v.1.len());
            let nearest_of_many = format!(
                "SELECT e.belief, (e.vec <=> $6::real[]::halfvec)::float4 FROM @embeddings e JOIN @beliefs b ON b.id = e.belief
                 WHERE e.model = $5 AND {seen} ORDER BY e.vec::halfvec({dims}) <=> $6::real[]::halfvec({dims}) LIMIT $7"
            );
            let by_words = format!(
                "WITH hit AS (
                   SELECT t.term, t.belief, t.tf, b.terms AS len FROM @terms t JOIN @beliefs b ON b.id = t.belief WHERE t.term = ANY($5) AND {seen}
                 ), idf AS (
                   SELECT term, ln(1 + ($6::float8 - count(*) + 0.5) / (count(*) + 0.5)) AS w FROM hit GROUP BY term
                 ), scored AS (
                   SELECT belief, sum(w * tf * 2.2 / (tf + 1.2 * (0.25 + 0.75 * greatest(len, 1) / $7::float8))) AS s FROM hit JOIN idf USING (term) GROUP BY belief
                 ), ranked AS (
                   SELECT belief, s, row_number() OVER (ORDER BY s DESC, belief) AS r FROM scored
                 )
                 SELECT belief, s::float4, r FROM ranked WHERE r <= $9 OR belief = ANY($8)"
            );
            let likeness = "SELECT belief, (1 - (vec <=> $3::real[]::halfvec))::float4 FROM @embeddings WHERE model = $1 AND belief = ANY($2)";
            let mut t = c.snapshot()?;
            let base: [&(dyn ToSql + Sync); 4] = [&q.scope.home, &q.scope.tags, &q.scope.soft, &clearance];
            let r = t.query_one(&counts, &base)?;
            let in_scope: i64 = r.get(0);
            let avg = r.get::<_, f64>(1).max(1.0);
            let window = r.get::<_, Option<String>>(2).zip(r.get::<_, Option<String>>(3));

            let mut cosine: HashMap<Id, f32> = HashMap::new();
            let mut cut = false;
            let indexed = split && q.vector.is_some() && in_scope > MANY;
            if let Some((model, v)) = q.vector {
                let mut args = base.to_vec();
                args.extend([&model as &(dyn ToSql + Sync), &v, &k]);
                let rows = if indexed {
                    t.set_up(BY_INDEX)?;
                    t.query(&nearest_of_many, &args)?
                } else {
                    t.query(&nearest, &args)?
                };
                cut |= rows.len() as i64 == k;
                cosine.extend(rows.iter().map(|r| (r.get(0), 1.0 - r.get::<_, f32>(1))));
            }
            if q.over.is_some_and(|bar| !cosine.values().any(|c| *c > bar)) {
                return Ok(Neighborhood { graph: graph(std::iter::empty()), cosine: HashMap::new(), bm25: HashMap::new(), window, in_scope: in_scope as usize, cut: false, indexed });
            }

            // BM25 (k1 1.2, b 0.75), the formula in memory_core::keyword, with its corpus being
            // every belief in scope. The nearest by meaning get their score too, however low.
            let mut bm25: HashMap<Id, f32> = HashMap::new();
            if !words.is_empty() {
                let near: Vec<&String> = cosine.keys().collect();
                let n = in_scope as f64;
                let mut args = base.to_vec();
                args.extend([&words as &(dyn ToSql + Sync), &n, &avg, &near, &k]);
                let rows = t.query(&by_words, &args)?;
                cut |= rows.iter().any(|r| r.get::<_, i64>(2) == k);
                bm25.extend(rows.iter().map(|r| (r.get::<_, Id>(0), r.get::<_, f32>(1))));
            }
            if let Some((model, v)) = q.vector {
                let rest: Vec<&String> = bm25.keys().filter(|id| !cosine.contains_key(*id)).collect();
                let rows = t.query(likeness, &[&model, &rest, &v])?;
                cosine.extend(rows.iter().map(|r| (r.get::<_, Id>(0), r.get::<_, f32>(1))));
            }

            // An outside read is after those over the bar and nothing else.
            if let Some(bar) = q.over {
                cosine.retain(|_, c| *c > bar);
                bm25.retain(|id, _| cosine.contains_key(id));
            }
            cut |= keep_best(&mut cosine, &mut bm25, q.most, q.keyword);
            let mut seeds: HashSet<Id> = cosine.keys().chain(bm25.keys()).cloned().collect();
            if let Some(canon) = &q.scope.canon {
                let twins: Vec<Id> = seeds.iter().map(|id| content_id(&format!("promote|{id}|{canon}"))).collect();
                seeds.extend(twins);
            }
            let seeds: Vec<Id> = seeds.into_iter().collect();
            let graph = graph(t.query(CLOSURE, &[&seeds])?.iter().map(|r| r.get(0)));
            t.commit()?;
            Ok(Neighborhood { graph, cosine, bm25, window, in_scope: in_scope as usize, cut, indexed })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// What would touch another store's rows is refused before it is sent.
    #[test]
    fn nothing_runs_without_saying_whose() {
        for sql in [
            "SELECT md FROM log",
            "SELECT 1 FROM @beliefs b JOIN edges e ON e.subject = b.id",
            "SELECT 1 FROM @beliefs b, embeddings e",
            "SELECT 1 FROM beliefs WHERE tenant_id = @tenant",
            "SELECT 1 FROM jobs WHERE kind = $1 FOR UPDATE",
            "SELECT 1 FROM jobs WHERE tenant_id = $1",
            "DELETE FROM edges",
            "DELETE FROM notes WHERE name = $1 AND tenant_id = @tenant OR true",
            "DELETE FROM notes WHERE tenant_id = @tenant AND name = $1 OR name = $2",
            "TRUNCATE beliefs, edges",
            "UPDATE saves SET state = 'filed' WHERE id = $1",
            "INSERT INTO notes (name, body) VALUES ($1, $2)",
            "INSERT INTO notes VALUES (@tenant, $1, $2)",
            "select md from endoxa.log",
        ] {
            assert!(past_the_check(sql).is_some(), "{sql}");
        }
        for sql in [
            "SELECT b.id FROM @terms t JOIN @beliefs b ON b.id = t.belief GROUP BY b.id, b.terms",
            "SELECT id FROM jobs WHERE tenant_id = @tenant AND kind = $1 FOR UPDATE",
            "DELETE FROM edges WHERE tenant_id = @tenant",
            "UPDATE saves SET state = 'filed' WHERE tenant_id = @tenant AND id = $1",
            "INSERT INTO notes (tenant_id, name, body) VALUES (@tenant, $1, $2)",
        ] {
            assert_eq!(past_the_check(sql), None, "{sql}");
        }
    }

    /// Jobs that hold every connection they may have leave a caller's free, and a caller's slow query is cut off.
    #[test]
    fn jobs_dont_starve_callers() {
        let Ok(url) = std::env::var("MEM_TEST_DATABASE_URL") else { return };
        let schema = format!("lines_{}", std::process::id());
        let pg = Pg::connect(&url, &schema).unwrap();
        let jobs: Vec<_> = (0..12)
            .map(|_| {
                let pg = pg.clone();
                std::thread::spawn(move || pg.with(|c| c.client.batch_execute("SELECT pg_sleep(1)")))
            })
            .collect();
        std::thread::sleep(Duration::from_millis(300));
        let caller = pg.clone();
        std::thread::spawn(move || {
            crate::answering();
            let t = Instant::now();
            caller.with(|c| c.client.batch_execute("SELECT 1")).unwrap();
            assert!(t.elapsed() < Duration::from_millis(500), "a caller waited {:?} behind jobs", t.elapsed());
            let slow = caller.with(|c| c.client.batch_execute("SELECT pg_sleep(20)"));
            assert!(slow.is_err() && t.elapsed() < Duration::from_secs(5), "{slow:?} after {:?}", t.elapsed());
            crate::within(Duration::ZERO);
            std::thread::sleep(Duration::from_millis(5));
            assert!(caller.with(|c| c.client.batch_execute("SELECT 1")).unwrap_err().starts_with(BUSY));
        })
        .join()
        .unwrap();
        for j in jobs {
            j.join().unwrap().unwrap(); // they wait their turn: 12 one-second jobs on 4 connections
        }
        pg.with(|c| c.client.batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))).unwrap();
    }
}
