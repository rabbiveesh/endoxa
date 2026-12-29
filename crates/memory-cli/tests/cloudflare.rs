//! Embeddings from Cloudflare, against a stand-in for its API: the switch from nomic keeps nomic's
//! vectors, and a server goes on answering when Cloudflare doesn't.

mod common;
use common::*;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MODEL: &str = "cloudflare:@cf/qwen/qwen3-embedding-0.6b";
const FILE: &str = ".embeddings.cf-qwen-qwen3-embedding-0.6b.json";

struct Standin {
    url: String,
    /// "" = answers; "spent", "slow" or "down" don't.
    mode: Arc<Mutex<&'static str>>,
    seen: Arc<Mutex<Vec<Value>>>,
}

fn read(r: &mut BufReader<TcpStream>) -> (String, String) {
    let (mut head, mut len) = (String::new(), 0);
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
            break;
        }
        if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
            len = n.trim().parse().unwrap();
        }
        head.push_str(&line);
    }
    let mut b = vec![0; len];
    let _ = r.read_exact(&mut b);
    (head, String::from_utf8(b).unwrap())
}

/// Texts about the lint are one way, about the release another, and everything else a third.
fn vector(t: &str) -> Value {
    let v = if t.contains("lint") { [1.0, 0.1, 0.0] } else if t.contains("release") { [0.1, 1.0, 0.0] } else { [0.0, 0.0, 1.0] };
    json!(v)
}

fn standin() -> Standin {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let (mode, seen): (Arc<Mutex<&'static str>>, Arc<Mutex<Vec<Value>>>) = Default::default();
    let (m, log) = (mode.clone(), seen.clone());
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            let (m, log) = (m.clone(), log.clone());
            std::thread::spawn(move || {
                let (head, body) = read(&mut BufReader::new(s.try_clone().unwrap()));
                assert!(head.starts_with("POST /accounts/acc/ai/run/@cf/qwen/qwen3-embedding-0.6b ") && head.contains("Bearer tok"), "{head}");
                let body: Value = serde_json::from_str(&body).unwrap();
                log.lock().unwrap().push(body.clone());
                let mode = *m.lock().unwrap();
                if mode == "slow" {
                    std::thread::sleep(Duration::from_secs(8));
                }
                let texts = body["documents"].as_array().or(body["queries"].as_array()).unwrap();
                let (status, out) = match mode {
                    "spent" => (429, json!({ "success": false, "errors": [{ "code": 3036, "message": "daily free allocation used up" }] })),
                    "down" => (502, json!("bad gateway")),
                    _ => (200, json!({ "success": true, "errors": [], "result": { "data": texts.iter().map(|t| vector(t.as_str().unwrap())).collect::<Vec<_>>() } })),
                };
                let out = out.to_string();
                let _ = write!(s, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}", out.len());
            });
        }
    });
    Standin { url, mode, seen }
}

fn use_cloudflare(sb: &mut Sandbox, url: &str) {
    for (k, v) in [("EMBED_MODEL", MODEL), ("CLOUDFLARE_BASE_URL", url), ("CLOUDFLARE_ACCOUNT_ID", "acc"), ("CLOUDFLARE_API_TOKEN", "tok")] {
        sb.env.push((k.into(), v.into()));
    }
}

fn events(sb: &Sandbox, cmd: &str) -> Vec<Value> {
    let log = std::fs::read_to_string(sb.store().join(".events.jsonl")).unwrap_or_default();
    log.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).filter(|e| e["cmd"] == cmd).collect()
}

#[test]
fn a_store_can_be_embedded_again_before_the_switch_and_switched_back() {
    let cf = standin();
    let mut sb = Sandbox::new("cf-switch");
    let a = sb.repo("alpha");
    sb.plant("b_lint", "repo:alpha", "alpha lint rules live in lint.toml", "");
    sb.plant("b_rel", "repo:alpha", "the release needs a tag", "");
    sb.plant("b_far", "repo:beta", "beta is written in zig", "");
    let nomic = json!({ "model": "nomic-embed-text", "vectors": { "b_lint": [1.0, 0.0], "b_rel": [0.0, 1.0] } }).to_string();
    std::fs::write(sb.store().join(".embeddings.json"), &nomic).unwrap();

    let plain = sb.env.len();
    use_cloudflare(&mut sb, &cf.url);
    let out = sb.mem(&a, &["embed"]);
    assert!(out.contains("3 embedded") && out.contains("0 without a vector"), "{out}");
    assert_eq!(cf.seen.lock().unwrap().len(), 1, "all in one request");
    let sent = cf.seen.lock().unwrap()[0].clone();
    assert!(sent["documents"].as_array().unwrap().contains(&json!("the release needs a tag")), "the claim itself, with no prefix: {sent}");
    assert!(sb.mem(&a, &["embed"]).contains("0 embedded"));
    assert_eq!(std::fs::read_to_string(sb.store().join(".embeddings.json")).unwrap(), nomic, "nomic's vectors are as they were");
    assert!(sb.store().join(FILE).exists());

    let out = sb.mem(&a, &["recall", "where is the lint config"]);
    assert!(out.contains("semantic") && out.find("[b_lint]") < out.find("[b_rel]"), "{out}");
    assert_eq!(cf.seen.lock().unwrap().last().unwrap(), &json!({ "queries": ["where is the lint config"] }));
    let out = sb.mem(&a, &["recall", "what do penguins eat"]);
    assert!(out.contains("under the 0.40 floor"), "Qwen3's floor, not nomic's: {out}");

    let ev = events(&sb, "recall");
    assert_eq!((&ev[0]["embedder"], &ev[0]["floor"]), (&json!(MODEL), &json!(0.4)));
    let em = events(&sb, "embed");
    assert_eq!((&em[0]["embedded"], &em[0]["embedder"], &em[0]["failed"]), (&json!(3), &json!(MODEL), &json!(false)));

    // Back on nomic nothing has to be embedded again (there is no ollama here to do it).
    sb.env.truncate(plain);
    assert_eq!(std::fs::read_to_string(sb.store().join(".embeddings.json")).unwrap(), nomic);
}

