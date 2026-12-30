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
//!
//! Set `MEM_PUBLIC_URL` and it is a hosted store: `/mcp` (`serve/mcp.rs`) takes Claude's cloud
//! sessions, and both they and the viewer sign in with Google (`serve/oauth.rs`). See docs/hosting.md.

use crate::{analytics, context, AskMiss, Author, RecallMiss, RecallOut, RememberErr};
use memory_core::{Aspects, Belief, EdgeKind, Graph};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod mcp;
mod oauth;
pub(crate) mod saves;

const RECENT_RECALLS: usize = 50;

struct Server {
    /// The world the viewer opens in (`--world`); the page can switch.
    world: Option<String>,
    token: Option<String>,
    ui_dir: Option<PathBuf>,
    author: String,
    /// Sign-in for the viewer and `/mcp`, when hosted.
    oauth: Option<oauth::OAuth>,
    traffic: Mutex<Traffic>,
}

/// The https origin a hosted store is reached at (`MEM_PUBLIC_URL`); None on a laptop.
pub fn public_url() -> Option<String> {
    std::env::var("MEM_PUBLIC_URL").ok().map(|u| u.trim().trim_end_matches('/').to_string()).filter(|u| !u.is_empty())
}

pub fn cmd_serve(host: String, port: Option<u16>, open: bool, world: Option<String>, store: Option<PathBuf>) {
    if let Some(dir) = store {
        if !dir.is_dir() {
            eprintln!("no store at {}", dir.display());
            std::process::exit(2);
        }
        // Before any thread starts: every read goes through store_dir(), which reads MEMORY_DIR.
        std::env::set_var("MEMORY_DIR", dir.canonicalize().unwrap_or(dir));
    }
    let token = std::env::var("MEM_SERVE_TOKEN").ok().filter(|t| !t.is_empty());
    let loopback = matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1");
    if !loopback && token.is_none() {
        eprintln!("refusing to serve on {host} without MEM_SERVE_TOKEN: anyone who can reach it could read and write your memory.");
        eprintln!("Set MEM_SERVE_TOKEN=<a long random string>, or serve on 127.0.0.1 (the default).");
        std::process::exit(2);
    }
    let oauth = oauth::OAuth::from_env().unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(2);
    });
    if oauth.is_some() {
        // A public URL can sit in front of a loopback bind (a tunnel, a proxy), so ask here too.
        if token.is_none() {
            eprintln!("MEM_PUBLIC_URL is set, so `mem` clients need MEM_SERVE_TOKEN=<a long random string>: they can't sign in with Google.");
            std::process::exit(2);
        }
    }
    if let Some(w) = &world {
        match crate::worlds::load(&crate::store_dir()) {
            Some(wf) if wf.get(w).is_some() => {}
            Some(wf) => {
                eprintln!("no world '{w}' — have: {}", wf.worlds.iter().map(|x| x.name.as_str()).collect::<Vec<_>>().join(", "));
                std::process::exit(2);
            }
            None => {
                eprintln!("--world {w}: this store has no worlds.json yet (create one from the viewer's Worlds panel)");
                std::process::exit(2);
            }
        }
    }
    // An explicit --port is taken or fails; the default walks up to the next free port, so a
    // second `mem serve` (another store, another world) just gets its own.
    let tries: Vec<u16> = match port {
        Some(p) => vec![p],
        None => (7316..7336).collect(),
    };
    let mut bound = None;
    for p in &tries {
        match TcpListener::bind((host.as_str(), *p)) {
            Ok(l) => {
                if *p != tries[0] {
                    eprintln!("port {} is taken (another `mem serve`?); using {p}", tries[0]);
                }
                bound = Some((l, *p));
                break;
            }
            Err(e) if tries.len() == 1 => {
                eprintln!("can't listen on {host}:{p}: {e}  (another `mem serve`? leave out --port to take the next free one)");
                std::process::exit(1);
            }
            Err(_) => {}
        }
    }
    let Some((listener, port)) = bound else {
        eprintln!("ports 7316–7335 on {host} are all taken; pick one with --port");
        std::process::exit(1);
    };
    let ui_dir = std::env::var("MEM_UI_DIR").ok().map(PathBuf::from);
    let server = Arc::new(Server { world: world.clone(), token, ui_dir, author: human_id(), oauth, traffic: Mutex::default() });
    let url = format!("http://{}:{port}/", if loopback { "127.0.0.1" } else { host.as_str() });
    let mut ev = analytics::Event::start("serve");
    ev.set("loopback", loopback);
    ev.set("ui", if server.ui_dir.is_some() { "dir" } else if endoxa_ui::built() { "embedded" } else { "missing" });
    ev.finish();
    let store = if memory_store::url().is_some() { "Postgres".to_string() } else { crate::store_dir().display().to_string() };
    println!("mem viewer on {url}  (store: {store}){}", world.as_deref().map(|w| format!("  world: {w}")).unwrap_or_default());
    if server.ui_dir.is_none() && !endoxa_ui::built() {
        println!("note: this binary was built without the UI (no Node at build time). The API works;");
        println!("      for the pages, run `npm ci` in crates/endoxa-ui/ui and rebuild, or set MEM_UI_DIR=<built dist>.");
    }
    if let Some(o) = &server.oauth {
        println!("auth: sign in with Google at {}, or send the bearer token", o.base);
    } else if server.token.is_some() {
        println!("auth: bearer token required (open {url}?token=… once in a browser)");
    }
    if let Some(o) = &server.oauth {
        println!("mcp: {}  (sign-in with Google)", o.resource());
    } else {
        println!("mcp: {url}mcp");
    }
    println!("writes from the viewer are authored as human:{}  (set MEM_AUTHOR to change)", server.author);
    println!("stop with Ctrl-C");
    if memory_embed::anthropic_federated() {
        std::thread::spawn(|| {
            let mut ev = analytics::Event::start("claude_signin");
            let r = memory_embed::anthropic_sign_in();
            ev.set("ok", r.is_ok());
            ev.finish();
            match r {
                Ok(()) => println!("claude: signed in as this Fly machine"),
                Err(e) => eprintln!("claude: sign-in failed, so saves go unchecked and nothing is judged: {e}"),
            }
        });
    }
    if open {
        let _ = std::process::Command::new(if cfg!(target_os = "macos") { "open" } else { "xdg-open" }).arg(&url).spawn();
    }
    let idle = std::env::var("MEM_IDLE_EXIT_SECS").ok().and_then(|v| v.trim().parse().ok()).filter(|s| *s > 0);
    if let Some(secs) = idle {
        println!("stops after {secs}s without a request, once background work is done");
        let s = Arc::clone(&server);
        std::thread::spawn(move || sleep_when_idle(&s, Duration::from_secs(secs)));
    }
    analytics::write_behind();
    if memory_store::url().is_some() {
        // Set them all up now rather than during somebody's first call.
        for s in memory_store::all_stores() {
            memory_store::within_store(&s, || memory_store::open(&crate::store_dir()));
        }
    }
    memory_store::serving();
    crate::backlog::start(crate::store_dir());
    for stream in listener.incoming().flatten() {
        let s = Arc::clone(&server);
        let open = {
            let mut t = s.traffic.lock().unwrap();
            t.open += 1;
            t.open
        };
        if open > MOST_OPEN {
            let _open = Open(&s);
            let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
            let _ = write_resp(stream, Resp::err(503, "too many calls at once; nothing was saved, try again in 30 seconds"));
            continue;
        }
        std::thread::spawn(move || {
            let _open = Open(&s);
            memory_store::answering();
            let _ = handle(&s, stream);
        });
    }
}

