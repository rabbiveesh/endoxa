//! Branch beliefs → repo canon: `mem promote`, `mem scope [adopt]`, and the worker's automatic
//! promotion pass.
//!
//! A belief written on a feature branch is scoped `repo:<id>@<branch>`. Elsewhere in the repo it
//! shows at reduced weight and its defeats are only contests (`context.rs`) until promoted. Left to a manual `mem promote` nobody runs, they pile up, so the worker does
//! it: whenever you use `mem` inside a repo (at most every `worker.promote_interval_mins`), it
//! checks that repo's branch scopes and promotes the ones whose branch has merged. Branches that
//! closed or vanished without merging are NOT promoted: they're mentioned once on the next recall
//! so a human decides.

use crate::{
    belief_scope, content_id, iso_now, load_scope_aliases, normalize_scope, promoted_belief_md,
    repo_id, save_scope_aliases, store_dir, truncate, worker, Belief, Confidence, Consolidator,
    Graph, LinkProposal,
};
use memory_onboard::{BranchStatus, MergeIndex};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

const STATE_FILE: &str = ".promote-state.json";
/// Branch names that say nothing about which repo a stray scope came from.
const NOT_EVIDENCE: &[&str] = &["main", "master", "dev", "develop", "trunk"];

// --- promoting one branch -------------------------------------------------------------------

pub struct Promoted {
    pub beliefs: usize,
    pub edges: usize,
    pub dropped_edges: usize,
}

/// The canon copy's id for a branch belief: deterministic, so promotion is idempotent and "has
/// this been promoted?" is a lookup.
fn promoted_id(orig: &str, canon_scope: &str) -> String {
    content_id(&format!("promote|{orig}|{canon_scope}"))
}

/// Lift `branch`'s beliefs into `repo:<id>` canon. Policy:
///  - NON-DESTRUCTIVE: the original `@branch` beliefs stay on disk untouched, so the branch
///    world stays relivable. Promotion writes a COPY into canon, it does not move/relabel.
///  - Each branch content-belief gets a canon copy with a fresh, DETERMINISTIC id
///    (`content_id("promote|<orig>|<canon-scope>")`) so re-running is idempotent, and a
///    `derived_from` pointer back to the branch original (provenance / reliving).
///  - EDGES COME ALONG: each branch edge-belief is re-emitted into canon through the Consolidator
///    (the sole edge writer) with its endpoints REMAPPED to the promoted copies; an endpoint
///    already in canon is kept; an unresolvable endpoint drops that edge (a canon edge must point
///    at canon beliefs).
///  - CONFLICTS: naive-merge-now, reconcile-later. No conflict gating here — copies land in canon
///    and frontier resolution + a later `mem consolidate`/adjudication settle any clash.
///  - The duplicate claim (branch original + canon copy) is expected to be collapsed by the
///    reduction/caching layer; on the default branch only the canon copy is in scope anyway.
/// Scopes are compared after `scope-aliases.json`, so beliefs filed under an adopted old
/// worktree id promote like any other.
fn promote_branch(dir: &Path, g: &Graph, id: &str, branch: &str, dry_run: bool) -> Result<Promoted, String> {
    let from_scope = format!("repo:{id}@{branch}");
    let canon_scope = format!("repo:{id}");
    let branch_beliefs: Vec<&Belief> = g.iter().filter(|b| belief_scope(b) == from_scope).collect();

    let content: Vec<&Belief> = branch_beliefs.iter().copied().filter(|b| b.relation.is_none()).collect();
    let remap: HashMap<String, String> =
        content.iter().map(|b| (b.id.clone(), promoted_id(&b.id, &canon_scope))).collect();
    let existing: HashSet<&str> = g.iter().map(|b| b.id.as_str()).collect();

    let mut beliefs = 0usize;
    for b in &content {
        let new_id = &remap[&b.id];
        if existing.contains(new_id.as_str()) {
            continue; // already promoted — idempotent
        }
        beliefs += 1;
        if dry_run {
            println!("would promote [{}] {} → {canon_scope}", b.slug, truncate(&b.claim, 70));
            continue;
        }
        let body = format!("(promoted from {from_scope} — original belief {})", b.id);
        let md = promoted_belief_md(new_id, &b.slug, &canon_scope, &b.claim, &body, &iso_now(), &b.id, &b.aspects);
        std::fs::write(dir.join(format!("{new_id}.md")), md).map_err(|e| format!("failed to write promoted belief: {e}"))?;
    }

    // Carry the edges: remap endpoints into canon, re-emit through the Consolidator.
    let resolve = |endpoint: &str| -> Option<String> {
        if let Some(p) = remap.get(endpoint) {
            Some(p.clone())
        } else if g.by_id(endpoint).map(|x| belief_scope(x) == canon_scope).unwrap_or(false) {
            Some(endpoint.to_string()) // already canon — point straight at it
        } else {
            None
        }
    };
    let mut proposals: Vec<LinkProposal> = Vec::new();
    let mut dropped_edges = 0usize;
    for e in branch_beliefs.iter().copied().filter(|b| b.relation.is_some()) {
        let r = e.relation.as_ref().unwrap();
        let (Some(subject), Some(object)) = (resolve(&r.subject), resolve(&r.object)) else {
            dropped_edges += 1;
            continue;
        };
        proposals.push(LinkProposal {
            kind: r.kind.clone(),
            subject,
            object,
            confidence: Confidence::Strong,
            rationale: format!("mem promote: carried from {from_scope}"),
            linker: "mem-promote@1".into(),
        });
    }
    let edges = if dry_run { proposals.len() } else { Consolidator::commit(dir, &proposals, &canon_scope) };
    Ok(Promoted { beliefs, edges, dropped_edges })
}

