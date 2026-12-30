//! Plans → leads, and leads → what came of them (`mem plan`, driven by the Claude Code plugin in
//! `plugins/endoxa`).
//!
//! The gap this closes: agents store conclusions, not open threads (leads and hypotheses were <1%
//! of two live stores, docs/design/aspects.md). A hypothesis an agent is chasing lives only in its
//! plan, and when it turns out to be a dead end the plan item is ticked off and the knowledge that
//! "we looked at X, and it isn't X because Y" is gone. The next session looks at X again.
//!
//! So investigative plan items become beliefs the moment they're planned, and closing one asks for
//! its outcome, which supersedes it:
//!
//! - **Leads are beliefs.** A plan item that investigates something (explicitly marked `Lead:` /
//!   `Hypothesis:`, or worded like "check whether…", "figure out why…") is filed as `kind: lead` or
//!   `hypothesis`, `temporality: until investigated`. Once per item: the session's item → belief map
//!   lives in `.plan-state.json` (derived state, beside the beliefs), so rewording or re-statusing an
//!   item never writes again, and the same open lead in the same scope is reused.
//! - **Closing a lead records why.** When Claude marks a lead done, the hook holds the completion once
//!   and asks for the outcome: `mem plan resolve <lead> --dead-end "why"` (a `negative` finding),
//!   `--confirmed "finding"`, or `--dropped "why"` (not pursued). Each supersedes the lead, so recall
//!   shows the answer, and the lead in `mem expand`.
//! - **Steps stay out of the log.** "Run the tests", "update the README": plan items that don't
//!   investigate anything are kept only in the state file.
//! - **Open leads carry over.** A lead never closed stays a current belief; the next session in the
//!   same scope is shown it at start.

use crate::{belief_md, content_id, iso_now, slugify, store_dir, truncate, Aspects};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

const STATE_FILE: &str = ".plan-state.json";

thread_local! {
    /// What this hook call did, for its analytics line: (lead ids filed, lead ids asked about).
    static LOG: std::cell::RefCell<(Vec<String>, Vec<String>)> = const { std::cell::RefCell::new((Vec::new(), Vec::new())) };
}
/// Sessions untouched this long are pruned from the state file (their leads stay beliefs).
const KEEP_DAYS: i64 = 30;

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct PlanState {
    sessions: BTreeMap<String, Session>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Session {
    scope: String,
    updated: String,
    /// Plan item key (task id, or `todo:<text>`, or `plan:<hash>`) → what we know about it.
    items: BTreeMap<String, Item>,
    /// The desktop app's plan as last shown, in order: (item key, status). Its `update_plan`
    /// tool sends the whole list only sometimes; `advance` / `done` / `start` refer to positions
    /// in the list it sent last.
    board: Vec<(String, String)>,
}

#[derive(Default, Serialize, Deserialize, Clone)]
#[serde(default)]
struct Item {
    subject: String,
    /// lead | hypothesis | step
    kind: String,
    /// The lead belief's id, for leads.
    belief: Option<String>,
    slug: Option<String>,
    /// open | completed | deleted
    status: String,
    /// We already held its completion once to ask for the outcome.
    asked: bool,
    resolved: bool,
}

fn load_state(dir: &Path) -> PlanState {
    std::fs::read_to_string(dir.join(STATE_FILE)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn save_state(dir: &Path, s: &mut PlanState) {
    let cutoff = days_ago(KEEP_DAYS);
    s.sessions.retain(|_, v| v.updated >= cutoff);
    if let Ok(json) = serde_json::to_string_pretty(s) {
        let tmp = dir.join(format!("{STATE_FILE}.tmp"));
        if std::fs::write(&tmp, json + "\n").is_ok() {
            let _ = std::fs::rename(&tmp, dir.join(STATE_FILE));
        }
    }
}

/// An ISO timestamp `days` ago (string-comparable with `iso_now()`).
fn days_ago(days: i64) -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0) - days * 86_400;
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    format!("{y:04}-{m:02}-{d:02}")
}

/// Howard Hinnant's days → civil date.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { yoe + era * 400 + 1 } else { yoe + era * 400 }, m, d)
}

