//! What lets a `mem serve` with many callers answer all of them. A one-shot command does its own work
//! start to finish; a server that did would keep every caller waiting on the slowest part, which is
//! turning text into vectors. So a server
//!   - lets only so many calls at once into the heavy parts, and tells the next one it is busy
//!     instead of holding it past the point where its caller has given up ([`Gate`]);
//!   - embeds saved memories afterwards, one at a time, and never while a recall needs the model
//!     ([`start`]). What is left to embed is what the store has no vector for, so a restart loses
//!     nothing;
//!   - makes the same save twice at once wait for the first ([`alone`]).

use crate::analytics;
use memory_store::{Job, Queue, Save};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// How long a call waits for its turn before it is told the server is busy. A caller can do something
/// with "try again later"; it can do nothing with silence.
pub const PATIENCE: Duration = Duration::from_secs(2);
/// How long a recall on a server waits for its query's vector before it matches on words.
pub const QUERY_WAIT: Duration = Duration::from_secs(3);

/// At most `max` at a time.
pub struct Gate {
    inside: Mutex<Vec<String>>, // the store each is there for
    left: Condvar,
    max: usize,
}

pub struct Pass {
    gate: &'static Gate,
    store: String,
    pub waited: Duration,
}

impl Gate {
    pub const fn new(max: usize) -> Gate {
        Gate { inside: Mutex::new(Vec::new()), left: Condvar::new(), max }
    }

    /// A place, or None when none came free in `patience`. Never enter a gate while holding a place in it.
    pub fn enter(&'static self, patience: Duration) -> Option<Pass> {
        self.enter_if(self.max, patience)
    }

    /// The same while fewer than `most` are inside.
    fn enter_if(&'static self, most: usize, patience: Duration) -> Option<Pass> {
        let t = Instant::now();
        let held = self.inside.lock().unwrap_or_else(|e| e.into_inner());
        let store = memory_store::store_here().unwrap_or_default();
        let share = share(most);
        let full = |n: &Vec<String>| n.len() >= most || n.iter().filter(|s| **s == store).count() >= share;
        let (mut n, _) = self.left.wait_timeout_while(held, patience, |n| full(n)).unwrap_or_else(|e| e.into_inner());
        if full(&n) {
            return None;
        }
        n.push(store.clone());
        Some(Pass { gate: self, store, waited: t.elapsed() })
    }
}

impl Drop for Pass {
    fn drop(&mut self) {
        let mut n = self.gate.inside.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = n.iter().position(|s| *s == self.store) {
            n.swap_remove(i);
        }
        // All of them: the first in line may be one whose store has its share already.
        self.gate.left.notify_all();
    }
}

/// The most one store may have of `most` places. With several stores a quarter stays free for the others, so that
/// a burst in one doesn't stop them.
fn share(most: usize) -> usize {
    if memory_store::stores().len() > 1 { most - most.div_ceil(4).min(most.saturating_sub(1)) } else { most }
}

/// Calls that hold the store in memory: each works on its own copy of what it reads, and a hosted
/// machine has 1 GB.
static STORE: Gate = Gate::new(2);
/// A database hands each call only what is near its question, so there it is the connections that count:
/// a place for each a caller may have, and a line of their own for jobs, which nobody waits for.
static ASKED: Gate = Gate::new(6);
/// While the database is overloaded fewer go in, because those that do then get their answer in time. With six,
/// most ran out of time half way, and what the database had done for them was lost.
const ASKED_STRAINED: usize = 2;
static JOBS: Gate = Gate::new(4);

/// A turn at reading the store, or None when there are too many callers already.
pub fn turn() -> Option<Pass> {
    match (memory_store::url().is_some(), memory_store::waited_for()) {
        (false, _) => STORE.enter(PATIENCE),
        (true, true) => ASKED.enter_if(if SLOW.load(SeqCst) { ASKED_STRAINED } else { ASKED.max }, PATIENCE),
        (true, false) => JOBS.enter(Duration::from_secs(60)),
    }
}
/// Recalls waiting for the embedding model. It does one text at a time, so more would only be work for
/// callers who have stopped waiting for it.
pub static MODEL: Gate = Gate::new(2);
/// The same when the model runs elsewhere: each is a `curl` waiting on it.
pub static REMOTE: Gate = Gate::new(32);
/// Saves being judged. Each is a `curl` waiting on the Claude API.
pub static JUDGE: Gate = Gate::new(48);

static SAVING: (Mutex<Option<HashSet<String>>>, Condvar) = (Mutex::new(None), Condvar::new());

