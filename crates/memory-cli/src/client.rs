//! The thin client: with `MEM_URL` set, `mem` reads and writes a hosted store through the API
//! `mem serve` exposes, instead of `$MEMORY_DIR`.
//!
//! The server holds the store, the embeddings, the judge and the background worker; the client
//! only says where it is (repo, branch, machine, toolchains, extra tags: `X-Mem-Context`), who is
//! asking (`X-Mem-Session`), and authenticates with `MEM_TOKEN`. So scoping works exactly as it
//! does locally: the server resolves the same tags against the shared store.
//!
//! HTTP goes through `curl`, like the embedding client: no HTTP crate. The request (URL, headers,
//! token, body) is passed to curl as a config on stdin, never on the command line, so the token
//! doesn't show up in `ps`.
//!
//! Remote: remember, recall, expand, ask, rate, world (list), and the hooks' fast recall
//! (failure and per-prompt recall). Everything that maintains the store
//! itself (consolidate, sweep, dream, promote, onboard…) runs where the store is.

use crate::cli::{AspectArgs, Cmd, WorldCmd};
use crate::{analytics, context};
use memory_core::Aspects;
use serde_json::{json, Value};

/// The hosted store's base URL, if this `mem` is a client.
pub fn url() -> Option<String> {
    std::env::var("MEM_URL").ok().map(|u| u.trim().trim_end_matches('/').to_string()).filter(|u| !u.is_empty())
}

/// Run `cmd` against the hosted store. Returns false for commands that stay local (serve, hooks,
/// stats of the local log, help-like ones); exits for ones that only make sense where the store is.
pub fn run(base: &str, cmd: &Cmd) -> bool {
    match cmd {
        Cmd::Remember { claim, supersedes, both_hold, global, scopes, refs, body, aspects, no_prejudge } => {
            remember(base, &claim.join(" "), supersedes, both_hold, *global, scopes, refs, body, aspects, *no_prejudge)
        }
        Cmd::Recall { query, limit, .. } => recall(base, &query.join(" "), *limit),
        Cmd::Expand { reference } => expand(base, reference),
        Cmd::Ask { question, limit, world } => ask(base, &question.join(" "), *limit, world.as_deref()),
        Cmd::Rate { items, verdict, note } => rate(base, items, verdict.as_deref(), note),
        Cmd::World { action: None | Some(WorldCmd::List) } => worlds(base),
        Cmd::Serve { .. } | Cmd::Hook { .. } | Cmd::Stats { .. } | Cmd::Db { .. } | Cmd::Scope { action: None } => return false,
        other => {
            let name = format!("{other:?}");
            let name = name.split([' ', '{', '(']).next().unwrap_or("").to_lowercase();
            eprintln!("`mem {name}` works on the store itself, and this mem is a client of {base} (MEM_URL).");
            eprintln!("Run it on the server, or unset MEM_URL to use a local store.");
            std::process::exit(2);
        }
    }
    true
}

// --- transport ---------------------------------------------------------------------------

/// Where this client is, as the server should scope it.
fn place() -> Value {
    let c = context::Context::detect();
    json!({ "repo": c.repo, "branch": c.branch, "machine": c.machine, "toolchains": c.toolchains, "extra": c.extra })
}

/// One request; (status, JSON body). Transport failures exit with a clear message.
fn call(base: &str, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
    match try_call(base, method, path, body, 120) {
        Some((401, _)) => {
            eprintln!("{base} refused this client: set MEM_TOKEN to the server's MEM_SERVE_TOKEN");
            std::process::exit(1);
        }
        Some(r) => r,
        None => {
            eprintln!("can't reach {base}");
            std::process::exit(1);
        }
    }
}

