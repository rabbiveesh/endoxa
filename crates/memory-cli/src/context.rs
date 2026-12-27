//! Scope as a set of typed tags, and the context that decides which tags are active here.
//!
//! A belief is filed under a home `scope` plus any `also_in` tags. The tag types:
//!
//! | tag | active when |
//! |---|---|
//! | `global` | always |
//! | `machine:<host>` | on that computer (`MEM_MACHINE` overrides the hostname) |
//! | `toolchain:<t>` | the repo (or the folder, outside a repo) has a marker file: `Cargo.toml` → rust … |
//! | `product:<p>` | this repo is in product `p` (`mem scope join <p>`, kept in `scope-map.json`) |
//! | `repo:<id>` | inside that repo, any branch |
//! | `repo:<id>@<branch>` | on that branch (and, softly, elsewhere in the repo; see below) |
//!
//! `MEM_SCOPES="product:swimply,toolchain:rust"` adds tags to the context by hand (outside a repo,
//! or from a tool that knows more than git does).
//!
//! **Visibility.** A belief shows when any of its tags is active. The repo boundary is hard: a repo
//! tag only ever matches its own repo, and a belief only crosses into another repo through a tag
//! that repo also carries (a shared product, a toolchain, this machine, global). Writing a product
//! tag requires the current repo to be in that product, so knowledge can't be filed into an
//! unrelated repo by accident.
//!
//! **Branches are soft.** Inside a repo, a belief written on another branch stays visible (unless its
//! `generality` is `branch`), discounted by that branch's merge status, and its defeats stay home:
//! a supersede or retraction authored on `feat/x` defeats only on `feat/x`. Everywhere else the
//! canon belief stays current and is shown as contested on `feat/x`, with the branch's belief
//! beside it. `recall.branches = "strict"` (env `MEM_RECALL_BRANCHES=strict`) restores the wall.

use crate::{belief_scope, content_id, home_scope, Belief, Confidence, Consolidator, EdgeKind, Graph, LinkProposal};
use memory_onboard::BranchStatus;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Marker files → toolchain name. First match per name wins; a repo can have several toolchains.
pub const TOOLCHAIN_MARKERS: &[(&str, &str)] = &[
    ("Cargo.toml", "rust"),
    ("package.json", "node"),
    ("deno.json", "deno"),
    ("pyproject.toml", "python"),
    ("setup.py", "python"),
    ("requirements.txt", "python"),
    ("go.mod", "go"),
    ("Gemfile", "ruby"),
    ("cpanfile", "perl"),
    ("Makefile.PL", "perl"),
    ("dist.ini", "perl"),
    ("pom.xml", "jvm"),
    ("build.gradle", "jvm"),
    ("build.gradle.kts", "jvm"),
    ("mix.exs", "elixir"),
    ("composer.json", "php"),
    ("Package.swift", "swift"),
    ("pubspec.yaml", "dart"),
];

/// The tag types a writer may name with `--scope`.
pub const TAG_TYPES: &[&str] = &["global", "machine", "toolchain", "product", "repo"];

/// A tag value: lowercase, no spaces or separators that would break a tag.
fn norm(v: &str) -> String {
    v.trim()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_whitespace() || c == ',' || c == '[' || c == ']' || c == '@' { '-' } else { c })
        .collect()
}

/// This computer's name: `MEM_MACHINE`, else the hostname up to the first dot (so `veeshmac.local`
/// and `veeshmac` are the same machine), lowercased.
pub fn machine() -> Option<String> {
    let raw = std::env::var("MEM_MACHINE")
        .ok()
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        })
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .or_else(|| std::env::var("HOSTNAME").ok())?;
    let short = norm(raw.trim().split('.').next().unwrap_or(""));
    (!short.is_empty()).then_some(short)
}

/// Toolchains whose marker files sit in `root`.
pub fn toolchains(root: &Path) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (file, name) in TOOLCHAIN_MARKERS {
        if root.join(file).exists() && !out.iter().any(|n| n == name) {
            out.push(name.to_string());
        }
    }
    out
}