// --- which plan items are leads -------------------------------------------------------------

/// `Some("lead" | "hypothesis")` for an item that investigates something, with the subject stripped
/// of its marker; `None` for a plain step. An explicit `Lead:` / `Hypothesis:` prefix always wins;
/// otherwise the wording decides, erring toward "step" (a missed lead costs one plan item, a false
/// one costs a belief forever).
pub fn classify(subject: &str) -> Option<(&'static str, String)> {
    let s = subject.trim();
    let lower = s.to_lowercase();
    for (marker, kind) in [("hypothesis", "hypothesis"), ("hypothesize", "hypothesis"), ("suspect", "hypothesis"), ("lead", "lead"), ("investigate", "lead"), ("spike", "lead")] {
        if let Some(rest) = lower.strip_prefix(marker) {
            let rest_trim = rest.trim_start();
            if let Some(after) = rest_trim.strip_prefix(':').or_else(|| rest_trim.strip_prefix(" -")).or_else(|| rest_trim.strip_prefix('-')) {
                let cut = s.len() - after.len();
                let text = s[cut..].trim().to_string();
                if !text.is_empty() {
                    return Some((kind, text));
                }
            }
        }
    }
    const HYPOTHESIS: &[&str] = &["maybe ", "might be", "might ", "could be", "suspect", "hypothes", "possibly", "probably caused", "is it ", "is the ", "does the "];
    const LEAD: &[&str] = &[
        "investigate", "check whether", "check if", "figure out", "find out", "look into", "determine whether",
        "determine if", "determine why", "verify whether", "see if", "see whether", "why ", "root cause",
        "explore whether", "explore if", "rule out", "confirm whether", "confirm that",
        "test whether", "test if", "diagnose", "debug why",
    ];
    // Verbs that are also nouns or build steps ("rewrite the spike doc", "write tests that
    // reproduce the hang"): they mark a lead only when the item opens with them.
    const LEAD_AT_START: &[&str] = &["reproduce", "spike", "try ", "bisect"];
    if HYPOTHESIS.iter().any(|k| lower.contains(k)) && (lower.contains('?') || LEAD.iter().any(|k| lower.contains(k)) || lower.contains("suspect") || lower.contains("hypothes")) {
        return Some(("hypothesis", s.to_string()));
    }
    if LEAD.iter().any(|k| lower.starts_with(k) || lower.contains(&format!(" {k}"))) || LEAD_AT_START.iter().any(|k| lower.starts_with(k)) {
        return Some(("lead", s.to_string()));
    }
    None
}

// --- the hook -------------------------------------------------------------------------------

pub fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

/// The plan hooks' answer to one event (see `hooks.rs`, which wraps it for Claude Code).
pub fn handle(ev: &Value) -> Option<Reply> {
    let reply = handle_event(ev);
    let (filed, asked) = LOG.with(|l| std::mem::take(&mut *l.borrow_mut()));
    if !filed.is_empty() {
        crate::hooks::note("leads", filed);
    }
    if !asked.is_empty() {
        crate::hooks::note("asked", asked);
    }
    reply
}

