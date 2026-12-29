//! `mem mcp`, and the surface test it serves: one arm gets the tools, the other the command.

mod common;
use common::*;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;

/// Start a server for `session` the way Claude Code does, send the requests, close it, and return the answers by id.
fn talk(sb: &Sandbox, cwd: &std::path::Path, session: &str, asks: &[(&str, Value)]) -> Vec<Value> {
    let mut child = sb.cmd(cwd).arg("mcp").env("CLAUDE_CODE_SESSION_ID", session).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut out = Vec::new();
    writeln!(stdin, "{}", json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).unwrap();
    for (i, (method, params)) in asks.iter().enumerate() {
        writeln!(stdin, "{}", json!({"jsonrpc": "2.0", "id": i, "method": method, "params": params})).unwrap();
        let v: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        assert_eq!(v["id"], i);
        out.push(v);
    }
    drop(stdin);
    assert!(child.wait().unwrap().success());
    out
}

fn tool(name: &str, args: Value) -> (&'static str, Value) {
    ("tools/call", json!({"name": name, "arguments": args}))
}

fn text(v: &Value) -> &str {
    v["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{v}"))
}

fn events(sb: &Sandbox) -> Vec<Value> {
    std::fs::read_to_string(sb.store().join(".events.jsonl")).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

fn surface(sb: &mut Sandbox, arm: Option<&str>) {
    sb.env.push(("MEM_ANALYTICS_EXPERIMENT".into(), "surface".into()));
    sb.env.push(("MEM_ANALYTICS_EVERY".into(), "1".into()));
    if let Some(a) = arm {
        sb.env.push(("MEM_ARM".into(), a.into()));
    }
}

#[test]
fn the_tools_do_what_the_command_does_in_the_sessions_folder() {
    let mut sb = Sandbox::new("mcp-local");
    surface(&mut sb, Some("mcp"));
    let (a, b) = (sb.repo("alpha"), sb.repo("beta"));
    sb.hook(&a, json!({"session_id": "s1", "hook_event_name": "SessionStart", "source": "startup"}));
    let out = talk(
        &sb,
        &b, // where it was started doesn't matter, where the session is does
        "s1",
        &[
            ("initialize", json!({"protocolVersion": "2025-06-18"})),
            ("tools/list", json!({})),
            tool("remember", json!({"claim": "the widget cache is keyed by tenant", "evidence": "- read in cache.rs", "session": "s1"})),
            tool("recall", json!({"query": "widget cache tenant"})),
            tool("expand", json!({"ref": "nope"})),
            tool("rate", json!({"labels": [{"rank": 1, "label": "used"}], "verdict": "answered"})),
            tool("recall", json!({"query": "widget cache tenant", "dir": b.to_string_lossy()})),
            tool("recall", json!({"query": "x", "dir": "/no/such/folder"})),
            tool("rate", json!({"verdict": "splendid"})),
            tool("forget", json!({"ref": "x"})),
            ("server/discover", json!({})),
        ],
    );
    assert_eq!(out[0]["result"]["protocolVersion"], "2025-06-18");
    assert!(out[0]["result"].get("instructions").is_none(), "the plugin says it, to both arms alike");
    let names: Vec<&str> = out[1]["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["recall", "expand", "ask", "remember", "rate"]);
    assert!(text(&out[2]).contains("in scope=repo:alpha"), "{}", out[2]);
    let r = text(&out[3]);
    assert!(r.contains("the widget cache is keyed by tenant") && r.contains("`rate` with recall") && !r.contains("mem rate"), "{r}");
    assert!(text(&out[5]).starts_with("rated r"), "{}", out[5]);
    assert!(!text(&out[6]).contains("• "), "beta doesn't see alpha's: {}", out[6]);
    assert_eq!(out[7]["result"]["isError"], true);
    assert!(out[8]["result"]["isError"] == true && text(&out[8]).contains("answered"), "{}", out[8]);
    assert_eq!(out[9]["error"]["code"], -32602);
    assert_eq!(out[10]["error"]["code"], -32601);

    let log = events(&sb);
    let recall = log.iter().find(|e| e["cmd"] == "recall").unwrap();
    assert_eq!((&recall["session"], &recall["arm"], &recall["via"], &recall["repo"]), (&json!("s1"), &json!("mcp"), &json!("mcp-local"), &json!("alpha")));
    let saved = std::fs::read_dir(sb.store()).unwrap().flatten().filter(|f| f.path().extension().is_some_and(|x| x == "md")).map(|f| std::fs::read_to_string(f.path()).unwrap()).next().unwrap();
    assert!(saved.contains("via: mcp-local") && saved.contains("session: s1"), "{saved}");
}

#[test]
fn the_cli_arm_gets_no_tools_and_both_arms_get_the_same_instructions() {
    let mut said = Vec::new();
    for arm in ["cli", "mcp"] {
        let mut sb = Sandbox::new("mcp-arms");
        surface(&mut sb, Some(arm));
        let a = sb.repo("alpha");
        for ev in ["SessionStart", "SubagentStart"] {
            let c = Sandbox::context(&sb.hook(&a, json!({"session_id": "s1", "hook_event_name": ev, "source": "startup"})));
            assert!(c.contains("NEVER skip this"), "{ev}: {c}");
            assert_eq!(c.contains("mem recall"), arm == "cli", "{ev}: {c}");
            if ev == "SubagentStart" {
                said.push(c);
            }
        }
        let nudge = Sandbox::context(&sb.hook(&a, json!({"session_id": "s1", "hook_event_name": "Stop", "last_assistant_message": "It turns out the cache was stale."})));
        assert_eq!(nudge.contains("`mem remember`"), arm == "cli", "{nudge}");
        assert!(nudge.contains("as one claim"), "never held back in this test: {nudge}");
        let out = talk(&sb, &a, "s1", &[("tools/list", json!({})), tool("recall", json!({"query": "x"}))]);
        assert_eq!(out[0]["result"]["tools"].as_array().unwrap().is_empty(), arm == "cli");
        assert_eq!(out[1].get("error").is_some(), arm == "cli");
    }
    assert_eq!(said[0].lines().count(), said[1].lines().count());
}

#[test]
fn without_the_test_the_server_offers_its_tools_and_says_how_to_use_them() {
    let sb = Sandbox::new("mcp-plain");
    let a = sb.repo("alpha");
    let out = talk(&sb, &a, "s1", &[("initialize", json!({})), ("tools/list", json!({}))]);
    assert!(out[0]["result"]["instructions"].as_str().unwrap().contains("`recall` tool"));
    assert_eq!(out[1]["result"]["tools"].as_array().unwrap().len(), 5);
    let c = Sandbox::context(&sb.hook(&a, json!({"session_id": "s1", "hook_event_name": "SessionStart", "source": "startup"})));
    assert!(!c.contains("NEVER skip"), "CLAUDE.md has it: {c}");
}

#[test]
fn a_cleared_session_keeps_its_arm_and_its_server() {
    let mut sb = Sandbox::new("mcp-clear");
    surface(&mut sb, None);
    let a = sb.repo("alpha");
    let start = |sb: &Sandbox, id: &str, source: &str| Sandbox::context(&sb.hook(&a, json!({"session_id": id, "hook_event_name": "SessionStart", "source": source})));
    // one of each arm, then ids whose own hash says the opposite
    let is_mcp = |c: &str| c.contains("endoxa tools");
    let ids: Vec<(String, bool)> = (0..40).map(|i| (format!("s{i}"), is_mcp(&start(&sb, &format!("s{i}"), "startup")))).collect();
    let mcp = ids.iter().find(|x| x.1).unwrap().0.clone();
    let cli = ids.iter().find(|x| !x.1).unwrap().0.clone();
    let _ = std::fs::remove_file(sb.store().join(".hook-state.json"));
    let _ = std::fs::remove_file(sb.store().join(".events.jsonl"));

    start(&sb, &mcp, "startup");
    sb.hook(&a, json!({"session_id": mcp, "hook_event_name": "SessionEnd", "reason": "clear"}));
    let env_file = sb.root.join("claude-env");
    sb.env.push(("CLAUDE_ENV_FILE".into(), env_file.to_string_lossy().into_owned()));
    assert!(is_mcp(&start(&sb, &cli, "clear")));
    assert!(std::fs::read_to_string(&env_file).unwrap().contains("export MEM_ARM=mcp"));
    // the server Claude Code started for the first id goes on, and its calls belong to the second
    talk(&sb, &a, &mcp, &[tool("recall", json!({"query": "anything at all"}))]);
    let e = events(&sb).into_iter().find(|e| e["cmd"] == "recall").unwrap();
    assert_eq!((&e["session"], &e["arm"]), (&json!(cli), &json!("mcp")));
    assert_eq!(sb.state()["sessions"][&cli]["source"], "clear");
}

#[test]
fn a_session_counts_as_working_once_it_used_a_tool_that_isnt_memory() {
    let mut sb = Sandbox::new("mcp-worked");
    surface(&mut sb, Some("mcp"));
    let a = sb.repo("alpha");
    let t = sb.root.join("t.jsonl");
    let line = |name: &str, input: Value| json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "name": name, "input": input}]}}).to_string() + "\n";
    let stop = |sb: &Sandbox| {
        sb.hook(&a, json!({"session_id": "s1", "hook_event_name": "Stop", "transcript_path": t.to_string_lossy()}));
        events(sb).last().unwrap()["worked"].clone()
    };
    std::fs::write(&t, line("mcp__endoxa__recall", json!({})) + &line("Bash", json!({"command": "cd x && mem recall \"a; b\""})) + &line("ToolSearch", json!({}))).unwrap();
    assert_eq!(stop(&sb), false);
    std::fs::write(&t, line("Read", json!({"file_path": "x"}))).unwrap();
    assert_eq!(stop(&sb), true);
}
