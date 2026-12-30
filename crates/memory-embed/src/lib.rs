//! Embeddings (`embed.rs`) + a tiny on-disk vector cache + **pluggable chat providers**.
//! Shells out (curl for ollama, Cloudflare and the Claude API, the `claude` CLI for Claude Code) — no HTTP crate.
//!
//! **Chat is provider-pluggable through the model ref alone**: every judgment/reduction call
//! goes through [`chat_json`], and every caller takes its model string from env
//! (`ASK_MODEL`/`JUDGE_MODEL`/`TIER2_MODEL`/…), so a provider switch is just
//! `JUDGE_MODEL=claude:sonnet` — no call-site changes anywhere. `EMBED_MODEL` does the
//! same for embeddings: ollama, or Cloudflare for a server.

mod embed;
pub use embed::{EmbedError, Embedder, Tuning, PATIENT};

use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

// --- instrumentation (process-local; every LLM touch flows through this crate) ----------
//
// The worker/CLI snapshot these before and after a pass and persist the DELTA to the metrics
// ledger, so "what did that run cost" is measurable without threading counters through every
// linker. Attempts are counted whether or not the call succeeds — a failed call still burned
// wall-clock and a curl.

static CHAT_CALLS: AtomicU64 = AtomicU64::new(0);
static CHAT_ERRORS: AtomicU64 = AtomicU64::new(0);
static CHAT_MS: AtomicU64 = AtomicU64::new(0);
static EMBED_CALLS: AtomicU64 = AtomicU64::new(0);
static EMBED_TEXTS: AtomicU64 = AtomicU64::new(0);
static EMBED_MS: AtomicU64 = AtomicU64::new(0);
static EMBED_ERRORS: AtomicU64 = AtomicU64::new(0);

/// Tokens the Claude API billed, by model: (in, out).
pub type Tokens = std::collections::BTreeMap<String, (u64, u64)>;

thread_local! {
    static TOKENS: std::cell::RefCell<Tokens> = const { std::cell::RefCell::new(Tokens::new()) };
}

/// What this thread's Claude API calls used since the last time this was asked. By thread, because a
/// server judges several saves at once and each has its own line in the log.
pub fn take_tokens() -> Tokens {
    TOKENS.take()
}

/// Count these as this thread's: from threads that worked for it.
pub fn add_tokens(more: Tokens) {
    TOKENS.with_borrow_mut(|t| {
        for (model, (i, o)) in more {
            let had = t.entry(model).or_default();
            *had = (had.0 + i, had.1 + o);
        }
    })
}

/// A snapshot of this process's cumulative LLM traffic. Subtract two snapshots for a per-pass
/// delta (`later.delta(&earlier)`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LlmCounters {
    pub chat_calls: u64,
    /// Of `chat_calls`, how many came back with no usable answer.
    pub chat_errors: u64,
    pub chat_ms: u64,
    pub embed_calls: u64,
    pub embed_texts: u64,
    pub embed_ms: u64,
    /// Of `embed_calls`, how many failed.
    pub embed_errors: u64,
}

impl LlmCounters {
    pub fn delta(&self, earlier: &LlmCounters) -> LlmCounters {
        LlmCounters {
            chat_calls: self.chat_calls.saturating_sub(earlier.chat_calls),
            chat_errors: self.chat_errors.saturating_sub(earlier.chat_errors),
            chat_ms: self.chat_ms.saturating_sub(earlier.chat_ms),
            embed_calls: self.embed_calls.saturating_sub(earlier.embed_calls),
            embed_texts: self.embed_texts.saturating_sub(earlier.embed_texts),
            embed_ms: self.embed_ms.saturating_sub(earlier.embed_ms),
            embed_errors: self.embed_errors.saturating_sub(earlier.embed_errors),
        }
    }
}

pub fn counters() -> LlmCounters {
    LlmCounters {
        chat_calls: CHAT_CALLS.load(Ordering::Relaxed),
        chat_errors: CHAT_ERRORS.load(Ordering::Relaxed),
        chat_ms: CHAT_MS.load(Ordering::Relaxed),
        embed_calls: EMBED_CALLS.load(Ordering::Relaxed),
        embed_texts: EMBED_TEXTS.load(Ordering::Relaxed),
        embed_ms: EMBED_MS.load(Ordering::Relaxed),
        embed_errors: EMBED_ERRORS.load(Ordering::Relaxed),
    }
}

/// Where ollama is, for chat; embeddings go through [`Embedder`].
pub struct Ollama {
    pub url: String,
    pub model: String,
}

impl Ollama {
    pub fn from_env() -> Ollama {
        Ollama {
            url: std::env::var("OLLAMA_URL").unwrap_or_else(|_| "http://localhost:11434".into()),
            model: std::env::var("EMBED_MODEL").unwrap_or_else(|_| "nomic-embed-text".into()),
        }
    }

    /// Load the embedding model in the background, with no deadline, and return at once: a
    /// detached `curl` that outlives this process. For session start, so the first hook lookup
    /// finds the model warm.
    fn warm(&self) {
        let keep = std::env::var("MEM_EMBED_KEEP_ALIVE").unwrap_or_else(|_| "30m".into());
        let body = json!({ "model": self.model, "input": ["warm"], "keep_alive": keep }).to_string();
        let _ = Command::new("curl")
            .args(["-s", "--max-time", "120", "-X", "POST", &format!("{}/api/embed", self.url), "-H", "Content-Type: application/json", "-d", &body])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }

    /// Embed a batch in one call. Errors (ollama down, model not pulled, no curl) are returned
    /// as strings so callers can fall back to lexical.
    fn embed(&self, inputs: &[String], limit: Duration) -> Result<Vec<Vec<f32>>, String> {
        // Keep the model loaded between calls: hook lookups run on a 2 s deadline, and a cold load
        // (~14 s after an ollama restart) cancelled by that deadline never finishes, so every lookup
        // would fall back to lexical. OLLAMA_KEEP_ALIVE-style values; default 30m.
        let keep = std::env::var("MEM_EMBED_KEEP_ALIVE").unwrap_or_else(|_| "30m".into());
        let body = json!({ "model": self.model, "input": inputs, "keep_alive": keep }).to_string();
        let max_time = format!("{:.3}", limit.as_secs_f64());
        let mut child = Command::new("curl")
            .args([
                "-s", "--max-time", &max_time, "-X", "POST",
                &format!("{}/api/embed", self.url),
                "-H", "Content-Type: application/json", "--data-binary", "@-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("curl spawn failed (is curl installed?): {e}"))?;
        child
            .stdin
            .take()
            .ok_or("no curl stdin")?
            .write_all(body.as_bytes())
            .map_err(|e| e.to_string())?;
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        if out.stdout.is_empty() {
            return Err("empty response — is `ollama serve` running on 11434?".into());
        }
        let v: Value =
            serde_json::from_slice(&out.stdout).map_err(|e| format!("bad ollama response: {e}"))?;
        if let Some(err) = v.get("error").and_then(|e| e.as_str()) {
            return Err(format!("ollama error: {err} (try `ollama pull {}`)", self.model));
        }
        let arr = v
            .get("embeddings")
            .and_then(|e| e.as_array())
            .ok_or("ollama response had no `embeddings`")?;
        let mut vecs = Vec::with_capacity(arr.len());
        for row in arr {
            let r = row.as_array().ok_or("embedding row was not an array")?;
            vecs.push(r.iter().map(|x| x.as_f64().unwrap_or(0.0) as f32).collect());
        }
        Ok(vecs)
    }
}

/// The judge for background passes (consolidate, dream, sweep) when `JUDGE_MODEL` is unset. On 458
/// real pairs it disagreed with Sonnet 5.6 on 25, none of them seriously, and it beat the local
/// judges (docs/design/judges.md). Saves keep a Sonnet judge: there Haiku rejects good memories.
pub const BACKGROUND_JUDGE: &str = "claude:haiku";

/// `JUDGE_MODEL`, else [`BACKGROUND_JUDGE`].
pub fn background_judge() -> String {
    std::env::var("JUDGE_MODEL").ok().filter(|m| !m.trim().is_empty()).unwrap_or_else(|| BACKGROUND_JUDGE.into())
}

// --- pluggable chat providers ------------------------------------------------------------

/// Where a chat/judgment call goes — THE provider seam. Parsed from the one string every
/// consumer already threads from env, so providers are switchable without touching a call site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatBackend {
    /// Ollama over HTTP (curl), `format: json`, temperature 0 — the historical default.
    Ollama { model: String },
    /// The Claude Code CLI (`claude -p`), tools disabled, custom system prompt, JSON envelope.
    /// `None` model = the CLI's configured default.
    ClaudeCode { model: Option<String> },
    /// The Claude API itself (`POST /v1/messages`, curl), signed in by [`anthropic_auth`]. For a
    /// hosted store: no CLI to install or sign in, and API credits apply.
    Anthropic { model: String },
}

/// Parse a model ref: `<provider>:<model>` with known provider prefixes, else ollama.
///   - `claude` / `claude:<m>` / `claude-code[:<m>]` → Claude Code (`<m>` e.g. sonnet/opus/haiku)
///   - `anthropic:<m>` → the Claude API; `sonnet`/`haiku`/`opus` name the current one of each
///   - `ollama:<m>` → ollama, explicitly
///   - anything else → ollama with the ref verbatim (bare ollama tags like `qwen2.5:7b`
///     contain `:`, so ONLY the known prefixes above are treated as providers)
pub fn parse_model_ref(model: &str) -> ChatBackend {
    match model.split_once(':') {
        Some(("claude" | "claude-code", m)) => {
            ChatBackend::ClaudeCode { model: (!m.is_empty()).then(|| m.to_string()) }
        }
        Some(("anthropic", m)) => ChatBackend::Anthropic {
            model: match m {
                "" | "sonnet" => "claude-sonnet-5-6",
                "haiku" => "claude-haiku-5-5",
                "opus" => "claude-opus-5-6",
                id => id,
            }
            .to_string(),
        },
        Some(("ollama", m)) => ChatBackend::Ollama { model: m.to_string() },
        None if model == "claude" || model == "claude-code" => ChatBackend::ClaudeCode { model: None },
        _ => ChatBackend::Ollama { model: model.to_string() },
    }
}

/// One-shot structured chat, provider-dispatched on the model ref (see [`parse_model_ref`]).
/// Returns the model's parsed JSON object; errors (provider down, model not pulled, non-JSON)
/// come back as strings so callers degrade gracefully. `url` is the ollama base URL — ignored
/// by the Claude Code backend.
pub fn chat_json(url: &str, model: &str, system: &str, user: &str) -> Result<Value, String> {
    // Counters wrap the DISPATCH, not one backend: a claude:sonnet judgment is metered in the
    // worker ledger exactly like an ollama one (attempts count even on failure — the wall-clock
    // and the spawn were still burned).
    let t0 = std::time::Instant::now();
    let r = match parse_model_ref(model) {
        ChatBackend::ClaudeCode { model } => claude_chat_json(model.as_deref(), system, user),
        ChatBackend::Anthropic { model } => anthropic_chat_json(&model, system, user),
        ChatBackend::Ollama { model } => ollama_chat_json(url, &model, system, user),
    };
    CHAT_CALLS.fetch_add(1, Ordering::Relaxed);
    if r.is_err() {
        CHAT_ERRORS.fetch_add(1, Ordering::Relaxed);
    }
    CHAT_MS.fetch_add(t0.elapsed().as_millis() as u64, Ordering::Relaxed);
    r
}

/// Set in the environment of every `claude -p` endoxa spawns as a model call. Hooks that see it
/// are running inside endoxa's own judge, not a user's session.
pub const CHILD_ENV: &str = "MEM_CHILD";

/// Chat via the **Claude Code CLI** — the frontier-agent-as-model-provider path (the N4
/// "maximum judge" made ambient). Design choices, each load-bearing:
///   - `--tools ""` + `--max-turns 1`: a pure model call — the judge must not browse the repo;
///   - `--safe-mode`: no MCP servers, CLAUDE.md, plugins or hooks. `--tools ""` drops only the
///     built-in tools, so without this every connector on the account sends its tool definitions
///     with each judgment (measured: 790k input tokens a call on one account, 2k with it);
///   - `--system-prompt` REPLACES the CLI's default agent prompt (and with it the project
///     context), and the child runs from a neutral temp cwd so the surrounding repo's
///     CLAUDE.md can't leak into a judgment;
///   - prompt via stdin (judgment prompts exceed sane argv);
///   - `--output-format json` envelope → `result` text → tolerant JSON extraction (Claude has
///     no `format: json` forcing, so fenced/prefixed JSON is normalized by `extract_json`).
///   - `MEM_CHILD=1` in the child's env: Claude Code passes it on to its hooks, so the endoxa
///     plugin's `mem hook` sees it is inside one of our own model calls and stays out (no
///     session record, no event line, no context). Without it every judge/prejudge call logged a
///     SessionStart and counted as a session in `mem stats`, half of each A/B arm.
/// `CLAUDE_BIN` overrides the binary; `CLAUDE_CHAT_ARGS` appends raw extra flags (e.g.
/// `--effort low` or `--max-budget-usd 0.5`), whitespace-split.
pub fn claude_chat_json(model: Option<&str>, system: &str, user: &str) -> Result<Value, String> {
    let bin = std::env::var("CLAUDE_BIN").unwrap_or_else(|_| "claude".into());
    let mut cmd = Command::new(&bin);
    cmd.args(["-p", "--output-format", "json", "--max-turns", "1", "--tools", "", "--safe-mode"]);
    cmd.args(["--system-prompt", system]);
    if let Some(m) = model {
        cmd.args(["--model", m]);
    }
    if let Ok(extra) = std::env::var("CLAUDE_CHAT_ARGS") {
        cmd.args(extra.split_whitespace());
    }
    cmd.current_dir(std::env::temp_dir());
    cmd.env(CHILD_ENV, "1").env_remove("MEM_SESSION");
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("`{bin}` spawn failed (is Claude Code installed?): {e}"))?;
    child.stdin.take().ok_or("no claude stdin")?.write_all(user.as_bytes()).map_err(|e| e.to_string())?;
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() || out.stdout.is_empty() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("claude CLI failed: {}", err.trim().chars().take(300).collect::<String>()));
    }
    let v: Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("bad claude envelope: {e}"))?;
    if v.get("is_error").and_then(Value::as_bool).unwrap_or(false) {
        return Err(format!("claude error: {}", v.get("result").and_then(Value::as_str).unwrap_or("?")));
    }
    let content = v
        .get("result")
        .and_then(Value::as_str)
        .ok_or("no `result` in claude envelope")?;
    extract_json(content)
}

