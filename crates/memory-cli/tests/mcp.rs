//! `/mcp`: the tools over both protocol eras, and signing in with Google, driven the way Claude
//! drives them. Google, the client's metadata document and the Claude API are one local fake.

mod common;
use common::{free_port, Sandbox};
use memory_core::hash::sha256;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Server(Child, u16);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(sb: &Sandbox, port: u16, env: &[(&str, &str)]) -> Server {
    let mut cmd = sb.cmd(&sb.root);
    for (k, v) in env {
        // An empty value takes the variable away.
        if v.is_empty() { cmd.env_remove(k) } else { cmd.env(k, v) };
    }
    let child = cmd
        .env("NO_PROXY", "127.0.0.1")
        .args(["serve", "--port", &port.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let t = Instant::now();
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(t.elapsed() < Duration::from_secs(10), "mem serve never came up");
        std::thread::sleep(Duration::from_millis(50));
    }
    Server(child, port)
}

struct Reply {
    status: u16,
    headers: HashMap<String, String>,
    text: String,
    json: Value,
}

fn http(port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Reply {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let extra: String = headers.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
    write!(s, "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{extra}Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let (head, text) = out.split_once("\r\n\r\n").unwrap();
    Reply {
        status: head[9..12].parse().unwrap(),
        headers: head.lines().skip(1).filter_map(|l| l.split_once(": ")).map(|(k, v)| (k.to_lowercase(), v.to_string())).collect(),
        text: text.to_string(),
        json: serde_json::from_str(text).unwrap_or(Value::Null),
    }
}

/// A 2025-11-25 call, as a client past its `initialize` sends it.
fn rpc(port: u16, auth: &str, method: &str, params: Value) -> Reply {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }).to_string();
    let bearer = format!("Bearer {auth}");
    http(port, "POST", "/mcp", &[("MCP-Protocol-Version", "2025-11-25"), ("Mcp-Session-Id", "abc"), ("Authorization", &bearer)], &body)
}

/// A tool's text, and whether it is an error.
fn tool(port: u16, auth: &str, name: &str, mut args: Value) -> (String, bool) {
    if name == "remember" && args.get("session").is_none() {
        args["session"] = json!("cse_01abcdefghijkl");
    }
    let r = rpc(port, auth, "tools/call", json!({ "name": name, "arguments": args }));
    assert_eq!(r.status, 200, "{}", r.text);
    let res = &r.json["result"];
    (res["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{}", r.text)).to_string(), res["isError"] == true)
}

fn events(sb: &Sandbox) -> Vec<Value> {
    std::fs::read_to_string(sb.store().join(".events.jsonl")).unwrap_or_default().lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

fn b64url(b: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let bits: String = b.iter().map(|x| format!("{x:08b}")).collect();
    bits.as_bytes().chunks(6).map(|c| T[usize::from_str_radix(&format!("{:0<6}", std::str::from_utf8(c).unwrap()), 2).unwrap()] as char).collect()
}

fn param(url: &str, k: &str) -> String {
    url.split(['?', '&']).find_map(|p| p.strip_prefix(&format!("{k}="))).unwrap_or_else(|| panic!("no {k} in {url}")).to_string()
}

/// Everything the server calls out to. Google's code is `<email>|<nonce>`, handed back as claims.
struct Fake {
    port: u16,
    seen: Arc<Mutex<Vec<(String, String)>>>,
}

fn fake() -> Fake {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            let mut r = BufReader::new(s.try_clone().unwrap());
            let (mut head, mut len) = (String::new(), 0);
            loop {
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                    len = n.trim().parse().unwrap();
                }
                head.push_str(&line);
            }
            let mut body = vec![0; len];
            r.read_exact(&mut body).unwrap();
            let body = String::from_utf8(body).unwrap();
            let path = head.split(' ').nth(1).unwrap().to_string();
            let out = match path.as_str() {
                "/client.json" => json!({ "client_id": format!("http://127.0.0.1:{port}/client.json"), "redirect_uris": ["http://localhost/callback"] }),
                "/google" => {
                    let code = param(&format!("?{body}"), "code").replace("%7C", "|").replace("%40", "@");
                    let (email, nonce) = code.split_once('|').unwrap();
                    let claims = json!({ "iss": "https://accounts.google.com", "aud": "gid", "exp": 4102444800u64, "nonce": nonce, "email": email, "email_verified": "true" });
                    json!({ "id_token": format!("e30.{}.sig", b64url(claims.to_string().as_bytes())) })
                }
                // Each identity token is good once, and "short" ones buy a token about to run out.
                "/v1/oauth/token" => {
                    let jwt = serde_json::from_str::<Value>(&body).unwrap()["assertion"].as_str().unwrap().to_string();
                    assert!(!log.lock().unwrap().iter().any(|(_, b): &(String, String)| b.contains(&jwt)), "{jwt} was sent twice");
                    json!({ "access_token": format!("sk-ant-oat01-{jwt}"), "token_type": "Bearer", "expires_in": if jwt.contains("short") { 20 } else { 600 } })
                }
                "/api/embed" => json!({ "embeddings": vec![[0.6, 0.8]; serde_json::from_str::<Value>(&body).unwrap()["input"].as_array().map_or(1, Vec::len)] }),
                _ => json!({ "stop_reason": "end_turn", "content": [{ "type": "thinking", "thinking": "" }, { "type": "text", "text":
                    r#"{"single_claim": true, "claims": [], "reason": "", "aspects": {"kind": "decision"}, "scopes": ["repo"]}"# }] }),
            }
            .to_string();
            log.lock().unwrap().push((head, body));
            let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}", out.len());
        }
    });
    Fake { port, seen }
}