/// `mem promote [<branch>] [--dry-run]` — the manual lever (the worker does this on merge).
pub fn cmd_promote(branch_arg: Option<String>, dry_run: bool) {
    let Some(id) = repo_id() else {
        eprintln!("not in a git repo — nothing to promote");
        std::process::exit(2);
    };
    let branch = match branch_arg.or_else(crate::current_branch) {
        Some(b) => b,
        None => {
            eprintln!("could not determine a branch to promote");
            std::process::exit(2);
        }
    };
    if crate::is_default_branch(&branch) {
        eprintln!("'{branch}' is the default branch — it IS repo canon; nothing to promote");
        std::process::exit(2);
    }
    let from_scope = format!("repo:{id}@{branch}");
    let canon_scope = format!("repo:{id}");
    let dir = store_dir();
    let Ok(g) = Graph::load_dir(&dir) else {
        println!("No memories yet.");
        return;
    };
    if !g.iter().any(|b| belief_scope(b) == from_scope) {
        println!("No branch-local beliefs in scope ({from_scope}) — nothing to promote.");
        return;
    }
    match promote_branch(&dir, &g, &id, &branch, dry_run) {
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
        Ok(p) if dry_run => println!(
            "dry-run: {} belief(s) + {} edge(s) would promote into {canon_scope} ({} unresolvable edge(s) dropped)",
            p.beliefs, p.edges, p.dropped_edges
        ),
        Ok(p) => {
            println!(
                "promoted {} belief(s) and {} edge(s) from {from_scope} into {canon_scope} \
                 (originals kept; {} edge(s) dropped as unresolvable). Conflicts settle at recall — run `mem consolidate` to adjudicate.",
                p.beliefs, p.edges, p.dropped_edges
            );
            worker::note_writes_and_kick(&dir, p.beliefs);
        }
    }
}

// --- adopting beliefs filed under old per-worktree repo ids ---------------------------------

struct Adoption {
    old_id: String,
    beliefs: usize,
    reason: String,
    /// A live worktree of this repo: certain enough to apply without asking.
    certain: bool,
}

