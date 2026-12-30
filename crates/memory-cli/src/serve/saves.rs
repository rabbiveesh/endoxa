//! Saving on a server whose store is in Postgres. A save is committed before anything slow happens,
//! so no answer is ever "maybe": the call stores what was sent, and a job checks it.
//!
//! The caller usually still hears the verdict, because the check takes a couple of seconds and the
//! call waits that long. When the judge is slower it hears that the save is stored and being checked.
//! A save that packs several claims is sent back with the split. An agent that never returns to it
//! loses nothing: after ten minutes the split is filed as it stands (`split`).

use super::{aspects_json, busy, ctx_from, Resp};
use crate::{analytics, backlog, Aspects, Author, EdgeKind, RememberErr, RememberReq};
use memory_store::{Job, NotAccepted, Queue, Save};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

/// How long a call waits for its check. Claude's client gives up at 60 s; a caller learns more from
/// "stored, being checked" than from a long silence.
fn patience(agent: bool) -> Duration {
    let set = std::env::var("MEM_SAVE_WAIT_SECS").ok().and_then(|v| v.trim().parse::<f64>().ok()).filter(|s| (0.0..=50.0).contains(s));
    // A person at the viewer or a terminal gets no second message, so they wait for the verdict.
    Duration::from_secs_f64(set.unwrap_or(if agent { 4.0 } else { 25.0 }))
}

/// How long the author has to send the parts of a split itself. Whoever is told does it within a minute or
/// two, and with a late verdict most are never told, so the memory shouldn't wait long.
fn split_after() -> f64 {
    std::env::var("MEM_SPLIT_AFTER_SECS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(600.0)
}

/// How long a save waits for a judge that doesn't answer before it is filed unchecked.
const JUDGE_DOWN_SECS: i64 = 600;

/// The request to `remember_core` for a save, from the JSON a caller sent.
pub fn request(v: &Value, author: Author, ctx: Option<crate::context::Context>) -> Result<RememberReq, String> {
    let str_of = |k: &str| v.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    let Some(claim) = str_of("claim") else { return Err("a memory needs a claim".into()) };
    let mut aspects = Aspects::default();
    for key in ["kind", "grounding", "force", "temporality", "generality", "audience", "context", "until", "as_of"] {
        if let Some(val) = str_of(key) {
            aspects.set(key, &val)?;
        }
    }
    let flag = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
    aspects.negative = flag("negative");
    let strs = |k: &str| -> Vec<String> {
        match v.get(k) {
            Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(String::from).collect(),
            Some(Value::String(x)) if !x.trim().is_empty() => vec![x.trim().to_string()],
            _ => vec![],
        }
    };
    // One value a line in a stored memory. It is flattened there too; here the caller hears why.
    let broken = |k: &str| strs(k).iter().any(|x| x.trim().contains(char::is_control));
    if let Some(k) = ["scope", "refs", "supersedes", "both_hold", "rel", "about", "context", "until", "as_of"].into_iter().find(|k| broken(k)) {
        return Err(format!("Nothing was saved: `{k}` can't have line breaks in it"));
    }
    if ctx.iter().flat_map(|c| c.tags()).any(|t| t.contains(char::is_control)) {
        return Err("Nothing was saved: the repo, branch and toolchains can't have line breaks in them".into());
    }
    let link = match (str_of("rel"), str_of("about")) {
        (Some(rel), Some(about)) if rel != "none" => Some((EdgeKind::parse(&rel), about)),
        _ => None,
    };
    Ok(RememberReq {
        claim,
        supersedes: str_of("supersedes"),
        both_hold: strs("both_hold"),
        global: flag("global"),
        scope_flags: strs("scope"),
        refs: strs("refs"),
        body: str_of("body").unwrap_or_default(),
        aspects,
        no_prejudge: flag("no_prejudge"),
        keep_bundle: flag("keep_bundle"),
        author,
        link,
        ctx,
        at: None,
        must_judge: false,
        part: false,
    })
}

/// A save as `saves.req` keeps it: everything needed to finish it on another machine.
pub struct Sent<'a> {
    pub body: &'a Value,
    pub author: &'a Author,
    pub context: Option<&'a str>,
    pub session: Option<&'a str>,
    pub via: &'a str,
}

