//! Sign-in for the hosted server, for the viewer and for `/mcp`. For `/mcp` it is a small OAuth 2.1 authorization server whose only way to
//! prove who you are is Google.
//!
//! Claude (the client) is identified by a Client ID Metadata Document: its `client_id` is an
//! https URL whose JSON names its redirect URIs. Only documents on the origins in
//! `MEM_OAUTH_CLIENTS` (claude.ai and claude.com by default) are fetched, so a stranger can't
//! make the server fetch arbitrary URLs, and there is no open registration endpoint to fill the
//! disk with.
//!
//! The flow: `/authorize` checks the client and shows our own consent page; its button goes to
//! Google; `/oauth/callback` checks the Google account against `MEM_ALLOWED_EMAILS` and sends the
//! client a one-time code; `/token` swaps it (PKCE S256) for an access token (an hour) and a
//! rotating refresh token. A cookie ties the consent page to the callback, so nobody can finish a
//! sign-in someone else started.
//!
//! The viewer's sign-in is the short way round: the page anyone signed out gets posts to `/signin`, and
//! the same `/oauth/callback` gives the browser a session cookie instead of sending a client a code.
//! A session opens the viewer and its API, never `/mcp`; a client's token opens `/mcp` and nothing else.
//!
//! Grants, sessions and sign-ins in progress live in the store's side note `.oauth.json` (a file of mode 0600, or
//! a row in Postgres, where any server can finish what another started). It holds only SHA-256 hashes
//! of tokens, cookies and the account's address. Deleting it signs everyone out.

use super::{Req, Resp};
use crate::{analytics, client::enc};
use memory_core::hash::{sha256, sha256_hex};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Read;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const PENDING_SECS: u64 = 600;
const CODE_SECS: u64 = 60;
const ACCESS_SECS: u64 = 3600;
/// A grant unused this long has to sign in again.
const IDLE_SECS: u64 = 60 * 86400;
/// A refresh token just swapped still works this long: its answer may have been lost on the way.
const GRACE_SECS: u64 = 60;
const MAX_PENDING: usize = 200;
/// How long a browser stays signed in to the viewer.
const SESSION_SECS: u64 = 30 * 86400;
/// The `client` of a sign-in to the viewer. `/authorize` can't make one: its clients are https URLs.
const VIEWER: &str = "viewer";

pub struct OAuth {
    /// The public origin, no trailing slash: the issuer, and `{base}/mcp` the resource.
    pub base: String,
    google_id: String,
    google_secret: String,
    google_auth: String,
    google_token: String,
    /// SHA-256 of each allowed address, lowercased.
    allowed: Vec<String>,
    /// Origins whose client metadata documents are trusted.
    clients: Vec<String>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// client_id → (redirect URIs, fetched at)
    docs: HashMap<String, (Vec<String>, u64)>,
    /// What the note held when last read, and when that was.
    seen: Kept,
    at: Option<Instant>,
}

const NOTE: &str = ".oauth.json";
/// A token already seen is good this long without asking the store, so a grant ended through another
/// server lives on here for no longer than this.
const SEEN_FOR: Duration = Duration::from_secs(10);

#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Kept {
    pending: Vec<Pending>,
    codes: Vec<Code>,
    grants: Vec<Grant>,
    sessions: Vec<Session>,
}

/// A browser signed in to the viewer.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Session {
    /// SHA-256 of the cookie.
    hash: String,
    who: String,
    until: u64,
}

impl Kept {
    fn parse(text: Option<&str>) -> Result<Kept, String> {
        let Some(t) = text else { return Ok(Kept::default()) };
        // Once it was only the list of grants.
        let old = serde_json::from_str(t).map(|grants| Kept { grants, ..Kept::default() });
        old.or_else(|_| serde_json::from_str(t)).map_err(|e| format!("{NOTE} is damaged ({e}); delete it to sign everyone out and start over"))
    }
}

/// A sign-in between `/authorize` and Google's answer.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Pending {
    id: String,
    /// SHA-256 of the cookie the browser holds.
    cookie: String,
    nonce: String,
    client: String,
    redirect: String,
    state: String,
    challenge: String,
    at: u64,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Code {
    hash: String,
    p: Pending,
    who: String,
    at: u64,
}