/// Calls being answered at once, each in a thread of its own. Past this one is turned away at the door.
const MOST_OPEN: usize = 500;

/// A read that hasn't got what it needs from the database by now tells its caller so.
const READ_WITHIN: Duration = Duration::from_secs(5);

/// What the idle check looks at.
struct Traffic {
    /// Connections being answered.
    open: usize,
    /// Requests that kept the server awake, and the latest one.
    served: u64,
    last: Instant,
}

impl Default for Traffic {
    fn default() -> Traffic {
        Traffic { open: 0, served: 0, last: Instant::now() }
    }
}

/// Counts a connection as open until its thread is done, however it ends.
struct Open<'a>(&'a Server);

impl Drop for Open<'_> {
    fn drop(&mut self) {
        self.0.traffic.lock().unwrap_or_else(|e| e.into_inner()).open -= 1;
    }
}

/// Exit once nothing has been asked for `idle` and the background worker is done, so the host can
/// stop the machine and start it at the next request (`MEM_IDLE_EXIT_SECS`). The host can't make
/// this call: it sees requests, and judging isn't one.
fn sleep_when_idle(s: &Server, idle: Duration) {
    let (up, dir) = (Instant::now(), crate::store_dir());
    let mut checked = None; // the quiet spell that already had its last check for due work
    loop {
        std::thread::sleep((idle / 4).min(Duration::from_secs(5)));
        let (last, served) = {
            let t = s.traffic.lock().unwrap();
            if t.open > 0 || t.last.elapsed() < idle {
                continue;
            }
            (t.last, t.served)
        };
        if crate::worker::running() || crate::backlog::busy() {
            continue;
        }
        if checked != Some(last) {
            checked = Some(last);
            if crate::worker::kick_if_due(&dir) {
                continue;
            }
        }
        // Holding the lock keeps a request that arrives now from starting work the exit would cut off.
        let t = s.traffic.lock().unwrap();
        if t.open > 0 || t.last != last {
            continue;
        }
        let mut ev = analytics::Event::start("sleep");
        ev.set("up", up.elapsed().as_secs());
        ev.set("served", served);
        ev.finish();
        println!("idle for {}s, stopping", idle.as_secs());
        analytics::flush();
        std::process::exit(0);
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
    /// Who sent it, as far as this server saw for itself. Never from the request's own words.
    seen: oauth::Seen,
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
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut head = reader.by_ref().take(64 << 10); // the request line and headers, together
    let mut line = String::new();
    head.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else { return Ok(()) };
    let mut headers = HashMap::new();
    loop {
        let mut h = String::new();
        if head.read_line(&mut h)? == 0 || h.trim().is_empty() {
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
    let mut req = Req { method: method.to_string(), path: percent_decode(path), query: parse_query(qs), headers, body, seen: vec![] };
    if req.path.starts_with("/api/") {
        req.seen = seen(s, &req);
    }
    memory_store::view_as(memory_store::account(&req.seen).unwrap_or(""));
    memory_store::enter(oauth::store_of(&req.seen).as_deref());
    let resp = route(s, &req);
    // Health checks and strangers don't keep a hosted server awake.
    if resp.status < 400 && req.path != "/healthz" {
        let mut t = s.traffic.lock().unwrap();
        t.served += 1;
        t.last = Instant::now();
    }
    write_resp(stream, resp)
}

fn write_resp(mut stream: TcpStream, r: Resp) -> std::io::Result<()> {
    let reason = match r.status {
        200 => "OK",
        202 => "Accepted",
        302 => "Found",
        303 => "See Other",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        503 => "Service Unavailable",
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
    let given = bearer.or(oauth::cookie(r, "mem_token")).unwrap_or("");
    (memory_store::stores().is_empty() && same(t, given)) || (from_here(r) && s.oauth.as_ref().is_some_and(|o| o.signed_in(r)))
}

/// What this server can vouch for about a call to its API. The header it marks itself with is no proof of
/// anything, so a call that names `mcp` there without coming through `/mcp` is still a client's.
fn seen(s: &Server, r: &Req) -> oauth::Seen {
    let via = if remote(r) { "client" } else { "viewer" };
    let bearer = r.headers.get("authorization").and_then(|v| v.strip_prefix("Bearer ")).map(str::trim);
    let given = bearer.or(oauth::cookie(r, "mem_token")).unwrap_or("");
    let token = s.token.as_ref().is_some_and(|t| same(t, given));
    if let Some(who) = s.oauth.as_ref().filter(|_| !token).and_then(|o| o.session_of(r)) {
        return who;
    }
    [("via", via), ("signin", if token { "token" } else { "none" })].map(|(k, v)| (k.to_string(), v.to_string())).to_vec()
}

/// Not a call another site had the browser make. The sign-in's cookie is `Lax`, so it rides along
/// when another site opens a link here, and `/api/ask` costs money. Pages may still be linked to.
fn from_here(r: &Req) -> bool {
    !r.path.starts_with("/api/") || r.headers.get("sec-fetch-site").is_none_or(|f| f == "same-origin" || f == "none")
}

/// Constant-time compare.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn route(s: &Server, r: &Req) -> Resp {
    // These carry their own authentication (or are what a client reads to find out how).
    match r.path.as_str() {
        "/healthz" => return Resp::json(200, json!({ "ok": true })),
        "/mcp" => return mcp::route(s, r),
        _ => {}
    }
    if let Some(resp) = s.oauth.as_ref().and_then(|o| o.route(r)) {
        return resp;
    }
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
        if let Some(o) = &s.oauth {
            let wants_page = r.method == "GET" && r.headers.get("accept").is_some_and(|a| a.contains("text/html"));
            return if wants_page && !r.path.starts_with("/api/") { o.sign_in_page() } else { Resp::err(401, "not signed in (a program sends Authorization: Bearer instead)") };
        }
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
            ("GET", "context") => api_context(s, r),
            ("GET", "worlds") => api_worlds(r),
            ("POST", "worlds") => api_world_save(r),
            ("GET", "ask") => api_ask(r),
            ("GET", "quick") => api_quick(r),
            ("GET", "beliefs") => api_beliefs(r),
            ("GET", p) if p.starts_with("beliefs/") => api_belief(r, &p["beliefs/".len()..]),
            ("GET", "recall") => api_recall(r),
            ("GET", "recalls") => api_recalls(),
            ("POST", "remember") => api_remember(s, r),
            ("POST", "rate") => api_rate(r),
            ("POST", "signout") => s.oauth.as_ref().map_or_else(|| Resp::err(404, "no such endpoint"), |o| o.sign_out(r)),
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

/// Where the caller is. A thin `mem` client sends its place in `X-Mem-Context` (repo, branch,
/// machine, toolchains, extra tags); products come from this store's scope map. Without the
/// header (the browser, a local viewer), it is wherever `mem serve` runs.
fn ctx_of(r: &Req) -> context::Context {
    r.headers.get("x-mem-context").and_then(|h| ctx_from(h)).unwrap_or_else(context::Context::detect)
}

/// The place an `X-Mem-Context` header names.
fn ctx_from(header: &str) -> Option<context::Context> {
    let v = serde_json::from_str::<Value>(header).ok()?;
    let st = |k: &str| v.get(k).and_then(Value::as_str).filter(|x| !x.is_empty()).map(String::from);
    let list = |k: &str| v.get(k).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect()).unwrap_or_default();
    let repo = st("repo");
    let products = repo.as_deref().map(|rp| context::ScopeMap::load(&crate::store_dir()).products_of(rp)).unwrap_or_default();
    Some(context::Context { machine: st("machine").map(|m| if memory_store::team() { format!("{m}-{}", memory_store::viewer()) } else { m }), toolchains: list("toolchains"), products, repo, branch: st("branch"), extra: list("extra") })
}

fn remote(r: &Req) -> bool {
    r.headers.contains_key("x-mem-context")
}

/// The session of a call that came in over MCP.
fn over_mcp(r: &Req) -> Option<String> {
    (r.headers.get("x-mem-via").map(String::as_str) == Some("mcp")).then(|| r.headers.get("x-mem-session").cloned().unwrap_or_default())
}

/// Log a remote caller's session and place, not the server's.
fn caller(ev: &mut analytics::Event, r: &Req) {
    if let Some(sess) = r.headers.get("x-mem-session").filter(|x| !x.is_empty()) {
        ev.set("session", sess.clone());
    }
    if remote(r) {
        let c = ctx_of(r);
        ev.set("repo", c.repo.unwrap_or_default());
        ev.set("branch", c.branch.unwrap_or_default());
        ev.set("via", r.headers.get("x-mem-via").cloned().unwrap_or_else(|| "client".into()));
    }
}

/// The world a read resolves in (`?world=`), from worlds.json in or beside the store.
fn world_of(r: &Req) -> Result<Option<memory_core::World>, Resp> {
    let Some(name) = r.query.get("world").filter(|w| !w.is_empty()) else { return Ok(None) };
    let wf = crate::worlds::load(&crate::store_dir()).ok_or_else(|| Resp::err(404, "this store has no worlds.json"))?;
    wf.get(name).cloned().map(Some).ok_or_else(|| Resp::err(404, &format!("no world '{name}'")))
}

/// `?as_of=` as a transaction time; a bare date means the end of that day.
fn as_of(r: &Req) -> Option<String> {
    let t = r.query.get("as_of").map(|t| t.trim().to_string()).filter(|t| !t.is_empty())?;
    Some(if t.len() == 10 { format!("{t}T23:59:59.999Z") } else { t })
}

/// The beliefs a read sees, resolved: the scoped view of this place (other branches softly), or
/// the whole store (`reach=all`, the default outside a repo — a hosted store has no "here").
struct Lens {
    g: Graph,
    view: context::View,
    defeated: HashSet<String>,
    scopes: Vec<String>,
    /// The live attacks on each belief that has any, by its id.
    attacks: HashMap<String, Vec<String>>,
    all: bool,
    /// When reading in a world or at a past time: who is defeated in the normal reading (the
    /// default world, now), and which beliefs exist now. Rows whose status differs say so.
    baseline: Option<(HashSet<String>, HashSet<String>)>,
    world: Option<memory_core::World>,
    as_of: Option<String>,
}

fn lens(r: &Req) -> Result<Lens, Resp> {
    let dir = crate::store_dir();
    let g = memory_store::load(&dir).map_err(|_| no_store())?;
    let ctx = ctx_of(r);
    let world = world_of(r)?;
    let as_of = as_of(r);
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
    let mut view = view;
    let mut baseline = None;
    if world.is_some() || as_of.is_some() {
        let normal = match crate::worlds::load(&dir).and_then(|wf| wf.default_world().cloned()) {
            Some(dw) if world.is_some() => view.graph.defeated_in(&dw),
            _ => view.graph.defeated(),
        };
        let exists: HashSet<String> = view.graph.content().map(|b| b.id.clone()).collect();
        baseline = Some((normal, exists));
    }
    if let Some(t) = &as_of {
        view.graph = view.graph.as_of(t);
    }
    let defeated = match &world {
        Some(w) => view.graph.defeated_in(w),
        None => view.graph.defeated(),
    };
    let mut l = Lens { g, view, defeated, scopes, attacks: HashMap::new(), all, baseline, world, as_of };
    l.attacks = attacks(&l);
    Ok(l)
}

/// One edge, reified (its own edge-belief) or inline (in the source's frontmatter, as the corpora
/// write them). `id` is the edge-belief's id for a reified edge.
struct E<'a> {
    id: Option<&'a str>,
    kind: EdgeKind,
    subject: &'a str,
    object: String,
    author: &'a str,
}

fn edges<'a>(l: &'a Lens) -> Vec<E<'a>> {
    let mut out: Vec<E> = l
        .view
        .graph
        .relations()
        .map(|(e, rel)| E { id: Some(e.id.as_str()), kind: rel.kind.clone(), subject: rel.subject.as_str(), object: rel.object.clone(), author: e.author_id.as_str() })
        .collect();
    // Inline edges may name their target by slug or id; resolve it, and drop self-provenance
    // (`derived_from`) and targets this view can't see.
    for b in l.view.graph.content() {
        for e in &b.edges {
            if e.kind == EdgeKind::DerivedFrom {
                continue;
            }
            if let Some(t) = l.view.graph.resolve_ref(&e.target).filter(|t| *t != b.id) {
                out.push(E { id: None, kind: e.kind.clone(), subject: b.id.as_str(), object: t, author: b.author_id.as_str() });
            }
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
    l.view.graph.by_id(id).or_else(|| l.g.by_id(id)).map(|b| l.view.graph.name(b).to_string()).unwrap_or_else(|| id.to_string())
}

/// Live attacks (an `attacks` edge whose source and edge are both current), by what they attack.
/// Worked out once for a whole read: a list asks about every belief in the store.
fn attacks(l: &Lens) -> HashMap<String, Vec<String>> {
    let live: Vec<E> = edges(l).into_iter().filter(|e| e.live(l) && !l.defeated.contains(e.subject)).collect();
    // an attack with a standing verdict is settled, not contested
    let ruled: HashSet<&str> = live.iter().filter(|e| e.kind == EdgeKind::Adjudicates).map(|e| e.object.as_str()).collect();
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for e in live.iter().filter(|e| e.kind == EdgeKind::Attacks && e.subject != e.object && !ruled.contains(e.object.as_str())) {
        out.entry(e.object.clone()).or_default().push(e.subject.to_string());
    }
    out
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
    let attacked = !defeated && l.attacks.contains_key(&b.id);
    json!({
        "id": b.id, "slug": l.view.graph.name(b), "claim": b.claim,
        "scope": crate::belief_scope(b), "also_in": b.also_in,
        "status": if defeated { "defeated" } else if attacked { "contested" } else { "current" },
        "branch": branch, "flags": flags,
        "aspects": aspects_json(&b.aspects),
        "author": { "kind": b.author_kind, "id": b.author_id },
        // What was seen of the saver, and what the saver said. Only the first can be relied on.
        "received": b.received.iter().map(|(k, v)| (k.clone(), json!(v))).collect::<serde_json::Map<_, _>>(),
        "said": { "session": b.session, "client": b.client, "refs": b.refs },
        "txn_time": b.txn_time,
        "baseline": baseline_of(l, b, defeated),
    })
}

/// In a world or at a past time: the belief's status in the normal reading, when it differs.
fn baseline_of(l: &Lens, b: &Belief, defeated: bool) -> Value {
    let Some((normal, _)) = &l.baseline else { return Value::Null };
    let was = normal.contains(&b.id);
    if was == defeated {
        return Value::Null;
    }
    json!(if was { "defeated" } else { "current" })
}

fn branch_info_for(l: &Lens) -> HashMap<String, (f32, &'static str)> {
    if l.view.off_branch.is_empty() {
        HashMap::new()
    } else {
        crate::promote::branch_weights(&crate::store_dir(), l.view.off_branch.values())
    }
}

fn api_context(s: &Server, r: &Req) -> Resp {
    let ctx = ctx_of(r);
    let dir = crate::store_dir();
    let mut tags: Vec<Value> = vec![json!({ "tag": "global", "source": "always" })];
    tags.extend(ctx.machine.iter().map(|m| json!({ "tag": format!("machine:{m}"), "source": "hostname" })));
    tags.extend(ctx.toolchains.iter().map(|t| json!({ "tag": format!("toolchain:{t}"), "source": "marker file" })));
    tags.extend(ctx.products.iter().map(|p| json!({ "tag": format!("product:{p}"), "source": "mem scope join" })));
    if let Some(r) = &ctx.repo {
        tags.push(json!({ "tag": format!("repo:{r}"), "source": format!("git, {}", ctx.branch.clone().unwrap_or_else(|| "default branch".into())) }));
    }
    // Other branches that have beliefs, with their merge-status weight.
    let branches: Vec<Value> = match memory_store::load(&dir) {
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
            "worlds": crate::worlds::load(&dir).map(|wf| {
                // "main" (or the first) is the default when none says default: true; mark it so.
                let dflt = wf.default_world().map(|w| w.name.clone());
                wf.worlds.iter().map(|w| json!({ "name": w.name, "default": Some(&w.name) == dflt.as_ref(), "assumption": w.assumption })).collect::<Vec<_>>()
            }).unwrap_or_default(),
            "ask_model": std::env::var("ASK_MODEL").or_else(|_| std::env::var("JUDGE_MODEL")).unwrap_or_else(|_| "qwen2.5:7b".into()),
            "version": env!("CARGO_PKG_VERSION"),
            "start_world": s.world,
            // Whether there is a sign-in to end: not with the token's cookie.
            "signed_in": s.oauth.as_ref().is_some_and(|o| o.signed_in(r)),
        }),
    )
}

