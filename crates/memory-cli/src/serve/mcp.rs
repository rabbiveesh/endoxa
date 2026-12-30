//! `/mcp` — the store as MCP tools (Streamable HTTP), for Claude sessions that can't run `mem`:
//! cloud sessions, claude.ai chats, a phone.
//!
//! Six tools: recall, expand, ask, remember, rate, and status (how the store itself is doing). There is no delete: forgetting stays with a
//! person at the store. Each call is handed to the viewer API's own handler as a request from a
//! remote client (`X-Mem-Context`, `X-Mem-Via: mcp`), so scoping, the prejudge and the event log
//! are the ones every other surface gets; this file only speaks the protocol and words the answer.
//!
//! Both protocol eras are served: 2026-07-28 (stateless, version and method on every request) and
//! the `initialize` handshake before it. Answers are always one JSON object, never a stream.
//!
//! A save whose check is slow is answered "stored, being checked". A client with the tasks extension
//! gets that as a task instead and polls it, so a claim sent back to be split reaches its author late
//! rather than never.
//!
//! A cloud session has no checkout to look at from here, so it names its repo.

use super::{oauth, Req, Resp, Server};
use crate::{analytics, client::enc};
use serde_json::{json, Map, Value};

const MODERN: &str = "2026-07-28";
/// Lets a client come back for an answer that takes longer than a call should.
const TASKS: &str = "io.modelcontextprotocol/tasks";
const LEGACY: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];

const INSTRUCTIONS: &str = "endoxa is the user's long-term memory across sessions: decisions, preferences, findings and dead ends from earlier work. \
Before starting a task, and whenever you are about to assume, investigate or choose something, call `recall` with a few words on it. \
Pass `repo` as owner/name and your `branch` when you are working in one. Check a memory against the code before relying on it: it was true when written. \
When you learn something a later session would need and couldn't read from the code (a decision and why, a preference, a cause you tracked down, something that didn't work), call `remember` with one self-contained claim per call. \
When you find that a memory you were shown is no longer true, don't leave it for the next session: save what is true now with `supersedes` naming it and what you saw in `evidence`. A user's decision or preference only changes when they say so. \
Don't store secrets, or what the repository already records. If recall asks for a rating, call `rate` once you've used the results.";

/// What a caller is known by: the start of its sign-in's id, for the event log; and what a memory it
/// saves records of it.
struct Caller(String, oauth::Seen);

pub fn route(s: &Server, r: &Req) -> Resp {
    if let Some(o) = r.headers.get("origin") {
        let own = r.headers.get("host").is_some_and(|h| o.ends_with(&format!("//{h}"))) || s.oauth.as_ref().is_some_and(|a| a.base == *o);
        if !own && o != "https://claude.ai" {
            return Resp::err(403, "cross-origin request refused");
        }
    }
    let caller = match authenticate(s, r) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    memory_store::view_as(memory_store::account(&caller.1).unwrap_or(""));
    memory_store::enter(oauth::store_of(&caller.1).as_deref());
    if r.method != "POST" {
        let mut resp = Resp::err(405, "POST JSON-RPC here");
        resp.extra.push(("Allow".into(), "POST".into()));
        return resp;
    }
    let Ok(msg) = serde_json::from_slice::<Value>(&r.body) else { return rpc_err(400, &Value::Null, -32700, "not JSON") };
    let Some(method) = msg["method"].as_str().filter(|_| msg["jsonrpc"] == "2.0") else {
        return rpc_err(400, &Value::Null, -32600, "send one JSON-RPC 2.0 request");
    };
    let Some(id) = msg.get("id").filter(|i| i.is_string() || i.is_number()) else {
        return Resp { status: 202, ctype: "application/json", body: vec![], extra: vec![] }; // a notification
    };
    let params = &msg["params"];
    // The body or the header can name the version; the modern era needs both, agreeing.
    let header = r.headers.get("mcp-protocol-version").map(String::as_str);
    let meta = params["_meta"]["io.modelcontextprotocol/protocolVersion"].as_str();
    let modern = meta.is_some() || header == Some(MODERN) || method == "server/discover";
    if modern {
        if let Err(resp) = check_modern(r, id, method, params, header, meta) {
            return resp;
        }
    } else if let Some(v) = header.filter(|v| method != "initialize" && !LEGACY.contains(v)) {
        return unsupported(id, v);
    }
    let info = json!({ "name": "endoxa", "title": "endoxa memory", "version": env!("CARGO_PKG_VERSION") });
    let result = match method {
        "server/discover" => json!({ "supportedVersions": versions(), "capabilities": if memory_store::queue().is_some() { json!({ "tools": {}, "extensions": { TASKS: {} } }) } else { json!({ "tools": {} }) }, "instructions": INSTRUCTIONS, "ttlMs": 300_000, "cacheScope": "private" }),
        "initialize" if !modern => {
            let asked = params["protocolVersion"].as_str().unwrap_or("");
            let v = LEGACY.iter().find(|v| **v == asked).unwrap_or(&LEGACY[0]);
            // Not a session we keep: an id the client echoes, so one conversation's calls can be
            // told apart in the event log.
            let mut resp = rpc(id, json!({ "protocolVersion": v, "capabilities": { "tools": {} }, "serverInfo": info, "instructions": INSTRUCTIONS }));
            resp.extra.push(("Mcp-Session-Id".into(), oauth::random()));
            return resp;
        }
        "ping" if !modern => json!({}),
        "tools/list" if modern => json!({ "tools": tools(), "ttlMs": 300_000, "cacheScope": "private" }),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => {
            let empty = Map::new();
            let args = match &params["arguments"] {
                Value::Object(a) => a,
                Value::Null => &empty,
                _ => return rpc_err(200, id, -32602, "arguments must be an object"),
            };
            let name = params["name"].as_str().unwrap_or("");
            let mut late = None;
            let said = call(s, r, &caller, name, args, &params["_meta"], &mut late);
            // A verdict that isn't in yet: a client that can come back for it gets the means to.
            let polls = modern && params["_meta"]["io.modelcontextprotocol/clientCapabilities"]["extensions"][TASKS].is_object();
            if let Some(mut task) = late.filter(|_| polls).and_then(|id| get_task(&id).ok().flatten()) {
                task["resultType"] = json!("task");
                task["_meta"] = json!({ "io.modelcontextprotocol/serverInfo": info });
                task.as_object_mut().unwrap().remove("result"); // decided this very moment: it is there at the first poll
                task["status"] = json!("working");
                return rpc(id, task);
            }
            match said {
                Some(Ok(text)) => json!({ "content": [{ "type": "text", "text": text }], "isError": false }),
                Some(Err(text)) => json!({ "content": [{ "type": "text", "text": text }], "isError": true }),
                None => return rpc_err(200, id, -32602, &format!("Unknown tool: {name}")),
            }
        }
        "tasks/get" | "tasks/cancel" | "tasks/update" if modern => match get_task(params["taskId"].as_str().unwrap_or("")) {
            Ok(Some(task)) if method == "tasks/get" => task,
            // A stored save is finished whatever its sender does now, so there is nothing to call off.
            Ok(Some(_)) => json!({}),
            Ok(None) => return rpc_err(200, id, -32602, "Task not found"),
            Err(_) => return rpc_err(200, id, -32603, "The memory's database isn't answering. The save is stored; ask again in a minute."),
        },
        _ => return rpc_err(if modern { 404 } else { 200 }, id, -32601, "Method not found"),
    };
    let mut result = result;
    if modern {
        result["resultType"] = json!("complete");
        result["_meta"] = json!({ "io.modelcontextprotocol/serverInfo": info });
    }
    rpc(id, result)
}