struct AdoptPlan {
    adopt: Vec<Adoption>,
    skipped: Vec<(String, String)>,
    /// `repo:<id>@<default>` beliefs to fold into canon (count), once ids are re-homed.
    fold: usize,
}

/// Which stored repo ids belong to this repo. Before repo ids came from the git common dir, each
/// worktree got its OWN id (its folder name), stranding its beliefs in `repo:<worktree>[@branch]`
/// where the main checkout never recalls them and promotion can't reach. Evidence, strongest
/// first: named explicitly; a current worktree's folder name (certain); its branches exist as
/// refs here (likely: shown, applied on `mem scope adopt`).
fn plan_adopt(g: &Graph, id: &str, default: Option<&str>, explicit: &[String], aliases: &HashMap<String, String>) -> AdoptPlan {
    let here = Path::new(".");
    let canon = format!("repo:{id}");
    // raw stored repo id → (belief count, branch names)
    let mut by_id: BTreeMap<String, (usize, BTreeSet<String>)> = BTreeMap::new();
    for b in g.iter() {
        let Some(rest) = b.scope.strip_prefix("repo:") else { continue };
        let (rid, branch) = match rest.split_once('@') {
            Some((r, br)) => (r, Some(br)),
            None => (rest, None),
        };
        let e = by_id.entry(rid.to_string()).or_default();
        if b.relation.is_none() {
            e.0 += 1; // count memories, not the edges between them
        }
        if let Some(br) = branch {
            e.1.insert(br.to_string());
        }
    }
    let worktrees: HashSet<String> = memory_onboard::worktree_names(here).into_iter().collect();
    let refs = memory_onboard::branch_names(here);
    let explicit: HashSet<&str> = explicit.iter().map(String::as_str).collect();

    let mut plan = AdoptPlan { adopt: Vec::new(), skipped: Vec::new(), fold: 0 };
    for (rid, (n, branches)) in &by_id {
        if rid == id {
            continue;
        }
        let named = explicit.contains(rid.as_str());
        let (reason, certain) = if named {
            ("named on the command line".to_string(), true)
        } else if worktrees.contains(rid) {
            ("a worktree of this repo".to_string(), true)
        } else {
            let hits = branches.iter().filter(|b| !NOT_EVIDENCE.contains(&b.as_str()) && refs.contains(*b)).count();
            if hits == 0 {
                continue;
            }
            (format!("{hits}/{} of its branches exist here", branches.len()), false)
        };
        match aliases.get(&format!("repo:{rid}")) {
            Some(to) if *to == canon => continue, // already adopted
            Some(to) if !named => {
                plan.skipped.push((rid.clone(), format!("already adopted by {to}; name it explicitly to move it")));
                continue;
            }
            _ => {}
        }
        plan.adopt.push(Adoption { old_id: rid.clone(), beliefs: *n, reason, certain });
    }

    if let Some(def) = default {
        let mut after = aliases.clone();
        for a in &plan.adopt {
            after.insert(format!("repo:{}", a.old_id), canon.clone());
        }
        let at_default = format!("{canon}@{def}");
        if !after.contains_key(&at_default) {
            plan.fold = g
                .iter()
                .filter(|b| b.relation.is_none() && normalize_scope(&b.scope, &after) == at_default)
                .count();
        }
    }
    plan
}

/// Apply (part of) a plan to the alias map. Returns whether anything changed.
fn apply_adopt(aliases: &mut HashMap<String, String>, plan: &AdoptPlan, id: &str, default: Option<&str>, only_certain: bool) -> bool {
    let canon = format!("repo:{id}");
    let mut changed = false;
    for a in plan.adopt.iter().filter(|a| a.certain || !only_certain) {
        aliases.insert(format!("repo:{}", a.old_id), canon.clone());
        changed = true;
    }
    if plan.fold > 0 {
        if let Some(def) = default {
            aliases.insert(format!("{canon}@{def}"), canon.clone());
            changed = true;
        }
    }
    changed
}