/// Where to look for marker files: the worktree root, else the current folder.
fn project_root() -> PathBuf {
    crate::git(&["rev-parse", "--show-toplevel"]).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

// --- the repo → product map (scope-map.json in the store) -----------------------------------

pub const SCOPE_MAP_FILE: &str = "scope-map.json";

/// `{ "products": { "swimply": ["Swimply_Admin", "Swimply_App"] } }`. Lives in the store, not in
/// per-machine config, because which repos make up a product is shared knowledge.
#[derive(Default, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ScopeMap {
    pub products: BTreeMap<String, BTreeSet<String>>,
}

impl ScopeMap {
    pub fn load(dir: &Path) -> ScopeMap {
        std::fs::read_to_string(dir.join(SCOPE_MAP_FILE))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, dir: &Path) -> Result<(), String> {
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        let tmp = dir.join(format!("{SCOPE_MAP_FILE}.tmp"));
        std::fs::write(&tmp, json + "\n").map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, dir.join(SCOPE_MAP_FILE)).map_err(|e| e.to_string())
    }

    pub fn products_of(&self, repo: &str) -> Vec<String> {
        self.products.iter().filter(|(_, repos)| repos.contains(repo)).map(|(p, _)| p.clone()).collect()
    }
}

/// `mem scope join|leave <product> [--repo <id>]`.
pub fn cmd_join(product: &str, repo: Option<String>, join: bool) {
    let p = norm(product);
    if p.is_empty() {
        eprintln!("name a product, e.g. mem scope join swimply");
        std::process::exit(2);
    }
    let Some(repo) = repo.or_else(crate::repo_id) else {
        eprintln!("not in a git repo; name one with --repo <id>");
        std::process::exit(2);
    };
    let dir = crate::store_dir();
    let mut map = ScopeMap::load(&dir);
    let changed = if join {
        map.products.entry(p.clone()).or_default().insert(repo.clone())
    } else {
        let removed = map.products.get_mut(&p).map(|r| r.remove(&repo)).unwrap_or(false);
        if map.products.get(&p).is_some_and(|r| r.is_empty()) {
            map.products.remove(&p);
        }
        removed
    };
    if !changed {
        println!("{repo} {} product:{p} — nothing to change", if join { "is already in" } else { "isn't in" });
        return;
    }
    if let Err(e) = map.save(&dir) {
        eprintln!("could not write {SCOPE_MAP_FILE}: {e}");
        std::process::exit(1);
    }
    let members: Vec<String> = map.products.get(&p).map(|r| r.iter().cloned().collect()).unwrap_or_default();
    if join {
        println!("{repo} joined product:{p} (repos: {}).", members.join(", "));
        println!("Beliefs filed with --scope product now show in every repo of it; the prejudge can pick it too.");
    } else {
        println!("{repo} left product:{p}. Its product beliefs stay on disk and still show in the other repos.");
    }
}

// --- repos that changed their name -----------------------------------------------------------

/// `name`, `owner/name` or `repo:name` → `repo:name`.
fn repo_scope(given: &str) -> String {
    let given = given.trim().trim_end_matches('/');
    let name = given.strip_prefix("repo:").unwrap_or(given).trim_end_matches(".git");
    let name = name.rsplit('/').next().unwrap_or(name);
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) {
        eprintln!("`{given}` isn't a repository name");
        std::process::exit(2);
    }
    format!("repo:{name}")
}

fn load_or_exit(dir: &Path) -> Graph {
    memory_store::load(dir).unwrap_or_else(|e| {
        eprintln!("could not read the store: {e}");
        std::process::exit(1);
    })
}

/// Memories (not edges) filed under `scope` or a branch of it, as written.
fn filed_under(g: &Graph, scope: &str) -> usize {
    g.content().filter(|b| b.scope == scope || b.scope.strip_prefix(scope).is_some_and(|r| r.starts_with('@'))).count()
}

fn relation(kind: EdgeKind, subject: &str, object: &str, why: String) -> LinkProposal {
    LinkProposal { kind, subject: subject.into(), object: object.into(), confidence: Confidence::Strong, rationale: why, linker: "mem-scope@1".into() }
}

/// Retract the renames of `old` in force. Returns how many there were.
fn retract_renames(dir: &Path, g: &Graph, old: &str, ev: &mut crate::analytics::Event) -> usize {
    let gone: Vec<LinkProposal> = g
        .renames()
        .into_iter()
        .filter(|(_, from, _)| from == old)
        .map(|(id, _, _)| relation(EdgeKind::Retracts, &id, &id, "mem scope unrename".into()))
        .collect();
    if Consolidator::commit(dir, &gone, "global") != gone.len() {
        eprintln!("could not take the old rename back");
        ev.finish();
        std::process::exit(1);
    }
    gone.len()
}