fn versions() -> Vec<&'static str> {
    std::iter::once(MODERN).chain(LEGACY).collect()
}

fn rpc(id: &Value, result: Value) -> Resp {
    Resp::json(200, json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn rpc_err(status: u16, id: &Value, code: i32, msg: &str) -> Resp {
    Resp::json(status, json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": msg } }))
}

fn unsupported(id: &Value, asked: &str) -> Resp {
    Resp::json(
        400,
        json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32022, "message": "Unsupported protocol version", "data": { "supported": versions(), "requested": asked } } }),
    )
}

/// 2026-07-28 mirrors the version, method and tool name into headers, and they must agree.
fn check_modern(r: &Req, id: &Value, method: &str, params: &Value, header: Option<&str>, meta: Option<&str>) -> Result<(), Resp> {
    let mismatch = |what: &str| Err(rpc_err(400, id, -32020, &format!("Header mismatch: {what} is missing or differs from the body")));
    if meta.is_none() || header != meta {
        return mismatch("MCP-Protocol-Version");
    }
    if meta != Some(MODERN) {
        return Err(unsupported(id, meta.unwrap_or("")));
    }
    if r.headers.get("mcp-method").map(String::as_str) != Some(method) {
        return mismatch("Mcp-Method");
    }
    let named = match method {
        "tools/call" => &params["name"],
        m if m.starts_with("tasks/") => &params["taskId"],
        _ => return Ok(()),
    };
    {
        let given = r.headers.get("mcp-name").cloned().unwrap_or_default();
        let given = match given.strip_prefix("=?base64?").and_then(|x| x.strip_suffix("?=")) {
            Some(b) => oauth::b64_decode(b).and_then(|b| String::from_utf8(b).ok()).unwrap_or_default(),
            None => given,
        };
        if given.is_empty() || *named != given.as_str() {
            return mismatch("Mcp-Name");
        }
    }
    Ok(())
}

/// A signed-in client's access token, or the server's own token. With neither set up (a local
/// server on loopback) the endpoint is as open as the viewer beside it.
fn authenticate(s: &Server, r: &Req) -> Result<Caller, Resp> {
    let bearer = r.headers.get("authorization").and_then(|v| v.split_once(' ')).filter(|(k, _)| k.eq_ignore_ascii_case("bearer")).map(|(_, t)| t.trim());
    if let (Some(auth), Some(t)) = (&s.oauth, bearer) {
        if let Some(g) = auth.grant_of(t) {
            return Ok(Caller(g.0, g.1));
        }
    }
    let plain = |signin: &str| vec![("via".to_string(), "mcp".to_string()), ("signin".into(), signin.into())];
    match (&s.token, bearer) {
        (None, _) if s.oauth.is_none() => return Ok(Caller("local".into(), plain("none"))),
        // The token says nothing about whose store it is for.
        (Some(t), Some(b)) if memory_store::stores().is_empty() && super::same(t, b) => return Ok(Caller("token".into(), plain("token"))),
        _ => {}
    }
    Err(match &s.oauth {
        Some(auth) => auth.challenge(bearer.is_some()),
        None => Resp::err(401, "send Authorization: Bearer <MEM_SERVE_TOKEN>"),
    })
}

