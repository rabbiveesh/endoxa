//! `mem mcp`: this machine's store as MCP tools over stdin and stdout, for a Claude Code session here.
//! No port, no network, no sign-in: Claude Code starts one per session and it ends with it.
//!
//! Each call runs this same `mem` with the arguments a person would type, in the session's current
//! folder. So scoping, ranking, the prejudge, the background worker, the event log and the answer's
//! text are the command's own, and the two routes differ only in how they are reached. That is what the
//! surface test compares (`route.rs`). In its "cli" arm this offers no tools at all.
//!
//! The hosted store's `/mcp` is another thing: `serve/mcp.rs`.

use crate::{analytics, hooks, route};
use serde_json::{json, Map, Value};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

const VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];

/// The session this server was started for, and what it may offer it.
struct Host {
    session: String,
    /// The session's arm, when the surface test is on.
    arm: Option<String>,
    offers: bool,
}

pub fn cmd_mcp() {
    let session = analytics::session();
    let testing = route::testing();
    let arm = testing.then(|| analytics::arm_for(&session, route::EXPERIMENT));
    // One of endoxa's own model calls isn't a session. Nor can one without an id be given an arm.
    let offers = std::env::var_os(memory_embed::CHILD_ENV).is_none() && arm.as_deref().is_none_or(|a| a == "mcp");
    let host = Arc::new(Host { session, arm, offers });
    let mut ev = analytics::Event::start("mcp_local");
    ev.set("offers", offers);
    ev.finish();

    let out = Arc::new(Mutex::new(std::io::stdout()));
    let send = |out: &Mutex<std::io::Stdout>, v: Value| {
        let mut o = out.lock().unwrap_or_else(|e| e.into_inner());
        let _ = writeln!(o, "{v}");
        let _ = o.flush();
    };
    let mut calls = Vec::new();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            send(&out, error(&Value::Null, -32700, "not JSON"));
            continue;
        };
        let Some(id) = msg.get("id").filter(|i| i.is_string() || i.is_number()).cloned() else { continue }; // a notification
        if msg["method"] == "tools/call" {
            // A save waits for its check; a recall beside it shouldn't.
            let (host, out) = (Arc::clone(&host), Arc::clone(&out));
            calls.retain(|c: &std::thread::JoinHandle<()>| !c.is_finished());
            calls.push(std::thread::spawn(move || send(&out, call(&host, &id, &msg["params"]))));
        } else {
            send(&out, answer(&host, &id, &msg));
        }
    }
    // Claude Code closed the pipe: let a save under way finish.
    for c in calls {
        let _ = c.join();
    }
}

