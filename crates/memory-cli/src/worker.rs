//! Lazy background work — daemon-less opportunistic consolidation
//! (docs/design/lazy-background-work.md).
//!
//! No server, no cron, no install step: each `mem` WRITE (remember / promote / onboard --commit)
//! counts toward a cheap due-check; when the threshold trips, the CLI re-execs itself as a
//! detached hidden `mem __worker` that runs the due sleep-stage passes — `consolidate` every time,
//! `dream` at a much longer cadence — without blocking the command the user actually ran. The next
//! foreground read (`recall`/`ask`) surfaces a one-line "what the background did". `git gc --auto`
//! is the prior art: check a cheap threshold, fork if due, lock so runs never pile up.
//!
//! State, lock, and log are sidecars in `$MEMORY_DIR` and are DISPOSABLE runtime state, not L0 —
//! "the layout is never the storage."

use serde::Deserialize;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Workers this process started that haven't finished.
static RUNNING: AtomicUsize = AtomicUsize::new(0);

/// While this file is in the store, nothing is added to it: it is being moved.
pub const PAUSED: &str = ".paused";
const STATE_FILE: &str = ".worker-state.json";
const STATE_LOCK_FILE: &str = ".worker-state.lock";
const LOCK_FILE: &str = ".worker.lock";
const LOG_FILE: &str = ".worker.log";
const METRICS_FILE: &str = ".worker-metrics.jsonl";

/// Rotate `.worker.log` once it grows past this (one old generation kept).
const LOG_ROTATE_BYTES: u64 = 1_000_000;

/// A lock this old is presumed abandoned regardless of its pid (guards against pid reuse making a
/// long-dead holder look alive). Generous: a real pass is minutes, not hours.
const STALE_LOCK_SECS: u64 = 6 * 3600;

/// How many pairs a background dream probes (deliberately smaller than `mem dream`'s default 8 —
/// opportunistic passes stay cheap; the deliberate command is for going deep).
const DREAM_LIMIT: usize = 4;

// --- settings (a `[worker]` section in agentic-memory/config.toml) ----------------------

/// Knobs for the lazy worker. Work-based trigger is primary (never run on an unchanged store);
/// the time bounds are the throttle floor and the safety ceiling. `MEM_NO_BG` (env, any value)
/// and `worker.enabled=false` both switch the whole tier off.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct WorkerSettings {
    /// Master switch; set false in CI or for a quiet store.
    pub enabled: bool,
    /// Kick a consolidate once this many writes have accumulated ...
    pub consolidate_after_writes: u64,
    /// ... but never more often than this (minutes).
    pub min_interval_mins: u64,
    /// With ANY write pending, run at least this often (minutes) even below the write threshold.
    pub max_interval_mins: u64,
    /// Dream piggybacks on a due consolidate at most this often (minutes). Default: weekly.
    pub dream_interval_mins: u64,
    /// Sweep (V8 staleness pass) piggybacks on a due consolidate at most this often (minutes).
    /// Default: daily — its due-check is nearly free (scan watermark + verdict ledger), and the
    /// judging is API-side via the provider seam, so there's no GPU contention with dream.
    pub sweep_interval_mins: u64,
    /// Pairs judged per background sweep (≈2 chat calls each). The CLI's `mem sweep` covers
    /// bigger backlogs deliberately.
    pub sweep_limit: u64,
    /// Hard cap on beliefs consolidated per background pass (bounds LLM calls — a big onboard
    /// import must not trigger a marathon). The tail beyond the cap is NOT revisited by later
    /// passes (selection is newest-first, no cursor); the run summary surfaces the
    /// `mem consolidate --limit N` that covers it.
    pub max_targets: u64,
    /// Promote a branch's beliefs into repo canon once the branch merges (checked in the repo
    /// you're using `mem` in). Off = only manual `mem promote`.
    pub auto_promote: bool,
    /// How often (minutes) a repo is checked for newly merged branches.
    pub promote_interval_mins: u64,
}

impl Default for WorkerSettings {
    fn default() -> Self {
        WorkerSettings {
            enabled: true,
            consolidate_after_writes: 5,
            min_interval_mins: 10,
            max_interval_mins: 24 * 60,
            dream_interval_mins: 7 * 24 * 60,
            sweep_interval_mins: 24 * 60,
            sweep_limit: 10,
            max_targets: 12,
            auto_promote: true,
            promote_interval_mins: 30,
        }
    }
}

fn worker_allowed(w: &WorkerSettings) -> bool {
    w.enabled && std::env::var_os("MEM_NO_BG").is_none()
}

// --- state (one JSON line, epoch-seconds; atomic replace) -------------------------------

#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkerState {
    /// Epoch secs of the last COMPLETED worker run (0 = never). A killed run doesn't update it,
    /// so it re-triggers — safe by construction (append-only L0 + idempotent edge commits).
    pub last_run: u64,
    /// Epoch secs of the last completed dream visit (its cadence is much longer).
    pub last_dream: u64,
    /// Epoch secs of the last completed background sweep visit (0 on pre-sweep state files —
    /// the first worker pass after upgrading sweeps once, bounded by `sweep_limit`).
    pub last_sweep: u64,
    /// Number of passes that actually did work (background or foreground). The first-ever
    /// throttle bypass keys on THIS (`runs == 0`), not on `summary_at` — a lock-skip writes a
    /// summary without running a pass, and a foreground `--fg` pass runs without one (review
    /// findings: bypass cleared spuriously / surviving a completed pass).
    pub runs: u64,
    /// Store writes since `last_run` — the work signal the due-check reads.
    pub writes_since: u64,
    /// One line describing what the last run did (what `recall` surfaces).
    pub last_summary: String,
    /// When `last_summary` was written / last shown — surfacing shows each summary exactly once.
    pub summary_at: u64,
    pub surfaced_at: u64,
}

/// Load state for MODIFICATION: when the file does not exist yet, the interval anchors start
/// at `now` — so no matter WHICH writer creates the file first (a remember, a foreground
/// consolidate, a lock-skip note), a brand-new store never looks "overdue since epoch 0" to the
/// max-interval / dream / sweep cadences. Review finding: `finish_foreground_pass` could create
/// the file with zeroed anchors and re-open the surprise-first-fork hole through a side door.
pub fn load_state_for_update(dir: &Path) -> WorkerState {
    let existed = memory_store::side(dir).read(STATE_FILE).is_ok_and(|t| t.is_some());
    let mut s = load_state(dir);
    if !existed {
        let now = epoch_now();
        s.last_run = now;
        s.last_dream = now;
        s.last_sweep = now;
    }
    s
}

pub fn load_state(dir: &Path) -> WorkerState {
    let Ok(Some(text)) = memory_store::side(dir).read(STATE_FILE) else {
        return WorkerState::default();
    };
    WorkerState {
        last_run: jget_u64(&text, "\"last_run\":").unwrap_or(0),
        last_dream: jget_u64(&text, "\"last_dream\":").unwrap_or(0),
        last_sweep: jget_u64(&text, "\"last_sweep\":").unwrap_or(0),
        runs: jget_u64(&text, "\"runs\":").unwrap_or(0),
        writes_since: jget_u64(&text, "\"writes_since\":").unwrap_or(0),
        last_summary: crate::jget(&text, "\"last_summary\":\"").unwrap_or_default(),
        summary_at: jget_u64(&text, "\"summary_at\":").unwrap_or(0),
        surfaced_at: jget_u64(&text, "\"surfaced_at\":").unwrap_or(0),
    }
}