impl Sent<'_> {
    fn agent(&self) -> bool {
        self.via == "mcp"
    }
    fn json(&self) -> Value {
        let a = self.author;
        json!({ "body": self.body, "context": self.context, "session": self.session, "via": self.via,
                "author": { "kind": a.kind, "id": a.id, "source": a.source, "session": a.session, "client": a.client },
                "received": a.received })
    }
    /// The same thing sent again is the same save: who sent it and when don't count.
    fn key(&self) -> String {
        let mut what = json!([self.body["claim"], self.body["body"], self.body["scope"], self.body["global"], self.body["supersedes"], self.body["keep_bundle"], self.body["about"], self.context, self.body["audience"], memory_store::account(&self.author.received)]);
        if let (Some(both), Some(w)) = (self.body["both_hold"].as_array().filter(|b| !b.is_empty()), what.as_array_mut()) {
            w.push(json!(both));
        }
        memory_core::hash::sha256_hex(what.to_string().as_bytes())
    }
}

/// Store a save, then wait a little for its check.
pub(super) fn accept(q: &dyn Queue, sent: &Sent) -> Resp {
    let mut ev = analytics::Event::start("accept");
    ev.set("via", sent.via.to_string());
    if sent.agent() {
        ev.set("named", sent.body["named"].is_string());
        ev.set("named_by", sent.body["named"].clone());
        ev.set("app_session", sent.body["app_session"].clone());
        ev.set("sent", sent.body["sent"].clone());
    }
    if let Some(s) = sent.session {
        ev.set("session", s.to_string());
    }
    let start = Instant::now();
    let (save, new) = match q.accept(&sent.key(), &sent.json().to_string()) {
        Ok(x) => x,
        Err(NotAccepted::No(e)) => {
            eprintln!("save not stored: {e}");
            ev.set("stored", "no");
            return busy(Some(&mut ev), "This memory was NOT saved: the memory's database is overloaded or down. Send it again in 30 seconds.");
        }
        Err(NotAccepted::Unknown(e)) => {
            eprintln!("save in doubt: {e}");
            ev.set("stored", "unknown");
            return busy(Some(&mut ev), "The connection to the memory's database broke while saving, so this memory may or may not be saved. Send it again: it won't be stored twice.");
        }
    };
    ev.set("stored", if new { "yes" } else { "already" });
    ev.set("save", save.id);
    ev.set("stored_ms", start.elapsed().as_millis() as u64);
    if let Some(of) = sent.body["split_of"].as_str().and_then(save_id) {
        let _ = q.resaved(of);
    }
    backlog::wake();
    let decided = if save.state == "checking" { backlog::decided(q, save.id, patience(sent.agent()).saturating_sub(start.elapsed())) } else { Some(save.clone()) };
    ev.set("state", decided.as_ref().map_or("checking", |s| s.state.as_str()).to_string());
    answer(decided.as_ref().unwrap_or(&save))
}

/// What a caller is told about a save as it stands.
pub(super) fn answer(s: &Save) -> Resp {
    let mut v: Value = serde_json::from_str(&s.result).unwrap_or_default();
    if !v.is_object() {
        v = json!({});
    }
    v["save"] = json!(save_ref(s.id));
    v["state"] = json!(s.state);
    v["task"] = json!(task_id(s));
    let status = match s.state.as_str() {
        "checking" => 202,
        "split" | "returned" => 422,
        "refused" => 400,
        _ => 200,
    };
    Resp::json(status, v)
}

pub fn save_ref(id: i64) -> String {
    format!("s{id}")
}

/// The name a client polls a save under. The hash in it can't be guessed.
fn task_id(s: &Save) -> String {
    format!("{}-{}", save_ref(s.id), &s.key[..s.key.len().min(24)])
}

