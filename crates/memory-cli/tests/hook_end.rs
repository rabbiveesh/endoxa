//! Session end: a background job records where the branch stands; loose ends surface once on the
//! next `mem` command and at the next session start on that branch.

mod common;
use common::*;
use serde_json::json;

#[test]
fn loose_ends_surface_after_the_session() {
    let mut sb = Sandbox::new("hook-end");
    sb.env.push(("BRANCH_STATUS_MODEL".into(), "off".into()));
    let r = sb.repo("svc");
    sb.git(&r, &["checkout", "-q", "-b", "feat/retry"]);

    sb.hook(&r, json!({"session_id": "s1", "hook_event_name": "SessionStart"}));
    sb.hook(&r, json!({"session_id": "s1", "hook_event_name": "TaskCreated", "task_id": "1", "task_subject": "Lead: retries double-send the webhook"}));
    sb.hook(&r, bash_fail("s1", "npm test", "Exit code 1\nTimeout in webhook.spec"));
    sb.git(&r, &["commit", "-q", "--allow-empty", "-m", "wip: retry"]);

    // the job normally runs detached from SessionEnd; run it directly here
    sb.hook(&r, json!({"session_id": "s1", "hook_event_name": "SessionEnd", "reason": "other"}));
    assert!(!sb.store().join(".branch-status.json").exists(), "MEM_NO_BG: nothing spawned");
    sb.hook(&r, json!({"session_id": "s1", "hook_event_name": "__BranchStatus"}));
    let status = std::fs::read_to_string(sb.store().join(".branch-status.json")).unwrap();
    assert!(status.contains("svc@feat/retry") && status.contains("open lead: [retries-double-send-the-webhook]"), "{status}");
    assert!(status.contains("still failing at the end: `npm test`") && status.contains("nothing remembered about them"), "{status}");

    let first = sb.mem(&r, &["recall", "webhook"]);
    assert!(first.starts_with("⚐ loose ends on svc@feat/retry from the last session: open lead"), "{first}");
    assert!(!sb.mem(&r, &["recall", "webhook"]).contains("⚐"), "once per status");

    let next = Sandbox::context(&sb.hook(&r, json!({"session_id": "s2", "hook_event_name": "SessionStart"})));
    assert!(next.contains("left loose ends") && next.contains("still failing at the end"), "{next}");

    // another branch hears nothing
    sb.git(&r, &["checkout", "-q", "master"]);
    assert!(!Sandbox::context(&sb.hook(&r, json!({"session_id": "s3", "hook_event_name": "SessionStart"}))).contains("loose ends"));
}

#[test]
fn session_end_detaches_the_job() {
    let mut sb = Sandbox::new("hook-end-bg");
    sb.env.push(("BRANCH_STATUS_MODEL".into(), "off".into()));
    let r = sb.repo("svc");
    sb.hook(&r, bash_fail("s1", "make", "Exit code 2\nmissing separator"));
    let mut child = sb.cmd(&sb.root).env_remove("MEM_NO_BG").arg("hook").stdin(std::process::Stdio::piped()).spawn().unwrap();
    use std::io::Write;
    let ev = json!({"session_id": "s1", "hook_event_name": "SessionEnd", "cwd": r.to_string_lossy()});
    child.stdin.take().unwrap().write_all(ev.to_string().as_bytes()).unwrap();
    assert!(child.wait().unwrap().success());
    let path = sb.store().join(".branch-status.json");
    for _ in 0..50 {
        if path.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(std::fs::read_to_string(&path).unwrap().contains("still failing at the end: `make`"));
}
