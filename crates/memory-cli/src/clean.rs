//! A hosted store's daily clean-up (`mem __worker --cleanup`), on a machine of its own.
//!
//! What a save needs at once (its check, its vector, its links) is done by the server, one job each.
//! What is left is looking back over the store: memories that newer ones have made stale, connections
//! nobody drew, saves filed while the judge was away. On files that work reads the whole store
//! (`worker.rs`). Here it walks the store a memory at a time and reads only what is near each one,
//! because the database it reads from is the one that recalls are waiting on. It rests as long as it
//! reads, stands back when reads turn slow, and carries on the next day from where it stopped.

use crate::{analytics, backlog, belief_scope, context, strict_graph, worker, Belief, Consolidator};
use memory_consolidate::{NoveltyDreamer, Sweeper, SWEEP_RULE};
use memory_store::{Queue, Side, Store};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant};

pub const NOTE: &str = "cleanup";
/// Neighbours looked at per memory.
const NEAR: usize = 24;
/// Pairs judged a day. A pair costs one or two calls to the background judge.
const PAIRS: usize = 300;
/// Memories dreamt about a week.
const DREAMS: usize = 12;
const WEEK: u64 = 7 * 86_400;
/// Records of old recalls, sessions and decided saves.
const DAYS: i32 = 30;
/// It stops by itself after this long, and goes on the next day.
const LONGEST: Duration = Duration::from_secs(2 * 3600);
/// Pauses before the judge is asked again. One that stays away longer than these is left until the next day.
const JUDGE_WAITS: [u64; 4] = [2, 10, 60, 300];
/// A lookup slower than this means the database has better things to do.
const SLOW: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Did {
    swept: usize,
    pairs: usize,
    stale: usize,
    dreamt: usize,
    bridges: usize,
    rechecked: usize,
    split: usize,
    errors: usize,
    slow: usize,
}

