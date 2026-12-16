//! Session end: judge where the branch stands in the background, then mention its loose ends on
//! the next `mem` command (and the next session start) on that branch.
//!
//! SessionEnd can't talk to Claude and has ~1.5 s, so it only records the session (the core does)
//! and hands a synthetic `__BranchStatus` event to a detached `mem hook`. That job gathers, for the
//! session's repo and branch:
//!
//! - **loose ends** (mechanical): leads still open in the branch's scope, leads whose outcome was
//!   asked for and never given, failures that never turned into a pass, and commits on the branch
//!   with no belief written during the session;
//! - **a summary** (judge, optional): what the branch was trying and what's done, from the session's
//!   beliefs, the open leads and `git log`. An unreachable judge leaves the summary out.
//!
//! The status goes to `.branch-status.json` (derived; it goes stale as soon as work resumes, so it
//! never enters the belief log). `recall`, `plan` and `scope` print one line when the current
//! branch has a status with loose ends not yet mentioned, then stay quiet until a newer status.

use super::{HookSettings, Session};
use crate::plan::s;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

const STATUS_FILE: &str = ".branch-status.json";

#[derive(Default, Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct BranchStatus {
    pub at: String,
    pub session: String,
    pub trying: String,
    pub done: String,
    pub loose: Vec<String>,
    /// Already mentioned on a `mem` command.
    pub shown: bool,
}