/// A memory rated stale is handed back to its rater, and two that contradict each other can be settled.
#[test]
fn what_a_session_finds_wrong_it_puts_right() {
    let sb = Sandbox::new("settle");
    let srv = start(&sb, free_port(), &[("MEM_SERVE_TOKEN", "sekrit")]);
    let (p, t) = (srv.1, "sekrit");
    let call = |name: &str, mut a: Value| {
        a["repo"] = json!("dana/widgets");
        tool(p, t, name, a)
    };
    let name_of = |out: &str| out.split(['[', ']']).nth(1).unwrap_or_else(|| panic!("{out}")).to_string();
    let save = |a: Value| name_of(&call("remember", a).0);
    let recall = |q: &str| call("recall", json!({ "query": q })).0;
    let id_of = |out: &str| out.split("(recall ").nth(1).map(|x| x[..7].to_string()).unwrap_or_else(|| out.split("with recall \"").nth(1).unwrap()[..7].to_string());

    let old = save(json!({ "claim": "The gizmo queue holds ten jobs." }));
    let rule = save(json!({ "claim": "Dana wants gizmo names in lower case.", "kind": "preference" }));
    let out = recall("gizmo queue names");
    let at = |n: &str| out.lines().find(|l| l.contains(n)).unwrap().split('.').next().unwrap().parse::<u64>().unwrap();
    let (said, _) = call("rate", json!({ "recall": id_of(&out), "labels": [{ "rank": at(&old), "label": "stale" }, { "rank": at(&rule), "label": "used" }] }));
    assert!(said.contains(&format!("[{old}]")) && said.contains("`supersedes`") && !said.contains(&rule), "{said}");
    assert!(recall("gizmo queue").contains(&old), "a rating alone hides nothing");
    call("remember", json!({ "claim": "The gizmo queue holds fifty jobs.", "supersedes": old, "evidence": "QUEUE=50 in queue.rs" }));
    let (said, _) = call("rate", json!({ "recall": id_of(&out), "labels": [{ "rank": at(&old), "label": "stale" }] }));
    assert!(!said.contains(&old), "it no longer stands: {said}");

    // Two that clash, one of them false, say.
    let a = save(json!({ "claim": "The gizmo lock is taken on every read." }));
    let b = save(json!({ "claim": "The gizmo lock is never taken when reading." }));
    let (out, err) = call("remember", json!({ "claim": "The gizmo lock is fine.", "both_hold": [a, b] }));
    assert!(err && out.contains("nothing to settle"), "{out}");
    let id = |slug: &str| {
        let md = std::fs::read_dir(sb.store()).unwrap().flatten().filter_map(|e| std::fs::read_to_string(e.path()).ok()).find(|m| m.contains(&format!("slug: {slug}\n"))).unwrap();
        md.split("id: ").nth(1).unwrap().lines().next().unwrap().to_string()
    };
    std::fs::write(
        sb.store().join("b_c1a5h0000000.md"),
        format!("---\nid: b_c1a5h0000000\nslug: rel-c1a5h0000000\nscope: repo:widgets\nclaim:\n  kind: text\n  text: >-\n    clash\nauthor:\n  kind: linker\n  id: judge@1\nrelation:\n  kind: attacks\n  subject: {}\n  object: {}\nedges: []\n---\n\n", id(&a), id(&b)),
    )
    .unwrap();
    let out = recall("gizmo lock reading");
    assert!(out.contains("CONTESTED") && out.contains("`both_hold`"), "{out}");
    let (out, err) = call("remember", json!({ "claim": "The gizmo lock is taken on every read of the disk, and never on one of the cache.", "both_hold": [a, b], "evidence": "lock.rs:40" }));
    assert!(!err, "{out}");
    let why = name_of(&out);
    let out = recall("gizmo lock reading");
    assert!(!out.contains("CONTESTED") && out.contains(&a) && out.contains(&b), "both stay, unmarked: {out}");
    // It holds as long as the memory that says so does.
    sb.mem(&sb.repo("widgets"), &["forget", &id(&why)]);
    assert!(recall("gizmo lock reading").contains("CONTESTED"));

    let ev = events(&sb);
    assert!(ev.iter().any(|e| e["settle"] == json!([id(&old)])) && ev.iter().any(|e| e["replaced"] == json!([id(&old)])) && ev.iter().any(|e| e["both_hold"] == 1));
    let stats = sb.mem(&sb.root, &["stats"]);
    assert!(stats.contains("settling  1 memories rated no longer true were handed back, 1 replaced since · 1 contradiction(s) settled as both holding"), "{stats}");
}

/// What an agent finds out against a decision of the user's stands beside it, and whoever recalls either is
/// told to go by the newer and ask afterwards. Only the user's own answer settles it.
#[test]
fn a_clash_with_the_users_decision_is_put_to_the_user() {
    let sb = Sandbox::new("theirs");
    let srv = start(&sb, free_port(), &[("MEM_SERVE_TOKEN", "sekrit")]);
    let (p, t) = (srv.1, "sekrit");
    let call = |name: &str, mut a: Value| {
        a["repo"] = json!("dana/widgets");
        tool(p, t, name, a)
    };
    let at = sb.repo("widgets");
    let name_of = |out: &str| out.split(['[', ']']).nth(1).unwrap_or_else(|| panic!("{out}")).to_string();
    let decided = "Dana decided that gizmo answers are shared between queries.";
    let theirs = name_of(&sb.mem(&at, &["remember", "--scope", "repo", "--kind", "decision", "--grounding", "told_by_user", decided]));
    let found = "Sharing gizmo answers between queries makes them depend on asking order.";
    let (out, err) = call("remember", json!({ "claim": found, "supersedes": theirs, "evidence": "order.rs:12" }));
    assert!(!err && out.contains("the user's own decision, so it isn't hidden") && out.contains(&theirs), "{out}");
    let finding = name_of(&out);

    // Whichever side comes up, both are shown and nobody is told to settle it alone.
    let (out, _) = call("recall", json!({ "query": "gizmo answers shared between queries" }));
    assert!(out.contains("ASK THE USER") && out.contains(&format!("The user decided: [{theirs}] {decided}")) && out.contains(&format!("Against it (newer): [{finding}] {found}")), "{out}");
    assert!(out.contains("go by the newer one and ask the user afterwards") && out.contains("go ahead without waiting") && !out.contains("If your work shows which"), "{out}");
    let (out, _) = call("recall", json!({ "query": "asking order", "limit": 1 }));
    assert!(out.contains(&format!("The user decided: [{theirs}]")), "{out}");
    for name in [&theirs, &finding] {
        assert!(call("expand", json!({ "ref": name })).0.contains("ASK THE USER"));
        assert!(sb.mem(&at, &["expand", name]).contains("ASK THE USER"));
    }
    let out = sb.mem(&at, &["recall", "gizmo answers shared"]);
    assert!(out.contains("⚠ ASK THE USER") && out.contains("`mem remember --grounding told_by_user`") && !out.contains("If your work shows which"), "{out}");

    // An agent can't declare that both hold either.
    let (out, err) = call("remember", json!({ "claim": "Gizmo answers may be shared where order is fixed.", "both_hold": [theirs, finding], "evidence": "order.rs:12" }));
    assert!(!err && out.contains("it isn't hidden"), "{out}");
    assert!(call("recall", json!({ "query": "gizmo answers shared between queries" })).0.contains("ASK THE USER"));

    // The user's answer does.
    let out = sb.mem(&at, &["remember", "--scope", "repo", "--kind", "decision", "--grounding", "told_by_user", "--supersedes", &theirs, "Dana decided that gizmo answers are shared within one query only."]);
    assert!(!out.contains("isn't hidden"), "{out}");
    let (out, _) = call("recall", json!({ "query": "gizmo answers shared between queries" }));
    assert!(!out.contains("ASK THE USER") && !out.contains(&theirs) && out.contains(&finding), "{out}");

    let ev = events(&sb);
    assert!(ev.iter().any(|e| e["kept"] == 1 && e["replaced"] == json!([])) && ev.iter().any(|e| e["cmd"] == "recall" && e["ask_user"] == 1));
    let stats = sb.mem(&sb.root, &["stats"]);
    assert!(stats.contains("ask user  ") && stats.contains("2 save(s) didn't get to overrule one"), "{stats}");
}

#[test]
fn a_store_being_moved_answers_recalls_and_takes_no_saves() {
    let sb = Sandbox::new("mcp-paused");
    let srv = start(&sb, free_port(), &[("MEM_SERVE_TOKEN", "sekrit")]);
    let (p, t) = (srv.1, "sekrit");
    let save = |claim: &str| tool(p, t, "remember", json!({ "claim": claim, "repo": "dana/widgets" }));
    let (out, err) = save("The widget cache expires after an hour.");
    assert!(!err, "{out}");
    std::fs::write(sb.store().join(".paused"), "").unwrap();
    let (out, err) = save("Widget labels are printed upside down.");
    assert!(err && out.contains("NOT saved") && out.contains("5 minutes"), "{out}");
    let (out, err) = tool(p, t, "recall", json!({ "query": "widget cache", "repo": "dana/widgets" }));
    assert!(!err && out.contains("expires after an hour"), "{out}");
    std::fs::remove_file(sb.store().join(".paused")).unwrap();
    let (out, err) = save("Widget labels are printed upside down.");
    assert!(!err, "{out}");
}