fn handle_event(ev: &Value) -> Option<Reply> {
    let dir = store_dir();
    let session_id = s(ev, "session_id").to_string();
    let event = s(ev, "hook_event_name");
    match event {
        "SessionStart" => session_start(&dir).map(Reply::Context),
        "TaskCreated" => {
            let key = format!("task:{}", s(ev, "task_id"));
            planned(&dir, &session_id, &key, s(ev, "task_subject"), s(ev, "task_description"));
            None
        }
        "TaskCompleted" => {
            let key = format!("task:{}", s(ev, "task_id"));
            closing(&dir, &session_id, &key, s(ev, "task_subject"), s(ev, "task_description"), "completed").map(Reply::Block)
        }
        "PostToolUse" => {
            let input = ev.get("tool_input").cloned().unwrap_or(Value::Null);
            let ctx = match s(ev, "tool_name") {
                "TaskUpdate" => {
                    let id = ["taskId", "task_id", "id"].iter().map(|k| s(&input, k)).find(|v| !v.is_empty()).unwrap_or("");
                    match s(&input, "status") {
                        "deleted" if !id.is_empty() => closing(&dir, &session_id, &format!("task:{id}"), "", "", "deleted"),
                        _ => None,
                    }
                }
                "TodoWrite" => todo_write(&dir, &session_id, &input),
                // The Claude desktop app's own plan tool (an MCP tool, `mcp__ccd_turn__update_plan`).
                t if t.starts_with("mcp__") && t.ends_with("__update_plan") => update_plan(&dir, &session_id, &input),
                "ExitPlanMode" => {
                    let plan = ev.get("tool_response").map(|r| s(r, "plan")).filter(|p| !p.is_empty()).unwrap_or_else(|| s(&input, "plan"));
                    plan_file(&dir, &session_id, plan)
                }
                _ => None,
            };
            ctx.map(Reply::Context)
        }
        _ => None,
    }
}

/// What a hook hands back: context for Claude, or (TaskCompleted only) a hold with a reason.
pub enum Reply {
    Context(String),
    Block(String),
}

/// Unresolved leads this session asked about (for the Stop hook's "lead left hanging").
pub fn asked_unresolved(session_id: &str) -> Vec<(String, String)> {
    let dir = store_dir();
    let st = load_state(&dir);
    let Some(sess) = st.sessions.get(session_id) else { return Vec::new() };
    sess.items
        .values()
        .filter(|i| i.asked && !i.resolved && i.belief.as_deref().is_some_and(|id| lead_open(&dir, id)))
        .map(|i| (i.slug.clone().unwrap_or_default(), i.subject.clone()))
        .collect()
}

/// A plan item appeared. A lead becomes a belief (once); a step is only remembered as a step.
/// Returns the lead's slug when one was filed or reused.
fn planned(dir: &Path, session_id: &str, key: &str, subject: &str, description: &str) -> Option<String> {
    if subject.trim().is_empty() {
        return None;
    }
    let mut st = load_state(dir);
    let scope = crate::write_scope(false);
    let sess = st.sessions.entry(session_id.to_string()).or_default();
    sess.scope = scope.clone();
    sess.updated = iso_now();
    if sess.items.contains_key(key) {
        return sess.items[key].slug.clone();
    }
    let mut item = Item { subject: subject.trim().to_string(), kind: "step".into(), status: "open".into(), ..Item::default() };
    if let Some((kind, text)) = classify(subject) {
        item.kind = kind.into();
        let (id, slug) = file_lead(dir, kind, &text, description, &scope, session_id);
        LOG.with(|l| l.borrow_mut().0.push(id.clone()));
        item.belief = Some(id);
        item.slug = Some(slug);
    }
    let slug = item.slug.clone();
    sess.items.insert(key.to_string(), item);
    save_state(dir, &mut st);
    slug
}

/// Write the lead belief, or reuse an open one with the same claim in this scope.
fn file_lead(dir: &Path, kind: &str, text: &str, description: &str, scope: &str, session_id: &str) -> (String, String) {
    if let Ok(g) = memory_store::load(dir) {
        let defeated = g.defeated();
        if let Some(b) = g.current_content(&defeated).into_iter().find(|b| {
            crate::belief_scope(b) == scope && b.claim.trim().eq_ignore_ascii_case(text.trim()) && matches!(b.aspects.kind.as_deref(), Some("lead" | "hypothesis"))
        }) {
            return (b.id.clone(), b.slug.clone());
        }
    }
    let mut a = Aspects::default();
    let _ = a.set("kind", kind);
    let _ = a.set("grounding", if kind == "hypothesis" { "hypothesis" } else { "inferred" });
    let _ = a.set("temporality", "until");
    let _ = a.set("until", "investigated");
    a.tagged_by = Some("plan-hook".into());
    let txn = iso_now();
    let claim = text.replace('\n', " ");
    let id = content_id(&format!("{}|{txn}", claim.trim()));
    let slug = slugify(&claim);
    let short: String = session_id.chars().take(8).collect();
    let mut body = String::new();
    if !description.trim().is_empty() {
        body.push_str(description.trim());
        body.push_str("\n\n");
    }
    body.push_str(&format!("(open {kind} from a Claude Code plan, session {short}; close it with `mem plan resolve {slug} --dead-end|--confirmed|--dropped \"…\"`)"));
    let md = belief_md(&id, &slug, scope, &claim, &[], &body, &txn, &a, &crate::Author { session: session_id.to_string(), ..crate::Author::cli() });
    if memory_store::open(dir).put(&id, &md).is_ok() {
        crate::worker::note_writes_and_kick(dir, 1);
    }
    (id, slug)
}