#[test]
fn when_cloudflare_cant_answer_recall_matches_on_words_and_says_why() {
    let cf = standin();
    let mut sb = Sandbox::new("cf-words");
    let a = sb.repo("alpha");
    sb.plant("b_lint", "repo:alpha", "alpha lint rules live in lint.toml", "");
    use_cloudflare(&mut sb, &cf.url);
    sb.mem(&a, &["embed"]);
    for mode in ["spent", "down"] {
        *cf.mode.lock().unwrap() = mode;
        let out = sb.mem(&a, &["recall", "alpha lint"]);
        assert!(out.contains("lexical") && out.contains("[b_lint]"), "{out}");
    }
    sb.env.retain(|(k, _)| k != "CLOUDFLARE_API_TOKEN");
    let out = sb.mem(&a, &["recall", "alpha lint"]);
    assert!(out.contains("CLOUDFLARE_API_TOKEN") && out.contains("[b_lint]"), "{out}");
    assert_eq!(events(&sb, "recall").iter().map(|e| e["no_vector"].as_str().unwrap()).collect::<Vec<_>>(), ["spent", "down", "setup"]);
    let stats = sb.mem(&a, &["stats"]);
    assert!(stats.contains("3 recall(s) without the embedding model: down 1, setup 1, spent 1"), "{stats}");
}

struct Server(std::process::Child, u16);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(sb: &Sandbox) -> Server {
    let port = free_port();
    let s = Server(sb.cmd(&sb.root).args(["serve", "--port", &port.to_string()]).env("MEM_SERVE_TOKEN", "t").stdout(std::process::Stdio::null()).spawn().unwrap(), port);
    let t = Instant::now();
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(t.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(20));
    }
    s
}

fn tool(port: u16, name: &str, mut args: Value) -> String {
    if name == "remember" {
        args["session"] = json!("cse_01abcdefghijkl");
    }
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": name, "arguments": args } }).to_string();
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(s, "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer t\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    let (_, body) = read(&mut BufReader::new(s));
    serde_json::from_str::<Value>(&body).unwrap()["result"]["content"][0]["text"].as_str().unwrap().to_string()
}

fn vectors(sb: &Sandbox) -> usize {
    let bin = std::fs::read(sb.store().join(FILE).with_extension("bin")).unwrap_or_default();
    let at = |i: usize| bin.get(i..i + 4).map_or(0, |x| u32::from_le_bytes(x.try_into().unwrap()) as usize);
    at(12 + at(8))
}

#[test]
fn a_server_saves_and_answers_while_cloudflare_hangs_and_catches_up_later() {
    let cf = standin();
    let mut sb = Sandbox::new("cf-server");
    use_cloudflare(&mut sb, &cf.url);
    *cf.mode.lock().unwrap() = "slow";
    let srv = start(&sb);
    for i in 0..5 {
        let out = tool(srv.1, "remember", json!({ "claim": format!("Gadget number{i} is blue."), "repo": "dana/widgets" }));
        assert!(out.starts_with("Saved ["), "{out}");
    }
    let t = Instant::now();
    let out = tool(srv.1, "recall", json!({ "query": "gadget number3", "repo": "dana/widgets" }));
    assert!(out.lines().next().unwrap().contains("number3"), "{out}");
    assert!(t.elapsed() < Duration::from_secs(5), "the recall waited {:?}", t.elapsed());
    assert_eq!(vectors(&sb), 0);
    drop(srv);

    // A restart embeds what is left, together.
    *cf.mode.lock().unwrap() = "";
    cf.seen.lock().unwrap().clear();
    let srv = start(&sb);
    let t = Instant::now();
    while vectors(&sb) < 5 {
        assert!(t.elapsed() < Duration::from_secs(20), "stuck at {}", vectors(&sb));
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(cf.seen.lock().unwrap().iter().filter(|b| b["documents"].is_array()).count(), 1);
    let out = tool(srv.1, "recall", json!({ "query": "gadget number3", "repo": "dana/widgets" }));
    assert!(!out.contains("words only"), "{out}");
}
