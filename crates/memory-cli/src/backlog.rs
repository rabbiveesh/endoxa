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
pub const QUERY_SECS: u32 = 3;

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
        if failed {
            std::thread::sleep(Duration::from_secs(10)); // the model is down or loading
        }
    });
}

/// Embed everything in the store without a vector, newest first. Says whether the model failed.
fn embed_missing(dir: &std::path::Path) -> bool {
    let oll = memory_embed::Ollama::from_env();
    let store = memory_store::open(dir);
    let mut ev = analytics::Event::start("embed");
    let (mut done, mut failed) = (0usize, false);
    'all: loop {
        // Few at a time, so that what is saved meanwhile gets its turn, newest first.
        let need = store.missing(&oll.model, 8).unwrap_or_default();
        if need.is_empty() {
            break;
        }
        let mut new = std::collections::HashMap::new();
        for (id, claim) in need {
            // Recalls first, but not forever: a memory without a vector is only found by its words.
            let t = Instant::now();
            while ASKING.load(SeqCst) > 0 && t.elapsed() < Duration::from_secs(20) {
                std::thread::sleep(Duration::from_millis(50));
            }
            match oll.embed(&[format!("search_document: {claim}")]).map(|v| v.into_iter().next()) {
                Ok(Some(v)) => {
                    new.insert(id, v);
                }
                _ => {
                    failed = true;
                    break;
                }
            }
        }
        let ids: Vec<String> = new.keys().cloned().collect();
        done += ids.len();
        if let Err(e) = store.save_vectors(&oll.model, &new, &ids) {
            eprintln!("(couldn't save vectors: {e})");
            failed = true;
        }
        if failed {
            break 'all;
        }
    }
    if done == 0 && !failed {
        ev.discard();
    } else {
        ev.set("embedded", done);
        ev.set("failed", failed);
    }
    failed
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
