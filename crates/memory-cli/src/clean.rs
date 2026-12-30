//! A hosted store's daily clean-up (`mem __worker --cleanup`), on a machine of its own.
//!
//! What a save needs at once (its check, its vector, its links) is done by the server, one job each.
//! What is left is looking back over the store: memories that newer ones have made stale, connections
//! nobody drew, saves filed while the judge was away. On files that work reads the whole store
//! (`worker.rs`). Here it walks the store a memory at a time and reads only what is near each one,
//! because the database it reads from is the one that recalls are waiting on. It rests as long as it
//! reads, stands back when reads turn slow, and carries on the next day from where it stopped,
//! after what is new since.

use crate::{analytics, backlog, belief_scope, context, strict_graph, worker, Belief, Consolidator};
use memory_consolidate::{NoveltyDreamer, SweepCandidate, SweepVerdict, Sweeper, SWEEP_RULE};
use memory_core::EdgeKind;
use memory_store::{Queue, Side, Store};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

pub const NOTE: &str = "cleanup";
/// Neighbours looked at per memory.
const NEAR: usize = 24;
/// Pairs judged a day, however often it runs: a deploy runs it too. A pair costs one call to the background
/// judge, and one in fifty another to the model that checks it. On Dec 30, 186 new memories made 2,200 pairs,
/// and the 2,078 not looked at yet about 20,000.
const PAIRS: u64 = 4_000;
/// Another number of pairs a day, for a store whose credits have to last.
const PAIRS_ENV: &str = "MEM_CLEANUP_PAIRS";
/// Questions put to the judge at once.
const ASK: usize = 8;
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
    clashes: usize, // pairs left for the user to settle: the older one is their own decision
    dreamt: usize,
    bridges: usize,
    rechecked: usize,
    split: usize,
    errors: usize,
    slow: usize,
    left: usize,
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
        ("clashes", did.clashes),
        ("dreamt", did.dreamt),
        ("bridges", did.bridges),
        ("rechecked", did.rechecked),
        ("split", did.split),
        ("errors", did.errors),
        ("slow", did.slow),
        ("left", did.left),
    ] {
        ev.set(k, n);
    }
    ev.set("ok", r.is_ok());
    ev.finish();
    println!(
        "clean-up: {} memories looked at, {} left, {} pairs judged, {} found stale, {} for the user to settle; {} dreamt about, {} connections; {} saves checked late, {} of them split",
        did.swept, did.left, did.pairs, did.stale, did.clashes, did.dreamt, did.bridges, did.rechecked, did.split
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

/// The stretches of the log that weren't looked at yet, oldest first, as (after, up to), and the newest memory
/// there is. Those that came since the last run are a stretch of their own, or lengthen one it didn't start on.
fn left(store: &dyn Store, at: &Value) -> Result<(Vec<(i64, i64)>, i64), String> {
    let mut left: Vec<(i64, i64)> = serde_json::from_value(at["left"].clone()).unwrap_or_default();
    // `swept` is from when it walked from the oldest on, and everything after it is left.
    let seen = at["seen"].as_i64().or(at["swept"].as_i64()).unwrap_or(0);
    let Some((newest, _)) = store.latest(seen, i64::MAX, 1)?.pop() else { return Ok((left, seen)) };
    match left.last_mut() {
        Some(last) if last.1 == seen => last.1 = newest,
        _ => left.push((seen, newest)),
    }
    Ok((left, newest))
}

fn count(store: &dyn Store, left: &[(i64, i64)]) -> Result<usize, String> {
    left.iter().map(|(after, upto)| store.stored(*after, *upto)).sum()
}

/// How many memories the sweep hasn't looked at. `at` is the clean-up's note.
pub fn waiting(store: &dyn Store, at: &Value) -> Result<usize, String> {
    count(store, &left(store, at)?.0)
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
        at["left"] = json!([]);
        at["seen"] = json!(0);
    }
    let most = std::env::var(PAIRS_ENV).ok().and_then(|n| n.trim().parse().ok()).unwrap_or(PAIRS);
    let today = now / 86_400;
    let before = at["judged"][1].as_u64().filter(|_| at["judged"][0] == json!(today)).unwrap_or(0);
    // The newest first: they are what people work with now, and what makes others outdated.
    let (mut left, seen) = left(&*store, &at)?;
    at["seen"] = json!(seen);
    'sweep: while let Some((after, upto)) = left.last().copied() {
        let batch = store.latest(after, upto, 50)?;
        if batch.is_empty() {
            left.pop();
            continue;
        }
        for (seq, id) in batch {
            if before + did.pairs as u64 >= most || start.elapsed() > LONGEST {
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
            if let Some(last) = left.last_mut() {
                last.1 = seq - 1;
            }
            at["left"] = json!(left);
            at["judged"] = json!([today, before + did.pairs as u64]);
            side.write(NOTE, &at.to_string())?;
        }
    }
    did.left = count(&*store, &left)?;
    at["left"] = json!(left);
    // The day before's and today's. A second run today finds its pairs used up, and says nothing new.
    let was = &at["waiting"][if at["waited"] == json!(today) { 0 } else { 1 }];
    at["waiting"] = json!([was, did.left]);
    at["waited"] = json!(today);
    side.write(NOTE, &at.to_string())?;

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
    let mut answers = ask(&proposer, &sg, &new);
    let kept = std::cell::RefCell::new(Ok(()));
    let (props, st) = sweeper.run(
        &sg,
        &new,
        &mut |o, n| answers.remove(&(o.id.clone(), n.id.clone())).flatten(),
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
        let n = Consolidator::commit(dir, std::slice::from_ref(p), &home);
        if p.kind == EdgeKind::Attacks { did.clashes += n } else { did.stale += n }
        side.write(&ledger(&p.object, &p.subject), &judged("confirmed", &p.rationale))?;
    }
    Ok(st.errors == 0)
}

/// The first judge's answer for each pair, asked several at a time: one after the other, a day's pairs would
/// take over two hours.
fn ask(model: &str, g: &memory_core::Graph, pairs: &[SweepCandidate]) -> HashMap<(String, String), Option<SweepVerdict>> {
    let each = pairs.len().div_ceil(ASK).max(1);
    std::thread::scope(|s| {
        let parts: Vec<_> = pairs
            .chunks(each)
            .map(|part| {
                s.spawn(move || {
                    let said: Vec<_> = part
                        .iter()
                        .filter_map(|c| Some(((c.older.clone(), c.newer.clone()), crate::sweep_propose(model, g.by_id(&c.older)?, g.by_id(&c.newer)?))))
                        .collect();
                    (said, memory_embed::take_tokens())
                })
            })
            .collect();
        let mut all = HashMap::new();
        for (said, tokens) in parts.into_iter().filter_map(|p| p.join().ok()) {
            all.extend(said);
            memory_embed::add_tokens(tokens);
        }
        all
    })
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
