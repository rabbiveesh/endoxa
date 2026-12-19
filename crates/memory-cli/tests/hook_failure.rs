//! Failure recall: a failing command or an auto-mode block brings up what endoxa already knows.

mod common;
use common::*;
use serde_json::json;

const WARNING: &str = "aspects:\n  kind: warning\n";

#[test]
fn a_failure_surfaces_the_known_trap_once() {
    let sb = Sandbox::new("hook-failure");
    let r = sb.repo("api");
    sb.plant("b_redis", "repo:api", "integration tests fail with connection refused unless REDIS_URL points at a running redis", WARNING);
    sb.plant("b_other", "repo:api", "the admin panel caches pages for five minutes", "");

    let out = sb.hook(&r, bash_fail("s1", "cargo test --test integration", "Exit code 101\nthread 'main' panicked: Connection refused (os error 111) redis"));
    let ctx = Sandbox::context(&out);
    assert!(ctx.contains("[b_redis] (warning)") && !ctx.contains("b_other"), "{out}");

    // shown once per session; a new session sees it again
    assert_eq!(Sandbox::context(&sb.hook(&r, bash_fail("s1", "cargo test", "Exit code 101\nConnection refused redis"))), "");
    assert!(Sandbox::context(&sb.hook(&r, bash_fail("s2", "cargo test", "Exit code 101\nConnection refused redis"))).contains("b_redis"));

    // an unrelated failure, and an interrupt, stay silent
    assert_eq!(sb.hook(&r, bash_fail("s3", "ls nowhere", "Exit code 2\nls: cannot access 'nowhere': No such file or directory")), "");
    let mut ev = bash_fail("s4", "cargo test", "Connection refused redis");
    ev["is_interrupt"] = json!(true);
    assert_eq!(sb.hook(&r, ev), "");

    // too few words to mean anything, and a nothing-found grep, stay silent too
    assert_eq!(sb.hook(&r, bash_fail("s5", "redis-cli", "Exit code 1\nredis")), "");
    assert_eq!(sb.hook(&r, bash_fail("s5", "grep -r redis .", "Exit code 1")), "");

    // what it surfaced is on the local analytics line, by id
    let log = std::fs::read_to_string(sb.store().join(".events.jsonl")).unwrap();
    assert!(log.contains("\"surfaced\":[\"b_redis\"]") && log.contains("\"failure_skip\":\"benign\""), "{log}");

    // the switch turns it off
    let mut off = Sandbox::new("hook-failure-off");
    off.env.push(("MEM_HOOKS_FAILURES".into(), "false".into()));
    let r2 = off.repo("api");
    off.plant("b_redis", "repo:api", "integration tests fail with connection refused unless REDIS_URL points at a running redis", WARNING);
    assert_eq!(off.hook(&r2, bash_fail("s1", "cargo test", "Connection refused redis")), "");
}

#[test]
fn an_auto_mode_block_recalls_the_rule_or_asks_for_the_workaround() {
    let sb = Sandbox::new("hook-denied");
    let r = sb.repo("web");
    sb.plant("b_clean", "repo:web", "to clean build output use make clean, never delete the build directory by hand", "aspects:\n  kind: procedure\n");
    let denied = |cmd: &str, session: &str| {
        json!({"session_id": session, "hook_event_name": "PermissionDenied", "tool_name": "Bash",
               "tool_input": {"command": cmd}, "reason": "[Irreversible Local Destruction] delete build directory"})
    };
    let ctx = Sandbox::context(&sb.hook(&r, denied("rm -rf build", "s1")));
    assert!(ctx.contains("Auto mode blocked this") && ctx.contains("[b_clean]"), "{ctx}");

    let other = sb.repo("blank");
    let ctx = Sandbox::context(&sb.hook(&other, denied("rm -rf build", "s2")));
    assert!(ctx.contains("remember` the workaround"), "{ctx}");
    assert_eq!(sb.hook(&other, denied("rm -rf dist", "s2")), "", "nudged once per session");
    assert_eq!(sb.state()["sessions"]["s2"]["denials"].as_array().unwrap().len(), 2);
}