#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct Grant {
    id: String,
    client: String,
    /// SHA-256 of the account's address, so taking it off the list ends the grant.
    who: String,
    /// (hash, good until): the current one, and ones just rotated out.
    access: Vec<(String, u64)>,
    refresh: String,
    /// Swapped refresh tokens (hash, still honoured until). One used later than that was stolen or
    /// replayed, and ends the grant.
    #[serde(default)]
    spent: Vec<(String, u64)>,
    used: u64,
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// 32 random bytes, base64url. Panics without a system random source: a guessable token is worse
/// than a failed request.
pub fn random() -> String {
    let mut b = [0u8; 32];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).expect("no /dev/urandom");
    b64url(&b)
}

fn b64url(b: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..=c.len() {
            out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

/// Decodes base64 and base64url, padded or not.
pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let (mut out, mut acc, mut bits) = (Vec::new(), 0u32, 0);
    for c in s.trim_end_matches('=').bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        };
        acc = acc << 6 | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

pub type Seen = Vec<(String, String)>;

/// What is recorded of a sign-in. The account by the start of its hash: enough to tell two apart, and to
/// check an address against (`printf %s you@example.com | sha256sum`), without spelling it in every memory.
fn seen(via: &str, who: &str, more: &[(&str, &str)]) -> Seen {
    let base = [("via", via), ("signin", "google"), ("account", &who[..who.len().min(12)])];
    base.iter().chain(more).map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

fn hash(s: &str) -> String {
    sha256_hex(s.as_bytes())
}

/// Everyone's sign-ins are in one place, because they are what says which store somebody has.
fn kept_at() -> Box<dyn memory_store::Side> {
    memory_store::within_store(&memory_store::home(), || memory_store::side(&crate::store_dir()))
}

/// The store of whoever is behind a sign-in.
pub fn store_of(seen: &Seen) -> Option<String> {
    let who = memory_store::account(seen)?;
    memory_store::stores().iter().find(|(_, people)| people.iter().any(|e| hash(e).starts_with(who))).map(|s| s.0.clone())
}

fn html(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

/// `https://host[:port]` of a URL, lowercased; None for anything with credentials or no host.
fn origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let host = rest.split(['/', '?', '#']).next()?;
    (!host.is_empty() && !host.contains(['@', '\\'])).then(|| format!("{}://{}", scheme.to_lowercase(), host.to_lowercase()))
}

/// For a loopback `http://` URI, the URI without its port (a native client picks one at run time).
fn loopback(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("http://")?;
    let (auth, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = match auth.strip_prefix('[') {
        Some(v6) => format!("[{}]", v6.split_once(']')?.0),
        None => auth.split(':').next()?.to_string(),
    };
    let port = &auth[host.len()..];
    let port_ok = port.is_empty() || port.strip_prefix(':').is_some_and(|p| p.parse::<u16>().is_ok());
    (port_ok && matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]")).then(|| format!("{host}/{path}"))
}

fn redirect_ok(client: &str, declared: &[String], given: &str) -> bool {
    if given.contains(['\r', '\n', '#']) {
        return false;
    }
    if let Some(g) = loopback(given) {
        return declared.iter().filter_map(|d| loopback(d)).any(|d| d == g);
    }
    declared.iter().any(|d| d == given) && origin(given).is_some() && origin(given) == origin(client)
}

fn page(status: u16, title: &str, body: &str) -> Resp {
    let doc = format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>{title}</title>\
         <style>body{{font:16px/1.5 system-ui;max-width:26rem;margin:15vh auto;padding:0 1.5rem;color-scheme:light dark}}\
         button{{font:inherit;padding:.6rem 1.2rem;cursor:pointer}}</style><h1>{title}</h1>{body}</html>"
    );
    Resp {
        status,
        ctype: "text/html; charset=utf-8",
        body: doc.into_bytes(),
        // No form-action: Chrome applies it to the redirects after the form too, and those go to
        // Google and back to the client.
        extra: vec![
            ("Content-Security-Policy".into(), "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'".into()),
            ("Referrer-Policy".into(), "no-referrer".into()),
        ],
    }
}

fn problem(msg: &str) -> Resp {
    page(400, "Can't sign in", &format!("<p>{}</p>", html(msg)))
}

/// A viewer sign-in that didn't work, with the way back to its start.
fn retry(msg: &str) -> Resp {
    page(400, "Can't sign in", &format!("<p>{}</p><p><a href=\"/\">Sign in to the viewer</a></p>", html(msg)))
}

fn see_other(url: String) -> Resp {
    Resp { status: 303, ctype: "text/plain", body: vec![], extra: vec![("Location".into(), url), ("Referrer-Policy".into(), "no-referrer".into())] }
}

fn oauth_err(code: &str, msg: &str) -> Resp {
    Resp::json(400, json!({ "error": code, "error_description": msg }))
}

/// A cookie the browser sent.
pub fn cookie<'a>(r: &'a Req, name: &str) -> Option<&'a str> {
    r.headers.get("cookie")?.split(';').filter_map(|kv| kv.trim().split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| v)
}