fn load(dir: &Path) -> BTreeMap<String, BranchStatus> {
    std::fs::read_to_string(dir.join(STATUS_FILE)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn save(dir: &Path, m: &BTreeMap<String, BranchStatus>) {
    if let Ok(json) = serde_json::to_string_pretty(m) {
        let tmp = dir.join(format!("{STATUS_FILE}.tmp"));
        if std::fs::write(&tmp, json + "\n").is_ok() {
            let _ = std::fs::rename(&tmp, dir.join(STATUS_FILE));
        }
    }
}

/// `repo` or `repo@branch` (the default branch is just the repo), the key statuses are filed under.
fn key_here() -> Option<String> {
    let repo = crate::repo_id()?;
    Some(match crate::current_branch().filter(|b| !crate::is_default_branch(b)) {
        Some(b) => format!("{repo}@{b}"),
        None => repo,
    })
}

pub fn handle(ev: &Value, sess: &mut Session, _cfg: &HookSettings) -> Option<String> {
    match s(ev, "hook_event_name") {
        "SessionEnd" => {
            if sess.repo.is_some() && std::env::var("MEM_NO_BG").is_err() {
                spawn_status_job(&sess.id, &sess.cwd);
            }
            None
        }
        "__BranchStatus" => {
            if let Some(st) = judge_status(sess) {
                if let Some(key) = key_here() {
                    let dir = crate::store_dir();
                    let mut m = load(&dir);
                    m.insert(key, st);
                    save(&dir, &m);
                }
            }
            None
        }
        // A new session on a branch with loose ends hears about them first.
        "SessionStart" => key_here().and_then(|k| load(&crate::store_dir()).get(&k).cloned()).filter(|st| !st.loose.is_empty()).map(|st| {
            let mut out = format!("endoxa: when the last session on this branch ended ({}), it left loose ends:", &st.at[..st.at.len().min(16)]);
            if !st.trying.is_empty() {
                out.push_str(&format!("\nIt was working on: {}", st.trying));
            }
            for l in &st.loose {
                out.push_str(&format!("\n- {l}"));
            }
            out
        }),
        _ => None,
    }
}

/// Detach `mem hook` with a `__BranchStatus` event on stdin; return at once.
fn spawn_status_job(session: &str, cwd: &str) {
    let Ok(exe) = std::env::current_exe() else { return };
    let ev = json!({"session_id": session, "hook_event_name": "__BranchStatus", "cwd": cwd});
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("hook").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    if let Ok(mut child) = cmd.spawn() {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(ev.to_string().as_bytes());
        }
    }
}

/// The loose ends (mechanical) and, if a judge answers, the summary.
fn judge_status(sess: &Session) -> Option<BranchStatus> {
    let dir = crate::store_dir();
    let mut loose: Vec<String> = Vec::new();

    let g = crate::Graph::load_dir(&dir).ok()?;
    let sg = crate::scoped_graph(&g, &crate::active_scopes());
    let defeated = sg.defeated();
    let home = crate::write_scope(false);
    let current = sg.current_content(&defeated);
    let open: Vec<_> = current
        .iter()
        .filter(|b| crate::belief_scope(b) == home && matches!(b.aspects.kind.as_deref(), Some("lead" | "hypothesis")))
        .collect();
    for b in &open {
        loose.push(format!("open {}: [{}] {}", b.aspects.kind.as_deref().unwrap_or("lead"), b.slug, crate::truncate(&b.claim, 100)));
    }
    for (slug, subject) in crate::plan::asked_unresolved(&sess.id) {
        if !open.iter().any(|b| b.slug == slug) {
            loose.push(format!("lead closed without an outcome: [{slug}] {}", crate::truncate(&subject, 100)));
        }
    }
    let mut unfixed: Vec<String> = Vec::new();
    for f in sess.failures.iter().filter(|f| !f.passed) {
        if !unfixed.contains(&f.key) {
            unfixed.push(f.key.clone());
        }
    }
    if !unfixed.is_empty() {
        loose.push(format!("still failing at the end: {}", unfixed.iter().take(4).map(|k| format!("`{k}`")).collect::<Vec<_>>().join(", ")));
    }
    // Beliefs written this session on this branch (the plan's own leads don't count as remembering).
    let written: Vec<_> = current
        .iter()
        .filter(|b| crate::belief_scope(b) == home && b.txn_time >= sess.started)
        .filter(|b| b.aspects.tagged_by.as_deref() != Some("plan-hook"))
        .collect();
    let commits = crate::git(&["log", "--oneline", "--since", &sess.started, "-n", "30"]).map(|l| l.lines().count()).unwrap_or(0);
    if commits > 0 && written.is_empty() && sess.mem_writes == 0 {
        loose.push(format!("{commits} commit(s) this session and nothing remembered about them"));
    }

    let (trying, done) = summarize(&written.iter().map(|b| b.claim.clone()).collect::<Vec<_>>(), &open.iter().map(|b| b.claim.clone()).collect::<Vec<_>>());
    Some(BranchStatus { at: crate::iso_now(), session: sess.id.clone(), trying, done, loose, shown: false })
}

const SUMMARY: &str = "You summarize where a branch of work stands, for the next session that picks it up. \
From the commit subjects, the things learned this session, and the open leads, reply with ONLY JSON: \
{\"trying\": \"<what the branch is trying to do, one short sentence>\", \"done\": \"<what is finished, one short sentence>\"}. \
Use only what is given. If it doesn't say, use \"\".";

/// One judge call; empty strings when the judge is off or unreachable.
fn summarize(learned: &[String], open: &[String]) -> (String, String) {
    let model = match std::env::var("BRANCH_STATUS_MODEL") {
        Ok(m) if m == "off" => return (String::new(), String::new()),
        Ok(m) => m,
        Err(_) => crate::load_settings().remember.prejudge_model,
    };
    let commits = crate::git(&["log", "--format=%s", "-n", "15"]).unwrap_or_default();
    let user = format!(
        "BRANCH: {}\nCOMMITS (newest first):\n{commits}\nLEARNED THIS SESSION:\n{}\nOPEN LEADS:\n{}\n",
        crate::current_branch().unwrap_or_default(),
        learned.iter().map(|c| format!("- {c}")).collect::<Vec<_>>().join("\n"),
        open.iter().map(|c| format!("- {c}")).collect::<Vec<_>>().join("\n"),
    );
    let oll = memory_embed::Ollama::from_env();
    match memory_embed::chat_json(&oll.url, &model, SUMMARY, &user) {
        Ok(v) => (
            v.get("trying").and_then(Value::as_str).unwrap_or("").trim().to_string(),
            v.get("done").and_then(Value::as_str).unwrap_or("").trim().to_string(),
        ),
        Err(_) => (String::new(), String::new()),
    }
}

/// One line on a `mem` command when this branch has loose ends not yet mentioned. Marks it shown.
pub fn surface_loose_ends() {
    if !super::settings().end {
        return;
    }
    let Some(key) = key_here() else { return };
    let dir = crate::store_dir();
    let mut m = load(&dir);
    let Some(st) = m.get_mut(&key) else { return };
    if st.shown || st.loose.is_empty() {
        return;
    }
    st.shown = true;
    let first = crate::truncate(&st.loose[0], 90);
    let more = if st.loose.len() > 1 { format!(" (+{} more)", st.loose.len() - 1) } else { String::new() };
    println!("⚐ loose ends on {key} from the last session: {first}{more}. Open leads: mem plan\n");
    save(&dir, &m);
}
