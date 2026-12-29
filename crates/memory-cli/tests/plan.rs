//! The Claude Code plan hook end to end: hook events (as Claude Code sends them) go into
//! `mem plan hook` on stdin; leads become beliefs, steps don't, closing a lead asks once for its
//! outcome, and `mem plan resolve` records it as a superseding belief. Synthetic fixtures only.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Sandbox {
    root: PathBuf,
    repo: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("plan-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("store")).unwrap();
        let repo = root.join("svc");
        std::fs::create_dir_all(&repo).unwrap();
        for args in [&["init", "-q", "-b", "master"][..], &["commit", "-q", "--allow-empty", "-m", "init"]] {
            let o = Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(o.status.success());
        }
        Sandbox { root, repo }
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_mem"));
        c.current_dir(&self.repo)
            .env("MEMORY_DIR", self.root.join("store"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("MEM_NO_BG", "1")
            .env("MEM_REMEMBER_PREJUDGE", "false")
            .env("MEM_NO_GH", "1")
            .env("MEM_MACHINE", "xps")
            .env("OLLAMA_URL", "http://127.0.0.1:9");
        c
    }

    fn mem(&self, args: &[&str]) -> String {
        let o = self.cmd().args(args).output().unwrap();
        assert!(o.status.success(), "mem {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    /// Send one hook event; stdout (empty = no answer). The hook must always exit 0.
    fn hook(&self, ev: serde_json::Value) -> String {
        let mut ev = ev;
        ev["cwd"] = serde_json::Value::String(self.repo.to_string_lossy().into_owned());
        let mut child = self.cmd().args(["plan", "hook"]).current_dir(&self.root).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(ev.to_string().as_bytes()).unwrap();
        let o = child.wait_with_output().unwrap();
        assert!(o.status.success());
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    /// The full name of the memory whose name starts with these words.
    fn name(&self, words: &str) -> String {
        let md = std::fs::read_dir(self.root.join("store")).unwrap().flatten().filter_map(|e| std::fs::read_to_string(e.path()).ok());
        let mut names = md.filter_map(|t| t.lines().find_map(|l| l.strip_prefix("slug: ").map(String::from)));
        names.find(|n| n.strip_prefix(words).is_some_and(|t| t.len() == 7)).unwrap_or_else(|| panic!("no memory named {words}"))
    }

    fn beliefs(&self) -> Vec<String> {
        std::fs::read_dir(self.root.join("store"))
            .unwrap()
            .filter_map(|e| {
                let p = e.unwrap().path();
                (p.extension()? == "md").then(|| std::fs::read_to_string(p).unwrap())
            })
            .filter(|t| !t.contains("\nrelation:"))
            .collect()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn created(id: &str, subject: &str) -> serde_json::Value {
    serde_json::json!({"session_id": "sess-1", "hook_event_name": "TaskCreated", "task_id": id, "task_subject": subject})
}

fn completed(id: &str, subject: &str) -> serde_json::Value {
    serde_json::json!({"session_id": "sess-1", "hook_event_name": "TaskCompleted", "task_id": id, "task_subject": subject})
}

#[test]
fn a_dead_end_is_kept_with_its_reason() {
    let sb = Sandbox::new();
    let start = sb.hook(serde_json::json!({"session_id": "sess-1", "hook_event_name": "SessionStart", "source": "startup"}));
    assert!(start.contains("additionalContext") && start.contains("Lead:"), "{start}");

    // a lead is filed at once; a step isn't; a repeat of the same task writes nothing
    assert_eq!(sb.hook(created("1", "Lead: the 502s come from the load balancer timeout")), "");
    sb.hook(created("2", "Run the test suite"));
    sb.hook(created("1", "Lead: the 502s come from the load balancer timeout"));
    let files = sb.beliefs();
    assert_eq!(files.len(), 1, "{files:?}");
    assert!(files[0].contains("kind: lead") && files[0].contains("until: investigated") && files[0].contains("scope: repo:svc"), "{}", files[0]);
    assert!(sb.mem(&["plan"]).contains("[the-502s-come-from-the-load-"));

    // completing a step passes; completing the lead is held once, asking for the outcome
    assert_eq!(sb.hook(completed("2", "Run the test suite")), "");
    let held = sb.hook(completed("1", "Lead: the 502s come from the load balancer timeout"));
    let v: serde_json::Value = serde_json::from_str(&held).unwrap();
    assert_eq!(v["decision"], "block");
    assert!(v["reason"].as_str().unwrap().contains("mem plan resolve the-502s-come-from-the-load-"), "{held}");
    assert_eq!(sb.hook(completed("1", "Lead: the 502s come from the load balancer timeout")), "", "asked once, never wedges");

    let out = sb.mem(&["plan", "resolve", &sb.name("the-502s-come-from-the-load"), "--dead-end", "The LB idle timeout is 300s and the 502s start at 30s."]);
    assert!(out.contains("Linker drew 1 edge"), "{out}");
    let recall = sb.mem(&["recall", "502s"]);
    assert!(recall.contains("Dead end: the 502s come from the load balancer timeout. The LB idle timeout is 300s"), "{recall}");
    assert!(recall.contains("ruled out") && recall.contains("1 superseded/refuted dropped"), "{recall}");
    assert!(sb.mem(&["plan"]).contains("No open leads"));
    let ex = sb.mem(&["expand", &sb.name("dead-end-the-502s-come-from")]);
    assert!(ex.contains("supersedes →") && ex.contains("the-502s-come-from-the-load"), "{ex}");
}

#[test]
fn open_leads_carry_into_the_next_session_and_resolve_once() {
    let sb = Sandbox::new();
    sb.hook(created("7", "Hypothesis: the pool runs out of connections under load"));
    let next = sb.hook(serde_json::json!({"session_id": "sess-2", "hook_event_name": "SessionStart", "source": "startup"}));
    assert!(next.contains("Open leads") && next.contains("(hypothesis) the pool runs out of connections"), "{next}");

    sb.mem(&["plan", "resolve", &sb.name("the-pool-runs-out-of-connections"), "--confirmed", "The pool caps at 10 connections and saturates at 40 rps."]);
    // settled outside the hook: completing the task now passes straight through
    assert_eq!(sb.hook(completed("7", "Hypothesis: the pool runs out of connections under load")), "");
    let again = sb.cmd().args(["plan", "resolve", &sb.name("the-pool-runs-out-of-connections"), "--dropped", "x"]).output().unwrap();
    assert!(String::from_utf8_lossy(&again.stdout).contains("already settled") || !again.status.success());
    let r = sb.mem(&["recall", "pool"]);
    assert!(r.contains("The pool caps at 10 connections"), "{r}");

    // an outcome is required
    let bare = sb.cmd().args(["plan", "resolve", "x"]).output().unwrap();
    assert_eq!(bare.status.code(), Some(2));
}

#[test]
fn todowrite_and_plan_files_are_tracked_too() {
    let sb = Sandbox::new();
    let todo = |items: serde_json::Value| {
        sb.hook(serde_json::json!({"session_id": "s-t", "hook_event_name": "PostToolUse", "tool_name": "TodoWrite", "tool_input": {"todos": items}}))
    };
    assert_eq!(todo(serde_json::json!([
        {"content": "Check whether the cache is cold after deploy", "status": "in_progress", "activeForm": "Checking"},
        {"content": "Update the README", "status": "pending", "activeForm": "Updating"}
    ])), "");
    assert_eq!(sb.beliefs().len(), 1);
    let asked = todo(serde_json::json!([
        {"content": "Check whether the cache is cold after deploy", "status": "completed", "activeForm": "Checking"},
        {"content": "Update the README", "status": "pending", "activeForm": "Updating"}
    ]));
    assert!(asked.contains("additionalContext") && asked.contains("mem plan resolve check-whether-the-cache-is-cold"), "{asked}");

    // an approved plan: only lines marked Lead:/Hypothesis: are filed
    let plan = "## Fix the flaky export\n1. **Lead:** the export races the S3 upload\n2. Write a regression test\n- Hypothesis: retries double-send the webhook\n";
    let out = sb.hook(serde_json::json!({"session_id": "s-t", "hook_event_name": "PostToolUse", "tool_name": "ExitPlanMode", "tool_input": {}, "tool_response": {"plan": plan, "filePath": "/tmp/p.md"}}));
    assert!(out.contains("filed 2 open lead(s)"), "{out}");
    assert_eq!(sb.beliefs().len(), 3);

    // dropping a lead task asks for the reason
    sb.hook(serde_json::json!({"session_id": "s-t", "hook_event_name": "TaskCreated", "task_id": "9", "task_subject": "Lead: the CDN strips the header"}));
    let dropped = sb.hook(serde_json::json!({"session_id": "s-t", "hook_event_name": "PostToolUse", "tool_name": "TaskUpdate", "tool_input": {"taskId": "9", "status": "deleted"}}));
    assert!(dropped.contains("You dropped the lead") && dropped.contains("--dropped"), "{dropped}");

    // garbage in never breaks the agent
    let mut child = sb.cmd().args(["plan", "hook"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"not json").unwrap();
    assert!(child.wait_with_output().unwrap().status.success());
}

#[test]
fn the_desktop_apps_plan_tool_is_tracked_through_advance_done_and_start() {
    let sb = Sandbox::new();
    let plan = |input: serde_json::Value| {
        sb.hook(serde_json::json!({"session_id": "s-d", "hook_event_name": "PostToolUse", "tool_name": "mcp__ccd_turn__update_plan", "tool_input": input, "tool_response": [{"type": "text", "text": "Plan shown."}]}))
    };
    // the whole list: two leads filed, steps not
    assert_eq!(plan(serde_json::json!({"intro": "Tracking down the slow sign-in.", "scope": "first_task", "items": [
        {"content": "Recall memory", "status": "in_progress"},
        {"content": "Lead: the sign-in waits on the feature-flag fetch", "status": "pending"},
        {"content": "Hypothesis: the token refresh runs twice", "status": "pending"},
        {"content": "Fix and add a test", "status": "pending"}
    ]})), "");
    assert_eq!(sb.beliefs().len(), 2);

    // advance closes the step in progress (no ask) and starts the lead
    assert_eq!(plan(serde_json::json!({"advance": true})), "");
    // advancing past the lead asks what came of it, once
    let asked = plan(serde_json::json!({"advance": true}));
    assert!(asked.contains("additionalContext") && asked.contains("mem plan resolve the-sign-in-waits-on-the"), "{asked}");
    assert!(!asked.contains("mark the task completed again"), "{asked}");

    // done/start by position: closing the hypothesis asks about it
    let asked = plan(serde_json::json!({"done": [3], "start": 4}));
    assert!(asked.contains("the hypothesis") && asked.contains("the-token-refresh-runs-twice"), "{asked}");
    assert_eq!(plan(serde_json::json!({"done": [3]})), "", "asked once");

    // a fresh list that leaves an open lead out: that lead was dropped
    plan(serde_json::json!({"scope": "continuation", "items": [{"content": "Lead: the CDN caches the sign-in page", "status": "in_progress"}]}));
    let dropped = plan(serde_json::json!({"scope": "first_task", "items": [{"content": "Write the release notes", "status": "in_progress"}]}));
    assert!(dropped.contains("You dropped the lead") && dropped.contains("the-cdn-caches-the-sign-in"), "{dropped}");

    // a list update before any list, or garbage, never breaks the agent
    assert_eq!(sb.hook(serde_json::json!({"session_id": "s-new", "hook_event_name": "PostToolUse", "tool_name": "mcp__ccd_turn__update_plan", "tool_input": {"advance": true}})), "");
    assert_eq!(plan(serde_json::json!({"done": ["x", 99], "start": -1})), "");

    // every filing and ask is on the analytics line; resolutions too
    sb.mem(&["plan", "resolve", &sb.name("the-sign-in-waits-on-the"), "--dead-end", "The flag fetch is cached and takes 4 ms."]);
    let stats = sb.mem(&["stats"]);
    assert!(stats.contains("plan      3 lead(s) filed · 3 closing(s) asked what came of it · resolved 1 (dead end 1, confirmed 0, dropped 0)"), "{stats}");
    let log = std::fs::read_to_string(sb.root.join("store/.events.jsonl")).unwrap();
    assert_eq!(log.lines().filter(|l| l.contains(r#""cmd":"remember""#) && l.contains(r#""resolves":true"#)).count(), 1, "{log}");
}
