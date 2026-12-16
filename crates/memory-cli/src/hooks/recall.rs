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
//! Every lookup goes on the analytics line (`hook` event in `.events.jsonl`): mode, top score, the
//! ids and scores attached, never prompt text. Compare arms with `mem stats --by arm`.
//!
//! Calibrated 2026-12-16 on 613 real prompts: at 0.70+ about 8 in 9 hits were relevant, 0.65–0.70
//! about 40%, below 0.65 almost all noise. The bar is 0.70. Round 2 (1,514 prompts, 80 sessions):
//! shown on 4–5%, 67–78% relevant; the remaining noise was app-written messages and trailing
//! `<widget_context_hint>`-style blocks, which are now skipped and cut.

use super::{quick_recall, HookSettings, Session};
use crate::plan::s;
use serde_json::Value;

const SEMANTIC_BAR: f32 = 0.70;
const LEXICAL_BAR: f32 = 0.5;
const RULE_BONUS: f32 = 0.04;
const MAX: usize = 3;

pub fn handle(ev: &Value, sess: &mut Session, _cfg: &HookSettings) -> Option<String> {
    if s(ev, "hook_event_name") != "UserPromptSubmit" {
        return None;
    }
    let query = typed_prompt(s(ev, "prompt"))?;
    let (hits, semantic) = quick_recall(&query, &[], 8);
    let top = hits.first().map(|h| (h.4 * 1000.0).round() / 1000.0).unwrap_or(0.0);
    let bar = if semantic { SEMANTIC_BAR } else { LEXICAL_BAR };
    let passing: Vec<_> = hits.into_iter().filter(|h| h.4 >= bar - if h.3 == "rule" { RULE_BONUS } else { 0.0 }).collect();
    let fresh = sess.fresh(passing.iter().map(|h| h.0.clone()));
    let shown: Vec<_> = passing.into_iter().filter(|h| fresh.contains(&h.0)).take(MAX).collect();
    super::note("top", top);
    super::note("surfaced", shown.iter().map(|h| h.0.clone()).collect::<Vec<_>>());
    super::note("scores", shown.iter().map(|h| (h.4 * 1000.0).round() / 1000.0).collect::<Vec<_>>());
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

/// Openings of messages the app writes into the conversation, not the person (round 2).
const APP_MESSAGES: &[&str] = &[
    "[request interrupted",
    "this session is being continued",
    "the app was quit",
    "caveat: the messages below",
];

/// Cut trailing `<tag>…</tag>` blocks (context hints the app appends after what was typed).
fn strip_trailing_tags(p: &str) -> &str {
    let mut p = p.trim_end();
    while let Some(close) = p.rfind("</").filter(|_| p.ends_with('>')) {
        let name: String = p[close + 2..].chars().take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '-').collect();
        let Some(open) = p[..close].rfind(&format!("<{name}")) else { break };
        if name.is_empty() {
            break;
        }
        p = p[..open].trim_end();
    }
    p
}

/// The prompt as a query, or None when it isn't something a person typed worth recalling on.
pub fn typed_prompt(prompt: &str) -> Option<String> {
    let mut p = strip_trailing_tags(prompt.trim());
    // A task brief handed over from another session is real work; only its header line is stock.
    if p.to_lowercase().starts_with("background (from the session") {
        p = p.split_once('\n').map(|(_, rest)| rest.trim()).unwrap_or("");
    }
    let lower = p.to_lowercase();
    if p.starts_with('<') || p.starts_with('/') || APP_MESSAGES.iter().any(|m| lower.starts_with(m)) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_typed_prompts() {
        assert_eq!(typed_prompt("why do the integration tests hang?").as_deref(), Some("why do the integration tests hang?"));
        assert_eq!(typed_prompt("<task-notification>done</task-notification>"), None);
        assert_eq!(typed_prompt("/deploy staging now"), None);
        assert_eq!(typed_prompt("ok go"), None);
        assert_eq!(typed_prompt("[Request interrupted by user for tool use]"), None);
        assert_eq!(
            typed_prompt("Background (from the session that started this one):\nmove the admin panel behind the WAF allowlist").as_deref(),
            Some("move the admin panel behind the WAF allowlist")
        );
        assert_eq!(typed_prompt("This session is being continued from a previous conversation that ran out of context."), None);
        assert_eq!(
            typed_prompt("why is the monitor flapping again?\n<widget_context_hint>\ndatadog dashboards\n</widget_context_hint>").as_deref(),
            Some("why is the monitor flapping again?")
        );
        let pasted = "explain this error please\n<pasted_content id=\"1\">\nsecret stack trace\n</pasted_content id=\"1\">";
        assert_eq!(typed_prompt(pasted).as_deref(), Some("explain this error please"));
    }
}