/// One request with a time limit; None when the server can't be reached.
fn try_call(base: &str, method: &str, path: &str, body: Option<&Value>, secs: u32) -> Option<(u16, Value)> {
    let auth = std::env::var("MEM_TOKEN").ok().map(|t| format!("Bearer {}", t.trim()));
    let (place, session) = (place().to_string(), analytics::session());
    let mut headers = vec![("X-Mem-Context", place.as_str()), ("X-Mem-Session", session.as_str()), ("X-Mem-Via", "cli")];
    if let Some(a) = &auth {
        headers.push(("Authorization", a));
    }
    let body = body.map(|b| b.to_string());
    if body.is_some() {
        headers.push(("Content-Type", "application/json"));
    }
    let (status, text) = memory_embed::http_request(method, &format!("{base}/api/{path}"), &headers, body.as_deref(), secs).ok()?;
    Some((status, serde_json::from_str(&text).unwrap_or(Value::Null)))
}

fn ok_or_exit((status, v): (u16, Value)) -> Value {
    if (200..300).contains(&status) {
        return v;
    }
    eprintln!("{}", v["error"].as_str().unwrap_or("the server refused the request"));
    std::process::exit(if status == 400 || status == 404 { 2 } else { 1 });
}

pub fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

// --- local client state (the last recall, so `mem rate 1:used` knows what it rates) ---------