fn api_beliefs(r: &Req) -> Resp {
    memory_store::within(READ_WITHIN);
    let Some(_turn) = crate::backlog::turn() else { return busy(None, NOT_READ) };
    let l = match lens(r) {
        Ok(l) => l,
        Err(e) => return e,
    };
    let info = branch_info_for(&l);
    let mut rows: Vec<(String, Value)> = l.view.graph.content().map(|b| (b.txn_time.clone(), row(&l, b, &info))).collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    let total_content = if l.all { l.g.content().count() } else { crate::scoped_view(&l.g, &l.scopes, context::Reach::Soft).graph.content().count() };
    let mut ev = analytics::Event::start("view");
    caller(&mut ev, r);
    ev.set("what", "list");
    ev.set("n", rows.len());
    ev.set("reach", if l.all { "all" } else { "here" });
    let later = l.baseline.as_ref().map(|(_, exists)| exists.len().saturating_sub(l.view.graph.content().count())).unwrap_or(0);
    ev.set("world", l.world.as_ref().map(|w| w.name.clone()).unwrap_or_default());
    ev.set("as_of", l.as_of.is_some());
    Resp::json(
        200,
        json!({
            "beliefs": rows.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
            "hidden": total_content.saturating_sub(l.view.graph.content().count() + later),
            "later": later,
            "reach": if l.all { "all" } else { "here" },
            "world": l.world.as_ref().map(|w| json!({ "name": w.name, "assumption": w.assumption })),
            "as_of": l.as_of,
        }),
    )
}