/// Atomic replace (write tmp, rename) so a concurrent reader never sees a torn file. Every
/// read-modify-write of the state goes through `lock_state` — the whole line is rewritten, so a
/// lost update would lose more than a counter blip (a run's summary, the `last_run` anchor).
pub fn save_state(dir: &Path, s: &WorkerState) {
    let json = format!(
        "{{\"last_run\":{},\"last_dream\":{},\"last_sweep\":{},\"runs\":{},\"writes_since\":{},\"summary_at\":{},\"surfaced_at\":{},\"last_summary\":\"{}\"}}\n",
        s.last_run, s.last_dream, s.last_sweep, s.runs, s.writes_since, s.summary_at, s.surfaced_at, sanitize(&s.last_summary)
    );
    let _ = memory_store::side(dir).write(STATE_FILE, &json);
}

/// Keep the summary safe inside our one-line hand-rolled JSON (same discipline as the novelty
/// ledger): no quotes, backslashes, or newlines survive.
fn sanitize(s: &str) -> String {
    s.replace('\\', " ").replace('"', "'").replace('\n', " ").replace('\r', " ")
}

/// Read a bare (unquoted) u64 after `marker`. `crate::jget_num` is f32 — not enough mantissa for
/// epoch seconds, so timestamps get their own exact parser.
fn jget_u64(line: &str, marker: &str) -> Option<u64> {
    let start = line.find(marker)? + marker.len();
    let rest = &line[start..];
    let end = rest.find([',', '}']).unwrap_or(rest.len());
    rest[..end].trim().parse().ok()
}

fn epoch_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Serializes state-file read-modify-writes across foreground commands AND the worker (the
/// `WorkerLock` below only serializes workers). Held for microseconds; a contender spins briefly,
/// steals an abandoned lock (≥10 s old — three orders of magnitude past a real hold), and after
/// ~250 ms proceeds UNLOCKED rather than ever hanging a foreground `mem` — a rare lost update
/// beats a blocked prompt.
struct StateLock {
    path: PathBuf,
}

fn lock_state(dir: &Path) -> Option<StateLock> {
    let path = dir.join(STATE_LOCK_FILE);
    for _ in 0..50 {
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Some(StateLock { path }),
            Err(_) => {
                let abandoned = std::fs::metadata(&path)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .map(|t| match t.elapsed() {
                        Ok(d) => d.as_secs() >= 10,
                        // future mtime (clock stepped back): a µs-hold lock can't legitimately be
                        // from the future — steal it rather than paying the spin for hours. A
                        // wrong steal only re-opens the accepted proceed-unlocked mode.
                        Err(_) => true,
                    })
                    .unwrap_or(false);
                if abandoned {
                    let _ = std::fs::remove_file(&path);
                } else {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
        }
    }
    None
}

impl Drop for StateLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

// --- due-check (cheap, deterministic, work-first) ---------------------------------------

/// Is a consolidate pass due? Work-based primary (threshold writes AND the min-interval throttle),
/// with a max-interval ceiling so a slow trickle of writes still consolidates eventually. Zero
/// pending writes → never due (an unchanged store needs no maintenance).
pub fn consolidate_due(s: &WorkerState, w: &WorkerSettings, now: u64) -> bool {
    if s.writes_since == 0 {
        return false;
    }
    let elapsed = now.saturating_sub(s.last_run);
    // First-ever pass (issue #7): a brand-new store initializes `last_run = now`, which made
    // `min_interval` suppress the WRITE-THRESHOLD clause too — five quick remembers on a fresh
    // store forked nothing, and with due-checks only running on writes the backlog just sat.
    // The throttle exists to space out REPEAT runs; before any pass has DONE WORK (`runs == 0` —
    // not `summary_at`, which a lock-skip sets without running) the threshold alone is enough.
    let first_ever = s.runs == 0;
    (s.writes_since >= w.consolidate_after_writes && (first_ever || elapsed >= w.min_interval_mins * 60))
        || elapsed >= w.max_interval_mins * 60
}

/// Does the last run have a summary the user hasn't seen yet?
fn unsurfaced(s: &WorkerState) -> bool {
    s.summary_at > s.surfaced_at && !s.last_summary.is_empty()
}

// --- metrics ledger (one JSONL line per pass — the measurement substrate) ---------------
//
// Every consolidate/dream pass, background OR foreground, appends what it did and what it cost:
// wall time and the LLM traffic delta (chat calls + wall, embed texts) from `memory-embed`'s
// process-local counters. Append-only sidecar, disposable, never parsed on any hot path —
// `mem worker` shows totals + the recent tail; deeper analysis is jq territory.

/// One completed pass, as persisted to `.worker-metrics.jsonl`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Metric {
    pub at: String,
    /// "consolidate" | "dream"
    pub job: String,
    /// "worker" (due-check kick) | "cli" (detached `mem consolidate`) | "cli-fg" (inline command)
    pub trigger: String,
    pub scopes: String,
    /// Pending-write backlog the pass saw when it started (0 for reads like a manual dream).
    pub pending: u64,
    pub targets: u64,
    pub new_edges: u64,
    pub review: u64,
    pub probes: u64,
    pub bridges: u64,
    /// The model that judged (empty when the pass doesn't judge).
    pub judge: String,
    pub chat_calls: u64,
    pub chat_errors: u64,
    pub chat_ms: u64,
    pub embed_texts: u64,
    pub duration_ms: u64,
    pub ok: bool,
    pub error: String,
}

/// Meter a pass: wall-clock + the LLM-counter delta between `start` and `finish`.
pub struct Meter {
    t0: std::time::Instant,
    c0: memory_embed::LlmCounters,
}

impl Meter {
    pub fn start() -> Meter {
        Meter { t0: std::time::Instant::now(), c0: memory_embed::counters() }
    }

    /// Fill the cost fields of `m` from this meter (leaves the what-happened fields alone).
    pub fn finish(self, m: &mut Metric) {
        let d = memory_embed::counters().delta(&self.c0);
        m.chat_calls = d.chat_calls;
        m.chat_errors = d.chat_errors;
        m.judge = match m.job.as_str() {
            "sweep" => std::env::var("SWEEP_MODEL").unwrap_or_else(|_| memory_embed::background_judge()),
            "consolidate" | "dream" => memory_embed::background_judge(),
            _ => String::new(),
        };
        m.chat_ms = d.chat_ms;
        m.embed_texts = d.embed_texts;
        m.duration_ms = self.t0.elapsed().as_millis() as u64;
        m.at = memory_core::iso_now();
    }
}

fn metric_json(m: &Metric) -> String {
    format!(
        "{{\"at\":\"{}\",\"job\":\"{}\",\"trigger\":\"{}\",\"scopes\":\"{}\",\"pending\":{},\"targets\":{},\"new_edges\":{},\"review\":{},\"probes\":{},\"bridges\":{},\"judge\":\"{}\",\"chat_calls\":{},\"chat_errors\":{},\"chat_ms\":{},\"embed_texts\":{},\"duration_ms\":{},\"ok\":{},\"error\":\"{}\"}}\n",
        sanitize(&m.at), sanitize(&m.job), sanitize(&m.trigger), sanitize(&m.scopes),
        m.pending, m.targets, m.new_edges, m.review, m.probes, m.bridges,
        sanitize(&m.judge), m.chat_calls, m.chat_errors, m.chat_ms, m.embed_texts, m.duration_ms, m.ok, sanitize(&m.error)
    )
}

fn parse_metric(line: &str) -> Option<Metric> {
    Some(Metric {
        at: crate::jget(line, "\"at\":\"")?,
        job: crate::jget(line, "\"job\":\"")?,
        trigger: crate::jget(line, "\"trigger\":\"").unwrap_or_default(),
        scopes: crate::jget(line, "\"scopes\":\"").unwrap_or_default(),
        pending: jget_u64(line, "\"pending\":").unwrap_or(0),
        targets: jget_u64(line, "\"targets\":").unwrap_or(0),
        new_edges: jget_u64(line, "\"new_edges\":").unwrap_or(0),
        review: jget_u64(line, "\"review\":").unwrap_or(0),
        probes: jget_u64(line, "\"probes\":").unwrap_or(0),
        bridges: jget_u64(line, "\"bridges\":").unwrap_or(0),
        judge: crate::jget(line, "\"judge\":\"").unwrap_or_default(),
        chat_calls: jget_u64(line, "\"chat_calls\":").unwrap_or(0),
        chat_errors: jget_u64(line, "\"chat_errors\":").unwrap_or(0),
        chat_ms: jget_u64(line, "\"chat_ms\":").unwrap_or(0),
        embed_texts: jget_u64(line, "\"embed_texts\":").unwrap_or(0),
        duration_ms: jget_u64(line, "\"duration_ms\":").unwrap_or(0),
        ok: line.contains("\"ok\":true"),
        error: crate::jget(line, "\"error\":\"").unwrap_or_default(),
    })
}

pub fn append_metric(dir: &Path, m: &Metric) {
    let _ = memory_store::side(dir).append(METRICS_FILE, &metric_json(m));
}

fn load_metrics(dir: &Path) -> Vec<Metric> {
    memory_store::side(dir)
        .lines(METRICS_FILE)
        .map(|text| text.lines().filter_map(parse_metric).collect())
        .unwrap_or_default()
}

/// Human duration for metric readouts (ms-resolution jobs, coarse display).
fn dur(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 120_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{}m{}s", ms / 60_000, (ms % 60_000) / 1000)
    }
}

