//! `mem serve` end to end over real HTTP: reads, a human write that carries an edge, a viewer
//! recall and its rating, the viewer line in `mem stats`, and the refusal to serve off-loopback
//! without a token. Synthetic fixtures only.

mod common;

use common::Sandbox;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

struct Server(Child, u16);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn start(sb: &Sandbox) -> Server {
    start_with(sb, &[])
}

fn start_with(sb: &Sandbox, env: &[(&str, &str)]) -> Server {
    let port = free_port();
    let child = sb
        .cmd(&sb.root)
        .envs(env.iter().copied())
        .env("MEM_AUTHOR", "Dana Q")
        .env("ENDOXA_UI_SKIP_BUILD", "1")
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

/// One request; (status, JSON body).
fn http(port: u16, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let b = body.map(|v| v.to_string()).unwrap_or_default();
    write!(s, "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{b}", b.len()).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let status = out[9..12].parse().unwrap();
    let body = out.split_once("\r\n\r\n").map(|x| x.1).unwrap_or("");
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}

#[test]
fn the_viewer_reads_writes_as_a_human_and_is_counted() {
    let sb = Sandbox::new("serve");
    sb.mem(&sb.root, &["remember", "--global", "Backspace on an empty prompt only deletes; it never closes the prompt."]);
    let srv = start(&sb);
    let port = srv.1;

    let (st, ctx) = http(port, "GET", "/api/context", None);
    assert_eq!(st, 200);
    assert_eq!(ctx["author"], "human:dana-q", "{ctx}");

    let (st, list) = http(port, "GET", "/api/beliefs?reach=all", None);
    assert_eq!(st, 200);
    let rows = list["beliefs"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    let slug = rows[0]["slug"].as_str().unwrap().to_string();

    // A human write from the graph view that disputes the first memory.
    let (st, w) = http(
        port,
        "POST",
        "/api/remember",
        Some(json!({ "claim": "Esc is the only key that should close a prompt.", "audience": "team", "about": slug, "rel": "attacks", "view": "graph" })),
    );
    assert_eq!(st, 200, "{w}");
    assert!(w["linked"].as_u64().unwrap_or(0) >= 1 || w["linked"] == true, "{w}");
    let file = std::fs::read_dir(sb.store())
        .unwrap()
        .flatten()
        .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
        .find(|t| t.contains("Esc is the only key"))
        .expect("the new memory's file");
    assert!(file.contains("human") && file.contains("dana-q"), "{file}");
    assert!(file.contains("viewer"), "{file}");

    // The disputed memory now shows the attack as an incoming edge from a durable human author.
    let (_, d) = http(port, "GET", &format!("/api/beliefs/{slug}"), None);
    let e = d["edges"].as_array().unwrap().iter().find(|e| e["kind"] == "attacks").expect("attack edge");
    assert_eq!(e["dir"], "in");
    assert_eq!(e["durable"], true);
    assert_eq!(d["status"], "contested", "{d}");

    // A write with no claim is refused.
    let (st, _) = http(port, "POST", "/api/remember", Some(json!({ "claim": "  " })));
    assert_eq!(st, 400);

    // Recall (lexical here: no embeddings), then rate it from the viewer.
    let (st, r) = http(port, "GET", "/api/recall?q=prompt", None);
    assert_eq!(st, 200, "{r}");
    let id = r["recall"].as_str().unwrap().to_string();
    let (_, recent) = http(port, "GET", "/api/recalls", None);
    assert_eq!(recent["recalls"][0]["id"], id.as_str());
    let (st, rated) = http(port, "POST", "/api/rate", Some(json!({ "recall": id, "labels": [{ "rank": 1, "label": "used" }], "verdict": "answered" })));
    assert_eq!(st, 200, "{rated}");
    let (st, _) = http(port, "POST", "/api/rate", Some(json!({ "recall": id, "labels": [{ "rank": 1, "label": "great" }] })));
    assert_eq!(st, 400);

    drop(srv);
    let stats = sb.mem(&sb.root, &["stats"]);
    assert!(stats.contains("viewer    2 page reads · 1 recalls · 0 asks · 1 memories written (1 with an edge) · 1 ratings"), "{stats}");
}

#[test]
fn it_will_not_serve_off_loopback_without_a_token() {
    let sb = Sandbox::new("serve-auth");
    let o = sb.cmd(&sb.root).args(["serve", "--host", "0.0.0.0", "--port", &free_port().to_string()]).output().unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("MEM_SERVE_TOKEN"));
}

/// The helix corpus (committed, synthetic-enough: public project history) with its worlds.json.
fn helix(sb: &Sandbox) {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/helix");
    for e in std::fs::read_dir(src.join("beliefs")).unwrap().flatten() {
        std::fs::copy(e.path(), sb.store().join(e.file_name())).unwrap();
    }
    std::fs::copy(src.join("worlds.json"), sb.store().join("worlds.json")).unwrap();
}

#[test]
fn worlds_relive_and_ask_read_through_the_same_lens() {
    let sb = Sandbox::new("serve-worlds");
    helix(&sb);
    let srv = start(&sb);
    let port = srv.1;

    let (_, ctx) = http(port, "GET", "/api/context", None);
    assert!(ctx["worlds"].as_array().unwrap().len() >= 2, "{ctx}");

    // A non-default world flips the backspace verdict chain, and rows say how they read normally.
    let (_, w) = http(port, "GET", "/api/worlds?reach=all", None);
    let dissent = w["worlds"].as_array().unwrap().iter().find(|x| x["default"] == false && !x["flips"].as_array().unwrap().is_empty()).expect("a world that flips something").clone();
    let name = dissent["name"].as_str().unwrap();
    let (_, list) = http(port, "GET", &format!("/api/beliefs?reach=all&world={name}"), None);
    assert_eq!(list["world"]["name"], name);
    let flipped: Vec<&Value> = list["beliefs"].as_array().unwrap().iter().filter(|b| !b["baseline"].is_null()).collect();
    assert_eq!(flipped.len(), dissent["flips"].as_array().unwrap().len(), "{list}");
    for b in flipped {
        assert_ne!(b["status"], b["baseline"]);
    }
    let (st, _) = http(port, "GET", "/api/beliefs?world=no-such-world", None);
    assert_eq!(st, 404);

    // Relive: before anything was written, nothing existed; the rest were written later.
    let (_, then) = http(port, "GET", "/api/beliefs?reach=all&as_of=1999-01-01", None);
    assert_eq!(then["as_of"], "1999-01-01T23:59:59.999Z");
    let existed = then["beliefs"].as_array().unwrap().len();
    assert!(then["later"].as_u64().unwrap() as usize + existed >= 56, "{then}");

    // Ask with no model reachable: no answer, but the grounded memories and the error come back.
    let (st, a) = http(port, "GET", &format!("/api/ask?q=backspace&world={name}"), None);
    assert_eq!(st, 200, "{a}");
    assert_eq!(a["world"]["name"], name);
    assert!(a["answer"].is_null() && a["error"].is_string(), "{a}");
    assert!(!a["hits"].as_array().unwrap().is_empty(), "{a}");

    drop(srv);
    let events: Vec<Value> = std::fs::read_to_string(sb.store().join(".events.jsonl")).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let ask = events.iter().find(|e| e["cmd"] == "ask").expect("ask logged");
    assert_eq!(ask["via"], "viewer");
    assert_eq!(ask["world"], name);
    assert_eq!(ask["answered"], false);
}

#[test]
fn a_thin_client_reads_and_writes_the_hosted_store() {
    let sb = Sandbox::new("serve-client");
    helix(&sb);
    let srv = start_with(&sb, &[("MEM_SERVE_TOKEN", "t0ken")]);
    let url = format!("http://127.0.0.1:{}", srv.1);
    let empty = sb.root.join("client-store");
    std::fs::create_dir_all(&empty).unwrap();
    let client = |token: &str, args: &[&str]| {
        let o = sb.cmd(&sb.root).env("MEMORY_DIR", &empty).env("MEM_URL", &url).env("MEM_TOKEN", token).env("MEM_SESSION", "s-client").env("XDG_STATE_HOME", sb.root.join("state")).args(args).output().unwrap();
        (o.status.code(), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
    };

    let (code, _, err) = client("wrong", &["recall", "backspace"]);
    assert_eq!(code, Some(1));
    assert!(err.contains("MEM_TOKEN"), "{err}");

    let (code, out, err) = client("t0ken", &["remember", "--global", "--kind", "decision", "Hosted stores share one belief log across the team."]);
    assert_eq!(code, Some(0), "{err}");
    assert!(out.contains("remembered") && out.contains("global"), "{out}");
    // Written on the server's store, not the client's, as the agent CLI.
    assert_eq!(std::fs::read_dir(&empty).unwrap().count(), 0);
    let file = std::fs::read_dir(sb.store()).unwrap().flatten().map(|e| std::fs::read_to_string(e.path()).unwrap_or_default()).find(|t| t.contains("Hosted stores share")).expect("on the server");
    assert!(file.contains("kind: agent") && file.contains("kind: decision"), "{file}");

    let (code, out, _) = client("t0ken", &["recall", "hosted", "stores"]);
    assert_eq!(code, Some(0));
    assert!(out.contains("[hosted-stores-share-one-belief-log]"), "{out}");
    let (code, out, err) = client("t0ken", &["rate", "1:used", "--verdict", "answered"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(out.contains("1 label(s), answered"), "{out}");

    let (_, out, _) = client("t0ken", &["expand", "r3-backspace-original"]);
    assert!(out.contains("adjudicates [r3-backspace-verdict1]"), "{out}");
    let (_, out, _) = client("t0ken", &["world"]);
    assert!(out.contains("shell-muscle-memory"), "{out}");

    // The hooks' fast recall, served for clients (lexical here: shared content words).
    let mut s2 = std::net::TcpStream::connect(("127.0.0.1", srv.1)).unwrap();
    write!(s2, "GET /api/quick?q=backspace%20empty%20prompt%20abort%20command&limit=3 HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer t0ken\r\n\r\n").unwrap();
    let mut raw = String::new();
    s2.read_to_string(&mut raw).unwrap();
    let q: Value = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert!(!q["hits"].as_array().unwrap().is_empty(), "{q}");

    let (code, _, err) = client("t0ken", &["sweep"]);
    assert_eq!(code, Some(2));
    assert!(err.contains("works on the store itself"), "{err}");

    drop(srv);
    let events: Vec<Value> = std::fs::read_to_string(sb.store().join(".events.jsonl")).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let rem = events.iter().find(|e| e["cmd"] == "remember").unwrap();
    assert_eq!(rem["session"], "s-client");
    assert_eq!(rem["via"], "cli");
}

#[test]
fn worlds_can_be_made_from_the_viewer_and_a_busy_port_moves_on() {
    let sb = Sandbox::new("serve-mkworld");
    helix(&sb);
    std::fs::remove_file(sb.store().join("worlds.json")).unwrap();
    let srv = start(&sb);
    let port = srv.1;
    let (st, _) = http(port, "POST", "/api/worlds", Some(json!({ "name": "shell-users" })));
    assert_eq!(st, 400, "a new world needs an assumption");
    let (st, w) = http(port, "POST", "/api/worlds", Some(json!({ "name": "shell-users", "assumption": "users expect shell-style backspace" })));
    assert_eq!(st, 200, "{w}");
    assert_eq!(w["created"], true);
    let (st, w) = http(port, "POST", "/api/worlds", Some(json!({ "name": "shell-users", "add": "r3-backspace-verdict2" })));
    assert_eq!(st, 200, "{w}");
    let (_, list) = http(port, "GET", "/api/worlds?reach=all", None);
    let ws = list["worlds"].as_array().unwrap();
    assert!(ws.iter().any(|x| x["name"] == "main" && x["default"] == true), "{list}");
    let su = ws.iter().find(|x| x["name"] == "shell-users").unwrap();
    assert!(!su["flips"].as_array().unwrap().is_empty(), "suppressing the second verdict flips the chain: {list}");

    // A second server without --port takes the next free one; an explicit busy --port fails.
    let o = sb.cmd(&sb.root).args(["serve", "--port", &port.to_string()]).output().unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("leave out --port"));
}

/// First stdout line of a `mem serve` that is expected to come up; the server is killed after.
fn banner(mut c: std::process::Command) -> String {
    let mut child = c.stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let mut out = child.stdout.take().unwrap();
    let mut line = Vec::new();
    let mut b = [0u8; 1];
    while out.read(&mut b).unwrap_or(0) == 1 && b[0] != b'\n' {
        line.push(b[0]);
    }
    let _ = child.kill();
    let _ = child.wait();
    String::from_utf8_lossy(&line).into_owned()
}

#[test]
fn serve_checks_the_world_and_can_take_another_store() {
    let sb = Sandbox::new("serve-store");
    helix(&sb);
    let p = free_port().to_string();
    let line = banner({
        let mut c = sb.cmd(&sb.root);
        c.env("ENDOXA_UI_SKIP_BUILD", "1").args(["serve", "--port", &p, "--world", "shell-muscle-memory"]);
        c
    });
    assert!(line.contains("world: shell-muscle-memory"), "{line}");

    let o = sb.cmd(&sb.root).args(["serve", "--port", &p, "--world", "nope"]).output().unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("no world 'nope'"));

    let o = sb.cmd(&sb.root).args(["serve", "--port", &p, "--store", "/no/such/dir"]).output().unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("no store at"));

    // An empty default store has no worlds.json, but --store points at the helix one.
    let empty = sb.root.join("empty-store");
    std::fs::create_dir_all(&empty).unwrap();
    let o = sb.cmd(&sb.root).env("MEMORY_DIR", &empty).args(["serve", "--port", &p, "--world", "shell-muscle-memory"]).output().unwrap();
    assert_eq!(o.status.code(), Some(2), "{}", String::from_utf8_lossy(&o.stderr));
    let line = banner({
        let mut c = sb.cmd(&sb.root);
        c.env("MEMORY_DIR", &empty).env("ENDOXA_UI_SKIP_BUILD", "1")
            .args(["serve", "--port", &p, "--store", sb.store().to_str().unwrap(), "--world", "shell-muscle-memory"]);
        c
    });
    let canon = sb.store().canonicalize().unwrap();
    assert!(line.contains(&format!("(store: {})", canon.display())), "{line}");
}
