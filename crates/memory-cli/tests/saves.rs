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
    /// The next question about something stale gets no answer.
    lose: Arc<AtomicBool>,
    /// What was uploaded: it is the bucket too.
    put: Arc<Mutex<Vec<(String, Vec<u8>)>>>,
}

/// The parts of one no longer do.
fn packs(claim: &str) -> bool {
    claim.contains("bundle") && !claim.ends_with("One.")
}

fn model() -> Model {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let down = Arc::new(AtomicBool::new(false));
    let off = Arc::clone(&down);
    let lose = Arc::new(AtomicBool::new(false));
    let lost = Arc::clone(&lose);
    let put: Arc<Mutex<Vec<(String, Vec<u8>)>>> = Arc::default();
    let kept = Arc::clone(&put);
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            let (off, kept, lost) = (Arc::clone(&off), Arc::clone(&kept), Arc::clone(&lost));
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
                if path.starts_with("/copies/") && len > 0 {
                    kept.lock().unwrap().push((path.clone(), body.clone()));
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
                    let sys = v["messages"][0]["content"].as_str().unwrap_or("");
                    if sys.contains("OLDER belief stale") && lost.swap(false, SeqCst) {
                        return;
                    }
                    let verdict = if sys.contains("OLDER belief stale") {
                        json!({ "verdict": if said.contains("Lyon") && said.contains("moved") { "SUPERSEDES" } else { "INDEPENDENT" }, "why": "it moved" })
                    } else if sys.contains("RETRACTED") {
                        json!({ "verdict": "MISLEADING", "why": "it moved" })
                    } else if sys.contains("NON-OBVIOUS") {
                        json!({ "bridge": true, "insight": "both are about widgets" })
                    } else if said.starts_with("A: ") && said.contains("unrelated") {
                        json!({ "relation": "none" })
                    } else if said.starts_with("A: ") {
                        json!({ "relation": "supports", "confidence": "strong", "rationale": "same thing" })
                    } else {
                        json!({ "single_claim": !packs(&claim), "claims": if packs(&claim) { json!([format!("{claim} One."), format!("{claim} Two.")]) } else { json!([]) },
                                "reason": "two things", "scopes": ["repo"], "aspects": { "kind": "finding" } })
                    };
                    json!({ "message": { "content": verdict.to_string() } })
                }
                .to_string();
                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}", out.len());
            });
        }
    });
    Model { url, down, lose, put }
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
        let port = common::free_port();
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

    /// Run `mem` on this store to its end.
    fn run(&self, args: &[&str]) -> String {
        self.run_with(&[], args)
    }

    fn run_with(&self, env: &[(&str, &str)], args: &[&str]) -> String {
        let mut cmd = self.sb.cmd(&self.sb.root);
        cmd.envs(env.iter().copied());
        cmd.env("MEM_DATABASE_URL", &self.url).env("MEM_DATABASE_SCHEMA", &self.schema).env("OLLAMA_URL", &self.model.url).env("NO_PROXY", "127.0.0.1");
        cmd.env("AWS_ENDPOINT_URL_S3", &self.model.url).env("BUCKET_NAME", "copies").env("AWS_ACCESS_KEY_ID", "k").env("AWS_SECRET_ACCESS_KEY", "s");
        for k in ["PREJUDGE_MODEL", "JUDGE_MODEL"] {
            cmd.env(k, "fake");
        }
        let o = cmd.env("MEM_REMEMBER_PREJUDGE", "true").args(args).output().unwrap();
        assert!(o.status.success(), "{args:?}: {}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    /// Make what is stored old enough for the clean-up, which leaves the last minute alone.
    fn age(&self) {
        let mut c = postgres::Client::connect(&self.url, postgres::NoTls).unwrap();
        c.batch_execute(&format!("SET search_path TO {}, public; ALTER TABLE log DISABLE TRIGGER append_only; UPDATE log SET stored_at = now() - interval '1 hour'", self.schema)).unwrap();
    }

    fn text(&self, q: &str) -> String {
        let mut c = postgres::Client::connect(&self.url, postgres::NoTls).unwrap();
        c.batch_execute(&format!("SET search_path TO {}, public", self.schema)).unwrap();
        c.query_one(q, &[]).unwrap().get(0)
    }

    fn sql(&self, q: &str) -> i64 {
        let mut c = postgres::Client::connect(&self.url, postgres::NoTls).unwrap();
        c.batch_execute(&format!("SET search_path TO {}, public", self.schema)).unwrap();
        c.query_one(q, &[]).unwrap().get(0)
    }

    fn until(&self, what: &str, q: &str, want: i64) {
        let t = Instant::now();
        while self.sql(q) != want {
            assert!(t.elapsed() < Duration::from_secs(40), "{what}: {} and not {want}; {}", self.sql(q), self.text("SELECT coalesce(string_agg(kind || ': ' || coalesce(error, '-'), '; '), 'no jobs') FROM jobs"));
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

fn tool(port: u16, name: &str, mut args: Value) -> (String, bool) {
    if name == "remember" {
        args["session"] = json!("cse_01abcdefghijkl");
    }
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
    // This one's does too, but doesn't say what it belongs to.
    assert!(save(srv.1, "The upper bundle.").1);
    let (out, err) = tool(srv.1, "remember", json!({ "claim": "The upper bundle. One.", "repo": "dana/widgets", "evidence": "Seen today." }));
    assert!(!err, "{out}");
    w.until("parts", CLAIMS, 5);
    w.until("jobs", "SELECT count(*) FROM jobs", 0);
    assert_eq!(w.sql(CLAIMS), 5, "two parts of the left one, what the author sent of the right one, and each part of the upper one once");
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
    assert!(err && out.contains("didn't look"), "{out}");
    assert!(t.elapsed() < Duration::from_secs(6), "{:?}", t.elapsed());
    line.mend();
    let (out, err) = save(srv.1, "The widget is light.");
    assert!(!err, "{out}");
    assert_eq!(w.sql("SELECT count(*) FROM saves"), 2);
}

#[test]
fn a_new_machine_knows_what_the_last_one_did() {
    let Some(w) = World::new("side") else { return };
    let srv = w.start(&[]);
    save(srv.1, "The widget is made of tin.");
    let (out, _) = tool(srv.1, "recall", json!({ "query": "widget", "repo": "dana/widgets" }));
    let id = out.split(|c: char| !c.is_ascii_alphanumeric()).find(|x| x.len() == 7 && x.starts_with('r') && x[1..].chars().all(|c| c.is_ascii_hexdigit())).unwrap_or_else(|| panic!("{out}")).to_string();
    let world = r#"{"name":"brass","assumption":"it is made of brass"}"#;
    let mut s = TcpStream::connect(("127.0.0.1", srv.1)).unwrap();
    write!(s, "POST /api/worlds HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: {}\r\n\r\n{world}", srv.1, world.len()).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    assert!(out.starts_with("HTTP/1.1 200"), "{out}");
    std::thread::sleep(Duration::from_millis(1500)); // the log is written about once a second
    drop(srv);
    // Nothing on disk to carry over.
    let left: Vec<_> = std::fs::read_dir(w.sb.store()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert!(left.is_empty(), "{left:?}");
    let srv = w.start(&[]);
    let (out, err) = tool(srv.1, "rate", json!({ "recall": id, "labels": [{ "rank": 1, "label": "used" }], "verdict": "answered" }));
    assert!(!err, "{out}");
    std::thread::sleep(Duration::from_millis(1500));
    assert!(w.run(&["world", "list"]).contains("brass"));
    let stats = w.run(&["stats"]);
    assert!(stats.contains("answered") && stats.contains("the database") && stats.contains("for the query's vector p50"), "{stats}");
}

#[test]
fn the_daily_clean_up_finds_what_went_stale_and_what_was_never_checked() {
    let Some(w) = World::new("clean") else { return };
    // On an empty store it finds nothing, and doesn't take that for this week's dreaming.
    w.run(&["__worker", "--cleanup"]);
    // Two that came in with an import, so nothing linked them.
    for (day, claim) in [("01", "The unrelated shop is in Lyon."), ("02", "The unrelated shop moved to Paris."), ("03", "The unrelated garden is green.")] {
        std::fs::write(w.sb.store().join(format!("b_{day}.md")), format!("---\nid: b_{day}\nslug: shop-{day}\nscope: repo:widgets\nclaim:\n  kind: text\n  text: >-\n    {claim}\nprovenance:\n  txn_time: 2026-01-{day}T00:00:00Z\n---\n")).unwrap();
    }
    // A copy of the first, promoted long after the second: still the older of the two.
    let copy = std::fs::read_to_string(w.sb.store().join("b_01.md")).unwrap().replace("b_01", "b_04").replace("shop-01", "shop-04").replace("2026-01-01T00:00:00Z", "2026-06-01T00:00:00Z\n  derived_from:\n    - b_01");
    std::fs::write(w.sb.store().join("b_04.md"), copy).unwrap();
    std::fs::write(w.sb.store().join(".events.jsonl"), "{\"cmd\":\"recall\",\"via\":\"mcp\",\"ms\":343000,\"t\":1}\n").unwrap();
    // The user's own decision, which only the user takes back.
    std::fs::write(w.sb.store().join("b_05.md"), "---\nid: b_05\nslug: shop-05\nscope: repo:widgets\nclaim:\n  kind: text\n  text: >-\n    Dana decided that the unrelated shop stays in Lyon.\naspects:\n  kind: decision\n  grounding: told_by_user\nprovenance:\n  txn_time: 2026-01-01T12:00:00Z\n---\n").unwrap();
    let store = w.sb.store().display().to_string();
    assert!(w.run(&["db", "import", &store]).contains("imported 5 belief(s)"));
    assert!(w.run(&["db", "import", &store]).contains("imported 0 belief(s)"));
    assert_eq!(w.sql("SELECT count(*) FROM lines WHERE body LIKE '%recall%'"), 1);
    // Filed while the judge was away, and really two memories.
    let mut c = postgres::Client::connect(&w.url, postgres::NoTls).unwrap();
    c.batch_execute(&format!("SET search_path TO {}, public", w.schema)).unwrap();
    let srv = w.start(&[]);
    assert!(save(srv.1, "The unrelated bundle.").1);
    drop(srv);
    c.batch_execute("DELETE FROM jobs; UPDATE saves SET state = 'filed', result = '{\"prejudge\":\"unavailable\"}' WHERE state = 'split'").unwrap();
    w.age();
    w.model.lose.store(true, SeqCst);
    let out = w.run(&["__worker", "--cleanup"]);
    assert!(!w.model.lose.load(SeqCst), "nothing was asked: {out}");
    assert!(out.contains("2 found stale, 1 for the user to settle") && out.contains("1 saves checked late, 1 of them split"), "{out}");
    assert_eq!(w.sql("SELECT count(*) FROM edges WHERE kind = 'supersedes' AND subject = 'b_02' AND object IN ('b_01', 'b_04')"), 2);
    assert_eq!(w.sql("SELECT count(*) FROM edges WHERE kind = 'supersedes'"), 2);
    assert_eq!(w.sql("SELECT count(*) FROM edges WHERE kind = 'attacks' AND subject = 'b_02' AND object = 'b_05'"), 1);
    assert!(w.sql("SELECT count(*) FROM edges WHERE kind = 'analogous'") > 0, "{out}");
    assert_eq!(w.sql("SELECT count(*) FROM saves WHERE result->>'prejudge' = 'unavailable'"), 0);
    // The copy opens as an ordinary store.
    let (name, tar) = w.model.put.lock().unwrap().pop().expect("nothing was uploaded");
    assert!(name.ends_with(".tgz"), "{name}");
    let there = w.sb.root.join("copy");
    std::fs::create_dir_all(&there).unwrap();
    std::fs::write(there.join("s.tgz"), tar).unwrap();
    assert!(std::process::Command::new("tar").current_dir(&there).args(["-xzf", "s.tgz"]).status().unwrap().success());
    let g = memory_store::load(&there.join("beliefs")).unwrap();
    assert!(g.by_id("b_01").is_some() && g.content().count() == 5, "{}", g.content().count());
    let srv = w.start(&[]);
    let (out, err) = tool(srv.1, "status", json!({}));
    assert!(out.contains("\"recalls\":0"), "an old recall that came with the import counts as recent: {out}");
    assert!(!err && out.starts_with("All is well."), "{out}");
    drop(srv);
    w.age();
    let pairs = w.sql("SELECT count(*) FROM notes WHERE name LIKE 'sweep/%'");
    let edges = w.sql("SELECT count(*) FROM edges WHERE kind = 'supersedes'");
    w.run(&["__worker", "--cleanup"]);
    assert_eq!(w.sql("SELECT count(*) FROM edges WHERE kind = 'supersedes'"), edges);
    assert!(w.sql("SELECT count(*) FROM notes WHERE name LIKE 'sweep/%'") >= pairs);
    assert_eq!(w.sql("SELECT count(*) FROM jobs"), 0);
}

/// The newest are looked at first, what a day's pairs don't reach is left for later, and `status` says how much.
#[test]
fn the_clean_up_takes_the_newest_first_and_says_what_is_left() {
    let Some(w) = World::new("newest") else { return };
    let store = w.sb.store().display().to_string();
    let add = |days: std::ops::RangeInclusive<u32>| {
        for d in days {
            let text = format!("---\nid: b_{d}\nslug: fact-{d}\nscope: repo:widgets\nclaim:\n  kind: text\n  text: >-\n    The unrelated fact number {d}.\nprovenance:\n  txn_time: 2026-01-0{d}T00:00:00Z\n---\n");
            std::fs::write(w.sb.store().join(format!("b_{d}.md")), text).unwrap();
        }
        w.run(&["db", "import", &store]);
        w.age();
    };
    let clean = |pairs: &str| w.run_with(&[("MEM_CLEANUP_PAIRS", pairs)], &["__worker", "--cleanup"]);
    // As if the last run was on the day before.
    let next_day = || {
        w.sql("WITH u AS (UPDATE notes SET body = (body::jsonb || '{\"judged\":[1,9],\"waited\":1}')::text WHERE name = 'cleanup' RETURNING 1) SELECT count(*) FROM u");
    };
    let status = || {
        let srv = w.start(&[]);
        tool(srv.1, "status", json!({})).0
    };
    let judged = |id: &str| w.sql(&format!("SELECT count(*) FROM notes WHERE name LIKE 'sweep/%' AND name LIKE '%b_{id}%'"));
    let all = "SELECT count(*) FROM notes WHERE name LIKE 'sweep/%'";

    add(1..=5);
    // One memory has more pairs than the day allows; it is finished, and no other begun.
    let out = clean("1");
    assert!(out.contains("1 memories looked at, 4 left, 4 pairs judged"), "{out}");
    assert_eq!((judged("5"), w.sql(all)), (4, 4));
    // A second run on the same day has nothing left to spend.
    assert!(clean("1").contains("0 memories looked at, 4 left"));
    assert!(status().starts_with("All is well.") && status().contains("\"unswept\":4"), "{}", status());

    // Two more came: they go before the old ones, and the one that isn't reached makes the rest grow.
    add(6..=7);
    next_day();
    let out = clean("1");
    assert!(out.contains("1 memories looked at, 5 left, 6 pairs judged"), "{out}");
    assert_eq!((judged("7"), judged("4")), (6, 2));
    assert!(status().contains("falling behind: 5 were left after the last clean-up, 4 the day before"), "{}", status());

    // With enough to spend, both stretches are walked to their end. Every pair was judged, or was connected by the dreaming in between.
    next_day();
    let out = clean("100");
    assert!(out.contains("5 memories looked at, 0 left"), "{out}");
    let done = "SELECT count(*) FROM (SELECT substr(name, 7) FROM notes WHERE name LIKE 'sweep/%' UNION SELECT least(subject, object) || '|' || greatest(subject, object) FROM edges) p";
    assert_eq!(w.sql(done), 21);
    assert!(status().starts_with("All is well.") && status().contains("\"unswept\":0"), "{}", status());
    // The log says what it did and what is left.
    assert_eq!(w.sql("SELECT count(*) FROM lines WHERE body LIKE '%\"cmd\":\"cleanup\"%' AND (body::jsonb->>'left')::int = 0"), 1);
}

/// A store whose clean-up walked from the oldest on goes on with what that hadn't reached.
#[test]
fn a_walk_from_the_oldest_is_taken_over() {
    let Some(w) = World::new("taken") else { return };
    for d in 1..=4 {
        std::fs::write(w.sb.store().join(format!("b_{d}.md")), format!("---\nid: b_{d}\nslug: fact-{d}\nscope: repo:widgets\nclaim:\n  kind: text\n  text: >-\n    The unrelated fact number {d}.\nprovenance:\n  txn_time: 2026-01-0{d}T00:00:00Z\n---\n")).unwrap();
    }
    w.run(&["db", "import", &w.sb.store().display().to_string()]);
    w.age();
    let rule = memory_consolidate::SWEEP_RULE;
    let note = format!("INSERT INTO notes (name, body) SELECT 'cleanup', json_build_object('rule', {rule}, 'since', 1, 'swept', max(seq) - 1)::text FROM log RETURNING 1::bigint");
    assert_eq!(w.sql(&note), 1);
    let out = w.run(&["__worker", "--cleanup"]);
    assert!(out.contains("1 memories looked at, 0 left, 3 pairs judged"), "{out}");
}

#[test]
fn a_late_rejection_reaches_a_client_that_polls() {
    let Some(w) = World::new("task") else { return };
    let srv = w.start(&[("MEM_SAVE_WAIT_SECS", "0.3")]);
    let ask = |method: &str, name: &str, mut params: Value, tasks: bool| -> Value {
        params["_meta"] = json!({ "io.modelcontextprotocol/protocolVersion": "2026-07-28", "io.modelcontextprotocol/clientCapabilities": if tasks { json!({ "extensions": { "io.modelcontextprotocol/tasks": {} } }) } else { json!({}) } });
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }).to_string();
        let mut s = TcpStream::connect(("127.0.0.1", srv.1)).unwrap();
        write!(s, "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nMCP-Protocol-Version: 2026-07-28\r\nMcp-Method: {method}\r\nMcp-Name: {name}\r\nContent-Length: {}\r\n\r\n{body}", srv.1, body.len()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        serde_json::from_str(out.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    let claim = |c: &str| json!({ "name": "remember", "arguments": { "claim": c, "repo": "dana/widgets", "session": "cse_01abcdefghijkl" } });
    assert!(ask("server/discover", "", json!({}), true)["result"]["capabilities"]["extensions"]["io.modelcontextprotocol/tasks"].is_object());
    let v = ask("tools/call", "remember", claim("The slow bundle."), true);
    let r = &v["result"];
    assert_eq!((&r["resultType"], &r["status"]), (&json!("task"), &json!("working")), "{v}");
    let id = r["taskId"].as_str().unwrap().to_string();
    let t = Instant::now();
    let done = loop {
        let v = ask("tasks/get", &id, json!({ "taskId": id }), true);
        assert_eq!(v["result"]["resultType"], "complete", "{v}");
        if v["result"]["status"] == "completed" {
            break v["result"]["result"].clone();
        }
        assert!(t.elapsed() < Duration::from_secs(15), "{v}");
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(done["isError"] == true && done["content"][0]["text"].as_str().unwrap().contains("The slow bundle. One."), "{done}");
    // Only the whole name finds it, and calling it off changes nothing about what is stored.
    assert_eq!(ask("tasks/get", "s1-guess", json!({ "taskId": "s1-guess" }), true)["error"]["code"], -32602);
    assert_eq!(ask("tasks/cancel", &id, json!({ "taskId": id }), true)["result"]["resultType"], "complete");
    // A client without the extension is told in words.
    let v = ask("tools/call", "remember", claim("The slow widget."), false);
    assert!(v["result"]["content"][0]["text"].as_str().unwrap().contains("still being checked"), "{v}");
}

/// Names were once only a claim's first six words, so a store holds different memories with the same one.
#[test]
fn a_shared_name_replaces_nothing_and_loses_nothing() {
    let Some(w) = World::new("names") else { return };
    let old = |id: &str| {
        let md = format!("---\nid: {id}\nslug: as-of\nscope: repo:widgets\nclaim:\n  kind: text\n  text: >-\n    As of now {id} holds.\nprovenance:\n  txn_time: 2026-01-01T00:00:00Z\n---\n");
        std::fs::write(w.sb.store().join(format!("{id}.md")), md).unwrap();
        w.run(&["db", "import", &w.sb.store().to_string_lossy()]);
    };
    old("b_a");
    let srv = w.start(&[("MEM_SAVE_WAIT_SECS", "1")]);
    let replace = |claim: &str, name: &str| tool(srv.1, "remember", json!({ "claim": claim, "repo": "dana/widgets", "evidence": "Seen in the config.", "supersedes": name }));
    // Accepted while the name was one memory's, checked once it is two's: filed, replacing neither.
    w.model.down.store(true, SeqCst);
    let (out, err) = replace("The first widget is new.", "as-of");
    assert!(!err && out.contains("still being checked"), "{out}");
    old("b_b");
    w.model.down.store(false, SeqCst);
    w.until("filed", CLAIMS, 3);
    w.until("decided", "SELECT count(*) FROM saves WHERE state = 'filed'", 1);
    assert_eq!(w.sql("SELECT count(*) FROM edges WHERE kind = 'supersedes'"), 0);
    let result = w.text("SELECT result::text FROM saves");
    assert!(result.contains("Nothing was replaced") && result.contains("b_a") && result.contains("b_b"), "{result}");
    // From then on it is refused before it is stored, and the id works.
    let (out, err) = replace("The second widget is new.", "as-of");
    assert!(err && out.contains("Nothing was saved") && out.contains("[b_a]") && out.contains("[b_b]"), "{out}");
    assert_eq!(w.sql("SELECT count(*) FROM saves"), 1);
    let (out, err) = replace("The second widget is new.", "b_b");
    assert!(!err, "{out}");
    w.until("replaced", "SELECT count(*) FROM edges WHERE kind = 'supersedes' AND object = 'b_b'", 1);
}