/// `mem scope rename <old> <new>`.
pub fn cmd_rename(old: &str, new: &str) {
    let (from, to) = (repo_scope(old), repo_scope(new));
    let mut ev = crate::analytics::Event::start("scope");
    ev.set("action", "rename");
    ev.set("changed", false);
    let dir = crate::store_dir();
    let g = load_or_exit(&dir);
    let now: memory_store::Renames = g.renames().into_iter().map(|(_, f, t)| (f, t)).collect();
    if crate::renamed(&to, &now) == from || from == to {
        eprintln!("{to} already leads to {from}: a repo can't be renamed to itself");
        ev.finish();
        std::process::exit(2);
    }
    if now.get(&from) == Some(&to) {
        println!("{from} already leads to {to}.");
        return;
    }
    let moved = retract_renames(&dir, &g, &from, &mut ev);
    let rename = relation(EdgeKind::parse(memory_core::RENAMED_TO), &from, &to, format!("mem scope rename: {from} is now {to}"));
    if Consolidator::commit_again(&dir, &rename, "global") != Ok(true) {
        eprintln!("could not record the rename");
        ev.finish();
        std::process::exit(1);
    }
    let n = filed_under(&g, &from);
    ev.set("changed", true);
    ev.set("replaced", moved);
    ev.set("memories", n);
    println!("{from} → {to}: {n} memor{} now show there. Undo: mem scope unrename {}", if n == 1 { "y" } else { "ies" }, &from[5..]);
    if n == 0 {
        println!("note: nothing is filed under {from}");
    }
}

/// `mem scope unrename <old>`.
pub fn cmd_unrename(old: &str) {
    let from = repo_scope(old);
    let mut ev = crate::analytics::Event::start("scope");
    ev.set("action", "unrename");
    let dir = crate::store_dir();
    let n = retract_renames(&dir, &load_or_exit(&dir), &from, &mut ev);
    ev.set("changed", n > 0);
    println!("{}", if n > 0 { format!("{from} stands on its own again.") } else { format!("{from} has no rename.") });
}

/// `mem scope renames`.
pub fn cmd_renames() {
    let g = load_or_exit(&crate::store_dir());
    let all = g.renames();
    if all.is_empty() {
        println!("No renames.");
    }
    for (_, from, to) in all {
        println!("{from} → {to}  ({} memories)", filed_under(&g, &from));
    }
}

// --- the active context ---------------------------------------------------------------------

/// The tags active here, and the pieces they came from.
#[derive(Debug, Clone, Default)]
pub struct Context {
    pub machine: Option<String>,
    pub toolchains: Vec<String>,
    pub products: Vec<String>,
    pub repo: Option<String>,
    /// The current branch when it isn't the default one.
    pub branch: Option<String>,
    /// From `MEM_SCOPES`.
    pub extra: Vec<String>,
}

impl Context {
    pub fn detect() -> Context {
        let repo = crate::repo_id();
        let branch = repo.as_ref().and_then(|_| crate::current_branch()).filter(|b| !crate::is_default_branch(b));
        let products = repo.as_deref().map(|r| ScopeMap::load(&crate::store_dir()).products_of(r)).unwrap_or_default();
        let extra = std::env::var("MEM_SCOPES")
            .unwrap_or_default()
            .split(',')
            .filter_map(|t| parse_tag(t).ok())
            .collect();
        Context { machine: machine(), toolchains: toolchains(&project_root()), products, repo, branch, extra }
    }

    /// Every active tag, broadest first.
    pub fn tags(&self) -> Vec<String> {
        let mut t = vec!["global".to_string()];
        t.extend(self.machine.iter().map(|m| format!("machine:{m}")));
        t.extend(self.toolchains.iter().map(|x| format!("toolchain:{x}")));
        t.extend(self.products.iter().map(|p| format!("product:{p}")));
        if let Some(r) = &self.repo {
            t.push(format!("repo:{r}"));
            if let Some(b) = &self.branch {
                t.push(format!("repo:{r}@{b}"));
            }
        }
        for x in &self.extra {
            if !t.contains(x) {
                t.push(x.clone());
            }
        }
        t
    }

