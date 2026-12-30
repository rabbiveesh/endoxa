//! Where beliefs live. One interface, two homes:
//!   - **files** (default): one markdown file per belief in the store directory, vectors in
//!     `.embeddings.{json,bin}`. Nothing to run, nothing to install.
//!   - **Postgres** (`--features postgres` + `MEM_DATABASE_URL`): for a hosted server and for stores
//!     too big to parse on every command. See `docs/design/postgres.md`.
//!
//! Either way the record is the belief's markdown text, verbatim and append-only. In Postgres it is
//! the `log` table; every other table is derived from it and can be rebuilt (`mem db reindex`).
//!
//! A read can go two ways. `load` hands back the whole store as a `Graph`, as it always has.
//! `gather` and `around` hand back only a neighbourhood: the candidates for a query (or the beliefs
//! around some ids) plus every belief that can change their standing. The frontier is still resolved
//! by `Graph::defeated()` in Rust, on that smaller graph: SQL picks which beliefs to look at, never
//! which ones are true.

use memory_core::{Belief, Graph, Id};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::ffi::OsString;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock};
use std::time::SystemTime;

#[cfg(feature = "postgres")]
pub mod pg;
mod queue;
mod side;
mod view;
pub use queue::*;
pub use side::*;
pub use view::*;

/// Set to a Postgres URL to keep beliefs there. Deliberately not `DATABASE_URL`: `mem` runs inside
/// other projects' checkouts, whose own `DATABASE_URL` must never become the memory store.
pub const URL_ENV: &str = "MEM_DATABASE_URL";

/// What a read may see, as stored (raw scope strings, aliases already expanded by the caller).
#[derive(Debug, Clone, Default)]
pub struct Scope {
    /// Home scopes that are active here.
    pub home: Vec<String>,
    /// Active tags, matched against `also_in`.
    pub tags: Vec<String>,
    /// Home scopes of this repo's other branches, visible softly.
    pub soft: Vec<String>,
    /// `repo:<id>`: a branch belief already promoted there gives way to its canon copy.
    pub canon: Option<String>,
}

/// One ranked read.
pub struct Query<'a> {
    pub scope: &'a Scope,
    /// Look at everything the scope does NOT cover (recall's "elsewhere" pass).
    pub outside: bool,
    /// Highest `Aspects::audience_rank` this read may see.
    pub clearance: u8,
    pub text: &'a str,
    /// Embedding model and query vector; `None` = keywords only.
    pub vector: Option<(&'a str, &'a [f32])>,
    /// Candidates to take from each of the two rankings.
    pub k: usize,
    /// How many of those to read, the best by cosine plus `keyword` × BM25 scaled to the best match. Reading a
    /// candidate, with what decides its standing, costs far more than scoring it.
    pub most: usize,
    pub keyword: f32,
    /// The caller only wants beliefs with a plain cosine over this. When there is none, nothing is returned,
    /// and nothing more is read.
    pub over: Option<f32>,
}

/// The part of the store one query needs.
pub struct Neighborhood {
    pub graph: Graph,
    /// Plain cosine per candidate that has a vector.
    pub cosine: HashMap<Id, f32>,
    /// Raw BM25 per candidate that shares a term with the query, over every belief in scope.
    pub bm25: HashMap<Id, f32>,
    /// Oldest and newest `txn_time` in scope, for recency.
    pub window: Option<(String, String)>,
    /// Content beliefs in scope.
    pub in_scope: usize,
    /// A ranking was cut off at `k`, or the candidates at `most`: asking for more could find more.
    pub cut: bool,
    /// The nearest came from the vector index, which can miss one.
    pub indexed: bool,
}

pub type Result<T> = std::result::Result<T, String>;

/// Give the promoted copies in `g` the date of what they were copied from, wherever that is. Do it before
/// anything compares two beliefs by age ([`Belief::said`](memory_core::Belief::said)).
pub fn date_copies(store: &dyn Store, g: &mut Graph) -> Result<()> {
    let of = g.undated_copies();
    if of.is_empty() {
        return Ok(());
    }
    let from = store.around(&of.iter().map(String::as_str).collect::<Vec<_>>())?;
    g.date_copies(&from);
    Ok(())
}