/// `mem scope adopt [<old-id>...] [--dry-run]` — re-home beliefs stranded under old repo ids,
/// and fold `@<default-branch>` scopes into canon. Non-destructive (aliases only), re-runnable.
pub fn cmd_scope_adopt(ids: Vec<String>, dry_run: bool) {
    let Some(id) = repo_id() else {
        eprintln!("not in a git repo — run `mem scope adopt` inside the repo that should own the beliefs");
        std::process::exit(2);
    };
    let canon = format!("repo:{id}");
    let dir = store_dir();
    let Ok(g) = Graph::load_dir(&dir) else {
        println!("No memories yet.");
        return;
    };
    let mut aliases = load_scope_aliases(&dir);
    let default = memory_onboard::default_branch(Path::new("."));
    let plan = plan_adopt(&g, &id, default.as_deref(), &ids, &aliases);
    for want in &ids {
        if !g.iter().any(|b| b.scope == format!("repo:{want}") || b.scope.starts_with(&format!("repo:{want}@"))) {
            eprintln!("note: no beliefs are filed under repo:{want}");
        }
    }

    let verb = if dry_run { "would adopt" } else { "adopted" };
    for a in &plan.adopt {
        println!("{verb} repo:{} → {canon}  ({} belief(s); {})", a.old_id, a.beliefs, a.reason);
    }
    for (rid, why) in &plan.skipped {
        println!("skipped repo:{rid}: {why}");
    }
    if plan.fold > 0 {
        println!("{} {} belief(s) on the default branch into {canon}", if dry_run { "would fold" } else { "folded" }, plan.fold);
    }
    if plan.adopt.is_empty() && plan.fold == 0 {
        println!("Nothing to adopt for {canon}. Name a gone worktree's id explicitly: mem scope adopt <old-id>");
        return;
    }
    if dry_run {
        println!("dry-run: nothing written.");
        return;
    }
    apply_adopt(&mut aliases, &plan, &id, default.as_deref(), false);
    if let Err(e) = save_scope_aliases(&dir, &aliases) {
        eprintln!("failed to write scope aliases: {e}");
        std::process::exit(1);
    }
    let branches: BTreeSet<String> = g
        .iter()
        .map(|b| normalize_scope(&b.scope, &aliases).into_owned())
        .filter(|s| s.starts_with(&format!("{canon}@")))
        .collect();
    println!("{} branch scope(s) now belong to {canon}; merged ones promote automatically (see: mem scope)", branches.len());
}

// --- what's waiting on which branch ---------------------------------------------------------

struct BranchRow {
    branch: String,
    /// Content beliefs not yet promoted.
    waiting: usize,
    oldest: String,
    status: BranchStatus,
}

/// Every branch of `repo:<id>` that still has unpromoted beliefs, with its merge status.
fn branch_rows(g: &Graph, id: &str, index: &MergeIndex) -> Vec<BranchRow> {
    let canon = format!("repo:{id}");
    let prefix = format!("{canon}@");
    let existing: HashSet<&str> = g.iter().map(|b| b.id.as_str()).collect();
    let mut by_branch: BTreeMap<String, (usize, String)> = BTreeMap::new();
    for b in g.iter().filter(|b| b.relation.is_none()) {
        let scope = belief_scope(b);
        let Some(branch) = scope.strip_prefix(&prefix) else { continue };
        if branch == index.default_branch() {
            continue; // the default branch IS canon (`mem scope adopt` folds these)
        }
        if existing.contains(promoted_id(&b.id, &canon).as_str()) {
            continue;
        }
        let e = by_branch.entry(branch.to_string()).or_insert((0, b.txn_time.clone()));
        e.0 += 1;
        if b.txn_time < e.1 {
            e.1 = b.txn_time.clone();
        }
    }
    by_branch
        .into_iter()
        .map(|(branch, (waiting, oldest))| BranchRow { status: index.status(&branch), branch, waiting, oldest })
        .collect()
}

