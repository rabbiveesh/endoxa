//! `mem serve` — the memory viewer: a small HTTP API over the store, plus the bundled web UI
//! (the `endoxa-ui` crate).
//!
//! The same binary serves a laptop's store and a hosted one, so the browser (and later the thin
//! `mem` client) talks to one API wherever the store lives. Reads are frontier-relative exactly
//! like the CLI's; writes go through `remember_core`, the prejudge included, as a human author.
//!
//! Deliberately dependency-free: std's TcpListener, one thread per connection, HTTP/1.1 with
//! `Connection: close`. It binds to 127.0.0.1 by default; binding anywhere else needs
//! `MEM_SERVE_TOKEN`, sent as `Authorization: Bearer <token>` (or once as `/?token=`, which sets
//! a cookie for the browser).

use crate::{analytics, context, Author, RecallMiss, RecallOut, RememberErr, RememberReq};
use memory_core::{Aspects, Belief, EdgeKind, Graph};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const RECENT_RECALLS: usize = 50;

struct Server {
    token: Option<String>,
    ui_dir: Option<PathBuf>,
    author: String,
}

pub fn cmd_serve(host: String, port: u16, open: bool) {
    let token = std::env::var("MEM_SERVE_TOKEN").ok().filter(|t| !t.is_empty());
    let loopback = matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1");
    if !loopback && token.is_none() {
        eprintln!("refusing to serve on {host} without MEM_SERVE_TOKEN: anyone who can reach it could read and write your memory.");
        eprintln!("Set MEM_SERVE_TOKEN=<a long random string>, or serve on 127.0.0.1 (the default).");
        std::process::exit(2);
    }
    let listener = match TcpListener::bind((host.as_str(), port)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("can't listen on {host}:{port}: {e}  (another `mem serve`? try --port)");
            std::process::exit(1);
        }
    };
    let ui_dir = std::env::var("MEM_UI_DIR").ok().map(PathBuf::from);
    let server = Arc::new(Server { token, ui_dir, author: human_id() });
    let url = format!("http://{}:{port}/", if loopback { "127.0.0.1" } else { host.as_str() });
    let mut ev = analytics::Event::start("serve");
    ev.set("loopback", loopback);
    ev.set("ui", if server.ui_dir.is_some() { "dir" } else if endoxa_ui::built() { "embedded" } else { "missing" });
    ev.finish();
    println!("mem viewer on {url}  (store: {})", crate::store_dir().display());
    if server.ui_dir.is_none() && !endoxa_ui::built() {
        println!("note: this binary was built without the UI (no Node at build time). The API works;");
        println!("      for the pages, run `npm ci` in crates/endoxa-ui/ui and rebuild, or set MEM_UI_DIR=<built dist>.");
    }
    if server.token.is_some() {
        println!("auth: bearer token required (open {url}?token=… once in a browser)");
    }
    println!("writes from the viewer are authored as human:{}  (set MEM_AUTHOR to change)", server.author);
    println!("stop with Ctrl-C");
    if open {
        let _ = std::process::Command::new(if cfg!(target_os = "macos") { "open" } else { "xdg-open" }).arg(&url).spawn();
    }
    for stream in listener.incoming().flatten() {
        let s = Arc::clone(&server);
        std::thread::spawn(move || {
            let _ = handle(&s, stream);
        });
    }
}

/// Who a viewer write is attributed to: MEM_AUTHOR, else git's user.name, else $USER.
fn human_id() -> String {
    let raw = std::env::var("MEM_AUTHOR")
        .ok()
        .or_else(|| crate::git(&["config", "user.name"]))
        .or_else(|| std::env::var("USER").ok())
        .unwrap_or_else(|| "someone".into());
    let id: String = raw
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '.' { c } else { '-' })
        .collect();
    let id = id.trim_matches('-').to_string();
    if id.is_empty() { "someone".into() } else { id }
}

// --- HTTP plumbing ------------------------------------------------------------------------

