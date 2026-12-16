//! Write-time aspects end to end: author flags, the prejudge (via a fake `claude` binary that
//! returns a canned verdict), bundle rejection, and audience filtering on read.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("aspects-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("store")).unwrap();
        std::fs::create_dir_all(root.join("cwd")).unwrap();
        Sandbox { root }
    }

    /// A fake `claude` that answers every prompt with `verdict` (the JSON the judge would return).
    fn fake_judge(&self, verdict: &str) -> PathBuf {
        let bin = self.root.join("fake-claude");
        let envelope = serde_json::json!({ "result": verdict, "is_error": false }).to_string();
        std::fs::write(&bin, format!("#!/bin/sh\ncat >/dev/null\ncat <<'EOF'\n{envelope}\nEOF\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        bin
    }

    fn mem(&self, envs: &[(&str, &str)], args: &[&str]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_mem"));
        c.args(args)
            .current_dir(self.root.join("cwd"))
            .env("MEMORY_DIR", self.root.join("store"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("MEM_NO_BG", "1")
            .env("OLLAMA_URL", "http://127.0.0.1:9")
            .env("PREJUDGE_MODEL", "claude:haiku")
            .env_remove("MEM_ASPECTS");
        for (k, v) in envs {
            c.env(k, v);
        }
        c.output().unwrap()
    }

    fn beliefs(&self) -> Vec<String> {
        std::fs::read_dir(self.root.join("store"))
            .unwrap()
            .filter_map(|e| {
                let p = e.unwrap().path();
                (p.extension()? == "md").then(|| std::fs::read_to_string(p).unwrap())
            })
            .collect()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn out(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

#[test]
fn a_bundle_is_rejected_with_the_split_and_nothing_is_written() {
    let sb = Sandbox::new();
    let judge = sb.fake_judge(r#"{"single_claim": false, "claims": ["The cache is per-process.", "Always warm it before benchmarks."], "reason": "a finding plus a rule"}"#);
    let o = sb.mem(&[("CLAUDE_BIN", judge.to_str().unwrap())], &["remember", "The cache is per-process, so always warm it before benchmarks"]);
    assert_eq!(o.status.code(), Some(3), "{}", out(&o));
    assert!(out(&o).contains("mem remember 'Always warm it before benchmarks.'"), "{}", out(&o));
    assert!(sb.beliefs().is_empty());
}

#[test]
fn the_judge_fills_what_the_author_left_out_and_the_author_wins() {
    let sb = Sandbox::new();
    let judge = sb.fake_judge(r#"{"single_claim": true, "claims": [], "reason": "", "aspects": {"kind": "finding", "grounding": "observed", "temporality": "snapshot", "audience": "team", "negative": false}}"#);
    let o = sb.mem(
        &[("CLAUDE_BIN", judge.to_str().unwrap()), ("MEM_ASPECTS", "context=staging")],
        &["remember", "The queue backs up after deploys", "--kind", "hypothesis", "--as-of", "2026-12-16"],
    );
    assert_eq!(o.status.code(), Some(0), "{}", out(&o));
    let b = &sb.beliefs()[0];
    for want in ["kind: hypothesis", "grounding: observed", "temporality: snapshot", "as_of: 2026-12-16", "context: staging", "audience: team", "tagged_by: author+judge:claude:haiku"] {
        assert!(b.contains(want), "missing {want}:\n{b}");
    }
}

#[test]
fn an_unreachable_judge_never_blocks_a_write() {
    let sb = Sandbox::new();
    let o = sb.mem(&[("CLAUDE_BIN", "/nonexistent/claude")], &["remember", "still stored", "--kind", "lead"]);
    assert_eq!(o.status.code(), Some(0), "{}", out(&o));
    assert!(out(&o).contains("prejudge unavailable"));
    assert!(sb.beliefs()[0].contains("tagged_by: author"));
}

#[test]
fn bad_aspect_values_are_usage_errors() {
    let sb = Sandbox::new();
    let o = sb.mem(&[("MEM_REMEMBER_PREJUDGE", "false")], &["remember", "x", "--kind", "vibe"]);
    assert_eq!(o.status.code(), Some(2), "{}", out(&o));
    assert!(out(&o).contains("kind must be one of"));
    assert!(sb.beliefs().is_empty());
}

#[test]
fn reads_in_a_team_context_hide_private_and_untagged_beliefs() {
    let sb = Sandbox::new();
    let off = ("MEM_REMEMBER_PREJUDGE", "false");
    sb.mem(&[off], &["remember", "zebra team fact", "--audience", "team"]);
    sb.mem(&[off], &["remember", "zebra private fact", "--audience", "private"]);
    sb.mem(&[off], &["remember", "zebra untagged fact"]);
    let all = out(&sb.mem(&[], &["recall", "zebra"]));
    assert!(all.contains("team fact") && all.contains("private fact") && all.contains("untagged fact"), "{all}");
    let team = out(&sb.mem(&[("MEM_RECALL_AUDIENCE", "team")], &["recall", "zebra"]));
    assert!(team.contains("team fact"), "{team}");
    assert!(!team.contains("private fact") && !team.contains("untagged fact"), "{team}");
}