    /// Where a plain `remember` files a belief: this branch, this repo, or global outside a repo.
    pub fn write_home(&self) -> String {
        match (&self.repo, &self.branch) {
            (Some(r), Some(b)) => format!("repo:{r}@{b}"),
            (Some(r), None) => format!("repo:{r}"),
            _ => "global".into(),
        }
    }

    /// What `--scope` may name here, as the prejudge is shown them: `repo` stands for
    /// [`Context::write_home`] (with the branch), the rest are literal tags.
    pub fn choices(&self) -> Vec<String> {
        let mut c = Vec::new();
        if self.repo.is_some() {
            c.push("repo".to_string());
        }
        c.extend(self.products.iter().map(|p| format!("product:{p}")));
        c.extend(self.toolchains.iter().map(|x| format!("toolchain:{x}")));
        c.extend(self.machine.iter().map(|m| format!("machine:{m}")));
        c.push("global".into());
        c
    }

    /// Resolve one `--scope` value to a tag. Bare types take the active value (`product` → this
    /// repo's product); naming another repo, or a product this repo isn't in, is refused.
    pub fn resolve(&self, raw: &str) -> Result<String, String> {
        let raw = raw.trim();
        let (ty, val) = match raw.split_once(':') {
            Some((t, v)) => (t.trim().to_lowercase(), Some(v.trim())),
            None => (raw.to_lowercase(), None),
        };
        let one = |kind: &str, have: &[String], hint: &str| -> Result<String, String> {
            match have {
                [only] => Ok(format!("{kind}:{only}")),
                [] => Err(format!("no {kind} is active here. {hint}")),
                many => Err(format!("several {kind}s are active here ({}); name one, e.g. --scope {kind}:{}", many.join(", "), many[0])),
            }
        };
        match (ty.as_str(), val) {
            ("global", None) => Ok("global".into()),
            ("repo" | "branch", None) => match &self.repo {
                Some(_) => Ok(self.write_home()),
                None => Err("not in a git repo, so there is no repo scope here".into()),
            },
            ("repo", Some(v)) => match &self.repo {
                Some(r) if v == r || v.split('@').next() == Some(r.as_str()) => Ok(self.write_home()),
                _ => Err(format!(
                    "repo:{v} isn't this repo. A belief only reaches another repo through a shared tag: \
                     join both repos to a product (mem scope join <product>) and use --scope product"
                )),
            },
            ("machine", None) => self.machine.clone().map(|m| format!("machine:{m}")).ok_or_else(|| "could not tell this machine's name; set MEM_MACHINE".into()),
            ("machine", Some(v)) if !norm(v).is_empty() => Ok(format!("machine:{}", norm(v))),
            ("toolchain", None) => one("toolchain", &self.toolchains, "name it, e.g. --scope toolchain:rust"),
            ("toolchain", Some(v)) if !norm(v).is_empty() => Ok(format!("toolchain:{}", norm(v))),
            ("product", None) => one("product", &self.products, "add this repo to one first: mem scope join <product>"),
            ("product", Some(v)) if !norm(v).is_empty() => {
                let p = norm(v);
                if self.products.contains(&p) || self.extra.contains(&format!("product:{p}")) || self.repo.is_none() {
                    Ok(format!("product:{p}"))
                } else {
                    Err(format!(
                        "this repo isn't in product {p}, so a belief filed there wouldn't show here. \
                         Add it first: mem scope join {p}"
                    ))
                }
            }
            _ => Err(format!("`{raw}` isn't a scope. Use one of: {}  (bare = the active one, or type:value)", TAG_TYPES.join(", "))),
        }
    }
}

/// Narrowest first, deduped; `global` swallows the rest (it already shows everywhere). The first
/// tag becomes the belief's home `scope`, the rest go to `also_in`.
pub fn order_tags(mut tags: Vec<String>) -> Vec<String> {
    if tags.iter().any(|t| t == "global") {
        return vec!["global".into()];
    }
    let rank = |t: &str| match t.split(':').next() {
        Some("repo") => 0,
        Some("product") => 1,
        Some("toolchain") => 2,
        Some("machine") => 3,
        _ => 4,
    };
    tags.sort_by_key(|t| rank(t));
    let mut seen = HashSet::new();
    tags.retain(|t| seen.insert(t.clone()));
    tags
}