const NOT_READ: &str = "The memory server is busy or its database is down, so it didn't look. This says nothing about what is on file. Try again in a minute.";

/// The store couldn't be read: there is none yet, or its database isn't answering.
fn no_store() -> Resp {
    if memory_store::url().is_some() { busy(None, NOT_READ) } else { Resp::err(404, "no store yet") }
}

/// Too many calls at once: say so while the caller is still listening, and in the log.
fn busy(ev: Option<&mut analytics::Event>, say: &str) -> Resp {
    match ev {
        Some(ev) => ev.set("busy", true),
        None => analytics::Event::start("busy").set("busy", true),
    }
    eprintln!("busy: turned a call away");
    let mut r = Resp::err(503, say);
    r.extra.push(("Retry-After".into(), "60".into()));
    r
}

/// `touch $MEMORY_DIR/.paused` stops saves and sign-ins while the store is moved (docs/hosting.md): a file,
/// because the server must go on answering recalls, and a setting would need it restarted.
fn paused() -> bool {
    crate::store_dir().join(crate::worker::PAUSED).exists()
}

fn api_belief(r: &Req, reference: &str) -> Resp {
    memory_store::within(READ_WITHIN);
    let Some(_turn) = crate::backlog::turn() else { return busy(None, NOT_READ) };
    let l = match lens(r) {
        Ok(l) => l,
        Err(e) => return e,
    };
    if let Some(m) = crate::shared_name(&l.view.graph, reference, "expand") {
        return Resp::err(409, &m);
    }
    let Some(id) = l.view.graph.resolve_ref(reference) else { return Resp::err(404, "no such belief here") };
    let Some(b) = l.view.graph.by_id(&id).filter(|b| b.relation.is_none()) else { return Resp::err(404, "no such belief here") };
    let info = branch_info_for(&l);
    let mut out = row(&l, b, &info);
    // Every edge touching it, current or not, with the other end resolved.
    let mut list: Vec<Value> = Vec::new();
    for e in edges(&l) {
        let (dir, other) = if e.subject == id && e.object != id {
            ("out", e.object.as_str())
        } else if e.object == id && e.subject != id {
            ("in", e.subject)
        } else {
            continue; // not this belief's, or a self-loop
        };
        // The other end must be visible here (scope, audience, time); an edge to nothing would
        // only confuse the page.
        let Some(ob) = l.view.graph.by_id(other).filter(|o| o.relation.is_none()) else { continue };
        list.push(json!({
            "dir": dir, "kind": e.kind.as_str(),
            "edge_current": e.live(&l), "inline": e.id.is_none(),
            "author": e.author, "durable": !crate::is_regenerable_edge(e.author),
            "branch": e.id.and_then(|i| l.view.off_branch.get(i)),
            "other": Some(ob).map(|o| json!({ "id": o.id, "slug": l.view.graph.name(o), "claim": o.claim,
                "status": if l.defeated.contains(&o.id) { "defeated" } else { "current" },
                "branch": l.view.off_branch.get(&o.id), "kind": o.aspects.kind })),
        }));
    }
    out["edges"] = Value::Array(list);
    let theirs = crate::settle::users_to_settle(&l.view.graph, &l.defeated, std::iter::once(id.as_str()));
    out["ask_user"] = json!(theirs);
    out["body"] = json!(b.body);
    out["valid_from"] = json!(b.valid_from);
    out["valid_until"] = json!(b.valid_until);
    out["why"] = json!(why(&l, b));
    let account = |s: &[(String, String)]| s.iter().find(|(k, _)| k == "account").map(|x| x.1.clone());
    out["saved_by"] = json!(crate::saved_by(b, account(&b.received).is_some_and(|a| account(&r.seen) == Some(a))));
    let others: Vec<String> = out["edges"].as_array().into_iter().flatten().filter_map(|e| e["other"]["id"].as_str().map(String::from)).collect();
    // Over MCP this is an agent's `expand`, and part of its drill-down; in the viewer, a page read.
    let mcp = over_mcp(r);
    let mut ev = analytics::Event::start(if mcp.is_some() { "expand" } else { "view" });
    caller(&mut ev, r);
    ev.set("ask_user", theirs.len());
    if let Some(session) = mcp {
        ev.set("found", true);
        analytics::note_expand_in(&mut ev, session, &id, &others);
    } else {
        ev.set("what", "detail");
        ev.set("id", id.clone());
        ev.set("neighbors", others.len());
    }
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
    if let Some(att) = l.attacks.get(&b.id) {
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
    memory_store::within(READ_WITHIN);
    let q = r.query.get("q").map(|s| s.trim().to_string()).unwrap_or_default();
    if q.is_empty() {
        return Resp::err(400, "recall needs ?q=");
    }
    let limit = r.query.get("limit").and_then(|v| v.parse().ok()).unwrap_or(8usize).min(50);
    let mut ev = analytics::Event::start("recall");
    caller(&mut ev, r);
    ev.text("query", &q);
    ev.set("words", q.split_whitespace().count());
    if !remote(r) {
        ev.set("via", "viewer");
    }
    ev.set("hits", Vec::<String>::new());
    let dir = crate::store_dir();
    let ctx = ctx_of(r);
    let scopes = ctx.tags();
    let out = match crate::recall_core(&dir, scopes, &q, limit, clearance(r)) {
        Ok(o) => o,
        Err(RecallMiss::Busy) => return busy(Some(&mut ev), NOT_READ),
        Err(RecallMiss::NoStore) => return Resp::err(404, "no store yet"),
        Err(RecallMiss::NoScope) => return Resp::json(200, json!({ "hits": [], "dropped": 0, "mode": "semantic", "note": "nothing in scope here" })),
        Err(RecallMiss::NoHits { dropped, lexical }) => {
            ev.set("mode", if lexical { "lexical" } else { "semantic" });
            ev.set("dropped", dropped);
            let (id, _) = note(&mut ev, r, &q, &[]);
            return Resp::json(200, json!({ "recall": id, "hits": [], "dropped": dropped, "mode": if lexical { "lexical" } else { "semantic" } }));
        }
    };
    let RecallOut { g, sg, defeated, off_branch, contests, branch_info, absorbed, hits, lexical, dropped, elsewhere, floor, floored, best_below, keyword, lifted, top_cosine, no_vector, spent, .. } = out;
    ev.set("mode", if lexical { "lexical" } else { "semantic" });
    ev.set("folded", hits.iter().filter_map(|h| absorbed.get(&h.0)).sum::<usize>());
    ev.set("dropped", dropped);
    crate::note_embedder(&mut ev, no_vector, spent);
    crate::note_floor(&mut ev, floor, floored, best_below, &hits, &elsewhere);
    crate::note_keyword(&mut ev, keyword, &lifted);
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
                .map(|cs| cs.iter().map(|c| json!({ "branch": c.branch, "by_slug": sg.by_id(&c.by).map(|x| sg.name(x).to_string()).unwrap_or_else(|| c.by.clone()), "kind": c.kind.as_str() })).collect())
                .unwrap_or_default();
            let nb: Vec<Value> = sg
                .adjacency(&defeated)
                .get(id)
                .map(|rels| {
                    rels.iter()
                        .filter(|r| r.subject != r.object)
                        .map(|r| {
                            let (dir, other) = if &r.subject == id { ("out", &r.object) } else { ("in", &r.subject) };
                            json!({ "dir": dir, "kind": r.kind.as_str(), "id": other, "slug": sg.by_id(other).map(|o| sg.name(o).to_string()).unwrap_or_else(|| other.clone()) })
                        })
                        .collect()
                })
                .unwrap_or_default();
            json!({
                "rank": i + 1, "id": id, "slug": slug, "claim": claim, "score": score,
                "scope": b.map(|b| crate::belief_scope(b).to_string()),
                "aspects": b.map(|b| aspects_json(&b.aspects)), "branch": br, "flags": flags,
                "contested_by": sg.disputes(id, &defeated).iter().map(|o| sg.name(o)).collect::<Vec<_>>(),
                "dups": absorbed.get(id).copied().unwrap_or(0), "neighbors": nb,
            })
        })
        .collect();
    let away: Vec<Value> = elsewhere
        .iter()
        .enumerate()
        .map(|(i, (id, slug, claim, score))| {
            json!({ "rank": hits.len() + i + 1, "id": id, "slug": slug, "claim": claim, "score": score,
                    "scope": g.by_id(id).map(|b| crate::belief_scope(b).to_string()) })
        })
        .collect();
    let ids: Vec<String> = hits.iter().chain(elsewhere.iter()).map(|h| h.0.clone()).collect();
    if let Some(top) = top_cosine {
        ev.set("top", (top as f64 * 1000.0).round() / 1000.0);
    }
    let theirs = crate::settle::users_to_settle(&sg, &defeated, hits.iter().map(|h| h.0.as_str()));
    ev.set("ask_user", theirs.len());
    ev.set("contested", hits.iter().filter(|h| !sg.disputes(&h.0, &defeated).is_empty()).count());
    let (id, rate) = note(&mut ev, r, &q, &ids);
    Resp::json(
        200,
        json!({ "recall": id, "hits": rows, "elsewhere": away, "dropped": dropped, "floor": floor, "floored": floored, "below": best_below, "rate": rate, "ask_user": theirs,
                "mode": if lexical { "lexical" } else { "semantic" } }),
    )
}