/// The `mem worker` metrics block: lifetime totals per job + the most recent passes. Empty
/// string when nothing has been recorded yet.
fn metrics_block(dir: &Path, recent: usize) -> String {
    let all = load_metrics(dir);
    if all.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    let totals = |job: &str| {
        let runs: Vec<&Metric> = all.iter().filter(|m| m.job == job).collect();
        if runs.is_empty() {
            return None;
        }
        let failed = runs.iter().filter(|m| !m.ok).count();
        let wall: u64 = runs.iter().map(|m| m.duration_ms).sum();
        let chat: u64 = runs.iter().map(|m| m.chat_calls).sum();
        let edges: u64 = runs.iter().map(|m| m.new_edges + m.bridges).sum();
        let fail_note = if failed > 0 { format!(", {failed} failed") } else { String::new() };
        Some(format!("{job} ×{} (Σ {} wall, {chat} chat, {edges} edge(s){fail_note})", runs.len(), dur(wall)))
    };
    let parts: Vec<String> = ["consolidate", "dream", "sweep"].iter().filter_map(|j| totals(j)).collect();
    out.push_str(&format!("metrics: {}\n", parts.join(" · ")));
    for m in all.iter().rev().take(recent) {
        let what = if m.ok {
            match m.job.as_str() {
                "dream" => format!("{} probe(s) → {} bridge(s)", m.probes, m.bridges),
                _ => format!("{} target(s) → {} edge(s)", m.targets, m.new_edges),
            }
        } else {
            format!("FAILED: {}", m.error)
        };
        out.push_str(&format!(
            "  • {} {}[{}] {what} · {} · {} chat ({})\n",
            m.at, m.job, m.trigger, dur(m.duration_ms), m.chat_calls, dur(m.chat_ms)
        ));
    }
    out.push_str(&format!("  full ledger: {}\n", dir.join(METRICS_FILE).display()));
    out
}

// --- foreground hooks -------------------------------------------------------------------

/// Count `n` fresh store writes and, if the sleep-stage threshold trips, kick a detached worker.
/// Called at the end of the write commands; MUST never block or break the foreground (all
/// failures are swallowed). On the very first write ever, intervals start counting from now —
/// a brand-new store doesn't fork a surprise LLM pass on write #1.
pub fn note_writes_and_kick(dir: &Path, n: usize) {
    if n == 0 || memory_store::queue().is_some() {
        return; // there, each new memory has jobs of its own (`backlog`)
    }
    let s = {
        let _guard = lock_state(dir);
        let mut s = load_state_for_update(dir);
        s.writes_since += n as u64;
        save_state(dir, &s);
        s
    }; // lock released before the (slower) spawn
    if crate::backlog::on() {
        return; // a server judges once the new memories are embedded (`backlog::start`)
    }
    let w = crate::load_settings().worker;
    if worker_allowed(&w) && consolidate_due(&s, &w, epoch_now()) {
        let _ = spawn_detached(dir);
    }
}

/// Start a worker if a pass is due, without a write to trip it: the last check before a hosted
/// server sleeps. Says whether it started one.
pub fn kick_if_due(dir: &Path) -> bool {
    if memory_store::queue().is_some() {
        return false; // every save there has a job of its own (`backlog`)
    }
    let w = crate::load_settings().worker;
    worker_allowed(&w) && consolidate_due(&load_state(dir), &w, epoch_now()) && spawn_detached(dir).is_ok()
}

/// Is a worker this process started still going?
pub fn running() -> bool {
    RUNNING.load(Ordering::SeqCst) > 0
}

/// Called by reads inside a repo: if this repo is due a promotion check, run one detached. Cheap
/// when not due (one git call + one small file read); never blocks or fails the foreground.
pub fn maybe_kick_promote(dir: &Path) {
    let w = crate::load_settings().worker;
    if worker_allowed(&w) && w.auto_promote && crate::promote::due(dir, w.promote_interval_mins, epoch_now()) {
        let _ = spawn_detached_args(dir, &["--promote"]);
    }
}

