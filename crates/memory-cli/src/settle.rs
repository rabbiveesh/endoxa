//! Settling: an agent that finds a memory out of date, or two that contradict each other, puts it right
//! there and then, because it is the one that knows (`docs/design/settling.md`).
//!
//! Nothing here can hide a memory. A stale one is replaced by an ordinary save that names it, with the
//! writer and the evidence on record. Two that only seem to clash are settled by a save that says how both
//! hold: it takes back the edge between them, and if that save is later withdrawn, the clash shows again.

use crate::{context, copies, scoped_graph, shared_name, truncate};
use memory_core::{Belief, Confidence, EdgeKind, Graph, Id, LinkProposal};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;

/// The labels that say a memory no longer holds.
pub const FALLEN: [&str; 2] = ["stale", "wrong"];

/// The memories just rated as no longer true that still stand: what their rater should put right.
pub fn standing(dir: &Path, rated: &[(String, String)]) -> Vec<Value> {
    let bad: Vec<&(String, String)> = rated.iter().filter(|(_, l)| FALLEN.contains(&l.as_str())).collect();
    if bad.is_empty() {
        return Vec::new();
    }
    let Ok(g) = memory_store::open(dir).around(&bad.iter().map(|x| x.0.as_str()).collect::<Vec<_>>()) else { return Vec::new() };
    let defeated = g.defeated();
    let mut out: Vec<Value> = Vec::new();
    for (id, label) in bad {
        let Some(b) = g.by_id(id).filter(|b| !defeated.contains(&b.id)) else { continue };
        if out.iter().all(|x| x["claim"] != b.claim.as_str()) {
            out.push(json!({ "id": id, "name": g.name(b), "claim": b.claim, "kind": b.aspects.kind, "label": label }));
        }
    }
    out
}

/// What the rater is told about them. `tools`: it has endoxa's tools, not the command.
pub fn put_right(all: &[Value], tools: bool) -> Option<String> {
    if all.is_empty() {
        return None;
    }
    let list: String = all
        .iter()
        .map(|x| {
            let kind = x["kind"].as_str().map(|k| format!("  ({k})")).unwrap_or_default();
            format!("\n  [{}] {}{kind}", x["name"].as_str().unwrap_or("?"), truncate(x["claim"].as_str().unwrap_or(""), 300))
        })
        .collect();
    let how = if tools {
        "call `remember` with what is true now, `supersedes` with the name in brackets, and in `evidence` what you saw that shows it"
    } else {
        "mem remember --supersedes <name> --body \"<what you saw that shows it>\" \"<what is true now>\""
    };
    Some(format!(
        "\nYou rated {} as no longer true, but it still stands, so the next session will be told it again. You know what changed, so put it right now:{list}\n\
         For each: {how} (a commit, a file and line, a run).\n\
         Leave it if you only suspect it. A decision, rule or preference isn't undone by code that differs from it: replace one only if the user said it changed, and otherwise ask the user, telling them what you saw.",
        if all.len() == 1 { "this".into() } else { format!("these {}", all.len()) }
    ))
}

/// Said under a recall that shows contested memories.
pub fn contested(tools: bool) -> String {
    let (wrong, both) = if tools {
        ("`supersedes` naming the wrong one", "`both_hold` naming both")
    } else {
        ("`--supersedes` naming the wrong one", "`--both-hold` naming each")
    };
    let how = if tools { "`remember` what you found, with `evidence`" } else { "`mem remember` what you found, with `--body` saying how you know" };
    format!(
        "\nIf your work shows which of the contested memories holds, settle it: {how}, and {wrong}, or {both} if they don't really clash. \
         Go by what you checked, never by which is newer or sounds surer. A user's decision or preference is theirs to settle, so ask them."
    )
}

/// The contradictions touching `ids` that only the user can settle, because a side of them is the user's own
/// decision, rule or preference: that one, what goes against it, and which of the two is the newer
/// (`attacks` edges are drawn from the newer memory, by dates that see through promoted copies).
pub fn users_to_settle<'a>(g: &Graph, defeated: &HashSet<Id>, ids: impl Iterator<Item = &'a str>) -> Vec<Value> {
    let ids: Vec<&str> = ids.collect();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut found: Vec<(usize, Value)> = Vec::new();
    for (e, r) in g.relations().filter(|(e, r)| r.kind == EdgeKind::Attacks && r.subject != r.object && !defeated.contains(&e.id)) {
        let Some(at) = ids.iter().position(|id| *id == r.subject || *id == r.object) else { continue };
        let (Some(newer), Some(older)) = (g.by_id(&r.subject), g.by_id(&r.object)) else { continue };
        if defeated.contains(&newer.id) || defeated.contains(&older.id) || !(newer.users_call() || older.users_call()) {
            continue;
        }
        let pair = if newer.id < older.id { (newer.id.clone(), older.id.clone()) } else { (older.id.clone(), newer.id.clone()) };
        if !seen.insert(pair) {
            continue;
        }
        let (theirs, against) = if older.users_call() { (older, newer) } else { (newer, older) };
        let side = |b: &Belief| json!({ "id": b.id, "name": g.name(b), "claim": b.claim });
        found.push((at, json!({ "theirs": side(theirs), "against": side(against), "both_theirs": against.users_call(), "newer": newer.id, "edge": e.id })));
    }
    found.sort_by_key(|x| x.0);
    found.into_iter().map(|x| x.1).collect()
}

/// Whether the memory `id` is a side of one of them.
pub fn is_users(all: &[Value], id: &Value) -> bool {
    all.iter().any(|x| x["theirs"]["id"] == *id || x["against"]["id"] == *id)
}