/// Records the recall like the CLI does (rateable later); its id, and whether to ask an MCP
/// caller for a rating (the viewer has buttons, the thin client keeps its own count).
fn note(ev: &mut analytics::Event, r: &Req, q: &str, ids: &[String]) -> (String, bool) {
    let ask = match over_mcp(r) {
        Some(session) => analytics::note_recall_in(ev, session, q, ids).is_some(),
        None => {
            let _ = analytics::note_recall(ev, q, ids);
            false
        }
    };
    let id = ev.get_str("recall").unwrap_or_default();
    let via = if remote(r) { r.headers.get("x-mem-via").cloned().unwrap_or_else(|| "client".into()) } else { "viewer".into() };
    remember_recent(&crate::store_dir(), &id, q, ids, &via);
    (id, ask)
}

/// The hooks' fast recall for a thin client: only already-embedded beliefs, a 2 s embed budget,
/// lexical otherwise (see `hooks::quick_recall`).
fn api_quick(r: &Req) -> Resp {
    let q = r.query.get("q").cloned().unwrap_or_default();
    let kinds_s = r.query.get("kinds").cloned().unwrap_or_default();
    let kinds: Vec<&str> = kinds_s.split(',').filter(|k| !k.is_empty()).collect();
    let limit = r.query.get("limit").and_then(|v| v.parse().ok()).unwrap_or(6usize).min(20);
    let (hits, semantic) = crate::hooks::quick_recall_in(&ctx_of(r).tags(), &q, &kinds, limit);
    let mut ev = analytics::Event::start("quick");
    caller(&mut ev, r);
    ev.set("n", hits.len());
    Resp::json(
        200,
        json!({
            "semantic": semantic.is_some(),
            "embedder": memory_embed::Embedder::from_env().model(),
            "hits": hits.iter().map(|(id, slug, claim, kind, score)| json!({ "id": id, "slug": slug, "claim": claim, "kind": kind, "score": score })).collect::<Vec<_>>(),
        }),
    )
}