// --- tools --------------------------------------------------------------------------------

fn tools() -> Value {
    let repo = json!({ "type": "string", "description": "The repository you are working in, as owner/name. Leave it out only when the task isn't about one." });
    let branch = json!({ "type": "string", "description": "The git branch you are on. Leave it out on the default branch." });
    let toolchains = json!({ "type": "array", "items": { "type": "string" }, "description": "Languages or tools in play, e.g. rust, node: also searches what is remembered about them." });
    let read = |title: &str| json!({ "title": title, "readOnlyHint": true, "openWorldHint": false });
    let mut all = json!([
        {
            "name": "recall",
            "title": "Recall memories",
            "description": "Search the user's long-term memory. Call it before starting a task and before assuming, investigating or choosing something: earlier sessions may have settled it. Returns ranked claims; expand one to see its evidence and what it replaced.",
            "inputSchema": { "type": "object", "properties": {
                "query": { "type": "string", "description": "A few words or a question on one topic." },
                "repo": repo, "branch": branch, "toolchains": toolchains,
                "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Most results to return (default 8)." }
            }, "required": ["query"], "additionalProperties": false },
            "annotations": read("Recall memories")
        },
        {
            "name": "expand",
            "title": "Expand a memory",
            "description": "Show one memory in full: its evidence, whether it still holds and why, and the memories linked to it.",
            "inputSchema": { "type": "object", "properties": {
                "ref": { "type": "string", "description": "The name shown in [brackets] by recall, or an id." },
                "repo": repo, "branch": branch
            }, "required": ["ref"], "additionalProperties": false },
            "annotations": read("Expand a memory")
        },
        {
            "name": "ask",
            "title": "Ask the memory",
            "description": "Get one answer reduced from several memories, with sources, conflicts and gaps. Slower than recall, because a model writes it; use it when the memories disagree or the answer is spread over many.",
            "inputSchema": { "type": "object", "properties": {
                "question": { "type": "string" },
                "repo": repo, "branch": branch, "toolchains": toolchains
            }, "required": ["question"], "additionalProperties": false },
            "annotations": read("Ask the memory")
        },
        {
            "name": "remember",
            "title": "Save a memory",
            "description": "Save one thing a later session would need and couldn't read from the code: a decision and its reason, a preference, a root cause, a dead end. One self-contained claim per call; a claim that packs several is sent back with the split. Never store secrets.",
            "inputSchema": { "type": "object", "properties": {
                "claim": { "type": "string", "description": "One sentence that makes sense on its own, with names instead of \"this\" or \"it\"." },
                "evidence": { "type": "string", "description": "Why it is true or how you know: the detail that doesn't belong in the claim." },
                "repo": repo,
                "everywhere": { "type": "boolean", "description": "True when it holds in every repository, like a personal preference. Needed when there is no repo." },
                "branch": { "type": "string", "description": "Only when the claim is true on this branch and nowhere else yet. Otherwise leave it out." },
                "toolchains": { "type": "array", "items": { "type": "string" }, "description": "Set when the claim is about a language or tool itself and holds wherever it is used, e.g. rust." },
                "supersedes": { "type": "string", "description": "The name shown in [brackets] of a memory this one replaces because it is no longer true, or its id. Copies of it are replaced too. Say in `evidence` what you saw that shows it." },
                "both_hold": { "type": "array", "items": { "type": "string" }, "description": "Two contested memories that don't really contradict each other, by name, when this claim says how both hold. Recall then stops marking them." },
                "kind": { "type": "string", "description": "Optional: what sort of claim it is. Left out, it is worked out for you.", "enum": memory_core::Aspects::VOCAB[0].1 },
                "split_of": { "type": "string", "description": "When a save came back asking for one claim at a time: the id it gave, on each of the parts." },
                "refs": { "type": "array", "items": { "type": "string" }, "description": "Files, commits, PRs or links that back it." },
                "session": { "type": "string", "description": SESSION }
            }, "required": ["claim"], "additionalProperties": false },
            "annotations": { "title": "Save a memory", "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false }
        },
        {
            "name": "rate",
            "title": "Rate a recall",
            "description": "Say how useful a recall was, after using it. This is how the memory's search gets better. For one you call stale or wrong, you are asked to save what is true now.",
            "inputSchema": { "type": "object", "properties": {
                "recall": { "type": "string", "description": "The recall's id, like r1a2b3c." },
                "labels": { "type": "array", "items": { "type": "object", "properties": {
                    "rank": { "type": "integer", "minimum": 1 }, "label": { "type": "string", "enum": analytics::LABELS }
                }, "required": ["rank", "label"], "additionalProperties": false } },
                "verdict": { "type": "string", "enum": analytics::VERDICTS }
            }, "required": ["recall"], "additionalProperties": false },
            "annotations": { "title": "Rate a recall", "readOnlyHint": false, "destructiveHint": false, "openWorldHint": false }
        },
        {
            "name": "status",
            "title": "Check the memory's health",
            "description": "How the memory server itself is doing: work waiting, failures, slow recalls, the last clean-up and export. For a check-up or when the user asks; not needed to use the memory.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
            "annotations": read("Check the memory's health")
        }
    ]);
    if memory_store::team() {
        let save = all.as_array_mut().unwrap().iter_mut().find(|t| t["name"] == "remember").unwrap();
        save["inputSchema"]["properties"]["private"] = json!({ "type": "boolean", "description": "This store is shared by a team. True when the memory is only for the person you work for: their own habits, opinions, plans or notes to self. Nobody else will find it. Leave it out for what the team should know." });
    }
    all
}