/// The save a client polls for, with when it was accepted: `Ok(None)` if there is no such one.
pub(super) fn task(q: &dyn Queue, id: &str) -> Result<Option<Save>, String> {
    let Some(n) = id.split('-').next().and_then(save_id) else { return Ok(None) };
    Ok(q.save(n)?.filter(|s| task_id(s) == id))
}

/// The slug a save says it replaces.
pub(super) fn replaces(s: &Save) -> Option<String> {
    let sent: Value = serde_json::from_str(&s.req).ok()?;
    sent["body"]["supersedes"].as_str().map(String::from)
}

fn save_id(s: &str) -> Option<i64> {
    s.trim().strip_prefix('s')?.parse().ok()
}

/// Who sent it, so that finishing it later sees what they do and no more.
pub fn sender(s: &Save) -> String {
    let sent: Value = serde_json::from_str(&s.req).unwrap_or_default();
    let seen: Vec<(String, String)> = serde_json::from_value(sent["received"].clone()).unwrap_or_default();
    memory_store::account(&seen).unwrap_or(memory_store::NOBODY).to_string()
}

fn sent_of(s: &Save) -> Result<(Value, RememberReq), String> {
    let sent: Value = serde_json::from_str(&s.req).map_err(|e| e.to_string())?;
    let a = |k: &str| sent["author"][k].as_str().unwrap_or("").to_string();
    let author = Author { kind: a("kind"), id: a("id"), source: a("source"), session: a("session"), client: a("client"), received: serde_json::from_value(sent["received"].clone()).unwrap_or_default() };
    let mut req = request(&sent["body"], author, sent["context"].as_str().and_then(ctx_from))?;
    // The moment it was accepted, so that running this twice makes one memory, not two.
    req.at = Some(s.at.clone());
    Ok((sent, req))
}

fn event(sent: &Value) -> analytics::Event {
    let mut ev = analytics::Event::start("remember");
    ev.set("via", sent["via"].clone());
    if sent["session"].is_string() {
        ev.set("session", sent["session"].clone());
    }
    if let Some(c) = sent["context"].as_str().and_then(ctx_from) {
        ev.set("repo", c.repo.unwrap_or_default());
        ev.set("branch", c.branch.unwrap_or_default());
    }
    ev
}

fn filed(o: &crate::RememberOut) -> Value {
    json!({ "id": o.id, "slug": o.slug, "scope": o.tags, "linked": o.linked, "again": o.again, "prejudge": o.prejudge, "note": o.note, "aspects": aspects_json(&o.aspects) })
}

/// Seconds until the next try: 5, 10, 20 … up to 5 minutes.
pub fn backoff(tries: i32) -> f64 {
    (5.0 * 2f64.powi((tries - 1).clamp(0, 10))).min(300.0)
}

/// The `check` job: judge an accepted save and file it.
pub fn check(q: &dyn Queue, job: &Job) -> Result<(), String> {
    let Some(save) = job.target.parse().ok().map(|id| q.save(id)).transpose()?.flatten().filter(|s| s.state == "checking") else {
        return q.done(job, None, &[]);
    };
    let decide = |state: &str, result: Value, next: &[memory_store::Todo]| {
        let r = result.to_string();
        q.done(job, Some((save.id, state, &r)), next)?;
        backlog::note_decided(Save { state: state.into(), result: r, ..save.clone() });
        Ok(())
    };
    let (sent, mut req) = match sent_of(&save) {
        Ok(x) => x,
        Err(e) => return decide("refused", json!({ "error": e }), &[]),
    };
    req.must_judge = save.age_secs < JUDGE_DOWN_SECS;
    let agent = sent["via"] == "mcp";
    let mut ev = event(&sent);
    ev.set("save", save.id);
    ev.set("tries", job.tries);
    ev.set("age", save.age_secs);
    match crate::remember_core(req, &mut ev) {
        Ok(o) => {
            let next = [("embed", o.id.clone(), 0.0)];
            decide("filed", filed(&o), if o.again { &[] } else { &next })
        }
        Err(RememberErr::Bundle { claims, reason }) => {
            let v = json!({ "error": "bundle", "claims": claims, "reason": reason });
            // A person is looking at the split and chooses; an agent may never come back.
            if agent { decide("split", v, &[("split", save.id.to_string(), split_after())]) } else { decide("returned", v, &[]) }
        }
        Err(RememberErr::Usage(e)) => decide("refused", json!({ "error": e }), &[]),
        Err(e) => {
            let why = match e {
                RememberErr::Unjudged(e) | RememberErr::Io(e) => e,
                _ => "busy".into(),
            };
            ev.set("retry", true);
            Err(why)
        }
    }
}