/// Parse a tag as written in `MEM_SCOPES` or a belief file.
pub fn parse_tag(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    if raw == "global" {
        return Ok(raw.into());
    }
    match raw.split_once(':') {
        Some(("repo", v)) if !v.is_empty() => Ok(raw.into()),
        Some((t @ ("machine" | "toolchain" | "product"), v)) if !norm(v).is_empty() => Ok(format!("{t}:{}", norm(v))),
        _ => Err(format!("`{raw}` isn't a scope tag")),
    }
}

// --- the scoped view: who is visible, what is contested -------------------------------------

/// How far a read reaches. `Soft` is for reads a person or agent looks at (recall, expand, ask):
/// other branches show, discounted. `Strict` is for maintenance passes that write edges
/// (consolidate, sweep, reduce, dream): they only see the active tags, so a stale spike is never
/// judged against canon in the background.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reach {
    Strict,
    Soft,
}

/// A defeat authored on another branch, held back from this frontier.
#[derive(Debug, Clone)]
pub struct Contest {
    pub branch: String,
    /// The belief that defeats it on that branch (the edge's subject).
    pub by: String,
    pub kind: EdgeKind,
}

pub struct View {
    pub graph: Graph,
    /// Content or edge belief id → the other branch it was written on (visible softly).
    pub off_branch: HashMap<String, String>,
    /// Canon-side belief id → the defeats held back from it.
    pub contests: HashMap<String, Vec<Contest>>,
}

/// The branch of an `repo:<id>@<branch>` scope, if it's a branch of `repo` other than `current`.
fn other_branch<'a>(scope: &'a str, repo: &str, current: Option<&str>) -> Option<&'a str> {
    let (r, b) = scope.split_once('@')?;
    (r.strip_prefix("repo:") == Some(repo) && Some(b) != current).then_some(b)
}

pub fn branches_soft() -> bool {
    std::env::var("MEM_RECALL_BRANCHES").map(|v| v.trim() != "strict").unwrap_or_else(|_| crate::load_settings().recall.branches != "strict")
}

/// The active tags, with a renamed repo under its current name: a checkout may still have the old one.
fn current_names(scopes: &[String]) -> Vec<String> {
    scopes.iter().map(|s| home_scope(s).into_owned()).collect()
}

/// `view`'s visibility rule as a filter for an indexed store: which of the scopes written in its
/// beliefs (`stored`) are active from `scopes`, and which are other branches seen softly.
pub fn stored_scope(stored: Vec<String>, scopes: &[String]) -> memory_store::Scope {
    let named = current_names(scopes);
    let repo = named.iter().filter_map(|s| s.strip_prefix("repo:")).find(|s| !s.contains('@'));
    let current = named.iter().filter_map(|s| s.strip_prefix("repo:")).find_map(|s| s.split_once('@')).map(|(_, b)| b);
    let soft_reach = branches_soft();
    let (mut home, mut soft) = (Vec::new(), Vec::new());
    for raw in stored {
        let at = crate::home_scope(&raw).into_owned();
        if named.contains(&at) {
            home.push(raw);
        } else if soft_reach && repo.is_some_and(|r| other_branch(&at, r, current).is_some()) {
            soft.push(raw);
        }
    }
    // `also_in` is matched as written, so a renamed repo is asked for by its old names too.
    let old = memory_store::renames().keys().filter(|o| named.contains(&home_scope(o).into_owned())).cloned().collect::<Vec<_>>();
    let tags = named.iter().cloned().chain(old).collect();
    memory_store::Scope { home, soft, tags, canon: repo.map(|r| format!("repo:{r}")) }
}