fn state_path() -> std::path::PathBuf {
    let base = std::env::var("XDG_STATE_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())).join(".local/state"));
    base.join("endoxa/client.json")
}

fn load_state() -> Value {
    std::fs::read_to_string(state_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({}))
}

fn save_state(v: &Value) {
    let p = state_path();
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(p, v.to_string());
}

// --- commands ----------------------------------------------------------------------------

fn aspects_of(v: &Value) -> Aspects {
    let st = |k: &str| v.get(k).and_then(Value::as_str).map(String::from);
    let mut a = Aspects::default();
    a.kind = st("kind");
    a.grounding = st("grounding");
    a.force = st("force");
    a.temporality = st("temporality");
    a.generality = st("generality");
    a.audience = st("audience");
    a.context = st("context");
    a.until = st("until");
    a.as_of = st("as_of");
    a.negative = v.get("negative").and_then(Value::as_bool).unwrap_or(false);
    a
}

#[allow(clippy::too_many_arguments)]
fn remember(base: &str, claim: &str, supersedes: &Option<String>, both_hold: &[String], global: bool, scopes: &[String], refs: &[String], body: &str, flags: &AspectArgs, no_prejudge: bool) {
    if claim.trim().is_empty() {
        eprintln!("remember needs a claim");
        std::process::exit(2);
    }
    let a = crate::author_aspects(flags).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(2);
    });
    let me = crate::Author::cli();
    let mut req = json!({
        "claim": claim, "body": body, "supersedes": supersedes, "both_hold": both_hold, "global": global, "scope": scopes, "refs": refs,
        "no_prejudge": no_prejudge, "negative": a.negative,
        "author": { "kind": "agent", "id": "cli", "source": "cli", "session": me.session, "client": concat!("mem/", env!("CARGO_PKG_VERSION")) },
    });
    for (k, v) in [("kind", &a.kind), ("grounding", &a.grounding), ("force", &a.force), ("temporality", &a.temporality), ("generality", &a.generality), ("audience", &a.audience), ("context", &a.context), ("until", &a.until), ("as_of", &a.as_of)] {
        if let Some(v) = v {
            req[k] = json!(v);
        }
    }
    let (status, v) = call(base, "POST", "remember", Some(&req));
    if status == 202 {
        println!("stored on the server, still being checked (the judge is slow). It will be filed on its own.");
        return;
    }
    if status == 422 {
        let claims: Vec<&str> = v["claims"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        eprintln!("not stored: this packs {} separate claims. {}", claims.len().max(2), v["reason"].as_str().unwrap_or(""));
        eprintln!("Store each one on its own (evidence and rationale go in --body):");
        for c in claims {
            eprintln!("  mem remember {}", crate::shell_quote(c));
        }
        std::process::exit(3);
    }
    let v = ok_or_exit((status, v));
    if let Some(n) = v["note"].as_str() {
        eprintln!("{n}");
    }
    let linked = v["linked"].as_u64().unwrap_or(0);
    let note = if linked > 0 { format!(" — Linker drew {linked} edge(s)") } else { String::new() };
    let shown = crate::aspect_tags(&aspects_of(&v["aspects"]), true);
    let tags: Vec<&str> = v["scope"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    println!(
        "remembered {} [{}] in scope={}{note}{}",
        v["id"].as_str().unwrap_or("?"),
        v["slug"].as_str().unwrap_or("?"),
        tags.join("+"),
        if shown.is_empty() { String::new() } else { format!("  {shown}") }
    );
}

fn recall(base: &str, query: &str, limit: usize) {
    let query = query.trim();
    if query.is_empty() {
        eprintln!("recall needs a query");
        std::process::exit(2);
    }
    let v = ok_or_exit(call(base, "GET", &format!("recall?q={}&limit={limit}", enc(query)), None));
    let hits = v["hits"].as_array().cloned().unwrap_or_default();
    let away = v["elsewhere"].as_array().cloned().unwrap_or_default();
    if hits.is_empty() && away.is_empty() {
        match (v["below"].as_f64(), v["dropped"].as_u64().unwrap_or(0)) {
            (Some(b), _) => println!(
                "Nothing on file here for \"{query}\" (the nearest scored {b:.2}, under the {:.2} floor). If you work it out, keep it:  mem remember \"<claim>\"",
                v["floor"].as_f64().unwrap_or(0.0)
            ),
            (None, 0) => println!("Nothing recalled for \"{query}\". Try fewer/broader words, or add it:  mem remember \"<claim>\""),
            (None, n) => println!("Nothing CURRENT for \"{query}\" — but {n} matching belief(s) here were superseded/retracted (the answer changed over time)."),
        }
        return;
    }
    if hits.is_empty() {
        println!("Nothing on file in this scope for \"{query}\".");
    }
    if v["mode"] == "lexical" {
        eprintln!("(the server has no embeddings right now; this is a word match)");
    }
    let mut flagged = false;
    for h in &hits {
        let tags = crate::aspect_tags(&aspects_of(&h["aspects"]), false);
        let tags = if tags.is_empty() { String::new() } else { format!("  {tags}") };
        let branch = h["branch"]["name"].as_str().map(|b| format!("  ⎇ {b}")).unwrap_or_default();
        let flags: Vec<&str> = h["flags"].as_array().map(|a| a.iter().filter_map(|f| f["branch"].as_str()).collect()).unwrap_or_default();
        let flag = if flags.is_empty() { String::new() } else { format!("  ⚑ changed on {}", flags.join(", ")) };
        flagged |= !flags.is_empty();
        let rivals: Vec<String> = h["contested_by"].as_array().into_iter().flatten().filter_map(Value::as_str).map(|x| format!("[{x}]")).collect();
        let warn = if rivals.is_empty() { String::new() } else { format!("  ⚠ contested by {}", rivals.join(", ")) };
        let dups = h["dups"].as_u64().filter(|n| *n > 0).map(|n| format!("  (+{n} same)")).unwrap_or_default();
        let (slug, claim) = (h["slug"].as_str().unwrap_or("?"), h["claim"].as_str().unwrap_or(""));
        match h["score"].as_f64() {
            Some(s) => println!("• ({s:.2}) [{slug}] {claim}{tags}{branch}{dups}{flag}{warn}"),
            None => println!("• [{slug}] {claim}{tags}{branch}{dups}{flag}{warn}"),
        }
    }
    if !away.is_empty() {
        println!("\nFrom scopes not active here (closer than anything in scope):");
        for h in &away {
            println!(
                "• ({:.2}) [{}] {}  ⌖ {}",
                h["score"].as_f64().unwrap_or(0.0),
                h["slug"].as_str().unwrap_or("?"),
                h["claim"].as_str().unwrap_or(""),
                h["scope"].as_str().unwrap_or("?")
            );
        }
    }
    println!("\ndrill into linked context: mem expand <slug>");
    for say in crate::settle::under(&v, false) {
        println!("{say}");
    }
    if flagged {
        println!("⚑ = changed on another branch; it still holds here until that branch merges.");
    }
    // Remember this recall for `mem rate`, and ask for a rating on 1 in N where an agent reads.
    let id = v["recall"].as_str().unwrap_or("").to_string();
    let mut st = load_state();
    let sess = analytics::session();
    let n = st["sessions"][&sess]["recalls"].as_u64().unwrap_or(0) + 1;
    st["sessions"][&sess] = json!({ "recalls": n, "last": id, "hits": hits.len() + away.len() });
    save_state(&st);
    let agent = !sess.is_empty() || std::env::var("CLAUDECODE").is_ok();
    let every = analytics::rate_every() as u64;
    if agent && every > 0 && (n - 1).is_multiple_of(every) && !id.is_empty() {
        println!("{}", analytics::rate_prompt(&id));
    }
}

fn expand(base: &str, reference: &str) {
    let v = ok_or_exit(call(base, "GET", &format!("beliefs/{}", enc(reference)), None));
    println!("[{}] {}", v["slug"].as_str().unwrap_or("?"), v["claim"].as_str().unwrap_or(""));
    println!("  {}", v["why"].as_str().unwrap_or(""));
    println!("  {}", v["saved_by"].as_str().unwrap_or("").replace('\n', "\n  "));
    if let Some(b) = v["body"].as_str().filter(|b| !b.trim().is_empty()) {
        println!("\n{}\n", b.trim());
    }
    let edges = v["edges"].as_array().cloned().unwrap_or_default();
    if edges.is_empty() {
        println!("  (no edges)");
    }
    for e in &edges {
        let arrow = if e["dir"] == "in" { "←" } else { "→" };
        let o = &e["other"];
        let dead = if e["edge_current"] == false { "  (edge withdrawn)" } else { "" };
        let status = if o["status"] == "defeated" { " [defeated]" } else { "" };
        println!("  {arrow} {} [{}]{status} {}{dead}", e["kind"].as_str().unwrap_or("?"), o["slug"].as_str().unwrap_or("?"), o["claim"].as_str().unwrap_or(""));
    }
    for say in crate::settle::under(&v, false) {
        println!("{say}");
    }
}

fn ask(base: &str, question: &str, limit: usize, world: Option<&str>) {
    let question = question.trim();
    if question.is_empty() {
        eprintln!("ask needs a question");
        std::process::exit(2);
    }
    let w = world.map(|w| format!("&world={}", enc(w))).unwrap_or_default();
    let v = ok_or_exit(call(base, "GET", &format!("ask?q={}&limit={limit}{w}", enc(question)), None));
    if let Some(n) = v["note"].as_str() {
        println!("{n}");
        return;
    }
    if let Some(w) = v["world"]["name"].as_str() {
        println!("world {w} — {}\n", v["world"]["assumption"].as_str().unwrap_or(""));
    }
    let strs = |k: &str| -> Vec<String> { v[k].as_array().map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect()).unwrap_or_default() };
    match v["answer"].as_str() {
        Some(a) => {
            println!("{a}\n");
            let cited = strs("cited");
            if !cited.is_empty() {
                println!("cited: {}", cited.iter().map(|s| format!("[{s}]")).collect::<Vec<_>>().join(" "));
            }
            for c in strs("conflicts") {
                println!("⚠ conflict: {c}");
            }
            if let Some(g) = v["gaps"].as_str().filter(|g| !g.is_empty()) {
                println!("gaps: {g}");
            }
        }
        None => {
            eprintln!("(synthesis unavailable on the server: {}; showing the grounded beliefs)", v["error"].as_str().unwrap_or("?"));
            for h in v["hits"].as_array().into_iter().flatten() {
                println!("• [{}] {}", h["slug"].as_str().unwrap_or("?"), h["claim"].as_str().unwrap_or(""));
            }
        }
    }
    for c in v["edge_conflicts"].as_array().into_iter().flatten() {
        println!("⚠ conflict (live attack): [{}] vs [{}] — both current, surfaced not resolved", c[0].as_str().unwrap_or("?"), c[1].as_str().unwrap_or("?"));
    }
    for say in crate::settle::under(&v, false) {
        println!("{say}");
    }
}