/// Fold a new summary into the state's: if the previous one hasn't been shown yet, keep it in
/// front so nothing is lost when two passes finish between reads.
fn merge_summary(s: &WorkerState, new: &str) -> String {
    if unsurfaced(s) && !s.last_summary.is_empty() && !new.is_empty() {
        format!("{} · {new}", s.last_summary)
    } else if new.is_empty() {
        s.last_summary.clone()
    } else {
        new.to_string()
    }
}

/// `mem __worker --promote`: only the automatic promotion pass, under the same worker lock (a
/// running full pass does promotion itself, so a held lock just means "covered").
pub fn run_promote_only() {
    let dir = crate::store_dir();
    let Some(_lock) = WorkerLock::try_acquire(&dir) else { return };
    let now = epoch_now();
    let meter = Meter::start();
    let (summary, written) = crate::promote::auto_pass(&dir, now);
    let mut m = Metric { job: "promote".into(), trigger: "read".into(), targets: written as u64, ok: true, ..Metric::default() };
    meter.finish(&mut m);
    append_metric(&dir, &m);
    println!("[{}] worker[promote]: {}", memory_core::iso_now(), summary.as_deref().unwrap_or("nothing to do"));
    if summary.is_none() && written == 0 {
        return;
    }
    let _guard = lock_state(&dir);
    let mut s = load_state_for_update(&dir);
    s.writes_since += written as u64; // promoted copies are new beliefs: let consolidate link them
    if let Some(sum) = summary {
        s.last_summary = sanitize(&merge_summary(&s, &sum));
        s.summary_at = now;
    }
    save_state(&dir, &s);
}

/// Pending-write backlog right now (what a foreground pass is about to cover).
pub fn pending_writes(dir: &Path) -> u64 {
    load_state(dir).writes_since
}

/// A foreground `mem consolidate --fg` finished: same state bookkeeping as a worker run (drain
/// the claimed backlog when work happened, advance `last_run` so the due-check doesn't redo it)
/// minus the summary — the user already saw the output inline.
pub fn finish_foreground_pass(dir: &Path, claimed: u64, did_work: bool) {
    let _guard = lock_state(dir);
    let mut s = load_state_for_update(dir);
    if did_work {
        s.writes_since = s.writes_since.saturating_sub(claimed);
        s.runs = s.runs.saturating_add(1); // a foreground pass counts — the throttle now applies
    }
    s.last_run = epoch_now();
    save_state(dir, &s);
}

/// A deliberate `mem dream` visited the store — reset the worker's weekly piggyback cadence.
pub fn note_foreground_dream(dir: &Path) {
    let _guard = lock_state(dir);
    let mut s = load_state_for_update(dir);
    s.last_dream = epoch_now();
    save_state(dir, &s);
}

/// Print the one-line "what the background did" (at the top of `recall`/`ask`) — each summary
/// exactly once. Reads/updates state; a running worker is NOT reported here (see `mem worker`).
pub fn surface_last_run(dir: &Path) {
    if !unsurfaced(&load_state(dir)) {
        return; // cheap unlocked pre-check: the common no-news path takes no lock
    }
    let _guard = lock_state(dir);
    let mut s = load_state(dir);
    if !unsurfaced(&s) {
        return; // someone else surfaced it between the pre-check and the lock
    }
    println!("🛠 background {} — {} ago\n", s.last_summary, ago(epoch_now().saturating_sub(s.summary_at)));
    s.surfaced_at = s.summary_at;
    save_state(dir, &s);
}

fn ago(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

// --- detach -----------------------------------------------------------------------------

/// Re-exec ourselves as `mem __worker`, detached: stdio → `.worker.log`, own process group (so
/// the terminal's Ctrl-C never reaches it), never waited on — it outlives this CLI invocation.
/// Cwd is inherited ON PURPOSE: the worker derives the SAME active scope as the invocation that
/// triggered it ("the trigger is the user already being in the right place").
fn spawn_detached(dir: &Path) -> Result<(), String> {
    spawn_detached_args(dir, &[])
}

/// Detach a deliberate consolidation (`mem consolidate` without `--fg`): same lock, log, state
/// drain, surfacing, and metrics as a due-check kick, but with the caller's explicit limit and
/// no dream piggyback.
pub fn spawn_consolidate(dir: &Path, limit: usize) -> Result<(), String> {
    spawn_detached_args(dir, &["--limit", &limit.to_string(), "--cli"])
}

/// Is the background tier available (config on, no `MEM_NO_BG`)? Callers that would detach fall
/// back to their foreground path when it isn't — CI and script behavior stays predictable.
pub fn background_allowed() -> bool {
    worker_allowed(&crate::load_settings().worker)
}

fn spawn_detached_args(dir: &Path, extra: &[&str]) -> Result<(), String> {
    if dir.join(PAUSED).exists() {
        return Err("the store is being moved".into());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let log_path = dir.join(LOG_FILE);
    // Bounded log: rotate once, keep one old generation. A racing worker's open fd follows the
    // rename harmlessly (it keeps appending to `.worker.log.1`).
    if std::fs::metadata(&log_path).map(|m| m.len() > LOG_ROTATE_BYTES).unwrap_or(false) {
        let _ = std::fs::rename(&log_path, dir.join(format!("{LOG_FILE}.1")));
    }
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| e.to_string())?;
    let log_err = log.try_clone().map_err(|e| e.to_string())?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("__worker")
        .args(extra)
        .stdin(std::process::Stdio::null())
        .stdout(log)
        .stderr(log_err);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    // `mem serve` outlives its workers: collect each one, or it stays behind as a zombie. A
    // command that exits first just leaves the worker to init.
    RUNNING.fetch_add(1, Ordering::SeqCst);
    std::thread::spawn(move || {
        let _ = child.wait();
        RUNNING.fetch_sub(1, Ordering::SeqCst);
    });
    Ok(())
}

// --- lock (serialize workers; never pile up) --------------------------------------------

/// A pidfile lock (zero-dep, in the repo's shell-out-to-curl spirit — no libc/flock). Created
/// with O_EXCL; holds our pid; removed on drop. A lock whose holder is dead (or which is
/// impossibly old) is stolen. The steal has a tiny theoretical race (two stealers), which is
/// accepted: edge commits are idempotent, so a rare double-worker wastes LLM budget, corrupts
/// nothing.
pub struct WorkerLock {
    path: PathBuf,
}

impl WorkerLock {
    pub fn try_acquire(dir: &Path) -> Option<WorkerLock> {
        let path = dir.join(LOCK_FILE);
        for _ in 0..2 {
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut f) => {
                    let _ = write!(f, "{}", std::process::id());
                    return Some(WorkerLock { path });
                }
                Err(_) => {
                    if !lock_is_stale(&path) {
                        return None; // genuinely held — skip silently
                    }
                    let _ = std::fs::remove_file(&path); // abandoned — take over, retry once
                }
            }
        }
        None
    }
}