pub trait Store {
    /// "files" or "postgres".
    fn kind(&self) -> &'static str;
    /// Every belief.
    fn load(&self) -> Result<Graph>;
    /// Record one belief. `Ok(false)` when the id is already there: nothing is ever overwritten.
    fn put(&self, id: &str, md: &str) -> Result<bool>;
    /// Every cached vector for `model`.
    fn vectors(&self, model: &str) -> HashMap<Id, Vec<f32>>;
    /// Keep the vectors named in `new`; `all` is the full cache they were added to.
    fn save_vectors(&self, model: &str, all: &HashMap<Id, Vec<f32>>, new: &[Id]) -> Result<()>;

    /// The beliefs `refs` name (ids or slugs), what they link to, and whatever decides their
    /// standing. A store without an index returns everything.
    fn around(&self, _refs: &[&str]) -> Result<Graph> {
        self.load()
    }
    /// Whose private memory `id` is; None when everyone may see it.
    fn owner(&self, _id: &str) -> Result<Option<String>> {
        Ok(None)
    }
    /// The claim of one content belief.
    fn claim(&self, id: &str) -> Result<Option<String>> {
        Ok(self.load()?.by_id(id).filter(|b| b.relation.is_none()).map(|b| b.claim.clone()))
    }
    /// Can answer `gather`. When false, read with `load` and rank in memory.
    fn indexed(&self) -> bool {
        false
    }
    /// Distinct home scopes of the content beliefs, as written there.
    fn scopes(&self) -> Result<Vec<String>> {
        Err("this store has no index".into())
    }
    /// The neighbourhood of a query.
    fn gather(&self, _q: &Query) -> Result<Neighborhood> {
        Err("this store has no index".into())
    }
    /// The `k` beliefs in scope nearest to `id` by vector, with it, and whatever decides their
    /// standing; and their vectors.
    fn near(&self, _scope: &Scope, model: &str, _id: &str, _k: usize) -> Result<(Graph, HashMap<Id, Vec<f32>>)> {
        Ok((self.load()?, self.vectors(model)))
    }
    /// As `near`, with the `k` least alike instead.
    fn far(&self, _scope: &Scope, model: &str, _id: &str, _k: usize) -> Result<(Graph, HashMap<Id, Vec<f32>>)> {
        Ok((self.load()?, self.vectors(model)))
    }
    /// Content beliefs in the order they were stored, from the one after `seq`: (seq, id). For a pass
    /// that walks the store a little at a time.
    fn after(&self, _seq: i64, _max: usize) -> Result<Vec<(i64, Id)>> {
        Err("this store has no index".into())
    }
    /// As `after`, newest first: those stored after `after` and up to `upto`.
    fn latest(&self, _after: i64, _upto: i64, _max: usize) -> Result<Vec<(i64, Id)>> {
        Err("this store has no index".into())
    }
    /// How many `latest` would return without its `max`.
    fn stored(&self, _after: i64, _upto: i64) -> Result<usize> {
        Err("this store has no index".into())
    }
    /// Every belief with this very claim, and whatever decides its standing. A store without an index
    /// returns everything.
    fn claimed(&self, _claim: &str) -> Result<Graph> {
        self.load()
    }
    /// The content beliefs in scope that share the most words with `claim`, at least those whose
    /// `keyword::overlap` with it is `least` or more (the closest `k`), and whatever decides their standing.
    /// A store without an index returns everything.
    fn alike(&self, _scope: &Scope, _claim: &str, _least: f32, _k: usize) -> Result<Graph> {
        self.load()
    }
    /// The newest beliefs with no vector for `model` yet, wherever they hold: (id, claim).
    fn missing(&self, model: &str, max: usize) -> Result<Vec<(Id, String)>> {
        let (g, have) = (self.load()?, self.vectors(model));
        let mut need: Vec<_> = g.content().filter(|b| !have.contains_key(&b.id)).collect();
        need.sort_by(|a, b| b.txn_time.cmp(&a.txn_time));
        Ok(need.into_iter().take(max).map(|b| (b.id.clone(), b.claim.clone())).collect())
    }
    /// Beliefs in scope with no vector for `model` yet: (id, claim).
    fn unembedded(&self, _scope: &Scope, _outside: bool, _model: &str, _max: usize) -> Result<Vec<(Id, String)>> {
        Ok(Vec::new())
    }
}