// --- ask and worlds ------------------------------------------------------------------------

/// The reduced answer over a recalled neighborhood (`mem ask`), optionally in a world.
fn api_ask(r: &Req) -> Resp {
    let q = r.query.get("q").map(|s| s.trim().to_string()).unwrap_or_default();
    if q.is_empty() {
        return Resp::err(400, "ask needs ?q=");
    }
    let limit = r.query.get("limit").and_then(|v| v.parse().ok()).unwrap_or(8usize).min(30);
    let world = r.query.get("world").filter(|w| !w.is_empty()).cloned();
    let mut ev = analytics::Event::start("ask");
    caller(&mut ev, r);
    if !remote(r) {
        ev.set("via", "viewer");
    }
    ev.text("query", &q);
    ev.set("world", world.clone().unwrap_or_default());
    let scopes = ctx_of(r).tags();
    let out = match crate::ask_core(&crate::store_dir(), &scopes, &q, limit, world.as_deref(), clearance(r)) {
        Ok(o) => o,
        Err(AskMiss::Busy) => return busy(Some(&mut ev), NOT_READ),
        Err(AskMiss::NoStore) => return Resp::err(404, "no store yet"),
        Err(AskMiss::NoScope) => return Resp::json(200, json!({ "hits": [], "note": "nothing in scope here" })),
        Err(AskMiss::NoHits) => return Resp::json(200, json!({ "hits": [], "note": format!("no memory on \"{q}\"") })),
        Err(AskMiss::World(e)) => {
            ev.discard();
            return Resp::err(404, &e);
        }
    };
    ev.set("hits", out.hits.iter().map(|h| h.0.clone()).collect::<Vec<_>>());
    ev.set("answered", out.answer.is_some());
    ev.set("conflicts", out.detected_conflicts.len());
    ev.set("ask_user", out.ask_user.len());
    ev.set("mode", if out.lexical { "lexical" } else { "semantic" });
    Resp::json(
        200,
        json!({
            "world": out.world.as_ref().map(|w| json!({ "name": w.name, "assumption": w.assumption })),
            "model": out.model,
            "mode": if out.lexical { "lexical" } else { "semantic" },
            "hits": out.hits.iter().enumerate().map(|(i, (id, slug, claim, score))| json!({ "rank": i + 1, "id": id, "slug": slug, "claim": claim, "score": score })).collect::<Vec<_>>(),
            "answer": out.answer.as_ref().map(|a| a.answer.clone()),
            "cited": out.answer.as_ref().map(|a| a.cited.clone()).unwrap_or_default(),
            "conflicts": out.answer.as_ref().map(|a| a.conflicts.clone()).unwrap_or_default(),
            "gaps": out.answer.as_ref().map(|a| a.gaps.clone()).unwrap_or_default(),
            "edge_conflicts": out.detected_conflicts.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>(),
            "ask_user": out.ask_user,
            "error": out.error,
        }),
    )
}