impl Drop for WorkerLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn lock_is_stale(path: &Path) -> bool {
    // Age is one signal, not a gate: `elapsed()` errors when the mtime is in the FUTURE (clock
    // stepped back, restored VM snapshot) — fall through to the pid check rather than letting a
    // dead holder's lock block all background work until the wall clock catches up.
    let age = std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
        .map(|d| d.as_secs());
    if matches!(age, Some(a) if a >= STALE_LOCK_SECS) {
        return true; // impossibly old (guards pid reuse)
    }
    match lock_holder(path) {
        Some(pid) => !pid_alive(pid),
        None => false, // vanished, or no pid recorded yet (holder mid-create) — contended
    }
}

fn lock_holder(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path).ok().and_then(|s| s.trim().parse().ok())
}

#[cfg(target_os = "linux")]
fn pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

/// Without /proc we can't probe liveness cheaply; claim alive and let the age ceiling decide.
#[cfg(not(target_os = "linux"))]
fn pid_alive(_pid: u32) -> bool {
    true
}

// --- the worker itself (`mem __worker`, hidden) -----------------------------------------

/// The detached body: lock, snapshot the pending-write count, run the due passes, then update
/// state. The claimed writes are DRAINED only when the pass actually consolidated something —
/// a failed pass (backend down) or an empty-scope pass keeps the backlog pending so it retries /
/// catches up later; `last_run` still advances, so the min-interval throttles those retries.
/// Only a KILLED run leaves state fully untouched and re-triggers immediately. Every pass
/// appends a line to the metrics ledger.
///
/// Args of the hidden `mem __worker [--limit N] [--cli]`: an explicit limit + the cli marker mean
/// "a detached deliberate `mem consolidate`" (caller's limit, no dream piggyback); bare means a
/// due-check kick (backlog-derived limit, dream piggybacks).
pub fn run_worker(limit_override: Option<usize>, cli: bool) {
    let trigger = if cli { "cli" } else { "worker" };
    let dir = crate::store_dir();
    let w = crate::load_settings().worker;
    let Some(_lock) = WorkerLock::try_acquire(&dir) else {
        println!("[{}] worker: lock held — another worker is running; exiting", memory_core::iso_now());
        // A due-check kick is fungible (the running worker covers the same backlog) — skip
        // silently. A deliberate detached `mem consolidate` is NOT: the caller's explicit limit
        // is being dropped after they were told it's running, so surface the skip on the next
        // read and record it in the ledger.
        if cli {
            let hint = limit_override.map(|l| format!(" --limit {l}")).unwrap_or_default();
            {
                let _guard = lock_state(&dir);
                let mut s = load_state_for_update(&dir);
                s.last_summary =
                    sanitize(&format!("consolidate SKIPPED (another worker was running) — rerun: mem consolidate{hint}"));
                s.summary_at = epoch_now();
                save_state(&dir, &s);
            }
            append_metric(&dir, &Metric {
                at: memory_core::iso_now(),
                job: "consolidate".into(),
                trigger: "cli".into(),
                ok: false,
                error: "skipped: lock held".into(),
                ..Metric::default()
            });
        }
        return;
    };
    let now = epoch_now();
    let state = load_state_for_update(&dir); // absent file → anchors at now, not "overdue since 1970"
    let claimed = state.writes_since;
    let scopes = crate::active_scopes();
    println!(
        "[{}] worker[{trigger}]: start (scopes: {}; {claimed} pending write(s))",
        memory_core::iso_now(),
        scopes.join("+")
    );

    let limit = limit_override.unwrap_or_else(|| pass_limit(claimed, w.max_targets));
    let mut parts: Vec<String> = Vec::new();
    let mut promoted_writes = 0usize;
    if !cli && w.auto_promote && crate::promote::due(&dir, w.promote_interval_mins, now) {
        let pmeter = Meter::start();
        let (summary, written) = crate::promote::auto_pass(&dir, now);
        let mut pm = Metric { job: "promote".into(), trigger: trigger.into(), scopes: scopes.join("+"), targets: written as u64, ok: true, ..Metric::default() };
        pmeter.finish(&mut pm);
        append_metric(&dir, &pm);
        promoted_writes = written;
        parts.extend(summary);
    }
    let (mut did_work, mut dreamed, mut swept) = (false, false, false);
    // Where to work: here, or on a hosted store (which has no "here") every place written to lately.
    let places = if crate::serve::public_url().is_some() { hosted_places(&dir, limit) } else { vec![(scopes, limit)] };
    for (scopes, limit) in &places {
        let done = passes(&dir, &w, trigger, cli, scopes, *limit, claimed, &state, now);
        did_work |= done.did_work;
        dreamed |= done.dreamed;
        swept |= done.swept;
        let at = if places.len() > 1 { format!("{}: ", scopes.last().map(String::as_str).unwrap_or("")) } else { String::new() };
        parts.extend(done.parts.into_iter().map(|p| format!("{at}{p}")));
    }

    let summary = parts.join(" · ");
    {
        let _guard = lock_state(&dir);
        // Re-read state: the foreground may have recorded more writes while we ran — preserve them.
        let mut fresh = load_state_for_update(&dir);
        if did_work {
            // Drain only what a REAL pass covered; a failed or nothing-in-scope pass keeps the
            // backlog so it retries (or catches up when the user is next active in its scope).
            fresh.writes_since = fresh.writes_since.saturating_sub(claimed);
            fresh.runs = fresh.runs.saturating_add(1);
        }
        fresh.last_run = now;
        if dreamed {
            fresh.last_dream = now;
        }
        if swept {
            fresh.last_sweep = now;
        }
        fresh.writes_since += promoted_writes as u64;
        fresh.last_summary = sanitize(&merge_summary(&fresh, &summary));
        fresh.summary_at = now;
        save_state(&dir, &fresh);
    }
    println!("[{}] worker: done — {summary}", memory_core::iso_now());
}

/// What the passes over one place did.
struct Passes {
    parts: Vec<String>,
    did_work: bool,
    dreamed: bool,
    swept: bool,
}

/// The tags active where `b` was written, on a hosted store, as far as the memory itself says.
fn tags_around(map: &crate::context::ScopeMap, b: &memory_core::Belief) -> Vec<String> {
    let mut tags = vec!["global".to_string()];
    let mut add = |t: String| {
        if !tags.contains(&t) {
            tags.push(t);
        }
    };
    for t in b.also_in.iter().cloned().chain([crate::belief_scope(b).into_owned()]) {
        if let Some(repo) = t.strip_prefix("repo:").map(|r| r.split('@').next().unwrap_or(r).to_string()) {
            map.products_of(&repo).into_iter().for_each(|p| add(format!("product:{p}")));
            add(format!("repo:{repo}"));
        }
        add(t);
    }
    tags
}

pub fn place_of(dir: &Path, b: &memory_core::Belief) -> Vec<String> {
    tags_around(&crate::context::ScopeMap::load(dir), b)
}

