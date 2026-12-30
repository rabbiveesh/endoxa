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
//! | `stop` | Stop | `stop` (on; its fail-pass signal is `failpass`, off) |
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
    /// The end-of-turn fail→pass signal. Off: after four calibration rounds it was right about
    /// 1 time in 4 and spent the cap that discovery needed. `MEM_HOOKS_FAILPASS=true`.
    pub failpass: bool,
    /// Nudges per session, across all signals.
    pub cap: u32,
}

impl Default for HookSettings {
    fn default() -> Self {
        HookSettings { failures: true, stop: true, cwd: true, end: true, recall: false, failpass: false, cap: 2 }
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
    /// A later run of the same key succeeded, after at least one edit.
    pub passed: bool,
    /// Bash-call count when it passed.
    pub passed_at: u32,
    /// The session's edit count when it failed.
    pub edits_at: u32,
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
    /// Edit/Write calls seen.
    pub edits: u32,
    /// signal → times fired this session.
    pub nudges: BTreeMap<String, u32>,
    /// Belief ids already put in front of Claude this session (shown once).
    pub shown: BTreeSet<String>,
    pub ended: Option<String>,
    /// How it began: startup, resume, clear, compact or fork, as its first SessionStart said.
    pub source: String,
    /// `/clear` ended it, and the session that took its place hasn't started yet.
    pub cleared: bool,
    /// The session `/clear` ended to start this one. The same Claude Code goes on, with the same
    /// local server, so it keeps that one's arm.
    pub follows: Option<String>,
    pub arm: Option<String>,
    /// It has called a tool other than endoxa's own.
    pub worked: bool,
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

/// Segments of a shell line that set things up rather than do the work, and shell keywords.
const SETUP: &[&str] = &[
    "cd", "pushd", "popd", "export", "set", "source", ".", "sleep", "true", "false", "echo", "printf", "unset",
    "do", "done", "then", "fi", "else", "elif", "esac", "for", "while", "until", "if", "case", "{", "}", "(", ")",
];

/// Commands that only read: they fail when what they look for isn't there, and passing later
/// teaches nothing. Not used as a command's key.
const READ_ONLY: &[&str] = &[
    "ls", "cat", "head", "tail", "grep", "rg", "find", "fd", "cut", "awk", "sed", "wc", "sort", "uniq", "tee", "less",
    "file", "stat", "du", "df", "which", "type", "pwd", "tr", "jq", "xargs", "column", "tree", "diff", "readlink",
    "nvidia-smi", "pactl", "ps", "pgrep", "lsof", "env", "printenv", "uname", "id", "whoami", "hostname", "date", "ip",
    "ss", "netstat", "test", "[",
];

/// Programs whose key needs a third word (`docker compose up`, `gh pr create`).
const THREE_WORD: &[&str] = &["docker", "gh", "kubectl", "k", "podman", "aws", "gcloud"];
/// Programs keyed by where they go: `ssh host`, `curl host`.
const BY_TARGET: &[&str] = &["ssh", "scp", "rsync", "curl", "wget", "http", "xh"];

/// Drop heredoc bodies: everything from a `<<WORD` line through the line that is just WORD.
fn strip_heredocs(cmd: &str) -> String {
    let mut out = String::new();
    let mut end: Option<String> = None;
    for line in cmd.lines() {
        if let Some(e) = &end {
            if line.trim() == e {
                end = None;
            }
            continue;
        }
        if let Some(at) = line.find("<<") {
            let word: String = line[at + 2..]
                .trim_start_matches(['-', '~'])
                .trim_start()
                .chars()
                .take_while(|c| !c.is_whitespace() && *c != ';' && *c != ')')
                .collect();
            let word = word.trim_matches(['\'', '"']).to_string();
            if !word.is_empty() && word.chars().all(|c| c.is_alphanumeric() || c == '_') {
                out.push_str(&line[..at]);
                out.push('\n');
                end = Some(word);
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn program(seg: &str) -> &str {
    seg.split_whitespace()
        .find(|t| !t.contains('=') || t.starts_with('-'))
        .unwrap_or("")
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '(' | ')' | '$'))
}

/// Blank out quoted strings ('…' and "…"), which can hold newlines, `;` and `|` (commit messages,
/// `-c` scripts) that would otherwise split into fake commands.
fn blank_quotes(cmd: &str) -> String {
    let mut out = String::with_capacity(cmd.len());
    let mut quote: Option<char> = None;
    let mut prev = ' ';
    for c in cmd.chars() {
        match quote {
            Some(q) if c == q && (q == '\'' || prev != '\\') => {
                quote = None;
                out.push(c);
            }
            Some(_) => {}
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                out.push(c);
            }
            None => out.push(c),
        }
        prev = c;
    }
    out
}

/// Interpreters whose key needs the script: `python3 a.py` and `python3 b.py` are different work.
const INTERPRETERS: &[&str] = &["python", "python3", "node", "bash", "sh", "zsh", "ruby", "perl", "deno", "bun", "uv"];

fn short_hash(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:06x}", h & 0xff_ffff)
}

/// The command segments of a shell line: heredoc bodies removed, split on `;`, `|`, `&&`, `||`
/// and newlines, without setup segments and shell keywords.
pub fn segments(cmd: &str) -> Vec<String> {
    // Redirects (`2>&1`, `&>`) aren't separators.
    let cmd = blank_quotes(&strip_heredocs(cmd)).replace(">&", ">").replace("&>", ">");
    cmd.split(['\n', ';', '|', '&'])
        .map(|seg| {
            // `do make x`, `then cargo test`: the keyword opens a body that is a command itself
            let mut seg = seg.trim();
            while let Some(rest) = ["do ", "then ", "else ", "{ ", "( "].iter().find_map(|k| seg.strip_prefix(k)) {
                seg = rest.trim_start();
            }
            seg
        })
        .filter(|seg| {
            let first = program(seg);
            !first.is_empty() && !SETUP.contains(&first) && !first.starts_with('#')
        })
        .map(str::to_string)
        .collect()
}

/// `git push origin main --force` → `git push`; `cargo test -p x` → `cargo test`; `./run.sh a` → `./run.sh`.
/// Keyed on the last segment that does work: `cd x; cargo test | tail` → `cargo test`. A line of
/// setup and read-only commands (`ls`, `grep`, `sed`…) keys as "", which never matches.
pub fn command_key(cmd: &str) -> String {
    let segs = segments(cmd);
    let base = |seg: &str| program(seg).rsplit('/').next().unwrap_or("").to_string();
    let Some(last) = segs.iter().rev().find(|seg| !READ_ONLY.contains(&base(seg).as_str())) else {
        return String::new();
    };
    let toks: Vec<&str> = last.split_whitespace().filter(|t| !t.contains('=') || t.starts_with('-')).collect();
    let prog = program(last);
    // A key starts like a command: not a flag, a variable, or a stray paren.
    let raw = toks.first().copied().unwrap_or("");
    if !raw.starts_with(|c: char| c.is_alphanumeric() || c == '.' || c == '/' || c == '~' || c == '_') || raw.contains(')') {
        return String::new();
    }
    if BY_TARGET.contains(&prog) {
        let target = toks.iter().skip(1).find(|t| !t.starts_with('-') && (t.contains('@') || t.contains('.') || t.contains(':')));
        let host = target.map(|t| {
            let t = t.trim_matches(|c: char| c == '"' || c == '\'');
            let t = t.split("://").last().unwrap_or(t);
            t.split(['/', ':']).next().unwrap_or(t).rsplit('@').next().unwrap_or(t).to_string()
        });
        return match host {
            Some(h) if !h.is_empty() => format!("{prog} {h}"),
            _ => prog.to_string(),
        };
    }
    if INTERPRETERS.contains(&prog) {
        // the script file, else (heredoc, -c, stdin) a hash of the whole line
        if let Some(script) = toks.iter().skip(1).find(|t| !t.starts_with('-') && (t.contains('.') || t.contains('/'))) {
            let name = script.rsplit('/').next().unwrap_or(script);
            return format!("{prog} {name}");
        }
        return format!("{prog} #{}", short_hash(cmd));
    }
    let mut key: Vec<&str> = Vec::new();
    for t in toks {
        if key.is_empty() {
            key.push(t);
            continue;
        }
        let max = if THREE_WORD.contains(&key[0]) { 3 } else { 2 };
        if t.starts_with(['-', '"', '\'', '$']) || t.contains('/') || t.contains('.') || key.len() >= max || key[0].contains('/') {
            break;
        }
        key.push(t);
    }
    key.join(" ")
}

/// Failures that teach nothing: harness errors (`<tool_use_error>`), the user or a classifier
/// saying no, an interrupt, and the exits that mean "nothing found" (`grep`, `pgrep`, `test`,
/// `which`, `diff`… exiting 1, or any exit 1 with no output).
pub fn benign_failure(cmd: &str, err: &str) -> bool {
    let e = err.trim();
    let lower = e.to_lowercase();
    if e.is_empty()
        || lower.contains("<tool_use_error>")
        || lower.contains("doesn't want to proceed")
        || lower.contains("user rejected")
        || lower.contains("was rejected")
        || lower.contains("permission") && lower.contains("denied") && (lower.contains("auto") || lower.contains("classifier"))
        || lower.contains("auto mode") && lower.contains("classifier")
        || lower.contains("interrupted by user")
    {
        return true;
    }
    let body: Vec<&str> = e.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("Exit code")).collect();
    let exit1 = e.lines().any(|l| l.trim() == "Exit code 1");
    if exit1 && body.is_empty() {
        return true;
    }
    let probe = segments(cmd).iter().any(|seg| {
        matches!(
            seg.split_whitespace().next(),
            Some("grep" | "rg" | "pgrep" | "test" | "[" | "which" | "diff" | "cmp" | "ls" | "find" | "command" | "type" | "pidof")
        )
    });
    exit1 && probe && body.len() <= 2
}

/// Words that carry meaning for a lookup: 4+ letters, not shell/log filler.
pub fn content_words(text: &str) -> Vec<String> {
    const FILLER: &[&str] = &[
        "exit", "code", "error", "errors", "failed", "failure", "with", "from", "that", "this", "file", "line", "into",
        "have", "been", "were", "will", "would", "could", "should", "there", "their", "your", "when", "what", "which",
        "command", "status", "found", "unable", "cannot", "could", "does", "make", "sudo", "true", "false", "null",
    ];
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .filter(|w| w.len() >= 4 && !FILLER.contains(w) && !w.chars().all(|c| c.is_ascii_digit() || c == '-'))
        .map(str::to_string)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The first line of a tool error that says something (skips `Exit code N` and blanks).
pub fn first_error_line(err: &str) -> String {
    err.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("Exit code"))
        .map(|l| l.chars().take(200).collect())
        .unwrap_or_default()
}

use memory_embed::Tuning;

/// A recall hit for a hook: (id, slug, claim, kind, score). Score is cosine similarity when
/// embeddings answered in time, else the share of the query's words found in the claim.
pub type Hit = (String, String, String, String, f32);

/// Below this many content words a query matches everything (calibration, 2026-12-16).
pub const MIN_QUERY_WORDS: usize = 3;
/// Lexical hits need this many shared content words.
pub const MIN_SHARED: usize = 3;

/// Fast recall for hooks: the active scope's current beliefs, only those already embedded (no
/// document embedding on the hook path), the query embedded within 2 s, else lexical word overlap.
/// Queries with fewer than MIN_QUERY_WORDS content words return nothing. Semantic hits must beat
/// the mean of the rest of the top six by the model's margin: with nomic, unrelated text sits at 0.60–0.70,
/// and a few "hub" beliefs score high against everything. Also returns that model's thresholds, None when
/// the scores are shares of words. Lexical score = shared content words over the query's
/// content words, and a hit needs MIN_SHARED of them.
/// `kinds`, when non-empty, keeps only beliefs of those kinds plus negative findings.
pub fn quick_recall(query: &str, kinds: &[&str], limit: usize) -> (Vec<Hit>, Option<Tuning>) {
    let words = content_words(query);
    if words.len() < MIN_QUERY_WORDS {
        note("mode", "skipped");
        return (Vec::new(), None);
    }
    // A thin client of a hosted store asks the server, which has the store and embeddings.
    if let Some(base) = crate::client::url() {
        let (hits, semantic) = crate::client::quick_recall(&base, query, kinds, limit);
        note("mode", if semantic.is_some() { "semantic" } else { "lexical" });
        note("remote", true);
        return (hits, semantic);
    }
    quick_recall_in(&crate::active_scopes(), query, kinds, limit)
}

/// `quick_recall` over the given scope tags (the server's side of a client's hook recall).
pub fn quick_recall_in(scopes: &[String], query: &str, kinds: &[&str], limit: usize) -> (Vec<Hit>, Option<Tuning>) {
    let words = content_words(query);
    if words.len() < MIN_QUERY_WORDS {
        return (Vec::new(), None);
    }
    let dir = store_dir();
    let Ok(g) = memory_store::load(&dir) else { return (Vec::new(), None) };
    let sg = crate::scoped_graph(&g, scopes);
    let defeated = sg.defeated();
    let current: Vec<&crate::Belief> = sg
        .current_content(&defeated)
        .into_iter()
        .filter(|b| kinds.is_empty() || b.aspects.negative || b.aspects.kind.as_deref().is_some_and(|k| kinds.contains(&k)))
        .collect();
    if current.is_empty() {
        return (Vec::new(), None);
    }
    let kind_of = |b: &crate::Belief| b.aspects.kind.clone().unwrap_or_default();
    let emb = memory_embed::Embedder::from_env();
    let cache = memory_store::open(&dir).vectors(emb.model());
    let semantic = emb.query(query, std::time::Duration::from_secs(2)).ok();
    let mut hits: Vec<Hit> = match &semantic {
        Some(qv) => current
            .iter()
            .filter_map(|b| cache.get(&b.id).map(|v| (b.id.clone(), b.slug.clone(), b.claim.clone(), kind_of(b), crate::cosine(qv, v))))
            .collect(),
        None => current
            .iter()
            .filter_map(|b| {
                let text = format!("{} {}", b.claim, b.slug.replace('-', " ")).to_lowercase();
                let n = words.iter().filter(|w| text.contains(w.as_str())).count();
                (n >= MIN_SHARED).then(|| (b.id.clone(), b.slug.clone(), b.claim.clone(), kind_of(b), n as f32 / words.len() as f32))
            })
            .collect(),
    };
    hits.sort_by(|a, b| b.4.partial_cmp(&a.4).unwrap_or(std::cmp::Ordering::Equal));
    if semantic.is_some() && hits.len() > 1 {
        let rest: Vec<f32> = hits.iter().skip(1).take(5).map(|h| h.4).collect();
        let floor = rest.iter().sum::<f32>() / rest.len() as f32 + emb.tuning().margin;
        hits.retain(|h| h.4 >= floor);
    }
    hits.truncate(limit);
    for h in &mut hits {
        if let Some(b) = sg.by_id(&h.0) {
            h.1 = sg.name(b).to_string();
            if let Some(x) = crate::settle::users_to_settle(&sg, &defeated, std::iter::once(h.0.as_str())).first() {
                let rival = if x["theirs"]["id"] == h.0.as_str() { "against" } else { "theirs" };
                // Ahead of the claim, which is cut to fit.
                let age = if x["newer"] == h.0.as_str() { "newer than" } else { "older than" };
                h.2 = format!("(contradicts [{}], and is {age} it; go by the newer and ask the user afterwards) {}", x[rival]["name"].as_str().unwrap_or("?"), h.2);
            }
        }
    }
    note("mode", if semantic.is_some() { "semantic" } else { "lexical" });
    (hits, semantic.map(|_| emb.tuning()))
}

/// The session a local server started for `session` speaks to now (another one after a `/clear`), and the
/// folder it is in.
pub fn whereabouts(dir: &Path, session: &str) -> (String, Option<String>) {
    let st = load_state(dir);
    let mut now = session.to_string();
    for _ in 0..st.sessions.len() {
        match st.sessions.values().find(|x| !now.is_empty() && x.follows.as_deref() == Some(now.as_str())) {
            Some(next) => now = next.id.clone(),
            None => break,
        }
    }
    let cwd = st.sessions.get(&now).map(|x| x.cwd.clone()).filter(|c| !c.is_empty());
    (now, cwd)
}

/// A `/clear` gives the conversation a new id: tie it to the one it replaced, whose arm it keeps.
fn follow(st: &mut HookState, id: &str, cwd: &str, experiment: &str) {
    let Some(old) = st.sessions.values_mut().filter(|x| x.cleared && x.id != id && x.cwd == cwd).max_by(|a, b| a.ended.cmp(&b.ended)) else { return };
    old.cleared = false;
    let (was, arm) = (old.id.clone(), old.arm.clone().unwrap_or_else(|| crate::analytics::arm_for(&old.id, experiment)));
    let new = st.sessions.entry(id.to_string()).or_insert_with(|| Session { id: id.to_string(), ..Session::default() });
    new.follows = Some(was);
    new.arm = Some(arm).filter(|a| !a.is_empty());
}

/// Whether the transcript shows a tool call that isn't about endoxa itself. A session that only talked
/// says nothing about how memory is used, and one that only recalled mustn't count for having recalled.
fn did_work(transcript: &str) -> bool {
    use std::io::BufRead;
    let Ok(f) = std::fs::File::open(transcript) else { return false };
    std::io::BufReader::new(f).lines().map_while(Result::ok).filter(|l| l.contains("\"tool_use\"")).any(|l| {
        let v: Value = serde_json::from_str(&l).unwrap_or_default();
        v["message"]["content"].as_array().into_iter().flatten().filter(|c| c["type"] == "tool_use").any(|c| {
            let name = s(c, "name");
            match name {
                "ToolSearch" => false,
                "Bash" => segments(s(&c["input"], "command")).iter().any(|seg| program(seg).rsplit('/').next() != Some("mem")),
                _ => !(name.starts_with("mcp__") && name.contains("endoxa")),
            }
        })
    })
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
        ("PostToolUse", "Edit" | "Write" | "MultiEdit" | "NotebookEdit") => sess.edits += 1,
        ("PostToolUse", "Bash") => {
            sess.tool_calls += 1;
            let cmd = ev.get("tool_input").map(|i| s(i, "command")).unwrap_or("");
            if cmd.contains("mem remember") || cmd.contains("mem plan resolve") {
                sess.last_mem_write = sess.tool_calls;
                sess.mem_writes += 1;
            }
            // A pass counts only after a change: a retry that passes on its own taught nothing.
            let key = command_key(cmd);
            let at = sess.tool_calls;
            let edits = sess.edits;
            for f in sess.failures.iter_mut().filter(|f| !key.is_empty() && f.key == key && !f.passed && edits > f.edits_at) {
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
            if benign_failure(&command, s(ev, "error")) {
                return;
            }
            sess.failures.push(Failure {
                edits_at: sess.edits,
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
        ("PostToolUse", t) if t.contains("endoxa") && t.ends_with("__remember") => {
            sess.tool_calls += 1;
            sess.last_mem_write = sess.tool_calls;
            sess.mem_writes += 1;
        }
        ("SessionStart", _) if sess.source.is_empty() => sess.source = s(ev, "source").to_string(),
        ("Stop", _) if !sess.worked => sess.worked = did_work(s(ev, "transcript_path")),
        ("SessionEnd", _) => {
            sess.cleared = s(ev, "reason") == "clear";
            sess.ended = Some(now);
        }
        _ => {}
    }
}

thread_local! {
    static NOTES: std::cell::RefCell<serde_json::Map<String, Value>> = std::cell::RefCell::new(serde_json::Map::new());
}

/// A feature's detail for this call's analytics line (`hook` event): what it surfaced (ids,
/// scores), what it skipped and why. Ids and numbers only, never text.
pub fn note(key: &str, v: impl Into<Value>) {
    NOTES.with(|n| {
        n.borrow_mut().insert(key.to_string(), v.into());
    });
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
    let mut st = load_state(&dir);
    if event == "SessionStart" && s(ev, "source") == "clear" {
        follow(&mut st, &session_id, s(ev, "cwd"), &crate::load_settings().analytics.experiment);
    }
    if let Some(a) = st.sessions.get(&session_id).and_then(|x| x.arm.clone()) {
        std::env::set_var("MEM_ARM", a); // this process's own: the log line, and the wording below
    }
    let arm = if replaying { String::new() } else { crate::analytics::arm() };
    let surface = !replaying && crate::route::testing();
    crate::route::hook_speaks_tools(surface && arm == "mcp");
    let mut aev = crate::analytics::Event::start("hook");
    aev.set("event", event.clone());

    let mut contexts: Vec<String> = Vec::new();
    let mut block: Option<String> = None;
    let mut fired: Vec<&'static str> = Vec::new();
    // Under the surface test the instructions come from here instead of CLAUDE.md, in the arm's words.
    if surface && !arm.is_empty() && matches!(event.as_str(), "SessionStart" | "SubagentStart") {
        fired.push("instructions");
        contexts.push(crate::route::instructions());
    }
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
    match event.as_str() {
        "SessionStart" => note("source", s(ev, "source")),
        "Stop" => note("worked", sess.worked),
        _ => {}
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
    let notes = NOTES.with(|n| std::mem::take(&mut *n.borrow_mut()));
    let noted = !notes.is_empty();
    for (k, v) in notes {
        aev.set(&k, v);
    }
    aev.set("fired", fired.clone());
    aev.set("held", held && fired.iter().any(|f| !f.starts_with("plan")));
    aev.set("chars", contexts.iter().map(|c| c.len()).sum::<usize>());
    if event == "SessionStart" && !replaying {
        export_session(&session_id, st.sessions.get(&session_id).and_then(|x| x.arm.as_deref()));
        memory_embed::Embedder::from_env().warm();
    }
    // Log hook calls that did or considered something, plus session starts (the denominator).
    if replaying || (fired.is_empty() && !noted && event != "SessionStart") {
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
        "SessionStart" | "SubagentStart" | "PostToolUse" | "PostToolUseFailure" | "UserPromptSubmit" | "Stop" | "PermissionDenied" | "CwdChanged" => {
            Some(json!({"hookSpecificOutput": {"hookEventName": event, "additionalContext": ctx}}).to_string())
        }
        _ => None,
    }
}

/// SessionStart: hand the session id to every later `mem` call in this session, through the env
/// file Claude Code sources before each Bash command. Analytics groups and arms by it.
fn export_session(id: &str, arm: Option<&str>) {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return;
    }
    if let Ok(path) = std::env::var("CLAUDE_ENV_FILE") {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            use std::io::Write;
            let _ = writeln!(f, "export MEM_SESSION={id}");
            if let Some(a) = arm.filter(|a| a.chars().all(|c| c.is_ascii_alphanumeric())) {
                let _ = writeln!(f, "export MEM_ARM={a}");
            }
        }
    }
}

/// `mem hook` (and its older name `mem plan hook`): one event on stdin, the reply on stdout.
/// Never fails: bad input, a missing store or any error here exits 0 with nothing printed.
pub fn cmd_hook() {
    // Inside endoxa's own `claude -p` model call (prejudge, judge, ask): not a session. Stay out
    // entirely, so it neither counts in `mem stats` nor gets context injected into the judgment.
    if std::env::var_os(memory_embed::CHILD_ENV).is_some() {
        return;
    }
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
        assert_eq!(command_key("cd dir; cargo test 2>&1 | tail -5"), "cargo test");
        assert_eq!(command_key("cd /x\nexport A=1\nmake check"), "make check");
        assert_eq!(command_key("cd /x && sleep 3"), "");
        assert_eq!(command_key("git status || true"), "git status");
        assert_eq!(command_key("ls -la build"), "");
        assert_eq!(command_key("cat > x.py <<'EOF'\nimport os\nprint(os)\nEOF\npython3 x.py"), "python3 x.py");
        assert_ne!(command_key("python3 - <<'EOF'\nprint(1)\nEOF"), command_key("python3 - <<'EOF'\nprint(2)\nEOF"));
        assert_eq!(command_key("for f in a b; do make \"$f\"; done\""), "make");
        assert_eq!(command_key("sed -i '' -n '1p' f"), "");
        assert_eq!(command_key("/usr/bin/grep -r x ."), "");
        assert_eq!(command_key("$A shell"), "");
        assert_eq!(command_key("ls ~/.cargo/registry/src/*/)"), "");
        assert_eq!(command_key("ssh -p 22 veesh@mac.local 'uptime'"), "ssh mac.local");
        assert_eq!(command_key("curl -s https://api.example.com/v1/x"), "curl api.example.com");
        assert_eq!(command_key("docker compose up -d"), "docker compose up");
        assert_eq!(command_key("nvidia-smi"), "");
        assert_eq!(command_key("git commit -m \"fix: x\n\n_🤖 Addressed review\" && git push"), "git push");
        assert_eq!(command_key("for f in *.md; do\n  wc -l $f\ndone"), "");
        assert_eq!(command_key("sed -i 's/a/b/' f && make test"), "make test");
    }

    #[test]
    fn benign_failures() {
        assert!(benign_failure("grep -r foo .", "Exit code 1"));
        assert!(benign_failure("pgrep ollama", "Exit code 1\n"));
        assert!(benign_failure("Bash", "<tool_use_error>Blocked: sleep</tool_use_error>"));
        assert!(benign_failure("rm x", "The user doesn't want to proceed with this tool use."));
        assert!(!benign_failure("cargo test", "Exit code 101\nerror[E0425]: cannot find value `x`"));
        assert!(!benign_failure("grep -r foo .", "Exit code 2\ngrep: bad regex"));
    }

    #[test]
    fn short_queries_find_nothing() {
        assert!(content_words("git status").len() < MIN_QUERY_WORDS);
        assert!(content_words("Exit code 1: sudo cp").len() < MIN_QUERY_WORDS);
        assert!(content_words("connection refused to postgres pool on port 5432").len() >= MIN_QUERY_WORDS);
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
