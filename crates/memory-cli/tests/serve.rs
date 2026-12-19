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
    let port = free_port();
    let child = sb
        .cmd(&sb.root)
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
    assert!(stats.contains("viewer    2 page reads · 1 recalls · 1 memories written (1 with an edge) · 1 ratings"), "{stats}");
}

#[test]
fn it_will_not_serve_off_loopback_without_a_token() {
    let sb = Sandbox::new("serve-auth");
    let o = sb.cmd(&sb.root).args(["serve", "--host", "0.0.0.0", "--port", &free_port().to_string()]).output().unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("MEM_SERVE_TOKEN"));
}