/// On a hosted store writes arrive from many repos, and each must be linked among its own: the
/// scopes of the newest `limit` beliefs, each distinct set with how many of them it covers.
fn hosted_places(dir: &Path, limit: usize) -> Vec<(Vec<String>, usize)> {
    let Ok(g) = memory_store::load(&dir) else { return Vec::new() };
    let map = crate::context::ScopeMap::load(dir);
    let mut newest: Vec<&memory_core::Belief> = g.content().collect();
    newest.sort_by(|a, b| b.txn_time.cmp(&a.txn_time));
    let mut places: Vec<(Vec<String>, usize)> = Vec::new();
    for b in newest.into_iter().take(limit) {
        let tags = tags_around(&map, b);
        match places.iter_mut().find(|(p, _)| *p == tags) {
            Some((_, n)) => *n += 1,
            None => places.push((tags, 1)),
        }
    }
    places
}

/// Consolidate one place, and dream and sweep it when those are due.
#[allow(clippy::too_many_arguments)]
fn passes(dir: &PathBuf, w: &WorkerSettings, trigger: &str, cli: bool, scopes: &[String], limit: usize, claimed: u64, state: &WorkerState, now: u64) -> Passes {
    let mut parts: Vec<String> = Vec::new();
    let mut healthy = true;
    let mut did_work = false;
    let mut metric = Metric {
        job: "consolidate".into(),
        trigger: trigger.into(),
        scopes: scopes.join("+"),
        pending: claimed,
        ok: true,
        ..Metric::default()
    };
    let meter = Meter::start();
    match crate::consolidate_pass(dir, scopes, limit) {
        Ok((0, _, _)) => parts.push("consolidate: nothing in scope".into()),
        Ok((n, edges, review)) => {
            did_work = true;
            metric.targets = n as u64;
            metric.new_edges = edges as u64;
            metric.review = review as u64;
            let mut p = format!("consolidate: {n} belief(s) → {edges} new edge(s)");
            if review > 0 {
                p.push_str(&format!(", ⚑{review} for review"));
            }
            // A capped pass leaves a tail the worker won't revisit (selection is newest-first,
            // no cursor) — surface the deliberate command that covers the whole window instead
            // of pretending later passes catch up.
            if claimed > n as u64 {
                p.push_str(&format!(" — capped at {n}; cover the rest: mem consolidate --limit {claimed}"));
            }
            parts.push(p);
        }
        Err(e) => {
            healthy = false;
            metric.ok = false;
            metric.error = e.clone();
            parts.push(format!("consolidate failed: {e}"));
        }
    }
    meter.finish(&mut metric);
    append_metric(dir, &metric);

    // Dream piggybacks on a healthy DUE-CHECK pass at its own (much longer) cadence — no extra
    // forks; a deliberate `mem consolidate` stays consolidate-only.
    let mut dreamed = false;
    if !cli && healthy && now.saturating_sub(state.last_dream) >= w.dream_interval_mins * 60 {
        let mut dm = Metric {
            job: "dream".into(),
            trigger: trigger.into(),
            scopes: scopes.join("+"),
            ok: true,
            ..Metric::default()
        };
        let dmeter = Meter::start();
        match crate::dream_pass(dir, scopes, DREAM_LIMIT) {
            Ok(o) => {
                dreamed = true; // even "too few beliefs" counts as a visit — don't re-check hourly
                dm.targets = o.targets as u64;
                dm.probes = o.recorded as u64;
                dm.bridges = o.drawn as u64;
                if o.targets > 0 {
                    parts.push(format!("dream: {} bridge(s) / {} probe(s)", o.drawn, o.recorded));
                }
            }
            Err(e) => {
                dm.ok = false;
                dm.error = e.clone();
                parts.push(format!("dream failed: {e}"));
            }
        }
        dmeter.finish(&mut dm);
        append_metric(dir, &dm);
    }

    // Sweep (V8) piggybacks the same way at its own cadence: catch cross-session staleness the
    // per-write linker structurally can't see. Judge errors are soft (unjudged pairs retry on
    // the next visit); `swept` advances the cadence only on an error-free pass so a dead judge
    // (no claude binary, provider down) retries rather than silently going quiet for a day.
    let mut swept = false;
    if !cli && healthy && now.saturating_sub(state.last_sweep) >= w.sweep_interval_mins * 60 {
        let mut sm = Metric {
            job: "sweep".into(),
            trigger: trigger.into(),
            scopes: scopes.join("+"),
            ok: true,
            ..Metric::default()
        };
        let smeter = Meter::start();
        // No replay of a prior --dry-run's confirmed pairs (last arg): the preview/veto window
        // belongs to the human — only a deliberate `mem sweep` commits it (review finding).
        match crate::sweep_pass(dir, scopes, w.sweep_limit.max(1) as usize, None, false, false) {
            Ok(r) => {
                // Advance the cadence even when judges errored: retry-per-interval (daily), not
                // retry-per-due-pass — a dead judge must not burn sweep_limit*2 calls every ten
                // minutes forever (review finding: unbounded no-backoff retry storm).
                swept = true;
                sm.targets = r.judged as u64;
                sm.new_edges = (r.drawn + r.clashes) as u64;
                if r.errors > 0 {
                    sm.ok = false;
                    sm.error = format!("{} judge error(s)", r.errors);
                    // ...and SAY so where the user looks (recall's 🛠 line), not only in the ledger.
                    parts.push(format!(
                        "sweep: {} judge error(s) — judge unreachable? (SWEEP_MODEL/JUDGE_MODEL; retry in {}m)",
                        r.errors, w.sweep_interval_mins
                    ));
                } else if r.judged > 0 || r.drawn > 0 {
                    let mut p = format!("sweep: {} pair(s) → {} supersedes edge(s)", r.judged, r.drawn);
                    if r.clashes > 0 {
                        p.push_str(&format!(", {} for the user to settle", r.clashes));
                    }
                    if r.backlog_remaining > 0 {
                        p.push_str(&format!(" ({} pair(s) left — mem sweep covers them)", r.backlog_remaining));
                    }
                    parts.push(p);
                }
            }
            Err(e) => {
                // Could-not-run (tiny scope, embeddings down): count the visit — retrying every
                // pass would spam the log for a store that simply has nothing to sweep. This is
                // a benign skip, not a failure — keep ok=true so `mem worker`'s failed-count and
                // recent-tail don't scream FAILED at a two-belief store (review finding).
                swept = true;
                sm.error = e;
            }
        }
        smeter.finish(&mut sm);
        append_metric(dir, &sm);
    }
    Passes { parts, did_work, dreamed, swept }
}

/// Beliefs to consolidate this pass: the claimed backlog, at least 1 (a forced `--now` pass with
/// nothing pending still visits the newest belief), capped at `max_targets`. A configured
/// `max_targets` of 0 is treated as 1 — `clamp` on the inverted range would panic.
fn pass_limit(claimed: u64, max_targets: u64) -> usize {
    claimed.max(1).min(max_targets.max(1)) as usize
}

// --- the manual control surface (`mem worker [--now]`) ----------------------------------