/// Repo renames, old scope to new (`Graph::renames`).
pub type Renames = HashMap<String, String>;

fn seen_renames() -> &'static RwLock<HashMap<Option<String>, Arc<Renames>>> {
    static SEEN: OnceLock<RwLock<HashMap<Option<String>, Arc<Renames>>>> = OnceLock::new();
    SEEN.get_or_init(Default::default)
}

/// The renames as of this process's last read of the store. They are beliefs, so every read brings
/// them along, and resolving a scope needs no read of its own. Same `Arc` until they change.
pub fn renames() -> Arc<Renames> {
    seen_renames().read().unwrap_or_else(|e| e.into_inner()).get(&store_here()).cloned().unwrap_or_default()
}

fn note_renames(g: &Graph) {
    let now: Renames = g.renames().into_iter().map(|(_, from, to)| (from, to)).collect();
    if *renames() != now {
        seen_renames().write().unwrap_or_else(|e| e.into_inner()).insert(store_here(), Arc::new(now));
    }
}

/// A file's age and size: the same means the same content.
type Stamp = Option<(SystemTime, u64)>;

fn stamp(p: &Path) -> Stamp {
    std::fs::metadata(p).ok().and_then(|m| Some((m.modified().ok()?, m.len())))
}

/// The last directory read, file by file, and its vectors. A server reads the store for every call;
/// belief files don't change, so only the new ones need parsing.
#[derive(Default)]
struct Kept {
    dir: PathBuf,
    beliefs: HashMap<OsString, (Stamp, Option<Belief>)>,
    vectors: Option<(String, [Stamp; 2], HashMap<Id, Vec<f32>>)>,
}

fn kept(dir: &Path) -> MutexGuard<'static, Kept> {
    static KEPT: OnceLock<Mutex<Kept>> = OnceLock::new();
    let mut k = KEPT.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if k.dir != dir {
        *k = Kept { dir: dir.to_path_buf(), ..Kept::default() };
    }
    k
}

/// Beliefs as markdown files in a directory.
pub struct Files(pub PathBuf);

impl Store for Files {
    fn kind(&self) -> &'static str {
        "files"
    }
    fn load(&self) -> Result<Graph> {
        let mut k = kept(&self.0);
        let mut old = std::mem::take(&mut k.beliefs);
        for e in std::fs::read_dir(&self.0).map_err(|e| e.to_string())? {
            let path = e.map_err(|e| e.to_string())?.path();
            if path.extension().is_none_or(|x| x != "md") {
                continue;
            }
            let (Some(name), now) = (path.file_name().map(OsString::from), stamp(&path)) else { continue };
            let b = match old.remove(&name) {
                Some((then, b)) if then == now => b,
                _ => Belief::parse(&std::fs::read_to_string(&path).map_err(|e| e.to_string())?),
            };
            k.beliefs.insert(name, (now, b));
        }
        let mut all: Vec<Belief> = k.beliefs.values().filter_map(|(_, b)| b.clone()).collect();
        drop(k);
        all.sort_by(|a, b| a.slug.cmp(&b.slug).then_with(|| a.id.cmp(&b.id))); // as Graph::load_dir does
        let g = Graph::from_beliefs(all);
        note_renames(&g);
        Ok(g)
    }
    fn put(&self, id: &str, md: &str) -> Result<bool> {
        use std::io::Write;
        // create_new: two writers of the same edge can't both win, and nothing is overwritten.
        match std::fs::OpenOptions::new().write(true).create_new(true).open(self.0.join(format!("{id}.md"))) {
            Ok(mut f) => f.write_all(md.as_bytes()).map(|_| true).map_err(|e| e.to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e.to_string()),
        }
    }
    fn vectors(&self, model: &str) -> HashMap<Id, Vec<f32>> {
        let now = || memory_embed::cache_paths(&self.0, model).map(|p| stamp(&p));
        let mut k = kept(&self.0);
        match &k.vectors {
            Some((m, then, v)) if m == model && *then == now() => v.clone(),
            _ => {
                // Stamped before reading: a write in between shows as a change next time. Reading can
                // itself bring the sidecar up to date, which costs one more read.
                let at = now();
                let v = memory_embed::load_cache(&self.0, model);
                k.vectors = Some((model.to_string(), at, v.clone()));
                v
            }
        }
    }
    fn save_vectors(&self, model: &str, all: &HashMap<Id, Vec<f32>>, new: &[Id]) -> Result<()> {
        // The file is rewritten whole, so writers in one process take turns, and each adds its own
        // vectors to what is there now: `all` may be older than the last writer's.
        static WRITING: Mutex<()> = Mutex::new(());
        if !new.is_empty() {
            let _writing = WRITING.lock().unwrap_or_else(|e| e.into_inner());
            let mut now = self.vectors(model);
            now.extend(new.iter().filter_map(|id| Some((id.clone(), all.get(id)?.clone()))));
            memory_embed::save_cache_soon(&self.0, model, &now);
        }
        Ok(())
    }
}