#[test]
fn a_cloud_session_saves_and_recalls() {
    let sb = Sandbox::new("mcp");
    let srv = start(&sb, free_port(), &[("MEM_SERVE_TOKEN", "sekrit")]);
    let (p, t) = (srv.1, "sekrit");

    let hello = rpc(p, t, "initialize", json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "x", "version": "1" } }));
    assert_eq!(hello.json["result"]["protocolVersion"], "2025-06-18");
    assert!(hello.json["result"]["instructions"].as_str().unwrap().contains("recall"));
    assert!(hello.headers.contains_key("mcp-session-id"));
    let note = http(p, "POST", "/mcp", &[("Authorization", "Bearer sekrit")], r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    assert_eq!((note.status, note.text.as_str()), (202, ""));
    let names: Vec<String> = rpc(p, t, "tools/list", json!({})).json["result"]["tools"].as_array().unwrap().iter().map(|x| x["name"].as_str().unwrap().to_string()).collect();
    assert_eq!(names, ["recall", "expand", "ask", "remember", "rate", "status"]);

    // It has to say where a memory holds, in a repo's name.
    let (out, err) = tool(p, t, "remember", json!({ "claim": "The widget cache expires after an hour." }));
    assert!(err && out.contains("everywhere"), "{out}");
    let (out, err) = tool(p, t, "remember", json!({ "claim": "The widget cache expires after an hour.", "repo": "not a repo" }));
    assert!(err && out.contains("owner/name"), "{out}");
    assert_eq!(std::fs::read_dir(sb.store()).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|x| x == "md")).count(), 0, "nothing was saved");

    let (out, err) = tool(p, t, "remember", json!({ "claim": "The widget cache expires after an hour.", "evidence": "Read off the CDN config.", "repo": "dana/widgets" }));
    assert!(!err && out.contains("repo:widgets"), "{out}");
    let slug = out.split(['[', ']']).nth(1).unwrap().to_string();

    let (out, _) = tool(p, t, "recall", json!({ "query": "widget cache", "repo": "dana/widgets", "branch": "claude/some-work" }));
    assert!(out.contains(&slug) && out.contains("rate"), "{out}");
    let recall = out.split('"').nth(1).unwrap().to_string();
    let (out, err) = tool(p, t, "expand", json!({ "ref": slug, "repo": "dana/widgets" }));
    assert!(!err && out.contains("CDN config"), "{out}");
    let (out, err) = tool(p, t, "rate", json!({ "recall": recall, "labels": [{ "rank": 1, "label": "used" }], "verdict": "answered" }));
    assert!(!err, "{out}");

    // Replacing it works from another place than the server's own.
    let day = json!({ "claim": "The widget cache now expires after a day.", "repo": "dana/widgets", "supersedes": slug });
    let (out, err) = tool(p, t, "remember", day.clone());
    assert!(err && out.contains("`evidence`"), "hiding a memory takes a reason: {out}");
    let mut day = day;
    day["evidence"] = json!("max-age=86400 in cdn.toml");
    let (out, _) = tool(p, t, "remember", day);
    assert!(!out.contains("no memory"), "{out}");
    let (out, _) = tool(p, t, "expand", json!({ "ref": slug, "repo": "dana/widgets" }));
    assert!(out.contains("superseded by"), "{out}");
    let (out, _) = tool(p, t, "remember", json!({ "claim": "The widget cache is warmed at boot.", "evidence": "boot.rs", "repo": "dana/widgets", "supersedes": "no-such-thing" }));
    assert!(out.contains("no memory [no-such-thing]"), "{out}");

    // It has to say which conversation it is, and is told how.
    for (given, ok) in [("", false), ("unknown", false), ("cse_", false), ("chat: x", false), ("ad810fae-3610-5b0d-9295-afcd24b9bee3", true), ("chat: planning the widget launch", true)] {
        let (out, err) = tool(p, t, "remember", json!({ "claim": "The widget cache expires after an hour.", "repo": "dana/widgets", "session": given }));
        assert_eq!(err, !ok, "{given}: {out}");
        assert!(ok || (out.contains("Nothing was saved") && out.contains("CLAUDE_CODE_REMOTE_SESSION_ID") && out.contains("chat: ")), "{out}");
    }

    // Who saved it: what the server saw, apart from what the caller said.
    let mine = json!({ "claim": "The widget cache is keyed by tenant.", "repo": "dana/widgets", "refs": ["src/cache.rs"], "session": "cse_01G9widgets" });
    let keyed = tool(p, t, "remember", mine).0.split(['[', ']']).nth(1).unwrap().to_string();
    let (out, _) = tool(p, t, "expand", json!({ "ref": keyed, "repo": "dana/widgets" }));
    assert!(out.contains("Saved over MCP with the server's token. By its own account: agent:mcp, conversation https://claude.ai/code/session_01G9widgets"), "{out}");
    assert!(out.contains("Refs: src/cache.rs"), "{out}");
    // A line break would start a field of its own in the stored memory.
    let forged = "x\nauthor:\n  id: dana";
    for (k, v) in [("refs", json!([forged])), ("branch", json!(forged)), ("supersedes", json!(forged)), ("toolchains", json!([forged]))] {
        let mut a = json!({ "claim": "The widget cache is never cleared.", "repo": "dana/widgets" });
        a[k] = v;
        let (out, err) = tool(p, t, "remember", a);
        assert!(err && out.contains("line breaks"), "{k}: {out}");
    }
    // The other names are flattened: a caller can't write what only the server may.
    let (out, _) = tool(p, t, "remember", json!({ "claim": "The widget cache\nreceived:\n  via: cli is small.", "repo": "dana/widgets", "session": "chat: cache sizes\nreceived:\n  via: cli" }));
    let small = out.split(['[', ']']).nth(1).unwrap().to_string();
    assert!(tool(p, t, "expand", json!({ "ref": small, "repo": "dana/widgets" })).0.contains("Saved over MCP with the server's token."));

    // A memory another one contradicts says so in a recall, on both sides.
    let body = json!({ "claim": "The widget cache is keyed by user, not tenant.", "about": keyed, "rel": "attacks" }).to_string();
    let ctx = json!({ "repo": "widgets", "branch": null, "toolchains": [] }).to_string();
    let r = http(p, "POST", "/api/remember", &[("Authorization", "Bearer sekrit"), ("X-Mem-Context", &ctx), ("X-Mem-Via", "mcp")], &body);
    assert_eq!(r.status, 200, "{}", r.text);
    let rival = r.json["slug"].as_str().unwrap_or_else(|| panic!("{}", r.text)).to_string();
    let (out, _) = tool(p, t, "recall", json!({ "query": "widget cache keyed tenant user", "repo": "dana/widgets" }));
    assert!(out.contains(&format!("contradicts [{rival}]")) && out.contains(&format!("contradicts [{keyed}]")), "{out}");
    // Naming MCP in a header doesn't make a call one.
    let (out, _) = tool(p, t, "expand", json!({ "ref": rival, "repo": "dana/widgets" }));
    assert!(out.contains("Saved by a `mem` client with the server's token."), "{out}");

    let md: Vec<String> = std::fs::read_dir(sb.store()).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|x| x == "md")).map(|e| std::fs::read_to_string(e.path()).unwrap()).collect();
    assert!(md.iter().any(|m| m.contains("kind: mcp\n    session: https://claude.ai/code/session_01abcdefghijkl")), "{md:?}");

    // Logged as MCP, with the drill-down tied to the recall it came from.
    let ev = events(&sb);
    let one = |cmd: &str| ev.iter().find(|e| e["cmd"] == cmd).unwrap_or_else(|| panic!("no {cmd} event"));
    assert_eq!((&one("recall")["via"], &one("recall")["repo"], &one("recall")["session"]), (&json!("mcp"), &json!("widgets"), &json!("mcp-abc")));
    assert_eq!((&one("expand")["from"], &one("expand")["recall"]), (&json!("hit"), &json!(recall)));
    assert_eq!(ev.iter().filter(|e| e["cmd"] == "mcp").map(|e| e["refused"].as_str().unwrap()).collect::<Vec<_>>(), ["no_place", "repo", "no_evidence", "no_session", "no_session", "no_session", "no_session"]);
    let stats = sb.mem(&sb.root, &["stats"]);
    assert!(stats.contains("mcp       2 recalls · 5 expands · 0 asks · 8 memories written · 1 ratings · 7 refused"), "{stats}");

    // It asks for a rating now and then, and says the name of every recall for those who always rate.
    let (out, _) = tool(p, t, "recall", json!({ "query": "widget cache expiry", "repo": "dana/widgets" }));
    assert!(!out.contains("please rate"), "{out}");
    let recall = out.rsplit("(recall ").next().unwrap().trim_end_matches(')').to_string();
    let (out, err) = tool(p, t, "rate", json!({ "recall": recall, "labels": [{ "rank": 1, "label": "relevant" }], "verdict": "partial" }));
    assert!(!err && out.starts_with("Rated r"), "{out}");
}