/// The `split` job: nobody came back for this one, so file each claim in it.
pub fn split(q: &dyn Queue, job: &Job) -> Result<(), String> {
    let Some(save) = job.target.parse().ok().map(|id| q.save(id)).transpose()?.flatten().filter(|s| s.state == "split") else {
        return q.done(job, None, &[]);
    };
    let verdict: Value = serde_json::from_str(&save.result).unwrap_or_default();
    let parts = file_parts(&save, &verdict, None, save.age_secs < JUDGE_DOWN_SECS + split_after() as i64)?;
    let next: Vec<memory_store::Todo> = parts.iter().filter_map(|p| Some(("embed", p["id"].as_str()?.to_string(), 0.0))).collect();
    q.done(job, Some((save.id, "filed", &in_parts(&parts, &verdict))), &next)
}

fn in_parts(parts: &[Value], verdict: &Value) -> String {
    json!({ "parts": parts, "claims": verdict["claims"], "reason": verdict["reason"] }).to_string()
}

/// File each claim of a split as a memory of its own, in place of `whole` if that was filed.
fn file_parts(save: &Save, verdict: &Value, whole_id: Option<&str>, must_judge: bool) -> Result<Vec<Value>, String> {
    let mut parts = Vec::new();
    for claim in verdict["claims"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        let (sent, mut req) = sent_of(save)?;
        if let Some(id) = whole_id {
            req.supersedes = Some(id.to_string());
        }
        let whole = std::mem::replace(&mut req.claim, claim.to_string());
        req.body = format!("{}\n\nPart of a memory saved as: {whole}", req.body).trim().to_string();
        // What it replaced, it replaced as a whole. Which part does so now is a guess, so all do.
        req.keep_bundle = true;
        req.must_judge = must_judge;
        req.part = true;
        let mut ev = event(&sent);
        ev.set("save", save.id);
        ev.set("part", true);
        match crate::remember_core(req, &mut ev) {
            Ok(o) => parts.push(filed(&o)),
            Err(RememberErr::Unjudged(e) | RememberErr::Io(e) | RememberErr::Usage(e)) => return Err(e),
            Err(_) => return Err("busy".into()),
        }
    }
    Ok(parts)
}

/// Judge a save that was filed unchecked because the judge was away. One that packs several claims is
/// replaced by its parts. Says whether it was.
pub fn recheck(q: &dyn Queue, save: &Save) -> Result<bool, String> {
    let (sent, mut req) = sent_of(save)?;
    req.must_judge = true;
    let mut ev = event(&sent);
    ev.set("save", save.id);
    ev.set("recheck", true);
    let was: Value = serde_json::from_str(&save.result).unwrap_or_default();
    match crate::remember_core(req, &mut ev) {
        Ok(o) => {
            let mut now = was;
            now["prejudge"] = json!(o.prejudge);
            q.settle(save.id, "filed", &now.to_string())?;
            Ok(false)
        }
        Err(RememberErr::Bundle { claims, reason }) => {
            let verdict = json!({ "claims": claims, "reason": reason });
            let parts = file_parts(save, &verdict, was["id"].as_str(), true)?;
            q.settle(save.id, "filed", &in_parts(&parts, &verdict))?;
            let next: Vec<memory_store::Todo> = parts.iter().filter_map(|p| Some(("embed", p["id"].as_str()?.to_string(), 0.0))).collect();
            q.add(&next)?;
            Ok(true)
        }
        Err(RememberErr::Unjudged(e) | RememberErr::Io(e) | RememberErr::Usage(e)) => Err(e),
        Err(_) => Err("busy".into()),
    }
}