/// Held while saving something, so that the same thing isn't saved twice at once.
pub struct Alone(String);

pub fn alone(key: String, patience: Duration) -> Option<Alone> {
    let key = format!("{}/{key}", memory_store::store_here().unwrap_or_default());
    let held = SAVING.0.lock().unwrap_or_else(|e| e.into_inner());
    let taken = |s: &mut Option<HashSet<String>>| s.get_or_insert_with(HashSet::new).contains(&key);
    let (mut s, _) = SAVING.1.wait_timeout_while(held, patience, taken).unwrap_or_else(|e| e.into_inner());
    s.get_or_insert_with(HashSet::new).insert(key.clone()).then(|| Alone(key.clone()))
}

impl Drop for Alone {
    fn drop(&mut self) {
        SAVING.0.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashSet::new).remove(&self.0);
        SAVING.1.notify_all();
    }
}

// --- embedding afterwards ------------------------------------------------------------------

static ON: AtomicBool = AtomicBool::new(false);
static BUSY: AtomicBool = AtomicBool::new(false);
static ASKING: AtomicUsize = AtomicUsize::new(0);
static WAKE: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

/// This process leaves embedding to its background thread.
pub fn on() -> bool {
    ON.load(SeqCst)
}

/// Memories are being embedded right now (not when the model doesn't answer).
pub fn busy() -> bool {
    if on() && memory_store::url().is_some() {
        // A database that doesn't answer has no work for us either, and the next start asks again.
        let owes = |s: &String| memory_store::within_store(s, || memory_store::queue().is_some_and(|q| q.backlog().is_ok_and(|b| b.open > 0)));
        return RUNNING.load(SeqCst) > 0 || memory_store::all_stores().iter().any(owes);
    }
    BUSY.load(SeqCst) || (on() && *WAKE.0.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Something was saved, or a recall met a memory without a vector.
pub fn wake() {
    if on() {
        *WAKE.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
        WAKE.1.notify_one();
    }
}

/// Held while a caller waits for the embedding model.
pub struct Asking;

pub fn asking() -> Asking {
    ASKING.fetch_add(1, SeqCst);
    Asking
}

impl Drop for Asking {
    fn drop(&mut self) {
        ASKING.fetch_sub(1, SeqCst);
    }
}

/// Start the background thread, first on whatever an earlier run left without a vector.
pub fn start(dir: PathBuf) {
    if ON.swap(true, SeqCst) {
        return;
    }
    if memory_store::url().is_some() {
        std::thread::spawn(move || work(&dir));
        return;
    }
    wake();
    let mut tries = 0;
    std::thread::spawn(move || loop {
        {
            let w = WAKE.0.lock().unwrap_or_else(|e| e.into_inner());
            let mut w = WAKE.1.wait_while(w, |w| !*w).unwrap_or_else(|e| e.into_inner());
            BUSY.store(true, SeqCst);
            *w = false;
        }
        let failed = embed_missing(&dir);
        BUSY.store(false, SeqCst);
        // Background judging embeds too, so it waits until this is done.
        crate::worker::kick_if_due(&dir);
        match failed {
            // It is down, loading or swamped: again by itself, a few times and ever later, so that the last
            // save of a burst doesn't wait for the next call to come in.
            Some("busy" | "down") => {
                std::thread::sleep(Duration::from_secs(10 << tries.min(3)));
                tries += 1;
                if tries < 5 {
                    wake();
                }
            }
            Some(_) => std::thread::sleep(Duration::from_secs(10)),
            None => tries = 0,
        }
    });
}

// --- jobs (a store in Postgres) -------------------------------------------------------------
//
// Work is rows in the database, so it survives this process, and any number of servers share it.
// One thread hands jobs out; each runs in a thread of its own, so a slow judge holds up nothing else.

/// The database was overloaded when last asked, at most two seconds ago.
static SLOW: AtomicBool = AtomicBool::new(false);
/// Work that can be left out should be.
pub fn strained() -> bool {
    SLOW.load(SeqCst)
}
static RUNNING: AtomicUsize = AtomicUsize::new(0);

/// What there is to do, how much of it at once, and how much while the database is overloaded: then a job that
/// gets its turn finishes, where many together would all run out of time and start over. Links can come an
/// hour late, so they give way first.
const LANES: [(&str, usize, usize); 5] = [("check", 16, 3), ("embed", 4, 1), ("link", 8, 0), ("split", 1, 0), ("embed_all", 1, 0)];
/// Asking what is due takes a millisecond or two. A database that takes this long over it is overloaded.
const STRAINED: Duration = Duration::from_millis(100);
/// A job stays ours while we say so this often; a server that dies leaves its jobs to others this
/// long after.
const LEASE_SECS: f64 = 20.0;
/// By store: each numbers its own.
static MINE: Mutex<Vec<(String, i64)>> = Mutex::new(Vec::new());

fn mine() -> std::sync::MutexGuard<'static, Vec<(String, i64)>> {
    MINE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Keep the lease on a job taken outside the lanes, for as long as this process lives.
pub fn keep(job: &Job) {
    mine().push((memory_store::store_here().unwrap_or_default(), job.id));
}

fn work(dir: &std::path::Path) {
    let stores = memory_store::all_stores();
    // Per lane and store.
    let held: std::sync::Arc<Vec<[AtomicUsize; LANES.len()]>> = std::sync::Arc::new(stores.iter().map(|_| Default::default()).collect());
    for s in &stores {
        // Whatever was imported, or saved under another embedding model.
        memory_store::within_store(s, || memory_store::queue().map(|q| q.add(&[("embed_all", String::new(), 0.0)])));
    }
    std::thread::spawn(|| loop {
        std::thread::sleep(Duration::from_secs_f64(LEASE_SECS / 4.0));
        for s in memory_store::all_stores() {
            let ids: Vec<i64> = mine().iter().filter(|m| m.0 == s).map(|m| m.1).collect();
            if !ids.is_empty() {
                memory_store::within_store(&s, || memory_store::queue().map(|q| q.hold(&ids, LEASE_SECS)));
            }
        }
    });
    let mut first = 0;
    loop {
        let (mut took, mut strained) = (0, false);
        // Each goes first in turn, so that none always finds the lanes taken.
        first = (first + 1) % stores.len();
        for n in (0..stores.len()).map(|n| (first + n) % stores.len()) {
            let (t, s) = memory_store::within_store(&stores[n], || hand_out(dir, &stores[n], n, &held));
            took += t;
            strained |= s;
        }
        SLOW.store(strained, SeqCst);
        if took > 0 {
            std::thread::sleep(Duration::from_millis(20)); // jobs come in bunches; ask once for a bunch
        } else {
            // Another server may have added work, so look again soon even if nobody here says so.
            let w = WAKE.0.lock().unwrap_or_else(|e| e.into_inner());
            let (mut w, _) = WAKE.1.wait_timeout_while(w, Duration::from_secs(2), |w| !*w).unwrap_or_else(|e| e.into_inner());
            *w = false;
        }
    }
}

/// Start what is due in store number `n`: how many jobs, and whether the database was slow to say.
fn hand_out(dir: &std::path::Path, store: &str, n: usize, held: &std::sync::Arc<Vec<[AtomicUsize; LANES.len()]>>) -> (usize, bool) {
    let Some(q) = memory_store::queue() else { return (0, false) };
    let mut took = 0;
    let asked = Instant::now();
    let due = q.due().unwrap_or_else(|e| {
        eprintln!("(can't read the job queue: {e})");
        Vec::new()
    });
    let strained = asked.elapsed() > STRAINED;
    for (i, (kind, most, strained_most)) in LANES.iter().enumerate() {
        let most = *if strained { strained_most } else { most };
        let all: usize = held.iter().map(|h| h[i].load(SeqCst)).sum();
        let free = most.saturating_sub(all).min(share(most).saturating_sub(held[n][i].load(SeqCst)));
        if free == 0 || !due.iter().any(|k| k == kind) {
            continue;
        }
        let jobs = q.take(kind, free as i64, LEASE_SECS).unwrap_or_else(|e| {
            eprintln!("(can't read the job queue: {e})");
            Vec::new()
        });
        took += jobs.len();
        for job in jobs {
            held[n][i].fetch_add(1, SeqCst);
            RUNNING.fetch_add(1, SeqCst);
            mine().push((store.to_string(), job.id));
            let (dir, store, held) = (dir.to_path_buf(), store.to_string(), held.clone());
            std::thread::spawn(move || {
                memory_store::enter(Some(&store));
                struct Done(std::sync::Arc<Vec<[AtomicUsize; LANES.len()]>>, usize, usize, (String, i64));
                impl Drop for Done {
                    fn drop(&mut self) {
                        mine().retain(|m| *m != self.3);
                        self.0[self.1][self.2].fetch_sub(1, SeqCst);
                        RUNNING.fetch_sub(1, SeqCst);
                        wake();
                    }
                }
                let _done = Done(held, n, i, (store, job.id));
                let Some(q) = memory_store::queue() else { return };
                if let Err(e) = run(&*q, &job, &dir) {
                    let _ = q.again(&job, crate::serve::saves::backoff(job.tries), &e);
                    eprintln!("job {} {} failed, try {}: {e}", job.kind, job.target, job.tries);
                    let mut ev = analytics::Event::start("job_failed");
                    ev.set("kind", job.kind);
                    ev.set("tries", job.tries);
                }
            });
        }
    }
    (took, strained)
}

fn run(q: &dyn Queue, job: &Job, dir: &std::path::Path) -> Result<(), String> {
    // A job sees what the person it is done for sees: the sender of a save, the owner of a private memory.
    let who = match job.kind.as_str() {
        "check" | "split" => job.target.parse().ok().map(|id| q.save(id)).transpose()?.flatten().map(|s| crate::serve::saves::sender(&s)),
        "embed" | "link" => memory_store::open(dir).owner(&job.target)?,
        _ => Some(memory_store::EVERYONE.into()),
    };
    memory_store::viewing(who.as_deref().unwrap_or(""), || do_it(q, job, dir))
}

fn do_it(q: &dyn Queue, job: &Job, dir: &std::path::Path) -> Result<(), String> {
    match job.kind.as_str() {
        "check" => crate::serve::saves::check(q, job),
        "split" => crate::serve::saves::split(q, job),
        "embed" => {
            let store = memory_store::open(dir);
            let emb = memory_embed::Embedder::from_env();
            let Some(claim) = store.claim(&job.target)? else { return q.done(job, None, &[]) };
            let limit = if emb.remote() { DOCS_WAIT } else { memory_embed::PATIENT };
            match emb.docs(&[&claim], limit).map_err(|e| e.to_string())?.into_iter().next().flatten() {
                Some(v) => {
                    store.save_vectors(emb.model(), &[(job.target.clone(), v)].into(), &[job.target.clone()])?;
                    q.done(job, None, &[("link", job.target.clone(), 0.0)])
                }
                // The model won't take this text. The memory is found by its words.
                None => q.done(job, None, &[]),
            }
        }
        "link" => {
            let mut ev = analytics::Event::start("link");
            let drawn = crate::link_one(dir, &job.target);
            ev.set("edges", drawn.as_ref().copied().unwrap_or(0));
            ev.set("ok", drawn.is_ok());
            drop(ev);
            match drawn {
                // Links are a help, not the memory: a judge that stays away doesn't hold them forever.
                Err(e) if job.tries < 20 => Err(e),
                _ => q.done(job, None, &[]),
            }
        }
        _ => {
            if let Some(why) = embed_missing(dir) {
                return Err(format!("embedding stopped: {why}"));
            }
            q.done(job, None, &[])
        }
    }
}

/// Saves decided by this process, for the calls waiting to hear.
static DECIDED: (Mutex<Option<HashMap<(String, i64), Save>>>, Condvar) = (Mutex::new(None), Condvar::new());

pub fn note_decided(s: Save) {
    let mut d = DECIDED.0.lock().unwrap_or_else(|e| e.into_inner());
    let m = d.get_or_insert_with(HashMap::new);
    if m.len() > 500 {
        m.clear(); // a waiter that misses it here reads the database within a second
    }
    m.insert((memory_store::store_here().unwrap_or_default(), s.id), s);
    DECIDED.1.notify_all();
}

/// The save once it is no longer being checked, or None when that takes longer than `patience`.
pub fn decided(q: &dyn Queue, id: i64, patience: Duration) -> Option<Save> {
    let end = Instant::now() + patience;
    let key = (memory_store::store_here().unwrap_or_default(), id);
    loop {
        let left = end.saturating_duration_since(Instant::now());
        let d = DECIDED.0.lock().unwrap_or_else(|e| e.into_inner());
        let none = |d: &mut Option<HashMap<(String, i64), Save>>| d.as_ref().is_none_or(|m| !m.contains_key(&key));
        let (d, _) = DECIDED.1.wait_timeout_while(d, left.min(Duration::from_secs(1)), none).unwrap_or_else(|e| e.into_inner());
        if let Some(s) = d.as_ref().and_then(|m| m.get(&key)) {
            return Some(s.clone());
        }
        drop(d);
        // Another server may have checked it.
        if let Ok(Some(s)) = q.save(id) {
            if s.state != "checking" {
                return Some(s);
            }
        }
        if left.is_zero() {
            return None;
        }
    }
}

/// How long a server gives one request for memories' vectors.
const DOCS_WAIT: Duration = Duration::from_secs(20);

/// Embed everything in the store without a vector, newest first. Says why it stopped short, if it did.
pub fn embed_missing(dir: &std::path::Path) -> Option<&'static str> {
    /// What the model won't take, so that it isn't asked again until a restart.
    static REFUSED: Mutex<Option<HashSet<String>>> = Mutex::new(None);
    let emb = memory_embed::Embedder::from_env();
    let store = memory_store::open(dir);
    let mut ev = analytics::Event::start("embed");
    let mut refused = REFUSED.lock().unwrap_or_else(|e| e.into_inner());
    let refused = refused.get_or_insert_with(HashSet::new);
    let (mut done, mut skipped, mut failed) = (0usize, 0usize, None);
    while failed.is_none() {
        // Few at a time, so that what is saved meanwhile gets its turn, newest first. On this machine's
        // CPU, one by one, with recalls in between; elsewhere, together.
        let (few, each) = if emb.remote() { (emb.batch(), emb.batch()) } else { (8, 1) };
        let mut need = store.missing(emb.model(), few + refused.len()).unwrap_or_default();
        need.retain(|(id, _)| !refused.contains(id));
        if need.is_empty() {
            break;
        }
        let mut new = HashMap::new();
        for some in need.chunks(each) {
            // Recalls first, but not forever: a memory without a vector is only found by its words.
            let t = Instant::now();
            while !emb.remote() && ASKING.load(SeqCst) > 0 && t.elapsed() < Duration::from_secs(20) {
                std::thread::sleep(Duration::from_millis(50));
            }
            let claims: Vec<&str> = some.iter().map(|(_, claim)| claim.as_str()).collect();
            match emb.docs(&claims, if emb.remote() { DOCS_WAIT } else { memory_embed::PATIENT }) {
                Ok(vs) => {
                    for ((id, _), v) in some.iter().zip(vs) {
                        match v {
                            Some(v) => {
                                new.insert(id.clone(), v);
                            }
                            None => {
                                refused.insert(id.clone());
                                skipped += 1;
                            }
                        }
                    }
                }
                Err(e) => {
                    eprintln!("(couldn't embed: {e})");
                    failed = Some(e.kind());
                    break;
                }
            }
        }
        let ids: Vec<String> = new.keys().cloned().collect();
        done += ids.len();
        if let Err(e) = store.save_vectors(emb.model(), &new, &ids) {
            eprintln!("(couldn't save vectors: {e})");
            failed = Some("store");
        }
    }
    if done + skipped == 0 && failed.is_none() {
        ev.discard();
    } else {
        ev.set("embedder", emb.model());
        ev.set("embedded", done);
        ev.set("refused", skipped);
        ev.set("failed", failed.is_some());
        if let Some(why) = failed {
            ev.set("why", why);
        }
    }
    failed
}

/// `mem embed`: give every memory a vector from `EMBED_MODEL`. Vectors are kept per model, so this can run
/// beside a server that uses another one, and the switch then finds everything ready.
pub fn cmd_embed() {
    let dir = crate::store_dir();
    let (emb, store) = (memory_embed::Embedder::from_env(), memory_store::open(&dir));
    let missing = || store.missing(emb.model(), 1 << 30).map(|m| m.len());
    let before = match missing() {
        Ok(n) => n,
        Err(e) => {
            eprintln!("can't read the store: {e}");
            std::process::exit(1);
        }
    };
    let t = Instant::now();
    let failed = embed_missing(&dir);
    let left = missing().unwrap_or(before);
    println!("{}: {} embedded in {:.1}s, {left} without a vector", emb.model(), before - left.min(before), t.elapsed().as_secs_f64());
    if failed.is_some() || left > 0 {
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_gate_says_so_and_a_free_one_lets_in() {
        static G: Gate = Gate::new(1);
        let a = G.enter(Duration::ZERO).unwrap();
        assert!(G.enter(Duration::from_millis(30)).is_none());
        drop(a);
        assert!(G.enter(Duration::ZERO).is_some());
    }

    #[test]
    fn the_same_save_waits_for_the_first() {
        let a = alone("k".into(), Duration::ZERO).unwrap();
        assert!(alone("other".into(), Duration::ZERO).is_some());
        assert!(alone("k".into(), Duration::from_millis(30)).is_none());
        let t = std::thread::spawn(|| alone("k".into(), Duration::from_secs(5)).is_some());
        std::thread::sleep(Duration::from_millis(50));
        drop(a);
        assert!(t.join().unwrap());
    }
}
