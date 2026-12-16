//! The end-of-turn nudge: when a turn ends on a sign that something was learned, add one line
//! asking Claude to remember it. Off by default (`hooks.stop`) until calibrated with
//! `mem hook replay` on real transcripts.
//!
//! Signals, in the order they're tried (at most one nudge per Stop, each signal once per session,
//! all of them under the session cap):
//!
//! 1. `lead-hanging`: a lead's completion was held for its outcome and it was never resolved.
//! 2. `fail-pass`: a command failed earlier and the same command has since passed after an edit,
//!    with no `mem` write after the pass. Fixing something usually means learning something.
//!    Benign failures (nothing-found exits, harness errors, denials) never count.
//! 3. `denial-workaround`: auto mode blocked an action, work carried on (more Bash calls), and
//!    nothing was remembered since.
//! 4. `discovery`: the turn's last message reads like a finding ("turns out", "root cause", …) and
//!    nothing was remembered during the turn, and the message isn't a wait, progress note or guess.
//!
//! Calibrated 2026-12-16 with `mem hook replay` on 40 real sessions: cap 2 (cap 1 let fail-pass
//! starve discovery), "the fix is/was" dropped (mostly "fix pushed, CI running").
//!
//! Never fires while `stop_hook_active` (Claude is already continuing because of a Stop hook). It
//! returns `additionalContext`, never a block, so a turn continues at most once.

use super::{HookSettings, Session};
use crate::plan::s;
use serde_json::Value;

pub const DISCOVERY: &[&str] = &[
    "turns out", "turned out", "root cause", "the issue was", "the problem was", "the bug was", "it was actually",
    "i was wrong", "doesn't work because", "does not work because", "the culprit",
    "that explains", "which explains", "the reason is", "the reason was",
];

/// A last message that's a wait or a progress note, or a guess: nothing was settled.
pub const UNSETTLED: &[&str] = &[
    "waiting for", "waiting on", "ci is running", "ci running", "check back", "report back", "once it finishes",
    "still running", "in progress", "best guess", "my guess", "not sure", "might be", "may be the", "probably",
];

/// The signal that fired and the nudge text, if any. Spends the nudge.
pub fn evaluate(ev: &Value, sess: &mut Session, cfg: &HookSettings) -> Option<(&'static str, String)> {
    if s(ev, "hook_event_name") != "Stop" || ev.get("stop_hook_active").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let wrote_this_turn = sess.last_mem_write > sess.last_stop;

    let hanging = crate::plan::asked_unresolved(&sess.id);
    if let Some((slug, subject)) = hanging.first() {
        if sess.try_nudge("lead-hanging", cfg.cap) {
            return Some((
                "lead-hanging",
                format!(
                    "endoxa: the lead \"{}\" was closed without saying what came of it. Before you finish: \
                     mem plan resolve {slug} --dead-end \"why\" | --confirmed \"finding\" | --dropped \"why\"",
                    crate::truncate(subject, 100)
                ),
            ));
        }
    }

    if let Some(f) = sess.failures.iter().rev().find(|f| f.passed && f.passed_at > sess.last_mem_write).cloned() {
        if sess.try_nudge("fail-pass", cfg.cap) {
            return Some((
                "fail-pass",
                format!(
                    "endoxa: `{}` failed earlier ({}) and passes now. If what fixed it isn't obvious from the code, \
                     `mem remember` it as one claim (the cause and the fix); otherwise carry on.",
                    f.key,
                    crate::truncate(&f.first_line, 80)
                ),
            ));
        }
    }

    if let Some(d) = sess.denials.iter().rev().find(|d| sess.tool_calls > d.at_call && d.at_call >= sess.last_mem_write).cloned() {
        if sess.try_nudge("denial-workaround", cfg.cap) {
            return Some((
                "denial-workaround",
                format!(
                    "endoxa: auto mode blocked `{}` earlier and you carried on. If you found another way, `mem remember` \
                     the workaround (--kind procedure) so the next session goes straight to it.",
                    crate::truncate(&d.what, 60)
                ),
            ));
        }
    }

    let last = s(ev, "last_assistant_message").to_lowercase();
    if !wrote_this_turn && !UNSETTLED.iter().any(|u| last.contains(u)) {
        if let Some(phrase) = DISCOVERY.iter().find(|p| last.contains(*p)) {
            if sess.try_nudge("discovery", cfg.cap) {
                return Some((
                    "discovery",
                    format!(
                        "endoxa: this turn looks like it settled something (\"{phrase}\"). If it's worth keeping, \
                         `mem remember` it as one claim; if not, carry on."
                    ),
                ));
            }
        }
    }
    None
}

pub fn handle(ev: &Value, sess: &mut Session, cfg: &HookSettings) -> Option<String> {
    let out = evaluate(ev, sess, cfg);
    if let Some((signal, _)) = &out {
        super::note("signal", *signal);
    }
    out.map(|(_, text)| text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn stop(msg: &str) -> Value {
        json!({"hook_event_name": "Stop", "last_assistant_message": msg, "stop_hook_active": false})
    }

    #[test]
    fn discovery_fires_once_and_not_after_a_write() {
        let cfg = HookSettings::default();
        let mut s = Session { id: "nosuch".into(), ..Session::default() };
        assert_eq!(evaluate(&stop("Turns out the cache key ignored the locale."), &mut s, &cfg).unwrap().0, "discovery");
        assert!(evaluate(&stop("The root cause was X."), &mut s, &cfg).is_none());

        let mut s = Session { id: "nosuch".into(), last_mem_write: 5, last_stop: 3, ..Session::default() };
        assert!(evaluate(&stop("Turns out it was DNS."), &mut s, &cfg).is_none(), "remembered during the turn");
        let mut active = stop("turns out");
        active["stop_hook_active"] = json!(true);
        assert!(evaluate(&active, &mut Session::default(), &cfg).is_none());

        let mut s = Session { id: "nosuch".into(), ..Session::default() };
        assert!(evaluate(&stop("The fix is pushed; CI is running."), &mut s, &cfg).is_none());
        assert!(evaluate(&stop("Turns out it's probably DNS, my best guess."), &mut s, &cfg).is_none(), "a guess settled nothing");
    }

    #[test]
    fn fail_then_pass_and_the_cap() {
        let cfg = HookSettings { cap: 1, ..HookSettings::default() };
        let mut s = Session { id: "nosuch".into(), ..Session::default() };
        s.failures.push(super::super::Failure { key: "cargo test".into(), first_line: "E0425".into(), passed: true, passed_at: 4, ..Default::default() });
        s.tool_calls = 4;
        assert_eq!(evaluate(&stop("Done, tests pass. Turns out it was a typo."), &mut s, &cfg).unwrap().0, "fail-pass");
        assert!(evaluate(&stop("turns out"), &mut s, &cfg).is_none(), "cap of 1 spent");
    }
}