/// The bare name a repo is filed under.
fn repo_id(given: &str) -> Result<String, String> {
    let given = given.trim().trim_end_matches('/').trim_end_matches(".git");
    let given = given.rsplit_once("github.com").map(|(_, p)| p.trim_start_matches(['/', ':'])).unwrap_or(given);
    let (owner, name) = given.rsplit_once('/').unwrap_or(("", given));
    let plain = |s: &str| s.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    if name.is_empty() || !plain(name) || !plain(owner) {
        return Err(format!("`{given}` isn't a repository; pass owner/name"));
    }
    Ok(name.to_string())
}

/// Run a tool: its text, or what went wrong in words the model can act on. None: no such tool.
/// `late` gets the task to ask about when a save's verdict isn't in yet.
fn call(s: &Server, r: &Req, who: &Caller, name: &str, a: &Map<String, Value>, meta: &Value, late: &mut Option<String>) -> Option<Result<String, String>> {
    let text = |k: &str| a.get(k).and_then(Value::as_str).map(str::trim).filter(|x| !x.is_empty());
    let list = |k: &str| a.get(k).and_then(Value::as_array).map(|v| v.iter().filter_map(Value::as_str).map(String::from).collect::<Vec<_>>()).unwrap_or_default();
    if !["recall", "expand", "ask", "remember", "rate", "status"].contains(&name) {
        return None;
    }
    let refuse = |why: &'static str, msg: String| {
        let mut ev = analytics::Event::start("mcp");
        ev.set("via", "mcp");
        ev.set("tool", name.to_string());
        ev.set("refused", why);
        Some(Err(msg))
    };
    let repo = match text("repo").map(repo_id).transpose() {
        Ok(x) => x,
        Err(e) => return refuse("repo", e),
    };
    let branch = text("branch").filter(|b| repo.is_some() && !matches!(*b, "main" | "master"));
    let session = r.headers.get("mcp-session-id").map(|x| x.chars().filter(|c| c.is_ascii_alphanumeric()).take(12).collect::<String>()).unwrap_or_else(|| {
        // No session in the modern protocol: the sign-in and the place stand in for one.
        memory_core::hash::sha256_hex(format!("{}|{repo:?}|{branch:?}", who.0).as_bytes())[..12].to_string()
    });
    let ctx = json!({ "repo": repo, "branch": branch, "toolchains": list("toolchains") });
    let req = |path: &str, query: &str, body: Option<Value>| Req {
        method: if body.is_some() { "POST" } else { "GET" }.into(),
        path: path.into(),
        query: super::parse_query(query),
        headers: [("x-mem-context", ctx.to_string()), ("x-mem-session", format!("mcp-{session}")), ("x-mem-via", "mcp".into())].into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
        body: body.map(|b| b.to_string().into_bytes()).unwrap_or_default(),
        seen: who.1.clone(),
    };
    let needs = |k: &str| Some(Err(format!("{name} needs `{k}`")));
    Some(match name {
        "recall" => {
            let Some(q) = text("query") else { return needs("query") };
            let limit = a.get("limit").and_then(Value::as_u64).unwrap_or(8).clamp(1, 50);
            answer(super::api_recall(&req("recall", &format!("q={}&limit={limit}", enc(q)), None))).map(|v| recalled(q, &v))
        }
        "expand" => {
            let Some(x) = text("ref") else { return needs("ref") };
            // Outside a repo the whole store is in reach, so a hit from elsewhere can be opened too.
            let there = super::api_belief(&req("beliefs", "", None), x);
            let resp = if there.status == 404 { super::api_belief(&req("beliefs", "reach=all", None), x) } else { there };
            answer(resp).map(|v| expanded(&v))
        }
        "ask" => {
            let Some(q) = text("question") else { return needs("question") };
            answer(super::api_ask(&req("ask", &format!("q={}", enc(q)), None))).map(|v| asked(&v))
        }
        "remember" => {
            let Some(claim) = text("claim") else { return needs("claim") };
            let everywhere = a.get("everywhere").and_then(Value::as_bool).unwrap_or(false);
            let toolchains = list("toolchains");
            if repo.is_none() && !everywhere && toolchains.is_empty() {
                return refuse("no_place", "Say where this holds: pass `repo` as owner/name, or `everywhere: true` if it holds in every repository. Nothing was saved.".into());
            }
            // Replacing a memory hides it, so the reason goes on record. Sending again, word for word, a claim
            // that is on file only names what it replaces: its evidence is already there.
            if let Some(old) = text("supersedes").filter(|x| !x.contains(char::is_control) && text("evidence").is_none() && list("refs").is_empty()) {
                let one = memory_core::one_line(claim);
                if !memory_store::open(&crate::store_dir()).claimed(&one).is_ok_and(|g| g.content().any(|b| b.claim == one)) {
                    return refuse("no_evidence", format!("Nothing was saved: this would hide [{old}], so say in `evidence` what you saw that shows it no longer holds, then send it again."));
                }
            }
            // Claude's app says it for the agent, which can't change it. The agent's own word is kept beside it.
            let (sent, form) = app_session(&who.1, meta);
            let own = text("session").and_then(conversation);
            let who_says = whose(&*memory_store::side(&crate::store_dir()), own, sent.as_ref());
            let mut seen = who.1.clone();
            seen.extend(sent.iter().map(|(x, _)| ("conversation".to_string(), x.clone())));
            let Some((conversation, named)) = who_says else {
                return refuse("no_session", format!("Nothing was saved: say which conversation this is in `session`, then send the same save again. {SESSION}"));
            };
            let scope: Vec<String> = toolchains.iter().map(|t| format!("toolchain:{t}")).collect();
            let body = json!({
                "claim": claim, "body": text("evidence"), "split_of": text("split_of"), "supersedes": text("supersedes"), "both_hold": list("both_hold"), "kind": text("kind"), "refs": list("refs"),
                "global": everywhere, "scope": scope, "view": "mcp",
                "audience": a.get("private").and_then(Value::as_bool).filter(|_| memory_store::team()).map(|p| if p { "private" } else { "team" }),
                "author": { "kind": "agent", "id": "mcp", "source": "mcp", "client": client_name(r, meta),
                            "session": conversation },
                "named": named, "app_session": form,
                "sent": sent_names(r, meta),
            });
            let resp = super::api_remember(s, &Req { seen, ..req("remember", "", Some(body)) });
            let v: Value = serde_json::from_slice(&resp.body).unwrap_or_default();
            if resp.status == 202 {
                *late = v["task"].as_str().map(String::from);
            }
            saved(resp, text("supersedes"))
        }
        "status" => {
            let Some(q) = memory_store::queue() else { return Some(Ok("The store is on files, so nothing waits in a queue. No problems to report.".into())) };
            crate::health::check(&*q, &*memory_store::open(&crate::store_dir()), &*memory_store::side(&crate::store_dir())).map_err(|e| format!("The store's database isn't answering: {e}")).map(|v| {
                let wrong: Vec<String> = strs(&v["problems"]).iter().map(|p| format!("- {p}")).collect();
                let head = if wrong.is_empty() { "All is well.".to_string() } else { format!("{} problem(s):\n{}", wrong.len(), wrong.join("\n")) };
                format!("{head}\n\n{v}")
            })
        }
        _ => {
            let Some(id) = text("recall") else { return needs("recall") };
            let body = json!({ "recall": id, "labels": a.get("labels"), "verdict": text("verdict") });
            answer(super::api_rate(&req("rate", "", Some(body)))).map(|v| {
                let more = crate::settle::put_right(v["settle"].as_array().map_or(&[], Vec::as_slice), true).unwrap_or_default();
                format!("Rated {id}: {} label(s).{}{more}", v["labels"], if more.is_empty() { "" } else { "\n" })
            })
        }
    })
}