fn default_branch_name(here: &Path) -> String {
    memory_onboard::default_branch(here).unwrap_or_else(|| {
        let names = memory_onboard::branch_names(here);
        if names.contains("main") || !names.contains("master") { "main".into() } else { "master".into() }
    })
}

/// Weight and label for each of this repo's `branches`, from local git plus the PR states the
/// last worker pass cached (no network on the read path).
pub fn branch_weights<'a>(dir: &Path, branches: impl Iterator<Item = &'a String>) -> HashMap<String, (f32, &'static str)> {
    let Some(id) = repo_id() else { return HashMap::new() };
    let here = Path::new(".");
    let index = MergeIndex::build(here, &default_branch_name(here), false)
        .with_pr_states(load_state(dir).pr_states.get(&id).cloned().unwrap_or_default());
    let mut out = HashMap::new();
    for b in branches {
        out.entry(b.clone()).or_insert_with(|| crate::context::branch_weight(&index.status(b)));
    }
    out
}

/// `mem scope` — the active scopes, plus what's waiting to be promoted in this repo.
pub fn cmd_scope() {
    crate::hooks::end::surface_loose_ends();
    let ctx = crate::context::Context::detect();
    println!("active scopes: {}", ctx.tags().join(", "));
    println!("  machine    {}", ctx.machine.as_deref().unwrap_or("(unknown; set MEM_MACHINE)"));
    println!("  toolchain  {}", if ctx.toolchains.is_empty() { "(no marker files here)".to_string() } else { ctx.toolchains.join(", ") });
    match (&ctx.repo, ctx.products.is_empty()) {
        (Some(_), true) => println!("  product    (none: mem scope join <product> to share beliefs with sibling repos)"),
        (Some(_), false) => println!("  product    {}", ctx.products.join(", ")),
        (None, _) => {}
    }
    if !ctx.extra.is_empty() {
        println!("  MEM_SCOPES {}", ctx.extra.join(", "));
    }
    if ctx.repo.is_some() {
        let soft = crate::context::branches_soft();
        println!("  branches   {}", if soft { "soft: other branches show at reduced weight, their changes as contests" } else { "strict: other branches hidden until promoted" });
    }
    if let Some(here) = &ctx.repo {
        // Repos often worked on in the same session (from the Claude Code hooks) that share no product.
        let map = crate::context::ScopeMap::load(&store_dir());
        let mine = map.products_of(here);
        let mut often: Vec<(String, u32)> = crate::hooks::load_state(&store_dir())
            .repo_pairs
            .into_iter()
            .filter(|(_, n)| *n >= 2)
            .filter_map(|(k, n)| {
                let (a, b) = k.split_once('|')?;
                let other = if a == here { b } else if b == here { a } else { return None };
                (!map.products_of(other).iter().any(|p| mine.contains(p))).then(|| (other.to_string(), n))
            })
            .collect();
        often.sort_by(|a, b| b.1.cmp(&a.1));
        if !often.is_empty() {
            let list: Vec<String> = often.iter().take(5).map(|(r, n)| format!("{r} ({n} sessions)")).collect();
            println!("  often with {}  — same product? mem scope join <name> (here and --repo <id>)", list.join(", "));
        }
    }
    println!("file a belief elsewhere: mem remember --scope product|toolchain|machine|global \"…\"");
    let Some(id) = repo_id() else { return };
    let dir = store_dir();
    let Ok(g) = Graph::load_dir(&dir) else { return };
    let here = Path::new(".");
    let state = load_state(&dir);
    // Local git evidence now, plus the PR states the last worker pass got from `gh` (calling gh
    // here would put the network on a status command).
    let index = MergeIndex::build(here, &default_branch_name(here), false)
        .with_pr_states(state.pr_states.get(&id).cloned().unwrap_or_default());
    let rows = branch_rows(&g, &id, &index);
    let canon = format!("repo:{id}");
    if rows.is_empty() {
        println!("nothing waiting to be promoted into {canon}");
    } else {
        let total: usize = rows.iter().map(|r| r.waiting).sum();
        let count = |f: fn(&BranchStatus) -> bool| rows.iter().filter(|r| f(&r.status)).count();
        println!(
            "\nwaiting for {canon}: {total} memor{} on {} branch(es) — {} merged, {} open, {} closed/gone",
            if total == 1 { "y" } else { "ies" },
            rows.len(),
            count(|s| matches!(s, BranchStatus::Merged { .. })),
            count(|s| matches!(s, BranchStatus::Open)),
            count(|s| matches!(s, BranchStatus::Closed | BranchStatus::Gone)),
        );
        let groups: [(&str, fn(&BranchStatus) -> bool, &str); 3] = [
            ("merged", |s| matches!(s, BranchStatus::Merged { .. }), "promoted automatically on the next pass (or now: mem promote <branch>)"),
            ("closed/gone", |s| matches!(s, BranchStatus::Closed | BranchStatus::Gone), "not merged — keep with `mem promote <branch>`, or `mem forget` them"),
            ("open", |s| matches!(s, BranchStatus::Open), "promote when they merge"),
        ];
        for (label, f, hint) in groups {
            let mut g: Vec<&BranchRow> = rows.iter().filter(|r| f(&r.status)).collect();
            if g.is_empty() {
                continue;
            }
            g.sort_by(|a, b| b.waiting.cmp(&a.waiting).then(a.branch.cmp(&b.branch)));
            println!("\n  {label} — {hint}");
            for r in g.iter().take(12) {
                println!("    {:>3}  {}  (since {})", r.waiting, r.branch, &r.oldest[..r.oldest.len().min(10)]);
            }
            if g.len() > 12 {
                println!("    … and {} more", g.len() - 12);
            }
        }
    }
    let plan = plan_adopt(&g, &id, memory_onboard::default_branch(here).as_deref(), &[], &load_scope_aliases(&dir));
    if !plan.adopt.is_empty() || plan.fold > 0 {
        let n: usize = plan.adopt.iter().map(|a| a.beliefs).sum::<usize>() + plan.fold;
        println!("\n{n} memor{} filed under old worktree ids look like this repo's: mem scope adopt --dry-run", if n == 1 { "y" } else { "ies" });
    }
}