/// A plan item is being closed (`completed`) or dropped (`deleted`). For an unresolved lead, the
/// text that asks for its outcome; asked once per item, so a missing answer never wedges the agent.
fn closing(dir: &Path, session_id: &str, key: &str, subject: &str, description: &str, how: &str) -> Option<String> {
    let mut st = load_state(dir);
    // A task created before the plugin was on (or by a teammate) shows up first at completion.
    if !st.sessions.get(session_id).is_some_and(|s| s.items.contains_key(key)) && !subject.is_empty() {
        planned(dir, session_id, key, subject, description);
        st = load_state(dir);
    }
    let sess = st.sessions.get_mut(session_id)?;
    sess.updated = iso_now();
    let item = sess.items.get_mut(key)?;
    item.status = how.into();
    let ask = item.kind != "step" && !item.resolved && !item.asked && item.belief.as_deref().is_some_and(|id| lead_open(dir, id));
    if ask {
        item.asked = true;
        LOG.with(|l| l.borrow_mut().1.extend(item.belief.clone()));
    }
    let (kind, slug, subj) = (item.kind.clone(), item.slug.clone().unwrap_or_default(), item.subject.clone());
    save_state(dir, &mut st);
    if !ask {
        return None;
    }
    let verb = if how == "deleted" { "You dropped" } else { "Before closing" };
    Some(format!(
        "{verb} the {kind} \"{}\": record what came of it, so the next session doesn't chase it again. Run one of:\n  \
         mem plan resolve {slug} --dead-end \"<why it isn't this: the evidence that ruled it out>\"\n  \
         mem plan resolve {slug} --confirmed \"<the finding, as a standalone fact>\"\n  \
         mem plan resolve {slug} --dropped \"<why it wasn't pursued>\"\n\
         {}",
        truncate(&subj, 100),
        if how == "deleted" { "" } else { "Then mark the task completed again." }
    ))
}