const SESSION: &str = "Which conversation this is, so the user can find out later who wrote it and why. Pass it on your first save in a conversation, which is refused without it; later ones are recognized. \
In Claude Code, the output of `echo \"${CLAUDE_CODE_REMOTE_SESSION_ID:-$CLAUDE_CODE_SESSION_ID}\"`. Where you can't run a command (a claude.ai chat, the phone app), `chat: ` and a few words on what the conversation is about. Never make an id up.";

/// The conversation a save names, as it is kept, and what sort of name that is. The writer's word: nothing
/// here can check that the conversation exists, only that what came is one of the names we ask for.
fn conversation(given: &str) -> Option<(String, &'static str)> {
    let x = memory_core::one_line(given);
    let id = |s: &str| s.len() >= 10 && s.len() <= 80 && s.chars().all(|c| c.is_ascii_alphanumeric());
    let uuid = |s: &str| s.len() == 36 && s.char_indices().all(|(i, c)| if matches!(i, 8 | 13 | 18 | 23) { c == '-' } else { c.is_ascii_hexdigit() });
    let last = x.strip_prefix("https://claude.ai/").map(|p| p.split(['?', '#']).next().unwrap_or("").rsplit('/').next().unwrap_or(""));
    let bare = last.unwrap_or(&x);
    if let Some(s) = bare.strip_prefix("cse_").or(bare.strip_prefix("session_")).filter(|s| id(s)) {
        return Some((format!("https://claude.ai/code/session_{s}"), "cloud"));
    }
    if uuid(bare) {
        return Some(if last.is_some() { (format!("https://claude.ai/chat/{bare}"), "chat") } else { (x, "local") });
    }
    let about = x.strip_prefix("chat:")?.trim();
    (about.chars().filter(|c| c.is_alphabetic()).count() >= 5).then(|| (format!("chat: {}", about.chars().take(150).collect::<String>()), "chat"))
}

