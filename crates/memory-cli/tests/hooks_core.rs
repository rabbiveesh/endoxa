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
    // a retry with no change in between isn't a pass; one after an edit is
    sb.hook(&a, bash_ok("s1", "cargo test -p foo"));
    assert_eq!(sb.state()["sessions"]["s1"]["failures"][0]["passed"], false);
    sb.hook(&a, json!({"session_id": "s1", "hook_event_name": "PostToolUse", "tool_name": "Edit", "tool_input": {"file_path": "src/lib.rs"}}));
    sb.hook(&a, bash_ok("s1", "cd crates/foo; cargo test 2>&1 | tail -3"));
    // a nothing-found exit isn't a failure at all
    sb.hook(&a, bash_fail("s1", "grep -r nope .", "Exit code 1"));
    sb.hook(&a, bash_ok("s1", "mem remember 'x is y'"));
    sb.hook(&b, bash_ok("s1", "ls"));
    let st = sb.state();
    let s = &st["sessions"]["s1"];
    assert_eq!(s["failures"][0]["key"], "cargo test");
    assert_eq!(s["failures"][0]["first_line"], "error[E0425]: cannot find value `x`");
    assert_eq!(s["failures"][0]["passed"], true);
    assert_eq!(s["failures"].as_array().unwrap().len(), 1);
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

#[test]
fn session_start_exports_the_session_and_hooks_log_their_arm() {
    let mut sb = Sandbox::new("hooks-ab");
    let a = sb.repo("alpha");
    let env_file = sb.root.join("claude-env");
    sb.env.push(("CLAUDE_ENV_FILE".into(), env_file.to_string_lossy().into_owned()));
    sb.env.push(("MEM_ANALYTICS_EXPERIMENT".into(), "hooks".into()));
    sb.hook(&a, json!({"session_id": "sess-9", "hook_event_name": "SessionStart"}));
    assert_eq!(std::fs::read_to_string(&env_file).unwrap().trim(), "export MEM_SESSION=sess-9");
    // a call that does nothing isn't logged
    sb.hook(&a, bash_ok("sess-9", "ls"));

    let log = std::fs::read_to_string(sb.store().join(".events.jsonl")).unwrap();
    let ev: Vec<serde_json::Value> = log.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(ev.len(), 1, "{log}");
    assert_eq!(ev[0]["cmd"], "hook");
    assert_eq!(ev[0]["event"], "SessionStart");
    assert_eq!(ev[0]["session"], "sess-9");
    assert!(ev[0]["arm"] == "on" || ev[0]["arm"] == "off");
    assert_eq!(ev[0]["fired"], json!(["plan"]));
    assert_eq!(ev[0]["held"], false, "plan context is a write convention, not a held-back nudge");

    let stats = sb.mem(&a, &["stats", "--by", "arm"]);
    assert!(stats.contains("1 session start(s) · 0 turn end(s) · fired: plan 1"), "{stats}");
}

#[test]
fn hooks_stay_out_of_endoxas_own_model_calls_and_stats_drop_old_ghosts() {
    let mut sb = Sandbox::new("hooks-child");
    let a = sb.repo("alpha");
    let tmp = sb.root.join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    // the sandbox sits inside this repo's target/: keep `tmp` out of any repo, like a real temp dir
    sb.env.push(("GIT_CEILING_DIRECTORIES".into(), sb.root.to_string_lossy().into_owned()));
    sb.env.push(("MEM_ANALYTICS_EXPERIMENT".into(), "hooks".into()));

    // A real session in a repo, and an old-style ghost: a lone SessionStart from a temp cwd.
    sb.hook(&a, json!({"session_id": "real-1", "hook_event_name": "SessionStart"}));
    sb.hook(&tmp, json!({"session_id": "ghost-1", "hook_event_name": "SessionStart"}));

    // Inside one of endoxa's own `claude -p` calls the hook does nothing at all.
    sb.env.push(("MEM_CHILD".into(), "1".into()));
    assert_eq!(sb.hook(&tmp, json!({"session_id": "child-1", "hook_event_name": "SessionStart"})), "");
    assert_eq!(sb.hook(&tmp, json!({"session_id": "child-1", "hook_event_name": "Stop"})), "");
    sb.env.pop();

    let log = std::fs::read_to_string(sb.store().join(".events.jsonl")).unwrap();
    assert!(!log.contains("child-1"), "{log}");
    assert!(log.contains("ghost-1"), "the old ghost is still in the log: {log}");
    assert!(!sb.state().to_string().contains("child-1"), "no session record either");

    let stats = sb.mem(&a, &["stats"]);
    assert!(stats.contains("(1 session(s)"), "{stats}");
    assert!(stats.contains("1 session start(s)"), "{stats}");
    assert!(stats.contains("left out 1 start-only session(s)"), "{stats}");
}
