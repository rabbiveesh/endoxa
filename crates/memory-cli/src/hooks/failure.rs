//! Failure recall: when a tool fails or auto mode blocks an action, show what endoxa already knows
//! about it, at the moment Claude hits it.
//!
//! - **PostToolUseFailure.** Query = the command's key (`cargo test`) + the first meaningful error
//!   line, with paths, numbers and hashes stripped. Recall in the active scope; a strong hit (two at
//!   most) comes back as context. Warnings, rules, procedures and negative findings ("tried X, failed
//!   because…") clear a slightly lower bar than other beliefs.
//! - **PermissionDenied.** Query = what it touched plus the classifier's specific reason, with its
//!   boilerplate stripped (bracketed categories, safety-check preamble), which otherwise made every
//!   denial match the same belief. A hit is
//!   shown the same way. No hit means the workaround Claude finds next is new knowledge, so it gets
//!   one nudge to remember it (budgeted like every nudge).
//!
//! Every belief is shown at most once per session; interrupts and benign failures (harness errors,
//! rejections, nothing-found exits) are ignored; a miss is silent.
//!
//! Calibrated 2026-12-16 on 40 real sessions (256 failures): with nomic, unrelated text scores
//! 0.60–0.70 and only 0.75+ was reliably relevant. `quick_recall` adds the rest: 3+ content words
//! in the query, a margin over the next hits, 3+ shared words lexically. Round 2 (80 sessions, bar
//! 0.75 with the margin): 15 surfaced, ~11 relevant; the 0.70–0.75 band was ~50% relevant, so with
//! the margin rule in place the bar is 0.72. Those are nomic's numbers; each model has its own in
//! `memory_embed::Tuning`.

use super::{first_error_line, quick_recall, HookSettings, Hit, Session};
use crate::plan::s;
use crate::route::say;
use serde_json::Value;

/// The share of words a hit needs when embeddings didn't answer (their bar is `Tuning::failure_bar`),
/// and how much lower that is for beliefs written to be acted on.
const LEXICAL_BAR: f32 = 0.5;
const TRAP_BONUS: f32 = 0.04;
const TRAP_KINDS: &[&str] = &["warning", "rule", "procedure"];

pub fn handle(ev: &Value, sess: &mut Session, cfg: &HookSettings) -> Option<String> {
    match s(ev, "hook_event_name") {
        "PostToolUseFailure" => {
            if ev.get("is_interrupt").and_then(Value::as_bool) == Some(true) {
                return None;
            }
            let tool = s(ev, "tool_name");
            let input = ev.get("tool_input").cloned().unwrap_or(Value::Null);
            if super::benign_failure(if tool == "Bash" { s(&input, "command") } else { tool }, s(ev, "error")) {
                super::note("failure_skip", "benign");
                return None;
            }
            let what = if tool == "Bash" { super::command_key(s(&input, "command")) } else { tool.to_string() };
            let query = format!("{what} {}", scrub(&first_error_line(s(ev, "error"))));
            let hits = strong(&query, sess);
            (!hits.is_empty()).then(|| render("endoxa remembers something about this failure:", &hits))
        }
        "PermissionDenied" => {
            let input = ev.get("tool_input").cloned().unwrap_or(Value::Null);
            let what = ["command", "file_path", "url"].iter().map(|k| s(&input, k)).find(|v| !v.is_empty()).unwrap_or("");
            let query = format!("{} {}", scrub(what), scrub(&strip_boilerplate(s(ev, "reason"))));
            let hits = strong(&query, sess);
            if !hits.is_empty() {
                return Some(render("Auto mode blocked this. endoxa remembers:", &hits));
            }
            sess.try_nudge("denial-workaround", cfg.cap).then(|| {
                format!(
                    "Auto mode blocked this, and endoxa has nothing on it. If you find another way to get it done, \
                     {} so the next session doesn't hit the same block.",
                    say("`mem remember` the workaround (one claim, --kind procedure)", "save the workaround with endoxa's `remember` tool (one claim, kind procedure)")
                )
            })
        }
        _ => None,
    }
}

/// Hits above the bar, not yet shown this session (marks them shown); two at most.
fn strong(query: &str, sess: &mut Session) -> Vec<Hit> {
    let (hits, semantic) = quick_recall(query, &[], 6);
    let (bar, bonus) = semantic.map_or((LEXICAL_BAR, TRAP_BONUS), |t| (t.failure_bar, t.hook_bonus));
    if let Some(top) = hits.first() {
        super::note("top", (top.4 * 1000.0).round() / 1000.0);
    }
    let passing: Vec<Hit> = hits
        .into_iter()
        .filter(|h| h.4 >= bar - if TRAP_KINDS.contains(&h.3.as_str()) { bonus } else { 0.0 })
        .collect();
    let fresh = sess.fresh(passing.iter().map(|h| h.0.clone()));
    let shown: Vec<Hit> = passing.into_iter().filter(|h| fresh.contains(&h.0)).take(2).collect();
    super::note("surfaced", shown.iter().map(|h| h.0.clone()).collect::<Vec<_>>());
    shown
}

fn render(head: &str, hits: &[Hit]) -> String {
    let mut out = head.to_string();
    for (_, slug, claim, kind, _) in hits {
        let tag = if kind.is_empty() || kind == "finding" { String::new() } else { format!(" ({kind})") };
        out.push_str(&format!("\n- [{slug}]{tag} {}", crate::truncate(claim, 220)));
    }
    out.push_str(say("\n(mem expand <slug> for its context)", "\n(endoxa's `expand` tool shows its context)"));
    out
}

/// The classifier's reason without its shared framing: `[Category]` tags and the stock sentences
/// every denial carries. What's left is the part about this action.
pub fn strip_boilerplate(reason: &str) -> String {
    let mut out = String::new();
    let mut depth = 0;
    for c in reason.chars() {
        match c {
            '[' => depth += 1,
            ']' if depth > 0 => depth -= 1,
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out.split(['.', '\n'])
        .map(str::trim)
        .filter(|sentence| {
            let l = sentence.to_lowercase();
            !(l.contains("auto mode") || l.contains("safety") || l.contains("classifier") || l.contains("permission") || l.contains("not allowed"))
        })
        .collect::<Vec<_>>()
        .join(". ")
}

/// Words every error has, which would make any two errors look alike.
const NOISE: &[&str] = &[
    "error", "errors", "failed", "failure", "fail", "cannot", "could", "with", "from", "this", "that", "exit", "code",
    "thread", "main", "panicked", "warning", "file", "found", "unable", "while", "when", "irreversible", "local",
    "destruction", "destructive", "unwanted", "actions", "action",
];

/// Drop what makes two occurrences of the same error look different (paths, numbers, hex, quotes)
/// and the words every error shares.
pub fn scrub(line: &str) -> String {
    line.split_whitespace()
        .filter(|w| !w.contains('/') && !w.chars().any(|c| c.is_ascii_digit()))
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '-'))
        .filter(|w| !w.is_empty() && !NOISE.contains(&w.to_lowercase().as_str()))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_keeps_the_words() {
        assert_eq!(scrub("Error: Cannot find module 'express' at /app/x.js:12"), "find module express at");
        assert_eq!(scrub("thread 'main' panicked at 0x7ffe: 42"), "at");
    }

    #[test]
    fn denial_boilerplate_is_stripped() {
        assert_eq!(strip_boilerplate("[Irreversible Local Destruction] delete build directory"), "delete build directory");
        assert_eq!(strip_boilerplate("Auto mode blocked this action. Deletes the production bucket"), "Deletes the production bucket");
    }
}