/// A curl config string: quoted, with `\` and `"` escaped (curl's config syntax).
fn curl_quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n").replace('\r', "\\r").replace('\t', "\\t"))
}

/// One HTTP request through curl; `(status, body)`. Everything (URL, headers, body) goes to curl
/// as a config on stdin, never on the command line, so keys and tokens don't show up in `ps`.
/// Redirects are not followed. `Err` only when no HTTP answer came back.
pub fn http_request(method: &str, url: &str, headers: &[(&str, &str)], body: Option<&str>, secs: u32) -> Result<(u16, String), String> {
    curl(None, method, url, headers, body, Duration::from_secs(secs.into())).map(|a| (a.status, a.body))
}

struct Answer {
    status: u16,
    body: String,
    /// The Retry-After header, in seconds.
    retry_after: Option<u64>,
}

/// A model call. A server makes several for each memory saved, and starting curl for each, with a new TLS
/// connection, cost it more CPU than all the rest of a save. So a server keeps its connections open.
fn model_call(url: &str, headers: &[(&str, &str)], body: &str, limit: Duration) -> Result<Answer, String> {
    #[cfg(feature = "kept")]
    {
        let start = Instant::now();
        match kept::post(url, headers, body, limit) {
            Err(e) => {
                // The other side may close a connection just as we use it. Asking a model twice does no harm.
                let left = limit.saturating_sub(start.elapsed());
                if left < Duration::from_millis(100) {
                    return Err(e);
                }
                curl(None, "POST", url, headers, Some(body), left)
            }
            answer => answer,
        }
    }
    #[cfg(not(feature = "kept"))]
    curl(None, "POST", url, headers, Some(body), limit)
}

#[cfg(feature = "kept")]
mod kept {
    use super::{Answer, Duration};
    use std::sync::OnceLock;

    pub fn post(url: &str, headers: &[(&str, &str)], body: &str, limit: Duration) -> Result<Answer, String> {
        static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
        let agent = AGENT.get_or_init(|| {
            ureq::Agent::config_builder()
                .http_status_as_error(false)
                .max_redirects(0)
                .max_redirects_will_error(false)
                .max_idle_connections(64)
                .max_idle_connections_per_host(32)
                .max_idle_age(Duration::from_secs(90))
                .build()
                .into()
        });
        let mut r = agent.post(url).config().timeout_global(Some(limit)).build();
        for (k, v) in headers {
            r = r.header(*k, *v);
        }
        let mut a = r.send(body).map_err(|e| e.to_string())?;
        let retry_after = a.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|s| s.trim().parse().ok());
        Ok(Answer { status: a.status().as_u16(), body: a.body_mut().read_to_string().map_err(|e| e.to_string())?, retry_after })
    }
}

