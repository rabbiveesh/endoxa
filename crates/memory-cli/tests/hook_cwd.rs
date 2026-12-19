//! Crossing repos suggests a product, once per pair per session; `mem scope` lists frequent pairs.

mod common;
use common::*;
use serde_json::json;
use std::path::Path;

fn cd(session: &str, from: &Path, to: &Path) -> serde_json::Value {
    json!({"session_id": session, "hook_event_name": "CwdChanged", "old_cwd": from.to_string_lossy(), "new_cwd": to.to_string_lossy()})
}

#[test]
fn moving_between_repos_suggests_a_product() {
    let sb = Sandbox::new("hook-cwd");
    let admin = sb.repo("Pool_Admin");
    let app = sb.repo("Pool_App");
    let other = sb.repo("notes");

    let ctx = Sandbox::context(&sb.hook(&app, cd("s1", &admin, &app)));
    assert!(ctx.contains("moved from Pool_Admin into Pool_App") && ctx.contains("(e.g. `pool`)"), "{ctx}");
    assert_eq!(sb.hook(&app, cd("s1", &admin, &app)), "", "once per pair per session");
    assert_eq!(sb.hook(&app, cd("s1", &app, &app.join("."))), "", "same repo");

    // one side in a product → join it
    sb.mem(&admin, &["scope", "join", "pool"]);
    let ctx = Sandbox::context(&sb.hook(&app, cd("s2", &admin, &app)));
    assert!(ctx.contains("(product pool)") && ctx.contains("`mem scope join pool`"), "{ctx}");

    // both in it → silent
    sb.mem(&app, &["scope", "join", "pool"]);
    assert_eq!(sb.hook(&app, cd("s3", &admin, &app)), "");

    // a pair seen in several sessions shows up in `mem scope`
    for s in ["s4", "s5"] {
        sb.hook(&other, json!({"session_id": s, "hook_event_name": "SessionStart"}));
        sb.hook(&admin, json!({"session_id": s, "hook_event_name": "UserPromptSubmit"}));
    }
    let scope = sb.mem(&other, &["scope"]);
    assert!(scope.contains("often with Pool_Admin (2 sessions)"), "{scope}");
}