fn result(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn answer(host: &Host, id: &Value, msg: &Value) -> Value {
    match msg["method"].as_str().unwrap_or("") {
        "initialize" => {
            let asked = msg["params"]["protocolVersion"].as_str().unwrap_or("");
            let v = VERSIONS.iter().find(|v| **v == asked).unwrap_or(&VERSIONS[0]);
            let mut r = json!({
                "protocolVersion": v, "capabilities": { "tools": {} },
                "serverInfo": { "name": "endoxa", "title": "endoxa memory", "version": env!("CARGO_PKG_VERSION") },
            });
            // Under the test the plugin says it at session start, to both arms alike.
            if host.offers && host.arm.is_none() {
                route::hook_speaks_tools(true);
                r["instructions"] = json!(route::instructions());
            }
            result(id, r)
        }
        "ping" => result(id, json!({})),
        "tools/list" => result(id, json!({ "tools": if host.offers { tools() } else { json!([]) } })),
        _ => error(id, -32601, "Method not found"),
    }
}

fn tools() -> Value {
    let dir = json!({ "type": "string", "description": "The folder you are working in, if it isn't the session's current one (a worktree, another repository)." });
    let read = |title: &str| json!({ "title": title, "readOnlyHint": true, "openWorldHint": false });
    let write = |title: &str| json!({ "title": title, "readOnlyHint": false, "destructiveHint": false, "openWorldHint": false });
    let labels = json!(analytics::LABELS);
    json!([
        {
            "name": "recall",
            "description": "Search the user's long-term memory. Call it before starting a task and before assuming, investigating or choosing something: earlier sessions may have settled it. Returns ranked claims; expand one to see its evidence and what it replaced.",
            "inputSchema": { "type": "object", "properties": {
                "query": { "type": "string", "description": "A few words or a question on one topic." },
                "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Most results to return (default 10)." },
                "dir": dir
            }, "required": ["query"] },
            "annotations": read("Recall memories")
        },
        {
            "name": "expand",
            "description": "Show one memory with where it came from and the memories linked to it.",
            "inputSchema": { "type": "object", "properties": {
                "ref": { "type": "string", "description": "The name shown in [brackets] by recall, or an id." },
                "dir": dir
            }, "required": ["ref"] },
            "annotations": read("Expand a memory")
        },
        {
            "name": "ask",
            "description": "Get one answer reduced from several memories, with sources, conflicts and gaps. Slower than recall, because a model writes it; use it when the memories disagree or the answer is spread over many.",
            "inputSchema": { "type": "object", "properties": { "question": { "type": "string" }, "dir": dir }, "required": ["question"] },
            "annotations": read("Ask the memory")
        },
        {
            "name": "remember",
            "description": "Save one thing a later session would need and couldn't read from the code: a decision and its reason, a preference, a root cause, a dead end. One self-contained claim per call; a claim that packs several is sent back with the split. Never store secrets.",
            "inputSchema": { "type": "object", "properties": {
                "claim": { "type": "string", "description": "One sentence that makes sense on its own, with names instead of \"this\" or \"it\"." },
                "evidence": { "type": "string", "description": "Why it is true or how you know: the detail that doesn't belong in the claim." },
                "everywhere": { "type": "boolean", "description": "True when it holds in every repository, like a personal preference." },
                "scope": { "type": "array", "items": { "type": "string" }, "description": "Optional: where it holds, as repo, product, toolchain, machine, global, or type:value like toolchain:rust. Left out, it is worked out for you." },
                "supersedes": { "type": "string", "description": "The name shown in [brackets] of a memory this one replaces because it is no longer true, or its id. Say in `evidence` what you saw that shows it." },
                "both_hold": { "type": "array", "items": { "type": "string" }, "description": "Two contested memories that don't really contradict each other, by name, when this claim says how both hold." },
                "kind": { "type": "string", "description": "Optional: what sort of claim it is. Left out, it is worked out for you.", "enum": memory_core::Aspects::VOCAB[0].1 },
                "refs": { "type": "array", "items": { "type": "string" }, "description": "Files, commits, PRs or links that back it." },
                "session": { "type": "string", "description": "Leave it out: the session is known." },
                "dir": dir
            }, "required": ["claim"] },
            "annotations": write("Save a memory")
        },
        {
            "name": "rate",
            "description": "Say how useful a recall was, after using it. This is how the memory's search gets better.",
            "inputSchema": { "type": "object", "properties": {
                "recall": { "type": "string", "description": "The recall's id, like r1a2b3c. Left out: the last one." },
                "labels": { "type": "array", "items": { "type": "object", "properties": {
                    "rank": { "type": "integer", "minimum": 1, "description": "Its place in the list, from 1." },
                    "label": { "type": "string", "enum": labels }
                }, "required": ["rank", "label"] } },
                "rest": { "type": "string", "enum": labels, "description": "The label for every hit you don't name." },
                "verdict": { "type": "string", "enum": analytics::VERDICTS }
            } },
            "annotations": write("Rate a recall")
        }
    ])
}

/// A tool call as the `mem` command line it stands for. `Err` is for the model to read.
fn command(name: &str, a: &Map<String, Value>) -> Option<Result<Vec<String>, String>> {
    let text = |k: &str| a.get(k).and_then(Value::as_str).map(str::trim).filter(|x| !x.is_empty()).map(String::from);
    let list = |k: &str| a.get(k).and_then(Value::as_array).map(|v| v.iter().filter_map(Value::as_str).map(String::from).collect::<Vec<_>>()).unwrap_or_default();
    let mut args = vec![name.to_string()];
    // What the call is about goes last, after `--`, so that no text can be taken for a flag. A value
    // that could be is joined to its flag for the same reason.
    let last = match name {
        "recall" => {
            args.extend(a.get("limit").and_then(Value::as_u64).map(|n| format!("--limit={}", n.clamp(1, 50))));
            "query"
        }
        "expand" => "ref",
        "ask" => "question",
        "remember" => {
            args.extend(text("evidence").map(|b| format!("--body={b}")));
            args.extend(text("supersedes").map(|b| format!("--supersedes={b}")));
            args.extend(list("both_hold").iter().map(|b| format!("--both-hold={b}")));
            args.extend(text("kind").map(|b| format!("--kind={b}")));
            args.extend(list("scope").iter().map(|x| format!("--scope={x}")));
            args.extend(list("refs").iter().map(|x| format!("--ref={x}")));
            if a.get("everywhere").and_then(Value::as_bool) == Some(true) {
                args.push("--global".into());
            }
            "claim"
        }
        "rate" => {
            args.extend(text("verdict").map(|v| format!("--verdict={v}")));
            args.push("--".into());
            args.extend(text("recall"));
            for l in a.get("labels").and_then(Value::as_array).into_iter().flatten() {
                let (Some(rank), Some(label)) = (l["rank"].as_u64(), l["label"].as_str()) else {
                    return Some(Err("each label needs a `rank` and a `label`".into()));
                };
                args.push(format!("{rank}:{label}"));
            }
            args.extend(text("rest").map(|l| format!("*:{l}")));
            return Some(Ok(args));
        }
        _ => return None,
    };
    let Some(x) = text(last) else { return Some(Err(format!("{name} needs `{last}`"))) };
    args.push("--".into());
    args.push(x);
    Some(Ok(args))
}