pub fn cmd_worker(now: bool) {
    let dir = crate::store_dir();
    let w = crate::load_settings().worker;

    if now {
        if !worker_allowed(&w) {
            println!("worker is disabled (worker.enabled=false or MEM_NO_BG set) — not kicking.");
            return;
        }
        match spawn_detached(&dir) {
            Ok(()) => println!(
                "worker kicked (detached). Watch it:  tail -f {}",
                dir.join(LOG_FILE).display()
            ),
            Err(e) => eprintln!("could not spawn worker: {e}"),
        }
        return;
    }

    // status
    let s = load_state(&dir);
    let now = epoch_now();
    println!(
        "worker: {}",
        if worker_allowed(&w) { "enabled" } else { "DISABLED (worker.enabled=false or MEM_NO_BG)" }
    );
    println!(
        "pending: {} write(s) (kicks at {} — or any pending write after {})",
        s.writes_since,
        w.consolidate_after_writes,
        ago(w.max_interval_mins * 60)
    );
    if s.last_run > 0 {
        let what = if s.last_summary.is_empty() { "(no summary)" } else { s.last_summary.as_str() };
        println!("last run: {} ago — {what}", ago(now.saturating_sub(s.last_run)));
    } else {
        println!("last run: never");
    }
    let lock_path = dir.join(LOCK_FILE);
    if lock_path.exists() {
        match lock_holder(&lock_path) {
            Some(pid) if pid_alive(pid) => println!("lock: HELD by pid {pid} (a worker is running now)"),
            _ => println!("lock: stale (holder gone — the next kick reclaims it)"),
        }
    } else {
        println!("lock: free");
    }
    println!("due now: {}", if consolidate_due(&s, &w, now) { "yes" } else { "no" });
    let metrics = metrics_block(&dir, 3);
    if !metrics.is_empty() {
        print!("{metrics}");
    }
    println!("log: {}", dir.join(LOG_FILE).display());
    println!("\nforce a pass: mem worker --now   ·   switch off: MEM_NO_BG=1 (or worker.enabled=false in config.toml)");
}