pub fn cmd_clean() {
    if !memory_store::stores().is_empty() {
        // One at a time, each in a process that knows of no other store.
        let run = |s: &String| std::env::current_exe().and_then(|exe| std::process::Command::new(exe).args(["__worker", "--cleanup"]).env("MEM_IN_STORE", s).env_remove("MEM_STORES").status());
        let failed: Vec<String> = memory_store::all_stores().into_iter().filter(|s| !run(s).is_ok_and(|r| r.success())).collect();
        if !failed.is_empty() {
            eprintln!("the clean-up failed for {}", failed.join(", "));
            std::process::exit(1);
        }
        return;
    }
    let dir = crate::store_dir();
    let Some(q) = memory_store::queue() else {
        if memory_store::url().is_some() {
            memory_store::open(&dir); // says why the database can't be used, and exits
        }
        eprintln!("the daily clean-up is for a hosted store in Postgres ({}); `mem worker --now` is the one for files", memory_store::URL_ENV);
        std::process::exit(2);
    };
    // One at a time, wherever it runs: the job is the lock. A dead one's lease runs out.
    let job = q.add(&[("cleanup", String::new(), 0.0)]).and_then(|_| q.take("cleanup", 1, 60.0));
    let job = match job.map(|j| j.into_iter().next()) {
        Ok(Some(job)) => job,
        Ok(None) => return println!("a clean-up is already running"),
        Err(e) => {
            eprintln!("can't start the clean-up: {e}");
            std::process::exit(1);
        }
    };
    analytics::write_behind();
    backlog::keep(&job);
    backlog::start(dir.clone()); // whatever a sleeping server still owes
    let mut ev = analytics::Event::start("cleanup");
    let mut did = Did::default();
    // The copy first: it matters more than tidiness, and doesn't depend on a judge.
    let copied = crate::export::nightly();
    if let Ok(Some(n)) = &copied {
        ev.set("exported", *n);
        done_at(&dir, "exported_at");
        println!("exported {:.1} MB", *n as f64 / 1e6);
    }
    let r = clean(&*q, &dir, &mut did);
    if r.is_ok() {
        done_at(&dir, "finished_at");
    }
    let r = r.and(copied.map(|_| ()).map_err(|e| format!("the export failed: {e}")));
    for (k, n) in [
        ("swept", did.swept),
        ("pairs", did.pairs),
        ("stale", did.stale),
        ("dreamt", did.dreamt),
        ("bridges", did.bridges),
        ("rechecked", did.rechecked),
        ("split", did.split),
        ("errors", did.errors),
        ("slow", did.slow),
    ] {
        ev.set(k, n);
    }
    ev.set("ok", r.is_ok());
    ev.finish();
    println!(
        "clean-up: {} memories looked at, {} pairs judged, {} found stale; {} dreamt about, {} connections; {} saves checked late, {} of them split",
        did.swept, did.pairs, did.stale, did.dreamt, did.bridges, did.rechecked, did.split
    );
    let _ = q.done(&job, None, &[]);
    analytics::flush();
    if let Err(e) = r {
        eprintln!("clean-up stopped early: {e}");
        std::process::exit(1);
    }
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn done_at(dir: &Path, what: &str) {
    let _ = memory_store::side(dir).change(NOTE, &mut |had| {
        let mut at: Value = had.and_then(|t| serde_json::from_str(t).ok()).unwrap_or_else(|| json!({}));
        at[what] = json!(now());
        Some(at.to_string())
    });
}

fn clean(q: &dyn Queue, dir: &Path, did: &mut Did) -> Result<(), String> {
    let start = Instant::now();
    let (store, side) = (memory_store::open(dir), memory_store::side(dir));
    for kind in ["recall/", "session/"] {
        side.forget(kind, DAYS)?;
    }
    q.forget_saves(DAYS)?;
    for save in q.unchecked(100)? {
        did.rechecked += 1;
        did.split += memory_store::viewing(&crate::serve::saves::sender(&save), || crate::serve::saves::recheck(q, &save))? as usize;
    }
    // The queue first, so that what is new has its vectors and links. A judge that is down shouldn't
    // hold up the rest forever.
    while q.backlog()?.open > 0 && start.elapsed() < Duration::from_secs(600) {
        std::thread::sleep(Duration::from_millis(500));
    }
    // Without the embedding model the rest still has the vectors there are. The jobs that wait for it stay.
    if let Some(why) = backlog::embed_missing(dir) {
        eprintln!("some memories have no vector yet: {why}");
    }

    let mut at: Value = side.read(NOTE)?.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| json!({}));
    let now = now();
    if at["since"].is_null() {
        at["since"] = json!(now);
        side.write(NOTE, &at.to_string())?;
    }
    // Under a new rule the walk starts over. What is on record as judged isn't asked again.
    if at["rule"] != json!(SWEEP_RULE) {
        at["rule"] = json!(SWEEP_RULE);
        at["swept"] = json!(0);
    }
    'sweep: loop {
        let batch = store.after(at["swept"].as_i64().unwrap_or(0), 50)?;
        if batch.is_empty() {
            break;
        }
        for (seq, id) in batch {
            if did.pairs >= PAIRS || start.elapsed() > LONGEST {
                break 'sweep;
            }
            // A call can get lost. What was judged is on record, so only the rest is asked again.
            let mut waits = JUDGE_WAITS.iter();
            let whose = store.owner(&id)?.unwrap_or_default();
            while !memory_store::viewing(&whose, || sweep(&*store, &*side, dir, &id, did))? {
                let Some(secs) = waits.next() else { return Err("the judge didn't answer".into()) };
                std::thread::sleep(Duration::from_secs(*secs));
            }
            did.swept += 1;
            at["swept"] = json!(seq);
            side.write(NOTE, &at.to_string())?;
        }
    }

    // After the sweep, because a pair with a connection isn't swept any more.
    if now.saturating_sub(at["dreamt_at"].as_u64().unwrap_or(0)) >= WEEK {
        let some = store.after(at["dreamt"].as_i64().unwrap_or(0), DREAMS)?;
        // A store that has nothing yet doesn't wait a week for its first.
        if !some.is_empty() {
            at["dreamt_at"] = json!(now);
        }
        for (seq, id) in some {
            memory_store::viewing(&store.owner(&id)?.unwrap_or_default(), || dream(&*store, dir, &id, did))?;
            at["dreamt"] = json!(seq);
        }
        side.write(NOTE, &at.to_string())?;
    }
    Ok(())
}

/// Do a read, then leave the database alone for as long as it took, or for much longer when it was slow.
fn gently<T>(did: &mut Did, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let t = Instant::now();
    let r = f();
    let took = t.elapsed();
    if took > SLOW {
        did.slow += 1;
        std::thread::sleep(Duration::from_secs(30));
    } else {
        std::thread::sleep(took);
    }
    r
}