struct Req {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

struct Resp {
    status: u16,
    ctype: &'static str,
    body: Vec<u8>,
    extra: Vec<(String, String)>,
}

impl Resp {
    fn json(status: u16, v: Value) -> Resp {
        Resp { status, ctype: "application/json; charset=utf-8", body: v.to_string().into_bytes(), extra: vec![] }
    }
    fn err(status: u16, msg: &str) -> Resp {
        Resp::json(status, json!({ "error": msg }))
    }
}

fn handle(s: &Server, stream: TcpStream) -> std::io::Result<()> {
    stream.set_read_timeout(Some(std::time::Duration::from_secs(30)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else { return Ok(()) };
    let mut headers = HashMap::new();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h)? == 0 || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.insert(k.trim().to_lowercase(), v.trim().to_string());
        }
    }
    let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    if len > 1 << 20 {
        return write_resp(stream, Resp::err(413, "request too large"));
    }
    let mut body = vec![0; len];
    reader.read_exact(&mut body)?;
    let (path, qs) = target.split_once('?').unwrap_or((target, ""));
    let req = Req { method: method.to_string(), path: percent_decode(path), query: parse_query(qs), headers, body };
    let resp = route(s, &req);
    write_resp(stream, resp)
}

fn write_resp(mut stream: TcpStream, r: Resp) -> std::io::Result<()> {
    let reason = match r.status {
        200 => "OK",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        _ => "Error",
    };
    let mut head = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n",
        r.status,
        r.ctype,
        r.body.len()
    );
    for (k, v) in &r.extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(&r.body)?;
    stream.flush()
}