fn form(r: &Req) -> HashMap<String, String> {
    super::parse_query(&String::from_utf8_lossy(&r.body))
}

impl OAuth {
    /// From the environment: `Ok(None)` when no public URL is set, `Err` when it is half set up.
    pub fn from_env() -> Result<Option<OAuth>, String> {
        let var = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let Some(base) = super::public_url() else { return Ok(None) };
        if origin(&base).as_deref() != Some(base.as_str()) || !(base.starts_with("https://") || loopback(&base).is_some()) {
            return Err(format!("MEM_PUBLIC_URL must be the https origin people reach this server at, like https://memory.example.com (got {base})"));
        }
        let need = |k: &str| var(k).ok_or_else(|| format!("MEM_PUBLIC_URL is set, so sign-in needs {k} too"));
        let list = |v: String| v.split(',').map(|x| x.trim().trim_end_matches('/').to_lowercase()).filter(|x| !x.is_empty()).collect::<Vec<_>>();
        let o = OAuth {
            base,
            google_id: need("MEM_GOOGLE_CLIENT_ID")?,
            google_secret: need("MEM_GOOGLE_CLIENT_SECRET")?,
            google_auth: var("MEM_GOOGLE_AUTH_URL").unwrap_or_else(|| "https://accounts.google.com/o/oauth2/v2/auth".into()),
            google_token: var("MEM_GOOGLE_TOKEN_URL").unwrap_or_else(|| "https://oauth2.googleapis.com/token".into()),
            allowed: match memory_store::stores() {
                [] => list(need("MEM_ALLOWED_EMAILS")?).iter().map(|e| hash(e)).collect(),
                some => some.iter().flat_map(|s| &s.1).map(|e| hash(e)).collect(),
            },
            clients: list(var("MEM_OAUTH_CLIENTS").unwrap_or_else(|| "https://claude.ai,https://claude.com".into())),
            state: Mutex::default(),
        };
        // Unreadable sign-ins must not be overwritten by the next one without anyone noticing.
        o.read()?;
        Ok(Some(o))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// What is kept, read afresh.
    fn read(&self) -> Result<Kept, String> {
        let k = Kept::parse(kept_at().read(NOTE)?.as_deref())?;
        self.saw(&k);
        Ok(k)
    }

    fn saw(&self, k: &Kept) {
        let mut st = self.lock();
        st.seen = k.clone();
        st.at = Some(Instant::now());
    }

    /// Change what is kept, with no other server changing it meanwhile. `f` may run twice; only the
    /// last run's answer counts, and only once it is stored.
    fn edit<T>(&self, mut f: impl FnMut(&mut Kept) -> T) -> Result<T, String> {
        let mut out = Err("nothing was read".to_string());
        let r = kept_at().change(NOTE, &mut |now| match Kept::parse(now) {
            Ok(mut k) => {
                let t = f(&mut k);
                let text = serde_json::to_string(&k).ok();
                out = Ok((t, k));
                text
            }
            Err(e) => {
                out = Err(e);
                None
            }
        });
        let (t, k) = r.and(out).inspect_err(|e| eprintln!("sign-in: can't save: {e}"))?;
        self.saw(&k);
        Ok(t)
    }

    pub fn resource(&self) -> String {
        format!("{}/mcp", self.base)
    }

    /// The answer to a request with no good token: it tells the client where to sign in.
    pub fn challenge(&self, had_token: bool) -> Resp {
        let mut r = Resp::json(401, json!({ "error": "invalid_token", "error_description": "sign in to use this memory" }));
        let err = if had_token { "error=\"invalid_token\", " } else { "" };
        r.extra.push(("WWW-Authenticate".into(), format!("Bearer {err}resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\", scope=\"memory\"", self.base)));
        r
    }

    /// The grant an access token belongs to, if it is live and its account still allowed: its id, and
    /// what a memory saved with it records.
    pub fn grant_of(&self, token: &str) -> Option<(String, Seen)> {
        let (h, t) = (hash(token), now());
        self.look_up(|k| k.grants.iter().find(|g| g.access.iter().any(|(a, until)| *a == h && *until > t) && self.allowed.contains(&g.who)).map(|g| (g.id.clone(), seen("mcp", &g.who, &[("grant", &g.id), ("app", &g.client)]))))
    }

    /// Whether this browser is signed in to the viewer.
    pub fn signed_in(&self, r: &Req) -> bool {
        self.session_of(r).is_some()
    }

    /// The viewer's sign-in behind this request, as a memory saved with it records it.
    pub fn session_of(&self, r: &Req) -> Option<Seen> {
        let given = cookie(r, self.session_cookie())?;
        let (h, t) = (hash(given), now());
        self.look_up(|k| k.sessions.iter().find(|x| x.hash == h && x.until > t && self.allowed.contains(&x.who)).map(|x| seen("viewer", &x.who, &[])))
    }

    /// What `find` finds in what is kept, reading it again when that isn't fresh or has no answer.
    fn look_up<T>(&self, find: impl Fn(&Kept) -> Option<T>) -> Option<T> {
        let (known, fresh) = {
            let st = self.lock();
            (find(&st.seen), st.at.is_some_and(|a| a.elapsed() < SEEN_FOR))
        };
        if known.is_some() && fresh {
            return known;
        }
        match self.read() {
            Ok(k) => find(&k),
            // The call is about to find the database away and say so; that is a better answer than "sign in".
            Err(_) => known,
        }
    }

    /// The OAuth endpoints; None when the path isn't one.
    pub fn route(&self, r: &Req) -> Option<Resp> {
        let resp = match (r.method.as_str(), r.path.as_str()) {
            ("GET", "/.well-known/oauth-protected-resource" | "/.well-known/oauth-protected-resource/mcp") => Resp::json(
                200,
                json!({
                    "resource": self.resource(), "authorization_servers": [self.base], "scopes_supported": ["memory"],
                    "bearer_methods_supported": ["header"], "resource_name": "endoxa memory",
                }),
            ),
            ("GET", "/.well-known/oauth-authorization-server") => Resp::json(
                200,
                json!({
                    "issuer": self.base,
                    "authorization_endpoint": format!("{}/authorize", self.base),
                    "token_endpoint": format!("{}/token", self.base),
                    "scopes_supported": ["memory", "offline_access"],
                    "response_types_supported": ["code"],
                    "grant_types_supported": ["authorization_code", "refresh_token"],
                    "token_endpoint_auth_methods_supported": ["none"],
                    "code_challenge_methods_supported": ["S256"],
                    "client_id_metadata_document_supported": true,
                    "authorization_response_iss_parameter_supported": true,
                }),
            ),
            ("GET", "/authorize") => self.authorize(r),
            ("POST", "/oauth/google") => self.to_google(r),
            ("GET", "/oauth/callback") => self.callback(r),
            ("POST", "/token") => self.token(r),
            ("POST", "/signin") => self.start_viewer(),
            // A link here, or a reload of it, is after the page with the button.
            ("GET", "/signin") => see_other("/".into()),
            (_, "/signin" | "/authorize" | "/oauth/google" | "/oauth/callback" | "/token") => Resp::err(405, "method not allowed"),
            _ => return None,
        };
        Some(resp)
    }

    /// The redirect URIs a client declares, from its metadata document.
    fn client(&self, id: &str) -> Result<Vec<String>, String> {
        let trusted = origin(id).is_some_and(|o| self.clients.contains(&o)) && !id.contains(['#', '\n', '\r']) && !id.split('/').any(|s| s == "..");
        if !trusted {
            return Err("this app isn't one this memory accepts".into());
        }
        if let Some((uris, at)) = self.lock().docs.get(id) {
            if now() - at < 600 {
                return Ok(uris.clone());
            }
        }
        let (status, text) = memory_embed::http_request("GET", id, &[("Accept", "application/json")], None, 8).map_err(|_| "couldn't reach the app's metadata")?;
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status != 200 || v["client_id"] != id {
            return Err("the app's metadata doesn't check out".into());
        }
        let uris: Vec<String> = v["redirect_uris"].as_array().into_iter().flatten().filter_map(|u| u.as_str().map(String::from)).collect();
        let mut st = self.lock();
        if st.docs.len() >= 50 {
            st.docs.clear();
        }
        st.docs.insert(id.to_string(), (uris.clone(), now()));
        Ok(uris)
    }

    fn authorize(&self, r: &Req) -> Resp {
        let q = |k: &str| r.query.get(k).cloned().unwrap_or_default();
        let (client, redirect) = (q("client_id"), q("redirect_uri"));
        // Until both check out, errors stay on this page: the redirect URI can't be trusted.
        match self.client(&client) {
            Err(e) => return problem(&e),
            Ok(uris) if !redirect_ok(&client, &uris, &redirect) => return problem("the app asked to be sent somewhere it doesn't declare"),
            Ok(_) => {}
        }
        let back = |code: &str| self.back(&redirect, &q("state"), &[("error", code)]);
        if q("response_type") != "code" {
            return back("unsupported_response_type");
        }
        if q("code_challenge_method") != "S256" || q("code_challenge").len() != 43 {
            return back("invalid_request");
        }
        let resource = q("resource");
        if !resource.is_empty() && resource.trim_end_matches('/') != self.resource() && resource.trim_end_matches('/') != self.base {
            return back("invalid_target");
        }
        let cookie = random();
        let p = Pending { id: random(), cookie: hash(&cookie), nonce: random(), client, redirect, state: q("state"), challenge: q("code_challenge"), at: now() };
        let host = |u: &str| origin(u).map(|o| html(o.split_once("://").map(|x| x.1).unwrap_or(&o))).unwrap_or_default();
        let mut resp = page(
            200,
            "Connect to your memory",
            &format!(
                "<p><b>{}</b> wants to read and add to the memories on this server. After you sign in, you'll go to <b>{}</b>.</p>\
                 <form method=\"post\" action=\"/oauth/google\"><input type=\"hidden\" name=\"request\" value=\"{}\"><button>Continue with Google</button></form>",
                host(&p.client),
                host(&p.redirect),
                p.id
            ),
        );
        resp.extra.push(self.set_cookie(self.cookie_name(), &cookie, PENDING_SECS));
        if self.keep_pending(&p).is_err() { problem(AWAY) } else { resp }
    }

    fn keep_pending(&self, p: &Pending) -> Result<(), String> {
        let t = now();
        self.edit(|k| {
            k.pending.retain(|x| t.saturating_sub(x.at) < PENDING_SECS);
            if k.pending.len() >= MAX_PENDING {
                k.pending.remove(0);
            }
            k.pending.push(p.clone());
        })
    }

    /// What a browser that isn't signed in gets instead of the viewer. A 401, so that strangers
    /// looking at it don't keep the server awake.
    pub fn sign_in_page(&self) -> Resp {
        let nonce = random();
        let mut r = page(
            401,
            "endoxa",
            // The place a link points at is in its fragment, which only the browser sees; the viewer picks it up.
            &format!(
                "<p>Sign in to see this memory.</p><form method=\"post\" action=\"/signin\"><button>Continue with Google</button></form>\
                 <script nonce=\"{nonce}\">if (location.hash.startsWith('#/')) sessionStorage.setItem('at', location.hash)</script>"
            ),
        );
        for (k, v) in &mut r.extra {
            if k == "Content-Security-Policy" {
                v.push_str(&format!("; script-src 'nonce-{nonce}'"));
            }
        }
        r
    }

    /// Off to Google, to come back signed in to the viewer.
    fn start_viewer(&self) -> Resp {
        let cookie = random();
        let p = Pending { id: random(), cookie: hash(&cookie), nonce: random(), client: VIEWER.into(), redirect: String::new(), state: String::new(), challenge: String::new(), at: now() };
        if self.keep_pending(&p).is_err() {
            return retry(AWAY);
        }
        let mut resp = self.google(&p);
        resp.extra.push(self.set_cookie(self.cookie_name(), &cookie, PENDING_SECS));
        resp
    }

    /// Google vouched for `who`: a session for this browser.
    fn open_session(&self, who: &str) -> Result<Resp, String> {
        let (cookie, t) = (random(), now());
        self.edit(|k| {
            k.sessions.retain(|x| x.until > t && self.allowed.contains(&x.who));
            k.sessions.push(Session { hash: hash(&cookie), who: who.to_string(), until: t + SESSION_SECS });
        })?;
        let mut resp = see_other("/".into());
        resp.extra.push(self.set_cookie(self.session_cookie(), &cookie, SESSION_SECS));
        Ok(resp)
    }

    /// End this browser's session. Another server may honour it for `SEEN_FOR` more.
    pub fn sign_out(&self, r: &Req) -> Resp {
        let mut ev = analytics::Event::start("signout");
        ev.set("via", "viewer");
        let h = hash(cookie(r, self.session_cookie()).unwrap_or(""));
        if self.edit(|k| k.sessions.retain(|x| x.hash != h)).is_err() {
            ev.set("ok", false);
            return Resp::err(503, "couldn't sign you out: the store isn't answering; try again in a minute");
        }
        ev.set("ok", true);
        let mut resp = Resp::json(200, json!({ "ok": true }));
        resp.extra.push(self.set_cookie(self.session_cookie(), "", 0));
        resp
    }

    /// `Lax`, not `Strict`: the way back from Google is a cross-site navigation, and a strict
    /// cookie would be left out of the page it lands on.
    fn set_cookie(&self, name: &str, value: &str, secs: u64) -> (String, String) {
        ("Set-Cookie".into(), format!("{name}={value}; {}HttpOnly; SameSite=Lax; Path=/; Max-Age={secs}", if self.secure() { "Secure; " } else { "" }))
    }

    fn session_cookie(&self) -> &'static str {
        if self.secure() { "__Host-mem_session" } else { "mem_session" }
    }