/// How many vectors the store holds, by the count in the sidecar's header.
fn vectors(sb: &Sandbox) -> usize {
    let b = std::fs::read(sb.store().join(".embeddings.bin")).unwrap_or_default();
    let u32_at = |i: usize| b.get(i..i + 4).map_or(0, |x| u32::from_le_bytes(x.try_into().unwrap()) as usize);
    u32_at(12 + u32_at(8))
}

/// An embedding model that takes `each` per text, one call at a time, as on a starved machine.
fn slow_model(each: Duration) -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut len = 0;
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
                if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                    len = n.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; len];
            let _ = r.read_exact(&mut body);
            let n = serde_json::from_slice::<Value>(&body).map_or(0, |v| v["input"].as_array().map_or(1, Vec::len));
            std::thread::sleep(each * n as u32);
            let out = json!({ "embeddings": vec![[0.6, 0.8]; n] }).to_string();
            let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}", out.len());
        }
    });
    url
}

/// The way it hung on 2026-12-27: the model can't keep up with the saves. Saves and recalls still
/// answer, a memory is found by its words until it has a vector, and a restart picks up the rest.
#[test]
fn a_slow_model_holds_nobody_up() {
    let sb = Sandbox::new("mcp-slow");
    let ollama = slow_model(Duration::from_millis(400));
    let env = [("MEM_SERVE_TOKEN", "sekrit"), ("OLLAMA_URL", ollama.as_str())];
    let srv = start(&sb, free_port(), &env);
    let port = srv.1;
    let t = Instant::now();
    let saves: Vec<_> = (0..30).map(|i| std::thread::spawn(move || tool(port, "sekrit", "remember", json!({ "claim": format!("Gadget number{i} is blue."), "repo": "dana/widgets" })))).collect();
    for s in saves {
        let (out, err) = s.join().unwrap();
        assert!(!err, "{out}");
    }
    assert!(t.elapsed() < Duration::from_secs(5), "30 saves took {:?}, and embedding them takes 12 s", t.elapsed());
    let t = Instant::now();
    let (out, err) = tool(port, "sekrit", "recall", json!({ "query": "gadget number17", "repo": "dana/widgets" }));
    assert!(!err && out.lines().next().unwrap().contains("number17"), "{out}");
    assert!(t.elapsed() < Duration::from_secs(4), "the recall waited {:?}", t.elapsed());
    let had = vectors(&sb);
    assert!(had < 30, "the test is only one while some are left to embed");
    drop(srv);

    let _srv = start(&sb, free_port(), &env);
    let t = Instant::now();
    while vectors(&sb) < 30 {
        assert!(t.elapsed() < Duration::from_secs(30), "stuck at {} vectors", vectors(&sb));
        std::thread::sleep(Duration::from_millis(100));
    }
    // Logged once the round is over, a moment after its last vector is on disk.
    while !events(&sb).iter().any(|e| e["cmd"] == "embed" && e["embedded"].as_u64() > Some(0)) {
        assert!(t.elapsed() < Duration::from_secs(35), "embedding wasn't logged");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A caller that heard nothing back tries again: the memory is there once, whether the first try is
/// done or still running, and saving it for another place is another memory.
#[test]
fn a_repeated_save_is_stored_once() {
    let sb = Sandbox::new("mcp-again");
    let srv = start(&sb, free_port(), &[("MEM_SERVE_TOKEN", "sekrit")]);
    let port = srv.1;
    let save = move |repo: &str, evidence: &str| tool(port, "sekrit", "remember", json!({ "claim": "The widget cache expires after an hour.", "evidence": evidence, "repo": repo })).0;
    let count = || std::fs::read_dir(sb.store()).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|x| x == "md")).count();
    let tries: Vec<_> = (0..8).map(|_| std::thread::spawn(move || save("dana/widgets", "Read off the config."))).collect();
    let said: Vec<String> = tries.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(said.iter().filter(|s| s.starts_with("Saved [")).count(), 1, "{said:?}");
    assert_eq!(said.iter().filter(|s| s.starts_with("Already on file")).count(), 7, "{said:?}");
    assert_eq!(count(), 1);
    let elsewhere = save("dana/gadgets", "Read off the config.");
    assert!(elsewhere.starts_with("Saved ["), "{elsewhere}");
    assert!(save("dana/widgets", "Measured it.").starts_with("Saved ["), "new evidence is new");
    assert_eq!(count(), 3);

    // Once it has been replaced, saying it again is news.
    let (out, _) = tool(port, "sekrit", "remember", json!({ "claim": "The widget cache expires after a day.", "repo": "dana/gadgets", "evidence": "The new config.", "supersedes": elsewhere.split(['[', ']']).nth(1).unwrap() }));
    assert!(out.starts_with("Saved [") && !out.contains("no memory"), "{out}");
    assert!(save("dana/gadgets", "Read off the config.").starts_with("Saved ["));
    assert_eq!(events(&sb).iter().filter(|e| e["again"] == true).count(), 7);
}