// --- the automatic pass (run by the worker) -------------------------------------------------

#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct PromoteState {
    /// repo id → epoch secs of its last automatic pass.
    last_check: BTreeMap<String, u64>,
    /// Things already mentioned once (`repo:<id>@<branch>` abandoned, `adopt:<old-id>` hints).
    mentioned: BTreeSet<String>,
    /// repo id → head branch → PR state, from the last pass that reached `gh`.
    pr_states: BTreeMap<String, HashMap<String, String>>,
}

fn load_state(dir: &Path) -> PromoteState {
    std::fs::read_to_string(dir.join(STATE_FILE)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn save_state(dir: &Path, s: &PromoteState) {
    let tmp = dir.join(format!("{STATE_FILE}.tmp"));
    if let Ok(json) = serde_json::to_string(s) {
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, dir.join(STATE_FILE));
        }
    }
}

/// Cheap foreground check: is this repo due an automatic promotion pass?
pub fn due(dir: &Path, interval_mins: u64, now: u64) -> bool {
    let Some(id) = repo_id() else { return false };
    let last = load_state(dir).last_check.get(&id).copied().unwrap_or(0);
    now.saturating_sub(last) >= interval_mins * 60
}

/// One automatic pass over the repo the worker was started in: adopt this repo's live worktree
/// ids, promote every merged branch, and mention (once) branches that closed or vanished without
/// merging. Returns the summary line for recall (None when there's nothing to say) and how many
/// beliefs were written.
pub fn auto_pass(dir: &Path, now: u64) -> (Option<String>, usize) {
    let Some(id) = repo_id() else { return (None, 0) };
    let here = Path::new(".");
    let mut state = load_state(dir);
    state.last_check.insert(id.clone(), now);
    let Ok(g) = Graph::load_dir(dir) else {
        save_state(dir, &state);
        return (None, 0);
    };
    let mut parts: Vec<String> = Vec::new();

    // Silent adoption for certain evidence; a one-time hint for the rest.
    let default = memory_onboard::default_branch(here);
    let mut aliases = load_scope_aliases(dir);
    let plan = plan_adopt(&g, &id, default.as_deref(), &[], &aliases);
    if apply_adopt(&mut aliases, &plan, &id, default.as_deref(), true) {
        match save_scope_aliases(dir, &aliases) {
            Ok(()) => {
                let n: usize = plan.adopt.iter().filter(|a| a.certain).map(|a| a.beliefs).sum::<usize>() + plan.fold;
                parts.push(format!("adopted {n} memor{} filed under this repo's worktree names", if n == 1 { "y" } else { "ies" }));
            }
            Err(e) => parts.push(format!("could not save scope aliases: {e}")),
        }
    }
    let hints: Vec<&Adoption> =
        plan.adopt.iter().filter(|a| !a.certain && !state.mentioned.contains(&format!("adopt:{}", a.old_id))).collect();
    if !hints.is_empty() {
        let n: usize = hints.iter().map(|a| a.beliefs).sum();
        parts.push(format!("{n} memor{} under old worktree ids look like repo:{id}'s — mem scope adopt --dry-run", if n == 1 { "y" } else { "ies" }));
        for a in hints {
            state.mentioned.insert(format!("adopt:{}", a.old_id));
        }
    }

    // MEM_NO_GH=1: local git evidence only (tests, offline machines).
    let use_gh = std::env::var_os("MEM_NO_GH").is_none();
    let index = MergeIndex::build(here, &default_branch_name(here), use_gh);
    let index = if index.gh_ok {
        state.pr_states.insert(id.clone(), index.pr_states().clone());
        index
    } else {
        index.with_pr_states(state.pr_states.get(&id).cloned().unwrap_or_default())
    };
    let rows = branch_rows(&g, &id, &index);

    let mut written = 0usize;
    let mut lifted: Vec<String> = Vec::new();
    for r in rows.iter().filter(|r| matches!(r.status, BranchStatus::Merged { .. })) {
        match promote_branch(dir, &g, &id, &r.branch, false) {
            Ok(p) if p.beliefs > 0 => {
                written += p.beliefs;
                lifted.push(r.branch.clone());
            }
            Ok(_) => {}
            Err(e) => parts.push(format!("promote {} failed: {e}", r.branch)),
        }
    }
    if written > 0 {
        let mut names = lifted.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
        if lifted.len() > 3 {
            names.push_str(&format!(", +{}", lifted.len() - 3));
        }
        parts.push(format!("promoted {written} memor{} from {} merged branch(es) ({names})", if written == 1 { "y" } else { "ies" }, lifted.len()));
    }

    let abandoned: Vec<&BranchRow> = rows
        .iter()
        .filter(|r| matches!(r.status, BranchStatus::Closed | BranchStatus::Gone))
        .filter(|r| !state.mentioned.contains(&format!("repo:{id}@{}", r.branch)))
        .collect();
    if !abandoned.is_empty() {
        let n: usize = abandoned.iter().map(|r| r.waiting).sum();
        let first = &abandoned[0].branch;
        let more = if abandoned.len() > 1 { format!(" and {} other branch(es)", abandoned.len() - 1) } else { String::new() };
        parts.push(format!(
            "{n} memor{} on {first}{more} {} no merge I can find (branch closed or deleted) — keep: mem promote <branch>; list: mem scope",
            if n == 1 { "y" } else { "ies" },
            if n == 1 { "has" } else { "have" }
        ));
        for r in abandoned {
            state.mentioned.insert(format!("repo:{id}@{}", r.branch));
        }
    }

    save_state(dir, &state);
    ((!parts.is_empty()).then(|| parts.join(" · ")), written)
}
