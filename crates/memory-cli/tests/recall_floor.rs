//! Recall's score floor and the elsewhere pass, against a fake embedding server: a recall whose
//! nearest belief is under the floor reads "nothing on file", and a belief from a scope that
//! isn't active here shows when it is closer than anything in scope.

mod common;
use common::Sandbox;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;

/// A stand-in for ollama's /api/embed: "deploy" points one way, anything else another.
fn fake_ollama() -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; len];
            let _ = r.read_exact(&mut body);
            let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let vecs: Vec<Vec<f32>> = req["input"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|t| if t.as_str().unwrap_or("").contains("deploy") { vec![1.0, 0.0, 0.0] } else { vec![0.0, 0.0, 1.0] })
                .collect();
            let out = json!({ "embeddings": vecs }).to_string();
            let mut s = s;
            let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}", out.len());
        }
    });
    url
}

#[test]
fn the_floor_leaves_out_filler_says_nothing_on_file_and_reaches_other_scopes() {
    let mut sb = Sandbox::new("recall-floor");
    let a = sb.repo("alpha");
    sb.env.push(("OLLAMA_URL".into(), fake_ollama()));
    sb.env.push(("MEM_SESSION".into(), "floor-1".into()));
    sb.env.push(("MEM_ANALYTICS_EVERY".into(), "0".into()));
    sb.plant("b_alpha_deploy", "repo:alpha", "alpha ships with make ship", "");
    sb.plant("b_alpha_lint", "repo:alpha", "alpha lint rules live in lint.toml", "");
    sb.plant("b_beta_deploy", "repo:beta", "beta ships with helm upgrade", "");
    sb.plant("b_beta_other", "repo:beta", "beta has a changelog", "");
    // Cached document vectors, so only the query goes to the fake server.
    let vectors = json!({
        "b_alpha_deploy": [0.8, 0.6, 0.0],
        "b_alpha_lint": [0.5, 0.866, 0.0],
        "b_beta_deploy": [0.95, 0.312, 0.0],
        "b_beta_other": [0.0, 1.0, 0.0],
    });
    std::fs::write(sb.store().join(".embeddings.json"), json!({ "model": "nomic-embed-text", "vectors": vectors }).to_string()).unwrap();

    let out = sb.mem(&a, &["recall", "how", "do", "we", "deploy"]);
    assert!(out.contains("[b_alpha_deploy]"), "{out}");
    assert!(out.contains("[b_alpha_lint]"), "the floor judges the whole list, not each hit: {out}");
    assert!(out.contains("From scopes not active here"), "{out}");
    assert!(out.contains("[b_beta_deploy]") && out.contains("⌖ repo:beta"), "{out}");
    assert!(!out.contains("[b_beta_other]"), "{out}");

    let none = sb.mem(&a, &["recall", "something", "else", "entirely"]);
    assert!(none.contains("Nothing on file here"), "{none}");
    assert!(none.contains("under the 0.62 floor"), "{none}");

    // The floor can be turned off.
    sb.env.push(("MEM_RECALL_FLOOR".into(), "0".into()));
    sb.env.push(("MEM_RECALL_ELSEWHERE".into(), "0".into()));
    let off = sb.mem(&a, &["recall", "something", "else", "entirely"]);
    assert!(off.contains("Recalled 2") && !off.contains("From scopes not active here"), "{off}");
    sb.env.truncate(sb.env.len() - 2);

    let log = std::fs::read_to_string(sb.store().join(".events.jsonl")).unwrap();
    let ev: Vec<Value> = log.lines().map(|l| serde_json::from_str(l).unwrap()).filter(|e: &Value| e["cmd"] == "recall").collect();
    assert_eq!(ev[0]["floor"], json!(0.62));
    assert_eq!(ev[0]["floored"], 0);
    assert_eq!(ev[0]["elsewhere"], json!(["b_beta_deploy"]));
    assert_eq!(ev[0]["hits"], json!(["b_alpha_deploy", "b_alpha_lint", "b_beta_deploy"]), "printed order: here, then elsewhere");
    assert_eq!(ev[1]["hits"], json!([]));
    assert_eq!(ev[1]["floored"], 2);
    assert!(ev[1]["below"].is_number());
    assert_eq!(ev[2]["floor"], json!(0.0));

    // A rating of the elsewhere hit is counted apart.
    let id = ev[0]["recall"].as_str().unwrap().to_string();
    sb.mem(&a, &["rate", &id, "1:used", "2:irrelevant", "3:used", "--verdict", "answered"]);
    let stats = sb.mem(&a, &["stats"]);
    assert!(stats.contains("nothing on file 50%"), "two of three recalls ran with the floor; one came back empty:\n{stats}");
    assert!(stats.contains("from elsewhere: 1 recall(s), 1 hit(s), 1 of 1 rated used/relevant"), "{stats}");
}

#[test]
fn exact_names_in_the_query_lift_the_belief_that_has_them() {
    let mut sb = Sandbox::new("recall-keywords");
    let a = sb.repo("alpha");
    sb.env.push(("OLLAMA_URL".into(), fake_ollama()));
    sb.env.push(("MEM_SESSION".into(), "kw-1".into()));
    sb.env.push(("MEM_ANALYTICS_EVERY".into(), "0".into()));
    sb.plant("b_topic", "repo:alpha", "alpha release process overview", "");
    sb.plant("b_named", "repo:alpha", "SOF-2367 auto_block needs the blocker flag on before deploy", "");
    sb.plant("b_other", "repo:alpha", "alpha lint rules live in lint.toml", "");
    // Embeddings alone put the topic note first and the ticket's own note second.
    let vectors = json!({ "b_topic": [0.9, 0.436, 0.0], "b_named": [0.8, 0.6, 0.0], "b_other": [0.5, 0.866, 0.0] });
    std::fs::write(sb.store().join(".embeddings.json"), json!({ "model": "nomic-embed-text", "vectors": vectors }).to_string()).unwrap();

    let out = sb.mem(&a, &["recall", "deploy", "SOF-2367", "auto-block", "--limit", "1"]);
    assert!(out.contains("[b_named]") && !out.contains("[b_topic]"), "the ticket id and identifier win over a closer topic: {out}");

    sb.env.push(("MEM_RECALL_KEYWORD".into(), "0".into()));
    let off = sb.mem(&a, &["recall", "deploy", "SOF-2367", "auto-block", "--limit", "1"]);
    assert!(off.contains("[b_topic]"), "embeddings only: {off}");
    sb.env.pop();

    let log = std::fs::read_to_string(sb.store().join(".events.jsonl")).unwrap();
    let ev: Vec<Value> = log.lines().map(|l| serde_json::from_str(l).unwrap()).filter(|e: &Value| e["cmd"] == "recall").collect();
    assert_eq!(ev[0]["keyword"], json!(0.15));
    assert_eq!(ev[0]["lifted"], json!(["b_named"]));
    assert_eq!(ev[0]["top"], json!(0.8), "top stays the plain cosine");
    assert_eq!(ev[1]["keyword"], json!(0.0));
    assert_eq!(ev[1]["lifted"], json!([]));

    let id = ev[0]["recall"].as_str().unwrap().to_string();
    sb.mem(&a, &["rate", &id, "1:used", "--verdict", "answered"]);
    let stats = sb.mem(&a, &["stats"]);
    assert!(stats.contains("keywords  lifted hits into 100% of recalls (1 hit(s)) · precision of lifted 1.00 (1 of 1)"), "{stats}");
}