/// Threads that all save at once: every memory lands, and so does every vector.
#[test]
fn many_saves_at_once_lose_nothing() {
    let sb = Sandbox::new("mcp-burst");
    let fake = fake();
    let ollama = format!("http://127.0.0.1:{}", fake.port);
    let srv = start(&sb, free_port(), &[("MEM_SERVE_TOKEN", "sekrit"), ("OLLAMA_URL", &ollama)]);
    let port = srv.1;
    let saves: Vec<_> = (0..24).map(|i| std::thread::spawn(move || tool(port, "sekrit", "remember", json!({ "claim": format!("Widget {i} is blue."), "repo": "dana/widgets" })))).collect();
    for s in saves {
        let (out, err) = s.join().unwrap();
        assert!(!err, "{out}");
    }
    let t = Instant::now();
    while vectors(&sb) < 24 {
        assert!(t.elapsed() < Duration::from_secs(20), "{} vectors", vectors(&sb));
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(events(&sb).iter().filter(|e| e["cmd"] == "remember").all(|e| e["waited"].is_u64()));
}

#[test]
fn the_stateless_protocol_checks_its_headers() {
    let sb = Sandbox::new("mcp-modern");
    let srv = start(&sb, free_port(), &[]);
    let send = |headers: &[(&str, &str)], method: &str, params: Value| {
        let mut params = params;
        params["_meta"] = json!({ "io.modelcontextprotocol/protocolVersion": headers[0].1, "io.modelcontextprotocol/clientCapabilities": {} });
        http(srv.1, "POST", "/mcp", headers, &json!({ "jsonrpc": "2.0", "id": "a", "method": method, "params": params }).to_string())
    };
    let v = ("MCP-Protocol-Version", "2026-07-28");
    let d = send(&[v, ("Mcp-Method", "server/discover")], "server/discover", json!({}));
    assert_eq!(d.status, 200, "{}", d.text);
    assert_eq!((&d.json["result"]["supportedVersions"][0], &d.json["result"]["resultType"]), (&json!("2026-07-28"), &json!("complete")));
    assert_eq!(d.json["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"], "endoxa");

    let call = json!({ "name": "recall", "arguments": { "query": "anything" } });
    assert_eq!(send(&[v, ("Mcp-Method", "tools/call"), ("Mcp-Name", "=?base64?cmVjYWxs?=")], "tools/call", call.clone()).status, 200);
    for bad in [vec![v], vec![v, ("Mcp-Method", "tools/list")], vec![v, ("Mcp-Method", "tools/call"), ("Mcp-Name", "remember")]] {
        let r = send(&bad, "tools/call", call.clone());
        assert_eq!((r.status, &r.json["error"]["code"]), (400, &json!(-32020)), "{bad:?}");
    }
    let r = send(&[("MCP-Protocol-Version", "2031-01-01"), ("Mcp-Method", "tools/list")], "tools/list", json!({}));
    assert_eq!((r.status, &r.json["error"]["code"], &r.json["error"]["data"]["requested"]), (400, &json!(-32022), &json!("2031-01-01")));
    let r = send(&[v, ("Mcp-Method", "initialize")], "initialize", json!({}));
    assert_eq!((r.status, &r.json["error"]["code"]), (404, &json!(-32601)));

    assert_eq!(http(srv.1, "GET", "/mcp", &[], "").status, 405);
    assert_eq!(http(srv.1, "POST", "/mcp", &[("Origin", "https://evil.example")], "{}").status, 403);
}

struct Hosted {
    srv: Server,
    fake: Fake,
    client: String,
}

fn hosted(sb: &Sandbox, extra: &[(&str, &str)]) -> Hosted {
    let fake = fake();
    let srv = hosted_server(sb, &fake, free_port(), extra);
    Hosted { srv, client: format!("http://127.0.0.1:{}/client.json", fake.port), fake }
}

fn hosted_server(sb: &Sandbox, fake: &Fake, port: u16, extra: &[(&str, &str)]) -> Server {
    let (origin, base) = (format!("http://127.0.0.1:{}", fake.port), format!("http://127.0.0.1:{port}"));
    let (google, claude) = (format!("{origin}/google"), origin.clone());
    let mut env = vec![
        ("MEM_PUBLIC_URL", base.as_str()),
        ("MEM_SERVE_TOKEN", "sekrit"),
        ("MEM_ALLOWED_EMAILS", "Dana@example.com"),
        ("MEM_GOOGLE_CLIENT_ID", "gid"),
        ("MEM_GOOGLE_CLIENT_SECRET", "gsecret"),
        ("MEM_GOOGLE_TOKEN_URL", &google),
        ("MEM_OAUTH_CLIENTS", &origin),
        ("ANTHROPIC_BASE_URL", &claude),
        ("ANTHROPIC_API_KEY", "sk-test"),
    ];
    env.extend(extra);
    start(sb, port, &env)
}

const VERIFIER: &str = "a-verifier-long-enough-to-be-one-0123456789";

impl Hosted {
    fn authorize(&self, redirect: &str) -> Reply {
        let enc = |s: &str| s.replace(':', "%3A").replace('/', "%2F");
        let challenge = b64url(&sha256(VERIFIER.as_bytes()));
        http(self.srv.1, "GET", &format!("/authorize?response_type=code&client_id={}&redirect_uri={}&code_challenge={challenge}&code_challenge_method=S256&state=s%26x&resource={}", enc(&self.client), enc(redirect), enc(&format!("http://127.0.0.1:{}/mcp", self.srv.1))), &[], "")
    }

    /// Through the consent page and Google as `email`, to where the browser ends up.
    fn sign_in(&self, email: &str) -> Reply {
        let page = self.authorize("http://localhost:4567/callback");
        assert_eq!(page.status, 200, "{}", page.text);
        let id = page.text.split("name=\"request\" value=\"").nth(1).unwrap().split('"').next().unwrap();
        let cookie = page.headers["set-cookie"].split(';').next().unwrap().to_string();
        let form = format!("request={id}");
        assert_eq!(http(self.srv.1, "POST", "/oauth/google", &[], &form).status, 400, "another browser can't continue it");
        let go = http(self.srv.1, "POST", "/oauth/google", &[("Cookie", &cookie)], &form);
        assert_eq!(go.status, 303);
        let url = &go.headers["location"];
        assert!(url.starts_with("https://accounts.google.com/"), "{url}");
        let back = format!("/oauth/callback?state={}&code={email}%7C{}", param(url, "state"), param(url, "nonce"));
        assert_eq!(http(self.srv.1, "GET", &back, &[], "").status, 400, "another browser can't finish it");
        let end = http(self.srv.1, "GET", &back, &[("Cookie", &cookie)], "");
        assert_eq!(http(self.srv.1, "GET", &back, &[("Cookie", &cookie)], "").status, 400, "or twice");
        end
    }

    fn token(&self, form: &str) -> Reply {
        http(self.srv.1, "POST", "/token", &[("Content-Type", "application/x-www-form-urlencoded")], &format!("{form}&client_id={}", self.client))
    }

    fn swap(&self, code: &str, verifier: &str) -> Reply {
        self.token(&format!("grant_type=authorization_code&code={code}&code_verifier={verifier}&redirect_uri=http://localhost:4567/callback"))
    }
}

#[test]
fn signing_in_with_google() {
    let sb = Sandbox::new("mcp-oauth");
    let h = hosted(&sb, &[]);
    let p = h.srv.1;

    // Discovery, from the first refusal on.
    let no = rpc(p, "nope", "tools/list", json!({}));
    assert_eq!(no.status, 401);
    let meta = no.headers["www-authenticate"].split("resource_metadata=\"").nth(1).unwrap().split('"').next().unwrap().to_string();
    let res = http(p, "GET", meta.split_once(&format!(":{p}")).unwrap().1, &[], "").json;
    assert_eq!(res["resource"], format!("http://127.0.0.1:{p}/mcp"));
    let auth = http(p, "GET", "/.well-known/oauth-authorization-server", &[], "").json;
    assert_eq!((&auth["issuer"], &auth["client_id_metadata_document_supported"]), (&res["authorization_servers"][0], &json!(true)));

    // The app can only be sent where it declares, and only listed apps are looked up at all.
    let bad = h.authorize("https://evil.example/callback");
    assert_eq!((bad.status, bad.headers.get("location")), (400, None));
    let n = h.fake.seen.lock().unwrap().len();
    assert_eq!(http(p, "GET", "/authorize?client_id=http://127.0.0.1:1/x&redirect_uri=http://localhost/callback", &[], "").status, 400);
    assert_eq!(h.fake.seen.lock().unwrap().len(), n);

    // Someone else's Google account gets nothing.
    let other = h.sign_in("eve@example.com");
    assert_eq!((other.status, other.headers.get("location")), (403, None));

    let end = h.sign_in("dana@example.com");
    let to = &end.headers["location"];
    assert!(to.starts_with("http://localhost:4567/callback?") && to.contains("state=s%26x") && to.contains("iss="), "{to}");
    let code = param(to, "code");
    assert_eq!(h.swap(&code, "wrong").json["error"], "invalid_grant");
    assert_eq!(h.swap(&code, VERIFIER).json["error"], "invalid_grant", "a code is spent by its first try");

    let first = h.swap(&param(&h.sign_in("dana@example.com").headers["location"], "code"), VERIFIER).json;
    let (access, refresh) = (first["access_token"].as_str().unwrap(), first["refresh_token"].as_str().unwrap());
    assert_eq!(rpc(p, access, "tools/list", json!({})).status, 200);
    assert_eq!(http(p, "GET", "/api/beliefs", &[("Authorization", &format!("Bearer {access}"))], "").status, 401, "it opens /mcp and nothing else");
    assert_eq!(rpc(p, refresh, "tools/list", json!({})).status, 401);

    let next = h.token(&format!("grant_type=refresh_token&refresh_token={refresh}")).json;
    assert_ne!(next["refresh_token"], first["refresh_token"]);
    let access = next["access_token"].as_str().unwrap().to_string();
    assert_eq!(h.token(&format!("grant_type=refresh_token&refresh_token={refresh}")).status, 200, "a lost answer can be asked for again");

    // A memory records the account and the app that saved it, and tells its owner so.
    let slug = tool(p, &access, "remember", json!({ "claim": "The gadget is blue.", "repo": "dana/widgets" })).0.split(['[', ']']).nth(1).unwrap().to_string();
    let (out, _) = tool(p, &access, "expand", json!({ "ref": slug, "repo": "dana/widgets" }));
    assert!(out.contains("Saved over MCP by your account (Google sign-in ") && out.contains("/client.json. By its own account: agent:mcp, conversation https://claude.ai/code/session_01abcdefghijkl"), "{out}");

    // Claude's app names the conversation by itself. Here the app isn't Claude's, so that isn't believed.
    let save = json!({ "name": "remember", "arguments": { "claim": "The gadget is round.", "repo": "dana/widgets" }, "_meta": { "com.anthropic/session": "cse_01theAppSaysSo" } });
    let r = rpc(p, &access, "tools/call", save);
    assert!(r.text.contains("Nothing was saved"), "{}", r.text);

    // On disk: hashes, readable by the owner only.
    use std::os::unix::fs::PermissionsExt;
    let file = sb.store().join(".oauth.json");
    let saved = std::fs::read_to_string(&file).unwrap();
    assert!(!saved.contains(&access) && !saved.contains("dana"), "{saved}");
    assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);

    drop(h);
    let h = hosted(&sb, &[]);
    assert_eq!(rpc(h.srv.1, &access, "tools/list", json!({})).status, 200, "a sign-in survives a restart");
    let ok: Vec<bool> = events(&sb).iter().filter(|e| e["cmd"] == "signin" && e["why"] != "expired").map(|e| e["ok"] == true).collect();
    assert_eq!(ok, [false, true, true]);
}

