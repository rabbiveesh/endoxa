//! Text to vectors, behind one seam. `EMBED_MODEL` picks who does it, as the chat model refs do:
//! `cloudflare:<model>` is Cloudflare Workers AI, for a server; anything else is a model in ollama.
//!
//! Memories and questions are embedded differently, and how is the model's own business, so callers say
//! which they have ([`Embedder::docs`], [`Embedder::query`]) and never write a prefix. Cosines from two
//! models can't be compared either: vectors are stored per model, and every threshold on a cosine
//! comes from [`Embedder::tuning`].

use crate::{curl, env, Ollama, EMBED_CALLS, EMBED_ERRORS, EMBED_MS, EMBED_TEXTS};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a batch of memories may take when nobody is waiting for it.
pub const PATIENT: Duration = Duration::from_secs(180);

/// Why there is no vector, by what a caller can do about it.
#[derive(Debug, Clone, PartialEq)]
pub enum EmbedError {
    /// Too many calls at once: try again after this long, when the provider said.
    Busy(Option<Duration>),
    /// The provider's allowance for the day is used up. More calls fail until it renews or is raised.
    Spent(String),
    /// No answer, or not in time.
    Down(String),
    /// It won't take this text. Sending it again won't help.
    Refused(String),
    /// The settings are wrong: no token, a token without access, no such model.
    Setup(String),
}

impl EmbedError {
    /// For the event log.
    pub fn kind(&self) -> &'static str {
        match self {
            EmbedError::Busy(_) => "busy",
            EmbedError::Spent(_) => "spent",
            EmbedError::Down(_) => "down",
            EmbedError::Refused(_) => "refused",
            EmbedError::Setup(_) => "setup",
        }
    }
}

impl fmt::Display for EmbedError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            EmbedError::Busy(_) => write!(f, "the embedding model is busy"),
            EmbedError::Spent(e) => write!(f, "the embedding allowance is used up: {e}"),
            EmbedError::Down(e) => write!(f, "{e}"),
            EmbedError::Refused(e) => write!(f, "the embedding model refused the text: {e}"),
            EmbedError::Setup(e) => write!(f, "embeddings aren't set up: {e}"),
        }
    }
}

impl From<EmbedError> for String {
    fn from(e: EmbedError) -> String {
        e.to_string()
    }
}

/// Every threshold on a cosine, for one model. A cosine only means something next to others from the same
/// model: unrelated text is 0.5 to 0.65 with nomic and 0.1 to 0.4 with Qwen3.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tuning {
    /// A recall whose closest memory is under this has nothing on file.
    pub floor: f32,
    /// What a full keyword match adds to a cosine.
    pub keyword: f32,
    /// Two memories this close may say the same thing (sweep candidates, `relates-to` edges).
    pub near: f32,
    /// Two memories this close nearly certainly do.
    pub same: f32,
    /// How close two memories that already have an edge must be to fold into one row.
    pub dup: f32,
    /// How close a memory must be for the judge to look at the pair at all.
    pub related: f32,
    /// What a hook needs to show a memory unasked: next to a prompt, and next to a failure.
    pub prompt_bar: f32,
    pub failure_bar: f32,
    /// How far under its bar a hook goes for memories written to be acted on (rules, warnings).
    pub hook_bonus: f32,
    /// How far a hook's hit must stand out from the next five.
    pub margin: f32,
}

/// Calibrated on real recalls and sessions; the numbers are beside their uses.
const NOMIC: Tuning = Tuning { floor: 0.62, keyword: 0.15, near: 0.80, same: 0.88, dup: 0.94, related: 0.55, prompt_bar: 0.70, failure_bar: 0.72, hook_bonus: 0.04, margin: 0.05 };

/// Measured on made-up questions (evals/embedding-models), not yet on real use. The floor is from 59 mostly
/// one- and two-word questions put to a real store; the rest, on sample memories, are the points that let
/// through as much as nomic's do. `related` is extrapolated; nomic's lets 98 pairs in 100 through.
const QWEN3: Tuning = Tuning { floor: 0.40, keyword: 0.15, near: 0.68, same: 0.83, dup: 0.92, related: 0.25, prompt_bar: 0.56, failure_bar: 0.60, hook_bonus: 0.06, margin: 0.10 };

