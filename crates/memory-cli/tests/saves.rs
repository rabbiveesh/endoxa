//! Saving on a hosted store in Postgres: stored first, checked after, never lost and never doubled.
//! Needs MEM_TEST_DATABASE_URL and `--features postgres`.
#![cfg(feature = "postgres")]

mod common;
use common::Sandbox;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The judge and the embedding model. A claim with "bundle" in it is one, "slow" takes 3 s, and
/// `down` answers nothing.
struct Model {
    url: String,
    down: Arc<AtomicBool>,
}

fn model() -> Model {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let down = Arc::new(AtomicBool::new(false));
    let off = Arc::clone(&down);
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            let off = Arc::clone(&off);
            std::thread::spawn(move || {
                let mut r = BufReader::new(s.try_clone().unwrap());
                let (mut path, mut len) = (String::new(), 0);
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                        len = n.trim().parse().unwrap();
                    }
                    if path.is_empty() {
                        path = line.split(' ').nth(1).unwrap_or("").to_string();
                    }
                }
                let mut body = vec![0; len];
                let _ = r.read_exact(&mut body);
                if off.load(SeqCst) {
                    return;
                }
                let v: Value = serde_json::from_slice(&body).unwrap_or_default();
                let out = if path.contains("embed") {
                    json!({ "embeddings": vec![[0.6, 0.8]; v["input"].as_array().map_or(1, Vec::len)] })
                } else {
                    let said = v["messages"][1]["content"].as_str().unwrap_or("").to_string();
                    let claim = said.lines().find_map(|l| l.strip_prefix("CLAIM: ")).unwrap_or("").to_string();
                    if claim.contains("slow") {
                        std::thread::sleep(Duration::from_secs(3));
                    }
                    let verdict = if said.starts_with("A: ") {
                        json!({ "relation": "supports", "confidence": "strong", "rationale": "same thing" })
                    } else {
                        json!({ "single_claim": !claim.contains("bundle"), "claims": if claim.contains("bundle") { json!([format!("{claim} One."), format!("{claim} Two.")]) } else { json!([]) },
                                "reason": "two things", "scopes": ["repo"], "aspects": { "kind": "finding" } })
                    };
                    json!({ "message": { "content": verdict.to_string() } })
                }
                .to_string();
                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}", out.len());
            });
        }
    });
    Model { url, down }
}

/// A way to the database that can be cut.
struct Wire {
    url: String,
    cut: Arc<AtomicBool>,
    open: Arc<Mutex<Vec<TcpStream>>>,
}

fn wire(to: &str) -> Wire {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let host = to.split('@').nth(1).unwrap().split('/').next().unwrap().to_string();
    let url = to.replace(&host, &format!("127.0.0.1:{port}"));
    let (cut, open): (Arc<AtomicBool>, Arc<Mutex<Vec<TcpStream>>>) = Default::default();
    let (off, all) = (Arc::clone(&cut), Arc::clone(&open));
    std::thread::spawn(move || {
        for a in l.incoming().flatten() {
            if off.load(SeqCst) {
                continue;
            }
            let b = TcpStream::connect(&host).unwrap();
            all.lock().unwrap().extend([a.try_clone().unwrap(), b.try_clone().unwrap()]);
            for (mut x, mut y) in [(a.try_clone().unwrap(), b.try_clone().unwrap()), (b, a)] {
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut x, &mut y);
                    let _ = y.shutdown(Shutdown::Both);
                });
            }
        }
    });
    Wire { url, cut, open }
}

impl Wire {
    fn cut(&self) {
        self.cut.store(true, SeqCst);
        self.open.lock().unwrap().drain(..).for_each(|s| drop(s.shutdown(Shutdown::Both)));
    }
    fn mend(&self) {
        self.cut.store(false, SeqCst);
    }
}

struct World {
    sb: Sandbox,
    url: String,
    schema: String,
    model: Model,
}

struct Server(Child, u16);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl World {
    fn new(tag: &str) -> Option<World> {
        let url = std::env::var("MEM_TEST_DATABASE_URL").ok();
        assert!(url.is_some() || std::env::var_os("CI").is_none(), "CI must set MEM_TEST_DATABASE_URL");
        Some(World { sb: Sandbox::new(tag), url: url?, schema: format!("s_{tag}_{}", std::process::id()), model: model() })
    }

