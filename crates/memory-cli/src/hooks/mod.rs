//! `mem hook`: the one entry point for every Claude Code hook the endoxa plugin wires up
//! (`plugins/endoxa/hooks/hooks.json`). Design: the "endoxa nudge hooks" doc, summarized in
//! `docs/design/hooks.md`.
//!
//! Principles: triggers are mechanical (events, exit codes, fixed phrases), never an LLM call on
//! the hook path; hooks nudge, they don't write (plan leads are the one exception, `plan.rs`); each
//! nudge has a per-session budget; a hook never fails the agent's action on our account.
//!
//! Each feature lives in its own module with the same shape, `handle(ev, &mut Session) ->
//! Option<String>` (context for Claude), and its own switch under `[hooks]` in config.toml
//! (env `MEM_HOOKS_<KEY>`):
//!
//! | module | events | switch (default) |
//! |---|---|---|
//! | `failure` | PostToolUseFailure, PermissionDenied | `failures` (on) |
//! | `stop` | Stop | `stop` (off until calibrated) |
//! | `cwd` | CwdChanged | `cwd` (on) |
//! | `end` | SessionEnd, SessionStart, and a line on `mem` commands | `end` (on) |
//! | `recall` | UserPromptSubmit | `recall` (off: opt-in experiment) |
//!
//! The session record here (`.hook-state.json` in the store, derived and disposable) is shared:
//! failures and their later passes, `mem` writes, nudges spent, beliefs already shown, cwds.

pub mod cwd;
pub mod end;
pub mod failure;
pub mod recall;
pub mod replay;
pub mod stop;

use crate::plan::{self, s, Reply};
use crate::{iso_now, store_dir};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;

const STATE_FILE: &str = ".hook-state.json";
const KEEP_DAYS: i64 = 30;

#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct HookSettings {
    pub failures: bool,
    pub stop: bool,
    pub cwd: bool,
    pub end: bool,
    pub recall: bool,
    /// Nudges per session, across all signals.
    pub cap: u32,
}

impl Default for HookSettings {
    fn default() -> Self {
        HookSettings { failures: true, stop: false, cwd: true, end: true, recall: false, cap: 3 }
    }
}

pub fn settings() -> HookSettings {
    crate::load_settings().hooks
}

// --- the shared session record --------------------------------------------------------------

#[derive(Default, Serialize, Deserialize, Debug, Clone)]
#[serde(default)]
pub struct Failure {
    /// Normalized command (program + subcommand), to match a later pass.
    pub key: String,
    pub command: String,
    pub first_line: String,
    pub at: String,
    /// A later run of the same key succeeded.
    pub passed: bool,
    /// Bash-call count when it passed.
    pub passed_at: u32,
}

#[derive(Default, Serialize, Deserialize, Debug, Clone)]
#[serde(default)]
pub struct Denial {
    pub tool: String,
    pub what: String,
    pub reason: String,
    pub at: String,
    /// Bash-call count when it happened.
    pub at_call: u32,
}

#[derive(Default, Serialize, Deserialize, Debug, Clone)]
#[serde(default)]
pub struct Session {
    pub id: String,
    pub started: String,
    pub updated: String,
    pub cwd: String,
    pub repo: Option<String>,
    pub branch: Option<String>,
    /// Repos this session has been in, in order of first visit.
    pub repos: Vec<String>,
    pub failures: Vec<Failure>,
    pub denials: Vec<Denial>,
    /// Bash calls seen, and the count at the last `mem remember`/`mem plan resolve`.
    pub tool_calls: u32,
    pub last_mem_write: u32,
    pub mem_writes: u32,
    /// Bash-call count at the previous Stop (the start of this turn, roughly).
    pub last_stop: u32,
    /// signal → times fired this session.
    pub nudges: BTreeMap<String, u32>,
    /// Belief ids already put in front of Claude this session (shown once).
    pub shown: BTreeSet<String>,
    pub ended: Option<String>,
}

impl Session {
    pub fn nudges_total(&self) -> u32 {
        self.nudges.values().sum()
    }

    /// Spend one nudge on `signal` if this signal hasn't fired yet and the session budget allows.
    pub fn try_nudge(&mut self, signal: &str, cap: u32) -> bool {
        if self.nudges.contains_key(signal) || self.nudges_total() >= cap {
            return false;
        }
        self.nudges.insert(signal.to_string(), 1);
        true
    }