const QWEN3_06B: &str = "@cf/qwen/qwen3-embedding-0.6b";

/// Memories sent to Cloudflare per request.
const BATCH: usize = 32;
/// Characters of a text sent to Cloudflare. A claim is one sentence, typically 160; this stays far inside
/// the model's limit (4,096 tokens by its strictest page), and what is cut is still found by its words.
const MAX_CHARS: usize = 2000;

#[derive(Debug, Clone)]
enum Backend {
    Ollama(String),
    Cloudflare { model: String, account: String, token: String, base: String },
}

pub struct Embedder {
    id: String,
    backend: Backend,
}

impl Embedder {
    pub fn from_env() -> Embedder {
        let o = Ollama::from_env();
        let id = o.model.trim().to_string();
        let backend = match id.strip_prefix("cloudflare:") {
            Some(m) => Backend::Cloudflare {
                model: m.to_string(),
                account: env("CLOUDFLARE_ACCOUNT_ID").unwrap_or_default(),
                token: env("CLOUDFLARE_API_TOKEN").unwrap_or_default(),
                base: env("CLOUDFLARE_BASE_URL").unwrap_or_else(|| "https://api.cloudflare.com/client/v4".into()),
            },
            None => Backend::Ollama(o.url),
        };
        Embedder { id, backend }
    }

    /// What this model's vectors are stored under.
    pub fn model(&self) -> &str {
        &self.id
    }

    /// Runs elsewhere, so it costs this machine nothing and takes many calls at once.
    pub fn remote(&self) -> bool {
        matches!(self.backend, Backend::Cloudflare { .. })
    }

    /// How many memories to hand to [`docs`](Self::docs) at a time, for a caller that saves as it goes.
    pub fn batch(&self) -> usize {
        BATCH
    }

    pub fn tuning(&self) -> Tuning {
        Tuning::of(&self.id)
    }