    fn secure(&self) -> bool {
        self.base.starts_with("https://")
    }

    fn cookie_name(&self) -> &'static str {
        if self.secure() { "__Host-mem_signin" } else { "mem_signin" }
    }

    /// The sign-in `id` names, if this browser started it.
    fn pending(&self, r: &Req, id: &str) -> Option<Pending> {
        let given = hash(cookie(r, self.cookie_name())?);
        let t = now();
        self.read().ok()?.pending.into_iter().find(|p| p.id == id && p.cookie == given && t.saturating_sub(p.at) < PENDING_SECS)
    }

    fn to_google(&self, r: &Req) -> Resp {
        let id = form(r).remove("request").unwrap_or_default();
        let Some(p) = self.pending(r, &id) else { return problem("this sign-in has expired; start again from the app") };
        self.google(&p)
    }

    fn google(&self, p: &Pending) -> Resp {
        see_other(format!(
            "{}?client_id={}&redirect_uri={}&response_type=code&scope=openid%20email&prompt=select_account&state={}&nonce={}",
            self.google_auth,
            enc(&self.google_id),
            enc(&format!("{}/oauth/callback", self.base)),
            p.id,
            p.nonce
        ))
    }

    fn callback(&self, r: &Req) -> Resp {
        let mut ev = analytics::Event::start("signin");
        ev.set("via", "mcp");
        ev.set("ok", false);
        let q = |k: &str| r.query.get(k).cloned().unwrap_or_default();
        let Some(p) = self.pending(r, &q("state")) else {
            ev.set("why", "expired");
            return retry("this sign-in has expired; start again");
        };
        let viewer = p.client == VIEWER;
        if viewer {
            ev.set("via", "viewer");
        }
        // One try each, whichever server it lands on.
        let first = self.edit(|k| {
            let n = k.pending.len();
            k.pending.retain(|x| x.id != p.id);
            k.pending.len() < n
        });
        if !first.unwrap_or(false) {
            ev.set("why", "expired");
            return retry("this sign-in has expired; start again");
        }
        if q("code").is_empty() {
            ev.set("why", "declined");
            if viewer {
                return see_other("/".into());
            }
            return self.back(&p.redirect, &p.state, &[("error", "access_denied")]);
        }
        let email = match self.google_email(&q("code"), &p.nonce) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("sign-in: {e}");
                ev.set("why", "google");
                if viewer {
                    return retry("Google didn't confirm who you are.");
                }
                return self.back(&p.redirect, &p.state, &[("error", "server_error")]);
            }
        };
        let who = hash(&email.to_lowercase());
        if !self.allowed.contains(&who) {
            ev.set("why", "not_allowed");
            return page(403, "Not your memory", &format!("<p>{} isn't allowed on this server. Its owner can add it to <code>MEM_ALLOWED_EMAILS</code>.</p>{}", html(&email), if viewer { "<p><a href=\"/\">Use another account</a></p>" } else { "" }));
        }
        if viewer {
            let opened = self.open_session(&who);
            ev.set("ok", opened.is_ok());
            return opened.unwrap_or_else(|_| {
                ev.set("why", "store");
                retry(AWAY)
            });
        }
        let code = random();
        let t = now();
        let to = self.back(&p.redirect, &p.state, &[("code", &code)]);
        let kept = self.edit(|k| {
            k.codes.retain(|c| t.saturating_sub(c.at) < CODE_SECS);
            k.codes.push(Code { hash: hash(&code), p: p.clone(), who: who.clone(), at: t });
        });
        if kept.is_err() {
            ev.set("why", "store");
            return problem(AWAY);
        }
        ev.set("ok", true);
        to
    }

    /// Swap Google's code for the account's verified address. The ID token comes straight from
    /// Google over TLS, authenticated with our secret, so its signature needs no second check
    /// (OpenID Connect Core 3.1.3.7); its claims do.
    fn google_email(&self, code: &str, nonce: &str) -> Result<String, String> {
        let body = format!(
            "grant_type=authorization_code&code={}&client_id={}&client_secret={}&redirect_uri={}",
            enc(code),
            enc(&self.google_id),
            enc(&self.google_secret),
            enc(&format!("{}/oauth/callback", self.base))
        );
        let (status, text) = memory_embed::http_request("POST", &self.google_token, &[("Content-Type", "application/x-www-form-urlencoded")], Some(&body), 15)?;
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status != 200 {
            return Err(format!("Google answered {status}: {}", v["error"].as_str().unwrap_or("?")));
        }
        let claims = v["id_token"].as_str().and_then(|t| t.split('.').nth(1)).and_then(b64_decode).and_then(|b| serde_json::from_slice::<Value>(&b).ok()).ok_or("no ID token from Google")?;
        self.check_claims(&claims, nonce)
    }

    fn check_claims(&self, c: &Value, nonce: &str) -> Result<String, String> {
        if !matches!(c["iss"].as_str(), Some("https://accounts.google.com" | "accounts.google.com")) {
            return Err("ID token from the wrong issuer".into());
        }
        if c["aud"] != self.google_id.as_str() || c["nonce"] != nonce {
            return Err("ID token meant for another sign-in".into());
        }
        if c["exp"].as_u64().unwrap_or(0) <= now() {
            return Err("ID token expired".into());
        }
        if c["email_verified"] != true && c["email_verified"] != "true" {
            return Err("Google hasn't verified this address".into());
        }
        c["email"].as_str().map(String::from).ok_or_else(|| "ID token has no address".into())
    }

    /// Send the browser back to the client.
    fn back(&self, redirect: &str, state: &str, with: &[(&str, &str)]) -> Resp {
        let mut url = format!("{redirect}{}iss={}", if redirect.contains('?') { "&" } else { "?" }, enc(&self.base));
        for (k, v) in with.iter().copied().chain((!state.is_empty()).then_some(("state", state))) {
            url.push_str(&format!("&{k}={}", enc(v)));
        }
        see_other(url)
    }

    fn token(&self, r: &Req) -> Resp {
        let f = form(r);
        if super::paused() {
            return Resp::err(503, "the store is being moved, try again in 5 minutes"); // a token rotated now would be lost
        }
        // Tokens that couldn't be saved are not handed out.
        self.edit(|k| self.swap(k, &f)).unwrap_or_else(|_| Resp::err(503, "couldn't save the sign-in"))
    }

    fn swap(&self, k: &mut Kept, f: &HashMap<String, String>) -> Resp {
        let q = |k: &str| f.get(k).map(String::as_str).unwrap_or("");
        match q("grant_type") {
            "authorization_code" => {
                let (h, t) = (hash(q("code")), now());
                let Some(i) = k.codes.iter().position(|c| c.hash == h) else { return oauth_err("invalid_grant", "unknown or used code") };
                let c = k.codes.remove(i); // one use, right or wrong
                let good = t.saturating_sub(c.at) < CODE_SECS
                    && c.p.client == q("client_id")
                    && c.p.redirect == q("redirect_uri")
                    && b64url(&sha256(q("code_verifier").as_bytes())) == c.p.challenge;
                if !good {
                    return oauth_err("invalid_grant", "the code doesn't match this request");
                }
                let mut g = Grant { id: random()[..8].to_string(), client: c.p.client, who: c.who, access: vec![], refresh: String::new(), spent: vec![], used: t };
                let resp = issue(&mut g, t);
                k.grants.retain(|g| t.saturating_sub(g.used) < IDLE_SECS && self.allowed.contains(&g.who));
                k.grants.push(g);
                resp
            }
            "refresh_token" => {
                let (h, t) = (hash(q("refresh_token")), now());
                let Some(i) = k.grants.iter().position(|g| g.refresh == h || g.spent.iter().any(|(s, _)| *s == h)) else {
                    return oauth_err("invalid_grant", "unknown refresh token; sign in again");
                };
                let g = &mut k.grants[i];
                if g.client != q("client_id") {
                    return oauth_err("invalid_grant", "that refresh token belongs to another app");
                }
                let replayed = g.spent.iter().any(|(s, until)| *s == h && *until <= t);
                if replayed || t.saturating_sub(g.used) >= IDLE_SECS || !self.allowed.contains(&g.who) {
                    k.grants.remove(i);
                    return oauth_err("invalid_grant", "sign in again");
                }
                issue(g, t)
            }
            _ => oauth_err("unsupported_grant_type", "use authorization_code or refresh_token"),
        }
    }
}