    /// Ids from `ids` not yet shown this session; marks them shown.
    pub fn fresh(&mut self, ids: impl IntoIterator<Item = String>) -> Vec<String> {
        ids.into_iter().filter(|id| self.shown.insert(id.clone())).collect()
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HookState {
    pub sessions: BTreeMap<String, Session>,
    /// "repoA|repoB" (sorted) → sessions that visited both.
    pub repo_pairs: BTreeMap<String, u32>,
}

/// `MEM_HOOK_STATE` points the record elsewhere (`mem hook replay` uses a scratch file).
fn state_path(dir: &Path) -> std::path::PathBuf {
    std::env::var("MEM_HOOK_STATE").map(std::path::PathBuf::from).unwrap_or_else(|_| dir.join(STATE_FILE))
}

pub fn load_state(dir: &Path) -> HookState {
    std::fs::read_to_string(state_path(dir)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

pub fn save_state(dir: &Path, st: &mut HookState) {
    let cutoff = days_ago(KEEP_DAYS);
    st.sessions.retain(|_, v| v.updated.as_str() >= cutoff.as_str());
    if let Ok(json) = serde_json::to_string_pretty(st) {
        let path = state_path(dir);
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, json + "\n").is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

pub fn days_ago(days: i64) -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0) - days * 86_400;
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    format!("{y:04}-{m:02}-{d:02}")
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { yoe + era * 400 + 1 } else { yoe + era * 400 }, m, d)
}

/// `git push origin main --force` → `git push`; `cargo test -p x` → `cargo test`; `./run.sh a` → `./run.sh`.
/// Leading `cd … &&` and env assignments are skipped.
pub fn command_key(cmd: &str) -> String {
    let last = cmd.rsplit("&&").next().unwrap_or(cmd);
    let toks: Vec<&str> = last.split_whitespace().filter(|t| !t.contains('=') || t.starts_with('-')).collect();
    let mut key: Vec<&str> = Vec::new();
    for t in toks {
        if key.is_empty() {
            key.push(t);
            continue;
        }
        if t.starts_with('-') || t.contains('/') || t.contains('.') || key.len() >= 2 || key[0].contains('/') {
            break;
        }
        key.push(t);
    }
    key.join(" ")
}

/// The first line of a tool error that says something (skips `Exit code N` and blanks).
pub fn first_error_line(err: &str) -> String {
    err.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("Exit code"))
        .map(|l| l.chars().take(200).collect())
        .unwrap_or_default()
}

/// A recall hit for a hook: (id, slug, claim, kind, score). Score is cosine similarity when
/// embeddings answered in time, else the share of the query's words found in the claim.
pub type Hit = (String, String, String, String, f32);

/// Fast recall for hooks: the active scope's current beliefs, only those already embedded (no
/// document embedding on the hook path), the query embedded within 2 s, else lexical word overlap.
/// Lexical score = shared words (4+ letters) over the shorter side's word count.
/// `kinds`, when non-empty, keeps only beliefs of those kinds plus negative findings.
pub fn quick_recall(query: &str, kinds: &[&str], limit: usize) -> (Vec<Hit>, bool) {
    let dir = store_dir();
    let Ok(g) = crate::Graph::load_dir(&dir) else { return (Vec::new(), false) };
    let sg = crate::scoped_graph(&g, &crate::active_scopes());
    let defeated = sg.defeated();
    let current: Vec<&crate::Belief> = sg
        .current_content(&defeated)
        .into_iter()
        .filter(|b| kinds.is_empty() || b.aspects.negative || b.aspects.kind.as_deref().is_some_and(|k| kinds.contains(&k)))
        .collect();
    if current.is_empty() || query.trim().is_empty() {
        return (Vec::new(), false);
    }
    let kind_of = |b: &crate::Belief| b.aspects.kind.clone().unwrap_or_default();
    let oll = memory_embed::Ollama::from_env();
    let cache = memory_embed::load_cache(&dir, &oll.model);
    let semantic = oll.embed_within(&[format!("search_query: {query}")], 2).ok().and_then(|v| v.into_iter().next());
    let mut hits: Vec<Hit> = match &semantic {
        Some(qv) => current
            .iter()
            .filter_map(|b| cache.get(&b.id).map(|v| (b.id.clone(), b.slug.clone(), b.claim.clone(), kind_of(b), crate::cosine(qv, v))))
            .collect(),
        None => {
            let words: Vec<String> = query
                .to_lowercase()
                .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
                .filter(|w| w.len() >= 4)
                .map(str::to_string)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            if words.is_empty() {
                return (Vec::new(), false);
            }
            current
                .iter()
                .map(|b| {
                    let text = format!("{} {}", b.claim, b.slug).to_lowercase();
                    let n = words.iter().filter(|w| text.contains(w.as_str())).count();
                    // Overlap over the shorter side: a short claim inside a long error still scores.
                    let claim_words = text.split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() >= 4).count().max(1);
                    let denom = words.len().min(claim_words).max(1);
                    (b.id.clone(), b.slug.clone(), b.claim.clone(), kind_of(b), (n as f32 / denom as f32).min(1.0))
                })
                .filter(|h| h.4 > 0.0)
                .collect()
        }
    };
    hits.sort_by(|a, b| b.4.partial_cmp(&a.4).unwrap_or(std::cmp::Ordering::Equal));
    hits.truncate(limit);
    (hits, semantic.is_some())
}