    /// Memories' vectors, in order, and None for one that the model won't take. `limit` is per request.
    pub fn docs<S: AsRef<str>>(&self, texts: &[S], limit: Duration) -> Result<Vec<Option<Vec<f32>>>, EmbedError> {
        let texts: Vec<&str> = texts.iter().map(AsRef::as_ref).collect();
        let mut out = Vec::with_capacity(texts.len());
        for chunk in texts.chunks(BATCH) {
            match self.call(chunk, true, limit) {
                Ok(v) => out.extend(v.into_iter().map(Some)),
                Err(e @ EmbedError::Refused(_)) => {
                    // One text can spoil the batch: find it. When none get through, it isn't the texts.
                    let mut each = Vec::new();
                    for t in chunk {
                        each.push(match self.call(&[t], true, limit) {
                            Ok(v) => v.into_iter().next(),
                            Err(EmbedError::Refused(_)) => None,
                            Err(e) => return Err(e),
                        });
                    }
                    if chunk.len() > 1 && each.iter().all(Option::is_none) {
                        return Err(e);
                    }
                    out.extend(each);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    /// A question's vector.
    pub fn query(&self, text: &str, limit: Duration) -> Result<Vec<f32>, EmbedError> {
        self.call(&[text], false, limit)?.pop().ok_or_else(|| EmbedError::Down("the embedding model returned no vector".into()))
    }

    /// Load a local model in the background and return at once.
    pub fn warm(&self) {
        if let Backend::Ollama(url) = &self.backend {
            Ollama { url: url.clone(), model: self.id.clone() }.warm();
        }
    }

    /// One request, counted. After failures that more calls won't fix, the next ones fail at once instead of
    /// each making its caller wait to learn the same thing.
    fn call(&self, texts: &[&str], docs: bool, limit: Duration) -> Result<Vec<Vec<f32>>, EmbedError> {
        if texts.is_empty() {
            return Ok(vec![]);
        }
        let t = Instant::now();
        let r = match &self.backend {
            Backend::Ollama(url) => self.ollama(url, texts, docs, limit),
            Backend::Cloudflare { model, account, token, base } => {
                let key = format!("{base} {account} {model}");
                paused(&key)?;
                let r = cloudflare(base, account, token, model, texts, docs, limit);
                heed(&key, r.as_ref().err());
                r
            }
        };
        EMBED_CALLS.fetch_add(1, Relaxed);
        EMBED_TEXTS.fetch_add(texts.len() as u64, Relaxed);
        EMBED_MS.fetch_add(t.elapsed().as_millis() as u64, Relaxed);
        EMBED_ERRORS.fetch_add(u64::from(r.is_err()), Relaxed);
        let r = r?;
        if r.len() != texts.len() || r.iter().any(Vec::is_empty) {
            return Err(EmbedError::Down("the embedding model returned too few vectors".into()));
        }
        Ok(r)
    }

    fn ollama(&self, url: &str, texts: &[&str], docs: bool, limit: Duration) -> Result<Vec<Vec<f32>>, EmbedError> {
        // nomic's prefixes, which every model in ollama has been given so far.
        let prefix = if docs { "search_document: " } else { "search_query: " };
        let input: Vec<String> = texts.iter().map(|t| format!("{prefix}{t}")).collect();
        Ollama { url: url.into(), model: self.id.clone() }.embed(&input, limit).map_err(EmbedError::Down)
    }
}

impl Tuning {
    /// By the name its vectors are stored under. An unknown model gets nomic's.
    pub fn of(model: &str) -> Tuning {
        if model.contains("qwen3-embedding") {
            QWEN3
        } else {
            NOMIC
        }
    }
}

// --- Cloudflare Workers AI -----------------------------------------------------------------

fn cloudflare(base: &str, account: &str, token: &str, model: &str, texts: &[&str], docs: bool, limit: Duration) -> Result<Vec<Vec<f32>>, EmbedError> {
    if model != QWEN3_06B {
        // Each model there has its own way to tell a question from a document, and needs its own thresholds.
        return Err(EmbedError::Setup(format!("the only Cloudflare model supported is {QWEN3_06B}, not `{model}`")));
    }
    if account.is_empty() || token.is_empty() {
        return Err(EmbedError::Setup("set CLOUDFLARE_ACCOUNT_ID and CLOUDFLARE_API_TOKEN".into()));
    }
    let texts: Vec<String> = texts.iter().map(|t| if t.trim().is_empty() { "(empty)".into() } else { t.chars().take(MAX_CHARS).collect() }).collect();
    let body = if docs { json!({ "documents": texts }) } else { json!({ "queries": texts }) }.to_string();
    let url = format!("{}/accounts/{account}/ai/run/{model}", base.trim_end_matches('/'));
    let auth = format!("Bearer {token}");
    let a = curl(None, "POST", &url, &[("Authorization", &auth), ("Content-Type", "application/json")], Some(&body), limit)
        .map_err(|e| EmbedError::Down(format!("Cloudflare didn't answer: {e}")))?;
    let v: Value = serde_json::from_str(&a.body).unwrap_or(Value::Null);
    if a.status != 200 || v["success"] == false {
        return Err(cloudflare_error(a.status, a.retry_after, &v));
    }
    let rows = v["result"]["data"].as_array().ok_or_else(|| EmbedError::Down("Cloudflare's answer has no vectors in it".into()))?;
    Ok(rows.iter().map(|r| r.as_array().into_iter().flatten().filter_map(Value::as_f64).map(|x| x as f32).collect()).collect())
}

/// developers.cloudflare.com/workers-ai/platform/errors
fn cloudflare_error(status: u16, retry_after: Option<u64>, v: &Value) -> EmbedError {
    let code = v["errors"][0]["code"].as_i64().unwrap_or(0);
    let text: String = v["errors"][0]["message"].as_str().unwrap_or("").chars().take(160).collect();
    let said = format!("Cloudflare answered {status} ({code}) {text}").trim_end().to_string();
    match (status, code) {
        (_, 3036) => EmbedError::Spent(said),
        // The same thing under a code that isn't on that page.
        (429, _) if text.contains("daily") => EmbedError::Spent(said),
        (429, _) => EmbedError::Busy(retry_after.map(Duration::from_secs)),
        // 5007 no such model; 6003 and up, 10000: a malformed or unknown token or account.
        (401 | 403 | 404 | 405 | 410, _) | (400, 5007 | 6000..=7999 | 9000..=10999) => EmbedError::Setup(said),
        (400 | 413 | 422, _) => EmbedError::Refused(said),
        _ => EmbedError::Down(said),
    }
}

/// Per endpoint: failures in a row, and until when not to call, with what to say meanwhile.
#[derive(Default)]
struct Trouble {
    row: u32,
    until: Option<(Instant, EmbedError)>,
}

static TROUBLE: Mutex<Option<HashMap<String, Trouble>>> = Mutex::new(None);

fn paused(key: &str) -> Result<(), EmbedError> {
    let t = TROUBLE.lock().unwrap_or_else(|e| e.into_inner());
    match t.as_ref().and_then(|t| t.get(key)).and_then(|t| t.until.as_ref()) {
        Some((until, e)) if Instant::now() < *until => Err(e.clone()),
        _ => Ok(()),
    }
}

fn heed(key: &str, e: Option<&EmbedError>) {
    let mut t = TROUBLE.lock().unwrap_or_else(|e| e.into_inner());
    let t = t.get_or_insert_with(HashMap::new).entry(key.to_string()).or_default();
    t.row = if matches!(e, Some(EmbedError::Down(_))) { t.row + 1 } else { 0 };
    let wait = match e {
        Some(EmbedError::Busy(after)) => after.unwrap_or(Duration::from_secs(2)).min(Duration::from_secs(60)),
        // It renews at midnight UTC, but it can be raised any time.
        Some(EmbedError::Spent(_)) => Duration::from_secs(300),
        Some(EmbedError::Setup(_)) => Duration::from_secs(60),
        Some(EmbedError::Down(_)) if t.row >= 3 => Duration::from_secs(10),
        _ => Duration::ZERO,
    };
    t.until = e.filter(|_| !wait.is_zero()).map(|e| (Instant::now() + wait, e.clone()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    /// Answers each request with what `f` makes of its JSON body: status, extra header, body.
    fn server(f: fn(&Value) -> (u16, &'static str, Value)) -> Embedder {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut s in l.incoming().flatten() {
                let mut r = BufReader::new(s.try_clone().unwrap());
                let (mut len, mut line, mut authed) = (0, String::new(), false);
                while r.read_line(&mut line).unwrap_or(0) > 2 {
                    let l = line.to_ascii_lowercase();
                    authed |= l.starts_with("authorization: bearer tok");
                    if let Some(n) = l.strip_prefix("content-length:") {
                        len = n.trim().parse().unwrap();
                    }
                    line.clear();
                }
                let mut b = vec![0; len];
                r.read_exact(&mut b).unwrap();
                assert!(authed);
                let (status, header, out) = f(&serde_json::from_slice(&b).unwrap());
                let out = out.to_string();
                let _ = write!(s, "HTTP/1.1 {status} X\r\n{header}Content-Length: {}\r\nConnection: close\r\n\r\n{out}", out.len());
            }
        });
        Embedder { id: format!("cloudflare:{QWEN3_06B}"), backend: Backend::Cloudflare { model: QWEN3_06B.into(), account: "acc".into(), token: "tok".into(), base } }
    }

    fn fine(texts: &Value) -> (u16, &'static str, Value) {
        let data: Vec<Value> = texts.as_array().unwrap().iter().map(|t| json!([t.as_str().unwrap().chars().count(), 1.0])).collect();
        (200, "", json!({ "success": true, "errors": [], "result": { "data": data, "shape": [data.len(), 2] } }))
    }

    fn error(status: u16, code: i64, message: &str) -> (u16, &'static str, Value) {
        (status, "", json!({ "success": false, "errors": [{ "code": code, "message": message }], "result": {} }))
    }

    const S: Duration = Duration::from_secs(5);

    #[test]
    fn memories_and_questions_go_out_as_such_without_a_prefix_and_no_longer_than_the_limit() {
        let e = server(|b| if b["documents"].is_array() { assert!(b["documents"].as_array().unwrap().len() <= BATCH); fine(&b["documents"]) } else { fine(&b["queries"]) });
        assert_eq!(e.query("four", S).unwrap(), vec![4.0, 1.0]);
        let mut texts = vec!["é".repeat(5000)];
        texts.extend((0..69).map(|i| "x".repeat(i + 1)));
        let v = e.docs(&texts, S).unwrap();
        assert_eq!(v.len(), 70);
        assert_eq!(v[0].as_ref().unwrap()[0], MAX_CHARS as f32);
        assert!(v[1..].iter().enumerate().all(|(i, v)| v.as_ref().unwrap()[0] == (i + 1) as f32), "in order across batches");
    }

    #[test]
    fn a_text_it_wont_take_doesnt_cost_the_others_theirs() {
        let e = server(|b| if b["documents"].to_string().contains("bad") { error(400, 5006, "no") } else { fine(&b["documents"]) });
        let v = e.docs(&["a", "bad", "ccc"], S).unwrap();
        assert_eq!(v, vec![Some(vec![1.0, 1.0]), None, Some(vec![3.0, 1.0])]);
        // When it takes none of them, something else is wrong, and it says so.
        assert_eq!(e.docs(&["bad", "bad too"], S).unwrap_err().kind(), "refused");
    }

    #[test]
    fn a_failure_says_what_to_do_about_it() {
        let kind = |s, c, m: &str| cloudflare_error(s, None, &error(s, c, m).2).kind();
        assert_eq!(kind(429, 3036, "Account limited"), "spent");
        assert_eq!(kind(429, 4006, "you have used up your daily free allocation of 10,000 neurons"), "spent");
        assert_eq!(kind(429, 3040, "Out of capacity"), "busy");
        assert_eq!(kind(401, 10000, "Authentication error"), "setup");
        assert_eq!(kind(400, 6003, "Invalid request headers"), "setup");
        assert_eq!(kind(400, 5006, "bad input"), "refused");
        assert_eq!(kind(408, 3007, "Timeout"), "down");
        assert_eq!(kind(502, 0, ""), "down");
        assert_eq!(cloudflare_error(429, Some(7), &Value::Null), EmbedError::Busy(Some(Duration::from_secs(7))));
    }

    #[test]
    fn told_to_wait_it_waits_and_then_works_again() {
        static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let e = server(|b| {
            if CALLS.fetch_add(1, Relaxed) == 0 {
                (429, "Retry-After: 1\r\n", json!({ "success": false, "errors": [{ "code": 971, "message": "rate" }] }))
            } else {
                fine(&b["queries"])
            }
        });
        let busy = EmbedError::Busy(Some(Duration::from_secs(1)));
        assert_eq!(e.query("a", S), Err(busy.clone()));
        assert_eq!(e.query("a", S), Err(busy));
        assert_eq!(CALLS.load(Relaxed), 1, "the second one didn't go out");
        std::thread::sleep(Duration::from_millis(1100));
        assert!(e.query("a", S).is_ok());
    }

    #[test]
    fn a_slow_answer_is_given_up_on_in_time_and_then_not_waited_for() {
        let e = server(|b| {
            std::thread::sleep(Duration::from_millis(600));
            fine(&b["queries"])
        });
        let t = Instant::now();
        for _ in 0..3 {
            assert_eq!(e.query("a", Duration::from_millis(200)).unwrap_err().kind(), "down");
        }
        assert!(t.elapsed() < Duration::from_millis(1500), "{:?}", t.elapsed());
        let t = Instant::now();
        assert_eq!(e.query("a", S).unwrap_err().kind(), "down");
        assert!(t.elapsed() < Duration::from_millis(50), "after three in a row it stops asking for a while");
    }

    #[test]
    fn without_a_token_nothing_is_sent() {
        let e = Embedder { id: "x".into(), backend: Backend::Cloudflare { model: QWEN3_06B.into(), account: "acc".into(), token: String::new(), base: "http://127.0.0.1:9".into() } };
        assert_eq!(e.query("a", S).unwrap_err().kind(), "setup");
    }
}