#[test]
fn a_browser_signs_in_to_the_viewer() {
    let sb = Sandbox::new("mcp-viewer");
    let h = hosted(&sb, &[]);
    let p = h.srv.1;
    let page = |path: &str, cookie: &str| http(p, "GET", path, &[("Accept", "text/html,*/*"), ("Cookie", cookie)], "");
    let api = |cookie: &str, site: &str| http(p, "GET", "/api/beliefs?reach=all", &[("Cookie", cookie), ("Sec-Fetch-Site", site)], "").status;
    let kv = |r: &Reply| r.headers["set-cookie"].split(';').next().unwrap().to_string();
    let google = |email: &str| {
        let go = http(p, "POST", "/signin", &[], "");
        let (url, cookie) = (go.headers["location"].clone(), kv(&go));
        assert!(go.status == 303 && url.starts_with("https://accounts.google.com/") && url.contains("oauth%2Fcallback"), "{url}");
        let back = format!("/oauth/callback?state={}&code={email}%7C{}", param(&url, "state"), param(&url, "nonce"));
        assert_eq!(page(&back, "").status, 400, "another browser can't finish it");
        let end = page(&back, &cookie);
        assert_eq!(page(&back, &cookie).status, 400, "or twice");
        end
    };

    // Signed out: a page to sign in on, and a plain refusal for everything else.
    let out = page("/", "");
    assert!(out.status == 401 && out.text.contains("action=\"/signin\""), "{}", out.text);
    assert_eq!((api("", "same-origin"), api("mem_session=nope", "same-origin")), (401, 401));

    let eve = google("eve@example.com");
    assert_eq!((eve.status, eve.headers.get("set-cookie")), (403, None));

    let end = google("dana@example.com");
    assert_eq!((end.status, end.headers["location"].as_str()), (303, "/"));
    let set = &end.headers["set-cookie"];
    assert!(set.contains("HttpOnly") && set.contains("SameSite=Lax"), "{set}");
    let dana = kv(&end);
    assert_eq!(page("/", &dana).status, 200);
    assert_eq!((api(&dana, "same-origin"), api(&dana, "none")), (200, 200));
    assert_eq!((api(&dana, "cross-site"), api(&dana, "same-site")), (401, 401), "another site can't use it");
    assert_eq!(http(p, "GET", "/api/context", &[("Cookie", &dana)], "").json["signed_in"], true);
    let evil = http(p, "POST", "/api/remember", &[("Cookie", &dana), ("Origin", "https://evil.example")], r#"{"claim":"x"}"#);
    assert_eq!(evil.status, 401);
    let secret = dana.split_once('=').unwrap().1;
    assert_eq!(rpc(p, secret, "tools/list", json!({})).status, 401, "it doesn't open /mcp");
    let saved = std::fs::read_to_string(sb.store().join(".oauth.json")).unwrap();
    assert!(!saved.contains(secret) && !saved.contains("dana"), "{saved}");

    // Signing out ends this browser's session and no other.
    let phone = kv(&google("dana@example.com"));
    assert_eq!(http(p, "POST", "/api/signout", &[("Cookie", &dana)], "").status, 200);
    assert_eq!((api(&dana, "same-origin"), api(&phone, "same-origin")), (401, 200));

    // A restart keeps sessions, and taking the address off the list ends them.
    drop(h);
    let h = hosted(&sb, &[]);
    let status = |h: &Hosted| http(h.srv.1, "GET", "/api/beliefs?reach=all", &[("Cookie", &phone)], "").status;
    assert_eq!(status(&h), 200);
    drop(h);
    assert_eq!(status(&hosted(&sb, &[("MEM_ALLOWED_EMAILS", "someone@example.com")])), 401);

    let ok: Vec<bool> = events(&sb).iter().filter(|e| e["cmd"] == "signin" && e["via"] == "viewer").map(|e| e["ok"] == true).collect();
    assert_eq!(ok, [false, true, true]);
    let stats = sb.mem(&sb.root, &["stats"]);
    assert!(stats.contains("2 sign-ins"), "{stats}");
}

#[test]
fn a_replayed_refresh_token_or_a_dropped_address_ends_the_sign_in() {
    let sb = Sandbox::new("mcp-revoke");
    let file = sb.store().join(".oauth.json");
    let hash = |s: &str| memory_core::hash::sha256_hex(s.as_bytes());
    let grant = |client: &str, spent_until: u64| {
        json!([{ "id": "g", "client": client, "who": hash("dana@example.com"), "access": [[hash("acc"), 4102444800u64]], "refresh": hash("cur"),
                 "spent": [[hash("old"), spent_until]], "used": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() }]).to_string()
    };
    std::fs::write(&file, grant("x", 1)).unwrap();
    let h = hosted(&sb, &[("MEM_OAUTH_CLIENTS", "https://claude.ai")]);
    assert_eq!(rpc(h.srv.1, "acc", "tools/list", json!({})).status, 200);
    let refresh = |t: &str| http(h.srv.1, "POST", "/token", &[], &format!("grant_type=refresh_token&refresh_token={t}&client_id=x"));
    assert_eq!(refresh("old").json["error"], "invalid_grant");
    assert_eq!(rpc(h.srv.1, "acc", "tools/list", json!({})).status, 401);
    assert_eq!(refresh("cur").json["error"], "invalid_grant");

    std::fs::write(&file, grant("x", 1)).unwrap();
    let h = hosted(&sb, &[("MEM_ALLOWED_EMAILS", "someone@example.com")]);
    assert_eq!(rpc(h.srv.1, "acc", "tools/list", json!({})).status, 401);
}

#[test]
fn hosting_needs_all_of_its_settings() {
    let sb = Sandbox::new("mcp-config");
    let full = [("MEM_SERVE_TOKEN", "t"), ("MEM_ALLOWED_EMAILS", "a@b.c"), ("MEM_GOOGLE_CLIENT_ID", "i"), ("MEM_GOOGLE_CLIENT_SECRET", "s")];
    for missing in full.map(|f| f.0) {
        let out = sb.cmd(&sb.root).env("MEM_PUBLIC_URL", "https://m.example").envs(full.into_iter().filter(|f| f.0 != missing)).args(["serve", "--port", "0"]).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{missing}");
        assert!(String::from_utf8_lossy(&out.stderr).contains(missing), "{missing}");
    }
}

#[test]
fn the_claude_api_judges_a_write() {
    let sb = Sandbox::new("mcp-judge");
    let h = hosted(&sb, &[("MEM_REMEMBER_PREJUDGE", "true"), ("PREJUDGE_MODEL", "anthropic:sonnet")]);
    let (out, err) = tool(h.srv.1, "sekrit", "remember", json!({ "claim": "Dana picked Fly for the widgets.", "repo": "dana/widgets" }));
    assert!(!err && !out.contains("unavailable"), "{out}");
    let seen = h.fake.seen.lock().unwrap();
    let (head, body) = seen.iter().find(|(h, _)| h.starts_with("POST /v1/messages")).expect("the API was called");
    assert!(head.to_lowercase().contains("x-api-key: sk-test"), "{head}");
    let body: Value = serde_json::from_str(body).unwrap();
    assert_eq!(body["model"], "claude-sonnet-5-6");
    assert!(body.get("temperature").is_none());
    let ev = events(&sb);
    let ev = ev.iter().find(|e| e["cmd"] == "remember").unwrap();
    assert_eq!((&ev["prejudge"], &ev["kind"]), (&json!("accepted"), &json!("decision")), "{ev}");
}

/// Fly's API socket: a new identity token `eyJ<name><n>.a.b` per request. The requests it got.
fn fly_socket(path: &std::path::Path, name: &'static str) -> Arc<Mutex<Vec<String>>> {
    let l = std::os::unix::net::UnixListener::bind(path).unwrap();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            let mut buf = [0; 4096];
            let mut req = String::new();
            while !req.ends_with('}') {
                let n = s.read(&mut buf).unwrap();
                assert!(n > 0, "cut off: {req}");
                req.push_str(std::str::from_utf8(&buf[..n]).unwrap());
            }
            let mut log = log.lock().unwrap();
            log.push(req);
            let jwt = format!("eyJ{name}{}.a.b", log.len());
            let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{jwt}", jwt.len());
        }
    });
    seen
}