fn rate(base: &str, items: &[String], verdict: Option<&str>, note: &str) {
    let mut items = items.to_vec();
    let st = load_state();
    let sess = analytics::session();
    let id = if items.first().is_some_and(|s| s.len() == 7 && s.starts_with('r')) {
        items.remove(0)
    } else {
        match st["sessions"][&sess]["last"].as_str() {
            Some(r) => r.to_string(),
            None => {
                eprintln!("no recall to rate in this session; name one:  mem rate rXXXXXX 1:used …");
                std::process::exit(2);
            }
        }
    };
    let n = if st["sessions"][&sess]["last"] == id.as_str() { st["sessions"][&sess]["hits"].as_u64().unwrap_or(0) } else { 0 };
    let mut labels: Vec<Value> = Vec::new();
    let mut star = None;
    for it in &items {
        let Some((rank, label)) = it.split_once(':') else {
            eprintln!("a label looks like 1:used or *:stale");
            std::process::exit(2);
        };
        if rank == "*" {
            star = Some(label.to_string());
        } else {
            let Ok(r) = rank.parse::<u64>() else {
                eprintln!("a label looks like 1:used or *:stale");
                std::process::exit(2);
            };
            labels.push(json!({ "rank": r, "label": label }));
        }
    }
    if let Some(l) = star {
        if n == 0 {
            eprintln!("`*:` needs the recall's hit count, which this client only knows for its last recall; name the ranks");
            std::process::exit(2);
        }
        for r in 1..=n {
            if !labels.iter().any(|x| x["rank"] == r) {
                labels.push(json!({ "rank": r, "label": l }));
            }
        }
    }
    let mut body = json!({ "recall": id, "labels": labels });
    if let Some(vd) = verdict {
        body["verdict"] = json!(vd);
    }
    if !note.is_empty() {
        body["note"] = json!(note);
    }
    let v = ok_or_exit(call(base, "POST", "rate", Some(&body)));
    println!("rated {id}: {} label(s){}", v["labels"].as_u64().unwrap_or(0), v["verdict"].as_str().map(|x| format!(", {x}")).unwrap_or_default());
    if let Some(more) = crate::settle::put_right(v["settle"].as_array().map_or(&[], Vec::as_slice), false) {
        println!("{more}");
    }
}