fn parse_query(qs: &str) -> HashMap<String, String> {
    qs.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (percent_decode(k), percent_decode(&v.replace('+', " ")))
        })
        .collect()
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 3 <= b.len() {
            if let Some(v) = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn authorized(s: &Server, r: &Req) -> bool {
    let Some(t) = &s.token else { return true };
    let bearer = r.headers.get("authorization").and_then(|v| v.strip_prefix("Bearer ")).map(str::trim);
    let cookie = r.headers.get("cookie").and_then(|c| {
        c.split(';').filter_map(|kv| kv.trim().split_once('=')).find(|(k, _)| *k == "mem_token").map(|(_, v)| v)
    });
    let given = bearer.or(cookie).unwrap_or("");
    // constant-time compare
    given.len() == t.len() && given.bytes().zip(t.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

fn route(s: &Server, r: &Req) -> Resp {
    // A one-time token in the URL becomes an HttpOnly cookie, then the URL is cleaned.
    if let (Some(t), Some(given)) = (&s.token, r.query.get("token")) {
        if given == t {
            return Resp {
                status: 302,
                ctype: "text/plain",
                body: vec![],
                extra: vec![
                    ("Set-Cookie".into(), format!("mem_token={t}; HttpOnly; SameSite=Strict; Path=/")),
                    ("Location".into(), r.path.clone()),
                ],
            };
        }
    }
    if !authorized(s, r) {
        return Resp::err(401, "a token is required: open /?token=… once, or send Authorization: Bearer");
    }
    if let Some(api) = r.path.strip_prefix("/api/") {
        // Writes must come from our own page: browsers send Origin on cross-site POSTs.
        if r.method == "POST" {
            if let Some(origin) = r.headers.get("origin") {
                let host = r.headers.get("host").map(String::as_str).unwrap_or("");
                if !origin.ends_with(&format!("//{host}")) {
                    return Resp::err(401, "cross-origin write refused");
                }
            }
        }
        return match (r.method.as_str(), api) {
            ("GET", "context") => api_context(s),
            ("GET", "beliefs") => api_beliefs(r),
            ("GET", p) if p.starts_with("beliefs/") => api_belief(r, &p["beliefs/".len()..]),
            ("GET", "recall") => api_recall(r),
            ("GET", "recalls") => api_recalls(),
            ("POST", "remember") => api_remember(s, r),
            ("POST", "rate") => api_rate(r),
            ("GET" | "POST", _) => Resp::err(404, "no such endpoint"),
            _ => Resp::err(405, "method not allowed"),
        };
    }
    if r.method != "GET" {
        return Resp::err(405, "method not allowed");
    }
    static_file(s, &r.path)
}

fn static_file(s: &Server, path: &str) -> Resp {
    let rel = path.trim_start_matches('/');
    let rel = if rel.is_empty() { "index.html" } else { rel };
    if rel.split('/').any(|seg| seg == "..") {
        return Resp::err(404, "not found");
    }
    let ctype = mime(rel);
    if let Some(dir) = &s.ui_dir {
        let file = dir.join(rel);
        return match std::fs::read(&file) {
            Ok(b) => Resp { status: 200, ctype, body: b, extra: vec![] },
            Err(_) => match std::fs::read(dir.join("index.html")) {
                Ok(b) => Resp { status: 200, ctype: "text/html; charset=utf-8", body: b, extra: vec![] },
                Err(_) => Resp::err(404, "not found"),
            },
        };
    }
    match endoxa_ui::get(rel).or_else(|| (!rel.contains('.')).then(|| endoxa_ui::get("index.html")).flatten()) {
        Some(b) => Resp { status: 200, ctype: if rel.contains('.') { ctype } else { "text/html; charset=utf-8" }, body: b.to_vec(), extra: vec![] },
        None => Resp::err(404, "not found"),
    }
}

fn mime(p: &str) -> &'static str {
    match p.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "json" => "application/json",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

// --- reads --------------------------------------------------------------------------------

/// The security context of a read: `?aud=team` lowers the configured one, never raises it.
fn clearance(r: &Req) -> Option<u8> {
    r.query.get("aud").map(|a| Aspects::audience_rank(a))
}

/// The beliefs a read sees, resolved: the scoped view of this place (other branches softly), or
/// the whole store (`reach=all`, the default outside a repo — a hosted store has no "here").
struct Lens {
    g: Graph,
    view: context::View,
    defeated: HashSet<String>,
    scopes: Vec<String>,
    all: bool,
}

fn lens(r: &Req) -> Result<Lens, Resp> {
    let dir = crate::store_dir();
    let g = Graph::load_dir(&dir).map_err(|_| Resp::err(404, "no store yet"))?;
    let ctx = context::Context::detect();
    let all = match r.query.get("reach").map(String::as_str) {
        Some("all") => true,
        Some("here") => false,
        _ => ctx.repo.is_none(),
    };
    let scopes = ctx.tags();
    let view = if all {
        let mut v = context::View { graph: Graph::from_beliefs(g.iter().cloned().collect()), off_branch: HashMap::new(), contests: HashMap::new() };
        v.graph = crate::audience_filter(v.graph, clearance(r));
        v
    } else {
        crate::scoped_view_at(&g, &scopes, context::Reach::Soft, clearance(r))
    };
    let defeated = view.graph.defeated();
    Ok(Lens { g, view, defeated, scopes, all })
}

/// One edge, reified (its own edge-belief) or inline (in the source's frontmatter, as the corpora
/// write them). `id` is the edge-belief's id for a reified edge.
struct E<'a> {
    id: Option<&'a str>,
    kind: EdgeKind,
    subject: &'a str,
    object: &'a str,
    author: &'a str,
}

fn edges<'a>(l: &'a Lens) -> Vec<E<'a>> {
    let mut out: Vec<E> = l
        .view
        .graph
        .relations()
        .map(|(e, rel)| E { id: Some(e.id.as_str()), kind: rel.kind.clone(), subject: rel.subject.as_str(), object: rel.object.as_str(), author: e.author_id.as_str() })
        .collect();
    for b in l.view.graph.content() {
        for e in &b.edges {
            out.push(E { id: None, kind: e.kind.clone(), subject: b.id.as_str(), object: e.target.as_str(), author: b.author_id.as_str() });
        }
    }
    out
}

impl E<'_> {
    /// The edge itself is on the frontier (an inline edge lives as long as its source does).
    fn live(&self, l: &Lens) -> bool {
        self.id.map(|i| !l.defeated.contains(i)).unwrap_or(true)
    }
}

fn aspects_json(a: &Aspects) -> Value {
    json!({
        "kind": a.kind, "grounding": a.grounding, "force": a.force, "temporality": a.temporality,
        "generality": a.generality, "audience": a.audience(), "context": a.context, "until": a.until,
        "as_of": a.as_of, "negative": a.negative, "tagged_by": a.tagged_by,
    })
}

fn slug_of(l: &Lens, id: &str) -> String {
    l.view.graph.by_id(id).or_else(|| l.g.by_id(id)).map(|b| b.slug.clone()).unwrap_or_else(|| id.to_string())
}