/// What a recall that came as JSON says under its hits about the contradictions among them.
pub fn under(v: &Value, tools: bool) -> Vec<String> {
    let theirs = v["ask_user"].as_array().map_or(&[][..], Vec::as_slice);
    let open = v["hits"].as_array().into_iter().flatten().any(|h| h["contested_by"].as_array().is_some_and(|c| !c.is_empty()) && !is_users(theirs, &h["id"]));
    open.then(|| contested(tools)).into_iter().chain(ask_user(theirs, tools)).collect()
}

/// What an agent that was shown them is told: work from the newer one, and ask the user afterwards.
pub fn ask_user(all: &[Value], tools: bool) -> Option<String> {
    if all.is_empty() {
        return None;
    }
    let line = |all: &Value, k: &str| {
        let x = &all[k];
        let newer = if all["newer"] == x["id"] { " (newer)" } else { "" };
        format!("{newer}: [{}] {}", x["name"].as_str().unwrap_or("?"), truncate(x["claim"].as_str().unwrap_or(""), 300))
    };
    let list: String = all
        .iter()
        .map(|x| {
            let head = if x["both_theirs"] == true { "The user also decided" } else { "Against it" };
            format!("\n  The user decided{}\n    {head}{}", line(x, "theirs"), line(x, "against"))
        })
        .collect();
    let save = if tools {
        "`remember` their answer as what the user said, with `supersedes` naming the side that no longer holds, or `both_hold` naming both"
    } else {
        "`mem remember --grounding told_by_user` their answer, with `--supersedes` naming the side that no longer holds, or `--both-hold` naming each"
    };
    Some(format!(
        "\nASK THE USER AFTERWARDS: {} with a decision of theirs.{list}\n\
         If your work touches this, take the newer one as current and go ahead without waiting. Then tell the user, in your reply, \
         what you went by: show them both sides and ask which holds. Don't settle it in memory before they answer. Once they have, {save}.",
        if all.len() == 1 { "a memory conflicts".into() } else { format!("{} memories conflict", all.len()) }
    ))
}

/// Said to an agent whose save named decisions of the user's to replace: `names` stay in view beside it.
pub fn kept(names: &[String]) -> Option<String> {
    if names.is_empty() {
        return None;
    }
    let list = names.iter().map(|n| format!("[{n}]")).collect::<Vec<_>>().join(", ");
    Some(format!(
        "{list} is the user's own decision, so it isn't hidden: both are shown, as a conflict. \
         Go ahead with the newer one, and ask the user afterwards which holds. \
         If they have already told you, save that, saying that the user said it, and name the same memory again."
    ))
}

/// Contradictions a save says it settles: the edges, and which of the memories are the user's own decisions.
#[derive(Default)]
pub struct Clash {
    pub edges: Vec<Id>,
    pub theirs: Vec<String>,
}

/// The edges that set the memories named in `refs` against each other, or why there is nothing to settle.
pub fn clashes(dir: &Path, refs: &[String], scopes: &[String]) -> Result<Clash, String> {
    if refs.len() < 2 {
        return Err("`both_hold` takes the names of the memories that seem to contradict each other, two or more.".into());
    }
    let store = memory_store::open(dir);
    let g = store.around(&refs.iter().map(String::as_str).collect::<Vec<_>>())?;
    let sg = scoped_graph(&g, scopes);
    let mut sides: Vec<Vec<Id>> = Vec::new();
    for r in refs {
        if let Some(why) = shared_name(&sg, r, "settle") {
            return Err(why);
        }
        let Some(b) = sg.resolve_ref(r).and_then(|id| sg.by_id(&id)) else { return Err(format!("There is no memory [{r}] here.")) };
        sides.push(copies(dir, b, scopes).into_iter().map(|c| c.0).collect());
    }
    let all: Vec<&str> = sides.iter().flatten().map(String::as_str).collect();
    let g = store.around(&all)?;
    let sg = scoped_graph(&g, scopes);
    let defeated = sg.defeated();
    let side = |id: &str| sides.iter().position(|s| s.iter().any(|x| x == id));
    let edges: Vec<Id> = sg
        .relations()
        .filter(|(e, r)| r.kind == EdgeKind::Attacks && !defeated.contains(&e.id))
        .filter(|(_, r)| matches!((side(&r.subject), side(&r.object)), (Some(a), Some(b)) if a != b))
        .map(|(e, _)| e.id.clone())
        .collect();
    if edges.is_empty() {
        return Err("Those memories aren't marked as contradicting each other here, so there is nothing to settle.".into());
    }
    let mut theirs: Vec<String> = sides.iter().flatten().filter_map(|id| sg.by_id(id)).filter(|b| b.users_call()).map(|b| sg.name(b).to_string()).collect();
    theirs.dedup();
    Ok(Clash { edges, theirs })
}

/// `clashes` for a save as it was sent, before it is accepted.
pub fn check(req: &crate::RememberReq) -> Option<String> {
    if req.both_hold.is_empty() {
        return None;
    }
    let ctx = req.ctx.clone().unwrap_or_else(context::Context::detect);
    let tags = crate::author_tags(req, &ctx).ok()?;
    clashes(&crate::store_dir(), &req.both_hold, &[ctx.tags(), tags].concat()).err()
}

/// Take back `edges` in the name of the memory `id`, which says how both sides hold.
pub fn take_back(dir: &Path, id: &str, edges: &[Id], scope: &str) -> usize {
    let all: Vec<LinkProposal> = edges
        .iter()
        .map(|e| LinkProposal {
            kind: EdgeKind::Retracts,
            subject: id.to_string(),
            object: e.clone(),
            confidence: Confidence::Strong,
            rationale: "author: both memories hold, for the reason this one gives".into(),
            linker: "both-hold@1".into(),
        })
        .collect();
    memory_consolidate::Consolidator::commit(dir, &all, scope)
}