const AWAY: &str = "this memory's store isn't answering; try again in a minute";

/// Fresh tokens for a grant, retiring its refresh token.
fn issue(g: &mut Grant, t: u64) -> Resp {
    let (access, refresh) = (random(), random());
    g.access.retain(|(_, until)| *until > t);
    g.access.push((hash(&access), t + ACCESS_SECS));
    if !g.refresh.is_empty() {
        g.spent.push((std::mem::take(&mut g.refresh), t + GRACE_SECS));
        let extra = g.spent.len().saturating_sub(20);
        g.spent.drain(..extra);
    }
    g.refresh = hash(&refresh);
    g.used = t;
    Resp::json(200, json!({ "access_token": access, "token_type": "Bearer", "expires_in": ACCESS_SECS, "refresh_token": refresh, "scope": "memory" }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_and_pkce() {
        assert_eq!(b64url(b"\xfb\xff\xfe"), "-__-");
        assert_eq!(b64url(b"a"), "YQ");
        assert_eq!(b64_decode("YWI=").unwrap(), b"ab");
        assert_eq!(b64_decode("-__-").unwrap(), b"\xfb\xff\xfe");
        assert!(b64_decode("a b").is_none());
        // RFC 7636, appendix B
        assert_eq!(b64url(&sha256(b"dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk")), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        assert_eq!(random().len(), 43);
    }

    #[test]
    fn redirects_must_be_declared() {
        let id = "https://claude.ai/oauth/doc";
        let d = vec!["https://claude.ai/api/mcp/auth_callback".to_string(), "http://localhost/callback".into(), "https://evil.example/cb".into()];
        assert!(redirect_ok(id, &d, "https://claude.ai/api/mcp/auth_callback"));
        assert!(redirect_ok(id, &d, "http://localhost:51234/callback"), "loopback ports are free");
        for bad in [
            "https://claude.ai/api/mcp/auth_callback/x",
            "https://evil.example/cb", // declared, but not the client's own origin
            "http://localhost:1/other",
            "http://127.0.0.1:1/callback", // declared as localhost only
            "http://localhost:80@evil.example/callback",
            "http://localhost.evil.example/callback",
            "http://localhost:51234/callback#x",
            "",
        ] {
            assert!(!redirect_ok(id, &d, bad), "{bad}");
        }
        assert_eq!(origin("https://claude.ai@evil.example/x"), None);
        assert_eq!(origin("https://Claude.ai/x?y").as_deref(), Some("https://claude.ai"));
    }
}