/// The Claude desktop app's plan tool. Three shapes, as it sends them:
/// - `{"items": [{content, status}], "scope"?, "intro"?}`: the whole list (pending | in_progress |
///   completed), like TodoWrite. Items that were open and vanished were dropped.
/// - `{"advance": true}`: the item in progress is done, the next pending one starts.
/// - `{"done": [1, 2], "start": 3}`: positions (1-based) in the last list, done and started.
fn update_plan(dir: &Path, session_id: &str, input: &Value) -> Option<String> {
    let mut asks: Vec<String> = Vec::new();
    if let Some(items) = input.get("items").and_then(Value::as_array) {
        let mut board: Vec<(String, String)> = Vec::new();
        for t in items {
            let content = s(t, "content").trim();
            if content.is_empty() {
                continue;
            }
            let key = format!("todo:{content}");
            planned(dir, session_id, &key, content, "");
            let status = s(t, "status");
            if status == "completed" {
                asks.extend(closing(dir, session_id, &key, content, "", "completed"));
            }
            board.push((key, status.to_string()));
        }
        let mut st = load_state(dir);
        let mut gone: Vec<String> = Vec::new();
        if let Some(sess) = st.sessions.get_mut(session_id) {
            gone = sess
                .board
                .iter()
                .filter(|(k, status)| status != "completed" && !board.iter().any(|(b, _)| b == k))
                .filter(|(k, _)| sess.items.get(k).is_some_and(|i| i.status == "open"))
                .map(|(k, _)| k.clone())
                .collect();
            sess.board = board;
        }
        save_state(dir, &mut st);
        for k in gone {
            asks.extend(closing(dir, session_id, &k, "", "", "deleted"));
        }
    } else {
        let mut st = load_state(dir);
        let sess = st.sessions.get_mut(session_id)?;
        let mut finished: Vec<String> = Vec::new();
        let at = |i: &Value| i.as_u64().and_then(|n| (n as usize).checked_sub(1));
        if input.get("advance").and_then(Value::as_bool) == Some(true) {
            let cur = sess.board.iter().position(|(_, st)| st == "in_progress");
            if let Some(c) = cur {
                sess.board[c].1 = "completed".into();
                finished.push(sess.board[c].0.clone());
            }
            let from = cur.map_or(0, |c| c + 1);
            if let Some(next) = (from..sess.board.len()).find(|&i| sess.board[i].1 == "pending") {
                sess.board[next].1 = "in_progress".into();
            }
        }
        for i in input.get("done").and_then(Value::as_array).into_iter().flatten().filter_map(at) {
            if let Some(slot) = sess.board.get_mut(i) {
                if slot.1 != "completed" {
                    slot.1 = "completed".into();
                    finished.push(slot.0.clone());
                }
            }
        }
        if let Some(slot) = input.get("start").and_then(at).and_then(|i| sess.board.get_mut(i)) {
            if slot.1 == "pending" {
                slot.1 = "in_progress".into();
            }
        }
        save_state(dir, &mut st);
        for k in finished {
            asks.extend(closing(dir, session_id, &k, "", "", "completed"));
        }
    }
    (!asks.is_empty()).then(|| asks.join("\n\n").replace("Then mark the task completed again.", ""))
}

/// Is the lead belief still current (not yet superseded or retracted)?
fn lead_open(dir: &Path, id: &str) -> bool {
    let Ok(g) = memory_store::load(dir) else { return false };
    g.by_id(id).is_some() && !g.defeated().contains(id)
}

/// The older TodoWrite tool sends the whole list each time: diff it against what we've seen.
fn todo_write(dir: &Path, session_id: &str, input: &Value) -> Option<String> {
    let todos = input.get("todos").and_then(Value::as_array)?;
    let mut asks: Vec<String> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for t in todos {
        let content = s(t, "content");
        if content.trim().is_empty() {
            continue;
        }
        let key = format!("todo:{}", content.trim());
        seen.push(key.clone());
        planned(dir, session_id, &key, content, "");
        if s(t, "status") == "completed" {
            asks.extend(closing(dir, session_id, &key, content, "", "completed"));
        }
    }
    // Items that vanished from the list were dropped.
    let st = load_state(dir);
    let gone: Vec<String> = st
        .sessions
        .get(session_id)
        .map(|s| s.items.iter().filter(|(k, i)| k.starts_with("todo:") && i.status == "open" && !seen.contains(k)).map(|(k, _)| k.clone()).collect())
        .unwrap_or_default();
    for k in gone {
        asks.extend(closing(dir, session_id, &k, "", "", "deleted"));
    }
    (!asks.is_empty()).then(|| asks.join("\n\n").replace("Then mark the task completed again.", ""))
}

/// An approved plan: only lines explicitly marked `Lead:` / `Hypothesis:` become leads (a plan file
/// is prose, and its steps aren't leads).
fn plan_file(dir: &Path, session_id: &str, plan: &str) -> Option<String> {
    let mut filed: Vec<String> = Vec::new();
    for line in plan.lines() {
        let t = line.trim().trim_start_matches(['-', '*', '+', '#', ' ']).trim_start_matches(|c: char| c.is_ascii_digit() || c == '.' || c == ')').trim();
        let t = t.trim_start_matches("**").replacen("**", "", 2);
        let lower = t.to_lowercase();
        if !(lower.starts_with("lead") || lower.starts_with("hypothesis")) {
            continue;
        }
        if classify(&t).is_none() {
            continue;
        }
        let key = format!("plan:{}", content_id(t.trim()));
        if let Some(slug) = planned(dir, session_id, &key, &t, "") {
            filed.push(slug);
        }
    }
    (!filed.is_empty()).then(|| {
        format!(
            "endoxa filed {} open lead(s) from the plan: {}. When one is settled: mem plan resolve <slug> --dead-end|--confirmed|--dropped \"…\"",
            filed.len(),
            filed.iter().map(|s| format!("[{s}]")).collect::<Vec<_>>().join(", ")
        )
    })
}

