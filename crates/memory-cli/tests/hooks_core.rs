//! The shared hook core: one entry point for every event, a session record that the features read.

mod common;
use common::*;
use serde_json::json;

#[test]
fn the_session_record_tracks_failures_passes_writes_and_repos() {
    let sb = Sandbox::new("hooks-core");
    let a = sb.repo("alpha");
    let b = sb.repo("beta");
    assert_eq!(sb.hook(&a, bash_fail("s1", "cargo test -p foo", "Exit code 101\nerror[E0425]: cannot find value `x`")), "");
    sb.hook(&a, bash_ok("s1", "cargo test -p foo"));
    sb.hook(&a, bash_ok("s1", "mem remember 'x is y'"));
    sb.hook(&b, bash_ok("s1", "ls"));
    let st = sb.state();
    let s = &st["sessions"]["s1"];
    assert_eq!(s["failures"][0]["key"], "cargo test");
    assert_eq!(s["failures"][0]["first_line"], "error[E0425]: cannot find value `x`");
    assert_eq!(s["failures"][0]["passed"], true);
    assert_eq!(s["mem_writes"], 1);
    assert_eq!(s["repos"], json!(["alpha", "beta"]));
    assert_eq!(st["repo_pairs"]["alpha|beta"], 1);
}

#[test]
fn every_event_is_safe_and_the_old_entry_point_still_works() {
    let sb = Sandbox::new("hooks-core");
    let a = sb.repo("alpha");
    for ev in ["SessionStart", "UserPromptSubmit", "Stop", "CwdChanged", "SessionEnd", "PermissionDenied", "Notification"] {
        sb.hook(&a, json!({"session_id": "s2", "hook_event_name": ev}));
    }
    let o = sb.cmd(&a).args(["plan", "hook"]).stdin(std::process::Stdio::null()).output().unwrap();
    assert!(o.status.success());
}
