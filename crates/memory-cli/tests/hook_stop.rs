//! The end-of-turn nudge (off by default) and `mem hook replay` over a synthetic transcript.

mod common;
use common::*;
use serde_json::json;

fn stop(session: &str, msg: &str) -> serde_json::Value {
    json!({"session_id": session, "hook_event_name": "Stop", "stop_hook_active": false, "last_assistant_message": msg})
}

#[test]
fn on_by_default_and_mechanical() {
    let mut off = Sandbox::new("hook-stop-off");
    off.env.push(("MEM_HOOKS_STOP".into(), "false".into()));
    let r0 = off.repo("svc");
    assert_eq!(off.hook(&r0, stop("s0", "Turns out the cache key ignored the locale.")), "", "the switch turns it off");

    let mut sb = Sandbox::new("hook-stop");
    let r = sb.repo("svc");
    sb.env.push(("MEM_HOOKS_FAILPASS".into(), "true".into()));
    // a lead closed without an outcome comes first
    sb.hook(&r, json!({"session_id": "s1", "hook_event_name": "TaskCreated", "task_id": "1", "task_subject": "Lead: the CDN strips the header"}));
    sb.hook(&r, json!({"session_id": "s1", "hook_event_name": "TaskCompleted", "task_id": "1", "task_subject": "Lead: the CDN strips the header"}));
    let ctx = Sandbox::context(&sb.hook(&r, stop("s1", "Done.")));
    assert!(ctx.contains("closed without saying what came of it") && ctx.contains("mem plan resolve the-cdn-strips-the-header"), "{ctx}");

    // fail → pass, then discovery wording; one nudge per Stop, each signal once
    sb.hook(&r, bash_fail("s1", "cargo test", "Exit code 101\nerror[E0425]: cannot find value"));
    sb.hook(&r, bash_ok("s1", "cargo test"));
    assert!(!Sandbox::context(&sb.hook(&r, stop("s1", "Passes on retry."))).contains("failed earlier"), "no edit, no lesson");
    sb.hook(&r, json!({"session_id": "s1", "hook_event_name": "PostToolUse", "tool_name": "Edit", "tool_input": {}}));
    sb.hook(&r, bash_ok("s1", "cd crates/x; cargo test 2>&1 | tail"));
    assert!(Sandbox::context(&sb.hook(&r, stop("s1", "Fixed, tests pass."))).contains("`cargo test` failed earlier"));
    assert_eq!(sb.hook(&r, stop("s1", "The root cause was DNS.")), "", "cap of 2 spent");

    // remembering during the turn silences the discovery signal; an active stop hook never fires
    sb.hook(&r, bash_ok("s2", "mem remember 'the cache key ignores the locale'"));
    assert_eq!(sb.hook(&r, stop("s2", "Turns out the cache key ignored the locale.")), "");
    let mut active = stop("s3", "turns out");
    active["stop_hook_active"] = json!(true);
    assert_eq!(sb.hook(&r, active), "");
}

#[test]
fn replay_reports_where_nudges_would_fire_and_writes_nothing() {
    let sb = Sandbox::new("hook-replay");
    let r = sb.repo("svc");
    let lines = [
        json!({"type": "user", "message": {"content": "why do the tests fail?"}}),
        json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "cargo test"}}]}}),
        json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t1", "is_error": true, "content": "Exit code 101\nerror: linker cc not found"}]}}),
        json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "e1", "name": "Edit", "input": {"file_path": "Cargo.toml"}}]}}),
        json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "e1", "content": "ok"}]}}),
        json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "t2", "name": "Bash", "input": {"command": "cargo test --offline"}}]}}),
        json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t2", "content": "ok"}]}}),
        json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "Fixed: the linker was missing."}]}}),
        json!({"type": "user", "message": {"content": "thanks. what else?"}}),
        json!({"type": "assistant", "isSidechain": true, "message": {"content": [{"type": "text", "text": "turns out (subagent)"}]}}),
        json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "Turns out the README was stale too."}]}}),
    ];
    let path = sb.root.join("t.jsonl");
    std::fs::write(&path, lines.iter().map(|l| l.to_string()).collect::<Vec<_>>().join("\n")).unwrap();
    let out = sb.mem(&r, &["hook", "replay", path.to_str().unwrap()]);
    assert!(out.contains("(2 turns)"), "{out}");
    assert!(out.contains("turn 1: fail-pass") && out.contains("turn 2: discovery"), "{out}");
    assert!(out.contains("fail-pass          1") && out.contains("discovery          1"), "{out}");
    assert!(!sb.store().join(".hook-state.json").exists(), "replay writes nothing to the store");
}
