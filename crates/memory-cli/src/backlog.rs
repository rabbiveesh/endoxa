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
use std::collections::HashSet;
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
    inside: Mutex<usize>,
    left: Condvar,
    max: usize,
}

pub struct Pass {
    gate: &'static Gate,
    pub waited: Duration,
}

impl Gate {
    pub const fn new(max: usize) -> Gate {
        Gate { inside: Mutex::new(0), left: Condvar::new(), max }
    }

    /// A place, or None when none came free in `patience`. Never enter a gate while holding a place in it.
    pub fn enter(&'static self, patience: Duration) -> Option<Pass> {
        let t = Instant::now();
        let held = self.inside.lock().unwrap_or_else(|e| e.into_inner());
        let (mut n, r) = self.left.wait_timeout_while(held, patience, |n| *n >= self.max).unwrap_or_else(|e| e.into_inner());
        if r.timed_out() && *n >= self.max {
            return None;
        }
        *n += 1;
        Some(Pass { gate: self, waited: t.elapsed() })
    }
}

impl Drop for Pass {
    fn drop(&mut self) {
        *self.gate.inside.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        self.gate.left.notify_one();
    }
}

/// Calls that hold the store in memory: each works on its own copy of what it reads, and a hosted
/// machine has 1 GB.
pub static STORE: Gate = Gate::new(2);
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

/// How long a server gives one request for memories' vectors.
const DOCS_WAIT: Duration = Duration::from_secs(20);

/// Embed everything in the store without a vector, newest first. Says why it stopped short, if it did.
fn embed_missing(dir: &std::path::Path) -> Option<&'static str> {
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
        let mut new = std::collections::HashMap::new();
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
