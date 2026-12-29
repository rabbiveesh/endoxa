//! The end-of-turn nudge: when a turn ends on a sign that something was learned, add one line
//! asking Claude to remember it. Off by default (`hooks.stop`) until calibrated with
//! `mem hook replay` on real transcripts.
//!
//! Signals, in the order they're tried (discovery moved up in round 2) (at most one nudge per Stop, each signal once per session,
//! all of them under the session cap):
//!
//! 1. `lead-hanging`: a lead's completion was held for its outcome and it was never resolved.
//! 2. `fail-pass` (own switch `hooks.failpass`, off): a command failed earlier and the same command has since passed after an edit,
//!    with no `mem` write after the pass. Fixing something usually means learning something.
//!    Benign failures (nothing-found exits, harness errors, denials) never count.
//! 3. `denial-workaround`: auto mode blocked an action, work carried on (more Bash calls), and
//!    nothing was remembered since.
//! 4. `discovery`: the turn's last message reads like a finding ("turns out", "root cause", …) and
//!    nothing was remembered during the turn, and the message isn't a wait, progress note or guess.
//!
//! Calibrated 2026-12-16 with `mem hook replay` on 40 real sessions: cap 2 (cap 1 let fail-pass
//! starve discovery), "the fix is/was" dropped (mostly "fix pushed, CI running"). Rounds 2–4
//! moved discovery first, checked hedges per sentence, and tied denials to their own turn. After
//! round 4: discovery ~35–50% useful, denial-workaround ~30–45%, fail-pass ~20–30% (so it's off).
//!
//! Never fires while `stop_hook_active` (Claude is already continuing because of a Stop hook). It
//! returns `additionalContext`, never a block, so a turn continues at most once.

use super::{HookSettings, Session};
use crate::plan::s;
use crate::route::say;
use serde_json::Value;

pub const DISCOVERY: &[&str] = &[
    "turns out", "turned out", "root cause", "the issue was", "the problem was", "the bug was", "it was actually",
    "i was wrong", "doesn't work because", "does not work because", "the culprit",
    "that explains", "which explains", "the reason is", "the reason was",
];

/// A last message that's a wait or a progress note: the turn ended mid-flight, nothing settled.
pub const WAITING: &[&str] = &[
    "waiting for", "waiting on", "ci is running", "ci running", "check back", "report back", "once it finishes",
    "still running",
];

/// Hedges that undo a discovery phrase, checked only in the sentence that has it (round 2: a stray
/// "probably" elsewhere in a long reply dropped 7 real findings).
pub const HEDGES: &[&str] = &["best guess", "my guess", "not sure", "may be the", "i think", "maybe", "i suspect"];

/// The discovery phrase in `msg` (lowercase), if the sentence it's in isn't hedged.
pub fn discovery_in(msg: &str) -> Option<&'static str> {
    msg.split(['.', '!', '?', '\n']).find_map(|sentence| {
        let phrase = DISCOVERY.iter().find(|p| sentence.contains(*p))?;
        (!HEDGES.iter().any(|h| sentence.contains(h))).then_some(*phrase)
    })
}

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

    // Discovery first: round 2 found fail-pass and denial-workaround spending the cap before it.
    let last = s(ev, "last_assistant_message").to_lowercase();
    let waiting = WAITING.iter().any(|w| last.contains(w));
    if !wrote_this_turn && !waiting {
        if let Some(phrase) = discovery_in(&last) {
            if sess.try_nudge("discovery", cfg.cap) {
                return Some((
                    "discovery",
                    format!(
                        "endoxa: this turn looks like it settled something (\"{phrase}\"). If it's worth keeping, \
                         {} as one claim; if not, carry on.",
                        say("`mem remember` it", "save it with endoxa's `remember` tool")
                    ),
                ));
            }
        }
    }

    if let Some(f) = sess.failures.iter().rev().find(|f| cfg.failpass && f.passed && f.passed_at > sess.last_mem_write).cloned() {
        if sess.try_nudge("fail-pass", cfg.cap) {
            return Some((
                "fail-pass",
                format!(
                    "endoxa: `{}` failed earlier ({}) and passes now. If what fixed it isn't obvious from the code, \
                     {} as one claim (the cause and the fix); otherwise carry on.",
                    f.key,
                    crate::truncate(&f.first_line, 80),
                    say("`mem remember` it", "save it with endoxa's `remember` tool")
                ),
            ));
        }
    }

    if let Some(d) = sess.denials.iter().rev().find(|d| !waiting && d.at_call >= sess.last_stop && sess.tool_calls > d.at_call && d.at_call >= sess.last_mem_write).cloned() {
        if sess.try_nudge("denial-workaround", cfg.cap) {
            return Some((
                "denial-workaround",
                format!(
                    "endoxa: auto mode blocked `{}` earlier and you carried on. If you found another way, {} \
                     so the next session goes straight to it.",
                    crate::truncate(&d.what, 60),
                    say("`mem remember` the workaround (--kind procedure)", "save the workaround with endoxa's `remember` tool (kind procedure)")
                ),
            ));
        }
    }

    None
}

pub fn handle(ev: &Value, sess: &mut Session, cfg: &HookSettings) -> Option<String> {
    let out = evaluate(ev, sess, cfg);
    // Every turn end is logged (the denominator for how often a nudge gets a chance).
    if s(ev, "hook_event_name") == "Stop" {
        super::note("turn", sess.tool_calls.saturating_sub(sess.last_stop));
    }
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
        assert!(evaluate(&stop("Turns out it's DNS, my best guess."), &mut s, &cfg).is_none(), "a guess settled nothing");
        assert_eq!(
            evaluate(&stop("I was wrong to blame the cache. Next I'll probably tidy the tests."), &mut s, &cfg).unwrap().0,
            "discovery",
            "a hedge in another sentence doesn't count"
        );
    }

    #[test]
    fn a_denial_nudges_only_in_its_own_turn() {
        let cfg = HookSettings::default();
        let denial = super::super::Denial { what: "kubectl delete pod".into(), at_call: 2, ..Default::default() };
        let mut s = Session { id: "nosuch".into(), tool_calls: 6, last_stop: 5, denials: vec![denial.clone()], ..Session::default() };
        assert!(evaluate(&stop("CI is green."), &mut s, &cfg).is_none(), "blocked in an earlier turn");
        let mut s = Session { id: "nosuch".into(), tool_calls: 4, last_stop: 1, denials: vec![denial], ..Session::default() };
        assert!(evaluate(&stop("Now waiting for CI."), &mut s, &cfg).is_none(), "a wait note");
        assert_eq!(evaluate(&stop("Used the read-only role instead."), &mut s, &cfg).unwrap().0, "denial-workaround");
    }

    #[test]
    fn fail_then_pass_and_the_cap() {
        let cfg = HookSettings { cap: 1, failpass: true, ..HookSettings::default() };
        let mut s = Session { id: "nosuch".into(), ..Session::default() };
        s.failures.push(super::super::Failure { key: "cargo test".into(), first_line: "E0425".into(), passed: true, passed_at: 4, ..Default::default() });
        s.tool_calls = 4;
        assert_eq!(evaluate(&stop("Done, tests pass."), &mut s, &cfg).unwrap().0, "fail-pass");
        assert!(evaluate(&stop("turns out"), &mut s, &cfg).is_none(), "cap of 1 spent");
    }
}