/// Live attacks on a current belief (an `attacks` edge whose source and edge are both current).
fn attackers(l: &Lens, id: &str) -> Vec<String> {
    let all = edges(l);
    let verdict_on = |x: &str| all.iter().any(|e| e.object == x && e.kind == EdgeKind::Adjudicates && e.live(l) && !l.defeated.contains(e.subject));
    all.iter()
        .filter(|e| e.object == id && e.subject != id && e.kind == EdgeKind::Attacks && e.live(l) && !l.defeated.contains(e.subject))
        .filter(|_| !verdict_on(id)) // an attack with a standing verdict is settled, not contested
        .map(|e| e.subject.to_string())
        .collect()
}

fn row(l: &Lens, b: &Belief, branch_info: &HashMap<String, (f32, &'static str)>) -> Value {
    let defeated = l.defeated.contains(&b.id);
    let branch = l.view.off_branch.get(&b.id).map(|br| {
        let (w, label) = branch_info.get(br).cloned().unwrap_or((1.0, "unknown"));
        json!({ "name": br, "weight": w, "status": label })
    });
    let flags: Vec<Value> = l
        .view
        .contests
        .get(&b.id)
        .map(|cs| cs.iter().map(|c| json!({ "branch": c.branch, "by": c.by, "by_slug": slug_of(l, &c.by), "kind": c.kind.as_str() })).collect())
        .unwrap_or_default();
    let attacked = !defeated && !attackers(l, &b.id).is_empty();
    json!({
        "id": b.id, "slug": b.slug, "claim": b.claim,
        "scope": crate::belief_scope(b), "also_in": b.also_in,
        "status": if defeated { "defeated" } else if attacked { "contested" } else { "current" },
        "branch": branch, "flags": flags,
        "aspects": aspects_json(&b.aspects),
        "author": { "kind": b.author_kind, "id": b.author_id },
        "txn_time": b.txn_time,
    })
}

fn branch_info_for(l: &Lens) -> HashMap<String, (f32, &'static str)> {
    if l.view.off_branch.is_empty() {
        HashMap::new()
    } else {
        crate::promote::branch_weights(&crate::store_dir(), l.view.off_branch.values())
    }
}

fn api_context(s: &Server) -> Resp {
    let ctx = context::Context::detect();
    let dir = crate::store_dir();
    let mut tags: Vec<Value> = vec![json!({ "tag": "global", "source": "always" })];
    tags.extend(ctx.machine.iter().map(|m| json!({ "tag": format!("machine:{m}"), "source": "hostname" })));
    tags.extend(ctx.toolchains.iter().map(|t| json!({ "tag": format!("toolchain:{t}"), "source": "marker file" })));
    tags.extend(ctx.products.iter().map(|p| json!({ "tag": format!("product:{p}"), "source": "mem scope join" })));
    if let Some(r) = &ctx.repo {
        tags.push(json!({ "tag": format!("repo:{r}"), "source": format!("git, {}", ctx.branch.clone().unwrap_or_else(|| "default branch".into())) }));
    }
    // Other branches that have beliefs, with their merge-status weight.
    let branches: Vec<Value> = match Graph::load_dir(&dir) {
        Ok(g) if ctx.repo.is_some() => {
            let v = crate::scoped_view(&g, &ctx.tags(), context::Reach::Soft);
            let names: HashSet<&String> = v.off_branch.values().collect();
            let info = crate::promote::branch_weights(&dir, names.iter().copied());
            let mut out: Vec<Value> = names
                .iter()
                .map(|n| {
                    let (w, label) = info.get(*n).cloned().unwrap_or((1.0, "unknown"));
                    json!({ "name": n, "weight": w, "status": label, "count": v.off_branch.values().filter(|b| b == n).count() })
                })
                .collect();
            out.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
            out
        }
        _ => vec![],
    };
    let settings = crate::load_settings();
    Resp::json(
        200,
        json!({
            "repo": ctx.repo, "branch": ctx.branch, "home": ctx.write_home(),
            "store": dir.display().to_string(), "tags": tags, "branches": branches,
            "audience": settings.recall.audience, "author": format!("human:{}", s.author),
            "prejudge": settings.remember.prejudge, "hosted": ctx.repo.is_none(),
            "version": env!("CARGO_PKG_VERSION"),
        }),
    )
}

fn api_beliefs(r: &Req) -> Resp {
    let l = match lens(r) {
        Ok(l) => l,
        Err(e) => return e,
    };
    let info = branch_info_for(&l);
    let mut rows: Vec<(String, Value)> = l.view.graph.content().map(|b| (b.txn_time.clone(), row(&l, b, &info))).collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    let total_content = if l.all { l.g.content().count() } else { crate::scoped_view(&l.g, &l.scopes, context::Reach::Soft).graph.content().count() };
    let mut ev = analytics::Event::start("view");
    ev.set("what", "list");
    ev.set("n", rows.len());
    ev.set("reach", if l.all { "all" } else { "here" });
    Resp::json(200, json!({ "beliefs": rows.into_iter().map(|(_, v)| v).collect::<Vec<_>>(), "hidden": total_content.saturating_sub(l.view.graph.content().count()), "reach": if l.all { "all" } else { "here" } }))
}

fn api_belief(r: &Req, reference: &str) -> Resp {
    let l = match lens(r) {
        Ok(l) => l,
        Err(e) => return e,
    };
    let Some(id) = l.view.graph.resolve_ref(reference) else { return Resp::err(404, "no such belief here") };
    let Some(b) = l.view.graph.by_id(&id).filter(|b| b.relation.is_none()) else { return Resp::err(404, "no such belief here") };
    let info = branch_info_for(&l);
    let mut out = row(&l, b, &info);
    // Every edge touching it, current or not, with the other end resolved.
    let mut list: Vec<Value> = Vec::new();
    for e in edges(&l) {
        let (dir, other) = if e.subject == id && e.object != id {
            ("out", e.object)
        } else if e.object == id && e.subject != id {
            ("in", e.subject)
        } else if e.subject == id {
            ("self", e.object)
        } else {
            continue;
        };
        let ob = l.view.graph.by_id(other);
        list.push(json!({
            "dir": dir, "kind": e.kind.as_str(),
            "edge_current": e.live(&l), "inline": e.id.is_none(),
            "author": e.author, "durable": !crate::is_regenerable_edge(e.author),
            "branch": e.id.and_then(|i| l.view.off_branch.get(i)),
            "other": ob.map(|o| json!({ "id": o.id, "slug": o.slug, "claim": o.claim,
                "status": if l.defeated.contains(&o.id) { "defeated" } else { "current" },
                "branch": l.view.off_branch.get(&o.id), "kind": o.aspects.kind })),
        }));
    }
    out["edges"] = Value::Array(list);
    out["body"] = json!(b.body);
    out["valid_from"] = json!(b.valid_from);
    out["valid_until"] = json!(b.valid_until);
    out["why"] = json!(why(&l, b));
    let mut ev = analytics::Event::start("view");
    ev.set("what", "detail");
    ev.set("id", id.clone());
    ev.set("neighbors", out["edges"].as_array().map(|a| a.len()).unwrap_or(0));
    Resp::json(200, out)
}

/// Why it's current or defeated, in a sentence.
fn why(l: &Lens, b: &Belief) -> String {
    let defeaters: Vec<(EdgeKind, String)> = edges(l)
        .into_iter()
        .filter(|e| e.object == b.id && e.kind.is_defeating() && e.live(l))
        .map(|e| (e.kind.clone(), e.subject.to_string()))
        .collect();
    if l.defeated.contains(&b.id) {
        let live: Vec<String> = defeaters
            .iter()
            .filter(|(k, s)| *k == EdgeKind::Supersedes || !l.defeated.contains(s))
            .map(|(k, s)| match k {
                EdgeKind::Supersedes => format!("superseded by {}", slug_of(l, s)),
                EdgeKind::Retracts if *s == b.id => "retracted (forgotten)".to_string(),
                k => format!("{} by {}", past(k), slug_of(l, s)),
            })
            .collect();
        if live.is_empty() {
            return "Defeated on this frontier.".into();
        }
        return format!("Defeated: {}. It stays on disk, so `mem relive` can still show it.", live.join("; "));
    }
    let mut parts = Vec::new();
    if let Some(cs) = l.view.contests.get(&b.id) {
        for c in cs {
            parts.push(format!("Changed on ⎇ {} by {}; it holds here until that branch merges.", c.branch, slug_of(l, &c.by)));
        }
    }
    let att = attackers(l, &b.id);
    if !att.is_empty() {
        parts.push(format!("Contested: attacked by {} with no verdict yet.", att.iter().map(|a| slug_of(l, a)).collect::<Vec<_>>().join(", ")));
    }
    let beaten: Vec<String> = defeaters.iter().filter(|(_, s)| l.defeated.contains(s)).map(|(_, s)| slug_of(l, s)).collect();
    if !beaten.is_empty() {
        parts.push(format!("Reinstated: the verdict against it ({}) was itself defeated.", beaten.join(", ")));
    }
    if let Some(br) = l.view.off_branch.get(&b.id) {
        parts.push(format!("Written on ⎇ {br}; it counts at that branch's weight here."));
    }
    if parts.is_empty() {
        "Current: nothing defeats it.".into()
    } else {
        format!("Current. {}", parts.join(" "))
    }
}

fn past(k: &EdgeKind) -> String {
    match k {
        EdgeKind::Adjudicates => "adjudicated".into(),
        EdgeKind::Retracts => "retracted".into(),
        k => format!("{} (edge)", k.as_str()),
    }
}

fn api_recall(r: &Req) -> Resp {
    let q = r.query.get("q").map(|s| s.trim().to_string()).unwrap_or_default();
    if q.is_empty() {
        return Resp::err(400, "recall needs ?q=");
    }
    let limit = r.query.get("limit").and_then(|v| v.parse().ok()).unwrap_or(8usize).min(50);
    let mut ev = analytics::Event::start("recall");
    ev.text("query", &q);
    ev.set("words", q.split_whitespace().count());
    ev.set("via", "viewer");
    ev.set("hits", Vec::<String>::new());
    let dir = crate::store_dir();
    let ctx = context::Context::detect();
    let scopes = ctx.tags();
    let out = match crate::recall_core(&dir, scopes, &q, limit, clearance(r)) {
        Ok(o) => o,
        Err(RecallMiss::NoStore) => return Resp::err(404, "no store yet"),
        Err(RecallMiss::NoScope) => return Resp::json(200, json!({ "hits": [], "dropped": 0, "mode": "semantic", "note": "nothing in scope here" })),
        Err(RecallMiss::NoHits { dropped, lexical }) => {
            ev.set("mode", if lexical { "lexical" } else { "semantic" });
            ev.set("dropped", dropped);
            let id = note(&mut ev, &q, &[]);
            return Resp::json(200, json!({ "recall": id, "hits": [], "dropped": dropped, "mode": if lexical { "lexical" } else { "semantic" } }));
        }
    };
    let RecallOut { sg, defeated, off_branch, contests, branch_info, absorbed, hits, lexical, dropped, .. } = out;
    ev.set("mode", if lexical { "lexical" } else { "semantic" });
    ev.set("dropped", dropped);
    let rows: Vec<Value> = hits
        .iter()
        .enumerate()
        .map(|(i, (id, slug, claim, score))| {
            let b = sg.by_id(id);
            let br = off_branch.get(id.as_str()).map(|n| {
                let (w, label) = branch_info.get(n).cloned().unwrap_or((1.0, "unknown"));
                json!({ "name": n, "weight": w, "status": label })
            });
            let flags: Vec<Value> = contests
                .get(id.as_str())
                .map(|cs| cs.iter().map(|c| json!({ "branch": c.branch, "by_slug": sg.by_id(&c.by).map(|x| x.slug.clone()).unwrap_or_else(|| c.by.clone()), "kind": c.kind.as_str() })).collect())
                .unwrap_or_default();
            let nb: Vec<Value> = sg
                .adjacency(&defeated)
                .get(id)
                .map(|rels| {
                    rels.iter()
                        .filter(|r| r.subject != r.object)
                        .map(|r| {
                            let (dir, other) = if &r.subject == id { ("out", &r.object) } else { ("in", &r.subject) };
                            json!({ "dir": dir, "kind": r.kind.as_str(), "slug": sg.by_id(other).map(|o| o.slug.clone()).unwrap_or_else(|| other.clone()) })
                        })
                        .collect()
                })
                .unwrap_or_default();
            json!({
                "rank": i + 1, "id": id, "slug": slug, "claim": claim, "score": score,
                "scope": b.map(|b| crate::belief_scope(b).to_string()),
                "aspects": b.map(|b| aspects_json(&b.aspects)), "branch": br, "flags": flags,
                "dups": absorbed.get(id).copied().unwrap_or(0), "neighbors": nb,
            })
        })
        .collect();
    let ids: Vec<String> = hits.iter().map(|h| h.0.clone()).collect();
    if let Some(Some(top)) = hits.first().map(|h| h.3) {
        ev.set("top", (top * 1000.0).round() / 1000.0);
    }
    let id = note(&mut ev, &q, &ids);
    Resp::json(200, json!({ "recall": id, "hits": rows, "dropped": dropped, "mode": if lexical { "lexical" } else { "semantic" } }))
}

/// Records the recall like the CLI does (rateable later) and returns its id.
fn note(ev: &mut analytics::Event, q: &str, ids: &[String]) -> String {
    let _ = analytics::note_recall(ev, q, ids);
    let id = ev.get_str("recall").unwrap_or_default();
    remember_recent(&crate::store_dir(), &id, q, ids, "viewer");
    id
}

// --- recent recalls (a bounded sidecar the viewer lists; derived, disposable) ----------------

fn recent_path(dir: &Path) -> PathBuf {
    dir.join(".recent-recalls.json")
}

/// Keep the last few recalls (from the CLI, hooks and the viewer) for the viewer's list. It lives
/// in the store beside the memories it points at, never in the analytics log.
pub fn remember_recent(dir: &Path, id: &str, query: &str, hits: &[String], via: &str) {
    if id.is_empty() {
        return;
    }
    let mut list: Vec<Value> = std::fs::read_to_string(recent_path(dir)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    list.push(json!({ "id": id, "at": crate::iso_now(), "query": query, "hits": hits, "via": via, "session": analytics::session() }));
    if list.len() > RECENT_RECALLS {
        let extra = list.len() - RECENT_RECALLS;
        list.drain(..extra);
    }
    let tmp = recent_path(dir).with_extension("json.tmp");
    if std::fs::write(&tmp, Value::Array(list).to_string()).is_ok() {
        let _ = std::fs::rename(tmp, recent_path(dir));
    }
}

fn api_recalls() -> Resp {
    let dir = crate::store_dir();
    let mut list: Vec<Value> = std::fs::read_to_string(recent_path(&dir)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    list.reverse();
    Resp::json(200, json!({ "recalls": list }))
}

// --- writes -------------------------------------------------------------------------------

fn api_remember(s: &Server, r: &Req) -> Resp {
    let Ok(v) = serde_json::from_slice::<Value>(&r.body) else { return Resp::err(400, "send a JSON body") };
    let str_of = |k: &str| v.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    let Some(claim) = str_of("claim") else { return Resp::err(400, "a memory needs a claim") };
    let mut aspects = Aspects::default();
    for key in ["kind", "grounding", "force", "temporality", "generality", "audience", "context", "until", "as_of"] {
        if let Some(val) = str_of(key) {
            if let Err(e) = aspects.set(key, &val) {
                return Resp::err(400, &e);
            }
        }
    }
    if v.get("negative").and_then(Value::as_bool).unwrap_or(false) {
        aspects.negative = true;
    }
    let link = match (str_of("rel"), str_of("about")) {
        (Some(rel), Some(about)) if rel != "none" => Some((EdgeKind::parse(&rel), about)),
        _ => None,
    };
    let view = str_of("view").unwrap_or_else(|| "library".into());
    let session = match str_of("about") {
        Some(a) => format!("{view} of {a}"),
        None => view.clone(),
    };
    let req = RememberReq {
        claim,
        supersedes: None,
        global: false,
        scope_flags: str_of("scope").into_iter().collect(),
        refs: vec![],
        body: str_of("body").unwrap_or_default(),
        aspects,
        no_prejudge: false,
        keep_bundle: v.get("keep_bundle").and_then(Value::as_bool).unwrap_or(false),
        author: Author { kind: "human".into(), id: s.author.clone(), source: "viewer".into(), session: session.replace(['\n', ':'], " ") },
        link,
    };
    let mut ev = analytics::Event::start("remember");
    ev.set("via", "viewer");
    ev.set("view", view);
    match crate::remember_core(req, &mut ev) {
        Ok(o) => Resp::json(200, json!({ "id": o.id, "slug": o.slug, "scope": o.tags, "linked": o.linked, "prejudge": o.prejudge, "note": o.note, "aspects": aspects_json(&o.aspects) })),
        Err(RememberErr::Bundle { claims, reason }) => Resp::json(422, json!({ "error": "bundle", "claims": claims, "reason": reason })),
        Err(RememberErr::Usage(e)) => {
            ev.discard();
            Resp::err(400, &e)
        }
        Err(RememberErr::Io(e)) => Resp::err(500, &e),
    }
}

fn api_rate(r: &Req) -> Resp {
    let Ok(v) = serde_json::from_slice::<Value>(&r.body) else { return Resp::err(400, "send a JSON body") };
    let Some(recall) = v.get("recall").and_then(Value::as_str) else { return Resp::err(400, "rate needs a recall id") };
    let list: Vec<Value> = std::fs::read_to_string(recent_path(&crate::store_dir())).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    let Some(hits) = list.iter().find(|x| x["id"] == recall).and_then(|x| x["hits"].as_array().cloned()) else {
        return Resp::err(404, "only recent recalls can be rated");
    };
    let verdict = v.get("verdict").and_then(Value::as_str).filter(|x| analytics::VERDICTS.contains(x));
    let mut labels = Vec::new();
    for l in v.get("labels").and_then(Value::as_array).cloned().unwrap_or_default() {
        let (Some(rank), Some(label)) = (l["rank"].as_u64(), l["label"].as_str()) else { continue };
        if !analytics::LABELS.contains(&label) || rank == 0 || rank as usize > hits.len() {
            return Resp::err(400, "a label is one of used, relevant, irrelevant, stale, wrong, on a shown rank");
        }
        labels.push(json!({ "rank": rank, "id": hits[rank as usize - 1], "label": label }));
    }
    if labels.is_empty() && verdict.is_none() {
        return Resp::err(400, "give labels and/or a verdict");
    }
    let mut ev = analytics::Event::start("rate");
    ev.set("recall", recall);
    ev.set("labels", labels.clone());
    ev.set("via", "viewer");
    if let Some(vd) = verdict {
        ev.set("verdict", vd);
    }
    Resp::json(200, json!({ "rated": recall, "labels": labels.len(), "verdict": verdict }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_queries() {
        let q = parse_query("q=why+is%20it&aud=team&x");
        assert_eq!(q["q"], "why is it");
        assert_eq!(q["aud"], "team");
        assert_eq!(q["x"], "");
        assert_eq!(percent_decode("%E2%8E%87"), "⎇");
        assert_eq!(percent_decode("100%"), "100%");
    }

    #[test]
    fn human_ids_are_tame() {
        std::env::set_var("MEM_AUTHOR", "Veesh Goldman");
        assert_eq!(human_id(), "veesh-goldman");
        std::env::set_var("MEM_AUTHOR", "  ");
        assert_eq!(human_id().is_empty(), false);
        std::env::remove_var("MEM_AUTHOR");
    }

    #[test]
    fn static_paths_never_escape() {
        let s = Server { token: None, ui_dir: Some(std::env::temp_dir()), author: "t".into() };
        assert_eq!(static_file(&s, "/../etc/passwd").status, 404);
    }

    #[test]
    fn tokens_gate_everything() {
        let s = Server { token: Some("sekrit".into()), ui_dir: None, author: "t".into() };
        let mk = |h: &[(&str, &str)]| Req {
            method: "GET".into(),
            path: "/api/context".into(),
            query: HashMap::new(),
            headers: h.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            body: vec![],
        };
        assert!(!authorized(&s, &mk(&[])));
        assert!(!authorized(&s, &mk(&[("authorization", "Bearer nope!!")])));
        assert!(authorized(&s, &mk(&[("authorization", "Bearer sekrit")])));
        assert!(authorized(&s, &mk(&[("cookie", "a=b; mem_token=sekrit")])));
    }
}