/// Context for a new session: the convention, plus the leads still open here.
fn session_start(dir: &Path) -> Option<String> {
    let open = open_leads(dir);
    let mut ctx = String::from(
        "endoxa tracks investigations: when a plan item checks a lead or tests a hypothesis, start its subject with \
         \"Lead:\" or \"Hypothesis:\". It is filed as an open lead, and when you close it you'll be asked what came of it \
         (dead end and why, confirmed finding, or dropped). Plain steps aren't recorded.",
    );
    if !open.is_empty() {
        ctx.push_str("\n\nOpen leads from earlier sessions here (check before re-investigating; settle with mem plan resolve <slug> …):");
        for (slug, kind, claim) in open.iter().take(8) {
            ctx.push_str(&format!("\n- [{slug}] ({kind}) {}", truncate(claim, 140)));
        }
        if open.len() > 8 {
            ctx.push_str(&format!("\n- … and {} more: mem plan", open.len() - 8));
        }
    }
    Some(ctx)
}

/// Current lead/hypothesis beliefs visible here, newest first.
fn open_leads(dir: &Path) -> Vec<(String, String, String)> {
    let Ok(g) = memory_store::load(dir) else { return Vec::new() };
    let sg = crate::scoped_graph(&g, &crate::active_scopes());
    let defeated = sg.defeated();
    let mut v: Vec<_> = sg
        .current_content(&defeated)
        .into_iter()
        .filter(|b| matches!(b.aspects.kind.as_deref(), Some("lead" | "hypothesis")))
        .map(|b| (b.txn_time.clone(), sg.name(b).to_string(), b.aspects.kind.clone().unwrap_or_default(), b.claim.clone()))
        .collect();
    v.sort_by(|a, b| b.0.cmp(&a.0));
    v.into_iter().map(|(_, s, k, c)| (s, k, c)).collect()
}

// --- the commands ---------------------------------------------------------------------------

/// `mem plan` — the open leads here.
pub fn cmd_list() {
    crate::hooks::end::surface_loose_ends();
    let open = open_leads(&store_dir());
    if open.is_empty() {
        println!("No open leads here. Plan items marked \"Lead:\" or \"Hypothesis:\" are tracked by the Claude Code plugin (plugins/endoxa).");
        return;
    }
    println!("{} open lead(s):\n", open.len());
    for (slug, kind, claim) in &open {
        println!("• [{slug}] ({kind}) {}", truncate(claim, 160));
    }
    println!("\nsettle one: mem plan resolve <slug> --dead-end \"why\" | --confirmed \"finding\" | --dropped \"why\"");
}

pub enum Outcome {
    DeadEnd(String),
    Confirmed(String),
    Dropped(String),
}