    fn start(&self, env: &[(&str, &str)]) -> Server {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut cmd = self.sb.cmd(&self.sb.root);
        cmd.env("MEM_DATABASE_URL", &self.url).env("MEM_DATABASE_SCHEMA", &self.schema).env("OLLAMA_URL", &self.model.url);
        for k in ["PREJUDGE_MODEL", "JUDGE_MODEL"] {
            cmd.env(k, "fake");
        }
        cmd.env("MEM_REMEMBER_PREJUDGE", "true").env("NO_PROXY", "127.0.0.1").envs(env.iter().copied());
        let child = cmd.args(["serve", "--port", &port.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let t = Instant::now();
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(t.elapsed() < Duration::from_secs(10), "mem serve never came up");
            std::thread::sleep(Duration::from_millis(50));
        }
        Server(child, port)
    }

    fn sql(&self, q: &str) -> i64 {
        let mut c = postgres::Client::connect(&self.url, postgres::NoTls).unwrap();
        c.batch_execute(&format!("SET search_path TO {}, public", self.schema)).unwrap();
        c.query_one(q, &[]).unwrap().get(0)
    }

    fn until(&self, what: &str, q: &str, want: i64) {
        let t = Instant::now();
        while self.sql(q) != want {
            assert!(t.elapsed() < Duration::from_secs(40), "{what}: {} and not {want}", self.sql(q));
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        if let Ok(mut c) = postgres::Client::connect(&self.url, postgres::NoTls) {
            let _ = c.batch_execute(&format!("DROP SCHEMA {} CASCADE", self.schema));
        }
    }
}

const CLAIMS: &str = "SELECT count(*) FROM beliefs WHERE content";

fn tool(port: u16, name: &str, args: Value) -> (String, bool) {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": name, "arguments": args } }).to_string();
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(s, "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nMCP-Protocol-Version: 2025-11-25\r\nMcp-Session-Id: abc\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let v: Value = serde_json::from_str(out.split_once("\r\n\r\n").unwrap().1).unwrap();
    (v["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{v}")).to_string(), v["result"]["isError"] == true)
}

fn save(port: u16, claim: &str) -> (String, bool) {
    tool(port, "remember", json!({ "claim": claim, "repo": "dana/widgets" }))
}

#[test]
fn a_save_is_filed_embedded_and_linked() {
    let Some(w) = World::new("filed") else { return };
    let srv = w.start(&[]);
    let (out, err) = save(srv.1, "The widget cache expires after an hour.");
    assert!(!err && out.starts_with("Saved [") && out.contains("repo:widgets"), "{out}");
    w.until("jobs", "SELECT count(*) FROM jobs", 0);
    let (out, _) = save(srv.1, "The widget cache is kept in Redis.");
    assert!(out.starts_with("Saved ["), "{out}");
    w.until("jobs", "SELECT count(*) FROM jobs", 0);
    assert_eq!(w.sql("SELECT count(*) FROM embeddings"), 2);
    assert_eq!(w.sql("SELECT count(*) FROM edges WHERE kind = 'supports'"), 1);
    let (out, _) = tool(srv.1, "recall", json!({ "query": "widget cache", "repo": "dana/widgets" }));
    assert!(out.contains("Redis") && out.contains("an hour"), "{out}");
    // A place it can't have is refused before anything is stored.
    let (out, err) = tool(srv.1, "remember", json!({ "claim": "", "repo": "dana/widgets" }));
    assert!(err, "{out}");
    assert_eq!(w.sql("SELECT count(*) FROM saves"), 2);
}

#[test]
fn a_slow_check_doesnt_hold_the_caller() {
    let Some(w) = World::new("slow") else { return };
    let srv = w.start(&[("MEM_SAVE_WAIT_SECS", "0.5")]);
    let t = Instant::now();
    let (out, err) = save(srv.1, "The slow widget is blue.");
    assert!(!err && out.contains("still being checked"), "{out}");
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    // Asking again while it is checked is the same save.
    assert!(save(srv.1, "The slow widget is blue.").0.contains("still being checked"));
    w.until("filed", CLAIMS, 1);
    assert_eq!(w.sql("SELECT count(*) FROM saves"), 1);
    assert!(save(srv.1, "The slow widget is blue.").0.contains("Already on file") || w.sql(CLAIMS) == 1);
}

#[test]
fn a_bundle_is_filed_in_parts_when_nobody_returns_to_it() {
    let Some(w) = World::new("bundle") else { return };
    let srv = w.start(&[("MEM_SPLIT_AFTER_SECS", "2")]);
    let (out, err) = save(srv.1, "The left bundle.");
    assert!(err && out.starts_with("Stored, but not filed yet") && out.contains("The left bundle. One."), "{out}");
    assert_eq!(w.sql(CLAIMS), 0);
    // This one's author does come back.
    let (out, _) = save(srv.1, "The right bundle.");
    let id = out.split('"').nth(1).unwrap().to_string();
    let (out, err) = tool(srv.1, "remember", json!({ "claim": "The right half is red.", "repo": "dana/widgets", "split_of": id }));
    assert!(!err, "{out}");
    w.until("parts", CLAIMS, 3);
    w.until("jobs", "SELECT count(*) FROM jobs", 0);
    assert_eq!(w.sql(CLAIMS), 3, "two parts of the left one, and what the author sent of the right one");
    assert!(save(srv.1, "The left bundle.").0.contains("Stored, but not filed yet"));
}

#[test]
fn a_dead_server_leaves_its_saves_to_the_next() {
    let Some(w) = World::new("dead") else { return };
    let srv = w.start(&[("MEM_SAVE_WAIT_SECS", "0")]);
    for i in 0..12 {
        assert!(!save(srv.1, &format!("The slow gadget {i} is blue.")).1);
    }
    drop(srv);
    assert!(w.sql(CLAIMS) < 12, "it was killed too late to show anything");
    let _next = w.start(&[]);
    w.until("filed", CLAIMS, 12);
    w.until("jobs", "SELECT count(*) FROM jobs", 0);
    assert_eq!(w.sql("SELECT count(DISTINCT claim) FROM beliefs WHERE content"), 12);
}

#[test]
fn the_judge_being_down_keeps_saves_waiting() {
    let Some(w) = World::new("judge") else { return };
    w.model.down.store(true, SeqCst);
    let srv = w.start(&[("MEM_SAVE_WAIT_SECS", "1")]);
    let (out, err) = save(srv.1, "The widget is round.");
    assert!(!err && out.contains("still being checked"), "{out}");
    assert_eq!(w.sql(CLAIMS), 0);
    w.model.down.store(false, SeqCst);
    w.until("filed", CLAIMS, 1);
}

#[test]
fn eight_of_the_same_are_one() {
    let Some(w) = World::new("same") else { return };
    let srv = w.start(&[]);
    let port = srv.1;
    let all: Vec<_> = (0..8).map(|_| std::thread::spawn(move || save(port, "The widget is square."))).collect();
    for t in all {
        let (out, err) = t.join().unwrap();
        assert!(!err && out.contains("aved") || out.contains("Already"), "{out}");
    }
    assert_eq!(w.sql(CLAIMS), 1);
}

#[test]
fn a_lost_database_is_said_quickly() {
    let Some(mut w) = World::new("lost") else { return };
    let real = w.url.clone();
    let line = wire(&real);
    w.url = line.url.clone();
    let srv = w.start(&[]);
    w.url = real;
    assert!(!save(srv.1, "The widget is heavy.").1);
    line.cut();
    let t = Instant::now();
    let (out, err) = save(srv.1, "The widget is light.");
    assert!(err && (out.contains("NOT saved") || out.contains("may or may not")), "{out}");
    let (out, err) = tool(srv.1, "recall", json!({ "query": "widget", "repo": "dana/widgets" }));
    assert!(err && !out.contains("Nothing on file"), "{out}");
    assert!(t.elapsed() < Duration::from_secs(6), "{:?}", t.elapsed());
    line.mend();
    let (out, err) = save(srv.1, "The widget is light.");
    assert!(!err, "{out}");
    assert_eq!(w.sql("SELECT count(*) FROM saves"), 2);
}