fn worlds(base: &str) {
    let v = ok_or_exit(call(base, "GET", "worlds", None));
    let list = v["worlds"].as_array().cloned().unwrap_or_default();
    if list.is_empty() {
        println!("The hosted store has no worlds.json: only the default world exists.");
        return;
    }
    println!("worlds ({base}):");
    for w in &list {
        let tag = if w["default"] == true { " (default)" } else { "" };
        println!("\n• {}{tag} — {}", w["name"].as_str().unwrap_or("?"), w["assumption"].as_str().unwrap_or(""));
        let flips: Vec<String> = w["flips"].as_array().into_iter().flatten().map(|f| format!("{} {}", f["slug"].as_str().unwrap_or("?"), if f["here"] == "current" { "DEFEAT→live" } else { "live→DEFEAT" })).collect();
        print!("    {}/{} beliefs live", w["live"], w["total"]);
        if !flips.is_empty() {
            print!(" · flips: {}", flips.join(", "));
        }
        println!();
    }
}

/// The hooks' fast recall, done by the server (`GET /api/quick`): the same hits and scores a
/// local hook would compute. Any failure is silent and empty: a hook must never get in the way.
pub fn quick_recall(base: &str, query: &str, kinds: &[&str], limit: usize) -> (Vec<crate::hooks::Hit>, Option<memory_embed::Tuning>) {
    let path = format!("quick?q={}&kinds={}&limit={limit}", enc(query), enc(&kinds.join(",")));
    let Some((200, v)) = try_call(base, "GET", &path, None, 4) else { return (Vec::new(), None) };
    let hits = v["hits"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|h| {
            let st = |k: &str| h[k].as_str().unwrap_or("").to_string();
            (st("id"), st("slug"), st("claim"), st("kind"), h["score"].as_f64().unwrap_or(0.0) as f32)
        })
        .collect();
    // The scores are from the server's model, whatever this machine uses.
    let tuning = memory_embed::Tuning::of(v["embedder"].as_str().unwrap_or(""));
    (hits, (v["semantic"] == true).then_some(tuning))
}
