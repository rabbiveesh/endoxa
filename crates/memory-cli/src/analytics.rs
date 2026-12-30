//! Local usage analytics: an append-only event log in the store, a recall rating step, and the
//! numbers that say whether endoxa is getting better. Nothing leaves the machine.
//!
//! - `.events.jsonl` (in the store): one line per command. Every line carries the session id
//!   and the A/B arm, so any metric can be split by either. Ids and numbers only; query text is
//!   kept only with `[analytics] text = true`.
//! - `.analytics-state.json`: per-session counters (which recall to ask a rating for), the last
//!   20 recalls' hits (what `mem rate` can label) and the last expand (drill-down chaining).
//!   Bounded: 20 recalls a session, sessions idle 30 days are dropped. Commands read only this,
//!   never the log; only `mem stats` reads the log.
//! - `mem rate`: Claude (or you) labels a recall's hits and gives a verdict.
//! - `mem stats`: the report, grouped by arm, session, week or repo.
//!
//! Settings `[analytics]`: `enabled` (true), `every` (ask for a rating on 1 recall in N; 1 =
//! every recall, 0 = never; default 3), `experiment` (a name; when set, each session is put in
//! arm "on" or "off" by a hash of the session id), `text` (keep query text; false).
//! Env: `MEM_ANALYTICS_ENABLED`, `MEM_ANALYTICS_EVERY`, `MEM_ANALYTICS_EXPERIMENT`,
//! `MEM_ANALYTICS_TEXT`; `MEM_ARM` forces the arm; `MEM_SESSION` names the session.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;
use std::time::Instant;

pub const LABELS: &[&str] = &["used", "relevant", "irrelevant", "stale", "wrong"];
pub const VERDICTS: &[&str] = &["answered", "partial", "missed"];
/// A second recall this soon after the first, with nothing else in between, counts as a re-query.
const REQUERY_SECS: u64 = 120;
/// Recalls per session that `mem rate` can still name. Every per-command lookup reads only the
/// small state file, never the log, so the hot path doesn't grow as the log does.
const RATEABLE: usize = 20;

#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct AnalyticsSettings {
    pub enabled: bool,
    pub every: u32,
    pub experiment: String,
    pub text: bool,
}

impl Default for AnalyticsSettings {
    fn default() -> Self {
        AnalyticsSettings { enabled: true, every: 3, experiment: String::new(), text: false }
    }
}

fn settings() -> AnalyticsSettings {
    crate::load_settings().analytics
}

const LOG: &str = ".events.jsonl";
const STATE: &str = ".analytics-state.json";

/// Where the log is, for people.
fn log_place(dir: &Path) -> String {
    if memory_store::url().is_some() { "the database".into() } else { dir.join(LOG).display().to_string() }
}