/// Bookkeeping every event gets, before any feature looks at it.
fn record(ev: &Value, sess: &mut Session, st_pairs: &mut BTreeMap<String, u32>) {
    let now = iso_now();
    if sess.started.is_empty() {
        sess.started = now.clone();
    }
    sess.updated = now.clone();
    sess.cwd = s(ev, "cwd").to_string();
    let repo = crate::repo_id();
    if let Some(r) = &repo {
        if !sess.repos.contains(r) {
            for other in &sess.repos {
                let mut pair = [other.clone(), r.clone()];
                pair.sort();
                *st_pairs.entry(pair.join("|")).or_default() += 1;
            }
            sess.repos.push(r.clone());
        }
    }
    sess.repo = repo;
    sess.branch = crate::current_branch();
    match (s(ev, "hook_event_name"), s(ev, "tool_name")) {
        ("PostToolUse", "Bash") => {
            sess.tool_calls += 1;
            let cmd = ev.get("tool_input").map(|i| s(i, "command")).unwrap_or("");
            if cmd.contains("mem remember") || cmd.contains("mem plan resolve") {
                sess.last_mem_write = sess.tool_calls;
                sess.mem_writes += 1;
            }
            let key = command_key(cmd);
            let at = sess.tool_calls;
            for f in sess.failures.iter_mut().filter(|f| f.key == key && !f.passed) {
                f.passed = true;
                f.passed_at = at;
            }
        }
        ("PostToolUseFailure", tool) => {
            sess.tool_calls += 1;
            if ev.get("is_interrupt").and_then(Value::as_bool) == Some(true) {
                return;
            }
            let cmd = ev.get("tool_input").map(|i| s(i, "command")).unwrap_or("");
            let command = if tool == "Bash" { cmd.to_string() } else { tool.to_string() };
            sess.failures.push(Failure {
                key: command_key(&command),
                command: command.chars().take(300).collect(),
                first_line: first_error_line(s(ev, "error")),
                at: now,
                passed: false,
                passed_at: 0,
            });
            if sess.failures.len() > 50 {
                sess.failures.remove(0);
            }
        }
        ("PermissionDenied", tool) => {
            let input = ev.get("tool_input").cloned().unwrap_or(Value::Null);
            let what = ["command", "file_path", "url"].iter().map(|k| s(&input, k)).find(|v| !v.is_empty()).unwrap_or("").to_string();
            sess.denials.push(Denial { tool: tool.into(), what: what.chars().take(300).collect(), reason: s(ev, "reason").into(), at: now, at_call: sess.tool_calls });
        }
        ("SessionEnd", _) => sess.ended = Some(now),
        _ => {}
    }
}