fn scope_of(store: &dyn Store, dir: &Path, id: &str) -> Result<Option<(Vec<String>, memory_store::Scope)>, String> {
    let own = store.around(&[id])?;
    let Some(b) = own.by_id(id).filter(|_| !own.defeated().contains(id)) else { return Ok(None) };
    let scopes = worker::place_of(dir, b);
    let scope = context::stored_scope(store.scopes()?, &scopes);
    Ok(Some((scopes, scope)))
}

/// Has anything near `id` made it stale, or it them? False when the judge didn't answer.
fn sweep(store: &dyn Store, side: &dyn Side, dir: &Path, id: &str, did: &mut Did) -> Result<bool, String> {
    let emb = memory_embed::Embedder::from_env();
    let Some((g, vectors, scopes)) = gently(did, || {
        let Some((scopes, scope)) = scope_of(store, dir, id)? else { return Ok(None) };
        let (mut g, v) = store.near(&scope, emb.model(), id, NEAR)?;
        memory_store::date_copies(store, &mut g)?;
        Ok(Some((g, v, scopes)))
    })?
    else {
        return Ok(true);
    };
    let sg = strict_graph(&g, &scopes);
    let sweeper = Sweeper { threshold: emb.tuning().near };
    let mut pairs = sweeper.candidates(&sg, &sg.defeated(), &vectors, &HashSet::new(), None);
    pairs.retain(|c| c.older == id || c.newer == id);
    // A pair judged once is never judged again, so an edge someone took back stays taken back.
    let mut new = Vec::new();
    for c in pairs {
        if side.read(&ledger(&c.older, &c.newer))?.is_none() {
            new.push(c);
        }
    }
    if new.is_empty() {
        return Ok(true);
    }
    let (proposer, refuter) = crate::sweep_models();
    let kept = std::cell::RefCell::new(Ok(()));
    let (props, st) = sweeper.run(
        &sg,
        &new,
        &mut |o, n| crate::sweep_propose(&proposer, o, n),
        &mut |o, n| crate::sweep_refute(&refuter, o, n),
        &mut |key, verdict, why| {
            // A confirmed pair goes on record once its edge exists: cut off in between, it is judged again.
            if verdict != "confirmed" {
                let r = side.write(&format!("sweep/{key}"), &judged(verdict, why));
                if r.is_err() {
                    *kept.borrow_mut() = r;
                }
            }
        },
    );
    kept.into_inner()?;
    did.pairs += st.judged;
    did.errors += st.errors;
    for p in &props {
        let home = sg.by_id(&p.object).map_or_else(|| "global".into(), |b: &Belief| belief_scope(b).into_owned());
        did.stale += Consolidator::commit(dir, std::slice::from_ref(p), &home);
        side.write(&ledger(&p.object, &p.subject), &judged("confirmed", &p.rationale))?;
    }
    Ok(st.errors == 0)
}

fn judged(verdict: &str, why: &str) -> String {
    json!({ "verdict": verdict, "why": why, "at": memory_core::iso_now(), "committed": verdict == "confirmed" }).to_string()
}

fn ledger(older: &str, newer: &str) -> String {
    format!("sweep/{}", Sweeper::pair_key(older, newer))
}

/// Look for a connection between `id` and the memories least like it.
fn dream(store: &dyn Store, dir: &Path, id: &str, did: &mut Did) -> Result<(), String> {
    let emb = memory_embed::Embedder::from_env();
    let Some((g, vectors, scopes)) = gently(did, || {
        let Some((scopes, scope)) = scope_of(store, dir, id)? else { return Ok(None) };
        let (g, v) = store.far(&scope, emb.model(), id, NEAR)?;
        Ok(Some((g, v, scopes)))
    })?
    else {
        return Ok(());
    };
    let sg = strict_graph(&g, &scopes);
    let Some(b) = sg.by_id(id) else { return Ok(()) };
    let probed = crate::load_probes(&dir.to_path_buf()).0;
    let (props, records) = NoveltyDreamer::from_env().dream(&[b], &sg, &vectors, &probed);
    crate::append_probes(&dir.to_path_buf(), &records);
    did.dreamt += 1;
    did.bridges += Consolidator::commit(dir, &props, &belief_scope(b));
    Ok(())
}
