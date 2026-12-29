//! Settling: an agent that finds a memory out of date, or two that contradict each other, puts it right
//! there and then, because it is the one that knows (`docs/design/settling.md`).
//!
//! Nothing here can hide a memory. A stale one is replaced by an ordinary save that names it, with the
//! writer and the evidence on record. Two that only seem to clash are settled by a save that says how both
//! hold: it takes back the edge between them, and if that save is later withdrawn, the clash shows again.

use crate::{context, copies, scoped_graph, shared_name, truncate};
use memory_core::{Confidence, EdgeKind, Id, LinkProposal};
use serde_json::{json, Value};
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
         Leave it if you only suspect it. A decision, rule or preference isn't undone by code that differs from it: replace one only if the user said it changed, and otherwise tell the user what you saw.",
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

/// The edges that set the memories named in `refs` against each other, or why there is nothing to settle.
pub fn clashes(dir: &Path, refs: &[String], scopes: &[String]) -> Result<Vec<Id>, String> {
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
    let found: Vec<Id> = sg
        .relations()
        .filter(|(e, r)| r.kind == EdgeKind::Attacks && !defeated.contains(&e.id))
        .filter(|(_, r)| matches!((side(&r.subject), side(&r.object)), (Some(a), Some(b)) if a != b))
        .map(|(e, _)| e.id.clone())
        .collect();
    if found.is_empty() {
        return Err("Those memories aren't marked as contradicting each other here, so there is nothing to settle.".into());
    }
    Ok(found)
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