/// The conversation Claude's own app says a call comes from (`_meta`'s `com.anthropic/session`), and the form
/// that came in, for the event log. Undocumented as of December 2026, so any one-line value is kept, as a link
/// where it is one of the ids we know. Believed only from a sign-in made for an app of Claude's: tokens go to
/// the address that app declares, and another client could write what it likes here.
fn app_session(seen: &oauth::Seen, meta: &Value) -> (Option<(String, &'static str)>, String) {
    let v = &meta["com.anthropic/session"];
    let (raw, held) = match v {
        Value::Null => return (None, "absent".into()),
        Value::String(x) => (Some(x.as_str()), String::new()),
        Value::Object(m) => {
            let keys: Vec<String> = m.keys().take(8).map(|k| k.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_').take(30).collect()).collect();
            (["id", "session_id", "sessionId", "conversation_id", "conversationId", "uuid"].iter().find_map(|k| m.get(*k)?.as_str()), format!("object({}) ", keys.join(",")))
        }
        _ => (None, "other ".into()),
    };
    let claudes = seen.iter().any(|(k, v)| k == "app" && ["https://claude.ai/", "https://claude.com/"].iter().any(|h| v.starts_with(h)));
    let x: String = raw.map(memory_core::one_line).unwrap_or_default().chars().take(120).collect();
    if x.chars().all(|c| matches!(c, '0' | '-')) {
        return (None, format!("{held}empty"));
    }
    let known = conversation(&x).filter(|(_, sort)| !x.starts_with("chat:") || *sort != "chat");
    let form = format!("{held}{}", known.as_ref().map_or("unknown", |k| k.1));
    if !claudes {
        return (None, format!("{form} untrusted"));
    }
    (Some(known.unwrap_or((x, "unknown"))), form)
}

/// Which conversation wrote a save, as something a person can open. Claude's app marks a conversation's calls
/// with a value of its own (`v1.` and 32 hex digits), which tells conversations apart but leads nowhere. So an
/// agent names its conversation once, and that name is kept for the marker. `None` = ask for it.
fn whose(side: &dyn memory_store::Side, own: Option<(String, &'static str)>, sent: Option<&(String, &'static str)>) -> Option<(String, &'static str)> {
    let Some((marker, sort)) = sent else { return own };
    if *sort != "unknown" {
        return own.or_else(|| sent.cloned());
    }
    let key: String = marker.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' { c } else { '_' }).collect();
    let note = if side.many() { format!("conversation/{key}") } else { ".conversations.json".into() };
    let parse = |t: &str| serde_json::from_str::<serde_json::Map<String, Value>>(t).unwrap_or_default();
    if let Some((name, _)) = &own {
        // The first name stands. A save isn't worth losing over this note.
        let _ = side.change(&note, &mut |now| {
            let mut m = now.map(parse).unwrap_or_default();
            if m.contains_key(&key) {
                return None;
            }
            m.insert(key.clone(), json!(name));
            Some(Value::Object(m).to_string())
        });
        return own;
    }
    match side.read(&note) {
        Ok(t) => t.and_then(|t| parse(&t).get(&key)?.as_str().map(|n| (n.to_string(), "before"))),
        Err(_) => Some((marker.clone(), "app")),
    }
}

/// What the client calls itself.
fn client_name(r: &Req, meta: &Value) -> String {
    let info = &meta["io.modelcontextprotocol/clientInfo"];
    let name = match (info["name"].as_str(), info["version"].as_str()) {
        (Some(n), Some(v)) => format!("{n}/{v}"),
        (Some(n), None) => n.into(),
        _ => r.headers.get("user-agent").cloned().unwrap_or_default(),
    };
    name.chars().filter(|c| !c.is_control()).take(100).collect()
}

/// The names of what came with a save, never the values. This is how `com.anthropic/session` was found.
fn sent_names(r: &Req, meta: &Value) -> Vec<String> {
    let mut names: Vec<String> = r.headers.keys().chain(meta.as_object().into_iter().flat_map(|m| m.keys())).map(|k| k.chars().take(80).collect()).collect();
    names.sort();
    names.truncate(60);
    names
}

/// What became of a save, in words.
fn saved(resp: Resp, supersedes: Option<&str>) -> Result<String, String> {
    let v: Value = serde_json::from_slice(&resp.body).unwrap_or_default();
    let claims = || strs(&v["claims"]).iter().map(|c| format!("- {c}")).collect::<Vec<_>>().join("\n");
    match resp.status {
        202 => return Ok("Stored safely, and still being checked because the checker is slow right now. You don't have to do anything: it will be filed, and split up first if it packs several claims. Until then recall won't find it.".into()),
        422 if v["state"] == "split" => {
            let id = s(&v, "save");
            return Err(format!("Stored, but not filed yet: this packs several claims. {}\nSave each on its own, with detail in `evidence` and `split_of`: \"{id}\". If you don't, they will be filed in about ten minutes as worded here:\n{}", s(&v, "reason"), claims()));
        }
        422 => return Err(format!("Not saved: this packs several claims. {}\nSave each on its own, with detail in `evidence`:\n{}", s(&v, "reason"), claims())),
        _ => {}
    }
    let v = answer(resp)?;
    if let Some(parts) = v["parts"].as_array() {
        return Ok(format!("Already saved, as {} separate memories: {}.", parts.len(), parts.iter().map(|p| format!("[{}]", p["slug"].as_str().unwrap_or("?"))).collect::<Vec<_>>().join(" ")));
    }
    let mut note = v["note"].as_str().map(|n| format!("\n{n}")).unwrap_or_default();
    if let Some(old) = supersedes.filter(|_| v["linked"] == 0 && !note.contains("Nothing was replaced")) {
        note.push_str(&format!("\nBut there is no memory [{old}] here to replace, so the old one still stands. Check the slug with `recall`."));
    }
    let said = if v["again"] == true { "Already on file, so nothing new was saved:" } else { "Saved" };
    Ok(format!("{said} [{}] in {}.{note}", v["slug"].as_str().unwrap_or("?"), strs(&v["scope"]).join(" + ")))
}

/// A save as a task (the extension's `DetailedTask`): working until it is checked, then done, with the
/// answer the call would have had.
fn get_task(id: &str) -> Result<Option<Value>, String> {
    let Some(q) = memory_store::queue() else { return Ok(None) };
    let Some(save) = super::saves::task(&*q, id)? else { return Ok(None) };
    let mut t = json!({
        "taskId": id, "status": "working", "createdAt": save.at, "lastUpdatedAt": save.at, "ttlMs": 86_400_000, "pollIntervalMs": 3000,
        "statusMessage": "Stored safely; being checked.",
    });
    if save.state != "checking" {
        let (text, bad) = match saved(super::saves::answer(&save), super::saves::replaces(&save).as_deref()) {
            Ok(x) => (x, false),
            Err(x) => (x, true),
        };
        t["status"] = json!("completed");
        t["statusMessage"] = json!("Checked.");
        t["lastUpdatedAt"] = json!(memory_core::iso_now());
        t["result"] = json!({ "content": [{ "type": "text", "text": text }], "isError": bad });
    }
    Ok(Some(t))
}

/// A handler's JSON, or its error in words.
fn answer(resp: Resp) -> Result<Value, String> {
    let v: Value = serde_json::from_slice(&resp.body).unwrap_or_default();
    if resp.status == 200 { Ok(v) } else { Err(v["error"].as_str().unwrap_or("the memory couldn't do that").to_string()) }
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect()
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

fn recalled(query: &str, v: &Value) -> String {
    let none = vec![];
    let hits = v["hits"].as_array().unwrap_or(&none);
    let away = v["elsewhere"].as_array().unwrap_or(&none);
    let mut out = Vec::new();
    if hits.is_empty() {
        out.push(match v["dropped"].as_u64().unwrap_or(0) {
            _ if v["below"].is_number() => format!("Nothing on file here is close to \"{query}\". If you expected something, try the words it would have been written in; if you work it out, save it with `remember`."),
            0 => format!("Nothing on file here for \"{query}\". If you work it out, save it with `remember`."),
            n => format!("Nothing current for \"{query}\": {n} matching memories were replaced or withdrawn."),
        });
    }
    for h in hits {
        let a = &h["aspects"];
        let tags: Vec<&str> = [s(a, "kind"), s(a, "temporality")].into_iter().filter(|t| !t.is_empty()).collect();
        let tags = if tags.is_empty() { String::new() } else { format!("  ({})", tags.join(", ")) };
        let branch = h["branch"]["name"].as_str().map(|b| format!("  (from branch {b})")).unwrap_or_default();
        let flags: Vec<&str> = h["flags"].as_array().into_iter().flatten().filter_map(|f| f["branch"].as_str()).collect();
        let flag = if flags.is_empty() { String::new() } else { format!("  (changed on branch {}, not merged yet)", flags.join(", ")) };
        let rivals: Vec<String> = strs(&h["contested_by"]).iter().map(|x| format!("[{x}]")).collect();
        let flag = if rivals.is_empty() {
            flag
        } else if crate::settle::is_users(v["ask_user"].as_array().map_or(&[], Vec::as_slice), &h["id"]) {
            format!("{flag}  (CONTESTED: contradicts {}; go by the newer one and ask the user afterwards)", rivals.join(", "))
        } else {
            format!("{flag}  (CONTESTED: contradicts {}, and nothing says which is right; check before relying on either)", rivals.join(", "))
        };
        out.push(format!("{}. [{}] {}{tags}{branch}{flag}", h["rank"], s(h, "slug"), s(h, "claim")));
    }
    if !away.is_empty() {
        out.push("\nFrom other places, so they may not apply here:".into());
        out.extend(away.iter().map(|h| format!("{}. [{}] {}  ({})", h["rank"], s(h, "slug"), s(h, "claim"), s(h, "scope"))));
    }
    out.extend(crate::settle::under(v, true));
    if v["mode"] == "lexical" {
        out.push("\n(Matched on words only: the embedding model is busy or down, so other wordings may be missed.)".into());
    }
    if v["rate"] == true {
        out.push(format!("\nOnce you've used these, please rate them: `rate` with recall \"{}\", a label per rank and a verdict.", s(v, "recall")));
    } else if !s(v, "recall").is_empty() {
        // Some rate every recall, also one that found nothing, and can't without its name.
        out.push(format!("\n(recall {})", s(v, "recall")));
    }
    out.join("\n")
}

fn expanded(v: &Value) -> String {
    let mut out = vec![format!("[{}] {}", s(v, "slug"), s(v, "claim")), s(v, "why").to_string()];
    out.push(s(v, "saved_by").to_string());
    out.push(format!("Holds in {}. Written {}.", s(v, "scope"), v["txn_time"].as_str().and_then(|t| t.get(..10)).unwrap_or("?")));
    if !s(v, "body").trim().is_empty() {
        out.push(format!("\n{}", s(v, "body").trim()));
    }
    let edges: Vec<String> = v["edges"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["edge_current"] != false)
        .map(|e| {
            let o = &e["other"];
            let kind = s(e, "kind").replace('_', " ");
            let dead = if o["status"] == "defeated" { " (no longer holds)" } else { "" };
            let (slug, claim) = (s(o, "slug"), s(o, "claim"));
            if e["dir"] == "in" { format!("- [{slug}] {kind} this: {claim}{dead}") } else { format!("- this {kind} [{slug}]: {claim}{dead}") }
        })
        .collect();
    if !edges.is_empty() {
        out.push(format!("\nLinked:\n{}", edges.join("\n")));
    }
    out.extend(crate::settle::under(v, true));
    out.join("\n")
}

fn asked(v: &Value) -> String {
    if let Some(n) = v["note"].as_str() {
        return n.to_string();
    }
    let mut out = Vec::new();
    match v["answer"].as_str() {
        Some(a) => {
            out.push(a.to_string());
            let cited = strs(&v["cited"]);
            if !cited.is_empty() {
                out.push(format!("\nSources: {}", cited.iter().map(|c| format!("[{c}]")).collect::<Vec<_>>().join(" ")));
            }
            out.extend(strs(&v["conflicts"]).iter().map(|c| format!("Conflict: {c}")));
            if !s(v, "gaps").is_empty() {
                out.push(format!("Gaps: {}", s(v, "gaps")));
            }
        }
        None => {
            out.push(format!("No model could write an answer ({}). The memories it would have used:", s(v, "error")));
            out.extend(v["hits"].as_array().into_iter().flatten().map(|h| format!("- [{}] {}", s(h, "slug"), s(h, "claim"))));
        }
    }
    for c in v["edge_conflicts"].as_array().into_iter().flatten() {
        out.push(format!("Unsettled: [{}] and [{}] contradict each other, and both still stand.", c[0].as_str().unwrap_or("?"), c[1].as_str().unwrap_or("?")));
    }
    out.extend(crate::settle::under(v, true));
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repos_are_filed_by_name() {
        assert_eq!(repo_id("dana/endoxa").unwrap(), "endoxa");
        assert_eq!(repo_id("https://github.com/Dana/endoxa.git").unwrap(), "endoxa");
        assert_eq!(repo_id("git@github.com:acme/site.git").unwrap(), "site");
        assert_eq!(repo_id("tools").unwrap(), "tools");
        assert!(repo_id("evil/dana/x").is_err());
        assert!(repo_id("a b").unwrap_err().contains("owner/name"));
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;

    #[test]
    fn a_conversation_names_itself_once() {
        let dir = std::env::temp_dir().join(format!("mcp-whose-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let side = memory_store::side(&dir);
        let (a, b) = (("v1.4cdc".to_string(), "unknown"), ("v1.77ab".to_string(), "unknown"));
        let named = |x: &str| Some((x.to_string(), "cloud"));
        assert_eq!(whose(&*side, None, Some(&a)), None, "a marker alone leads nowhere");
        assert_eq!(whose(&*side, named("link-a"), Some(&a)), named("link-a"));
        assert_eq!(whose(&*side, None, Some(&a)), Some(("link-a".into(), "before")));
        assert_eq!(whose(&*side, None, Some(&b)), None, "another conversation is asked for its own");
        assert_eq!(whose(&*side, named("other"), Some(&a)), named("other"));
        assert_eq!(whose(&*side, None, Some(&a)).unwrap().0, "link-a", "the first name stands");
        // An app that sends the id itself needs no name, and one that sends nothing does.
        assert_eq!(whose(&*side, None, Some(&("link-c".into(), "cloud"))), named("link-c"));
        assert_eq!(whose(&*side, None, None), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn claudes_app_says_which_conversation_a_save_is_from() {
        let app = |url: &str| vec![("app".to_string(), url.to_string())];
        let claude = app("https://claude.ai/oauth/mcp-oauth-client-metadata");
        let of = |seen: &oauth::Seen, v: Value| app_session(seen, &json!({ "com.anthropic/session": v }));
        let link = "https://claude.ai/code/session_01abcdefghij";
        assert_eq!(of(&claude, json!("cse_01abcdefghij")), (Some((link.into(), "cloud")), "cloud".into()));
        assert_eq!(of(&claude, json!({ "id": "session_01abcdefghij", "turn": 3 })), (Some((link.into(), "cloud")), "object(id,turn) cloud".into()));
        // One we don't know the form of still tells conversations apart.
        assert_eq!(of(&claude, json!("local_x\nreceived:")).0.unwrap().0, "local_x received:");
        for none in [json!(""), json!("00000000-0000-0000-0000-000000000000"), json!(7), json!({ "turn": 3 })] {
            assert_eq!(of(&claude, none).0, None);
        }
        assert_eq!(app_session(&claude, &Value::Null), (None, "absent".into()));
        for other in [app("https://claude.ai.evil.example/x"), vec![]] {
            assert_eq!(of(&other, json!("cse_01abcdefghij")), (None, "cloud untrusted".into()));
        }
    }
}