/// [`http_request`], over a unix socket when one is given.
fn curl(socket: Option<&str>, method: &str, url: &str, headers: &[(&str, &str)], body: Option<&str>, limit: Duration) -> Result<Answer, String> {
    let mut cfg = format!("url = {}\nrequest = {}\nsilent\nshow-error\nmax-time = {:.3}\n", curl_quote(url), curl_quote(method), limit.as_secs_f64());
    cfg.push_str(&format!("write-out = {}\n", curl_quote("\n%{http_code} %header{retry-after}")));
    if let Some(s) = socket {
        cfg.push_str(&format!("unix-socket = {}\nnoproxy = \"*\"\n", curl_quote(s)));
    }
    for (k, v) in headers {
        cfg.push_str(&format!("header = {}\n", curl_quote(&format!("{k}: {v}"))));
    }
    if let Some(b) = body {
        // data-raw: a body that starts with `@` is a body, not a file name
        cfg.push_str(&format!("data-raw = {}\n", curl_quote(b)));
    }
    let mut child = Command::new("curl")
        .args(["--config", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("curl spawn failed: {e}"))?;
    child.stdin.take().ok_or("no curl stdin")?.write_all(cfg.as_bytes()).map_err(|e| e.to_string())?;
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let (body, code) = text.rsplit_once('\n').unwrap_or(("", text.as_str()));
    let mut tail = code.split_whitespace(); // before curl 7.84 the header comes out as its own name
    match tail.next().and_then(|c| c.parse::<u16>().ok()).unwrap_or(0) {
        0 => Err(String::from_utf8_lossy(&out.stderr).trim().chars().take(200).collect()),
        status => Ok(Answer { status, body: body.to_string(), retry_after: tail.next().and_then(|s| s.parse().ok()) }),
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn anthropic_url(path: &str) -> String {
    let base = env("ANTHROPIC_BASE_URL").unwrap_or_else(|| "https://api.anthropic.com".into());
    format!("{}{path}", base.trim_end_matches('/'))
}

/// The message in a Claude API error body.
fn anthropic_error(text: &str) -> String {
    let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    v["error"]["message"].as_str().unwrap_or("no message").chars().take(300).collect()
}

/// The audience of the Fly token traded for a Claude one. The federation rule has to name the same.
const IDENTITY_AUDIENCE: &str = "https://api.anthropic.com";

/// An access token minted for this process, and when it runs out.
static ACCESS: Mutex<Option<(String, Instant)>> = Mutex::new(None);

/// Whether Claude API calls sign in as this Fly machine rather than with a key.
pub fn anthropic_federated() -> bool {
    env("ANTHROPIC_API_KEY").is_none() && env("ANTHROPIC_FEDERATION_RULE_ID").is_some()
}

/// The headers that sign a Claude API call in: `ANTHROPIC_API_KEY` when set (it wins, as in
/// Anthropic's SDKs), else a short-lived token traded for the Fly machine's own identity.
fn anthropic_auth() -> Result<Vec<(&'static str, String)>, String> {
    if let Some(key) = env("ANTHROPIC_API_KEY") {
        return Ok(vec![("x-api-key", key)]);
    }
    if !anthropic_federated() {
        return Err("neither ANTHROPIC_API_KEY nor ANTHROPIC_FEDERATION_RULE_ID is set".into());
    }
    Ok(vec![("Authorization", format!("Bearer {}", access_token()?)), ("anthropic-beta", "oauth-2025-04-20".into())])
}

/// Sign in as this Fly machine now, so a wrong setup shows at startup and not at the first save.
pub fn anthropic_sign_in() -> Result<(), String> {
    access_token().map(|_| ())
}

/// The current access token, traded again in its last two minutes. If that fails, the old one is
/// used until 30 seconds before it ends. The lock is held throughout, so calls side by side share a trade.
fn access_token() -> Result<String, String> {
    let mut held = ACCESS.lock().unwrap_or_else(|e| e.into_inner());
    let left = held.as_ref().map_or(Duration::ZERO, |(_, end)| end.saturating_duration_since(Instant::now()));
    if left <= Duration::from_secs(120) {
        match exchange() {
            Ok(fresh) => *held = Some(fresh),
            Err(e) if left <= Duration::from_secs(30) => return Err(e),
            Err(_) => {}
        }
    }
    held.as_ref().map(|(t, _)| t.clone()).ok_or_else(|| "no access token".into())
}

/// Trade a fresh Fly identity token for a Claude access token (workload identity federation, the
/// RFC 7523 grant). A Fly token carries a `jti` and Anthropic takes each only once, so it is never
/// kept. Ids come from the variables Anthropic's SDKs read; `MEM_FLY_SOCKET` moves the socket.
fn exchange() -> Result<(String, Instant), String> {
    let need = |name: &str| env(name).ok_or_else(|| format!("{name} is not set"));
    let mut body = json!({
        "grant_type": "urn:ietf:params:oauth:grant-type:jwt-bearer",
        "federation_rule_id": need("ANTHROPIC_FEDERATION_RULE_ID")?,
        "organization_id": need("ANTHROPIC_ORGANIZATION_ID")?,
    });
    for (field, name) in [("service_account_id", "ANTHROPIC_SERVICE_ACCOUNT_ID"), ("workspace_id", "ANTHROPIC_WORKSPACE_ID")] {
        if let Some(v) = env(name) {
            body[field] = v.into();
        }
    }
    let json_type = ("Content-Type", "application/json");
    let socket = env("MEM_FLY_SOCKET").unwrap_or_else(|| "/.fly/api".into());
    let ask = json!({ "aud": IDENTITY_AUDIENCE }).to_string();
    let Answer { status, body: text, .. } = curl(Some(&socket), "POST", "http://localhost/v1/tokens/oidc", &[json_type], Some(&ask), Duration::from_secs(10))
        .map_err(|e| format!("no Fly identity (is this a Fly machine?): {e}"))?;
    if status != 200 {
        return Err(format!("Fly refused an identity token: {status}"));
    }
    body["assertion"] = find_jwt(&text).ok_or("Fly's answer held no identity token")?.into();

    let asked = Instant::now();
    let headers = [json_type, ("anthropic-beta", "oauth-2025-04-20,oidc-federation-2026-04-01")];
    let (status, text) = http_request("POST", &anthropic_url("/v1/oauth/token"), &headers, Some(&body.to_string()), 30)?;
    if status != 200 {
        return Err(format!("Claude sign-in {status}: {} (the reason is in the Claude Console, under Workload identity > History)", anthropic_error(&text)));
    }
    let v: Value = serde_json::from_str(&text).map_err(|_| "Claude sign-in: unreadable answer")?;
    let (token, secs) = (v["access_token"].as_str(), v["expires_in"].as_u64());
    let (Some(token), Some(secs)) = (token, secs) else { return Err("Claude sign-in: no token in the answer".into()) };
    Ok((token.to_string(), asked + Duration::from_secs(secs)))
}

/// The JWT in Fly's answer. Fly documents that one comes back but not whether it is wrapped in JSON,
/// so this takes it either way.
fn find_jwt(text: &str) -> Option<&str> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || "-_.".contains(c))).find(|w| w.starts_with("eyJ") && w.matches('.').count() == 2)
}