fn call(host: &Host, id: &Value, params: &Value) -> Value {
    let name = params["name"].as_str().unwrap_or("");
    let empty = Map::new();
    let args = params["arguments"].as_object().unwrap_or(&empty);
    let said = |text: String, bad: bool| result(id, json!({ "content": [{ "type": "text", "text": text }], "isError": bad }));
    let cmd = match command(name, args).filter(|_| host.offers) {
        Some(Ok(c)) => c,
        Some(Err(e)) => return said(e, true),
        None => return error(id, -32602, &format!("Unknown tool: {name}")),
    };
    let (session, folder) = hooks::whereabouts(&crate::store_dir(), &host.session);
    let dir = match args.get("dir").and_then(Value::as_str).map(str::trim).filter(|d| !d.is_empty()) {
        Some(d) if Path::new(d).is_dir() => Some(PathBuf::from(d)),
        Some(d) => return said(format!("There is no folder {d}. Leave `dir` out to use the session's current one."), true),
        None => folder.or_else(|| std::env::var("CLAUDE_PROJECT_DIR").ok()).map(PathBuf::from).filter(|p| p.is_dir()),
    };
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => return said(format!("can't run mem: {e}"), true),
    };
    let mut c = Command::new(exe);
    c.args(&cmd).stdin(Stdio::null()).env(route::VIA_ENV, route::LOCAL).env("MEM_SESSION", session);
    if let Some(a) = &host.arm {
        c.env("MEM_ARM", a);
    }
    if let Some(d) = dir {
        c.current_dir(d);
    }
    match c.output() {
        Ok(o) => {
            let text = [&o.stderr, &o.stdout].map(|b| String::from_utf8_lossy(b).trim_end().to_string()).into_iter().filter(|t| !t.trim().is_empty()).collect::<Vec<_>>().join("\n");
            said(if text.is_empty() { "Done.".into() } else { text }, !o.status.success())
        }
        Err(e) => said(format!("can't run mem: {e}"), true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_become_commands_and_text_never_a_flag() {
        let args = |n: &str, v: Value| command(n, v.as_object().unwrap()).unwrap();
        assert_eq!(args("recall", json!({"query": "--help me", "limit": 3})).unwrap(), ["recall", "--limit=3", "--", "--help me"]);
        assert_eq!(
            args("remember", json!({"claim": "a is b", "evidence": "- seen", "everywhere": true, "scope": ["toolchain:rust"], "session": "x"})).unwrap(),
            ["remember", "--body=- seen", "--scope=toolchain:rust", "--global", "--", "a is b"]
        );
        assert_eq!(
            args("remember", json!({"claim": "a is b", "both_hold": ["x", "--y"]})).unwrap(),
            ["remember", "--both-hold=x", "--both-hold=--y", "--", "a is b"]
        );
        assert_eq!(
            args("rate", json!({"recall": "r1a2b3c", "labels": [{"rank": 1, "label": "used"}], "rest": "irrelevant", "verdict": "partial"})).unwrap(),
            ["rate", "--verdict=partial", "--", "r1a2b3c", "1:used", "*:irrelevant"]
        );
        assert!(args("recall", json!({"query": " "})).unwrap_err().contains("query"));
        assert!(command("forget", &Map::new()).is_none(), "no delete");
    }
}
