//! `mem hook replay <transcript.jsonl>…` — run the Stop signals over past Claude Code sessions,
//! offline, and print where each would have fired. For calibrating on the laptop: transcripts stay
//! there, nothing is written to the store (the session record goes to a scratch file), and the
//! summary is per-signal counts.
//!
//! A transcript is JSONL: `assistant` lines carry `text` and `tool_use` blocks, `user` lines carry
//! `tool_result` blocks (with `is_error`) or a typed prompt. A typed prompt ends the previous turn,
//! which becomes a Stop event with that turn's last assistant text. Subagent (sidechain) lines are
//! skipped.

use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

pub fn cmd_replay(files: Vec<PathBuf>, cap: Option<u32>, quiet: bool) {
    let scratch = std::env::temp_dir().join(format!("mem-hook-replay-{}.json", std::process::id()));
    let _ = std::fs::remove_file(&scratch);
    std::env::set_var("MEM_HOOK_STATE", &scratch);
    std::env::set_var("MEM_HOOK_REPLAY", "1");
    // Replay is for calibrating: every signal is evaluated, including the ones off by default.
    if std::env::var("MEM_HOOKS_FAILPASS").is_err() {
        std::env::set_var("MEM_HOOKS_FAILPASS", "true");
    }
    if let Some(c) = cap {
        std::env::set_var("MEM_HOOKS_CAP", c.to_string());
    }
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut turns_total = 0usize;
    for f in &files {
        let Ok(text) = std::fs::read_to_string(f) else {
            eprintln!("can't read {}", f.display());
            continue;
        };
        let session = format!("replay-{}", f.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default());
        let (events, turns) = events_of(&text, &session);
        turns_total += turns;
        if !quiet {
            println!("== {} ({turns} turns)", f.display());
        }
        let mut turn = 0usize;
        for ev in events {
            let is_stop = ev["hook_event_name"] == "Stop";
            if is_stop {
                turn += 1;
            }
            let dir = crate::store_dir();
            let mut st = super::load_state(&dir);
            let sess = st.sessions.entry(session.clone()).or_insert_with(|| super::Session { id: session.clone(), ..Default::default() });
            let mut pairs = BTreeMap::new();
            super::record(&ev, sess, &mut pairs);
            if is_stop {
                let cfg = super::settings();
                if let Some((signal, nudge)) = super::stop::evaluate(&ev, sess, &cfg) {
                    *counts.entry(signal.to_string()).or_default() += 1;
                    if !quiet {
                        let last = ev["last_assistant_message"].as_str().unwrap_or("");
                        println!("  turn {turn}: {signal}\n    nudge: {}\n    turn ended: {}", crate::truncate(&nudge, 140), crate::truncate(last, 160));
                    }
                }
                sess.last_stop = sess.tool_calls;
            }
            super::save_state(&dir, &mut st);
        }
    }
    let _ = std::fs::remove_file(&scratch);
    println!("\n{} transcript(s), {turns_total} turns. Nudges by signal:", files.len());
    if counts.is_empty() {
        println!("  (none)");
    }
    for (k, v) in &counts {
        println!("  {k:<18} {v}");
    }
    println!("Label each firing right or wrong, and note turns that learned something with no nudge (misses).");
}

/// A tool error that is auto mode (or a permission rule) refusing the call, not the call failing.
pub fn is_denial(text: &str) -> bool {
    let l = text.to_lowercase();
    (l.contains("denied") || l.contains("blocked")) && (l.contains("auto mode") || l.contains("permission") || l.contains("classifier"))
}

/// Hook events reconstructed from one transcript, and the number of turns.
pub fn events_of(jsonl: &str, session: &str) -> (Vec<Value>, usize) {
    let mut out = Vec::new();
    let mut cmds: HashMap<String, String> = HashMap::new();
    let mut edits: HashMap<String, String> = HashMap::new();
    let mut last_text = String::new();
    let mut turns = 0usize;
    let mut in_turn = false;
    for line in jsonl.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        if v["isSidechain"].as_bool() == Some(true) {
            continue;
        }
        let content = &v["message"]["content"];
        match v["type"].as_str() {
            Some("assistant") => {
                in_turn = true;
                for b in content.as_array().into_iter().flatten() {
                    match b["type"].as_str() {
                        Some("text") => last_text = b["text"].as_str().unwrap_or("").to_string(),
                        Some("tool_use") if b["name"] == "Bash" => {
                            cmds.insert(b["id"].as_str().unwrap_or("").to_string(), b["input"]["command"].as_str().unwrap_or("").to_string());
                        }
                        Some("tool_use") if matches!(b["name"].as_str(), Some("Edit" | "Write" | "MultiEdit" | "NotebookEdit")) => {
                            edits.insert(b["id"].as_str().unwrap_or("").to_string(), b["name"].as_str().unwrap_or("").to_string());
                        }
                        _ => {}
                    }
                }
            }
            Some("user") => {
                let blocks = content.as_array().cloned().unwrap_or_default();
                let results: Vec<&Value> = blocks.iter().filter(|b| b["type"] == "tool_result").collect();
                if results.is_empty() {
                    // a typed prompt: the previous turn ended
                    if in_turn {
                        out.push(stop(session, &last_text));
                        turns += 1;
                        in_turn = false;
                    }
                    continue;
                }
                for r in results {
                    let id = r["tool_use_id"].as_str().unwrap_or("");
                    let errored = r["is_error"].as_bool() == Some(true);
                    if let Some(tool) = edits.get(id) {
                        if !errored {
                            out.push(json!({"session_id": session, "hook_event_name": "PostToolUse", "tool_name": tool, "tool_input": {}}));
                        }
                        continue;
                    }
                    let Some(cmd) = cmds.get(id) else { continue };
                    let text = match &r["content"] {
                        Value::String(s) => s.clone(),
                        Value::Array(a) => a.iter().filter_map(|x| x["text"].as_str()).collect::<Vec<_>>().join("\n"),
                        _ => String::new(),
                    };
                    if errored && is_denial(&text) {
                        // Live, auto mode sends PermissionDenied; a transcript only has the error.
                        out.push(json!({"session_id": session, "hook_event_name": "PermissionDenied", "tool_name": "Bash", "tool_input": {"command": cmd}, "reason": text}));
                    } else if errored {
                        out.push(json!({"session_id": session, "hook_event_name": "PostToolUseFailure", "tool_name": "Bash", "tool_input": {"command": cmd}, "error": text}));
                    } else {
                        out.push(json!({"session_id": session, "hook_event_name": "PostToolUse", "tool_name": "Bash", "tool_input": {"command": cmd}}));
                    }
                }
            }
            _ => {}
        }
    }
    if in_turn {
        out.push(stop(session, &last_text));
        turns += 1;
    }
    (out, turns)
}

fn stop(session: &str, last: &str) -> Value {
    json!({"session_id": session, "hook_event_name": "Stop", "stop_hook_active": false, "last_assistant_message": last})
}

#[cfg(test)]
mod denial_tests {
    use super::is_denial;

    #[test]
    fn auto_mode_refusals_are_denials_not_failures() {
        assert!(is_denial("Permission for this action was denied by the auto mode classifier."));
        assert!(!is_denial("Exit code 1\nerror: permission check passed but the build failed"));
    }
}