/// Chat via the Claude API, signed in by [`anthropic_auth`]. `ANTHROPIC_BASE_URL` overrides the
/// host, `ANTHROPIC_EFFORT` (low…max) sets the effort; unset leaves the model's default.
/// How long one Claude API call may take. A server whose callers give up sooner sets `MEM_CHAT_SECS`.
fn chat_secs() -> u32 {
    env("MEM_CHAT_SECS").and_then(|s| s.parse().ok()).unwrap_or(120)
}

fn anthropic_chat_json(model: &str, system: &str, user: &str) -> Result<Value, String> {
    let auth = anthropic_auth()?;
    let mut body = json!({
        "model": model,
        "max_tokens": 16000, // thinking counts toward it
        "system": system,
        "messages": [{ "role": "user", "content": user }],
    });
    if let Some(e) = env("ANTHROPIC_EFFORT") {
        body["output_config"] = json!({ "effort": e });
    }
    let mut headers = vec![("Content-Type", "application/json"), ("anthropic-version", "2026-10-21")];
    headers.extend(auth.iter().map(|(k, v)| (*k, v.as_str())));
    let Answer { status, body: text, .. } = model_call(&anthropic_url("/v1/messages"), &headers, &body.to_string(), Duration::from_secs(chat_secs().into()))?;
    if status == 401 {
        // Revoked early, or the rule changed: the next call signs in again.
        *ACCESS.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    if status != 200 {
        return Err(format!("Claude API {status}: {}", anthropic_error(&text)));
    }
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    add_tokens([(model.to_string(), billed(&v["usage"]))].into());
    anthropic_reply(&v)
}

/// (in, out) of a response's `usage`. Thinking is part of what comes out.
fn billed(usage: &Value) -> (u64, u64) {
    let n = |k: &str| usage[k].as_u64().unwrap_or(0);
    (n("input_tokens") + n("cache_creation_input_tokens") + n("cache_read_input_tokens"), n("output_tokens"))
}

/// The JSON object in a Messages API response. Thinking blocks are skipped; a refusal or a reply
/// cut off by `max_tokens` is an error, not a verdict.
fn anthropic_reply(v: &Value) -> Result<Value, String> {
    let stop = v["stop_reason"].as_str().unwrap_or("");
    if stop != "end_turn" && stop != "stop_sequence" {
        return Err(format!("Claude API stopped early: {stop}"));
    }
    let text: String = v["content"].as_array().into_iter().flatten().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect();
    extract_json(&text)
}

/// Tolerant "the model was asked for JSON" parsing: direct → fenced (```json … ```) →
/// the last `{…}` in the text, since a model that corrects itself writes its answer twice. Providers without hard JSON forcing (Claude) need this; harmless
/// for those with it (ollama).
pub fn extract_json(text: &str) -> Result<Value, String> {
    let t = text.trim();
    if let Ok(v) = serde_json::from_str(t) {
        return Ok(v);
    }
    let stripped = t
        .strip_prefix("```json")
        .or_else(|| t.strip_prefix("```"))
        .map(|s| s.strip_suffix("```").unwrap_or(s).trim())
        .unwrap_or(t);
    if let Ok(v) = serde_json::from_str(stripped) {
        return Ok(v);
    }
    let (mut last, mut rest) = (None, t);
    while let Some(at) = rest.find('{') {
        rest = &rest[at..];
        let mut objects = serde_json::Deserializer::from_str(rest).into_iter::<Value>();
        match objects.next() {
            Some(Ok(v)) => {
                rest = &rest[objects.byte_offset()..];
                last = Some(v);
            }
            // An answer cut short or malformed: neither an object inside it nor the one it corrects is the answer.
            _ if rest[1..].trim_start().starts_with('"') => {
                last = None;
                break;
            }
            // Braces in prose.
            _ => rest = &rest[1..],
        }
    }
    if let Some(v) = last {
        return Ok(v);
    }
    Err(format!("model returned non-JSON: {}", t.chars().take(200).collect::<String>()))
}

/// One-shot structured chat against an Ollama generation model (e.g. qwen2.5). Forces JSON
/// output (`format: json`, temperature 0) and returns the parsed object. Used by the judgment
/// linker. Errors (ollama down, model not pulled, non-JSON) come back as strings.
fn ollama_chat_json(url: &str, model: &str, system: &str, user: &str) -> Result<Value, String> {
    let body = json!({
        "model": model,
        "messages": [
            { "role": "system", "content": system },
            { "role": "user", "content": user }
        ],
        "stream": false,
        "format": "json",
        "options": { "temperature": 0 }
    })
    .to_string();
    let mut child = Command::new("curl")
        .args([
            "-s", "--max-time", "120", "-X", "POST",
            &format!("{url}/api/chat"),
            "-H", "Content-Type: application/json", "--data-binary", "@-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("curl spawn failed: {e}"))?;
    child.stdin.take().ok_or("no curl stdin")?.write_all(body.as_bytes()).map_err(|e| e.to_string())?;
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if out.stdout.is_empty() {
        return Err("empty response — is `ollama serve` running?".into());
    }
    let v: Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("bad ollama response: {e}"))?;
    if let Some(err) = v.get("error").and_then(|e| e.as_str()) {
        return Err(format!("ollama error: {err} (try `ollama pull {model}`)"));
    }
    let content = v
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        .ok_or("no message.content in chat response")?;
    serde_json::from_str(content).map_err(|e| format!("judge returned non-JSON ({e}): {content}"))
}

/// Where a model's vectors are kept in a store: the sidecar and the JSON.
pub fn cache_paths(dir: &Path, model: &str) -> [std::path::PathBuf; 2] {
    let own: String = match model.strip_prefix("cloudflare:") {
        Some(m) => m.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' { c } else { '-' }).collect::<String>() + ".",
        None => String::new(),
    };
    let own = own.trim_start_matches('-');
    ["bin", "json"].map(|x| dir.join(format!(".embeddings.{own}{x}")))
}

/// Load the vector cache. Fast path is the **binary sidecar** `.embeddings.bin` (ROADMAP
/// scale-path step 1: the measured cold-start bottleneck is the embeddings-JSON *parse*, not
/// embed compute); `.embeddings.json` stays the durable, git-committable form (corpora ship
/// it) and the authority whenever it is newer than the sidecar — in which case the sidecar is
/// transparently rebuilt. Both are derived caches over L0; deleting either is always safe.
/// Models in ollama share the one pair of files, as they always have; a Cloudflare model has its own, so
/// that switching to it and back never means embedding the store again.
pub fn load_cache(dir: &Path, model: &str) -> HashMap<String, Vec<f32>> {
    let [bin_path, json_path] = cache_paths(dir, model);
    let mtime = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    if let (Some(bt), jt) = (mtime(&bin_path), mtime(&json_path)) {
        if jt.map_or(true, |jt| bt >= jt) {
            if let Some(map) = load_bin(&bin_path, model) {
                return map;
            }
        }
    }
    let map = load_json(&json_path, model);
    if !map.is_empty() {
        let _ = save_bin(&bin_path, model, &map); // migrate: next load takes the fast path
    }
    map
}

fn load_json(path: &Path, model: &str) -> HashMap<String, Vec<f32>> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        return HashMap::new();
    };
    if v.get("model").and_then(|m| m.as_str()) != Some(model) {
        return HashMap::new();
    }
    let mut map = HashMap::new();
    if let Some(obj) = v.get("vectors").and_then(|x| x.as_object()) {
        for (k, val) in obj {
            if let Some(arr) = val.as_array() {
                map.insert(k.clone(), arr.iter().map(|x| x.as_f64().unwrap_or(0.0) as f32).collect());
            }
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cloudflare_models_vectors_leave_the_local_ones_alone() {
        let d = tmpdir("two-models");
        let cf = "cloudflare:@cf/qwen/qwen3-embedding-0.6b";
        save_cache(&d, "nomic-embed-text", &sample());
        assert!(load_cache(&d, cf).is_empty());
        save_cache(&d, cf, &HashMap::from([("b_aaa".to_string(), vec![1.0f32; 1024])]));
        assert_eq!(load_cache(&d, "nomic-embed-text"), sample());
        assert_eq!(load_cache(&d, cf)["b_aaa"].len(), 1024);
        assert!(d.join(".embeddings.cf-qwen-qwen3-embedding-0.6b.json").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_fly_token_is_found_bare_or_in_json() {
        for text in ["eyJh.eyJz.s-_g\n", r#""eyJh.eyJz.s-_g""#, r#"{"token":"eyJh.eyJz.s-_g"}"#] {
            assert_eq!(find_jwt(text), Some("eyJh.eyJz.s-_g"), "{text}");
        }
        assert_eq!(find_jwt(r#"{"error":"no"}"#), None);
    }

    #[test]
    fn model_refs_route_to_the_right_provider() {
        // bare refs stay ollama — including tags that CONTAIN ':' (the back-compat trap)
        assert_eq!(parse_model_ref("qwen2.5:7b"), ChatBackend::Ollama { model: "qwen2.5:7b".into() });
        assert_eq!(parse_model_ref("gemma2:9b"), ChatBackend::Ollama { model: "gemma2:9b".into() });
        // explicit ollama prefix unwraps
        assert_eq!(parse_model_ref("ollama:qwen2.5:7b"), ChatBackend::Ollama { model: "qwen2.5:7b".into() });
        // claude, with and without a model
        assert_eq!(parse_model_ref("claude"), ChatBackend::ClaudeCode { model: None });
        assert_eq!(parse_model_ref("claude:sonnet"), ChatBackend::ClaudeCode { model: Some("sonnet".into()) });
        assert_eq!(parse_model_ref("claude-code:opus"), ChatBackend::ClaudeCode { model: Some("opus".into()) });
        assert_eq!(parse_model_ref("claude-code"), ChatBackend::ClaudeCode { model: None });
        // a full model id rides through the claude prefix untouched
        assert_eq!(
            parse_model_ref("claude:claude-haiku-4-5-20251001"),
            ChatBackend::ClaudeCode { model: Some("claude-haiku-4-5-20251001".into()) }
        );
    }

    #[test]
    fn the_claude_api_is_its_own_provider() {
        let m = |s: &str| ChatBackend::Anthropic { model: s.into() };
        assert_eq!(parse_model_ref("anthropic:sonnet"), m("claude-sonnet-5-6"));
        assert_eq!(parse_model_ref("anthropic:haiku"), m("claude-haiku-5-5"));
        assert_eq!(parse_model_ref("anthropic:claude-opus-5-5"), m("claude-opus-5-5"));

        let reply = json!({ "stop_reason": "end_turn", "content": [{ "type": "thinking", "thinking": "{\"no\":1}" }, { "type": "text", "text": "```json\n{\"ok\":true}\n```" }] });
        assert_eq!(anthropic_reply(&reply).unwrap()["ok"], true);
        assert_eq!(billed(&json!({ "input_tokens": 10, "cache_read_input_tokens": 5, "output_tokens": 7 })), (15, 7));
        assert!(anthropic_reply(&json!({ "stop_reason": "refusal", "content": [] })).is_err());
        assert!(anthropic_reply(&json!({ "stop_reason": "max_tokens", "content": [{ "type": "text", "text": "{}" }] })).is_err());
    }

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("memvec-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn sample() -> HashMap<String, Vec<f32>> {
        let mut m = HashMap::new();
        m.insert("b_aaa".to_string(), vec![0.25f32, -1.5, 3.0]);
        m.insert("b_bbb".to_string(), vec![0.0f32; 768]);
        m
    }

    #[test]
    fn sidecar_round_trips_and_is_preferred() {
        let d = tmpdir("roundtrip");
        save_cache(&d, "nomic-embed-text", &sample());
        assert!(d.join(".embeddings.bin").is_file(), "sidecar written");
        // bin path used (delete json to prove it): identical content back
        std::fs::remove_file(d.join(".embeddings.json")).unwrap();
        let back = load_cache(&d, "nomic-embed-text");
        assert_eq!(back, sample(), "binary round-trip is exact (f32 bit-precise)");
        // wrong model → cache miss, never wrong vectors
        assert!(load_cache(&d, "other-model").is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn newer_json_wins_and_rebuilds_the_sidecar() {
        let d = tmpdir("freshness");
        save_cache(&d, "m", &sample());
        // hand-edit the JSON afterwards (the committed corpus-cache workflow) — json is now newer
        std::thread::sleep(std::time::Duration::from_millis(20));
        let doc = json!({ "model": "m", "vectors": { "b_new": [1.0, 2.0] } });
        std::fs::write(d.join(".embeddings.json"), doc.to_string()).unwrap();
        let back = load_cache(&d, "m");
        assert_eq!(back.len(), 1);
        assert_eq!(back["b_new"], vec![1.0f32, 2.0]);
        // and the sidecar was rebuilt from it: json gone → bin still serves the new content
        std::fs::remove_file(d.join(".embeddings.json")).unwrap();
        assert_eq!(load_cache(&d, "m")["b_new"], vec![1.0f32, 2.0]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn corrupt_sidecar_falls_back_to_json() {
        let d = tmpdir("corrupt");
        save_cache(&d, "m", &sample());
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(d.join(".embeddings.bin"), b"MEMVEC1\0garbage").unwrap(); // truncated
        let back = load_cache(&d, "m");
        assert_eq!(back, sample(), "malformed sidecar → json authority, no panic");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn extract_json_tolerates_provider_quirks() {
        // clean
        assert_eq!(extract_json("{\"k\": 1}").unwrap()["k"], 1);
        // fenced (Claude's usual shape without JSON forcing)
        assert_eq!(extract_json("```json\n{\"kind\": \"attacks\"}\n```").unwrap()["kind"], "attacks");
        assert_eq!(extract_json("```\n{\"k\": true}\n```").unwrap()["k"], true);
        // prose-wrapped
        assert_eq!(extract_json("Here you go:\n{\"a\": [1,2]}\nHope that helps!").unwrap()["a"][0], 1);
        // a second answer that corrects the first
        let twice = "{\"s\": [\"repo\"]}\n\nWait, {repo} wasn't offered:\n```json\n{\"s\": [], \"a\": {\"k\": \"}\"}}\n```";
        assert_eq!(extract_json(twice).unwrap(), serde_json::json!({"s": [], "a": {"k": "}"}}));
        // cut short: not the object inside it, nor the answer it was correcting
        assert!(extract_json("{\"s\": 1, \"a\": {\"k\": 2}").is_err());
        assert!(extract_json("{\"s\": 1}\nCorrected: {\"s\": 2, \"a\": {\"k\": 2}").is_err());
        // garbage errors, not panics
        assert!(extract_json("no json here").is_err());
    }
}

/// Save the vector cache: JSON (durable/committable) + the binary sidecar (fast reload).
pub fn save_cache(dir: &Path, model: &str, cache: &HashMap<String, Vec<f32>>) {
    let [bin, json] = cache_paths(dir, model);
    let _ = save_json(&json, model, cache);
    let _ = save_bin(&bin, model, cache);
}

/// [`save_cache`] after a few additions. The sidecar takes milliseconds to write, and as the newer of
/// the two it is what the next load reads; the JSON takes most of the time and follows within ten
/// minutes of writing.
pub fn save_cache_soon(dir: &Path, model: &str, cache: &HashMap<String, Vec<f32>>) {
    let [bin, json] = cache_paths(dir, model);
    let fresh = std::fs::metadata(&json).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|e| e.as_secs() < 600);
    if !fresh {
        let _ = save_json(&json, model, cache);
    }
    let _ = save_bin(&bin, model, cache);
}

/// Written vector by vector: the whole document as one JSON value takes ten times its size in
/// memory. Renamed into place, so a reader never sees half of it.
fn save_json(path: &Path, model: &str, cache: &HashMap<String, Vec<f32>>) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let mut w = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
    write!(w, "{{\"model\":{},\"vectors\":{{", json!(model))?;
    let mut ids: Vec<&String> = cache.keys().collect();
    ids.sort();
    for (i, id) in ids.into_iter().enumerate() {
        write!(w, "{}{}:", if i > 0 { "," } else { "" }, json!(id))?;
        serde_json::to_writer(&mut w, &cache[id])?;
    }
    w.write_all(b"}}")?;
    w.flush()?;
    std::fs::rename(&tmp, path)
}

// Sidecar format (little-endian, length-prefixed; no alignment games):
//   magic "MEMVEC1\0" · u32 model_len · model utf8 · u32 count ·
//   count × ( u32 id_len · id utf8 · u32 vec_len · vec_len × f32 )
const BIN_MAGIC: &[u8; 8] = b"MEMVEC1\0";

fn save_bin(path: &Path, model: &str, cache: &HashMap<String, Vec<f32>>) -> std::io::Result<()> {
    let mut buf: Vec<u8> = Vec::with_capacity(64 + cache.len() * (32 + 768 * 4));
    buf.extend_from_slice(BIN_MAGIC);
    buf.extend_from_slice(&(model.len() as u32).to_le_bytes());
    buf.extend_from_slice(model.as_bytes());
    buf.extend_from_slice(&(cache.len() as u32).to_le_bytes());
    for (id, vec) in cache {
        buf.extend_from_slice(&(id.len() as u32).to_le_bytes());
        buf.extend_from_slice(id.as_bytes());
        buf.extend_from_slice(&(vec.len() as u32).to_le_bytes());
        for f in vec {
            buf.extend_from_slice(&f.to_le_bytes());
        }
    }
    // write-then-rename so a killed process never leaves a truncated sidecar in place
    let tmp = path.with_extension(format!("bin.{}.tmp", std::process::id()));
    std::fs::write(&tmp, &buf)?;
    std::fs::rename(&tmp, path)
}

/// `None` on any malformation (bad magic, wrong model, truncation) → caller falls back to
/// JSON and rewrites the sidecar. Corruption can never poison the cache, only slow one load.
fn load_bin(path: &Path, model: &str) -> Option<HashMap<String, Vec<f32>>> {
    let buf = std::fs::read(path).ok()?;
    let mut at = 0usize;
    let take = |at: &mut usize, n: usize| -> Option<&[u8]> {
        let s = buf.get(*at..*at + n)?;
        *at += n;
        Some(s)
    };
    let u32_at = |at: &mut usize| -> Option<u32> {
        take(at, 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    if take(&mut at, 8)? != BIN_MAGIC {
        return None;
    }
    let mlen = u32_at(&mut at)? as usize;
    if std::str::from_utf8(take(&mut at, mlen)?).ok()? != model {
        return None;
    }
    let count = u32_at(&mut at)? as usize;
    let mut map = HashMap::with_capacity(count);
    for _ in 0..count {
        let ilen = u32_at(&mut at)? as usize;
        let id = std::str::from_utf8(take(&mut at, ilen)?).ok()?.to_string();
        let vlen = u32_at(&mut at)? as usize;
        let raw = take(&mut at, vlen * 4)?;
        let vec: Vec<f32> = raw
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
        map.insert(id, vec);
    }
    Some(map)
}

#[cfg(all(test, feature = "kept"))]
mod kept_tests {
    use super::{model_call, Duration};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::Arc;

    /// Answers `per` requests on each connection, the one after that by hanging up. Counts connections.
    fn model(per: usize) -> (String, Arc<AtomicUsize>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", l.local_addr().unwrap());
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                seen.fetch_add(1, SeqCst);
                std::thread::spawn(move || {
                    let mut s = s.unwrap();
                    let mut r = BufReader::new(s.try_clone().unwrap());
                    for n in 0.. {
                        let mut len = 0;
                        loop {
                            let mut line = String::new();
                            if r.read_line(&mut line).unwrap_or(0) == 0 {
                                return;
                            }
                            if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                                len = v.trim().parse().unwrap();
                            }
                            if line == "\r\n" {
                                break;
                            }
                        }
                        let mut body = vec![0; len];
                        r.read_exact(&mut body).unwrap();
                        if n == per {
                            return;
                        }
                        write!(s, "HTTP/1.1 429 Slow\r\nRetry-After: 7\r\nContent-Length: {len}\r\n\r\n{}", String::from_utf8(body).unwrap()).unwrap();
                    }
                });
            }
        });
        (url, count)
    }

    #[test]
    fn calls_share_a_connection_and_survive_its_end() {
        let (url, count) = model(3);
        for i in 0..4 {
            let a = model_call(&url, &[("X-A", "b")], &format!("hello {i}"), Duration::from_secs(5)).unwrap();
            assert_eq!((a.status, a.body, a.retry_after), (429, format!("hello {i}"), Some(7)));
            assert_eq!(count.load(SeqCst), if i < 3 { 1 } else { 2 });
        }
    }

    #[test]
    fn a_call_ends_at_its_limit() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap(); // takes the connection and never answers
        let start = std::time::Instant::now();
        assert!(model_call(&format!("http://{}/", l.local_addr().unwrap()), &[], "x", Duration::from_millis(400)).is_err());
        assert!(start.elapsed() < Duration::from_millis(900));
    }
}