/// Without a key, the server trades its Fly identity for a Claude token.
#[test]
fn a_fly_machine_signs_in_to_claude_without_a_key() {
    // A token good for ten minutes serves the startup check and both saves; one good for 20
    // seconds is replaced each time.
    for (name, trades) in [("long", 1), ("short", 3)] {
        let sb = Sandbox::new(&format!("mcp-fly-{name}"));
        let sock = sb.root.join("fly.sock");
        let fly = fly_socket(&sock, name);
        let h = hosted(&sb, &[
            ("MEM_REMEMBER_PREJUDGE", "true"),
            ("PREJUDGE_MODEL", "anthropic:sonnet"),
            ("ANTHROPIC_API_KEY", ""),
            ("ANTHROPIC_FEDERATION_RULE_ID", "fdrl_1"),
            ("ANTHROPIC_ORGANIZATION_ID", "org-1"),
            ("ANTHROPIC_SERVICE_ACCOUNT_ID", "svac_1"),
            ("MEM_FLY_SOCKET", sock.to_str().unwrap()),
        ]);
        let t = Instant::now();
        while !events(&sb).iter().any(|e| e["cmd"] == "claude_signin" && e["ok"] == true) {
            assert!(t.elapsed() < Duration::from_secs(10), "it never signed in: {:?}", events(&sb));
            std::thread::sleep(Duration::from_millis(50));
        }
        for claim in ["Dana picked Fly for the widgets.", "The gadget cache expires after an hour."] {
            let (out, err) = tool(h.srv.1, "sekrit", "remember", json!({ "claim": claim, "repo": "dana/widgets" }));
            assert!(!err && !out.contains("unavailable"), "{out}");
        }

        let fly = fly.lock().unwrap();
        assert_eq!(fly.len(), trades, "{fly:?}");
        assert!(fly[0].starts_with("POST /v1/tokens/oidc ") && fly[0].ends_with(r#"{"aud":"https://api.anthropic.com"}"#), "{}", fly[0]);
        let seen = h.fake.seen.lock().unwrap();
        let to = |path: &str| seen.iter().filter(|(h, _)| h.starts_with(path)).collect::<Vec<_>>();
        let (head, body) = to("POST /v1/oauth/token")[0];
        assert!(head.contains("oidc-federation-2026-04-01"), "{head}");
        assert_eq!(serde_json::from_str::<Value>(body).unwrap(), json!({
            "grant_type": "urn:ietf:params:oauth:grant-type:jwt-bearer", "assertion": format!("eyJ{name}1.a.b"),
            "federation_rule_id": "fdrl_1", "organization_id": "org-1", "service_account_id": "svac_1",
        }));
        let calls = to("POST /v1/messages");
        assert_eq!(calls.len(), 2);
        let head = &calls[1].0;
        let has = |name: &str, value: &str| head.lines().filter_map(|l| l.split_once(": ")).any(|(n, v)| n.eq_ignore_ascii_case(name) && v == value);
        assert!(has("Authorization", &format!("Bearer sk-ant-oat01-eyJ{name}{trades}.a.b")) && has("anthropic-beta", "oauth-2025-04-20"), "{head}");
        assert!(!head.to_lowercase().contains("x-api-key"), "{head}");
        let stats = sb.cmd(&sb.root).arg("stats").output().unwrap();
        assert!(String::from_utf8_lossy(&stats.stdout).contains("claude    signed in as the Fly machine at 1 starts · 0 failed"));
    }
}

/// With no Fly socket to ask, saves still work, unchecked, and the log says the sign-in failed.
#[test]
fn a_failed_claude_sign_in_does_not_stop_saves() {
    let sb = Sandbox::new("mcp-fly-none");
    let sock = sb.root.join("missing.sock");
    let h = hosted(&sb, &[
        ("MEM_REMEMBER_PREJUDGE", "true"),
        ("PREJUDGE_MODEL", "anthropic:sonnet"),
        ("ANTHROPIC_API_KEY", ""),
        ("ANTHROPIC_FEDERATION_RULE_ID", "fdrl_1"),
        ("ANTHROPIC_ORGANIZATION_ID", "org-1"),
        ("MEM_FLY_SOCKET", sock.to_str().unwrap()),
    ]);
    let (out, err) = tool(h.srv.1, "sekrit", "remember", json!({ "claim": "Dana picked Fly for the widgets.", "repo": "dana/widgets" }));
    assert!(!err && out.contains("unavailable"), "{out}");
    let t = Instant::now();
    while !events(&sb).iter().any(|e| e["cmd"] == "claude_signin" && e["ok"] == false) {
        assert!(t.elapsed() < Duration::from_secs(10), "{:?}", events(&sb));
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A hosted machine stops itself when nobody asks for anything, but not in the middle of judging,
/// and a sign-in outlives it.
#[test]
fn an_idle_server_finishes_its_judging_and_exits() {
    let sb = Sandbox::new("mcp-sleep");
    let store = sb.store();
    for i in 1..=2 {
        let md = format!(
            "---\nid: b_{i}\nslug: s{i}\nscope: global\nclaim:\n  kind: text\n  text: >-\n    claim {i}\nprovenance:\n  txn_time: 2026-01-0{i}T00:00:00.000Z\nedges: []\n---\n"
        );
        std::fs::write(store.join(format!("b_{i}.md")), md).unwrap();
    }
    std::fs::write(store.join(".embeddings.json"), r#"{"model":"nomic-embed-text","vectors":{"b_1":[1.0,0.0],"b_2":[1.0,0.1]}}"#).unwrap();
    // Writes are waiting, and the last pass was long ago: due, though no write will come to say so.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    std::fs::write(store.join(".worker-state.json"), format!(r#"{{"last_run":1,"last_dream":{now},"last_sweep":{now},"writes_since":2,"runs":1}}"#)).unwrap();
    // The judge takes longer than the server waits when idle.
    let judge = sb.root.join("claude");
    std::fs::write(&judge, "#!/bin/sh\ncat >/dev/null\nsleep 2\necho '{\"result\":\"{\\\"relation\\\":\\\"none\\\"}\",\"is_error\":false}'\n").unwrap();
    std::fs::set_permissions(&judge, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let env = [("MEM_NO_BG", ""), ("MEM_IDLE_EXIT_SECS", "1"), ("CLAUDE_BIN", judge.to_str().unwrap()), ("JUDGE_MODEL", "claude:haiku"), ("OLLAMA_URL", "http://127.0.0.1:9")];
    let mut h = hosted(&sb, &env);

    let end = h.sign_in("dana@example.com");
    let got = h.swap(&param(&end.headers["location"], "code"), VERIFIER);
    assert_eq!(got.status, 200, "{}", got.text);
    let refresh = got.json["refresh_token"].as_str().unwrap().to_string();

    // Health checks and strangers don't keep it up.
    let t = Instant::now();
    let status = loop {
        if let Some(s) = h.srv.0.try_wait().unwrap() {
            break s;
        }
        assert!(t.elapsed() < Duration::from_secs(20), "never went to sleep");
        if let Ok(mut s) = TcpStream::connect(("127.0.0.1", h.srv.1)) {
            let _ = write!(s, "GET {} HTTP/1.1\r\n\r\n", if t.elapsed().as_millis() % 2 == 0 { "/healthz" } else { "/api/beliefs" });
            let _ = s.read_to_string(&mut String::new());
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(status.code(), Some(0));
    let metrics = std::fs::read_to_string(store.join(".worker-metrics.jsonl")).expect("the pass ran");
    assert!(metrics.contains(r#""job":"consolidate""#) && metrics.contains(r#""chat_errors":0"#) && metrics.contains(r#""ok":true"#), "{metrics}");
    let state = std::fs::read_to_string(store.join(".worker-state.json")).unwrap();
    assert!(state.contains(r#""writes_since":0"#), "it finished: {state}");
    let ev = events(&sb);
    let ev = ev.iter().find(|e| e["cmd"] == "sleep").expect("logged");
    assert!(ev["up"].as_u64().unwrap() >= 2 && ev["served"].as_u64().unwrap() >= 3, "{ev}");
    let stats = sb.cmd(&sb.root).arg("stats").output().unwrap();
    assert!(String::from_utf8_lossy(&stats.stdout).contains("server    slept 1 times"));

    // Woken, it still knows the sign-in.
    h.srv = hosted_server(&sb, &h.fake, h.srv.1, &[]);
    let again = h.token(&format!("grant_type=refresh_token&refresh_token={refresh}"));
    assert_eq!(again.status, 200, "{}", again.text);
}

/// A rename made while the server runs reaches its next call, and the memories join the right repo.
#[test]
fn a_renamed_repo_answers_under_its_new_name() {
    let sb = Sandbox::new("mcp-rename");
    let srv = start(&sb, free_port(), &[("MEM_SERVE_TOKEN", "sekrit")]);
    let ask = |tool_repo: &str| tool(srv.1, "sekrit", "recall", json!({ "query": "widget cache", "repo": tool_repo })).0;
    let (out, err) = tool(srv.1, "sekrit", "remember", json!({ "claim": "The widget cache expires after an hour.", "repo": "widgets-folder" }));
    assert!(!err, "{out}");
    let slug = out.split(['[', ']']).nth(1).unwrap().to_string();
    let mine = |s: &str| s.split("elsewhere").next().unwrap().contains(&slug);
    assert!(!mine(&ask("dana/widgets")));
    sb.mem(&sb.root, &["scope", "rename", "widgets-folder", "dana/widgets"]);
    assert!(mine(&ask("dana/widgets")), "{}", ask("dana/widgets"));
    let (out, _) = tool(srv.1, "sekrit", "expand", json!({ "ref": slug, "repo": "dana/widgets" }));
    assert!(out.contains("expires after an hour"), "{out}");
    sb.mem(&sb.root, &["scope", "unrename", "widgets-folder"]);
    assert!(!mine(&ask("dana/widgets")));
    assert!(events(&sb).iter().any(|e| e["cmd"] == "scope" && e["action"] == "rename" && e["memories"] == 1));
}

/// Names were once only a claim's first six words, so a store holds different memories with the same one.
#[test]
fn a_shared_name_is_never_guessed_at() {
    let sb = Sandbox::new("mcp-names");
    for (id, what) in [("b_aaa", "parser holds 12 rules"), ("b_bbb", "lexer has no tests")] {
        let md = format!("---\nid: {id}\nslug: as-of-2026-12-24-perl\nscope: repo:widgets\nclaim:\n  kind: text\n  text: >-\n    As of 2026-12-24 perl {what}.\nprovenance:\n  txn_time: 2026-12-24T00:00:00.000Z\nedges: []\n---\n\nbody of {id}\n");
        std::fs::write(sb.store().join(format!("{id}.md")), md).unwrap();
    }
    let srv = start(&sb, free_port(), &[("MEM_SERVE_TOKEN", "sekrit")]);
    let (p, t) = (srv.1, "sekrit");
    let call = |name: &str, args: Value| {
        let mut args = args;
        args["repo"] = json!("dana/widgets");
        tool(p, t, name, args)
    };
    let files = || std::fs::read_dir(sb.store()).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|x| x == "md")).count();

    // A recall shows names that can be opened.
    let (out, _) = call("recall", json!({ "query": "perl parser lexer" }));
    assert!(out.contains("[b_aaa]") && out.contains("[b_bbb]") && !out.contains("[as-of"), "{out}");
    // The shared name opens neither, and says which there are.
    let (out, err) = call("expand", json!({ "ref": "as-of-2026-12-24-perl" }));
    assert!(err && out.contains("[b_aaa]") && out.contains("[b_bbb]") && out.contains("no tests"), "{out}");
    let (out, err) = call("expand", json!({ "ref": "b_aaa" }));
    assert!(!err && out.contains("body of b_aaa"), "{out}");

    // Nor does it replace one, or save anything on the way.
    let (out, err) = call("remember", json!({ "claim": "As of 2026-12-24 perl parser holds 13 rules.", "evidence": "Counted them.", "supersedes": "as-of-2026-12-24-perl" }));
    assert!(err && out.contains("Nothing was saved") && out.contains("[b_aaa]"), "{out}");
    assert_eq!(files(), 2);
    let (out, err) = call("remember", json!({ "claim": "As of 2026-12-24 perl parser holds 13 rules.", "evidence": "Counted them.", "supersedes": "b_aaa" }));
    assert!(!err && !out.contains("still stands"), "{out}");
    let (out, _) = call("expand", json!({ "ref": "b_aaa" }));
    assert!(out.contains("superseded by"), "{out}");
    let (out, _) = call("expand", json!({ "ref": "b_bbb" }));
    assert!(!out.contains("superseded by"), "{out}");

    // New memories that start alike have names of their own.
    let name = |claim: &str| call("remember", json!({ "claim": claim })).0.split(['[', ']']).nth(1).unwrap().to_string();
    let (a, b) = (name("As of 2026-12-28 perl has five parsers."), name("As of 2026-12-28 perl has six lexers."));
    assert!(a != b && a.starts_with("as-of-2026-12-28-perl-") && b.starts_with("as-of-2026-12-28-perl-"), "{a} {b}");
    let (out, err) = call("expand", json!({ "ref": a }));
    assert!(!err && out.contains("five parsers"), "{out}");

    let forgot = sb.mem(&sb.root, &["stats"]);
    assert!(forgot.contains("names     2 ref(s) named several memories") && forgot.contains("expand 1, replace 1"), "{forgot}");
}