/// Run one event through the plan hooks and every feature; the Claude Code reply, if any.
pub fn handle(ev: &Value) -> Option<String> {
    let event = s(ev, "hook_event_name").to_string();
    let session_id = s(ev, "session_id").to_string();
    let cfg = settings();
    let dir = store_dir();

    // A/B: under an experiment, the "off" arm runs every feature (so its state and budgets match)
    // but holds back what it would have said. Both arms log what fired, so `mem stats --by arm`
    // compares like with like. Plan leads are a write, not a nudge: they run in both arms.
    // `mem hook replay` runs past transcripts: no arm, and nothing goes in the real event log.
    let replaying = std::env::var("MEM_HOOK_REPLAY").is_ok();
    let arm = if replaying { String::new() } else { crate::analytics::arm() };
    let mut aev = crate::analytics::Event::start("hook");
    aev.set("event", event.clone());

    let mut contexts: Vec<String> = Vec::new();
    let mut block: Option<String> = None;
    let mut fired: Vec<&'static str> = Vec::new();
    match plan::handle(ev) {
        Some(Reply::Context(c)) => {
            fired.push("plan");
            contexts.push(c);
        }
        Some(Reply::Block(r)) => {
            fired.push("plan-block");
            block = Some(r);
        }
        None => {}
    }

    let mut st = load_state(&dir);
    let mut pairs = std::mem::take(&mut st.repo_pairs);
    let sess = st.sessions.entry(session_id.clone()).or_insert_with(|| Session { id: session_id.clone(), ..Session::default() });
    record(ev, sess, &mut pairs);
    let mut nudges: Vec<(&'static str, String)> = Vec::new();
    if cfg.failures {
        nudges.extend(failure::handle(ev, sess, &cfg).map(|c| ("failure", c)));
    }
    if cfg.stop || replaying {
        nudges.extend(stop::handle(ev, sess, &cfg).map(|c| ("stop", c)));
    }
    if event == "Stop" {
        sess.last_stop = sess.tool_calls;
    }
    if cfg.cwd {
        nudges.extend(cwd::handle(ev, sess, &cfg, &pairs).map(|c| ("cwd", c)));
    }
    if cfg.end {
        nudges.extend(end::handle(ev, sess, &cfg).map(|c| ("end", c)));
    }
    if cfg.recall {
        nudges.extend(recall::handle(ev, sess, &cfg).map(|c| ("recall", c)));
    }
    st.repo_pairs = pairs;
    save_state(&dir, &mut st);

    let held = arm == "off";
    for (name, c) in nudges {
        fired.push(name);
        if !held {
            contexts.push(c);
        }
    }
    aev.set("fired", fired.clone());
    aev.set("held", held && fired.iter().any(|f| !f.starts_with("plan")));
    aev.set("chars", contexts.iter().map(|c| c.len()).sum::<usize>());
    if event == "SessionStart" && !replaying {
        export_session(&session_id);
    }
    // Only log hook calls that did something, plus session starts (the denominator).
    if replaying || (fired.is_empty() && event != "SessionStart") {
        aev.discard();
    } else {
        aev.finish();
    }

    if let Some(reason) = block {
        return Some(json!({"decision": "block", "reason": reason}).to_string());
    }
    if contexts.is_empty() {
        return None;
    }
    let ctx = contexts.join("\n\n");
    match event.as_str() {
        "SessionStart" | "PostToolUse" | "PostToolUseFailure" | "UserPromptSubmit" | "Stop" | "PermissionDenied" | "CwdChanged" => {
            Some(json!({"hookSpecificOutput": {"hookEventName": event, "additionalContext": ctx}}).to_string())
        }
        _ => None,
    }
}

/// SessionStart: hand the session id to every later `mem` call in this session, through the env
/// file Claude Code sources before each Bash command. Analytics groups and arms by it.
fn export_session(id: &str) {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return;
    }
    if let Ok(path) = std::env::var("CLAUDE_ENV_FILE") {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            use std::io::Write;
            let _ = writeln!(f, "export MEM_SESSION={id}");
        }
    }
}

/// `mem hook` (and its older name `mem plan hook`): one event on stdin, the reply on stdout.
/// Never fails: bad input, a missing store or any error here exits 0 with nothing printed.
pub fn cmd_hook() {
    let mut raw = String::new();
    if std::io::stdin().read_to_string(&mut raw).is_err() {
        return;
    }
    let Ok(ev) = serde_json::from_str::<Value>(&raw) else { return };
    // The hook runs outside the session's shell: its session id is the event's.
    if let Some(id) = ev.get("session_id").and_then(Value::as_str).filter(|v| !v.is_empty()) {
        std::env::set_var("MEM_SESSION", id);
    }
    // CwdChanged: the session is in the new folder now.
    if let Some(cwd) = ev.get("new_cwd").or_else(|| ev.get("cwd")).and_then(Value::as_str) {
        let _ = std::env::set_current_dir(cwd);
    }
    if let Some(out) = handle(&ev) {
        println!("{out}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_keys() {
        assert_eq!(command_key("git push origin main --force"), "git push");
        assert_eq!(command_key("cd /x && RUST_LOG=1 cargo test -p memory-cli"), "cargo test");
        assert_eq!(command_key("./run.sh a b"), "./run.sh");
        assert_eq!(command_key("npm run build"), "npm run");
    }

    #[test]
    fn budgets() {
        let mut s = Session::default();
        assert!(s.try_nudge("a", 2));
        assert!(!s.try_nudge("a", 2));
        assert!(s.try_nudge("b", 2));
        assert!(!s.try_nudge("c", 2));
        assert_eq!(s.fresh(["x".to_string(), "y".to_string()]), ["x", "y"]);
        assert!(s.fresh(["x".to_string()]).is_empty());
    }

    #[test]
    fn error_lines() {
        assert_eq!(first_error_line("Exit code 1\n\nError: Cannot find module 'express'"), "Error: Cannot find module 'express'");
    }
}
