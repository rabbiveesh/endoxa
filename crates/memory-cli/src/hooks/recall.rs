//! Opt-in experiment: recall on every typed prompt (`hooks.recall = true` / `MEM_HOOKS_RECALL=true`).
//!
//! UserPromptSubmit runs a fast recall over the prompt (cached vectors, a 2 s query embed, lexical
//! fallback) and attaches up to three current beliefs that clear the bar, each once per session.
//! `rule` beliefs clear a slightly lower bar. A miss attaches nothing.
//!
//! The event also fires for scheduled tasks, subagent reports and cross-session messages; those
//! arrive wrapped in tags, so prompts that start with `<` are skipped, as are slash commands and
//! very short prompts. Pasted blocks are cut from the query.
//!
//! Every attachment is logged to `.hook-metrics.jsonl` (belief ids and scores, never prompt text),
//! so sessions with and without it can be compared on the laptop: how often an attached belief is
//! acted on, versus how often Claude ran `mem recall` itself.

use super::{quick_recall, HookSettings, Session};
use crate::plan::s;
use serde_json::{json, Value};
use std::io::Write;

const SEMANTIC_BAR: f32 = 0.6;
const LEXICAL_BAR: f32 = 0.5;
const RULE_BONUS: f32 = 0.04;
const MAX: usize = 3;
pub const METRICS_FILE: &str = ".hook-metrics.jsonl";

pub fn handle(ev: &Value, sess: &mut Session, _cfg: &HookSettings) -> Option<String> {
    if s(ev, "hook_event_name") != "UserPromptSubmit" {
        return None;
    }
    let query = typed_prompt(s(ev, "prompt"))?;
    let (hits, semantic) = quick_recall(&query, &[], 8);
    let bar = if semantic { SEMANTIC_BAR } else { LEXICAL_BAR };
    let passing: Vec<_> = hits.into_iter().filter(|h| h.4 >= bar - if h.3 == "rule" { RULE_BONUS } else { 0.0 }).collect();
    let fresh = sess.fresh(passing.iter().map(|h| h.0.clone()));
    let shown: Vec<_> = passing.into_iter().filter(|h| fresh.contains(&h.0)).take(MAX).collect();
    log(&json!({
        "at": crate::iso_now(),
        "session": sess.id,
        "event": "auto_recall",
        "semantic": semantic,
        "ids": shown.iter().map(|h| h.0.clone()).collect::<Vec<_>>(),
        "scores": shown.iter().map(|h| (h.4 * 1000.0).round() / 1000.0).collect::<Vec<_>>(),
    }));
    if shown.is_empty() {
        return None;
    }
    let mut out = String::from("endoxa (auto-recall experiment) — current beliefs that may bear on this; ignore any that don't:");
    for (_, slug, claim, kind, _) in &shown {
        let tag = if kind.is_empty() || kind == "finding" { String::new() } else { format!(" ({kind})") };
        out.push_str(&format!("\n- [{slug}]{tag} {}", crate::truncate(claim, 220)));
    }
    Some(out)
}

/// The prompt as a query, or None when it isn't something a person typed worth recalling on.
pub fn typed_prompt(prompt: &str) -> Option<String> {
    let p = prompt.trim();
    if p.starts_with('<') || p.starts_with('/') {
        return None;
    }
    let mut out = String::new();
    let mut in_paste = false;
    for line in p.lines() {
        let t = line.trim_start();
        if t.starts_with("<pasted_content") {
            in_paste = true;
            continue;
        }
        if t.starts_with("</pasted_content") {
            in_paste = false;
            continue;
        }
        if !in_paste {
            out.push_str(line);
            out.push('\n');
        }
    }
    let q: String = out.trim().chars().take(1000).collect();
    (q.split_whitespace().count() >= 3).then_some(q)
}

fn log(v: &Value) {
    let path = crate::store_dir().join(METRICS_FILE);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{v}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_typed_prompts() {
        assert_eq!(typed_prompt("why do the integration tests hang?").as_deref(), Some("why do the integration tests hang?"));
        assert_eq!(typed_prompt("<task-notification>done</task-notification>"), None);
        assert_eq!(typed_prompt("/deploy staging now"), None);
        assert_eq!(typed_prompt("ok go"), None);
        let pasted = "explain this error please\n<pasted_content id=\"1\">\nsecret stack trace\n</pasted_content id=\"1\">";
        assert_eq!(typed_prompt(pasted).as_deref(), Some("explain this error please"));
    }
}
