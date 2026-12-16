//! The opt-in per-prompt recall: off by default; on, it attaches strong matches once and logs ids only.

mod common;
use common::*;
use serde_json::json;

fn prompt(session: &str, text: &str) -> serde_json::Value {
    json!({"session_id": session, "hook_event_name": "UserPromptSubmit", "prompt": text})
}

#[test]
fn opt_in_attaches_strong_matches_once() {
    let mut sb = Sandbox::new("hook-recall");
    let r = sb.repo("api");
    sb.plant("b_sessions", "repo:api", "user sessions expire after thirty minutes of inactivity", "");
    sb.plant("b_other", "repo:api", "the billing export runs nightly at two", "");
    assert_eq!(sb.hook(&r, prompt("s0", "how long until user sessions expire?")), "", "off by default");

    sb.env.push(("MEM_HOOKS_RECALL".into(), "true".into()));
    let ctx = Sandbox::context(&sb.hook(&r, prompt("s1", "how long until user sessions expire from inactivity?")));
    assert!(ctx.contains("[b_sessions]") && !ctx.contains("b_other"), "{ctx}");
    assert_eq!(sb.hook(&r, prompt("s1", "and do user sessions expire on logout?")), "", "once per session");
    assert_eq!(sb.hook(&r, prompt("s1", "<task-notification>user sessions expire</task-notification>")), "");

    let metrics = std::fs::read_to_string(sb.store().join(".hook-metrics.jsonl")).unwrap();
    assert!(metrics.contains("\"ids\":[\"b_sessions\"]") && !metrics.contains("inactivity"), "{metrics}");
}