/// The session this invocation belongs to: `MEM_SESSION` (the plugin exports it), else a
/// session id Claude Code puts in the environment, else none.
pub fn session() -> String {
    ["MEM_SESSION", "CLAUDE_SESSION_ID", "CLAUDE_CODE_SESSION_ID"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_default()
}

/// The A/B arm for this session: `MEM_ARM` if set; else, when an experiment is named, "on" or
/// "off" (in the surface test, "mcp" or "cli") from a stable hash of experiment + session; else "" (no experiment running).
/// Features under test (the hooks) read this to decide whether to act.
#[allow(dead_code)] // the hooks branches are its first callers
pub fn arm() -> String {
    arm_for(&session(), &settings().experiment)
}

pub fn arm_for(session: &str, experiment: &str) -> String {
    if let Ok(a) = std::env::var("MEM_ARM") {
        if !a.trim().is_empty() {
            return a.trim().to_string();
        }
    }
    if experiment.is_empty() || session.is_empty() {
        return String::new();
    }
    let on = fnv(&format!("{experiment}|{session}")).is_multiple_of(2);
    if experiment == crate::route::EXPERIMENT {
        return if on { "mcp" } else { "cli" }.into();
    }
    if on { "on".into() } else { "off".into() }
}

fn fnv(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn epoch_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// --- event -------------------------------------------------------------------------------

/// One command's event. Fields are set along the way; the line is written when it is dropped
/// (or on `finish()`, which a path ending in `process::exit` must call, since exit skips drops).
pub struct Event {
    cmd: &'static str,
    start: Instant,
    fields: Map<String, Value>,
    done: bool,
}

impl Event {
    pub fn start(cmd: &'static str) -> Self {
        let mut fields = Map::new();
        if memory_store::url().is_some() {
            fields.insert("store".into(), "postgres".into()); // absent = files
        }
        if crate::route::local() {
            fields.insert("via".into(), crate::route::LOCAL.into());
        }
        Event { cmd, start: Instant::now(), fields, done: false }
    }

    pub fn set(&mut self, key: &str, v: impl Into<Value>) {
        self.fields.insert(key.to_string(), v.into());
    }

    /// Query text, only when the settings allow keeping it.
    /// A string field already set on this event (e.g. the recall id `note_recall` assigned).
    pub fn get_str(&self, key: &str) -> Option<String> {
        self.fields.get(key).and_then(|v| v.as_str()).map(String::from)
    }

    pub fn text(&mut self, key: &str, text: &str) {
        if settings().text {
            self.set(key, text);
        }
    }

    /// Drop this event without writing it (a call that turned out to do nothing worth a line).
    #[allow(dead_code)] // the hook dispatcher is the first caller
    pub fn discard(mut self) {
        self.done = true;
    }

    pub fn finish(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        let s = settings();
        if !s.enabled {
            return;
        }
        let dir = crate::store_dir();
        let session = session();
        let mut line = Map::new();
        line.insert("at".into(), crate::iso_now().into());
        line.insert("t".into(), epoch_now().into());
        line.insert("cmd".into(), self.cmd.into());
        line.insert("session".into(), session.clone().into());
        line.insert("arm".into(), arm_for(&session, &s.experiment).into());
        line.insert("repo".into(), crate::repo_id().unwrap_or_default().into());
        line.insert("branch".into(), crate::current_branch().unwrap_or_default().into());
        line.insert("ms".into(), (self.start.elapsed().as_millis() as u64).into());
        for (k, v) in std::mem::take(&mut self.fields) {
            line.insert(k, v);
        }
        let tokens = memory_embed::take_tokens();
        if !tokens.is_empty() {
            line.insert("tokens".into(), serde_json::json!(tokens));
        }
        append(&dir, &Value::Object(line));
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Lines waiting to be written, on a server whose log is in a database: a caller doesn't wait for
/// its own log line, least of all when the database is what's slow.
static WAITING: Mutex<Option<Vec<(String, String)>>> = Mutex::new(None);
/// Lines kept while the database is away. Past this, the newest are lost and the memory isn't.
const MOST_WAITING: usize = 20_000;

fn append(dir: &Path, v: &Value) {
    if let Some(w) = WAITING.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        if w.len() < MOST_WAITING {
            // What happened before anyone was let in goes with the sign-ins.
            w.push((memory_store::store_here().unwrap_or_else(memory_store::home), v.to_string()));
        }
        return;
    }
    let _ = memory_store::side(dir).append(LOG, &format!("{v}\n"));
}

/// From here on this process writes its log about once a second, in one go.
pub fn write_behind() {
    if memory_store::url().is_none() || WAITING.lock().unwrap_or_else(|e| e.into_inner()).replace(Vec::new()).is_some() {
        return;
    }
    std::thread::spawn(|| loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        flush();
    });
}

/// Write what is waiting. A server calls this before it stops.
pub fn flush() {
    static WRITING: Mutex<()> = Mutex::new(());
    let _writing = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(lines) = WAITING.lock().unwrap_or_else(|e| e.into_inner()).as_mut().map(std::mem::take).filter(|l| !l.is_empty()) else { return };
    let mut by_store: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for (store, line) in lines {
        by_store.entry(store).or_default().push(line);
    }
    for (store, lines) in by_store {
        if memory_store::within_store(&store, || memory_store::side(&crate::store_dir()).append(LOG, &lines.join("\n"))).is_err() {
            if let Some(w) = WAITING.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                w.splice(0..0, lines.into_iter().map(|l| (store.clone(), l)));
            }
        }
    }
}

// --- per-session state -------------------------------------------------------------------

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    sessions: HashMap<String, SessionState>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SessionState {
    #[serde(default)]
    recalls: u64,
    #[serde(default)]
    last_recall: Option<String>,
    #[serde(default)]
    recall_hits: Vec<String>,
    /// The last RATEABLE recalls, oldest first: (recall id, hit ids).
    #[serde(default)]
    recent: Vec<(String, Vec<String>)>,
    #[serde(default)]
    last_expand: Option<String>,
    #[serde(default)]
    expand_neighbors: Vec<String>,
    #[serde(default)]
    depth: u32,
    #[serde(default)]
    t: u64,
}

/// Change what is remembered of `session`. A store that can keeps a note per session, so that dozens
/// of them don't queue for one; `forget_old` clears those out.
fn with_session(dir: &Path, session: &str, mut f: impl FnMut(&mut SessionState)) {
    let side = memory_store::side(dir);
    let _ = if side.many() {
        side.change(&format!("session/{session}"), &mut |now| {
            let mut ss: SessionState = now.and_then(|t| serde_json::from_str(t).ok()).unwrap_or_default();
            f(&mut ss);
            serde_json::to_string(&ss).ok()
        })
    } else {
        side.change(STATE, &mut |now| {
            let mut st: State = now.and_then(|t| serde_json::from_str(t).ok()).unwrap_or_default();
            f(st.sessions.entry(session.to_string()).or_default());
            let cutoff = epoch_now().saturating_sub(DAYS_KEPT as u64 * 86_400);
            st.sessions.retain(|_, v| v.t >= cutoff);
            serde_json::to_string(&st).ok()
        })
    };
}

/// Sessions and recalls untouched this long can't be rated or drilled into any more.
const DAYS_KEPT: i32 = 30;

/// Every session remembered, or on a store with a note per session, this one.
fn sessions(dir: &Path) -> HashMap<String, SessionState> {
    let side = memory_store::side(dir);
    if side.many() {
        let s = session();
        let one = side.read(&format!("session/{s}")).ok().flatten().and_then(|t| serde_json::from_str(&t).ok());
        return one.map(|x| (s, x)).into_iter().collect();
    }
    let st: Option<State> = side.read(STATE).ok().flatten().and_then(|t| serde_json::from_str(&t).ok());
    st.unwrap_or_default().sessions
}

/// A recall just printed these hits (in rank order). Records them on the event and in the
/// session state, and returns the rating line to print when this recall is one to be rated.
pub fn note_recall(ev: &mut Event, query: &str, hits: &[String]) -> Option<String> {
    note_recall_in(ev, session(), query, hits)
}

/// [`note_recall`] for a caller whose session isn't this process's (an MCP client of `mem serve`).
pub fn note_recall_in(ev: &mut Event, session: String, query: &str, hits: &[String]) -> Option<String> {
    let s = settings();
    let id = format!("r{:06x}", fnv(&format!("{session}|{query}|{}", crate::iso_now())) & 0xff_ffff);
    ev.set("recall", id.clone());
    ev.set("hits", hits.to_vec());
    if !s.enabled {
        return None;
    }
    let dir = crate::store_dir();
    let mut n = 1;
    with_session(&dir, &session, |ss| {
        ss.recalls += 1;
        ss.last_recall = Some(id.clone());
        ss.recall_hits = hits.to_vec();
        ss.recent.push((id.clone(), hits.to_vec()));
        if ss.recent.len() > RATEABLE {
            let extra = ss.recent.len() - RATEABLE;
            ss.recent.drain(..extra);
        }
        ss.last_expand = None;
        ss.expand_neighbors.clear();
        ss.depth = 0;
        ss.t = epoch_now();
        n = ss.recalls;
    });

    // Ask only where an agent is reading (a session, or inside Claude Code), on 1 recall in N.
    let agent = !session.is_empty() || std::env::var("CLAUDECODE").is_ok();
    let ask = agent && !hits.is_empty() && s.every > 0 && (n - 1).is_multiple_of(s.every as u64);
    ev.set("asked", ask);
    ask.then(|| rate_prompt(&id))
}

pub fn rate_prompt(id: &str) -> String {
    let labels = LABELS.join(" · ");
    if crate::route::local() {
        return format!(
            "\nrate this recall ({id}), after you've used it:  `rate` with recall \"{id}\", a label per rank and a verdict\n  \
             labels: {labels}  (`rest` covers the hits you don't name)"
        );
    }
    format!(
        "\nrate this recall ({id}), after you've used it:  mem rate {id} 1:used 2:irrelevant … --verdict answered|partial|missed\n  \
         labels: {labels}  (`*:label` covers the hits you don't name)"
    )
}

/// Rate 1 recall in this many (0 = never); the thin client applies it on its side.
pub fn rate_every() -> u32 {
    settings().every
}

/// An expand of `id`, showing `neighbors`. Ties it to the drill-down it belongs to: straight
/// from a recall hit (depth 1, with its rank), from the previous expand's neighbors (depth + 1),
/// or cold (not reached from anything this session showed).
pub fn note_expand(ev: &mut Event, id: &str, neighbors: &[String]) {
    note_expand_in(ev, session(), id, neighbors)
}

pub fn note_expand_in(ev: &mut Event, session: String, id: &str, neighbors: &[String]) {
    ev.set("id", id);
    ev.set("neighbors", neighbors.len());
    let s = settings();
    if !s.enabled {
        return;
    }
    let dir = crate::store_dir();
    with_session(&dir, &session, |ss| {
        let (from, depth) = if ss.expand_neighbors.iter().any(|n| n == id) {
            ("neighbor", ss.depth + 1)
        } else if let Some(rank) = ss.recall_hits.iter().position(|h| h == id) {
            ev.set("rank", rank + 1);
            ("hit", 1)
        } else {
            ("cold", 1)
        };
        ev.set("from", from);
        ev.set("depth", depth);
        if let Some(r) = &ss.last_recall {
            if from != "cold" {
                ev.set("recall", r.clone());
            }
        }
        ss.last_expand = Some(id.to_string());
        ss.expand_neighbors = neighbors.to_vec();
        ss.depth = depth;
        ss.t = epoch_now();
    });
}

// --- mem rate ----------------------------------------------------------------------------

fn is_recall_id(s: &str) -> bool {
    s.len() == 7 && s.starts_with('r') && s[1..].chars().all(|c| c.is_ascii_hexdigit())
}

fn read_events(dir: &Path) -> Vec<Value> {
    memory_store::side(dir)
        .lines(LOG)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// `mem rate [rXXXXXX] N:label… [--verdict v] [--note text]`. Defaults to this session's last
/// recall. Labels go on the hits by their printed rank; `*:label` covers the rest.
pub fn cmd_rate(items: Vec<String>, verdict: Option<String>, note: String) {
    let dir = crate::store_dir();
    let known = sessions(&dir);
    let mut items = items;
    let id = if items.first().map(|s| is_recall_id(s)).unwrap_or(false) {
        items.remove(0)
    } else {
        match known.get(&session()).and_then(|s| s.last_recall.clone()) {
            Some(r) => r,
            None => {
                eprintln!("no recall to rate in this session; name one:  mem rate rXXXXXX 1:used …");
                std::process::exit(2);
            }
        }
    };
    let Some(hits) = known
        .values()
        .find_map(|s| s.recent.iter().rev().find(|(r, _)| *r == id).map(|(_, h)| h.clone()))
    else {
        eprintln!("can't rate {id}: only a session's last {RATEABLE} recalls (within 30 days) can be rated");
        std::process::exit(2);
    };
    if let Some(v) = &verdict {
        if !VERDICTS.contains(&v.as_str()) {
            eprintln!("verdict is one of: {}", VERDICTS.join(", "));
            std::process::exit(2);
        }
    }
    if items.is_empty() && verdict.is_none() {
        eprintln!("give labels (1:used 2:irrelevant …) and/or --verdict {}", VERDICTS.join("|"));
        std::process::exit(2);
    }

    let mut labels: BTreeMap<usize, String> = BTreeMap::new();
    let mut rest: Option<String> = None;
    for it in &items {
        let Some((k, label)) = it.split_once(':') else {
            eprintln!("'{it}': write labels as N:label, e.g. 1:used");
            std::process::exit(2);
        };
        let label = label.trim().to_lowercase();
        if !LABELS.contains(&label.as_str()) {
            eprintln!("'{label}': a label is one of {}", LABELS.join(", "));
            std::process::exit(2);
        }
        if k == "*" {
            rest = Some(label);
            continue;
        }
        match k.parse::<usize>() {
            Ok(n) if n >= 1 && n <= hits.len() => {
                labels.insert(n, label);
            }
            _ => {
                eprintln!("'{k}': that recall showed {} hit(s), ranked 1–{}", hits.len(), hits.len());
                std::process::exit(2);
            }
        }
    }
    if let Some(r) = rest {
        for n in 1..=hits.len() {
            labels.entry(n).or_insert_with(|| r.clone());
        }
    }

    let mut ev = Event::start("rate");
    ev.set("recall", id.clone());
    ev.set("labels", labels.iter().map(|(n, l)| json!({"rank": n, "id": hits[n - 1], "label": l})).collect::<Vec<_>>());
    if let Some(v) = &verdict {
        ev.set("verdict", v.clone());
    }
    if !note.trim().is_empty() {
        ev.set("note", note.trim());
    }
    let rated: Vec<(String, String)> = labels.iter().map(|(n, l)| (hits[n - 1].clone(), l.clone())).collect();
    let settle = crate::settle::standing(&dir, &rated);
    if !settle.is_empty() {
        ev.set("settle", settle.iter().map(|x| x["id"].clone()).collect::<Vec<_>>());
    }
    ev.finish();
    println!(
        "rated {id}: {} label(s){}",
        labels.len(),
        verdict.map(|v| format!(", verdict {v}")).unwrap_or_default()
    );
    if let Some(more) = crate::settle::put_right(&settle, crate::route::local()) {
        println!("{more}");
    }
}

// --- mem stats ---------------------------------------------------------------------------

#[derive(Default)]
struct Group {
    /// Saves told of a near copy, and saves sent again to replace one.
    alike: [usize; 2],
    /// Refs that named several memories, by what was asked for (`shared_name`).
    shared_names: BTreeMap<String, usize>,
    sessions: HashSet<String>,
    first: Option<String>,
    last: Option<String>,
    recall_ms: Vec<u64>,
    vector_ms: Vec<u64>, // of a recall from an indexed store: waiting for the query's vector
    store_ms: Vec<u64>,  // ... and reading the store
    recalls: usize,
    zero: usize,
    lexical: usize,
    requery: usize,
    asked: usize,
    expanded_recalls: HashSet<String>,
    expands: usize,
    from_hit: usize,
    from_neighbor: usize,
    cold: usize,
    rank_sum: usize,
    max_depth: u64,
    rated: HashSet<String>,
    labels: HashMap<String, usize>,
    verdicts: HashMap<String, usize>,
    remembers: usize,
    rejected: usize,
    unavailable: usize,
    asks: usize,
    forgets: usize,
    restored: usize,
    contested: usize,
    /// Memories a rater was asked to put right, and those of them replaced since.
    to_settle: HashSet<String>,
    put_right: HashSet<String>,
    /// Saves that settled a contradiction by saying how both sides hold.
    both_hold: usize,
    /// Reads that told the agent to ask the user, and saves that didn't get to overrule the user.
    ask_user: usize,
    kept: usize,
    clashes: usize, // pairs the clean-up left for the user to settle
    agent_saves: usize,
    named: usize,
    chats: usize,
    unnamed: usize,
    leads_filed: usize,  // plan items filed as open leads/hypotheses
    leads_asked: usize,  // lead closings that asked what came of it
    resolved: BTreeMap<String, usize>, // `mem plan resolve` outcomes (dead_end | confirmed | dropped)
    starts: usize,
    turns: usize,
    fired: BTreeMap<String, usize>,
    held: usize,
    viewer: [usize; 7], // page loads, recalls, memories written, of those with an edge, ratings, asks, sign-ins
    mcp: [usize; 7], // over MCP: recalls, expands, asks, memories written, ratings, refused calls, sign-ins
    sleeps: usize,  // times a hosted server stopped itself when idle
    awake: u64,     // ... and the seconds it had been up
    busy: usize,         // calls a server turned away, too many at once
    again: usize,        // saves of what was already on file
    by_words: usize,     // recalls over MCP that had no vector for the query
    no_vector: BTreeMap<String, usize>, // recalls whose query got no vector, by why
    embedded: u64,       // memories a server embedded after answering
    embed_ms: u64,
    embed_failed: usize, // times the model didn't answer it
    accepted: usize,      // saves stored before their check (a store in Postgres)
    not_accepted: usize,  // ... and calls that couldn't be stored, or nobody can say
    late: usize,          // answered before the verdict was in
    jobs_failed: usize,   // tries of background jobs that failed, each made again later
    linked_jobs: usize,
    link_edges: usize,
    cleanups: [usize; 2], // daily clean-ups: all, stopped early
    cleaned: [usize; 6],  // memories looked at, pairs judged, found stale, connections, checked late, of those split
    unswept: Option<u64>, // memories the last clean-up left for the next
    tokens: BTreeMap<(String, String), [u64; 2]>, // the Claude API's, by command and model: in, out
    claude_signins: [usize; 2], // sign-ins to the Claude API as a Fly machine, at startup: all, failed
    floor_on: usize,     // recalls that ran with a score floor
    floor_empty: usize,  // ... and came back "nothing on file"
    floored: usize,      // hits the floor left out
    worded: usize,       // recalls under the floor that kept what holds every word asked for
    away_recalls: usize, // recalls that showed hits from scopes not active there
    away_shown: usize,
    away_labels: [usize; 2], // ratings of those hits: (used or relevant, all)
    kw_on: usize,            // recalls ranked with a keyword share
    lifted_recalls: usize,   // ... where keywords brought a hit into the list
    lifted_shown: usize,
    lifted_labels: [usize; 2], // ratings of those hits: (used or relevant, all)
    cos_labels: [usize; 2],    // ratings of the other hits of keyword-ranked recalls
}

fn ids(v: &Value) -> impl Iterator<Item = String> + '_ {
    v.as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from)
}