// --- tests ------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mem-worker-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn last_sweep_round_trips_and_defaults_to_zero_on_old_state_files() {
        let dir = tmp("sweepstate");
        let s = WorkerState { last_sweep: 12345, ..WorkerState::default() };
        save_state(&dir, &s);
        assert_eq!(load_state(&dir).last_sweep, 12345);
        // a pre-sweep state file (no key) parses as 0 → the first worker pass sweeps once
        std::fs::write(dir.join(STATE_FILE), "{\"last_run\":9,\"last_dream\":9,\"writes_since\":0,\"summary_at\":0,\"surfaced_at\":0,\"last_summary\":\"\"}\n").unwrap();
        assert_eq!(load_state(&dir).last_sweep, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn state_round_trips_through_the_sidecar_file() {
        let dir = tmp("state");
        let s = WorkerState {
            last_run: 1_753_900_000, // > 2^24: would corrupt through an f32 parse
            last_dream: 1_753_000_000,
            last_sweep: 1_753_100_000,
            runs: 42,
            writes_since: 7,
            last_summary: "consolidate: 3 belief(s) → 2 new edge(s)".into(),
            summary_at: 1_753_900_001,
            surfaced_at: 1_753_899_000,
        };
        save_state(&dir, &s);
        assert_eq!(load_state(&dir), s, "exact round-trip (epochs must not lose precision)");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_state_file_is_the_default() {
        let dir = tmp("nostate");
        assert_eq!(load_state(&dir), WorkerState::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn summary_with_json_breaking_chars_is_sanitized_not_corrupting() {
        let dir = tmp("sanitize");
        let s = WorkerState {
            last_summary: "drew \"edge\" a\\b\nnext".into(),
            summary_at: 5,
            ..WorkerState::default()
        };
        save_state(&dir, &s);
        let back = load_state(&dir);
        assert_eq!(back.last_summary, "drew 'edge' a b next");
        assert_eq!(back.summary_at, 5, "the rest of the state survives the odd summary");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn due_check_is_work_first_with_time_bounds() {
        let w = WorkerSettings::default(); // 5 writes, 10m floor, 24h ceiling
        let base = 1_000_000u64;
        // `runs: 1` = a pass HAS done work → the min-interval throttle applies.
        let s = |writes, last_run| WorkerState { writes_since: writes, last_run, runs: 1, ..WorkerState::default() };

        // no pending writes → never due, even after the ceiling
        assert!(!consolidate_due(&s(0, base), &w, base + 48 * 3600));
        // threshold met but inside the min-interval throttle → not due
        assert!(!consolidate_due(&s(5, base), &w, base + 60));
        // threshold met and past the throttle → due
        assert!(consolidate_due(&s(5, base), &w, base + 601));
        // below threshold and below ceiling → not due
        assert!(!consolidate_due(&s(1, base), &w, base + 3600));
        // below threshold but past the max-interval ceiling → due (slow trickle still consolidates)
        assert!(consolidate_due(&s(1, base), &w, base + 25 * 3600));
    }

    #[test]
    fn first_ever_pass_bypasses_the_throttle_at_the_write_threshold() {
        // Issue #7: 5 quick remembers on a BRAND-NEW store (last_run=now init, no pass has ever
        // done work → runs=0) must fork immediately — the throttle spaces REPEAT runs.
        let w = WorkerSettings::default();
        let base = 1_000_000u64;
        let fresh = |writes| WorkerState { writes_since: writes, last_run: base, runs: 0, ..WorkerState::default() };

        assert!(consolidate_due(&fresh(5), &w, base + 60), "threshold on a fresh store → due NOW");
        assert!(!consolidate_due(&fresh(4), &w, base + 60), "below threshold still waits");
        // once any pass has DONE WORK, the throttle is back in force
        let ran = WorkerState { writes_since: 5, last_run: base, runs: 1, ..WorkerState::default() };
        assert!(!consolidate_due(&ran, &w, base + 60));
        // review finding: a lock-skip writes a SUMMARY without running a pass — summary_at
        // must NOT clear the bypass; only `runs` does.
        let skipped = WorkerState { writes_since: 5, last_run: base, runs: 0, summary_at: base, ..WorkerState::default() };
        assert!(consolidate_due(&skipped, &w, base + 60), "a lock-skip summary is not a completed pass");
    }

    #[test]
    fn first_write_initializes_intervals_no_surprise_first_fork() {
        // On a brand-new store the very first write must set last_run=now (not 0), so the
        // max-interval ceiling can't make write #1 immediately due.
        let dir = tmp("firstwrite");
        std::env::set_var("MEM_NO_BG", "1"); // belt: never spawn from a unit test
        note_writes_and_kick(&dir, 1);
        let s = load_state(&dir);
        assert_eq!(s.writes_since, 1);
        assert!(s.last_run > 0, "intervals start from first use");
        assert!(s.last_dream > 0);
        assert!(!consolidate_due(&s, &WorkerSettings::default(), epoch_now()));

        // subsequent writes accumulate without resetting the anchor
        note_writes_and_kick(&dir, 3);
        let s2 = load_state(&dir);
        assert_eq!(s2.writes_since, 4);
        assert_eq!(s2.last_run, s.last_run);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unsurfaced_only_when_a_fresh_summary_exists() {
        let mut s = WorkerState::default();
        assert!(!unsurfaced(&s), "empty state has nothing to show");
        s.last_summary = "consolidate: 1 belief(s) → 0 new edge(s)".into();
        s.summary_at = 100;
        s.surfaced_at = 0;
        assert!(unsurfaced(&s));
        s.surfaced_at = 100; // shown once → never again
        assert!(!unsurfaced(&s));
        s.summary_at = 0;
        s.surfaced_at = 0;
        assert!(!unsurfaced(&s), "a summary with no timestamp is not fresh");
    }

    #[test]
    fn lock_excludes_second_holder_and_frees_on_drop() {
        let dir = tmp("lock");
        let l1 = WorkerLock::try_acquire(&dir).expect("first acquire");
        assert!(WorkerLock::try_acquire(&dir).is_none(), "held by a live pid (ours) — refused");
        drop(l1);
        let l2 = WorkerLock::try_acquire(&dir).expect("freed on drop");
        drop(l2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn dead_holders_lock_is_stolen() {
        let dir = tmp("stale");
        // a real, dead pid: spawn a no-op and wait for it
        let child = std::process::Command::new("true").spawn().expect("spawn true");
        let dead_pid = child.id();
        let mut child = child;
        child.wait().unwrap();
        std::fs::write(dir.join(LOCK_FILE), dead_pid.to_string()).unwrap();
        let l = WorkerLock::try_acquire(&dir);
        assert!(l.is_some(), "a lock whose holder is dead is stolen");
        drop(l);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pass_limit_never_panics_and_bounds_the_backlog() {
        assert_eq!(pass_limit(0, 12), 1, "forced pass with nothing pending still visits 1");
        assert_eq!(pass_limit(5, 12), 5, "backlog below the cap passes through");
        assert_eq!(pass_limit(40, 12), 12, "a big import is capped, catches up across passes");
        assert_eq!(pass_limit(5, 0), 1, "max_targets=0 must not panic (inverted clamp range)");
        assert_eq!(pass_limit(0, 0), 1);
    }

    #[test]
    fn state_lock_excludes_then_frees() {
        let dir = tmp("statelock");
        let l1 = lock_state(&dir).expect("first state lock");
        // a live contender spins its ~250ms and then gives up (proceed-unlocked policy)
        assert!(lock_state(&dir).is_none(), "held → contender must not acquire");
        drop(l1);
        assert!(lock_state(&dir).is_some(), "freed on drop");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn state_lock_steals_an_abandoned_lock() {
        let dir = tmp("statelock-stale");
        let path = dir.join(STATE_LOCK_FILE);
        std::fs::write(&path, "").unwrap();
        // age the lock past the 10s abandonment bar (µs holds never get near it)
        assert!(std::process::Command::new("touch")
            .args(["-d", "1 hour ago"])
            .arg(&path)
            .status()
            .map(|s| s.success())
            .unwrap_or(false));
        assert!(lock_state(&dir).is_some(), "an abandoned state lock is stolen, not spun on");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ago_renders_coarse_human_units() {
        assert_eq!(ago(30), "30s");
        assert_eq!(ago(180), "3m");
        assert_eq!(ago(7200), "2h");
        assert_eq!(ago(3 * 86_400), "3d");
    }

    #[test]
    fn metric_round_trips_through_the_ledger() {
        let dir = tmp("metrics");
        let m = Metric {
            at: "2026-07-30T12:00:00.000Z".into(),
            job: "consolidate".into(),
            trigger: "worker".into(),
            scopes: "global+repo:x".into(),
            pending: 5,
            targets: 5,
            new_edges: 3,
            review: 2,
            probes: 0,
            bridges: 0,
            judge: "claude:haiku".into(),
            chat_errors: 2,
            chat_calls: 17,
            chat_ms: 42_000,
            embed_texts: 5,
            duration_ms: 45_210,
            ok: true,
            error: String::new(),
        };
        append_metric(&dir, &m);
        let mut failed = Metric {
            job: "dream".into(),
            trigger: "cli-fg".into(),
            ok: false,
            error: "embedding failed (\"backend\" down)\nline2".into(),
            at: "2026-07-30T13:00:00.000Z".into(),
            ..Metric::default()
        };
        append_metric(&dir, &failed);
        let back = load_metrics(&dir);
        assert_eq!(back.len(), 2);
        assert_eq!(back[0], m, "exact round-trip");
        failed.error = "embedding failed ('backend' down) line2".into(); // sanitized on write
        assert_eq!(back[1], failed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn metrics_block_aggregates_and_tails() {
        let dir = tmp("metrics-block");
        assert_eq!(metrics_block(&dir, 3), "", "no ledger → no block");
        for i in 0..4 {
            append_metric(&dir, &Metric {
                at: format!("2026-07-30T12:0{i}:00.000Z"),
                job: "consolidate".into(),
                trigger: "worker".into(),
                targets: 2,
                new_edges: 1,
                chat_calls: 6,
                duration_ms: 30_000,
                ok: i != 3, // last one failed
                error: if i == 3 { "boom".into() } else { String::new() },
                ..Metric::default()
            });
        }
        let block = metrics_block(&dir, 2);
        assert!(block.contains("consolidate ×4"), "{block}");
        assert!(block.contains("24 chat"), "chat calls summed: {block}");
        assert!(block.contains("1 failed"), "{block}");
        assert!(block.contains("FAILED: boom"), "recent tail shows the failure: {block}");
        assert_eq!(block.matches("  • ").count(), 2, "tail limited to `recent`");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dur_renders_ms_seconds_minutes() {
        assert_eq!(dur(750), "750ms");
        assert_eq!(dur(45_210), "45.2s");
        assert_eq!(dur(154_000), "2m34s");
    }

    #[test]
    fn foreground_pass_drains_like_a_worker_run() {
        let dir = tmp("fgpass");
        save_state(&dir, &WorkerState { writes_since: 5, ..WorkerState::default() });
        finish_foreground_pass(&dir, 5, false);
        assert_eq!(load_state(&dir).writes_since, 5, "no work → backlog kept (retry semantics)");
        assert!(load_state(&dir).last_run > 0, "but last_run advances (throttle)");
        finish_foreground_pass(&dir, 5, true);
        assert_eq!(load_state(&dir).writes_since, 0, "worked → claimed backlog drained");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hosted_pass_covers_each_repo_written_to() {
        let dir = std::env::temp_dir().join(format!("worker-places-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (i, scope) in ["repo:old", "global", "repo:a", "repo:b@feat/x", "repo:a"].iter().enumerate() {
            let md = format!("---\nid: b_{i}\nslug: s{i}\nscope: {scope}\nclaim:\n  kind: text\n  text: >-\n    claim {i}\nprovenance:\n  txn_time: 2026-01-0{}T00:00:00.000Z\nedges: []\n---\n\nbody\n", i + 1);
            std::fs::write(dir.join(format!("b_{i}.md")), md).unwrap();
        }
        let tags = |t: &[&str]| t.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // newest first, and `old` is past the limit
        assert_eq!(
            hosted_places(&dir, 4),
            [(tags(&["global", "repo:a"]), 2), (tags(&["global", "repo:b", "repo:b@feat/x"]), 1), (tags(&["global"]), 1)]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