/// The configured database URL, if any. `fly mpg attach` hands out the pooler's address and never shows it,
/// so nobody can correct it; the direct one is the same but for that word. We pool for ourselves, and a
/// pooler that shares connections between transactions would mix up their settings.
pub fn url() -> Option<String> {
    std::env::var(URL_ENV).ok().filter(|u| !u.trim().is_empty()).map(|u| if u.contains(".flympg.net") { u.replacen("@pgbouncer.", "@direct.", 1) } else { u })
}

thread_local! {
    static CALLER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static UNTIL: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
}

/// This process is a server, so no query of its background work may hold the database for long.
pub fn serving() {
    SERVING.store(true, std::sync::atomic::Ordering::SeqCst);
}
pub(crate) static SERVING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// This thread answers someone who is waiting: its queries have connections of their own, and give up sooner.
pub fn answering() {
    CALLER.with(|c| c.set(true));
}

/// Everything this thread asks a database after `limit` fails at once: the caller has had long enough.
pub fn within(limit: std::time::Duration) {
    UNTIL.with(|u| u.set(Some(std::time::Instant::now() + limit)));
}

/// Does someone wait for what this thread does?
pub fn waited_for() -> bool {
    CALLER.with(|c| c.get())
}

#[cfg(feature = "postgres")]
fn too_late() -> bool {
    UNTIL.with(|u| u.get()).is_some_and(|t| std::time::Instant::now() > t)
}

/// The store for `dir`: Postgres when `MEM_DATABASE_URL` is set, else the files in `dir`. What
/// isn't a belief (worker state, scope map, worlds, analytics) is behind [`side`].
///
/// A URL this binary can't honour ends the process: quietly falling back to files would split the
/// memory in two.
pub fn open(dir: &Path) -> Box<dyn Store> {
    match url() {
        None => Box::new(Files(dir.to_path_buf())),
        #[cfg(feature = "postgres")]
        Some(u) => match pg::shared(&u) {
            Ok(p) => Box::new(p),
            // Our own mistake, in one call: the server goes on for the others.
            Err(e) if e == pg::NO_STORE => panic!("{e}"),
            Err(e) => {
                eprintln!("can't use the database in {URL_ENV}: {e}");
                std::process::exit(1);
            }
        },
        #[cfg(not(feature = "postgres"))]
        Some(_) => {
            eprintln!("{URL_ENV} is set, but this `mem` was built without Postgres support (cargo build --features postgres).");
            std::process::exit(1);
        }
    }
}

/// `open(dir).load()`, for the many callers that want the whole graph.
pub fn load(dir: &Path) -> Result<Graph> {
    open(dir).load()
}