/// `mem plan resolve <lead> --dead-end|--confirmed|--dropped "…"` — record what came of a lead, as
/// a belief that supersedes it. Goes through `mem remember` (prejudge, scope, linker).
pub fn cmd_resolve(reference: String, outcome: Outcome, body: String) {
    let mut ev = crate::analytics::Event::start("resolve");
    ev.set("outcome", match &outcome {
        Outcome::DeadEnd(_) => "dead_end",
        Outcome::Confirmed(_) => "confirmed",
        Outcome::Dropped(_) => "dropped",
    });
    let dir = store_dir();
    let Ok(g) = memory_store::load(&dir) else {
        println!("No memories yet.");
        return;
    };
    let sg = crate::scoped_graph(&g, &crate::active_scopes());
    let Some(id) = sg.resolve_ref(reference.trim()) else {
        if let Some(m) = crate::shared_name(&sg, reference.trim(), "resolve") {
            eprintln!("{m}");
            ev.set("found", false);
            ev.finish();
            std::process::exit(2);
        }
        eprintln!("No lead '{}' here. Open leads: mem plan", reference.trim());
        ev.set("found", false);
        ev.finish();
        std::process::exit(2);
    };
    let lead = sg.by_id(&id).unwrap();
    ev.set("id", id.clone());
    if sg.defeated().contains(&id) {
        ev.set("settled", true);
        println!("[{}] is already settled (superseded or retracted).", lead.slug);
        mark_resolved(&dir, &id);
        return;
    }
    let lead_claim = lead.claim.trim().trim_end_matches('.').to_string();
    let (claim, kind, negative, grounding) = match &outcome {
        Outcome::DeadEnd(why) => (format!("Dead end: {lead_claim}. {}", why.trim()), "finding", true, "observed"),
        Outcome::Confirmed(f) => (f.trim().to_string(), "finding", false, "observed"),
        Outcome::Dropped(why) => (format!("Not pursued: {lead_claim}. {}", why.trim()), "decision", true, "told_by_user"),
    };
    let reason = match &outcome {
        Outcome::DeadEnd(r) | Outcome::Confirmed(r) | Outcome::Dropped(r) => r,
    };
    if reason.trim().is_empty() {
        eprintln!("say what came of it: the evidence for a dead end, the finding, or why it was dropped");
        ev.set("empty", true);
        ev.finish();
        std::process::exit(2);
    }
    let mut full_body = format!("Settles the {} [{}]: {lead_claim}", lead.aspects.kind.as_deref().unwrap_or("lead"), lead.slug);
    if !body.trim().is_empty() {
        full_body = format!("{}\n\n{full_body}", body.trim());
    }
    let flags = crate::cli::AspectArgs {
        kind: Some(kind.into()),
        grounding: Some(grounding.into()),
        negative,
        ..Default::default()
    };
    mark_resolved(&dir, &id);
    // Dropping is the agent's call more often than the user's; don't claim the user said so.
    let flags = if matches!(outcome, Outcome::Dropped(_)) { crate::cli::AspectArgs { grounding: None, ..flags } } else { flags };
    crate::cmd_remember(claim, Some(id), Vec::new(), false, Vec::new(), Vec::new(), full_body, flags, false, true);
}

fn mark_resolved(dir: &Path, belief: &str) {
    let mut st = load_state(dir);
    let mut changed = false;
    for sess in st.sessions.values_mut() {
        for item in sess.items.values_mut().filter(|i| i.belief.as_deref() == Some(belief)) {
            item.resolved = true;
            changed = true;
        }
    }
    if changed {
        save_state(dir, &mut st);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_markers_win_and_are_stripped() {
        assert_eq!(classify("Lead: the 502s come from the LB timeout"), Some(("lead", "the 502s come from the LB timeout".into())));
        assert_eq!(classify("Hypothesis - pool exhaustion under load"), Some(("hypothesis", "pool exhaustion under load".into())));
        assert_eq!(classify("lead:   "), None);
    }

    #[test]
    fn wording_finds_investigations_and_leaves_steps() {
        assert_eq!(classify("Check whether the cache is cold after deploy").map(|c| c.0), Some("lead"));
        assert_eq!(classify("Figure out why CI is slow").map(|c| c.0), Some("lead"));
        assert_eq!(classify("Maybe the redis client leaks connections?").map(|c| c.0), Some("hypothesis"));
        assert_eq!(classify("Reproduce the hang with a failing test").map(|c| c.0), Some("lead"));
        for step in ["Run the test suite", "Update the README", "Add a --scope flag", "Commit and push", "Write the migration", "Rewrite the spike doc", "Write tests that reproduce the hang"] {
            assert_eq!(classify(step), None, "{step}");
        }
    }

    #[test]
    fn day_math() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_438), (2025, 12, 16));
    }
}