/// The worlds in worlds.json, each with how many beliefs are live in it and what flips against
/// the default world.
fn api_worlds(r: &Req) -> Resp {
    let dir = crate::store_dir();
    let Some(wf) = crate::worlds::load(&dir) else { return Resp::json(200, json!({ "worlds": [] })) };
    let g = match memory_store::load(&dir) {
        Ok(g) => g,
        Err(_) => return no_store(),
    };
    let ctx = ctx_of(r);
    let all = match r.query.get("reach").map(String::as_str) {
        Some("all") => true,
        Some("here") => false,
        _ => ctx.repo.is_none(),
    };
    let sg = if all { crate::audience_filter(g, clearance(r)) } else { crate::scoped_view_at(&g, &ctx.tags(), context::Reach::Soft, clearance(r)).graph };
    let default = wf.default_world().cloned().unwrap_or_default();
    let d0 = sg.defeated_in(&default);
    let total = sg.content().count();
    let worlds: Vec<Value> = wf
        .worlds
        .iter()
        .map(|w| {
            let d = sg.defeated_in(w);
            let flips: Vec<Value> = sg
                .frontier_flips(&d0, &d)
                .into_iter()
                .map(|(b, l0, l1)| json!({ "id": b.id, "slug": b.slug, "claim": b.claim, "default": if l0 { "current" } else { "defeated" }, "here": if l1 { "current" } else { "defeated" } }))
                .collect();
            json!({
                "name": w.name, "default": w.name == default.name, "assumption": w.assumption, "suppress": w.suppress,
                "live": total - sg.content().filter(|b| d.contains(&b.id)).count(), "total": total, "flips": flips,
            })
        })
        .collect();
    let fixtures = wf.fixtures.len();
    Resp::json(200, json!({ "worlds": worlds, "path": wf.path.display().to_string(), "fixtures": fixtures }))
}

/// Create or change a world in worlds.json: `{name, assumption?, suppress?: [..], add?: slug,
/// remove?: slug}`. Worlds are configuration beside the store, not beliefs, so they are edited in
/// place; fixtures and anything else in the file are kept.
fn api_world_save(r: &Req) -> Resp {
    let Ok(v) = serde_json::from_slice::<Value>(&r.body) else { return Resp::err(400, "send a JSON body") };
    let name = v.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
    if name.is_empty() || name.len() > 60 || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Resp::err(400, "a world needs a name of letters, digits, - and _");
    }
    let dir = crate::store_dir();
    let path = crate::worlds::load(&dir).map(|wf| wf.path).unwrap_or_else(|| dir.join(crate::worlds::FILE));
    // The file may sit beside the store rather than in it.
    let side: Box<dyn memory_store::Side> = match path.parent() {
        Some(p) if memory_store::url().is_none() => Box::new(memory_store::Beside(p.to_path_buf())),
        _ => memory_store::side(&dir),
    };
    let (mut created, mut suppress, mut unexplained) = (false, Vec::new(), false);
    let changed = side.change(crate::worlds::FILE, &mut |now| {
        let mut file: Value = now.and_then(|t| serde_json::from_str(t).ok()).unwrap_or_else(|| json!({}));
        if !file.get("worlds").is_some_and(Value::is_object) {
            file["worlds"] = json!({ "main": { "default": true, "assumption": "what the store believes" } });
        }
        let worlds = file["worlds"].as_object_mut().unwrap();
        created = !worlds.contains_key(name);
        let w = worlds.entry(name.to_string()).or_insert_with(|| json!({ "assumption": "" }));
        if let Some(a) = v.get("assumption").and_then(Value::as_str) {
            w["assumption"] = json!(a.trim());
        }
        unexplained = created && w["assumption"].as_str().unwrap_or("").is_empty();
        if unexplained {
            return None;
        }
        suppress = w.get("suppress").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect()).unwrap_or_default();
        if let Some(list) = v.get("suppress").and_then(Value::as_array) {
            suppress = list.iter().filter_map(Value::as_str).map(String::from).collect();
        }
        if let Some(a) = v.get("add").and_then(Value::as_str) {
            if !suppress.iter().any(|x| x == a) {
                suppress.push(a.to_string());
            }
        }
        if let Some(rm) = v.get("remove").and_then(Value::as_str) {
            suppress.retain(|x| x != rm);
        }
        w["suppress"] = json!(suppress);
        Some(serde_json::to_string_pretty(&file).unwrap_or_default() + "\n")
    });
    if changed.is_err() {
        return Resp::err(500, "couldn't write worlds.json");
    }
    if unexplained {
        return Resp::err(400, "a new world needs its assumption: what holds in it that doesn't in the store");
    }
    let mut ev = analytics::Event::start("world");
    caller(&mut ev, r);
    ev.set("what", if created { "create" } else { "edit" });
    ev.set("suppress", suppress.len());
    Resp::json(200, json!({ "name": name, "created": created, "suppress": suppress, "path": path.display().to_string() }))
}

// --- recent recalls (a bounded sidecar the viewer lists; derived, disposable) ----------------

const RECENT: &str = ".recent-recalls.json";

/// The last few recalls, newest first.
fn recent(dir: &Path) -> Vec<Value> {
    let side = memory_store::side(dir);
    if side.many() {
        return side.newest("recall/", RECENT_RECALLS as i64).unwrap_or_default().iter().filter_map(|(_, t)| serde_json::from_str(t).ok()).filter(mine).collect();
    }
    let mut list: Vec<Value> = side.read(RECENT).ok().flatten().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    list.reverse();
    list
}

/// What a recall showed, while it can still be rated.
/// In a team store, only who asked may see what was asked.
fn mine(v: &Value) -> bool {
    !memory_store::team() || v["who"] == json!(memory_store::viewer())
}

fn recalled(dir: &Path, id: &str) -> Option<Value> {
    let side = memory_store::side(dir);
    if side.many() {
        return serde_json::from_str(&side.read(&format!("recall/{id}")).ok()??).ok().filter(mine);
    }
    recent(dir).into_iter().find(|x| x["id"] == id)
}