/// The beliefs visible from `scopes` (an active tag list), with other branches folded in softly.
pub fn view(g: &Graph, scopes: &[String], reach: Reach) -> View {
    let named = current_names(scopes);
    let active: HashSet<&str> = named.iter().map(String::as_str).collect();
    let repo = named.iter().filter_map(|s| s.strip_prefix("repo:")).find(|s| !s.contains('@'));
    let current = named.iter().filter_map(|s| s.strip_prefix("repo:")).find_map(|s| s.split_once('@')).map(|(_, b)| b);
    let soft = reach == Reach::Soft && repo.is_some() && branches_soft();

    let mut kept: Vec<Belief> = Vec::new();
    let mut off_branch: HashMap<String, String> = HashMap::new();
    for b in g.iter() {
        let home = belief_scope(b);
        if active.contains(home.as_ref()) || b.also_in.iter().any(|t| active.contains(home_scope(t).as_ref())) {
            kept.push(b.clone());
            continue;
        }
        if !soft {
            continue;
        }
        let repo = repo.unwrap();
        let Some(br) = other_branch(&home, repo, current) else { continue };
        if b.aspects.generality.as_deref() == Some("branch") {
            continue; // the author (or judge) said it only holds on its branch
        }
        // Promoted already: the canon copy stands in for it.
        if b.relation.is_none() && g.by_id(&content_id(&format!("promote|{}|repo:{repo}", b.id))).is_some() {
            continue;
        }
        off_branch.insert(b.id.clone(), br.to_string());
        kept.push(b.clone());
    }

    // Defeats stay home: an off-branch defeating edge only applies to beliefs from its own branch.
    let present: HashSet<&str> = kept.iter().map(|b| b.id.as_str()).collect();
    let mut contests: HashMap<String, Vec<Contest>> = HashMap::new();
    let mut drop: HashSet<String> = HashSet::new();
    for e in kept.iter().filter(|b| b.relation.is_some()) {
        let r = e.relation.as_ref().unwrap();
        if let Some(br) = off_branch.get(&e.id) {
            if !present.contains(r.subject.as_str()) || !present.contains(r.object.as_str()) {
                drop.insert(e.id.clone()); // an endpoint was promoted or isn't visible
                continue;
            }
            if r.kind.is_defeating() && off_branch.get(&r.object) != Some(br) {
                drop.insert(e.id.clone());
                contests.entry(r.object.clone()).or_default().push(Contest { branch: br.clone(), by: r.subject.clone(), kind: r.kind.clone() });
            }
        }
    }
    kept.retain(|b| !drop.contains(&b.id));
    for v in contests.values_mut() {
        v.sort_by(|a, b| a.branch.cmp(&b.branch).then(a.by.cmp(&b.by)));
    }
    View { graph: Graph::from_beliefs(kept), off_branch, contests }
}

// --- branch weight --------------------------------------------------------------------------

/// How much an off-branch belief counts, by its branch's merge status, and how to label it.
pub fn branch_weight(status: &BranchStatus) -> (f32, &'static str) {
    match status {
        BranchStatus::Merged { .. } => (1.0, "merged"),
        BranchStatus::Open => (0.85, "open"),
        BranchStatus::Closed => (0.6, "closed unmerged"),
        BranchStatus::Gone => (0.6, "gone unmerged"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> Context {
        Context {
            machine: Some("xps".into()),
            toolchains: vec!["rust".into()],
            products: vec!["swim".into()],
            repo: Some("admin".into()),
            branch: Some("feat/x".into()),
            extra: vec![],
        }
    }

    #[test]
    fn tags_run_broad_to_narrow() {
        assert_eq!(
            ctx().tags(),
            ["global", "machine:xps", "toolchain:rust", "product:swim", "repo:admin", "repo:admin@feat/x"]
        );
    }

    #[test]
    fn resolve_fills_bare_types_and_guards_the_repo_boundary() {
        let c = ctx();
        assert_eq!(c.resolve("product").unwrap(), "product:swim");
        assert_eq!(c.resolve("toolchain").unwrap(), "toolchain:rust");
        assert_eq!(c.resolve("machine").unwrap(), "machine:xps");
        assert_eq!(c.resolve("repo").unwrap(), "repo:admin@feat/x");
        assert_eq!(c.resolve("Toolchain:Zig").unwrap(), "toolchain:zig");
        assert!(c.resolve("repo:other").is_err());
        assert!(c.resolve("product:elsewhere").is_err());
        assert!(c.resolve("planet").is_err());
        let bare = Context { repo: None, branch: None, products: vec![], ..ctx() };
        assert!(bare.resolve("product").is_err());
        assert_eq!(bare.resolve("product:swim").unwrap(), "product:swim");
    }

    #[test]
    fn markers_name_toolchains() {
        let d = std::env::temp_dir().join(format!("ctx-markers-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("Cargo.toml"), "").unwrap();
        std::fs::write(d.join("package.json"), "{}").unwrap();
        assert_eq!(toolchains(&d), ["rust", "node"]);
        let _ = std::fs::remove_dir_all(&d);
    }
}