fn week_of(t: u64) -> String {
    let days = (t / 86_400) as i64;
    let monday = days - (days + 3).rem_euclid(7); // 1970-01-01 was a Thursday
    let (y, m, d) = civil_from_days(monday);
    format!("week of {y:04}-{m:02}-{d:02}")
}

/// Hinnant's `civil_from_days`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + if m <= 2 { 1 } else { 0 }, m, d)
}

fn pct(n: usize, d: usize) -> String {
    match (n * 100 + d / 2).checked_div(d) {
        Some(p) => format!("{p}%"),
        None => "–".into(),
    }
}

fn quantile(v: &mut [u64], q: f64) -> u64 {
    if v.is_empty() {
        return 0;
    }
    v.sort_unstable();
    v[((v.len() - 1) as f64 * q).round() as usize]
}

/// `mem stats [--by arm|session|week|repo] [--since DAYS] [--repo ID]`.
pub fn cmd_stats(by: Option<String>, since: Option<u64>, repo: Option<String>) {
    let dir = crate::store_dir();
    let mut events = read_events(&dir);
    if let Some(days) = since {
        let cutoff = epoch_now().saturating_sub(days * 86_400);
        events.retain(|e| e["t"].as_u64().unwrap_or(0) >= cutoff);
    }
    if let Some(r) = &repo {
        events.retain(|e| e["repo"] == r.as_str());
    }
    let ghosts = drop_judge_ghosts(&mut events);
    if events.is_empty() {
        println!("No events logged yet{}. They collect in {} as you use mem.", if since.is_some() || repo.is_some() { " for that filter" } else { "" }, log_place(&dir));
        return;
    }
    let by = by.unwrap_or_default();
    let key = |e: &Value| -> String {
        let s = |k: &str| e[k].as_str().unwrap_or("").to_string();
        match by.as_str() {
            "arm" => format!("arm={}", if s("arm").is_empty() { "(none)".into() } else { s("arm") }),
            "session" => format!("session={}", if s("session").is_empty() { "(none)".into() } else { s("session") }),
            "repo" => format!("repo={}", if s("repo").is_empty() { "(none)".into() } else { s("repo") }),
            "week" => week_of(e["t"].as_u64().unwrap_or(0)),
            _ => "all".into(),
        }
    };
    if !["", "arm", "session", "repo", "week"].contains(&by.as_str()) {
        eprintln!("--by is one of: arm, session, week, repo");
        std::process::exit(2);
    }

    // Re-queries need each session's events in order.
    let mut by_session: HashMap<String, Vec<&Value>> = HashMap::new();
    for e in &events {
        by_session.entry(e["session"].as_str().unwrap_or("").to_string()).or_default().push(e);
    }
    let mut requeried: HashSet<String> = HashSet::new();
    for evs in by_session.values_mut() {
        evs.sort_by_key(|e| e["t"].as_u64().unwrap_or(0));
        for w in evs.windows(2) {
            if w[0]["cmd"] == "recall"
                && w[1]["cmd"] == "recall"
                && w[1]["t"].as_u64().unwrap_or(0).saturating_sub(w[0]["t"].as_u64().unwrap_or(0)) <= REQUERY_SECS
            {
                if let Some(r) = w[0]["recall"].as_str() {
                    requeried.insert(r.to_string());
                }
            }
        }
    }

    // Which printed hits of each recall came from outside its scopes, for rating them apart.
    let away_of: HashMap<String, HashSet<String>> = events
        .iter()
        .filter(|e| e["cmd"] == "recall")
        .filter_map(|e| {
            let ids: HashSet<String> = e["elsewhere"].as_array()?.iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
            Some((e["recall"].as_str()?.to_string(), ids))
        })
        .filter(|(_, ids)| !ids.is_empty())
        .collect();
    // Which printed hits keywords lifted into the list (embeddings alone would have left them out),
    // keyed by recall; a recall ranked with keywords maps to a (possibly empty) set.
    let lifted_of: HashMap<String, HashSet<String>> = events
        .iter()
        .filter(|e| e["cmd"] == "recall" && e["keyword"].as_f64().unwrap_or(0.0) > 0.0)
        .filter_map(|e| {
            let ids: HashSet<String> = e["lifted"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect();
            Some((e["recall"].as_str()?.to_string(), ids))
        })
        .collect();

    let mut groups: BTreeMap<String, Group> = BTreeMap::new();
    for e in &events {
        let g = groups.entry(key(e)).or_default();
        let sess = e["session"].as_str().unwrap_or("");
        if !sess.is_empty() {
            g.sessions.insert(sess.to_string());
        }
        let at = e["at"].as_str().map(|s| s[..10.min(s.len())].to_string());
        if g.first.is_none() {
            g.first = at.clone();
        }
        g.last = at;
        let recall = e["recall"].as_str().unwrap_or("").to_string();
        if e["via"] == "viewer" || e["cmd"] == "view" {
            match e["cmd"].as_str().unwrap_or("") {
                "view" => g.viewer[0] += 1,
                "recall" => g.viewer[1] += 1,
                "remember" => {
                    g.viewer[2] += 1;
                    if e["edge"].is_string() {
                        g.viewer[3] += 1;
                    }
                }
                "rate" => g.viewer[4] += 1,
                "ask" => g.viewer[5] += 1,
                "signin" if e["ok"] == true => g.viewer[6] += 1,
                _ => {}
            }
        }
        g.unnamed += usize::from(e["refused"] == "no_session");
        if e["via"] == "mcp" || e["via"] == crate::route::LOCAL {
            let i = ["recall", "expand", "ask", "remember", "rate", "mcp", "signin"].iter().position(|c| e["cmd"] == *c);
            // `mcp` is a call turned away before it reached a tool, `signin` only counts when it worked
            if let Some(i) = i.filter(|i| *i != 6 || e["ok"] == true) {
                g.mcp[i] += 1;
            }
        }
        for (model, t) in e["tokens"].as_object().into_iter().flatten() {
            let sum = g.tokens.entry((e["cmd"].as_str().unwrap_or("").into(), model.clone())).or_default();
            *sum = [0, 1].map(|i| sum[i] + t[i].as_u64().unwrap_or(0));
        }
        g.busy += usize::from(e["busy"] == true);
        g.again += usize::from(e["again"] == true);
        g.alike[0] += usize::from(e["cmd"] == "remember" && e["alike"].as_array().is_some_and(|a| !a.is_empty()) && e["id"].is_string());
        g.alike[1] += usize::from(e["again"] == true && e["supersedes"] == true);
        g.by_words += usize::from(e["cmd"] == "recall" && e["mode"] == "lexical" && e["via"] == "mcp");
        g.ask_user += usize::from(e["ask_user"].as_u64().unwrap_or(0) > 0);
        if let Some(why) = e["no_vector"].as_str() {
            *g.no_vector.entry(why.to_string()).or_default() += 1;
        }
        match e["cmd"].as_str().unwrap_or("") {
            "embed" => {
                g.embedded += e["embedded"].as_u64().unwrap_or(0);
                g.embed_ms += e["ms"].as_u64().unwrap_or(0);
                g.embed_failed += usize::from(e["failed"] == true);
            }
            "claude_signin" => {
                g.claude_signins[0] += 1;
                g.claude_signins[1] += usize::from(e["ok"] == false);
            }
            // A hosted save: `accept` is the call, `remember` below what became of it.
            "accept" => {
                g.accepted += usize::from(e["stored"] == "yes");
                g.not_accepted += usize::from(e["stored"] == "no" || e["stored"] == "unknown");
                g.late += usize::from(e["state"] == "checking");
                g.agent_saves += usize::from(e["named"].is_boolean());
                g.named += usize::from(e["named"] == true);
                g.chats += usize::from(e["named_by"] == "chat");
            }
            "job_failed" => g.jobs_failed += 1,
            "link" => {
                g.linked_jobs += 1;
                g.link_edges += e["edges"].as_u64().unwrap_or(0) as usize;
            }
            "cleanup" => {
                g.cleanups[0] += 1;
                g.cleanups[1] += usize::from(e["ok"] == false);
                for (i, k) in ["swept", "pairs", "stale", "bridges", "rechecked", "split"].iter().enumerate() {
                    g.cleaned[i] += e[*k].as_u64().unwrap_or(0) as usize;
                }
                g.clashes += e["clashes"].as_u64().unwrap_or(0) as usize;
                g.unswept = e["left"].as_u64().or(g.unswept);
            }
            // Not a new memory: a try that will be made again, or an old one checked late.
            "remember" if e["retry"] == true || e["recheck"] == true => {}
            "sleep" => {
                g.sleeps += 1;
                g.awake += e["up"].as_u64().unwrap_or(0);
            }
            // Turned away, or already on file: not a recall that found nothing, nor a memory written.
            "recall" | "remember" if e["busy"] == true => {}
            "remember" if e["again"] == true => {}
            "recall" => {
                g.recalls += 1;
                g.recall_ms.push(e["ms"].as_u64().unwrap_or(0));
                g.vector_ms.extend(e["vector_ms"].as_u64());
                g.store_ms.extend(e["store_ms"].as_u64());
                if e["hits"].as_array().map(|a| a.is_empty()).unwrap_or(true) {
                    g.zero += 1;
                }
                if e["mode"] == "lexical" {
                    g.lexical += 1;
                }
                if requeried.contains(&recall) {
                    g.requery += 1;
                }
                if e["asked"] == true {
                    g.asked += 1;
                }
                if e["floor"].as_f64().unwrap_or(0.0) > 0.0 {
                    g.floor_on += 1;
                    let empty = e["hits"].as_array().map(|a| a.is_empty()).unwrap_or(true);
                    if empty && e["below"].is_number() {
                        g.floor_empty += 1;
                    }
                    g.floored += e["floored"].as_u64().unwrap_or(0) as usize;
                    g.worded += e["worded"].as_array().is_some_and(|a| !a.is_empty()) as usize;
                }
                g.contested += usize::from(e["contested"].as_u64().unwrap_or(0) > 0);
                let away = e["elsewhere"].as_array().map(|a| a.len()).unwrap_or(0);
                if away > 0 {
                    g.away_recalls += 1;
                    g.away_shown += away;
                }
                if e["keyword"].as_f64().unwrap_or(0.0) > 0.0 {
                    g.kw_on += 1;
                    let lifted = e["lifted"].as_array().map(|a| a.len()).unwrap_or(0);
                    if lifted > 0 {
                        g.lifted_recalls += 1;
                        g.lifted_shown += lifted;
                    }
                }
            }
            "expand" => {
                g.expands += 1;
                match e["from"].as_str().unwrap_or("cold") {
                    "hit" => {
                        g.from_hit += 1;
                        g.rank_sum += e["rank"].as_u64().unwrap_or(0) as usize;
                    }
                    "neighbor" => g.from_neighbor += 1,
                    _ => g.cold += 1,
                }
                g.max_depth = g.max_depth.max(e["depth"].as_u64().unwrap_or(1));
                if !recall.is_empty() {
                    g.expanded_recalls.insert(recall);
                }
            }
            "rate" => {
                let away = away_of.get(&recall);
                let lifted = lifted_of.get(&recall);
                g.rated.insert(recall.clone());
                for l in e["labels"].as_array().into_iter().flatten() {
                    let label = l["label"].as_str().unwrap_or("");
                    let id = l["id"].as_str().unwrap_or("");
                    let good = (label == "used" || label == "relevant") as usize;
                    *g.labels.entry(label.to_string()).or_default() += 1;
                    if away.is_some_and(|a| a.contains(id)) {
                        g.away_labels[1] += 1;
                        g.away_labels[0] += good;
                    } else if let Some(lifted) = lifted {
                        let bucket = if lifted.contains(id) { &mut g.lifted_labels } else { &mut g.cos_labels };
                        bucket[1] += 1;
                        bucket[0] += good;
                    }
                }
                g.to_settle.extend(ids(&e["settle"]));
                if let Some(v) = e["verdict"].as_str() {
                    *g.verdicts.entry(v.to_string()).or_default() += 1;
                }
            }
            "remember" => {
                g.remembers += 1;
                g.kept += usize::from(e["kept"].as_u64().unwrap_or(0) > 0);
                g.both_hold += usize::from(e["both_hold"].as_u64().unwrap_or(0) > 0);
                let done: Vec<String> = ids(&e["replaced"]).filter(|x| g.to_settle.contains(x)).collect();
                g.put_right.extend(done);
                match e["prejudge"].as_str().unwrap_or("") {
                    "rejected" => g.rejected += 1,
                    "unavailable" => g.unavailable += 1,
                    _ => {}
                }
            }
            "ask" => g.asks += 1,
            "forget" => {
                g.forgets += 1;
                g.restored += e["restored"].as_u64().unwrap_or(0) as usize;
            }
            "shared_name" => *g.shared_names.entry(e["on"].as_str().unwrap_or("?").to_string()).or_default() += 1,
            "resolve" if e["id"].is_string() && e["settled"] != true => {
                *g.resolved.entry(e["outcome"].as_str().unwrap_or("?").to_string()).or_default() += 1;
            }
            "hook" => {
                if e["event"] == "SessionStart" {
                    g.starts += 1;
                }
                if e["event"] == "Stop" {
                    g.turns += 1;
                }
                for f in e["fired"].as_array().into_iter().flatten() {
                    *g.fired.entry(f.as_str().unwrap_or("").to_string()).or_default() += 1;
                }
                if e["held"] == true {
                    g.held += 1;
                }
                g.leads_filed += e["leads"].as_array().map(|a| a.len()).unwrap_or(0);
                g.leads_asked += e["asked"].as_array().map(|a| a.len()).unwrap_or(0);
            }
            _ => {}
        }
    }

    for (name, mut g) in groups {
        println!(
            "{name}  ({} session(s), {} → {})",
            g.sessions.len(),
            g.first.as_deref().unwrap_or("?"),
            g.last.as_deref().unwrap_or("?")
        );
        let (p50, p90) = (quantile(&mut g.recall_ms, 0.5), quantile(&mut g.recall_ms, 0.9));
        println!(
            "  recall    {} · p50 {p50}ms p90 {p90}ms · zero-hit {} · lexical {} · re-query {}",
            g.recalls,
            pct(g.zero, g.recalls),
            pct(g.lexical, g.recalls),
            pct(g.requery, g.recalls)
        );
        if !g.store_ms.is_empty() {
            println!(
                "  waiting   for the query's vector p50 {}ms p90 {}ms · for the store p50 {}ms p90 {}ms",
                quantile(&mut g.vector_ms, 0.5),
                quantile(&mut g.vector_ms, 0.9),
                quantile(&mut g.store_ms, 0.5),
                quantile(&mut g.store_ms, 0.9)
            );
        }
        let mean_rank = if g.from_hit == 0 { "–".into() } else { format!("{:.1}", g.rank_sum as f64 / g.from_hit as f64) };
        println!(
            "  drill     expanded after recall {} · {} expand(s): {} from a hit, {} deeper, {} cold · mean hit rank {mean_rank} · max depth {}",
            pct(g.expanded_recalls.len(), g.recalls),
            g.expands,
            g.from_hit,
            g.from_neighbor,
            g.cold,
            g.max_depth
        );
        let labeled: usize = g.labels.values().sum();
        let good = g.labels.get("used").copied().unwrap_or(0) + g.labels.get("relevant").copied().unwrap_or(0);
        let bad = g.labels.get("stale").copied().unwrap_or(0) + g.labels.get("wrong").copied().unwrap_or(0);
        let v = |k: &str| g.verdicts.get(k).copied().unwrap_or(0);
        println!(
            "  rated     {} of {} asked · precision {} (used {}) · stale/wrong {bad} · answered {} partial {} missed {}",
            g.rated.len(),
            g.asked,
            if labeled == 0 { "–".into() } else { format!("{:.2}", good as f64 / labeled as f64) },
            pct(g.labels.get("used").copied().unwrap_or(0), labeled),
            v("answered"),
            v("partial"),
            v("missed")
        );
        if g.floor_on > 0 || g.away_recalls > 0 {
            let rated_away = if g.away_labels[1] == 0 { "–".into() } else { format!("{} of {} rated used/relevant", g.away_labels[0], g.away_labels[1]) };
            println!(
                "  floor     nothing on file {} · {} hit(s) left out under it · {} recall(s) kept on their words · from elsewhere: {} recall(s), {} hit(s), {rated_away}",
                pct(g.floor_empty, g.floor_on),
                g.floored,
                g.worded,
                g.away_recalls,
                g.away_shown
            );
        }
        if g.kw_on > 0 {
            let rated = |l: [usize; 2]| if l[1] == 0 { "–".to_string() } else { format!("{:.2} ({} of {})", l[0] as f64 / l[1] as f64, l[0], l[1]) };
            println!(
                "  keywords  lifted hits into {} of recalls ({} hit(s)) · precision of lifted {} · of the rest {}",
                pct(g.lifted_recalls, g.kw_on),
                g.lifted_shown,
                rated(g.lifted_labels),
                rated(g.cos_labels)
            );
        }
        println!(
            "  remember  {} · prejudge rejected {} · unavailable {} · told of a near copy {}, sent again to replace one {}",
            g.remembers,
            pct(g.rejected, g.remembers),
            pct(g.unavailable, g.remembers),
            g.alike[0],
            g.alike[1]
        );
        if g.starts + g.fired.len() > 0 {
            let fired: Vec<String> = g.fired.iter().map(|(k, n)| format!("{k} {n}")).collect();
            println!(
                "  hooks     {} session start(s) · {} turn end(s) · fired: {} · held back (off arm) {}",
                g.starts,
                g.turns,
                if fired.is_empty() { "none".into() } else { fired.join(", ") },
                g.held
            );
        }
        if g.leads_filed + g.leads_asked > 0 || !g.resolved.is_empty() {
            let n = |k: &str| g.resolved.get(k).copied().unwrap_or(0);
            println!(
                "  plan      {} lead(s) filed · {} closing(s) asked what came of it · resolved {} (dead end {}, confirmed {}, dropped {})",
                g.leads_filed,
                g.leads_asked,
                g.resolved.values().sum::<usize>(),
                n("dead_end"),
                n("confirmed"),
                n("dropped")
            );
        }
        if g.viewer.iter().any(|n| *n > 0) {
            let v = g.viewer;
            println!("  viewer    {} page reads · {} recalls · {} asks · {} memories written ({} with an edge) · {} ratings · {} sign-ins", v[0], v[1], v[5], v[2], v[3], v[4], v[6]);
        }
        if g.mcp.iter().any(|n| *n > 0) {
            let m = g.mcp;
            println!("  mcp       {} recalls · {} expands · {} asks · {} memories written · {} ratings · {} refused · {} sign-ins", m[0], m[1], m[2], m[3], m[4], m[5], m[6]);
        }
        if g.sleeps > 0 {
            println!("  server    slept {} times · {:.1} hours awake before that", g.sleeps, g.awake as f64 / 3600.0);
        }
        if g.busy + g.embed_failed > 0 || g.embedded > 0 {
            println!(
                "  load      {} call(s) turned away busy · {} repeated save(s) · {} recall(s) by words only · {} memories embedded afterwards in {:.0}s · model failed {} times",
                g.busy, g.again, g.by_words, g.embedded, g.embed_ms as f64 / 1000.0, g.embed_failed
            );
        }
        if g.accepted + g.not_accepted > 0 {
            println!(
                "  saves     {} stored first · {} not stored · {} answered before the check was done · {} linked with {} edge(s) · {} job tries failed",
                g.accepted, g.not_accepted, g.late, g.linked_jobs, g.link_edges, g.jobs_failed
            );
        }
        if g.cleanups[0] > 0 {
            let c = g.cleaned;
            println!(
                "  clean-up  {} run(s), {} stopped early · {} memories looked at · {} pairs judged, {} stale · {} connections · {} checked late, {} split",
                g.cleanups[0], g.cleanups[1], c[0], c[1], c[2], c[3], c[4], c[5]
            );
        }
        if let Some(n) = g.unswept {
            println!("            {n} memories left to look at after the last one");
        }
        if !g.tokens.is_empty() {
            let used: Vec<String> = g.tokens.iter().map(|((cmd, model), [i, o])| format!("{cmd} {model} {:.1}k in, {:.1}k out", *i as f64 / 1000.0, *o as f64 / 1000.0)).collect();
            println!("  tokens    {}", used.join(" · "));
        }
        if !g.no_vector.is_empty() {
            let why: Vec<String> = g.no_vector.iter().map(|(w, n)| format!("{w} {n}")).collect();
            println!("  embedder  {} recall(s) without the embedding model: {}", g.no_vector.values().sum::<usize>(), why.join(", "));
        }
        if g.claude_signins[0] > 0 {
            println!("  claude    signed in as the Fly machine at {} starts · {} failed", g.claude_signins[0] - g.claude_signins[1], g.claude_signins[1]);
        }
        if !g.shared_names.is_empty() {
            let on: Vec<String> = g.shared_names.iter().map(|(k, n)| format!("{k} {n}")).collect();
            println!("  names     {} ref(s) named several memories and were sent back for an id: {}", g.shared_names.values().sum::<usize>(), on.join(", "));
        }
        if g.agent_saves + g.unnamed > 0 {
            println!("  savers    {} of {} agent saves named their conversation ({} a chat) · {} sent back for not naming it", g.named, g.agent_saves, g.chats, g.unnamed);
        }
        if g.contested > 0 {
            println!("  contested {} recall(s) showed a memory that another one contradicts", g.contested);
        }
        if g.to_settle.len() + g.both_hold > 0 {
            println!("  settling  {} memories rated no longer true were handed back, {} replaced since · {} contradiction(s) settled as both holding", g.to_settle.len(), g.put_right.len(), g.both_hold);
        }
        if g.ask_user + g.kept + g.clashes > 0 {
            println!("  ask user  {} read(s) showed a conflict with a decision of the user's · {} save(s) didn't get to overrule one · {} found by the clean-up", g.ask_user, g.kept, g.clashes);
        }
        println!("  other     ask {} · forget {} ({} memories held again)\n", g.asks, g.forgets, g.restored);
    }
    if by == "arm" {
        if let Some(text) = surface_report(&surface_sessions(&events)) {
            println!("{text}\n");
        }
    }
    if ghosts > 0 {
        println!("left out {ghosts} start-only session(s) outside any repo: endoxa's own `claude -p` model calls, logged before hooks learned to skip them");
    }
    println!("log: {}  (local only)", log_place(&dir));
}

/// How many sessions the surface test needs before it is read (docs/design/surface-test.md).
const SURFACE_SESSIONS: usize = 110;

/// One session of the surface test.
#[derive(Default)]
struct Surfaced {
    arm: String,
    /// Its first SessionStart was a plain start: a fork or a resumed session brings a history along.
    new: bool,
    seen: bool,
    worked: bool,
    recalls: usize,
    /// Hits rated used or relevant.
    useful: usize,
    /// Recalls rated with a verdict, and those of them that were answered.
    verdicts: [usize; 2],
    remembers: usize,
    expands: usize,
    /// Calls to memory, and those that took the other arm's route.
    calls: [usize; 2],
}

/// The sessions that began in the surface test, by id. The events are in the order they happened.
fn surface_sessions(events: &[Value]) -> BTreeMap<String, Surfaced> {
    let mut out: BTreeMap<String, Surfaced> = BTreeMap::new();
    for e in events {
        let id = e["session"].as_str().unwrap_or("");
        if id.is_empty() {
            continue;
        }
        let x = out.entry(id.to_string()).or_default();
        let cmd = e["cmd"].as_str().unwrap_or("");
        if cmd == "hook" && e["event"] == "SessionStart" && !x.seen {
            x.seen = true;
            x.arm = e["arm"].as_str().unwrap_or("").to_string();
            x.new = e["source"] == "startup";
        }
        x.worked |= e["worked"] == true;
        if !["recall", "expand", "ask", "remember", "rate"].contains(&cmd) {
            continue;
        }
        // Settling a lead has no tool, so its save is no choice of route.
        if e["resolves"] != true {
            x.calls[0] += 1;
            x.calls[1] += usize::from((e["via"] == crate::route::LOCAL) != (e["arm"] == "mcp"));
        }
        match cmd {
            "recall" => x.recalls += 1,
            "expand" => x.expands += 1,
            "remember" => x.remembers += usize::from(e["again"] != true && e["prejudge"] != "rejected"),
            "rate" => {
                x.useful += e["labels"].as_array().into_iter().flatten().filter(|l| l["label"] == "used" || l["label"] == "relevant").count();
                x.verdicts[0] += usize::from(e["verdict"].is_string());
                x.verdicts[1] += usize::from(e["verdict"] == "answered");
            }
            _ => {}
        }
    }
    out.retain(|_, x| x.arm == "cli" || x.arm == "mcp");
    out
}

/// Mean and variance of the mean.
fn mean_var(v: &[f64]) -> (f64, f64) {
    let n = v.len() as f64;
    let m = v.iter().sum::<f64>() / n;
    (m, v.iter().map(|x| (x - m).powi(2)).sum::<f64>() / (n - 1.0) / n)
}

/// The surface test: recalls per new working session, MCP tools against the command. It keeps its
/// result to itself until enough sessions are in, so that nobody stops it on a lucky week.
fn surface_report(all: &BTreeMap<String, Surfaced>) -> Option<String> {
    if all.is_empty() {
        return None;
    }
    let of = |arm: &str| all.values().filter(|x| x.new && x.worked && x.arm == arm).collect::<Vec<_>>();
    let (cli, mcp) = (of("cli"), of("mcp"));
    let n = cli.len() + mcp.len();
    let (calls, crossed) = all.values().fold((0, 0), |(a, b), x| (a + x.calls[0], b + x.calls[1]));
    let mut out = format!(
        "MCP or CLI  {n} of {SURFACE_SESSIONS} new working sessions ({} cli, {} mcp) · {} forked, resumed or without work left out · {crossed} of {calls} memory calls took the other route",
        cli.len(),
        mcp.len(),
        all.len() - n
    );
    if n < SURFACE_SESSIONS || cli.len() < 2 || mcp.len() < 2 {
        out.push_str("\n  the comparison shows once they are all in; don't judge from the totals above");
        return Some(out);
    }
    let per = |v: &[&Surfaced], f: fn(&Surfaced) -> usize| v.iter().map(|x| f(x)).sum::<usize>() as f64 / v.len() as f64;
    for (name, v) in [("cli", &cli), ("mcp", &mcp)] {
        let mut r: Vec<u64> = v.iter().map(|x| x.recalls as u64).collect();
        let verdicts = v.iter().fold([0, 0], |a, x| [a[0] + x.verdicts[0], a[1] + x.verdicts[1]]);
        out.push_str(&format!(
            "\n  {name}  recalls per session: median {}, mean {:.2} · none in {} · useful hits {:.2} · answered {} · saved {:.2} · expanded {:.2}",
            quantile(&mut r, 0.5),
            per(v, |x| x.recalls),
            pct(v.iter().filter(|x| x.recalls == 0).count(), v.len()),
            per(v, |x| x.useful),
            pct(verdicts[1], verdicts[0]),
            per(v, |x| x.remembers),
            per(v, |x| x.expands)
        ));
    }
    // On a log scale, so that one very busy session can't decide it. None counts as half a recall.
    let logs = |v: &[&Surfaced]| v.iter().map(|x| (x.recalls as f64).max(0.5).ln()).collect::<Vec<_>>();
    let ((a, va), (b, vb)) = (mean_var(&logs(&cli)), mean_var(&logs(&mcp)));
    let half = 1.96 * (va + vb).sqrt();
    let (ratio, low, high) = ((b - a).exp(), (b - a - half).exp(), (b - a + half).exp());
    let useful = per(&mcp, |x| x.useful) >= per(&cli, |x| x.useful);
    let verdict = if ratio >= 1.5 && low > 1.0 && useful {
        "MCP wins by the rule set beforehand"
    } else {
        "MCP doesn't reach the rule set beforehand, so the CLI stays"
    };
    out.push_str(&format!("\n  MCP sessions recall {ratio:.2} times as often (95% interval {low:.2} to {high:.2}), useful hits {} → {verdict}", if useful { "hold" } else { "drop" }));
    Some(out)
}

/// Before `MEM_CHILD`, every `claude -p` endoxa ran as a model call (prejudge, judge) fired the
/// plugin's SessionStart hook from its temp cwd, so the log holds one ghost session per call: a
/// lone SessionStart, no repo, nothing else. They are not sessions anyone worked in, and they
/// made up half of each A/B arm. Drop them (a real session opened outside a repo and closed
/// before its first turn carries no signal either) and return how many went.
fn drop_judge_ghosts(events: &mut Vec<Value>) -> usize {
    let mut only_start: HashMap<&str, bool> = HashMap::new();
    for e in events.iter() {
        let sess = e["session"].as_str().unwrap_or("");
        if sess.is_empty() {
            continue;
        }
        let ghost_line = e["cmd"] == "mcp_local" || e["cmd"] == "hook" && e["event"] == "SessionStart" && e["repo"].as_str().unwrap_or("").is_empty();
        let v = only_start.entry(sess).or_insert(true);
        *v &= ghost_line;
    }
    let ghosts: HashSet<String> = only_start.into_iter().filter(|(_, g)| *g).map(|(s, _)| s.to_string()).collect();
    if !ghosts.is_empty() {
        events.retain(|e| !ghosts.contains(e["session"].as_str().unwrap_or("")));
    }
    ghosts.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arm_is_stable_and_splits_sessions() {
        std::env::remove_var("MEM_ARM");
        assert_eq!(arm_for("s1", ""), "");
        assert_eq!(arm_for("", "hooks"), "");
        let a = arm_for("s1", "hooks");
        assert_eq!(a, arm_for("s1", "hooks"));
        let arms: HashSet<String> = (0..40).map(|i| arm_for(&format!("s{i}"), "hooks")).collect();
        assert_eq!(arms, ["on", "off"].iter().map(|s| s.to_string()).collect());
    }

    #[test]
    fn the_surface_test_has_its_own_arms() {
        std::env::remove_var("MEM_ARM");
        let arms: HashSet<String> = (0..40).map(|i| arm_for(&format!("s{i}"), "surface")).collect();
        assert_eq!(arms, ["mcp", "cli"].iter().map(|s| s.to_string()).collect());
    }

    /// `n` sessions an arm; `recalls` says how often each arm's sessions recalled.
    fn surface_log(n: usize, recalls: impl Fn(&str, usize) -> usize, useful: impl Fn(&str) -> &'static str) -> Vec<Value> {
        let mut out = Vec::new();
        for arm in ["cli", "mcp"] {
            for i in 0..n {
                let ev = |v: Value| {
                    let mut v = v;
                    v["session"] = json!(format!("{arm}{i}"));
                    v["arm"] = json!(arm);
                    if arm == "mcp" && v["cmd"] != "hook" {
                        v["via"] = json!("mcp-local");
                    }
                    v
                };
                out.push(ev(json!({"cmd": "hook", "event": "SessionStart", "source": "startup"})));
                for _ in 0..recalls(arm, i) {
                    out.push(ev(json!({"cmd": "recall"})));
                    out.push(ev(json!({"cmd": "rate", "labels": [{"label": useful(arm)}], "verdict": "answered"})));
                }
                out.push(ev(json!({"cmd": "hook", "event": "Stop", "worked": true})));
            }
        }
        out
    }

    #[test]
    fn the_surface_test_is_read_only_when_complete_and_by_its_rule() {
        let read = |log: &[Value]| surface_report(&surface_sessions(log)).unwrap();
        let more = |arm: &str, i: usize| if arm == "mcp" { 4 + i % 5 } else { 2 + i % 3 };
        let early = read(&surface_log(20, more, |_| "used"));
        assert!(early.contains("40 of 110") && !early.contains("times as often"), "{early}");
        let won = read(&surface_log(55, more, |_| "used"));
        assert!(won.contains("MCP wins"), "{won}");
        let noise = read(&surface_log(55, more, |arm| if arm == "mcp" { "irrelevant" } else { "used" }));
        assert!(noise.contains("useful hits drop") && noise.contains("the CLI stays"), "{noise}");
        let same = read(&surface_log(55, |_, i| i % 6, |_| "used"));
        assert!(same.contains("1.00 times") && same.contains("the CLI stays"), "{same}");
        assert!(surface_report(&surface_sessions(&[json!({"cmd": "hook", "event": "SessionStart", "session": "a", "arm": "on"})])).is_none());
    }

    #[test]
    fn forks_idle_sessions_and_the_other_route_are_told_apart() {
        let mut log = surface_log(1, |_, _| 1, |_| "used");
        for (id, source, worked) in [("fork", "fork", true), ("idle", "startup", false)] {
            log.push(json!({"cmd": "hook", "event": "SessionStart", "source": source, "session": id, "arm": "mcp"}));
            log.push(json!({"cmd": "hook", "event": "Stop", "worked": worked, "session": id, "arm": "mcp"}));
        }
        log.push(json!({"cmd": "recall", "session": "mcp0", "arm": "mcp"})); // `mem recall` though it has the tools
        log.push(json!({"cmd": "remember", "resolves": true, "session": "mcp0", "arm": "mcp"})); // `mem plan resolve`
        let text = surface_report(&surface_sessions(&log)).unwrap();
        assert!(text.contains("2 of 110") && text.contains("2 forked, resumed or without work") && text.contains("1 of 5 memory calls"), "{text}");
    }

    #[test]
    fn weeks_start_on_monday() {
        // 2026-12-16 is a Wednesday
        let wed = days_from_civil(2026, 12, 16) as u64 * 86_400 + 3600;
        assert_eq!(week_of(wed), "week of 2026-12-14");
        let mon = days_from_civil(2026, 12, 14) as u64 * 86_400;
        assert_eq!(week_of(mon), "week of 2026-12-14");
    }

    fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
        let y = if m <= 2 { y - 1 } else { y };
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }

    #[test]
    fn recall_ids_are_recognized() {
        assert!(is_recall_id("r1a2b3c"));
        assert!(!is_recall_id("1:used"));
        assert!(!is_recall_id("rabbits"));
    }
}