/// Keep the last few recalls (from the CLI, hooks and the viewer) for the viewer's list. It lives
/// in the store beside the memories it points at, never in the analytics log.
pub fn remember_recent(dir: &Path, id: &str, query: &str, hits: &[String], via: &str) {
    if id.is_empty() {
        return;
    }
    let one = json!({ "id": id, "at": crate::iso_now(), "query": query, "hits": hits, "via": via, "session": analytics::session(), "who": memory_store::viewer() });
    let side = memory_store::side(dir);
    // A list of the last few is enough for one person; dozens of sessions would push each other's
    // recalls off it before they were rated.
    let _ = if side.many() {
        side.write(&format!("recall/{id}"), &one.to_string())
    } else {
        side.change(RECENT, &mut |now| {
            let mut list: Vec<Value> = now.and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default();
            list.push(one.clone());
            list.drain(..list.len().saturating_sub(RECENT_RECALLS));
            Some(Value::Array(list).to_string())
        })
    };
}

fn api_recalls() -> Resp {
    Resp::json(200, json!({ "recalls": recent(&crate::store_dir()) }))
}

// --- writes -------------------------------------------------------------------------------

fn api_remember(s: &Server, r: &Req) -> Resp {
    let Ok(v) = serde_json::from_slice::<Value>(&r.body) else { return Resp::err(400, "send a JSON body") };
    if paused() {
        return busy(None, "This memory was NOT saved: the store is being moved. Send it again in 5 minutes. Recalls work meanwhile.");
    }
    let str_of = |k: &str| v.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    let view = str_of("view").unwrap_or_else(|| "library".into());
    let session = match str_of("about") {
        Some(a) => format!("{view} of {a}"),
        None => view.clone(),
    };
    // The viewer writes as the human at the keyboard; a thin client says who it writes as
    // (default: the agent CLI, like a local `mem remember`).
    let author = if remote(r) {
        let a = v.get("author").cloned().unwrap_or(Value::Null);
        let f = |k: &str, d: &str| a.get(k).and_then(Value::as_str).filter(|x| !x.is_empty()).unwrap_or(d).to_string();
        let d = Author::cli();
        Author { kind: f("kind", &d.kind), id: f("id", &d.id), source: f("source", &d.source), session: f("session", "mem"), client: f("client", ""), received: r.seen.clone() }
    } else {
        Author { kind: "human".into(), id: s.author.clone(), source: "viewer".into(), session: session.replace(['\n', ':'], " "), client: String::new(), received: r.seen.clone() }
    };
    let req = match saves::request(&v, author.clone(), remote(r).then(|| ctx_of(r))) {
        Ok(req) => req,
        Err(e) => return Resp::err(400, &e),
    };
    if let Some(q) = memory_store::queue() {
        // What can be told wrong now is told now, not after it is stored.
        if let Err(RememberErr::Usage(e)) = crate::check_place(&req) {
            return Resp::err(400, &e);
        }
        if let Some(why) = crate::check_target(&req) {
            return Resp::err(400, &format!("Nothing was saved. {why}"));
        }
        let via = if remote(r) { r.headers.get("x-mem-via").map_or("client", String::as_str) } else { "viewer" };
        let sent = saves::Sent { body: &v, author: &author, context: r.headers.get("x-mem-context").map(String::as_str), session: r.headers.get("x-mem-session").map(String::as_str), via };
        return saves::accept(&*q, &sent);
    }
    let mut ev = analytics::Event::start("remember");
    caller(&mut ev, r);
    if !remote(r) {
        ev.set("via", "viewer");
    }
    ev.set("view", view);
    match crate::remember_core(req, &mut ev) {
        Ok(o) => Resp::json(200, json!({ "id": o.id, "slug": o.slug, "scope": o.tags, "linked": o.linked, "again": o.again, "prejudge": o.prejudge, "note": o.note, "aspects": aspects_json(&o.aspects) })),
        Err(RememberErr::Bundle { claims, reason }) => Resp::json(422, json!({ "error": "bundle", "claims": claims, "reason": reason })),
        Err(RememberErr::Usage(e)) => {
            ev.discard();
            Resp::err(400, &e)
        }
        Err(RememberErr::Busy) => busy(Some(&mut ev), "This memory was NOT saved: the memory server is busy. Send it again in a minute."),
        Err(RememberErr::Underway) => busy(Some(&mut ev), "An earlier call is still saving this very memory. Send it again in a minute to hear how that went; it won't be stored twice."),
        Err(RememberErr::Io(e) | RememberErr::Unjudged(e)) => Resp::err(500, &e),
    }
}

fn api_rate(r: &Req) -> Resp {
    let Ok(v) = serde_json::from_slice::<Value>(&r.body) else { return Resp::err(400, "send a JSON body") };
    let Some(recall) = v.get("recall").and_then(Value::as_str) else { return Resp::err(400, "rate needs a recall id") };
    let Some(hits) = recalled(&crate::store_dir(), recall).and_then(|x| x["hits"].as_array().cloned()) else {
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
    caller(&mut ev, r);
    ev.set("recall", recall);
    ev.set("labels", labels.clone());
    let rated: Vec<(String, String)> = labels.iter().filter_map(|l| Some((l["id"].as_str()?.to_string(), l["label"].as_str()?.to_string()))).collect();
    // A person at the viewer sees what they rate; an agent is asked to put it right.
    let settle = if remote(r) { crate::settle::standing(&crate::store_dir(), &rated) } else { Vec::new() };
    if !settle.is_empty() {
        ev.set("settle", settle.iter().map(|x| x["id"].clone()).collect::<Vec<_>>());
    }
    if !remote(r) {
        ev.set("via", "viewer");
    }
    if let Some(vd) = verdict {
        ev.set("verdict", vd);
    }
    Resp::json(200, json!({ "rated": recall, "labels": labels.len(), "verdict": verdict, "settle": settle }))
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
        let s = Server { world: None, token: None, ui_dir: Some(std::env::temp_dir()), author: "t".into(), oauth: None, traffic: Mutex::default() };
        assert_eq!(static_file(&s, "/../etc/passwd").status, 404);
    }

    #[test]
    fn tokens_gate_everything() {
        let s = Server { world: None, token: Some("sekrit".into()), ui_dir: None, author: "t".into(), oauth: None, traffic: Mutex::default() };
        let mk = |h: &[(&str, &str)]| Req {
            method: "GET".into(),
            path: "/api/context".into(),
            query: HashMap::new(),
            headers: h.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            body: vec![], seen: vec![],
        };
        assert!(!authorized(&s, &mk(&[])));
        assert!(!authorized(&s, &mk(&[("authorization", "Bearer nope!!")])));
        assert!(authorized(&s, &mk(&[("authorization", "Bearer sekrit")])));
        assert!(authorized(&s, &mk(&[("cookie", "a=b; mem_token=sekrit")])));
    }
}
