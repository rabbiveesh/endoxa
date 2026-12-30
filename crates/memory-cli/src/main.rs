//! `mem` — the CLI surface for the belief-memory (replaces the MCP server).
//!
//! Runs in the repo per-invocation, so it sees LOCAL (unpushed) git state and derives the
//! active scope from it. Degrades gracefully outside a git repo (→ global scope only).
//!
//! Run `mem --help` or `mem <command> --help`; the grammar lives in `cli.rs`.
//!
//! Store: $MEMORY_DIR (default ~/.local/share/agentic-memory/beliefs).

mod analytics;
mod backlog;
mod cli;

use memory_consolidate::{novelty_pair_key, Consolidator, NoveltyDreamer, Orchestrator, ProbeRecord, Reducer, SweepVerdict, Sweeper};
use memory_core::{
    keyword, Aspects, content_id, cosine, iso_now, Belief, Cadence, Confidence, EdgeKind, Graph, Hint, LinkCtx,
    LinkProposal, Relation, StructuralConfidence,
};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;

mod context;
mod db;
mod gather;
mod hooks;
mod local_mcp;
mod plan;
mod prejudge;
mod promote;
mod clean;
mod export;
mod health;
mod client;
mod route;
mod serve;
mod settle;
mod worker;
mod worlds;

// --- settings (memory-cli ONLY; layered defaults < file < env via the `config` crate) ---

#[derive(Debug, Deserialize)]
#[serde(default)]
struct Settings {
    recall: RecallSettings,
    remember: RememberSettings,
    worker: worker::WorkerSettings,
    hooks: hooks::HookSettings,
    analytics: analytics::AnalyticsSettings,
}

#[derive(Debug, Deserialize)]
#[serde(default)]
struct RememberSettings {
    /// Judge each new belief before storing it: reject bundles of several claims, fill in the
    /// aspects the author didn't give. Env: `MEM_REMEMBER_PREJUDGE=false`.
    prejudge: bool,
    /// The prejudge model ref (provider seam). `PREJUDGE_MODEL` env overrides.
    prejudge_model: String,
}

impl Default for RememberSettings {
    fn default() -> Self {
        RememberSettings { prejudge: true, prejudge_model: "claude:sonnet".into() }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default)]
struct RecallSettings {
    /// L1 serendipity: push a cross-domain bridge line after recall hits.
    bridges: bool,
    /// The security context reads run in: public | team | private. Beliefs whose audience is
    /// above it are invisible (untagged = private). Env: `MEM_RECALL_AUDIENCE=team`.
    audience: String,
    /// Other branches of this repo: `soft` (visible, discounted by merge status, their defeats
    /// shown as contests) or `strict` (invisible until promoted). Env: `MEM_RECALL_BRANCHES`.
    branches: String,
    /// The score floor: when even the nearest belief's raw similarity (cosine) is under it,
    /// recall says "nothing on file" instead of padding the list with filler. Unset, it is the embedding
    /// model's own (`memory_embed::Tuning`): nomic's 0.62 was calibrated on 48 rated recalls, where a top
    /// under it was a miss 4 times in 5. 0 turns it off. Env: `MEM_RECALL_FLOOR`.
    floor: Option<f32>,
    /// At most this many hits from scopes not active here (another repo, a worktree id, or any
    /// repo when you're outside one), shown when they clear the floor and beat the best hit in
    /// scope. 0 turns it off. Env: `MEM_RECALL_ELSEWHERE`.
    elsewhere: usize,
    /// How much an exact-word (BM25) match counts next to embedding similarity: a hit scores
    /// cosine + keyword × (its BM25 / the best BM25 for the query). Unset, it is the embedding model's
    /// own: with nomic 0.15 was the best of 0.05–0.3 on 134 rated recalls (0.1–0.2 were all close). 0 is
    /// embeddings only. Env: `MEM_RECALL_KEYWORD`.
    keyword: Option<f32>,
}

impl Default for RecallSettings {
    fn default() -> Self {
        RecallSettings { bridges: true, audience: "private".into(), branches: "soft".into(), floor: None, elsewhere: 3, keyword: None }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            recall: RecallSettings::default(),
            remember: RememberSettings::default(),
            worker: worker::WorkerSettings::default(),
            hooks: hooks::HookSettings::default(),
            analytics: analytics::AnalyticsSettings::default(),
        }
    }
}

/// Layered load (precedence: defaults < file < env), done OFF-THE-SHELF by the `config` crate.
///  - file: `$XDG_CONFIG_HOME/agentic-memory/config.toml` (fallback `$HOME/.config/...`), optional.
///  - env: `MEM_RECALL_BRIDGES=false` (prefix MEM, `_` separator, parsed → bool). CAVEAT: the `_`
///    separator means only SINGLE-word keys are env-addressable (`MEM_WORKER_ENABLED` works;
///    `MEM_WORKER_MAX_TARGETS` parses as `worker.max.targets` and is silently ignored) — multi-word
///    worker knobs are config.toml-only; the worker kill switch is the separate `MEM_NO_BG=1`.
/// On ANY error we degrade to Settings::default().
fn load_settings() -> Settings {
    let cfg_path = if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        PathBuf::from(xdg).join("agentic-memory/config.toml")
    } else {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
        PathBuf::from(home).join(".config/agentic-memory/config.toml")
    };
    let built = config::Config::builder()
        .add_source(config::File::from(cfg_path).required(false))
        .add_source(
            config::Environment::with_prefix("MEM")
                .separator("_")
                .try_parsing(true),
        )
        .build();
    match built.and_then(|c| c.try_deserialize::<Settings>()) {
        Ok(s) => s,
        Err(_) => Settings::default(),
    }
}

fn main() {
    use cli::{Cli, Cmd};
    use clap::Parser;
    let cmd = Cli::parse().command;
    // A thin client of a hosted store (MEM_URL): the store, embeddings and judge live there.
    if let Some(base) = client::url() {
        if client::run(&base, &cmd) {
            return;
        }
    }
    match cmd {
        Cmd::Remember { claim, supersedes, both_hold, global, scopes, refs, body, aspects, no_prejudge } => {
            cmd_remember(claim.join(" "), supersedes, both_hold, global, scopes, refs, body, aspects, no_prejudge, false)
        }
        Cmd::Recall { query, limit, no_bridges } => cmd_recall(query.join(" "), limit, no_bridges),
        Cmd::Expand { reference } => cmd_expand(reference),
        Cmd::Ask { question, limit, world } => cmd_ask(question.join(" "), limit, world),
        Cmd::Forget { reference, reason } => cmd_forget(reference, reason),
        Cmd::Promote { branch, dry_run } => promote::cmd_promote(branch, dry_run),
        Cmd::Consolidate { limit, fg } => cmd_consolidate(limit, fg),
        Cmd::Sweep { limit, threshold, dry_run } => cmd_sweep(limit, threshold, dry_run),
        Cmd::Reduce { dry_run } => cmd_reduce(dry_run),
        Cmd::Dream { limit } => cmd_dream(limit),
        Cmd::Review { limit } => cmd_review(limit),
        Cmd::Link { subject, kind, object, rationale } => cmd_link(subject, kind, object, rationale),
        Cmd::Debt { query } => cmd_debt(query.join(" ")),
        Cmd::Onboard { repo, out, top, escalate, tier2, commit } => {
            cmd_onboard(repo, out, top, escalate, tier2, commit)
        }
        Cmd::World { action } => cmd_world(action),
        Cmd::Relive { time, all } => cmd_relive(time, all),
        Cmd::Worker { now } => worker::cmd_worker(now),
        Cmd::InternalWorker { cleanup: true, .. } => clean::cmd_clean(),
        Cmd::InternalWorker { limit, cli, promote: false, .. } => worker::run_worker(limit, cli),
        Cmd::InternalWorker { promote: true, .. } => worker::run_promote_only(),
        Cmd::Plan { action: None } => plan::cmd_list(),
        Cmd::Plan { action: Some(cli::PlanCmd::Hook) } | Cmd::Hook { action: None } => hooks::cmd_hook(),
        Cmd::Hook { action: Some(cli::HookCmd::Replay { transcripts, cap, quiet }) } => hooks::replay::cmd_replay(transcripts, cap, quiet),
        Cmd::Plan { action: Some(cli::PlanCmd::Resolve { reference, dead_end, confirmed, dropped, body }) } => {
            let outcome = match (dead_end, confirmed, dropped) {
                (Some(w), _, _) => plan::Outcome::DeadEnd(w),
                (_, Some(f), _) => plan::Outcome::Confirmed(f),
                (_, _, Some(w)) => plan::Outcome::Dropped(w),
                _ => unreachable!("clap requires one outcome"),
            };
            plan::cmd_resolve(reference, outcome, body)
        }
        Cmd::Scope { action: None } => promote::cmd_scope(),
        Cmd::Scope { action: Some(cli::ScopeCmd::Adopt { ids, dry_run }) } => promote::cmd_scope_adopt(ids, dry_run),
        Cmd::Scope { action: Some(cli::ScopeCmd::Rename { old, new }) } => context::cmd_rename(&old, &new),
        Cmd::Scope { action: Some(cli::ScopeCmd::Unrename { old }) } => context::cmd_unrename(&old),
        Cmd::Scope { action: Some(cli::ScopeCmd::Renames) } => context::cmd_renames(),
        Cmd::Scope { action: Some(cli::ScopeCmd::Join { product, repo }) } => context::cmd_join(&product, repo, true),
        Cmd::Scope { action: Some(cli::ScopeCmd::Leave { product, repo }) } => context::cmd_join(&product, repo, false),
        Cmd::Serve { host, port, open, world, store } => serve::cmd_serve(host, port, open, world, store),
        Cmd::Mcp => local_mcp::cmd_mcp(),
        Cmd::Rate { items, verdict, note } => analytics::cmd_rate(items, verdict, note),
        Cmd::Db { action } => db::cmd_db(action),
        Cmd::Embed => backlog::cmd_embed(),
        Cmd::Stats { by, since, repo } => analytics::cmd_stats(by, since, repo),
    }
}

// --- commands --------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn cmd_remember(
    claim: String,
    supersedes: Option<String>,
    both_hold: Vec<String>,
    global: bool,
    scope_flags: Vec<String>,
    refs: Vec<String>,
    body: String,
    flags: cli::AspectArgs,
    no_prejudge: bool,
    resolving: bool, // the save is what `mem plan resolve` made of a lead
) {
    if claim.trim().is_empty() {
        eprintln!("remember needs a claim");
        std::process::exit(2);
    }
    let aspects = match author_aspects(&flags) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    let mut ev = analytics::Event::start("remember");
    if resolving {
        ev.set("resolves", true);
    }
    let req = RememberReq {
        claim,
        supersedes,
        both_hold,
        global,
        scope_flags,
        refs,
        body,
        aspects,
        no_prejudge,
        keep_bundle: false,
        author: Author::cli(),
        link: None,
        ctx: None,
        at: None,
        must_judge: false,
        part: false,
    };
    match remember_core(req, &mut ev) {
        Ok(out) => {
            if let Some(n) = &out.note {
                eprintln!("{n}");
            }
            let note = if out.linked > 0 { format!(" — Linker drew {} edge(s)", out.linked) } else { String::new() };
            let shown = aspect_tags(&out.aspects, true);
            if out.again {
                println!("already on file: {} [{}] in scope={}{note}", out.id, out.slug, out.tags.join("+"));
                return;
            }
            println!(
                "remembered {} [{}] in scope={}{note}{}",
                out.id,
                out.slug,
                out.tags.join("+"),
                if shown.is_empty() { String::new() } else { format!("  {shown}") }
            );
        }
        Err(RememberErr::Usage(e)) => {
            eprintln!("{e}");
            ev.discard();
            std::process::exit(2);
        }
        Err(RememberErr::Bundle { claims, reason }) => {
            eprintln!("not stored: this packs {} separate claims. {reason}", claims.len().max(2));
            eprintln!("Store each one on its own (evidence and rationale go in {}):", route::say("--body", "`evidence`"));
            for c in &claims {
                eprintln!("{}", if route::local() { format!("  - {c}") } else { format!("  mem remember {}", shell_quote(c)) });
            }
            ev.finish(); // exit skips drops
            std::process::exit(3);
        }
        Err(RememberErr::Busy | RememberErr::Underway) => {
            eprintln!("busy: nothing was stored, try again");
            ev.finish();
            std::process::exit(1);
        }
        Err(RememberErr::Io(e) | RememberErr::Unjudged(e)) => {
            eprintln!("failed to write: {e}");
            ev.finish();
            std::process::exit(1);
        }
    }
}

/// Who wrote a belief, and through what. The CLI writes as `agent/cli`; the viewer (`mem serve`)
/// writes as a human, with the view it came from as the source.
#[derive(Debug, Clone)]
pub(crate) struct Author {
    /// agent | human
    pub kind: String,
    pub id: String,
    /// The source kind in provenance: cli | viewer
    pub source: String,
    /// The session field in provenance: the conversation it was written in, as far as the writer says
    /// (for the viewer: which view, e.g. `graph`).
    pub session: String,
    /// The program it was written with, by its own account.
    pub client: String,
    /// What this `mem` saw for itself, apart from anything the writer says (`Belief::received`).
    pub received: Vec<(String, String)>,
}

impl Author {
    pub(crate) fn cli() -> Author {
        let session = Some(analytics::session()).filter(|s| !s.is_empty()).unwrap_or_else(|| "mem".into());
        let mut received = vec![("via".to_string(), if route::local() { route::LOCAL } else { "cli" }.to_string())];
        received.extend(std::env::var("USER").ok().filter(|u| !u.is_empty()).map(|u| ("user".into(), u)));
        received.extend(context::machine().map(|m| ("machine".into(), m)));
        Author { kind: "agent".into(), id: "cli".into(), source: "cli".into(), session, client: String::new(), received }
    }
}

pub(crate) struct RememberReq {
    pub claim: String,
    pub supersedes: Option<String>,
    /// Memories marked as contradicting each other that both hold, as this one explains.
    pub both_hold: Vec<String>,
    pub global: bool,
    pub scope_flags: Vec<String>,
    pub refs: Vec<String>,
    pub body: String,
    pub aspects: Aspects,
    pub no_prejudge: bool,
    /// Store it even if the prejudge calls it a bundle (a human overruling the one-claim check).
    pub keep_bundle: bool,
    pub author: Author,
    /// A durable edge from the new belief to an existing one, authored by `author`.
    pub link: Option<(EdgeKind, String)>,
    /// Where the write comes from, when that isn't this process (a thin client talking to a
    /// hosted `mem serve`); None = detect it here.
    pub ctx: Option<context::Context>,
    /// When it was said (a `txn_time`), if that isn't now. The memory's id comes from its claim and
    /// this, so saving twice with the same moment makes one memory.
    pub at: Option<String>,
    /// Without a verdict from the judge, don't store it (`Unjudged`). Otherwise it goes in unchecked.
    pub must_judge: bool,
    /// One claim of a save that packed several, filed for its author. The same claim on file, whatever stands
    /// under it, means the author came back with it after all.
    pub part: bool,
}

#[derive(Debug)]
pub(crate) enum RememberErr {
    /// Too many calls at once (servers only). Nothing was stored.
    Busy,
    /// An earlier call is saving this very memory and isn't done.
    Underway,
    Usage(String),
    /// The judge gave no answer, and the caller would rather wait for one.
    Unjudged(String),
    Bundle { claims: Vec<String>, reason: String },
    Io(String),
}

#[derive(Debug)]
pub(crate) struct RememberOut {
    pub id: String,
    pub slug: String,
    pub tags: Vec<String>,
    pub linked: usize,
    pub aspects: Aspects,
    /// This very memory was already on file, and nothing new was stored.
    pub again: bool,
    /// accepted | kept | unavailable | off
    pub prejudge: &'static str,
    pub note: Option<String>,
}

/// The tags the author named, resolved here.
fn author_tags(req: &RememberReq, ctx: &context::Context) -> Result<Vec<String>, RememberErr> {
    let mut tags: Vec<String> = Vec::new();
    if req.global {
        tags.push("global".into());
    }
    for raw in &req.scope_flags {
        tags.push(ctx.resolve(raw).map_err(|e| RememberErr::Usage(format!("--scope {raw}: {e}")))?);
    }
    Ok(tags)
}

/// Would `remember_core` refuse this for where it says it holds?
pub(crate) fn check_place(req: &RememberReq) -> Result<(), RememberErr> {
    author_tags(req, req.ctx.as_ref().unwrap_or(&context::Context::detect())).map(|_| ())
}

/// The write path shared by `mem remember` and the viewer: scope resolution, the prejudge,
/// the belief file, the Linker, an optional author edge, and the background kick.
pub(crate) fn remember_core(req: RememberReq, ev: &mut analytics::Event) -> Result<RememberOut, RememberErr> {
    // WHERE IT HOLDS: the author's --scope/--global tags, else the prejudge's pick, else here.
    let ctx = req.ctx.clone().unwrap_or_else(context::Context::detect);
    let mut tags = author_tags(&req, &ctx)?;
    let RememberReq { claim, supersedes, both_hold, refs, body, mut aspects, no_prejudge, keep_bundle, author, link, at, must_judge, part, .. } = req;
    let claim = memory_core::one_line(&claim);
    if claim.is_empty() {
        return Err(RememberErr::Usage("remember needs a claim".into()));
    }
    let dir = store_dir();
    // The edge target must exist before anything is written.
    let link = match link {
        Some((kind, r)) => {
            if matches!(kind, EdgeKind::DerivedFrom) {
                return Err(RememberErr::Usage("derived_from is inline self-provenance — not authorable as an edge".into()));
            }
            let g = memory_store::open(&dir).around(&[&r]).map_err(RememberErr::Io)?;
            match g.resolve_ref(&r) {
                Some(id) => Some((kind, id)),
                None => return Err(RememberErr::Usage(shared_name(&g, &r, "link").unwrap_or_else(|| format!("no belief '{r}' to link to")))),
            }
        }
        None => None,
    };
    // A name that several memories share doesn't say which one to replace. A save already accepted by a
    // server is past refusing: it is filed, and says that it replaced nothing.
    let unclear = supersedes.as_deref().and_then(|r| unclear_target(&dir, r, &ctx, &tags));
    if let Some(why) = unclear.as_ref().filter(|_| at.is_none()) {
        return Err(RememberErr::Usage(format!("Nothing was saved. {why}")));
    }
    let unclear = unclear.map(|why| format!("Nothing was replaced. {why}"));
    // The same for two memories that are said to agree after all.
    let clash = if both_hold.is_empty() { Ok(settle::Clash::default()) } else { settle::clashes(&dir, &both_hold, &[ctx.tags(), tags.clone()].concat()) };
    if let (Err(why), true) = (&clash, at.is_none()) {
        return Err(RememberErr::Usage(format!("Nothing was saved. {why}")));
    }
    let (clash, unsettled) = match clash {
        Ok(c) => (c, None),
        Err(why) => (settle::Clash::default(), Some(format!("No contradiction was settled. {why}"))),
    };
    let unclear = match (unclear, unsettled) {
        (Some(a), Some(b)) => Some(format!("{a}\n{b}")),
        (a, b) => a.or(b),
    };
    let author_scoped = !tags.is_empty();
    let here = ctx.write_home();
    ev.set("supersedes", supersedes.is_some());
    ev.set("author", author.kind.clone());
    ev.set("source", author.source.clone());

    // The same memory again, most likely a retry by a caller that didn't hear back: the one on file
    // answers for it. Two at once wait for each other, so the second finds the first.
    let hints: Vec<Hint> = supersedes
        .iter()
        .map(|r| Hint { kind: EdgeKind::Supersedes, target_ref: r.clone() })
        .collect();
    let same = format!("{here}|{}|{claim}|{body}", tags.join("+"));
    let Some(_alone) = backlog::alone(same, backlog::PATIENCE) else { return Err(RememberErr::Underway) };
    let resumed = at.is_some();
    let txn = at.unwrap_or_else(iso_now);
    let id = content_id(&format!("{claim}|{txn}"));
    // A resumed save that finds its own id was cut off before it was finished: go through with it.
    if let Some((id, slug, tags)) = on_file(&dir, &claim, if part { "" } else { &body }, &tags, &ctx.tags(), aspects.audience.as_deref() == Some("private"))?.filter(|(had, ..)| !resumed || *had != id) {
        ev.set("again", true);
        ev.set("id", id.clone());
        let (mut linked, mut kept) = if hints.is_empty() { (0, Vec::new()) } else { consolidate(&dir, &id, &tags[0], ctx.tags(), &hints, ev) };
        linked += settled(&dir, &id, &clash, &tags[0], &mut kept, ev);
        ev.set("linked", linked);
        return Ok(RememberOut { id, slug, tags, linked, aspects, again: true, prejudge: "off", note: with_kept(unclear, kept, ev) });
    }

    // PREJUDGE: one claim per belief, aspects filled before the belief exists (cheap to get right
    // now, append-only forever after). A bundle is rejected with the split ready to run; an
    // unreachable judge never blocks a write.
    let chosen = aspects.audience.is_some();
    let settings = load_settings().remember;
    let mut prejudge_state = "off";
    let mut note = unclear;
    if settings.prejudge && !no_prejudge {
        let model = std::env::var("PREJUDGE_MODEL").unwrap_or(settings.prejudge_model);
        let Some(_judging) = backlog::JUDGE.enter(backlog::PATIENCE) else { return Err(RememberErr::Busy) };
        let choices = if author_scoped { Vec::new() } else { ctx.choices() };
        match prejudge::judge(&model, &claim, &body, &here, &aspects, &choices) {
            Ok(v) if !v.single_claim && !keep_bundle => {
                ev.set("prejudge", "rejected");
                ev.set("claims", v.claims.len());
                return Err(RememberErr::Bundle { claims: v.claims, reason: v.reason });
            }
            Ok(v) => {
                if !author_scoped {
                    tags = v.scopes.iter().map(|t| if t == "repo" { here.clone() } else { t.clone() }).collect();
                }
                prejudge_state = if v.single_claim { "accepted" } else { "kept" };
                ev.set("prejudge", prejudge_state);
                let by_author = !aspects.is_empty();
                aspects.fill_from(&v.aspects);
                aspects.tagged_by = Some(if by_author { format!("author+judge:{model}") } else { format!("judge:{model}") });
            }
            Err(e) if must_judge => {
                ev.set("prejudge", "unavailable");
                return Err(RememberErr::Unjudged(e));
            }
            Err(e) => {
                prejudge_state = "unavailable";
                ev.set("prejudge", "unavailable");
                let unjudged = format!("note: prejudge unavailable ({}); stored without the one-claim check", truncate(&e, 120));
                note = Some(note.map_or(unjudged.clone(), |n: String| format!("{unjudged}\n{n}")));
            }
        }
    }
    if aspects.tagged_by.is_none() && !aspects.is_empty() {
        aspects.tagged_by = Some("author".into());
    }

    if tags.is_empty() {
        tags.push(here.clone());
    }
    let tags = context::order_tags(tags);
    let scope = tags[0].clone();
    let also_in = &tags[1..];

    // "The user prefers …" is true of whoever said it, and in a team's store that isn't everyone who reads it.
    if memory_store::team() && !chosen && aspects.kind.as_deref() == Some("preference") && scope == "global" {
        aspects.audience = Some("private".into());
    }
    if aspects.temporality.as_deref() == Some("snapshot") && aspects.as_of.is_none() {
        aspects.as_of = Some(txn[..10].to_string()); // a snapshot is "as of now" unless told otherwise
    }
    let slug = slugify(&claim);
    let mut md = belief_md(&id, &slug, &scope, &claim, &refs, &body, &txn, &aspects, &author);
    if !also_in.is_empty() {
        md = md.replacen(&format!("scope: {scope}\n"), &format!("scope: {scope}\nalso_in: [{}]\n", memory_core::one_line(&also_in.join(", "))), 1);
    }
    // Finding what it replaces takes the store in memory; without that, saving is writing one file.
    let turn = if hints.is_empty() && backlog::on() { None } else { Some(backlog::turn().ok_or(RememberErr::Busy)?) };
    ev.set("waited", turn.as_ref().map_or(0, |t| t.waited.as_millis() as u64));
    // Two notes that say nearly the same go stale one at a time, so the author hears of the other now.
    // Whoever named one to replace or link has seen what is there.
    if hints.is_empty() && link.is_none() && both_hold.is_empty() {
        let near = near_copies(&dir, &id, &claim, &[ctx.tags(), tags.clone()].concat(), turn.is_some());
        if let Some(near) = &near {
            ev.set("alike", near.iter().map(|n| n.0.clone()).collect::<Vec<_>>());
        }
        let near = near.unwrap_or_default();
        if !near.is_empty() {
            let list: String = near.iter().map(|(_, name, c)| format!("\n  [{name}] {}", truncate(c, 300))).collect();
            let told = format!("Very like what is already on file:{list}\nAll are kept. If yours takes the place of one, save it again, word for word, with `supersedes` naming that one.");
            note = Some(note.map_or(told.clone(), |n| format!("{n}\n{told}")));
        }
    }
    memory_store::open(&dir).put(&id, &md).map_err(RememberErr::Io)?;

    let (mut linked, mut kept) = consolidate(&dir, &id, &scope, ctx.tags(), &hints, ev);
    linked += settled(&dir, &id, &clash, &scope, &mut kept, ev);
    let note = with_kept(note, kept, ev);
    if let Some((kind, object)) = link {
        ev.set("edge", kind.as_str().to_string());
        let p = LinkProposal {
            kind,
            subject: id.clone(),
            object,
            confidence: Confidence::Strong,
            rationale: format!("authored with the belief by {}:{}", author.kind, author.id),
            linker: format!("{}:{}", author.kind, author.id), // durable: not a regenerable machine edge
        };
        linked += Consolidator::commit(&dir, std::slice::from_ref(&p), &scope);
    }
    ev.set("id", id.clone());
    ev.set("linked", linked);
    if let Some(k) = &aspects.kind {
        ev.set("kind", k.clone());
    }
    ev.set("scope", tags.join("+"));
    // Lazy background work: writes are the intent signal. Count this one; if the sleep-stage
    // threshold trips, kick a detached `mem __worker` (never blocks or breaks the foreground).
    worker::note_writes_and_kick(&dir, 1);
    worker::maybe_kick_promote(&dir);
    Ok(RememberOut { id, slug, tags, linked, aspects, again: false, prejudge: prejudge_state, note })
}

/// Tell the author of the decisions of the user's that its save didn't overrule, and log them.
fn with_kept(note: Option<String>, mut kept: Vec<String>, ev: &mut analytics::Event) -> Option<String> {
    kept.dedup();
    if !kept.is_empty() {
        ev.set("kept", kept.len());
    }
    match (note, settle::kept(&kept)) {
        (Some(a), Some(b)) => Some(format!("{a}\n{b}")),
        (a, b) => a.or(b),
    }
}

/// Take back the contradictions a save settles, and log it. One with a decision of the user's stays, unless
/// the save is the user's word too: `kept` gets its name.
fn settled(dir: &std::path::Path, id: &str, clash: &settle::Clash, scope: &str, kept: &mut Vec<String>, ev: &mut analytics::Event) -> usize {
    if clash.edges.is_empty() {
        return 0;
    }
    if !clash.theirs.is_empty() && !memory_store::open(dir).around(&[id]).is_ok_and(|g| g.by_id(id).is_some_and(Belief::from_user)) {
        kept.extend(clash.theirs.iter().cloned());
        return 0;
    }
    let n = settle::take_back(dir, id, &clash.edges, scope);
    ev.set("both_hold", n);
    n
}

/// When different memories share the name `r`: a message listing them by id. `on` is what was to be
/// done with it (replace|expand|forget|link|resolve|settle), for the event log.
pub(crate) fn shared_name(g: &Graph, r: &str, on: &'static str) -> Option<String> {
    const MOST: usize = 20;
    let memory_core::Named::Several(all) = g.named(r) else { return None };
    let mut ev = analytics::Event::start("shared_name");
    ev.set("on", on);
    ev.set("sharing", all.len());
    let defeated = g.defeated();
    let mut out = format!("{} memories share the name '{r}'. Use the id of the one you mean:", all.len());
    for b in all.iter().take(MOST) {
        let gone = if defeated.contains(&b.id) { "  (no longer holds)" } else { "" };
        out.push_str(&format!("\n  [{}] {}{gone}", b.id, truncate(&b.claim, 200)));
    }
    if all.len() > MOST {
        out.push_str(&format!("\n  … and {} older ones", all.len() - MOST));
    }
    Some(out)
}

/// Why `r` can't be replaced from here: its name is shared. A store that can't be read has no objection.
pub(crate) fn unclear_target(dir: &std::path::Path, r: &str, ctx: &context::Context, tags: &[String]) -> Option<String> {
    let g = memory_store::open(dir).around(&[r]).ok()?;
    shared_name(&scoped_graph(&g, &[&ctx.tags(), tags].concat()), r, "replace")
}

/// Two claims with this share of their words in common say nearly the same thing. In the sample corpora
/// 13 of 337 memories have such a neighbour, and those read are restatements or corrections of it.
const ALIKE: f32 = 0.55;

/// The current memories visible from `scopes` that say nearly what `claim` does, closest first:
/// (id, name, claim). By words, because a new memory has no vector yet. None when it didn't look: with the
/// database overloaded or no turn free a save goes ahead unwarned, and the daily clean-up compares them anyway.
fn near_copies(dir: &std::path::Path, id: &str, claim: &str, scopes: &[String], in_turn: bool) -> Option<Vec<(String, String, String)>> {
    if backlog::strained() {
        return None;
    }
    let turn = if in_turn { None } else { backlog::turn() };
    if !in_turn && turn.is_none() {
        return None;
    }
    let store = memory_store::open(dir);
    let scope = if store.indexed() { store.scopes().map(|s| context::stored_scope(s, scopes)) } else { Ok(Default::default()) };
    let g = match scope.and_then(|s| store.alike(&s, claim, ALIKE, 10)) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("(couldn't look for near copies: {e})");
            return None;
        }
    };
    let sg = scoped_graph(&g, scopes);
    let defeated = sg.defeated();
    let mut near: Vec<(f32, &Belief)> =
        sg.current_content(&defeated).into_iter().filter(|b| b.id != id).map(|b| (keyword::overlap(claim, &b.claim), b)).filter(|n| n.0 >= ALIKE).collect();
    near.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.id.cmp(&b.1.id)));
    let mut said = std::collections::HashSet::new();
    Some(near.into_iter().filter(|n| said.insert(&n.1.claim)).take(3).map(|(_, b)| (b.id.clone(), sg.name(b).to_string(), b.claim.clone())).collect())
}

/// `b` and every current copy of it visible from `scopes`: memories with the very same claim, such as a
/// promoted one and its branch original. What becomes of one becomes of all, or the others would go on
/// saying it: (id, home scope).
fn copies(dir: &std::path::Path, b: &Belief, scopes: &[String]) -> Vec<(String, String)> {
    let mut all = vec![(b.id.clone(), belief_scope(b).into_owned())];
    if b.relation.is_none() {
        if let Ok(g) = memory_store::open(dir).claimed(&b.claim) {
            let sg = scoped_graph(&g, scopes);
            let defeated = sg.defeated();
            all.extend(sg.current_content(&defeated).into_iter().filter(|c| c.claim == b.claim && c.id != b.id).map(|c| (c.id.clone(), belief_scope(c).into_owned())));
        }
    }
    all
}

/// Whether what a save says it replaces or settles is unclear, before it is accepted.
pub(crate) fn check_target(req: &RememberReq) -> Option<String> {
    let ctx = req.ctx.clone().unwrap_or_else(context::Context::detect);
    let unclear = req.supersedes.as_deref().and_then(|r| unclear_target(&store_dir(), r, &ctx, &author_tags(req, &ctx).ok()?));
    unclear.or_else(|| settle::check(req))
}

/// The current memory that already says exactly this, here: (id, slug, tags). `tags` are the ones the
/// author named (it must hold in all of them), `active` where the write comes from.
#[allow(clippy::type_complexity)]
fn on_file(dir: &std::path::Path, claim: &str, body: &str, tags: &[String], active: &[String], private: bool) -> Result<Option<(String, String, Vec<String>)>, RememberErr> {
    let claim = claim.replace('\n', " ");
    let _turn = backlog::turn().ok_or(RememberErr::Busy)?;
    let Ok(g) = memory_store::open(dir).claimed(claim.trim()) else { return Ok(None) };
    let same = |b: &&Belief| (!memory_store::team() || (b.aspects.audience() == "private") == private) && b.claim == claim.trim() && (body.trim().is_empty() || b.body.trim() == body.trim());
    if !g.content().any(|b| same(&b)) {
        return Ok(None);
    }
    let sg = strict_graph(&g, &[active, tags].concat());
    let defeated = sg.defeated();
    let held = |b: &Belief| std::iter::once(belief_scope(b).into_owned()).chain(b.also_in.iter().cloned()).collect::<Vec<_>>();
    let found = sg.content().filter(same).find(|b| !defeated.contains(&b.id) && tags.iter().all(|t| held(b).contains(&home_scope(t).into_owned())));
    Ok(found.map(|b| (b.id.clone(), b.slug.clone(), held(b))))
}

/// How a memory is added, where a recall found none.
const KEEP_IT: &str = "mem remember \"<claim>\"";

fn cmd_recall(query: String, limit: usize, no_bridges: bool) {
    let query = query.trim().to_string();
    if query.is_empty() {
        eprintln!("recall needs a query");
        std::process::exit(2);
    }
    let mut ev = analytics::Event::start("recall");
    ev.text("query", &query);
    ev.set("words", query.split_whitespace().count());
    ev.set("hits", Vec::<String>::new());

    let dir = store_dir();
    worker::surface_last_run(&dir); // one-line "what the background did", at most once per run
    hooks::end::surface_loose_ends(); // what the last session on this branch left open
    worker::maybe_kick_promote(&dir); // merged branches → canon, in the background
    let scopes = active_scopes();
    let RecallOut { g, sg, defeated, off_branch, contests, branch_info, absorbed, hits, mode, lexical, dropped, elsewhere, floor, floored, best_below, keyword, lifted, top_cosine, no_vector, spent } =
        match recall_core(&dir, scopes.clone(), &query, limit, None) {
            Ok(r) => r,
            Err(RecallMiss::NoStore | RecallMiss::Busy) => {
                println!("No memories yet. Add one:  {}", route::say("mem remember \"<a thing you learned>\"", "`remember`"));
                return;
            }
            Err(RecallMiss::NoScope) => {
                println!(
                    "Nothing in scope ({}). Add one:  {}   (or onboard a repo:  mem onboard <repo>)",
                    scopes.join(", "),
                    route::say(KEEP_IT, "`remember`")
                );
                return;
            }
            Err(RecallMiss::NoHits { dropped, lexical }) => {
                ev.set("mode", if lexical { "lexical" } else { "semantic" });
                ev.set("dropped", dropped);
                if dropped > 0 {
                    println!("Nothing CURRENT for \"{query}\" — but {dropped} matching belief(s) here were superseded/retracted (the answer changed over time).");
                } else {
                    println!("Nothing recalled for \"{query}\". Try fewer/broader words, or add it:  {}", route::say(KEEP_IT, "`remember`"));
                }
                return;
            }
        };
    ev.set("folded", hits.iter().filter_map(|h| absorbed.get(&h.0)).sum::<usize>());
    ev.set("mode", if lexical { "lexical" } else { "semantic" });
    ev.set("dropped", dropped);
    note_embedder(&mut ev, no_vector, spent);
    note_floor(&mut ev, floor, floored, best_below, &hits, &elsewhere);
    note_keyword(&mut ev, keyword, &lifted);
    let adj = sg.adjacency(&defeated);
    let conf = StructuralConfidence::build(&sg, &defeated);
    if let Some(top) = top_cosine {
        ev.set("top", (top as f64 * 1000.0).round() / 1000.0);
    }
    if hits.is_empty() {
        let near = best_below.map(|b| format!(" (the nearest scored {b:.2}, under the {floor:.2} floor)")).unwrap_or_default();
        println!("Nothing on file here for \"{query}\"{near}. If you work it out, keep it:  {}", route::say(KEEP_IT, "`remember`"));
    } else {
        println!(
            "Recalled {} current belief(s) [{mode}; {dropped} superseded/refuted dropped]:\n",
            hits.len()
        );
    }
    // Affordances: annotate each hit with its current edge-counts so the robot KNOWS what's
    // expandable (and can probe with `mem expand`) — we don't walk the graph for it here.
    let slug_of = |id: &str| sg.by_id(id).map(|b| sg.name(b).to_string());
    let mut any_expandable = false;
    let mut any_contest = false;
    let mut n_contested = 0;
    let theirs = settle::users_to_settle(&sg, &defeated, hits.iter().map(|h| h.0.as_str()));
    let mut n_theirs = 0;
    for (id, slug, claim, score) in &hits {
        let raw = adj.get(id).map(|v| v.as_slice()).unwrap_or(&[]);
        let edges = collapse(id, raw);
        let (aff, _) = affordance_str(&edges);
        let contested = !sg.disputes(id, &defeated).is_empty();
        if !aff.is_empty() {
            any_expandable = true;
        }
        let tag = if aff.is_empty() { String::new() } else { format!("   ({aff} → {})", route::say("mem expand", "`expand`")) };
        // Name what it conflicts with (the other endpoint of the attacks edge), falling back to a
        // bare flag if we somehow can't resolve a slug. Carry the Dubois–Prade ⟨necessity,possibility⟩
        // band (V1 affordance, carry-don't-drive): a contested CURRENT belief keeps its necessity but
        // shows a depressed possibility — the honest "still current, but under live attack" signal.
        n_contested += usize::from(contested);
        let for_user = settle::is_users(&theirs, &serde_json::json!(id));
        n_theirs += usize::from(for_user);
        let warn = if for_user { "  ⚠ ASK THE USER AFTERWARDS" } else { "" }.to_string() + &if contested {
            let named = contest_str(id, &edges, &slug_of);
            let band = sg
                .by_id(id)
                .map(|b| {
                    let (poss, nec) = conf.possibility_necessity(b);
                    format!(" [nec {nec:.2}·poss {poss:.2}]")
                })
                .unwrap_or_default();
            if named.is_empty() {
                format!("  ⚠ contested{band}")
            } else {
                format!("  ⚠ {named}{band}")
            }
        } else {
            String::new()
        };
        // Duplicate-fold tag: how many members this representative absorbed (surfacing-stage only).
        let dup = match absorbed.get(id) {
            Some(n) if *n > 0 => format!("  ⊕{n} dup"),
            _ => String::new(),
        };
        let aspects = sg.by_id(id).map(|b| aspect_tags(&b.aspects, false)).unwrap_or_default();
        let aspects = if aspects.is_empty() { String::new() } else { format!("  {aspects}") };
        // Where it comes from, when that isn't here: another branch, or a shared tag.
        let whence = match off_branch.get(id.as_str()) {
            Some(br) => match branch_info.get(br) {
                Some((_, label)) => format!("  ⎇ {br} ({label})"),
                None => format!("  ⎇ {br}"),
            },
            None => sg.by_id(id).and_then(|b| via_tag(b, &scopes)).map(|t| format!("  ⌖ {t}")).unwrap_or_default(),
        };
        let held = contests.get(id.as_str()).map(|cs| {
            any_contest = true;
            let named: Vec<String> = cs
                .iter()
                .map(|c| {
                    let by = sg.by_id(&c.by).or_else(|| g.by_id(&c.by)).map(|b| sg.name(b).to_string()).unwrap_or_else(|| c.by.clone());
                    let verb = if c.kind == EdgeKind::Retracts { "retracted" } else { "superseded" };
                    format!("{verb} on {} by [{by}]", c.branch)
                })
                .collect();
            format!("  ⚑ {}", named.join("; "))
        }).unwrap_or_default();
        match score {
            Some(s) => println!("• ({s:.2}) [{slug}] {claim}{aspects}{whence}{tag}{dup}{warn}{held}"),
            None => println!("• [{slug}] {claim}{aspects}{whence}{tag}{dup}{warn}{held}"),
        }
    }
    if !elsewhere.is_empty() {
        println!("\nFrom scopes not active here (closer than anything in scope):");
        for (id, slug, claim, score) in &elsewhere {
            let home = g.by_id(id).map(|b| belief_scope(b).into_owned()).unwrap_or_default();
            println!("• ({:.2}) [{slug}] {claim}  ⌖ {home}", score.unwrap_or(0.0));
        }
    }
    if any_expandable {
        println!("\ndrill into linked context: {}", route::say("mem expand <slug>", "`expand` with the [name]"));
    }
    if any_contest {
        println!("⚑ = changed on another branch; it still holds here until that branch merges (or `mem forget` it here).");
    }

    // SERENDIPITY L1 (surfacing-stage, deterministic — no LLM, no resolver touch). Push at most
    // ONE cross-domain bridge, anchored to a top hit, reading the insight `mem dream` already
    // authored into the novelty ledger. Walk the top-3 hits in rank order; for the first anchor
    // with a current `analogous` edge to a still-current belief that HAS a ledger insight, print
    // the MOST surprising (lowest sim) such bridge. Gated by config + the per-call --no-bridges.
    let show_bridge = load_settings().recall.bridges && !no_bridges;
    if show_bridge {
        let insights = load_bridge_insights(&dir);
        if !insights.is_empty() {
            'anchors: for (anchor_id, anchor_slug, _claim, _score) in hits.iter().take(3) {
                let raw = adj.get(anchor_id).map(|v| v.as_slice()).unwrap_or(&[]);
                let mut best: Option<(&str, &str, f32)> = None; // (other_slug, insight, sim)
                for r in raw {
                    if r.kind != EdgeKind::Other("analogous".into()) {
                        continue;
                    }
                    let other = if &r.subject == anchor_id { &r.object } else { &r.subject };
                    if other == anchor_id {
                        continue;
                    }
                    let Some(other_b) = sg.by_id(other).filter(|b| b.relation.is_none()) else {
                        continue; // other endpoint must be a still-current content belief
                    };
                    let key = novelty_pair_key(anchor_id, other);
                    let Some((insight, sim)) = insights.get(&key) else { continue };
                    if best.map(|(_, _, s)| *sim < s).unwrap_or(true) {
                        best = Some((other_b.slug.as_str(), insight.as_str(), *sim));
                    }
                }
                if let Some((other_slug, insight, _sim)) = best {
                    println!("\n↯ bridge: [{anchor_slug}] ↔ [{other_slug}] — {insight}");
                    break 'anchors; // exactly ONE bridge total
                }
            }
        }
    }

    // FRONTIER-REVIEW NUDGE (surfacing-stage): if the cheap judge left candidate justifications the
    // tool can't safely adjudicate, tell the consuming agent — it's the MAXIMUM judge (see `mem review`).
    let n_review = depends_on_candidates(&sg, &defeated).len();
    if n_review > 0 {
        println!("\n⚑ {n_review} edge(s) may be justifications (depends_on) — run `mem review` to adjudicate.");
    }
    ev.set("contested", n_contested);
    if n_contested > n_theirs {
        println!("{}", settle::contested(route::local()));
    }
    ev.set("ask_user", theirs.len());
    if let Some(say) = settle::ask_user(&theirs, route::local()) {
        println!("{say}");
    }
    // Printed order: in-scope hits, then the ones from elsewhere. Ratings label by that rank.
    let ids: Vec<String> = hits.iter().chain(elsewhere.iter()).map(|h| h.0.clone()).collect();
    let rate_line = analytics::note_recall(&mut ev, &query, &ids);
    serve::remember_recent(&dir, &ev.get_str("recall").unwrap_or_default(), &query, &ids, "cli");
    if let Some(line) = rate_line {
        println!("{line}");
    }
}

/// The keyword share in force: as configured, else the embedding model's own.
fn keyword_share() -> f32 {
    load_settings().recall.keyword.unwrap_or_else(|| memory_embed::Embedder::from_env().tuning().keyword).max(0.0)
}

/// Which model placed the query, or why none did, and where the time went: `vector_ms` waiting for
/// the model, `store_ms` reading the store. Zero on files, where the two aren't told apart.
pub(crate) fn note_embedder(ev: &mut analytics::Event, no_vector: Option<&'static str>, spent: [u64; 3]) {
    if spent[1] > 0 {
        ev.set("vector_ms", spent[0]);
        ev.set("store_ms", spent[1]);
        if spent[2] > 0 {
            ev.set("by_index", spent[2]);
        }
    }
    ev.set("embedder", memory_embed::Embedder::from_env().model());
    if let Some(why) = no_vector {
        ev.set("no_vector", why);
    }
}

/// Log what the floor and the elsewhere pass did (ids and numbers only).
pub(crate) fn note_floor(ev: &mut analytics::Event, floor: f32, floored: usize, best_below: Option<f32>, hits: &[Hit], elsewhere: &[Hit]) {
    let r3 = |x: f32| (x as f64 * 1000.0).round() / 1000.0;
    ev.set("floor", r3(floor));
    ev.set("floored", floored);
    if let Some(b) = best_below {
        ev.set("below", r3(b));
        // What stayed under the floor for holding every word asked for.
        ev.set("worded", hits.iter().map(|h| h.0.clone()).collect::<Vec<_>>());
    }
    ev.set("elsewhere", elsewhere.iter().map(|h| h.0.clone()).collect::<Vec<_>>());
}

/// The keyword share a recall ran with, and the shown hits it brought in.
pub(crate) fn note_keyword(ev: &mut analytics::Event, keyword: f32, lifted: &[String]) {
    ev.set("keyword", (keyword as f64 * 1000.0).round() / 1000.0);
    ev.set("lifted", lifted.to_vec());
}

/// What a recall found, before it's printed (CLI) or serialized (viewer).
pub(crate) struct RecallOut {
    pub g: Graph,
    pub sg: Graph,
    pub defeated: std::collections::HashSet<String>,
    pub off_branch: HashMap<String, String>,
    pub contests: HashMap<String, Vec<context::Contest>>,
    pub branch_info: HashMap<String, (f32, &'static str)>,
    pub absorbed: HashMap<String, usize>,
    pub hits: Vec<Hit>,
    pub mode: String,
    pub lexical: bool,
    pub dropped: usize,
    /// Hits from scopes not active here that clear the floor and beat the best in-scope hit.
    pub elsewhere: Vec<Hit>,
    /// The keyword share in force (0 = off or lexical) and the shown hits that embeddings alone
    /// would have left out of the list.
    pub keyword: f32,
    pub lifted: Vec<String>,
    /// The first hit's plain cosine (logged as `top`; the hit's own score now carries the keyword
    /// share too). None when lexical or the list is empty.
    pub top_cosine: Option<f32>,
    /// Why the query has no vector, when it was matched on words alone.
    pub no_vector: Option<&'static str>,
    /// Milliseconds spent on the query's vector and on reading an indexed store, and how many of its searches went
    /// through the vector index.
    pub spent: [u64; 3],
    /// The floor in force (0 = off); when the whole list fell under it, how many hits that was
    /// and the best raw score among them.
    pub floor: f32,
    pub floored: usize,
    /// The best cosine when it was under the floor. With hits, those were kept for holding every word asked for.
    pub best_below: Option<f32>,
}

pub(crate) enum RecallMiss {
    /// Too many calls at once (servers only).
    Busy,
    NoStore,
    NoScope,
    NoHits { dropped: usize, lexical: bool },
}

/// The ranking half of recall, shared by `mem recall` and the viewer: scope + audience view,
/// frontier, semantic (or lexical) rank, confidence boost, branch weight, duplicate fold.
/// `clearance` overrides the configured audience, but only downward.
pub(crate) fn recall_core(dir: &std::path::Path, scopes: Vec<String>, query: &str, limit: usize, clearance: Option<u8>) -> Result<RecallOut, RecallMiss> {
    let mut reader = gather::Reader::new(dir, &scopes, query, clearance);
    reader.embed_first();
    let _turn = backlog::turn().ok_or(RecallMiss::Busy)?;
    let gather::Read { g, ranks, in_scope } = reader.read(limit).map_err(|e| {
        eprintln!("couldn't read the store: {e}");
        if memory_store::url().is_some() { RecallMiss::Busy } else { RecallMiss::NoStore }
    })?;
    // scope-filter BEFORE resolving the frontier (gives branch divergence for free); other
    // branches come along softly, their defeats held back as contests
    let context::View { graph: sg, off_branch, contests } = scoped_view_at(&g, &scopes, context::Reach::Soft, clearance);
    if in_scope.unwrap_or(sg.len()) == 0 {
        return Err(RecallMiss::NoScope);
    }
    let defeated = sg.defeated();
    let current = sg.current_content(&defeated);

    // On an indexed store: among the candidates, not the whole scope.
    let dropped = sg.content().filter(|b| defeated.contains(&b.id)).count();
    let settings = load_settings().recall;
    let keyword = keyword_share();
    let indexed = ranks.is_some();
    // `raw` is each belief's plain cosine: the floor judges it, before the keyword share and the
    // confidence and branch weights below.
    let mut no_vector = None;
    let (mut hits, raw, mode) = match reader.rank(ranks.as_ref(), &current, keyword) {
        Ok((r, raw)) => (r, raw, format!("semantic; scopes: {}", scopes.join("+"))),
        Err(why) => {
            no_vector = Some(why.kind());
            (gather::lexical(ranks.as_ref(), &current, query), HashMap::new(), format!("lexical fallback ({why})"))
        }
    };
    let lexical = mode.starts_with("lexical");
    if hits.is_empty() {
        return Err(RecallMiss::NoHits { dropped, lexical });
    }
    // Which beliefs embeddings alone would have shown: a shown hit outside this set got in on
    // its keywords (logged as `lifted`).
    let by_cosine: std::collections::HashSet<String> = {
        let mut c: Vec<(&String, &f32)> = raw.iter().collect();
        c.sort_by(|a, b| b.1.partial_cmp(a.1).unwrap_or(std::cmp::Ordering::Equal));
        c.into_iter().take(limit).map(|(id, _)| id.clone()).collect()
    };
    let floor = if lexical { 0.0 } else { settings.floor.unwrap_or_else(|| memory_embed::Embedder::from_env().tuning().floor).max(0.0) };
    // CONFIDENCE BOOST (surfacing-stage, V1): gently re-rank current hits by their STRUCTURAL
    // confidence weight — directness × source_weight × corroboration × recency — not corroboration
    // alone. V1 measured recency + directness as load-bearing (the supports-only boost missed them).
    // Capped + multiplicative so a higher-confidence belief pulls a near-tie into the top-N but never
    // leapfrogs a clearly-nearer hit (semantic similarity stays dominant). Re-rank BEFORE truncate.
    // Lexical fallback (None scores) is left untouched. Truth/frontier are unchanged.
    let mut conf = StructuralConfidence::build(&sg, &defeated);
    if let Some((oldest, newest)) = ranks.as_ref().and_then(|r| r.window.as_ref()) {
        conf = conf.over(oldest, newest);
    }
    for (id, _slug, _claim, score) in hits.iter_mut() {
        if let Some(s) = score {
            if let Some(b) = sg.by_id(id) {
                *s *= confidence_boost(conf.weight(b));
            }
        }
    }
    // BRANCH WEIGHT: a belief from another branch counts by that branch's merge status (open a
    // little less, closed-unmerged clearly less). It stays visible: a failed spike is worth seeing.
    let branch_info = if off_branch.is_empty() { HashMap::new() } else { promote::branch_weights(dir, off_branch.values()) };
    for (id, _slug, _claim, score) in hits.iter_mut() {
        if let (Some(s), Some(br)) = (score.as_mut(), off_branch.get(id.as_str())) {
            *s *= branch_info.get(br).map(|w| w.0).unwrap_or(1.0);
        }
    }
    hits.sort_by(|a, b| b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal));

    // DUPLICATE FOLD (surfacing-stage, AFTER ranking, BEFORE truncate). A `same-as` cluster takes
    // ONE display slot: rewrite each member-hit onto its representative (surface the rep's
    // slug+claim, keep the BEST score seen for the cluster), then dedup so the cluster occupies a
    // single row. Frontier/defeated logic is untouched — every member stays current on disk.
    let (fold, mut absorbed) = collapse_map(&sg, &defeated);
    if !fold.is_empty() {
        let rep_of = |id: &str| -> String { fold.get(id).cloned().unwrap_or_else(|| id.to_string()) };
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut folded: Vec<Hit> = Vec::with_capacity(hits.len());
        for (id, slug, claim, score) in hits.into_iter() {
            let rep = rep_of(&id);
            if !seen.insert(rep.clone()) {
                continue; // this cluster already has its one slot (best score wins, kept first)
            }
            // surface the representative's slug + claim (fall back to the hit if rep not found)
            let (rslug, rclaim) = sg
                .by_id(&rep)
                .map(|b| (sg.name(b).to_string(), b.claim.clone()))
                .unwrap_or((slug, claim));
            folded.push((rep, rslug, rclaim, score));
        }
        hits = folded;
    }
    // The very same claim twice (a branch original beside a copy in canon) is one memory too: one row,
    // under the copy that isn't on another branch.
    let mut rows: Vec<Hit> = Vec::with_capacity(hits.len());
    let mut at: HashMap<String, usize> = HashMap::new();
    for h in hits {
        let Some(&i) = at.get(&h.2) else {
            at.insert(h.2.clone(), rows.len());
            rows.push(h);
            continue;
        };
        let n = absorbed.remove(&rows[i].0).unwrap_or(0) + absorbed.remove(&h.0).unwrap_or(0) + 1;
        if off_branch.contains_key(&rows[i].0) && !off_branch.contains_key(&h.0) {
            (rows[i].0, rows[i].1) = (h.0, h.1);
        }
        absorbed.insert(rows[i].0.clone(), n);
    }
    let mut hits = rows;

    // FLOOR (surfacing-stage), judged on the recall as a whole: when even the nearest belief is
    // under it, there is nothing on file, and ten weak hits would only be filler. It does not cut
    // hits one by one: with nomic, on 48 rated recalls, used and irrelevant hits sit at the same similarity
    // (a per-hit 0.62 cut dropped 30% of the useful hits along with 39% of the filler), while a
    // top under 0.62 was a miss 4 times in 5.
    // Under it, a belief that holds every word asked for is still an answer: a one-word question sits far
    // from any sentence ("physics" came to 0.26 with Qwen3, from a memory about just that). Those stay, alone.
    let worded = |h: &Hit| keyword > 0.0 && memory_core::keyword::holds_all(&h.2, query);
    let by_words: Vec<Hit> = hits.iter().filter(|h| worded(h)).take(limit).cloned().collect();
    hits.truncate(limit);
    let top = hits.iter().filter_map(|h| raw.get(&h.0).copied()).fold(None, |m: Option<f32>, s| Some(m.map_or(s, |m| m.max(s))));
    // A hit without a vector yet got here on its words. How near it is isn't known, so it can't be ruled out.
    let unknown = hits.iter().any(|h| !raw.contains_key(&h.0));
    let (floored, best_below) = match top {
        Some(t) if t < floor && !unknown => {
            let shown = hits.len();
            hits = by_words;
            (shown.saturating_sub(hits.len()), Some(t))
        }
        _ => (0, None),
    };

    let elsewhere = if lexical || settings.elsewhere == 0 {
        Vec::new()
    } else {
        elsewhere_hits(&mut reader, &g, &sg, &hits, &raw, floor, settings.elsewhere, keyword, clearance)
    };
    let ms = |t: std::time::Duration| (t.as_millis() as u64).max(1);
    let spent = if indexed { [ms(reader.vector_time), ms(reader.store_time), reader.indexed as u64] } else { [0; 3] };
    let lifted = if lexical || keyword == 0.0 { Vec::new() } else { hits.iter().filter(|h| !by_cosine.contains(&h.0)).map(|h| h.0.clone()).collect() };
    let keyword = if lexical { 0.0 } else { keyword };
    let hits = by_name(&sg, hits);
    let top_cosine = hits.first().and_then(|h| raw.get(&h.0).copied());
    Ok(RecallOut { g, sg, defeated, off_branch, contests, branch_info, absorbed, hits, mode, lexical, dropped, elsewhere, floor, floored, best_below, keyword, lifted, top_cosine, no_vector, spent })
}

/// Beliefs outside the active scopes that answer this query better than anything in them:
/// another repo's canon, a branch filed under an old worktree id, any repo at all when the shell
/// is outside one. Each must clear the floor and beat the best in-scope hit, and say something
/// the list doesn't already (same claim text = same belief, promoted or copied).
#[allow(clippy::too_many_arguments)]
fn elsewhere_hits(
    reader: &mut gather::Reader,
    g: &Graph,
    sg: &Graph,
    hits: &[Hit],
    raw: &HashMap<String, f32>,
    floor: f32,
    max: usize,
    keyword: f32,
    clearance: Option<u8>,
) -> Vec<Hit> {
    let bar = hits.iter().filter_map(|h| raw.get(&h.0).copied()).fold(floor, f32::max);
    let Ok((away, ranks)) = reader.outside(g, max, bar) else { return Vec::new() };
    let all = audience_filter(away, clearance);
    let defeated = all.defeated();
    // A belief its author said only holds on its own branch stays there.
    let outside: Vec<&Belief> = all
        .current_content(&defeated)
        .into_iter()
        .filter(|b| sg.by_id(&b.id).is_none() && b.aspects.generality.as_deref() != Some("branch"))
        .collect();
    if outside.is_empty() {
        return Vec::new();
    }
    let Ok((ranked, away_raw)) = reader.rank(ranks.as_ref(), &outside, keyword) else { return Vec::new() };
    let mut seen: std::collections::HashSet<String> = hits.iter().map(|h| h.2.clone()).collect();
    // The bar is on plain cosine, the same measure as the floor; keywords only order what clears it.
    let found = ranked
        .into_iter()
        .filter(|h| away_raw.get(&h.0).is_some_and(|&s| s > bar))
        .filter(|h| seen.insert(h.2.clone()))
        .take(max)
        .collect();
    by_name(&all, found)
}

/// `mem expand <slug|id>` — one hop. Shows a belief and its CURRENT linked neighbors, grouped by
/// relation kind + direction. Deterministic (no LLM); the robot drives the graph-walk explicitly,
/// so the whole exploration stays a replayable command trail (human-reproducible).
fn cmd_expand(reference: String) {
    let reference = &reference;
    let mut ev = analytics::Event::start("expand");
    ev.set("found", false);
    let dir = store_dir();
    let scopes = active_scopes();
    let g = match memory_store::open(&dir).around(&[reference]) {
        Ok(g) => g,
        Err(_) => { println!("No memories yet."); return; }
    };
    let context::View { graph: sg, off_branch, contests } = scoped_view(&g, &scopes, context::Reach::Soft);
    let Some(id) = sg.resolve_ref(reference) else {
        if let Some(m) = shared_name(&sg, reference, "expand") {
            println!("{m}");
            return;
        }
        println!("No belief '{reference}' in scope ({}).", scopes.join(", "));
        return;
    };
    let target = sg.by_id(&id).unwrap();
    ev.set("found", true);
    println!("[{}] {}", sg.name(target), target.claim);
    let tags = aspect_tags(&target.aspects, true);
    println!("{}", if tags.is_empty() { "(no aspects recorded)".to_string() } else { tags });
    let mut whence = vec![belief_scope(target).into_owned()];
    whence.extend(target.also_in.iter().cloned());
    println!("{}", saved_by(target, false));
    match off_branch.get(&id) {
        Some(br) => println!("scope: {}  (another branch: {br}; shown here at reduced weight)\n", whence.join(" + ")),
        None => println!("scope: {}\n", whence.join(" + ")),
    }
    for c in contests.get(&id).map(|v| v.as_slice()).unwrap_or(&[]) {
        if let Some(by) = sg.by_id(&c.by).or_else(|| g.by_id(&c.by)) {
            let verb = if c.kind == EdgeKind::Retracts { "retracted" } else { "superseded" };
            println!("  ⚑ {verb} on {}  [{}] {}", c.branch, sg.name(by), by.claim);
        }
    }

    let defeated = sg.defeated();
    let adj = sg.adjacency(&defeated);
    let raw = adj.get(&id).map(|v| v.as_slice()).unwrap_or(&[]);
    let rels = collapse(&id, raw);
    let mut printed = 0;
    let mut shown: Vec<String> = Vec::new();
    for r in &rels {
        let outgoing = r.subject == id;
        let other_id = if outgoing { &r.object } else { &r.subject };
        let Some(nb) = sg.by_id(other_id) else { continue };
        shown.push(nb.id.clone());
        let label = if outgoing {
            format!("{} →", r.kind.as_str())
        } else {
            format!("← {}", r.kind.as_str())
        };
        let mark = if defeated.contains(&nb.id) { "  [superseded]" } else { "" };
        println!("  {label:>14}  [{}] {}{}", sg.name(nb), nb.claim, mark);
        // Surface the reified edge's rationale/carry-over note (Linker authored it). This is where
        // a defeating edge carries the displaced point, so an agent sees WHY without re-expanding
        // the loser. The edge-belief id is deterministic from (kind, subject, object).
        let edge_id = content_id(&format!("{}|{}|{}", r.kind.as_str(), r.subject, r.object));
        if let Some(note) = sg.by_id(&edge_id).map(|e| e.body.trim()).filter(|s| !s.is_empty()) {
            for (i, ln) in note.lines().enumerate() {
                println!("                  {} {ln}", if i == 0 { "↳" } else { " " });
            }
        }
        printed += 1;
    }
    if printed == 0 {
        println!("(no linked context)");
    }
    let theirs = settle::users_to_settle(&sg, &defeated, std::iter::once(id.as_str()));
    ev.set("ask_user", theirs.len());
    if let Some(say) = settle::ask_user(&theirs, route::local()) {
        println!("{say}");
    }
    analytics::note_expand(&mut ev, &id, &shown);
}

/// The grounded-synthesis contract for `mem ask`. Faithfulness over fluency — a robot ACTS on
/// this, so no invention, conflicts surfaced (not smoothed), gaps stated, beliefs cited.
const ASK_SYSTEM: &str = "You answer a question using ONLY the supplied beliefs. Never invent \
facts that aren't in them. Cite the [slug] of every belief you draw on. If the beliefs conflict, \
surface the conflict — do not silently pick a side. If they don't cover the question, say what's \
missing in `gaps`. Be concise. Reply JSON: \
{\"answer\": \"...\", \"cited\": [\"slug\"], \"conflicts\": [\"...\"], \"gaps\": \"...\"}";

/// `mem ask "<question>"` — the OPT-IN LLM reducer. Gathers the frontier-resolved, scope-filtered
/// top-k beliefs and has qwen synthesize a grounded answer (cited, conflict-honest, gap-explicit).
/// The ONE place an LLM sits on the read path; `recall` stays deterministic. Degrades to raw
/// beliefs if Ollama is down — the robot can read them itself.
fn cmd_ask(question: String, limit: usize, world_name: Option<String>) {
    let question = question.trim().to_string();
    if question.is_empty() {
        eprintln!("ask needs a question");
        std::process::exit(2);
    }
    let mut ev = analytics::Event::start("ask");
    ev.text("query", &question);
    ev.set("world", world_name.clone().unwrap_or_default());

    let dir = store_dir();
    worker::surface_last_run(&dir); // one-line "what the background did", at most once per run
    hooks::end::surface_loose_ends(); // what the last session on this branch left open
    worker::maybe_kick_promote(&dir); // merged branches → canon, in the background
    let scopes = active_scopes();
    let out = match ask_core(&dir, &scopes, &question, limit, world_name.as_deref(), None) {
        Ok(o) => o,
        Err(AskMiss::NoStore | AskMiss::Busy) => { println!("No memories yet."); return; }
        Err(AskMiss::NoScope) => { println!("No memory in scope ({}).", scopes.join(", ")); return; }
        Err(AskMiss::NoHits) => { println!("No memory on \"{question}\"."); return; }
        Err(AskMiss::World(e)) => {
            ev.finish();
            eprintln!("--world {e}");
            std::process::exit(2);
        }
    };
    if let Some(w) = &out.world {
        println!("world {} — {}\n", w.name, w.assumption);
    }
    if out.lexical {
        eprintln!("(no embeddings; fell back to lexical match)");
    }
    match &out.answer {
        Some(a) => {
            println!("{}\n", a.answer);
            if !a.cited.is_empty() {
                println!("cited: {}", a.cited.iter().map(|s| format!("[{s}]")).collect::<Vec<_>>().join(" "));
            }
            for c in &a.conflicts {
                println!("⚠ conflict: {c}");
            }
            if !a.gaps.is_empty() {
                println!("gaps: {}", a.gaps);
            }
        }
        None => {
            eprintln!("(synthesis unavailable: {}; showing the grounded beliefs)", out.error.clone().unwrap_or_default());
            for (_id, slug, claim, _s) in &out.hits {
                println!("• [{slug}] {claim}");
            }
        }
    }
    // Surface the edge-grounded conflicts unconditionally (after synthesis, even if the model was
    // down): these are ground truth from the graph, not the LLM's discretion. The model's free-text
    // `conflicts` above can ADD semantic conflicts the edges don't encode; these are the floor.
    for (a, b) in &out.detected_conflicts {
        println!("⚠ conflict (live attack): [{a}] vs [{b}] — both current, surfaced not resolved");
    }
    ev.set("ask_user", out.ask_user.len());
    if let Some(say) = settle::ask_user(&out.ask_user, route::local()) {
        println!("{say}");
    }
}

/// The model's reduction of a neighborhood: an answer, the slugs it cites, conflicts it saw, gaps.
pub(crate) struct Reduced {
    pub answer: String,
    pub cited: Vec<String>,
    pub conflicts: Vec<String>,
    pub gaps: String,
}

pub(crate) struct AskOut {
    pub world: Option<memory_core::World>,
    pub hits: Vec<Hit>,
    pub lexical: bool,
    pub answer: Option<Reduced>,
    pub error: Option<String>,
    pub model: String,
    pub detected_conflicts: Vec<(String, String)>,
    /// The ones only the user can settle, also where one side didn't come up (`settle::users_to_settle`).
    pub ask_user: Vec<serde_json::Value>,
}

pub(crate) enum AskMiss {
    Busy,
    NoStore,
    NoScope,
    NoHits,
    World(String),
}

/// `ask`'s core, shared by the CLI and the viewer: recall the neighborhood on this world's
/// frontier, detect live conflicts in it, and reduce it with the ASK model.
pub(crate) fn ask_core(dir: &std::path::Path, scopes: &[String], question: &str, limit: usize, world_name: Option<&str>, clearance: Option<u8>) -> Result<AskOut, AskMiss> {
    let mut reader = gather::Reader::new(dir, scopes, question, clearance);
    reader.embed_first();
    let turn = backlog::turn().ok_or(AskMiss::Busy)?;
    let gather::Read { g, ranks, in_scope } = reader.read(limit).map_err(|e| {
        eprintln!("couldn't read the store: {e}");
        if memory_store::url().is_some() { AskMiss::Busy } else { AskMiss::NoStore }
    })?;
    let sg = audience_filter(scoped_graph(&g, scopes), clearance);

    // World-relative reduction (V3/N6): the suppress-set makes the dissent beliefs REACHABLE
    // (suppress → refixpoint below), the world's assumption makes them SELECTABLE (threaded
    // into the reducer context further down). Both halves are load-bearing — V3 measured 0/3
    // without the recompute and the reducer can't pick the dissent side without the assumption.
    let world = match world_name {
        None => None,
        Some(name) => {
            let Some(wf) = worlds::load(dir) else {
                return Err(AskMiss::World(format!("{name}: no worlds.json found in {} (or beside it)", dir.display())));
            };
            match wf.get(name) {
                Some(w) => Some(w.clone()),
                None => {
                    return Err(AskMiss::World(format!(
                        "no world '{name}' — have: {}",
                        wf.worlds.iter().map(|w| w.name.as_str()).collect::<Vec<_>>().join(", ")
                    )))
                }
            }
        }
    };
    let defeated = match &world {
        Some(w) => sg.defeated_in(w),
        None => sg.defeated(),
    };
    let current = sg.current_content(&defeated);
    if in_scope.unwrap_or(current.len()) == 0 {
        return Err(AskMiss::NoScope);
    }
    let (mut hits, lexical) = match reader.rank(ranks.as_ref(), &current, keyword_share()) {
        Ok((r, _)) => (r, false),
        Err(_) => (gather::lexical(ranks.as_ref(), &current, question), true),
    };
    hits.truncate(limit);
    if hits.is_empty() {
        return Err(AskMiss::NoHits);
    }
    let hits = by_name(&sg, hits);

    // DETERMINISTIC CONFLICT PASS (V4/N3): the reducer is frontier-pre-filtered (we feed only
    // `current` beliefs), but V4 showed the LLM silently adopts a contradiction ~5/6 of the time
    // rather than surfacing it. So we detect live `attacks` BETWEEN the recalled beliefs ourselves —
    // genuine open conflicts (both endpoints current) — tell the model about them, and surface them
    // unconditionally afterward regardless of what the LLM volunteers. This is the conflict half of
    // the trusted-reducer gate; the frontier pre-filter is the other half.
    let detected_conflicts = live_conflicts_among_hits(&sg, &defeated, &hits);
    let ask_user = settle::users_to_settle(&sg, &defeated, hits.iter().map(|h| h.0.as_str()));

    let mut ctx = String::new();
    if let Some(w) = &world {
        ctx.push_str(&format!(
            "Working assumption (world '{}'): {}\nAnswer AS IF this assumption holds — when \
             several beliefs are live, prefer the one this assumption selects.\n\n",
            w.name, w.assumption
        ));
    }
    ctx.push_str(&format!("Question: {question}\n\nBeliefs:\n"));
    for (_id, slug, claim, _s) in &hits {
        ctx.push_str(&format!("- [{slug}] {claim}\n"));
    }
    if !detected_conflicts.is_empty() {
        ctx.push_str(
            "\nKNOWN CONFLICTS — these recalled beliefs directly attack each other and are BOTH \
             current. Do NOT silently pick a side; report the disagreement in `conflicts`:\n",
        );
        for (a, b) in &detected_conflicts {
            ctx.push_str(&format!("- [{a}] vs [{b}]\n"));
        }
    }

    if !ask_user.is_empty() {
        ctx.push_str("\nFOR THE USER TO SETTLE: each of these goes against a decision of the user's. Answer from the one marked newer, give the other side too, and say that the user still has to confirm:\n");
        for x in &ask_user {
            let side = |k: &str| format!("{}[{}] {}", if x["newer"] == x[k]["id"] { "(newer) " } else { "" }, x[k]["name"].as_str().unwrap_or("?"), x[k]["claim"].as_str().unwrap_or(""));
            ctx.push_str(&format!("- the user decided {} | against it {}\n", side("theirs"), side("against")));
        }
    }

    let model = std::env::var("ASK_MODEL")
        .or_else(|_| std::env::var("JUDGE_MODEL"))
        .unwrap_or_else(|_| "qwen2.5:7b".into());
    let oll = memory_embed::Ollama::from_env();
    drop(turn); // the model's answer takes seconds and no memory of ours
    let (answer, error) = match memory_embed::chat_json(&oll.url, &model, ASK_SYSTEM, &ctx) {
        Ok(v) => {
            let strs = |k: &str| -> Vec<String> {
                v.get(k).and_then(|x| x.as_array()).map(|a| a.iter().filter_map(|c| c.as_str()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()).unwrap_or_default()
            };
            let gaps = v.get("gaps").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            (
                Some(Reduced {
                    answer: v.get("answer").and_then(|x| x.as_str()).unwrap_or("(no answer)").to_string(),
                    cited: strs("cited").into_iter().map(|s| s.trim_matches(|c| c == '[' || c == ']').to_string()).collect(),
                    conflicts: strs("conflicts"),
                    gaps: if gaps.to_lowercase() == "none" { String::new() } else { gaps },
                }),
                None,
            )
        }
        Err(e) => (None, Some(truncate(&e, 200))),
    };
    Ok(AskOut { world, hits, lexical, answer, error, model, detected_conflicts, ask_user })
}

/// Detect genuine open conflicts among the recalled hits: unordered pairs `(slugA, slugB)` joined by
/// a CURRENT `attacks` edge where BOTH endpoints are in the hit set. Deterministic, dedup'd. This is
/// the conflict half of the trusted-reducer gate (V4/N3) — the reducer can't be relied on to
/// volunteer a contradiction, so the graph surfaces it.
fn live_conflicts_among_hits(g: &Graph, defeated: &std::collections::HashSet<String>, hits: &[Hit]) -> Vec<(String, String)> {
    let hit_ids: std::collections::HashSet<&str> = hits.iter().map(|(id, _, _, _)| id.as_str()).collect();
    let adj = g.adjacency(defeated);
    let mut seen: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
    let mut out = Vec::new();
    for (id, _slug, _claim, _score) in hits {
        for r in adj.get(id).map(|v| v.as_slice()).unwrap_or(&[]) {
            if r.kind != EdgeKind::Attacks {
                continue;
            }
            let other = if &r.subject == id { &r.object } else { &r.subject };
            if other == id || !hit_ids.contains(other.as_str()) {
                continue;
            }
            let (lo, hi) = if id.as_str() < other.as_str() {
                (id.clone(), other.clone())
            } else {
                (other.clone(), id.clone())
            };
            if seen.insert((lo.clone(), hi.clone())) {
                let sa = g.by_id(&lo).map(|x| x.slug.clone()).unwrap_or(lo);
                let sb = g.by_id(&hi).map(|x| x.slug.clone()).unwrap_or(hi);
                out.push((sa, sb));
            }
        }
    }
    out
}

// --- worlds + reliving (design §5 / V3 / N6) --------------------------------------------

/// `mem world [list|show <name>|diff <a> <b>]` — the parallel-realities surface. A world is a
/// named assumption + a suppress set (in `worlds.json`, beside or inside the store — the corpus
/// format, verbatim); resolving it re-runs the frontier fixpoint without the suppressed defeats,
/// so the SAME immutable beliefs yield a different current-set. Deterministic, no LLM.
fn cmd_world(action: Option<cli::WorldCmd>) {
    let dir = store_dir();
    let g = match memory_store::load(&dir) {
        Ok(g) if !g.is_empty() => g,
        _ => { println!("No memories yet."); return; }
    };
    let sg = scoped_graph(&g, &active_scopes());
    let Some(wf) = worlds::load(&dir) else {
        println!("No worlds.json found in {} (or beside it).", dir.display());
        println!("Only `main` exists here. A world is a named assumption + a suppress list:");
        println!("  {{ \"worlds\": {{ \"main\": {{ \"default\": true, \"assumption\": \"...\" }},");
        println!("                \"dissent\": {{ \"assumption\": \"...\", \"suppress\": [\"<slug>\"] }} }} }}");
        return;
    };
    let default = wf.default_world().cloned().unwrap_or_default();
    let d_default = sg.defeated_in(&default);

    match action {
        None | Some(cli::WorldCmd::List) => {
            println!("worlds ({}):", wf.path.display());
            let total = sg.content().count();
            for w in &wf.worlds {
                let d = sg.defeated_in(w);
                let live = total - sg.content().filter(|b| d.contains(&b.id)).count();
                let tag = if w.is_default { " (default)" } else { "" };
                println!("\n• {}{tag} — {}", w.name, w.assumption);
                if !w.suppress.is_empty() {
                    println!("    suppress (defeats dropped): {}", w.suppress.join(", "));
                }
                let flips = sg.frontier_flips(&d_default, &d);
                print!("    {live}/{total} beliefs live");
                if w.name != default.name && !flips.is_empty() {
                    let s: Vec<String> = flips
                        .iter()
                        .map(|(b, la, lb)| {
                            format!("{} {}", b.slug, if *la && !*lb { "live→DEFEAT" } else { "DEFEAT→live" })
                        })
                        .collect();
                    print!(" · flips vs {}: {}", default.name, s.join(", "));
                }
                println!();
            }
            println!("\nnext: mem world show <name> · mem world diff <a> <b> · mem ask \"<q>\" --world <name>");
        }
        Some(cli::WorldCmd::Show { name }) => {
            let Some(w) = wf.get(&name) else {
                eprintln!("no world '{name}' — have: {}", wf.worlds.iter().map(|w| w.name.as_str()).collect::<Vec<_>>().join(", "));
                std::process::exit(2);
            };
            let d = sg.defeated_in(w);
            println!("world {} — {}", w.name, w.assumption);
            if !w.suppress.is_empty() {
                println!("suppress: {}", w.suppress.join(", "));
            }
            let total = sg.content().count();
            let live = total - sg.content().filter(|b| d.contains(&b.id)).count();
            println!("{live}/{total} beliefs live on this frontier");
            let flips = sg.frontier_flips(&d_default, &d);
            if w.name != default.name {
                if flips.is_empty() {
                    println!("no divergence vs {} — this world currently changes nothing", default.name);
                } else {
                    println!("divergence vs {}:", default.name);
                    for (b, _la, lb) in &flips {
                        let status = if *lb { "live  " } else { "DEFEAT" };
                        println!("  [{status}] [{}] {}", b.slug, truncate(&b.claim, 90));
                    }
                }
            }
            println!("\nnext: mem ask \"<q>\" --world {}   (reduce under this assumption)", w.name);
        }
        Some(cli::WorldCmd::Diff { a: an, b: bn }) => {
            let (Some(wa), Some(wb)) = (wf.get(&an), wf.get(&bn)) else {
                eprintln!("unknown world — have: {}", wf.worlds.iter().map(|w| w.name.as_str()).collect::<Vec<_>>().join(", "));
                std::process::exit(2);
            };
            let (da, db) = (sg.defeated_in(wa), sg.defeated_in(wb));
            let flips = sg.frontier_flips(&da, &db);
            if flips.is_empty() {
                println!("{an} and {bn} share one frontier — no belief flips.");
                return;
            }
            println!("beliefs whose current-status flips between {an} and {bn}:");
            for (b, la, lb) in &flips {
                let f = |v: bool| if v { "live" } else { "defeated" };
                println!("  [{}] {an}={} {bn}={} — {}", b.slug, f(*la), f(*lb), truncate(&b.claim, 70));
            }
        }
    }
}

/// `mem relive <as-of-time> [--all]` — bitemporal replay: rebuild the graph as it stood at a
/// transaction time (later beliefs don't exist yet, so later defeats genuinely un-happen),
/// resolve THAT frontier, and diff it against now. Answers "what did we believe then?" — the
/// append-only store's reason for never deleting. A date alone means end-of-that-day.
fn cmd_relive(mut t: String, show_all: bool) {
    if t.len() == 10 {
        t.push_str("T23:59:59.999Z"); // a bare date means "as of end of that day"
    }

    let dir = store_dir();
    let g = match memory_store::load(&dir) {
        Ok(g) if !g.is_empty() => g,
        _ => { println!("No memories yet."); return; }
    };
    let sg = scoped_graph(&g, &active_scopes());
    let then_g = sg.as_of(&t);
    let d_then = then_g.defeated();
    let d_now = sg.defeated();

    let existed = then_g.content().count();
    let total = sg.content().count();
    let live_then = then_g.current_content(&d_then).len();
    println!("as of {t}: {existed}/{total} beliefs existed; {live_then} were current\n");

    // The relive diff: what we believed then that we no longer do, and what wasn't yet believed.
    let mut dropped: Vec<&Belief> = then_g
        .current_content(&d_then)
        .into_iter()
        .filter(|b| d_now.contains(&b.id))
        .collect();
    dropped.sort_by(|a, b| a.slug.cmp(&b.slug));
    if !dropped.is_empty() {
        println!("believed then, since defeated:");
        for b in &dropped {
            println!("  [{}] {}", b.slug, truncate(&b.claim, 90));
        }
    }
    // Bitemporal second axis: beliefs we HELD then whose declared validity window says the
    // world had already moved on (or hadn't arrived yet) at t. Believed-then ≠ true-of-the-
    // world-then — `txn_time` answers the first, `valid_time` the second.
    let mut anachronistic: Vec<&Belief> = then_g
        .current_content(&d_then)
        .into_iter()
        .filter(|b| !b.valid_at(&t))
        .collect();
    anachronistic.sort_by(|a, b| a.slug.cmp(&b.slug));
    if !anachronistic.is_empty() {
        println!("believed then, but describing a different era (valid_time excludes {}):", &t[..10]);
        for b in &anachronistic {
            let window = format!(
                "{}..{}",
                b.valid_from.as_deref().unwrap_or(""),
                b.valid_until.as_deref().unwrap_or("")
            );
            println!("  [{}] ({window}) {}", b.slug, truncate(&b.claim, 70));
        }
    }
    let mut revived: Vec<&Belief> = sg
        .current_content(&d_now)
        .into_iter()
        .filter(|b| then_g.by_id(&b.id).is_some() && d_then.contains(&b.id))
        .collect();
    revived.sort_by(|a, b| a.slug.cmp(&b.slug));
    if !revived.is_empty() {
        println!("defeated then, since reinstated:");
        for b in &revived {
            println!("  [{}] {}", b.slug, truncate(&b.claim, 90));
        }
    }
    let newer = total - existed;
    if newer > 0 {
        println!("({newer} belief(s) recorded after {t} didn't exist yet)");
    }
    if dropped.is_empty() && revived.is_empty() {
        println!("every belief current then is still current — no defeats separate then from now.");
    }
    if show_all {
        println!("\nfull frontier as of {t}:");
        let mut cur = then_g.current_content(&d_then);
        cur.sort_by(|a, b| a.slug.cmp(&b.slug));
        for b in cur {
            println!("  [{}] {}", b.slug, truncate(&b.claim, 90));
        }
    }
}

/// Machine-inferred edge authors whose edges are a REGENERABLE layer (redrawn by an unattended
/// `mem consolidate`). Hand-vetoing these is fragile under a from-scratch re-link, so `forget`
/// refuses them; human-authored edges (everything else) are safe to forget.
fn is_regenerable_edge(author_id: &str) -> bool {
    matches!(author_id, "judge@1" | "proximity@1")
}

/// An account by name, for the people this server lets in.
fn person(account: &str) -> String {
    let mut known: Vec<String> = std::env::var("MEM_ALLOWED_EMAILS").ok().filter(|_| memory_store::team()).unwrap_or_default().split(',').map(|e| e.trim().to_lowercase()).collect();
    known.extend(memory_store::stores().iter().filter(|s| memory_store::store_here().as_ref() == Some(&s.0)).flat_map(|s| s.1.clone()));
    let name = known.into_iter().find(|e| memory_core::hash::sha256_hex(e.as_bytes()).starts_with(account));
    name.map_or_else(|| format!("account {account}"), |e| e)
}

/// Who a memory comes from, for `expand`: what was seen of its saver, then what the saver said.
/// `mine`: whoever asks is signed in to the account that saved it.
pub(crate) fn saved_by(b: &Belief, mine: bool) -> String {
    let get = |k: &str| b.received.iter().find(|(x, _)| x == k).map(|(_, v)| v.as_str());
    let seen = match (get("via"), get("signin")) {
        (None, _) => "Who saved it wasn't recorded.".to_string(),
        (Some("cli"), _) => format!("Saved from the command line{}{}.", get("user").map(|u| format!(" by {u}")).unwrap_or_default(), get("machine").map(|m| format!(" on {m}")).unwrap_or_default()),
        (Some(via), signin) => {
            let how = match via { "mcp" => "over MCP", "viewer" => "from the viewer", _ => "by a `mem` client" };
            let who = match (signin, get("account")) {
                (Some("google"), Some(a)) => format!("by {} (Google sign-in{})", if mine { "your account".into() } else { person(a) }, get("grant").map(|g| format!(" {g}")).unwrap_or_default()),
                (Some("token"), _) => "with the server's token".into(),
                _ => "without a sign-in".into(),
            };
            let from = get("conversation").map(|c| format!(", in conversation {c}")).unwrap_or_default();
            format!("Saved {how} {who}{}{from}.", get("app").map(|a| format!(", through {a}")).unwrap_or_default())
        }
    };
    let told = !matches!(b.session.as_str(), "" | "mem") && !b.session.starts_with("mcp-");
    let session = if told { format!("conversation {}", b.session) } else { "no conversation named".into() };
    let client = if b.client.is_empty() { String::new() } else { format!(", {}", b.client) };
    let refs = if b.refs.is_empty() { String::new() } else { format!("\nRefs: {}", b.refs.join(" · ")) };
    format!("{seen} By its own account: {}:{}, {session}{client}.{refs}", b.author_kind, b.author_id)
}

/// `mem forget <slug|id> [--reason R]` — retract a belief so recall stops surfacing it.
///
/// Append-only by construction: we NEVER delete the file. We commit a reified `retracts`
/// edge-belief (a defeating kind, self-anchored: subject == object == target) through the
/// Consolidator (the sole edge writer). Frontier resolution then drops the target from the
/// current set — recall/ask no longer surface it — while the belief stays on disk for reliving,
/// and the retraction is itself defeasible (a later supersedes-of-the-retraction reinstates it).
/// Written in the target's OWN scope, so a branch-local forget stays branch-local.
fn cmd_forget(reference: String, reason: String) {
    if reference.trim().is_empty() {
        eprintln!("forget needs a <slug|id>");
        std::process::exit(2);
    }
    let mut ev = analytics::Event::start("forget");
    ev.set("reason", !reason.trim().is_empty());

    let dir = store_dir();
    let scopes = active_scopes();
    let g = match memory_store::open(&dir).around(&[reference.trim()]) {
        Ok(g) => g,
        Err(_) => { println!("No memories yet."); return; }
    };
    let sg = scoped_graph(&g, &scopes);
    let Some(id) = sg.resolve_ref(reference.trim()) else {
        if let Some(m) = shared_name(&sg, reference.trim(), "forget") {
            ev.finish();
            eprintln!("Nothing was forgotten. {m}");
            std::process::exit(2);
        }
        println!("No belief '{}' in scope ({}).", reference.trim(), scopes.join(", "));
        return;
    };
    let target = sg.by_id(&id).unwrap();
    ev.set("id", id.clone());
    ev.set("edge", target.relation.is_some());

    // Forgetting an edge-belief is the clean UNDO path (forget a retraction = un-forget; forget a
    // supersedes = un-supersede). But machine-inferred edges (judge/proximity) are a REGENERABLE
    // layer — hand-vetoing one is fragile (a from-scratch re-link would redraw it), so refuse those
    // and point at the cause, unless the edge hides a memory: that has to be possible to undo. Human-authored edges (forget-retractions, --supersedes hints,
    // promotions) are never redrawn unattended, so forgetting them is safe.
    if target.relation.is_some() && is_regenerable_edge(&target.author_id) && !target.relation.as_ref().is_some_and(|r| r.kind.is_defeating()) {
        eprintln!(
            "'{}' is a machine-inferred edge ({}) — a regenerable layer. Fix the cause (re-link or the content), don't hand-veto it.",
            target.slug, target.author_id
        );
        std::process::exit(2);
    }
    let slug = sg.name(target).to_string();
    let scope = belief_scope(target).to_string();

    // Already off the frontier? Report instead of stacking a redundant retraction.
    let mut all = copies(&dir, target, &scopes);
    if sg.defeated().contains(&id) {
        all.remove(0);
    }
    if all.is_empty() {
        println!("[{slug}] is already retracted (not currently surfaced).");
        return;
    }
    ev.set("copies", all.len());

    let proposal = |id: &str| LinkProposal {
        kind: EdgeKind::Retracts,
        subject: id.to_string(),
        object: id.to_string(),
        confidence: Confidence::Strong,
        rationale: if reason.trim().is_empty() {
            "mem forget: user retraction (kept on disk, dropped from the frontier)".into()
        } else {
            format!("mem forget: {}", reason.trim())
        },
        linker: "mem-forget@1".into(),
    };
    let done = all.iter().map(|(id, home)| Consolidator::commit(&dir, &[proposal(id)], home)).sum::<usize>();
    // What it had replaced holds again, which the one who forgets should hear of.
    let back: Vec<String> = memory_store::open(&dir)
        .around(&all.iter().map(|a| a.0.as_str()).chain(target.relation.iter().map(|r| r.object.as_str())).collect::<Vec<_>>())
        .map(|g| {
            let after = scoped_graph(&g, &scopes);
            let (was, is) = (sg.defeated(), after.defeated());
            after.current_content(&is).into_iter().filter(|b| was.contains(&b.id)).map(|b| format!("  [{}] {}", after.name(b), truncate(&b.claim, 200))).collect()
        })
        .unwrap_or_default();
    ev.set("restored", back.len());
    match done {
        0 => println!("[{slug}] was already forgotten (retraction exists)."),
        n if n > 1 => println!("forgot [{slug}] and its copies ({n} in all) — recall will no longer surface them (files kept for reliving)"),
        _ => println!("forgot [{slug}] in scope={scope} — recall will no longer surface it (file kept for reliving)"),
    }
    if !back.is_empty() {
        println!("holds again, now that nothing replaces it (forget it too if it is wrong as well):\n{}", back.join("\n"));
    }
}

/// The block of a belief file that only the `mem` filing it writes, about who it got it from.
fn push_received(fm: &mut String, received: &[(String, String)]) {
    if !received.is_empty() {
        fm.push_str("received:\n");
    }
    for (k, v) in received {
        fm.push_str(&format!("  {}: {}\n", memory_core::one_line(k), memory_core::one_line(v)));
    }
}

/// Like `belief_md`, but stamps `derived_from: [<origin>]` so a promoted canon belief points back
/// at its branch original (provenance / reliving). Format otherwise matches `remember`.
///
/// The copy keeps the original's author, session, refs and what was seen of its saver: promoting moves
/// a claim, it doesn't make one.
fn promoted_belief_md(id: &str, slug: &str, scope: &str, body: &str, txn: &str, b: &Belief) -> String {
    let or = |s: &str, d: &str| if s.is_empty() { d.to_string() } else { s.to_string() };
    let author = Author {
        kind: or(&b.author_kind, "agent"),
        id: or(&b.author_id, "cli"),
        source: "promote".into(),
        session: or(&b.session, "mem"),
        client: b.client.clone(),
        received: b.received.clone(),
    };
    let (claim, origin) = (&b.claim, &b.id);
    let base = belief_md(id, slug, scope, claim, &b.refs, body, txn, &b.aspects, &author);
    base.replace("  derived_from: []\n", &format!("  derived_from:\n    - {origin}\n"))
}

fn truncate(s: &str, n: usize) -> String {
    let s = s.replace('\n', " ");
    if s.chars().count() <= n { s } else { format!("{}…", s.chars().take(n).collect::<String>()) }
}

/// Surfacing-stage collapse: drop a generic `relates-to`/`analogous` edge from `anchor` to a
/// neighbor when a SPECIFIC edge already connects them. Order-preserving (the adjacency is
/// slug-sorted), so the output stays deterministic / human-reproducible.
fn collapse(anchor: &str, rels: &[Relation]) -> Vec<Relation> {
    let neighbor = |r: &Relation| if r.subject == anchor { r.object.clone() } else { r.subject.clone() };
    let specific: std::collections::HashSet<String> =
        rels.iter().filter(|r| !r.kind.is_generic()).map(neighbor).collect();
    rels.iter()
        .filter(|r| !(r.kind.is_generic() && specific.contains(&neighbor(r))))
        .cloned()
        .collect()
}

/// Surfacing-stage duplicate fold map: member-id → representative-id, built from CURRENT
/// (undefeated) `same-as` edges (member→rep). Transitive with a hop guard, so a chain
/// m → x → rep resolves all the way to the final representative. Truth/frontier are untouched —
/// this only governs which of a duplicate cluster takes the one display slot at recall. Returns
/// (map, absorbed_counts) where absorbed_counts[rep] = how many members fold behind it.
fn collapse_map(
    g: &Graph,
    defeated: &std::collections::HashSet<String>,
) -> (HashMap<String, String>, HashMap<String, usize>) {
    // direct member → rep links from in-force `same-as` edges
    let mut direct: HashMap<String, String> = HashMap::new();
    for (b, r) in g.relations() {
        if defeated.contains(&b.id) || !r.kind.is_collapsing() {
            continue; // only CURRENT collapse edges fold
        }
        if r.subject == r.object {
            continue; // self-fold is meaningless
        }
        direct.insert(r.subject.clone(), r.object.clone()); // member → rep
    }
    // resolve each member to its FINAL rep (follow the chain, guarding against cycles / runaway).
    let mut map: HashMap<String, String> = HashMap::new();
    let mut counts: HashMap<String, usize> = HashMap::new();
    for member in direct.keys() {
        let mut cur = member.clone();
        for _ in 0..(direct.len() + 1) {
            match direct.get(&cur) {
                Some(next) if next != &cur => cur = next.clone(),
                _ => break,
            }
        }
        if &cur != member {
            map.insert(member.clone(), cur.clone());
            *counts.entry(cur).or_default() += 1;
        }
    }
    (map, counts)
}

/// Compact affordance string for a belief's edges, e.g. "refines 1 · supports 2", plus a
/// `contested` flag if any `attacks` touches it.
fn affordance_str(edges: &[Relation]) -> (String, bool) {
    use std::collections::BTreeMap;
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut contested = false;
    for r in edges {
        let k = r.kind.as_str();
        if k == "attacks" {
            contested = true;
        }
        *counts.entry(k).or_default() += 1;
    }
    let parts: Vec<String> = counts.into_iter().map(|(k, n)| format!("{k} {n}")).collect();
    (parts.join(" · "), contested)
}

/// SURFACING-STAGE confidence nudge for the cosine score (V1). `w` is a belief's structural
/// confidence weight in [0,1] (`StructuralConfidence::weight` — directness × source_weight ×
/// corroboration × recency). Returns a multiplicative factor in [1.0, 1.0+CONFIDENCE_BOOST_CAP],
/// linear in `w`: a higher-confidence belief floats up on a near-tie but, capped at ≤12%, never lets
/// a far belief leapfrog a clearly-nearer one — semantic similarity stays dominant. Replaces the old
/// supports-only boost (V1: recency + directness are load-bearing, not just corroboration count).
fn confidence_boost(w: f32) -> f32 {
    const CONFIDENCE_BOOST_CAP: f32 = 0.12; // ≤12% — a gentle tie-breaker, not a re-ranking
    1.0 + CONFIDENCE_BOOST_CAP * w.clamp(0.0, 1.0)
}

/// Name what a hit conflicts with: the slug(s) on the other endpoint of any current `attacks` edge
/// touching it. Deterministic. Returns e.g. "contested by [other-slug]" (or "" if uncontested).
fn contest_str(anchor: &str, edges: &[Relation], slug_of: &dyn Fn(&str) -> Option<String>) -> String {
    let mut others: Vec<String> = Vec::new();
    for r in edges {
        if r.kind != EdgeKind::Attacks {
            continue;
        }
        let other = if r.subject == anchor { &r.object } else { &r.subject };
        if other == anchor {
            continue; // self-anchored, nothing to name
        }
        if let Some(s) = slug_of(other) {
            if !others.contains(&s) {
                others.push(s);
            }
        }
    }
    if others.is_empty() {
        return String::new();
    }
    let named: Vec<String> = others.iter().map(|s| format!("[{s}]")).collect();
    format!("contested by {}", named.join(", "))
}

// --- consolidation (on write) ----------------------------------------------------------

fn consolidate(dir: &PathBuf, new_id: &str, scope: &str, mut scopes: Vec<String>, hints: &[Hint], ev: &mut analytics::Event) -> (usize, Vec<String>) {
    let nothing = (0, Vec::new());
    backlog::wake();
    if hints.is_empty() && backlog::on() {
        return nothing; // nothing to link it to yet, and the vector comes later
    }
    let store = memory_store::open(dir);
    // `scopes` is where the writer is, which for a hosted store isn't where this process runs.
    // The new belief may be filed under a tag that isn't active there (`--scope toolchain:zig`).
    scopes.push(scope.to_string());
    // A hint names one memory, and means every copy of it.
    let hints: Vec<Hint> = if hints.is_empty() {
        Vec::new()
    } else {
        let Ok(g) = store.around(&hints.iter().map(|h| h.target_ref.as_str()).collect::<Vec<_>>()) else { return nothing };
        let sg = scoped_graph(&g, &scopes);
        let meant = |h: &Hint| sg.resolve_ref(&h.target_ref).and_then(|id| sg.by_id(&id)).map(|b| copies(dir, b, &scopes)).unwrap_or_default();
        hints.iter().flat_map(|h| meant(h).into_iter().map(|(id, _)| Hint { kind: h.kind.clone(), target_ref: id })).collect()
    };
    let refs: Vec<&str> = std::iter::once(new_id).chain(hints.iter().map(|h| h.target_ref.as_str())).collect();
    let g = match store.around(&refs) {
        Ok(g) => g,
        Err(_) => return nothing,
    };
    let sg = scoped_graph(&g, &scopes);
    let Some(new) = sg.by_id(new_id) else {
        return nothing;
    };
    let emb = memory_embed::Embedder::from_env();
    // The write-time linkers read only the hints, so an indexed store needn't hand over every vector.
    let mut vectors = if store.indexed() || backlog::on() { HashMap::new() } else { store.vectors(emb.model()) };
    if !backlog::on() && !vectors.contains_key(new_id) {
        if let Some(v) = emb.docs(&[&new.claim], memory_embed::PATIENT).ok().and_then(|v| v.into_iter().next().flatten()) {
            vectors.insert(new_id.to_string(), v);
            keep_vectors(store.save_vectors(emb.model(), &vectors, &[new_id.to_string()]));
        }
    }
    let ctx = LinkCtx { new, graph: &sg, vectors: &vectors, hints: &hints };
    // write-time = cheap only (explicit-supersede hint). The LLM judge + proximity run in the
    // deliberate `mem consolidate` pass, off the write hot path.
    let proposals = Orchestrator::with_defaults().run(&ctx, &[Cadence::OnWrite]);
    // What the author named and didn't get to replace: decisions of the user's (`heed_user`).
    let named = |id: &str| hints.iter().any(|h| h.target_ref == id);
    let (kept, replaced): (Vec<&LinkProposal>, Vec<&LinkProposal>) =
        proposals.iter().filter(|p| named(&p.object) && matches!(p.kind, EdgeKind::Attacks | EdgeKind::Supersedes)).partition(|p| p.kind == EdgeKind::Attacks);
    if !hints.is_empty() {
        ev.set("replaced", replaced.iter().map(|p| p.object.clone()).collect::<Vec<_>>());
    }
    let kept = kept.iter().filter_map(|p| sg.by_id(&p.object)).map(|b| sg.name(b).to_string()).collect();
    (Consolidator::commit(dir, &proposals, scope), kept)
}

/// `mem consolidate [--limit N] [--fg]` — the deliberate REM pass: embed in-scope beliefs, run
/// proximity + the LLM judge over the most recent N, commit the edges they propose. DETACHES by
/// default (minutes of LLM work on CPU shouldn't hold the terminal): the pass runs as the same
/// locked/instrumented background job as the worker tier, and the result surfaces on the next
/// `recall`/`ask`. `--fg` (or a disabled background tier) keeps the synchronous inline path.
fn cmd_consolidate(limit: usize, fg: bool) {
    let dir = store_dir();
    let scopes = active_scopes();

    if !fg && worker::background_allowed() {
        match worker::spawn_consolidate(&dir, limit) {
            Ok(()) => {
                println!(
                    "consolidating up to {limit} belief(s) in the background — the result surfaces on your next `mem recall`/`mem ask`."
                );
                println!(
                    "watch live:  tail -f {}   ·   run inline instead:  mem consolidate --fg",
                    dir.join(".worker.log").display()
                );
                return;
            }
            Err(e) => eprintln!("(couldn't detach: {e}; running inline)"),
        }
    }

    // Inline path — same bookkeeping as a background run: metered into the ledger, and the
    // pending-write backlog this pass covers is drained so the worker tier doesn't redo it.
    let claimed = worker::pending_writes(&dir);
    let mut metric = worker::Metric {
        job: "consolidate".into(),
        trigger: "cli-fg".into(),
        scopes: scopes.join("+"),
        pending: claimed,
        ok: true,
        ..worker::Metric::default()
    };
    let meter = worker::Meter::start();
    let result = consolidate_pass(&dir, &scopes, limit);
    let mut did_work = false;
    match &result {
        Err(e) => {
            metric.ok = false;
            metric.error = e.clone();
        }
        Ok((n, total, n_review)) => {
            did_work = *n > 0;
            metric.targets = *n as u64;
            metric.new_edges = *total as u64;
            metric.review = *n_review as u64;
        }
    }
    meter.finish(&mut metric);
    worker::append_metric(&dir, &metric);
    worker::finish_foreground_pass(&dir, claimed, did_work);

    match result {
        Err(e) => eprintln!("consolidate failed: {e}"),
        // 0 targets with a real limit = empty scope; `--limit 0` falls through to the normal
        // report (0 consolidated + the review nudge), as before the pass extraction.
        Ok((0, _, _)) if limit > 0 => println!("Nothing to consolidate in scope ({}).", scopes.join(", ")),
        Ok((n, total, n_review)) => {
            println!("consolidated {n} belief(s); drew {total} new edge(s)");
            // Same honesty affordance as the worker path: the drained backlog was bigger than
            // this pass covered, and later passes will NOT revisit the tail (newest-first, no
            // cursor) — name the command that does.
            if n > 0 && claimed > n as u64 {
                println!("(covered the newest {n} of a {claimed}-write backlog — cover the rest: mem consolidate --limit {claimed})");
            }
            // Frontier-review nudge: the judge emits supports/refines but can't safely tell a
            // justification (depends_on) from corroboration — hand candidates to the frontier agent.
            if n_review > 0 {
                println!("⚑ {n_review} edge(s) flagged for frontier review — run `mem review` to adjudicate (candidate depends_on).");
            }
        }
    }
}

/// The consolidation pass shared by `mem consolidate` and the background worker (`mem __worker`):
/// ensure embeddings, run proximity + the LLM judge over the most recent `limit` in-scope beliefs,
/// commit what they propose. `Ok((targets, new_edges, review_candidates))`; `Err` only on a hard
/// failure (the embedding backend is down). Progress goes to stderr — the worker's log.
fn consolidate_pass(dir: &PathBuf, scopes: &[String], limit: usize) -> Result<(usize, usize, usize), String> {
    let mut g = match memory_store::load(dir) {
        Ok(g) => g,
        Err(_) => return Ok((0, 0, 0)),
    };
    memory_store::date_copies(&*memory_store::open(dir), &mut g)?;
    let sg = strict_graph(&g, scopes);
    let content: Vec<&Belief> = sg.content().collect();
    if content.is_empty() {
        return Ok((0, 0, 0));
    }

    // make sure every in-scope content belief has an embedding (candidate generation needs it)
    let vectors = vectors_for(dir, &content).map_err(|e| format!("embedding failed ({e})"))?;

    let judge = memory_embed::background_judge();
    // newest-first: consolidate the most recently remembered beliefs (they're the unlinked ones)
    let mut targets: Vec<&Belief> = content.iter().copied().collect();
    targets.sort_by(|a, b| b.txn_time.cmp(&a.txn_time));
    targets.truncate(limit);
    eprintln!("consolidating {} belief(s) with judge={judge} ...", targets.len());
    let orch = Orchestrator::deep();
    let mut total = 0;
    let before = memory_embed::counters();
    for t in &targets {
        let ctx = LinkCtx { new: t, graph: &sg, vectors: &vectors, hints: &[] };
        let props = orch.run(&ctx, &[Cadence::Nrem, Cadence::Rem]);
        total += Consolidator::commit(dir, &props, &belief_scope(t));
        // The linker skips a pair its judge can't answer. When nothing has answered, stop and fail
        // the pass, so the worker keeps these writes pending instead of counting them as judged.
        let d = memory_embed::counters().delta(&before);
        if d.chat_calls > 0 && d.chat_errors == d.chat_calls {
            return Err(format!("judge {judge} gave no answer ({} call(s) failed); is it installed and signed in? JUDGE_MODEL picks another", d.chat_calls));
        }
    }
    // Reload to count depends_on candidates (the edges just drawn may have created some).
    let n_review = match memory_store::load(dir) {
        Ok(g2) => {
            let sg2 = strict_graph(&g2, scopes);
            depends_on_candidates(&sg2, &sg2.defeated()).len()
        }
        Err(_) => 0,
    };
    Ok((targets.len(), total, n_review))
}


/// Link one new memory to its nearest neighbours: what `consolidate_pass` does for each of its
/// targets, reading only what is near it. For a hosted store, where every save gets its own turn.
pub(crate) fn link_one(dir: &std::path::Path, id: &str) -> Result<usize, String> {
    let store = memory_store::open(dir);
    let emb = memory_embed::Embedder::from_env();
    let own = store.around(&[id])?;
    let Some(new) = own.by_id(id) else { return Ok(0) };
    let scopes = worker::place_of(dir, new);
    let scope = context::stored_scope(store.scopes()?, &scopes);
    let (mut g, vectors) = store.near(&scope, emb.model(), id, 24)?;
    memory_store::date_copies(&*store, &mut g)?;
    if !vectors.contains_key(id) {
        return Err("not embedded yet".into());
    }
    let sg = strict_graph(&g, &scopes);
    let Some(new) = sg.by_id(id) else { return Ok(0) };
    let before = memory_embed::counters();
    let props = Orchestrator::deep().run(&LinkCtx { new, graph: &sg, vectors: &vectors, hints: &[] }, &[Cadence::Nrem, Cadence::Rem]);
    let drawn = Consolidator::commit(dir, &props, &belief_scope(new));
    // The counters are the whole server's, so another job's failure can send this one round again.
    // That costs a repeat of a few calls and never a second copy of an edge.
    let d = memory_embed::counters().delta(&before);
    if d.chat_calls > 0 && d.chat_errors == d.chat_calls {
        return Err("the judge gave no answer".into());
    }
    Ok(drawn)
}

/// `mem sweep [--limit N] [--threshold T] [--dry-run]` — the staleness sweep (V8): find beliefs
/// the store has silently outgrown and mark them superseded, WITHOUT losing history.
///
/// Automatic supersession, bounded three ways:
///   - every edge is double-verified (strict proposer + adversarial refuter — 86% measured
///     precision on the real store with claude:sonnet judges);
///   - every edge is an ordinary defeasible edge-belief (`sweep@1`): `mem forget <edge-slug>`
///     reinstates the older belief, and because verdicts live in a LEDGER
///     (`$MEMORY_DIR/.sweep-ledger.json`), a vetoed pair is never re-judged → never re-drawn;
///   - a per-run `--limit` caps LLM spend; the ledger makes repeat runs incremental.
/// `--dry-run` judges and fills the ledger but commits nothing; the next real run commits the
/// already-confirmed pairs without re-paying for judgment.
/// Judge model: `SWEEP_MODEL` > `JUDGE_MODEL` > `claude:haiku` (V8: qwen-class judges are why
/// V7's from-scratch linker failed; sweeping wants the strongest judge available).
fn cmd_sweep(limit: usize, threshold: Option<f32>, dry: bool) {
    if let Err(e) = sweep_pass(&store_dir(), &active_scopes(), limit, threshold, dry, true) {
        println!("{e}"); // benign infos (empty store, tiny scope) — stdout, like every sibling command
    }
}

/// What a sweep pass did — consumed by `cmd_sweep` and the background worker (metrics ledger:
/// judged→targets, drawn→new_edges; per-pair judge errors ride in `errors`).
pub struct SweepPassResult {
    pub judged: usize,
    pub confirmed: usize,
    pub errors: usize,
    pub drawn: usize,
    /// Pairs marked for the user to settle, because the older one is the user's own decision.
    pub clashes: usize,
    pub backlog_remaining: usize,
}

// A supersession hides the whole older belief, so both judge its main point. Asked only whether it had
// become misleading, the judge hid a page on how a system works because one detail of it had changed;
// asked whether anything in it was still useful, it kept everything (docs/design/judges.md).
const PROPOSE_SYS: &str = "You judge whether a NEWER belief makes an OLDER belief stale. First put \
the OLDER belief's main point in one sentence: what it was saved to tell someone. Then answer: \
SUPERSEDES if the newer one reports that this main point is no longer true (a gap was closed, a bug \
fixed, a plan done or dropped, a state of things changed, a mistake corrected). Its leftover details \
(test names, versions, causes, side remarks) don't keep it alive. \
PARTLY if the main point still holds and only a detail, a step, a name or one item changed. A belief \
that explains how something is built, how it works or how to do it, in several parts, is PARTLY when \
one part changed. Deciding how, where or by whom something will be done doesn't do it: a belief that \
something is missing, broken or wanted holds until the newer one says it was delivered or dropped. \
INDEPENDENT if both can be true at once, if they merely overlap in topic, or if the newer one just adds \
detail. When unsure, do not answer SUPERSEDES. Reply JSON: \
{\"main_point\":\"<one sentence>\",\"verdict\":\"SUPERSEDES\"|\"PARTLY\"|\"INDEPENDENT\",\"why\":\"<12 words>\"}";
const REFUTE_SYS: &str = "Someone claims the NEWER belief makes the OLDER one stale and that the \
older should be RETRACTED from an engineer's memory, all of it. Your job is to check that claim, \
because retracting a still-true belief destroys information. NOTES, where given, are what stands under a \
belief's headline; they show what it was saved to tell someone. Put the OLDER belief's main point in one \
sentence: what it was saved to tell someone. Answer MISLEADING if the newer one says outright, or it \
follows directly, that this main point is false today, even if side details of the older one still hold. \
Answer KEEP if the main point still holds, if the older one describes several parts, steps or rules and \
most of them still hold, if the newer one only decides how, where or by whom an open problem or wish \
will be handled without saying it was delivered or dropped, or if the newer one is about something else. Reply JSON: \
{\"main_point\":\"<one sentence>\",\"verdict\":\"KEEP\"|\"MISLEADING\",\"why\":\"<12 words>\"}";

/// What a memory saved without notes has in their place, from the CLI and from the viewer.
const NO_NOTES: [&str; 2] = ["(remembered via mem CLI)", "(remembered via the mem viewer)"];

/// `notes`: show what stands under each claim too. A headline can sound outdated while the page under it isn't.
fn sweep_ask(model: &str, sys: &str, older: &Belief, newer: &Belief, stale_word: &str, notes: bool) -> Option<SweepVerdict> {
    let day = |b: &Belief| if b.said().len() >= 10 { b.said()[..10].to_string() } else { "?".into() };
    let under = |b: &Belief, most: usize| match b.body.trim() {
        text if notes && !text.is_empty() && !NO_NOTES.contains(&text) => format!("\nNOTES: {}", text.chars().take(most).collect::<String>()),
        _ => String::new(),
    };
    let u = format!("OLDER ({}): {}{}\n\nNEWER ({}): {}{}", day(older), older.claim, under(older, 4000), day(newer), newer.claim, under(newer, 2000));
    match memory_embed::chat_json(&memory_embed::Ollama::from_env().url, model, sys, &u) {
        Ok(v) => Some(SweepVerdict {
            stale: v.get("verdict").and_then(|x| x.as_str()).unwrap_or("").eq_ignore_ascii_case(stale_word),
            why: v.get("why").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        }),
        Err(e) => {
            eprintln!("  judge error: {e}");
            None
        }
    }
}

pub(crate) fn sweep_propose(model: &str, older: &Belief, newer: &Belief) -> Option<SweepVerdict> {
    sweep_ask(model, PROPOSE_SYS, older, newer, "SUPERSEDES", false)
}

pub(crate) fn sweep_refute(model: &str, older: &Belief, newer: &Belief) -> Option<SweepVerdict> {
    sweep_ask(model, REFUTE_SYS, older, newer, "MISLEADING", true)
}

/// The sweep's two judges. A wrong verdict hides a live memory, so a stronger model than the proposer
/// checks each one (few are proposed). Whoever picks a judge of their own gets it for both, unless
/// `REFUTE_MODEL` says otherwise.
pub(crate) fn sweep_models() -> (String, String) {
    let model = std::env::var("SWEEP_MODEL").unwrap_or_else(|_| memory_embed::background_judge());
    let refute = std::env::var("REFUTE_MODEL").unwrap_or_else(|_| {
        let own = ["SWEEP_MODEL", "JUDGE_MODEL"].iter().any(|k| std::env::var_os(k).is_some());
        if own { model.clone() } else { "claude:sonnet".into() }
    });
    (model, refute)
}

/// The sweep body, callable from the CLI and the worker (narration goes to the terminal or the
/// worker log respectively). `Err` = the pass could not run at all (empty store, embeddings
/// down); per-pair judge errors are soft and reported in the result.
/// `replay_ledger`: commit confirmed-but-uncommitted pairs from a PRIOR `--dry-run`. True only
/// for a deliberate `mem sweep` — the dry-run preview/veto window belongs to the human, so the
/// background worker must never flush it (review finding: the daily piggyback would otherwise
/// commit an unreviewed preview, unbounded by its own limit).
pub fn sweep_pass(dir: &PathBuf, scopes: &[String], limit: usize, threshold: Option<f32>, dry: bool, replay_ledger: bool) -> Result<SweepPassResult, String> {
    // The embedding model's own bar, unless one is given.
    let threshold = threshold.unwrap_or(memory_embed::Embedder::from_env().tuning().near);
    let mut g = memory_store::load(dir).map_err(|_| "No memories yet.".to_string())?;
    memory_store::date_copies(&*memory_store::open(dir), &mut g)?;
    let sg = strict_graph(&g, scopes);
    let defeated = sg.defeated();
    let content: Vec<&Belief> = sg.content().collect();
    if content.len() < 2 {
        return Err("Need at least 2 current beliefs in scope to sweep.".into());
    }

    // embeddings for every in-scope content belief (candidate generation needs them)
    let vectors = vectors_for(dir, &content).map_err(|e| format!("embedding failed ({e}); can't generate sweep candidates"))?;

    // ledger: pair_key -> {verdict, why, at, committed} — judged pairs are never re-paid for,
    // and a forgotten (vetoed) sweep edge stays forgotten because its pair stays "confirmed".
    let ledger_path = dir.join(".sweep-ledger.json");
    let ledger: serde_json::Map<String, serde_json::Value> =
        std::fs::read_to_string(&ledger_path).ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
    let judged_keys: std::collections::HashSet<String> = ledger.keys().cloned().collect();

    // scan watermark: pairs where BOTH beliefs predate the last COMPLETED scan were enumerated
    // then — skipping them keeps candidate gen O(new x n) as the store grows. Two soundness
    // gates (review findings):
    //   - keyed by the ACTIVE SCOPE SET: a completed scan in repo A says nothing about repo B's
    //     pairs, so a scope-blind watermark would permanently hide B's rot;
    //   - stamped with the scan's THRESHOLD: "below threshold then → still below now" only holds
    //     when now's threshold is >= then's, so a looser sweep ignores a tighter scan's mark.
    // (The legacy bare "__scan_watermark__" key from pre-fix ledgers is deliberately unread —
    // one full re-enumeration re-covers anything it might have wrongly hidden; judged pairs are
    // still skipped via the ledger, so no LLM cost is re-paid.)
    let watermark_key = format!("__scan_watermark__|{}", scopes.join("+"));
    let watermark = ledger.get(&watermark_key)
        .filter(|v| v["rule"] == memory_consolidate::SWEEP_RULE)
        .filter(|v| {
            v.get("threshold").and_then(|x| x.as_f64()).map(|t| t as f32 <= threshold).unwrap_or(false)
        })
        .and_then(|v| v.get("at"))
        .and_then(|x| x.as_str())
        .map(String::from);
    let sweeper = Sweeper { threshold };
    let cands = sweeper.candidates(&sg, &defeated, &vectors, &judged_keys, watermark.as_deref());
    let backlog = cands.len();

    // ledger replay: confirmed-but-uncommitted pairs from a prior --dry-run commit for free
    let mut replay: Vec<memory_core::LinkProposal> = Vec::new();
    if !dry && replay_ledger {
        for (key, v) in ledger.iter() {
            if v.get("verdict").and_then(|x| x.as_str()) == Some("confirmed")
                && !v.get("committed").and_then(|x| x.as_bool()).unwrap_or(false)
            {
                let (Some(older), Some(newer)) = (key.split('|').next(), key.split('|').nth(1)) else { continue };
                if sg.by_id(older).is_none() || sg.by_id(newer).is_none() || defeated.contains(older) {
                    continue;
                }
                replay.push(memory_consolidate::heed_user(&sg, memory_core::LinkProposal {
                    kind: EdgeKind::Supersedes,
                    subject: newer.to_string(),
                    object: older.to_string(),
                    confidence: memory_core::Confidence::Strong,
                    rationale: format!(
                        "sweep: {} (from ledger; judged in a prior run)",
                        v.get("why").and_then(|x| x.as_str()).unwrap_or("confirmed stale")
                    ),
                    linker: "sweep@1".into(),
                }));
            }
        }
    }

    let (model, refute_model) = sweep_models();
    let take: Vec<_> = cands.into_iter().take(limit).collect();
    println!(
        "sweeping {} of {backlog} candidate pair(s) (cos >= {threshold:.2}) with judge={model}{}",
        take.len(),
        if dry { " [dry-run]" } else { "" }
    );

    // Verdicts are PAID (≈2 chat calls each) — the record callback flushes the ledger after
    // EVERY judgment, so a background sweep killed mid-run (laptop sleep, shutdown) keeps what
    // it already paid for; only the in-flight pair is lost (review finding: batch-at-end
    // persistence discarded a whole run's verdicts). Dry-run included — that's what makes the
    // next deliberate run free.
    let ledger_cell = std::cell::RefCell::new(ledger);
    let persist = |led: &serde_json::Map<String, serde_json::Value>| {
        if let Ok(t) = serde_json::to_string_pretty(&serde_json::Value::Object(led.clone())) {
            let _ = std::fs::write(&ledger_path, t);
        }
    };
    let (props, st) = sweeper.run(
        &sg,
        &take,
        &mut |o, n| sweep_propose(&model, o, n),
        &mut |o, n| sweep_refute(&refute_model, o, n),
        &mut |key, verdict, why| {
            let slugs = key.split('|')
                .map(|id| sg.by_id(id).map(|b| b.slug.clone()).unwrap_or_default())
                .collect::<Vec<_>>();
            match verdict {
                "confirmed" => println!("  STALE: [{}] superseded by [{}] — {why}", slugs[0], slugs[1]),
                "refuted" => println!("  kept (refuter): [{}] — {why}", slugs[0]),
                _ => {}
            }
            let mut led = ledger_cell.borrow_mut();
            led.insert(key.to_string(), serde_json::json!({
                "verdict": verdict, "why": why, "at": iso_now(), "committed": false,
            }));
            persist(&led);
        },
    );
    let mut ledger = ledger_cell.into_inner();

    let (mut drawn, mut clashes) = (0, 0);
    if dry {
        println!(
            "\ndry-run: {} pair(s) confirmed stale ({} from this run's judging); nothing committed.",
            replay.len() + props.len(), st.confirmed
        );
        println!("next: mem sweep            (commits the confirmed pairs from the ledger, free)");
    } else {
        for p in replay.iter().chain(props.iter()) {
            let scope = sg.by_id(&p.object).map(|b| belief_scope(b).to_string()).unwrap_or_else(|| "global".into());
            let n = Consolidator::commit(dir, std::slice::from_ref(p), &scope);
            if p.kind == EdgeKind::Attacks { clashes += n } else { drawn += n }
            if let Some(v) = ledger.get_mut(&Sweeper::pair_key(&p.object, &p.subject)) {
                v["committed"] = serde_json::Value::Bool(true);
            }
        }
    }
    persist(&ledger);

    println!(
        "\nswept {} pair(s): {} confirmed stale, {} independent, {} saved by the refuter, {} judge error(s)",
        st.judged, st.confirmed, st.independent, st.refuted, st.errors
    );
    if !dry {
        println!("drew {drawn} supersedes edge(s) — recall now surfaces only the current side; nothing was deleted");
        if clashes > 0 {
            println!("{clashes} more go against a decision of the user's: both sides stay, marked for the user to settle");
        }
        if drawn > 0 {
            println!("undo any of them: mem expand <old-slug> shows the edge; mem forget <edge-slug> reinstates (the veto is durable — sweep never re-judges a pair)");
        }
    }
    let remaining = backlog.saturating_sub(take.len());
    if remaining > 0 {
        println!("{remaining} candidate pair(s) still unjudged — run mem sweep again to continue");
    } else if st.errors == 0 {
        // scan complete: advance the watermark to the newest in-scope belief, so future runs
        // only enumerate pairs involving beliefs newer than this moment.
        let newest = sg.content().map(|b| b.txn_time.clone()).max().unwrap_or_default();
        if !newest.is_empty() {
            ledger.insert(watermark_key.clone(), serde_json::json!({"at": newest, "threshold": threshold, "rule": memory_consolidate::SWEEP_RULE}));
            persist(&ledger);
        }
    }
    Ok(SweepPassResult {
        judged: st.judged,
        confirmed: st.confirmed,
        errors: st.errors,
        drawn,
        clashes,
        backlog_remaining: remaining,
    })
}

/// `mem reduce [--dry-run]` — the deterministic duplicate-collapse pass. A SURFACING-stage HIDE,
/// NOT a frontier defeat: a duplicate isn't false, just redundant, so the `same-as` edges it
/// commits fold the DISPLAY at recall while every member stays current/durable/relivable. Reuses
/// the Linker's existing edges (re-gated on embedding similarity) rather than re-clustering; each
/// fold is committed in the MEMBER's own scope (like forget/promote) so a branch-local duplicate
/// stays branch-local.
fn cmd_reduce(dry_run: bool) {
    let dir = store_dir();
    let scopes = active_scopes();
    let g = match memory_store::load(&dir) {
        Ok(g) => g,
        Err(_) => { println!("No memories yet."); return; }
    };
    let sg = strict_graph(&g, &scopes);
    let current = sg.current_content(&sg.defeated());
    if current.len() < 2 {
        println!("Need at least 2 current beliefs in scope to reduce.");
        return;
    }

    // Ensure every current content belief has an embedding to back the re-gate `sim` closure
    // (the byte-identical-claim signal needs none, but the edge-reuse signal does).
    // Degrade gracefully: without embeddings the edge-reuse signal can't re-gate, but the
    // byte-identical-claim signal still collapses exact duplicates.
    let vectors = vectors_for(&dir, &current).unwrap_or_else(|e| {
        eprintln!("(no embeddings: {e}; reducing on identical claims only)");
        memory_store::open(&dir).vectors(memory_embed::Embedder::from_env().model())
    });
    let sim = |a: &str, b: &str| -> Option<f32> {
        match (vectors.get(a), vectors.get(b)) {
            (Some(va), Some(vb)) => Some(cosine(va, vb)),
            _ => None,
        }
    };

    let proposals = Reducer::default().reduce(&sg, &sim);
    if proposals.is_empty() {
        println!("No duplicates to collapse in scope ({}).", scopes.join(", "));
        return;
    }
    let slug_of = |id: &str| sg.by_id(id).map(|b| sg.name(b).to_string());

    if dry_run {
        for p in &proposals {
            let m = slug_of(&p.subject).unwrap_or_else(|| p.subject.clone());
            let r = slug_of(&p.object).unwrap_or_else(|| p.object.clone());
            println!("would collapse [{m}] → [{r}]");
        }
        println!("dry-run: {} fold(s) would collapse into their representatives.", proposals.len());
        return;
    }

    // Commit each fold in the MEMBER's (subject's) own scope, like forget/promote.
    let mut folded = 0usize;
    for p in &proposals {
        let scope = sg
            .by_id(&p.subject)
            .map(|b| belief_scope(b).to_string())
            .unwrap_or_else(|| "global".into());
        folded += Consolidator::commit(&dir, std::slice::from_ref(p), &scope);
    }
    println!(
        "collapsed {folded} duplicate(s) into their representative(s) — recall now folds them (files kept; frontier untouched)."
    );
}

/// `mem dream [--limit N]` — the REM/novelty pass (an observability artifact, separate from
/// `mem consolidate`). Probes the most-unrelated pairs for non-obvious bridges, caches every
/// probe — including non-results — in a JSONL ledger so budget isn't re-burned, commits the rare
/// bridges as non-defeating `analogous` edges, and reports the BRIDGE RATE.
fn cmd_dream(limit: usize) {
    let dir = store_dir();
    let scopes = active_scopes();
    // Metered like every other pass; a deliberate dream also resets the worker's weekly cadence.
    let mut metric = worker::Metric {
        job: "dream".into(),
        trigger: "cli-fg".into(),
        scopes: scopes.join("+"),
        ok: true,
        ..worker::Metric::default()
    };
    let meter = worker::Meter::start();
    let result = dream_pass(&dir, &scopes, limit);
    match &result {
        Err(e) => {
            metric.ok = false;
            metric.error = e.clone();
        }
        Ok(o) => {
            metric.targets = o.targets as u64;
            metric.probes = o.recorded as u64;
            metric.bridges = o.drawn as u64;
        }
    }
    meter.finish(&mut metric);
    worker::append_metric(&dir, &metric);
    if matches!(&result, Ok(o) if o.targets > 0) {
        worker::note_foreground_dream(&dir);
    }
    match result {
        Err(e) => eprintln!("{e}; can't dream"),
        // 0 targets with a real limit = too few beliefs; `--limit 0` still reports the rate.
        Ok(o) if o.targets == 0 && limit > 0 => println!("Need at least 2 beliefs in scope to dream."),
        Ok(o) => {
            let rate = if o.attempts > 0 { o.bridges as f32 / o.attempts as f32 * 100.0 } else { 0.0 };
            println!("bridge rate: {rate:.1}% ({}/{} far pairs ever bridged)", o.bridges, o.attempts);
            if o.drawn > 0 {
                println!("\n{} new cross-domain bridge(s):", o.drawn);
                for p in &o.props {
                    println!("  • {}", p.rationale);
                }
            } else {
                println!("no new bridges this pass ({} probe(s) recorded as earned-unrelated).", o.recorded);
            }
        }
    }
}

/// What one dream pass did — the CLI prints the full report, the worker a one-line summary.
struct DreamOutcome {
    targets: usize,
    drawn: usize,
    recorded: usize,
    attempts: u64,
    bridges: u64,
    props: Vec<LinkProposal>,
}

/// The REM/novelty pass shared by `mem dream` and the background worker: probe the most-unrelated
/// pairs for bridges, persist every probe to the ledger, commit the rare bridges. `targets == 0`
/// means the scope held fewer than 2 beliefs OR the caller passed `limit == 0` (callers that care
/// distinguish on their own limit); `Err` only when the embedding backend is down.
fn dream_pass(dir: &PathBuf, scopes: &[String], limit: usize) -> Result<DreamOutcome, String> {
    let none = |targets| DreamOutcome { targets, drawn: 0, recorded: 0, attempts: 0, bridges: 0, props: Vec::new() };
    let g = match memory_store::load(dir) {
        Ok(g) => g,
        Err(_) => return Ok(none(0)),
    };
    let sg = strict_graph(&g, scopes);
    let content: Vec<&Belief> = sg.content().collect();
    if content.len() < 2 {
        return Ok(none(0));
    }

    // novelty needs an embedding for every in-scope belief (it's distance-driven).
    let vectors = vectors_for(dir, &content).map_err(|e| format!("embedding failed ({e})"))?;

    let (probed, attempts0, bridges0) = load_probes(dir);
    // spread coverage: oldest beliefs first (newest get linked by NREM/REM consolidate already).
    let mut targets: Vec<&Belief> = content.clone();
    targets.sort_by(|a, b| a.txn_time.cmp(&b.txn_time));
    targets.truncate(limit);

    eprintln!("dreaming over {} belief(s) ...", targets.len());
    let dreamer = NoveltyDreamer::from_env();
    let (props, records) = dreamer.dream(&targets, &sg, &vectors, &probed);
    append_probes(dir, &records);
    let attempts = attempts0 + records.len() as u64;
    let bridges = bridges0 + records.iter().filter(|r| r.bridged).count() as u64;
    let drawn = Consolidator::commit(dir, &props, &write_scope(false));
    Ok(DreamOutcome { targets: targets.len(), drawn, recorded: records.len(), attempts, bridges, props })
}

/// A candidate justification the cheap judge couldn't safely adjudicate: an in-force
/// `supports`/`refines` edge from a DERIVATION (subject directness inferred/reduced) to an older
/// belief — it MIGHT be a true JTMS `depends_on`, but only a frontier agent should make that call
/// (V5: a false depends_on wrongly retracts; qwen-7b won't author it). Surfaced by `mem review`.
struct ReviewCandidate {
    subject: String,
    object: String,
    kind: String,
}

/// Derived (not stored): the depends_on candidates on the current frontier. A pair already carrying
/// an in-force `depends_on` is skipped (already adjudicated). "the layout is never the storage."
fn depends_on_candidates(g: &Graph, defeated: &std::collections::HashSet<String>) -> Vec<ReviewCandidate> {
    use std::collections::HashSet;
    // pairs already adjudicated as depends_on → skip
    let mut adjudicated: HashSet<(String, String)> = HashSet::new();
    for (b, r) in g.relations() {
        if !defeated.contains(&b.id) && matches!(r.kind, EdgeKind::DependsOn) {
            adjudicated.insert((r.subject.clone(), r.object.clone()));
        }
    }
    let mut out = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for (b, r) in g.relations() {
        if defeated.contains(&b.id) {
            continue; // edge must be in force
        }
        if !matches!(r.kind, EdgeKind::Supports | EdgeKind::Refines) {
            continue;
        }
        // subject = the dependent; it must be a current DERIVATION (inferred/reduced), not a
        // directly-observed `stated` fact (those are independently grounded — V5).
        let Some(subj) = g.by_id(&r.subject) else { continue };
        if defeated.contains(&subj.id) || !matches!(subj.directness.as_str(), "inferred" | "reduced") {
            continue;
        }
        if g.by_id(&r.object).map_or(true, |o| defeated.contains(&o.id)) {
            continue; // object (the ground) must be current
        }
        let key = (r.subject.clone(), r.object.clone());
        if adjudicated.contains(&key) || !seen.insert(key) {
            continue;
        }
        out.push(ReviewCandidate { subject: r.subject.clone(), object: r.object.clone(), kind: r.kind.as_str().to_string() });
    }
    out
}

/// `mem review [--limit N]` — surface edges flagged for FRONTIER adjudication. The cheap local judge
/// (qwen) emits `supports`/`refines`; it cannot reliably tell a JTMS justification (`depends_on`) from
/// corroboration (measured). So this lists the candidate justifications and hands them to the
/// consumer of the tool — a Claude Code session is the MAXIMUM judge, adjudicating on demand and
/// authoring a durable edge with `mem link`. Pure derived view; nothing is written.
fn cmd_review(limit: usize) {
    let dir = store_dir();
    let scopes = active_scopes();
    let g = match memory_store::load(&dir) {
        Ok(g) => g,
        Err(_) => { println!("No memories yet."); return; }
    };
    let sg = strict_graph(&g, &scopes);
    let defeated = sg.defeated();
    let mut cands = depends_on_candidates(&sg, &defeated);
    if cands.is_empty() {
        println!("Nothing flagged for review in scope ({}).", scopes.join(", "));
        return;
    }
    let total = cands.len();
    cands.truncate(limit);
    // Optional local-model annotation (safe — never commits): if DEPENDS_MODEL is set, ask it whether
    // each candidate is a true dependency so the frontier agent can prioritize. A high-recall model
    // (gemma2:9b) is the right tool here BECAUSE its false positives are just review items a human
    // rejects — the opposite of using it to auto-author edges (measured unsafe: 1/4 specificity).
    let depends_model = std::env::var("DEPENDS_MODEL").ok().filter(|s| !s.trim().is_empty());
    let oll = memory_embed::Ollama::from_env();
    if depends_model.is_some() {
        eprintln!("annotating {} candidate(s) with {} ...", cands.len(), depends_model.as_deref().unwrap());
    }
    println!(
        "{total} edge(s) flagged for frontier review — candidate justifications (is this a true depends_on?):\n"
    );
    for c in &cands {
        let (subj, obj) = (sg.by_id(&c.subject), sg.by_id(&c.object));
        let (ss, sc, sd) = subj.map(|b| (sg.name(b), b.claim.as_str(), b.directness.as_str())).unwrap_or(("?", "?", "?"));
        let (os, oc) = obj.map(|b| (sg.name(b), b.claim.as_str())).unwrap_or(("?", "?"));
        let hint = match &depends_model {
            Some(m) => match memory_consolidate::model_thinks_depends(&oll.url, m, sc, oc) {
                Some(true) => "   🤖 model: LIKELY depends — prioritize",
                Some(false) => "   🤖 model: probably corroboration",
                None => "",
            },
            None => "",
        };
        println!("• [{ss}] --{}--> [{os}]{hint}", c.kind);
        println!("    derivation (d={sd}): {}", truncate(sc, 100));
        println!("    ground:           {}", truncate(oc, 100));
        println!("    if [{ss}] holds ONLY because [{os}] is true (it collapses if [{os}] is withdrawn), author it:");
        println!("      mem link {ss} depends_on {os} --rationale \"<why it depends>\"");
        println!();
    }
    if total > cands.len() {
        println!("… {} more (raise --limit).", total - cands.len());
    }
    println!(
        "Adjudicate as a frontier agent: confirm a true JTMS dependency with `mem link … depends_on …`; \
         leave plain corroboration as-is. Authored edges are DURABLE (a re-link never overwrites them)."
    );
}

/// `mem link <subject-ref> <kind> <object-ref> [--rationale R]` — author a DURABLE edge by hand
/// (a frontier agent or human adjudicating). Routed through the Consolidator (the sole edge writer),
/// authored as `frontier@1` so it is NOT a regenerable machine edge — an unattended re-link links
/// AROUND it and never overwrites it (human/frontier edges are anchors, §edge-assignment). The
/// primary use is closing a `mem review` candidate into a real `depends_on`.
fn cmd_link(subject_ref: String, kind_str: String, object_ref: String, rationale: String) {

    let kind = EdgeKind::parse(&kind_str);
    // self-provenance never reifies; a hand-authored derived_from makes no sense here.
    if matches!(kind, EdgeKind::DerivedFrom) {
        eprintln!("derived_from is inline self-provenance — not authorable as an edge");
        std::process::exit(2);
    }

    let dir = store_dir();
    let scopes = active_scopes();
    let g = match memory_store::open(&dir).around(&[&subject_ref, &object_ref]) {
        Ok(g) => g,
        Err(_) => { println!("No memories yet."); return; }
    };
    let sg = scoped_graph(&g, &scopes);
    let (Some(subject), Some(object)) = (sg.resolve_ref(&subject_ref), sg.resolve_ref(&object_ref)) else {
        for m in [&subject_ref, &object_ref].into_iter().filter_map(|r| shared_name(&sg, r, "link")) {
            eprintln!("{m}");
        }
        eprintln!(
            "could not resolve {}{} in scope ({})",
            if sg.resolve_ref(&subject_ref).is_none() { format!("subject '{subject_ref}'") } else { String::new() },
            if sg.resolve_ref(&object_ref).is_none() { format!(" object '{object_ref}'") } else { String::new() },
            scopes.join(", ")
        );
        std::process::exit(2);
    };
    if subject == object {
        eprintln!("subject and object are the same belief — nothing to link");
        std::process::exit(2);
    }

    let scope = sg.by_id(&subject).map(|b| belief_scope(b).to_string()).unwrap_or_else(|| "global".into());
    let proposal = LinkProposal {
        kind: kind.clone(),
        subject,
        object,
        confidence: Confidence::Strong,
        rationale: if rationale.trim().is_empty() {
            "frontier adjudication".into()
        } else {
            format!("frontier adjudication: {}", rationale.trim())
        },
        linker: "frontier@1".into(), // durable: not a regenerable machine edge
    };
    match Consolidator::commit(&dir, std::slice::from_ref(&proposal), &scope) {
        0 => println!("[{subject_ref}] --{}--> [{object_ref}] already linked.", kind.as_str()),
        _ => {
            println!(
                "linked [{subject_ref}] --{}--> [{object_ref}] in scope={scope} (durable; authored by frontier@1).",
                kind.as_str()
            );
            // Explain the consequence + point onward, so the loop is legible without docs.
            match kind {
                EdgeKind::DependsOn => println!(
                    "→ [{subject_ref}] now retracts automatically if [{object_ref}] is withdrawn (JTMS). Check: mem recall \"{subject_ref}\""
                ),
                EdgeKind::Other(ref s) if s == "blocked_on" => println!(
                    "→ if [{object_ref}] is later retracted (the constraint lifts), [{subject_ref}] resurfaces in: mem debt"
                ),
                _ => {}
            }
        }
    }
}

/// `mem debt [<query>]` — the known-debt query (§3b): "what's hacky / known-deficient around here
/// that I shouldn't rely on or should fix?" Lists CURRENT beliefs carrying a deficiency envelope,
/// highest severity first; an optional <query> filters semantically. RESURFACE (N5): a debt whose
/// `blocked_on` edge points at a now-DEFEATED belief — its forcing constraint was lifted/retracted —
/// is flagged ⚠, the structural trigger to rework it. Deterministic; no LLM.
fn cmd_debt(query: String) {
    let dir = store_dir();
    let scopes = active_scopes();
    let g = match memory_store::load(&dir) {
        Ok(g) => g,
        Err(_) => { println!("No memories yet."); return; }
    };
    let sg = scoped_graph(&g, &scopes);
    let defeated = sg.defeated();
    let mut debts: Vec<&Belief> =
        sg.current_content(&defeated).into_iter().filter(|b| b.deficiency.is_some()).collect();
    if debts.is_empty() {
        println!("No known-debt beliefs in scope ({}).", scopes.join(", "));
        return;
    }
    // optional semantic filter (graceful: if embeddings are missing, show everything)
    if !query.trim().is_empty() {
        if let Ok((hits, _)) = rank(&dir, &debts, query.trim(), keyword_share(), || embed_query(query.trim())) {
            let order: Vec<String> = hits.into_iter().map(|(id, _, _, _)| id).collect();
            debts.retain(|b| order.contains(&b.id));
            debts.sort_by_key(|b| order.iter().position(|id| id == &b.id).unwrap_or(usize::MAX));
            debts.truncate(8);
        }
    }
    // severity-first (high → medium → low), then most-recent.
    let sev_rank = |b: &Belief| match b.deficiency.as_ref().map(|d| d.severity.as_str()) {
        Some("high") => 0,
        Some("medium") => 1,
        _ => 2,
    };
    if query.trim().is_empty() {
        debts.sort_by(|a, b| sev_rank(a).cmp(&sev_rank(b)).then(b.txn_time.cmp(&a.txn_time)));
    }
    let adj = sg.adjacency(&defeated);
    println!("{} known-debt belief(s) [{}]:\n", debts.len(), scopes.join("+"));
    let mut any_resurfaced = false;
    for b in &debts {
        let d = b.deficiency.as_ref().unwrap();
        // resurface: an outgoing `blocked_on` edge whose target (the constraint) is now defeated.
        let resurfaced: Vec<String> = adj
            .get(&b.id)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
            .iter()
            .filter(|r| r.kind == EdgeKind::Other("blocked_on".into()) && r.subject == b.id)
            .filter(|r| defeated.contains(&r.object))
            .filter_map(|r| sg.by_id(&r.object).map(|x| x.slug.clone()))
            .collect();
        println!("• [{}] [{}] {}", d.severity, sg.name(b), truncate(&b.claim, 90));
        println!("    forcing: {}", d.forcing_constraint);
        if let Some(rw) = &d.revisit_when {
            println!("    revisit: {rw}");
        }
        if !resurfaced.is_empty() {
            any_resurfaced = true;
            println!("    ⚠ RESURFACED — constraint lifted ([{}] retracted); time to rework", resurfaced.join("], ["));
        }
    }
    if any_resurfaced {
        println!(
            "\n⚠ a RESURFACED debt's forcing constraint has lifted. After reworking the code, retire the debt:\n  mem remember \"<the new, fixed state>\" --supersedes <slug>     (or  mem forget <slug>  if simply gone)"
        );
    } else {
        println!("\n(drill into any debt: mem expand <slug>)");
    }
}

/// Tier-0 onboarding: deterministic git-history harvest → lead files for the eyeball pass.
/// Writes OUTSIDE any repo by default (the data dir), so private-repo leads can't end up
/// committed by accident. Leads are candidates, not beliefs — nothing touches the store.
fn cmd_onboard(repo: PathBuf, out: Option<PathBuf>, top: usize, escalate: usize, tier2: bool, commit: bool) {
    let now_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let h = match memory_onboard::harvest(&repo, now_epoch) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("onboard failed: {e}");
            std::process::exit(1);
        }
    };
    let out_dir = out.unwrap_or_else(|| {
        store_dir().parent().map(|p| p.to_path_buf()).unwrap_or_else(store_dir).join("onboard").join(&h.repo_id)
    });
    if let Err(e) = std::fs::create_dir_all(&out_dir) {
        eprintln!("can't create {}: {e}", out_dir.display());
        std::process::exit(1);
    }
    let json_path = out_dir.join("leads.json");
    let md_path = out_dir.join("leads.md");
    let _ = std::fs::write(&json_path, memory_onboard::leads_json(&h));
    let _ = std::fs::write(&md_path, memory_onboard::leads_md(&h, top));

    use memory_onboard::LeadKind;
    println!(
        "{}: {} commits → {} leads ({} reinstate, {} revert, {} rationale, {} debt, {} doc)",
        h.repo_id,
        h.commits_scanned,
        h.leads.len(),
        h.count(LeadKind::Reinstate),
        h.count(LeadKind::Revert),
        h.count(LeadKind::Rationale),
        h.count(LeadKind::Debt),
        h.count(LeadKind::Doc),
    );
    println!("report: {}", md_path.display());
    println!("full:   {}", json_path.display());
    if escalate == 0 && !commit {
        println!(
            "\nNext → skim the report, then draft beliefs from the leads:\n  mem onboard {} --escalate 30 --tier2   (--tier2 adds §3b debt envelopes to kludge leads)",
            repo.display()
        );
    }

    // tier 1 (opt-in): the judge model drafts a claim per selected lead, or rejects it as noise
    if escalate > 0 {
        let url = std::env::var("OLLAMA_URL").unwrap_or_else(|_| "http://localhost:11434".into());
        let model = std::env::var("JUDGE_MODEL").unwrap_or_else(|_| "qwen2.5:7b".into());
        let picked = memory_onboard::select_for_escalation(&h.leads, escalate);
        eprintln!("escalating {} lead(s) through {model} ...", picked.len());
        // Tier-2 model: a stronger/extractive model for the deficiency structure (gemma2:9b is a
        // good fit — extraction wants recall, and this is NOT the dangerous depends_on judgment).
        let tier2_model = std::env::var("TIER2_MODEL").unwrap_or_else(|_| model.clone());
        let mut drafts = Vec::new();
        let mut failed = 0;
        let mut enriched = 0;
        for (i, lead) in picked.iter().enumerate() {
            match memory_onboard::escalate_lead(&repo, lead, &url, &model) {
                Ok(mut d) => {
                    // TIER 2: for kept DEBT-shaped drafts, extract the deficiency envelope (§3b).
                    if tier2 && d.keep && d.shape == "debt" {
                        memory_onboard::enrich_deficiency(&repo, &mut d, &url, &tier2_model);
                        if !d.def_forcing.is_empty() {
                            enriched += 1;
                        }
                    }
                    drafts.push(d);
                }
                Err(e) => {
                    failed += 1;
                    eprintln!("  lead {} failed: {e}", i + 1);
                }
            }
            eprint!("\r  {}/{}", i + 1, picked.len());
        }
        eprintln!();
        if tier2 {
            eprintln!("tier 2: {enriched} debt draft(s) given a deficiency envelope ({tier2_model})");
        }
        let kept = drafts.iter().filter(|d| d.keep && !d.claim.is_empty()).count();
        let dj = out_dir.join("drafts.json");
        let dm = out_dir.join("drafts.md");
        let _ = std::fs::write(&dj, memory_onboard::drafts_json(&h.repo_id, &model, &drafts));
        let _ = std::fs::write(&dm, memory_onboard::drafts_md(&h.repo_id, &model, &drafts));
        println!(
            "tier 1: {} drafted, {} kept, {} rejected as noise{}",
            drafts.len(),
            kept,
            drafts.len() - kept,
            if failed > 0 { format!(", {failed} failed") } else { String::new() }
        );
        println!("drafts: {}", dm.display());
        println!(
            "\nNext → review {} and DELETE any junk drafts from {} (commit reads the reviewed JSON), then store the keepers:\n  mem onboard {} --commit",
            dm.display(),
            dj.display(),
            repo.display()
        );
    }

    // commit: kept drafts (from the REVIEWED drafts.json — delete bad lines first) become
    // beliefs in repo canon. Low source_weight + directness:inferred mark them as a cheap
    // model's reading of evidence, not gospel; the frontier treats them accordingly.
    if commit {
        let drafts_path = out_dir.join("drafts.json");
        let kept = match memory_onboard::load_kept_drafts(&drafts_path) {
            Ok(k) => k,
            Err(e) => {
                eprintln!("commit failed: {e} (run with --escalate first)");
                std::process::exit(1);
            }
        };
        let model = std::env::var("JUDGE_MODEL").unwrap_or_else(|_| "qwen2.5:7b".into());
        let dir = store_dir();
        let scope = format!("repo:{}", h.repo_id); // onboarded knowledge is repo canon
        let txn = iso_now();
        let (mut written, mut skipped) = (0, 0);
        let store = memory_store::open(&dir);
        for d in &kept {
            // deterministic id (no txn): re-running --commit is a no-op per claim
            let id = content_id(&format!("onboard|{scope}|{}", d.claim));
            match store.put(&id, &onboard_belief_md(&id, &scope, d, &model, &txn)) {
                Ok(true) => written += 1,
                Ok(false) => skipped += 1,
                Err(e) => eprintln!("couldn't store {id}: {e}"),
            }
        }
        println!("committed {written} onboarded belief(s) into scope={scope} ({skipped} already present)");
        if written > 0 {
            println!(
                "\nNext → use them:  mem recall \"<topic>\"   ·   mem debt   (known-debt)   ·   mem consolidate   (link them into the graph)"
            );
        }
        worker::note_writes_and_kick(&dir, written);
    }
}

/// Belief file for one kept draft. Differs from `belief_md` where it must: the author is the
/// judge MODEL (not the cli), directness is `inferred` (a model's reading of evidence, not a
/// stated fact), source_weight is conservative, and the lead's refs + evidence ride along.
fn onboard_belief_md(id: &str, scope: &str, d: &memory_onboard::Draft, model: &str, txn: &str) -> String {
    let line = memory_core::one_line;
    let mut fm = String::new();
    fm.push_str("---\n");
    fm.push_str(&format!("id: {id}\n"));
    fm.push_str(&format!("slug: {}\n", slugify(&d.claim)));
    fm.push_str(&format!("scope: {scope}\n"));
    fm.push_str("claim:\n  kind: text\n  text: >-\n");
    fm.push_str(&format!("    {}\n", line(&d.claim)));
    fm.push_str(&format!("author:\n  kind: agent\n  id: {model}\n"));
    fm.push_str(&format!("provenance:\n  txn_time: {txn}\n  valid_time: null\n"));
    fm.push_str("  source:\n    kind: onboard\n    session: tier1\n    turn: 0\n");
    if d.lead.refs.is_empty() {
        fm.push_str("  refs: []\n");
    } else {
        fm.push_str("  refs:\n");
        for r in &d.lead.refs {
            fm.push_str(&format!("    - {}\n", line(r)));
        }
    }
    fm.push_str("  derived_from: []\n");
    push_received(&mut fm, &Author::cli().received);
    fm.push_str(&format!(
        "confidence:\n  directness: inferred\n  observation_count: 1\n  source_weight: 0.5\n  asserted: {:.2}\n",
        d.asserted
    ));
    // Mined from this repo's history: repo knowledge, shareable with the team that owns the repo.
    fm.push_str(&format!("aspects:\n  grounding: mined\n  generality: repo\n  audience: team\n  tagged_by: onboard:{model}\n"));
    // TIER-2 deficiency envelope (§3b): emitted only for debt drafts that yielded a forcing
    // constraint. Orthogonal to confidence — this belief is true AND a known compromise.
    if !d.def_forcing.is_empty() {
        let sev = if d.def_severity.is_empty() { "medium" } else { &d.def_severity };
        fm.push_str(&format!("deficiency:\n  severity: {sev}\n  forcing_constraint: {}\n", line(&d.def_forcing)));
        match &d.def_revisit {
            Some(rw) => fm.push_str(&format!("  revisit_when: {}\n", line(rw))),
            None => fm.push_str("  revisit_when: null\n"),
        }
    }
    fm.push_str("edges: []\ncoord: null\n---\n\n");
    fm.push_str(&format!("{}\n\nLead: {} ({})\n", d.why, d.lead.title, d.lead.date));
    if !d.lead.evidence.is_empty() {
        fm.push_str(&format!("\nEvidence:\n{}\n", d.lead.evidence));
    }
    fm
}

// --- novelty ledger (the negative-result cache + bridge-rate counters), JSONL sidecar ----

const NOVELTY_LEDGER: &str = "novelty-probes.jsonl";

/// Load the probed-pair set (for skipping) + cumulative (attempts, bridges) for the metric.
fn load_probes(dir: &PathBuf) -> (std::collections::HashSet<String>, u64, u64) {
    let mut set = std::collections::HashSet::new();
    let (mut attempts, mut bridges) = (0u64, 0u64);
    if let Ok(text) = memory_store::side(dir).lines(NOVELTY_LEDGER) {
        for line in text.lines() {
            if let (Some(a), Some(b)) = (jget(line, "\"a\":\""), jget(line, "\"b\":\"")) {
                set.insert(novelty_pair_key(&a, &b));
                attempts += 1;
                if line.contains("\"bridged\":true") {
                    bridges += 1;
                }
            }
        }
    }
    (set, attempts, bridges)
}

fn append_probes(dir: &PathBuf, records: &[ProbeRecord]) {
    if records.is_empty() {
        return;
    }
    let mut buf = String::new();
    for r in records {
        let ins = r.insight.replace('\\', " ").replace('"', "'").replace('\n', " ");
        buf.push_str(&format!(
            "{{\"a\":\"{}\",\"b\":\"{}\",\"sim\":{:.3},\"bridged\":{},\"insight\":\"{ins}\",\"at\":\"{}\"}}\n",
            r.a, r.b, r.sim, r.bridged, r.at
        ));
    }
    let _ = memory_store::side(dir).append(NOVELTY_LEDGER, &buf);
}

fn jget(line: &str, marker: &str) -> Option<String> {
    let start = line.find(marker)? + marker.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// Read a BARE (unquoted) JSON number after `marker` (e.g. `"sim":` → 0.595). `jget` only reads
/// quoted strings; this stops at the first `,` or `}` and parses the value.
fn jget_num(line: &str, marker: &str) -> Option<f32> {
    let start = line.find(marker)? + marker.len();
    let rest = &line[start..];
    let end = rest.find([',', '}']).unwrap_or(rest.len());
    rest[..end].trim().parse().ok()
}

/// Bridge insights authored by `mem dream`: pairkey → (insight, sim), only for `bridged:true`
/// probes that carry a non-empty insight. Keyed by `novelty_pair_key` (belief-id pair).
fn load_bridge_insights(dir: &PathBuf) -> HashMap<String, (String, f32)> {
    let mut out = HashMap::new();
    if let Ok(text) = memory_store::side(dir).lines(NOVELTY_LEDGER) {
        for line in text.lines() {
            if !line.contains("\"bridged\":true") {
                continue;
            }
            let (Some(a), Some(b)) = (jget(line, "\"a\":\""), jget(line, "\"b\":\"")) else { continue };
            let insight = jget(line, "\"insight\":\"").unwrap_or_default();
            if insight.trim().is_empty() {
                continue;
            }
            let sim = jget_num(line, "\"sim\":").unwrap_or(1.0);
            out.insert(novelty_pair_key(&a, &b), (insight, sim));
        }
    }
    out
}

// --- ranking ---------------------------------------------------------------------------

type Hit = (String, String, String, Option<f32>); // (id, slug, claim, score)

/// Hits as they are shown: each under a name that leads back to it (`Graph::name`).
fn by_name(g: &Graph, mut hits: Vec<Hit>) -> Vec<Hit> {
    for h in &mut hits {
        if let Some(b) = g.by_id(&h.0) {
            h.1 = g.name(b).to_string();
        }
    }
    hits
}

/// Vectors are a cache: failing to save them costs another embedding later, nothing else.
fn keep_vectors(saved: Result<(), String>) {
    if let Err(e) = saved {
        eprintln!("(couldn't save vectors: {e})");
    }
}

fn ids_of(beliefs: &[&Belief]) -> Vec<String> {
    beliefs.iter().map(|b| b.id.clone()).collect()
}

/// Hybrid rank: embedding similarity plus a share of keyword (BM25) match, best first. Also returns
/// each belief's raw cosine, which the floor and the elsewhere bar judge by. Err → caller falls
/// back to lexical. `asked` gives the query's vector, once.
fn rank(dir: &PathBuf, current: &[&Belief], query: &str, keyword: f32, asked: impl FnOnce() -> Result<Vec<f32>, memory_embed::EmbedError>) -> Result<(Vec<Hit>, HashMap<String, f32>), memory_embed::EmbedError> {
    let vectors = vectors_for(dir, current)?;
    let qv = asked()?;
    let raw: HashMap<String, f32> = current.iter().filter_map(|b| Some((b.id.clone(), cosine(&qv, vectors.get(&b.id)?)))).collect();
    let claims: Vec<&str> = current.iter().map(|b| b.claim.as_str()).collect();
    let words = keyword::scaled(&claims, query);
    Ok((blend(current, &raw, |i| words[i], keyword), raw))
}

/// Cosine plus the keyword share, best first. A memory saved moments ago on a busy server has no
/// vector yet: it ranks by its words, as if it were as close as the closest hit to the extent that
/// they match, and stays out when they don't.
fn blend(current: &[&Belief], raw: &HashMap<String, f32>, words: impl Fn(usize) -> f32, keyword: f32) -> Vec<Hit> {
    let closest = raw.values().copied().fold(0.0, f32::max);
    let mut hits: Vec<Hit> = Vec::new();
    for (i, b) in current.iter().enumerate() {
        let w = words(i);
        let score = match raw.get(&b.id) {
            Some(c) => c + keyword.max(0.0) * w,
            None if w > 0.0 => (closest + keyword.max(0.0)) * w,
            None => continue,
        };
        hits.push((b.id.clone(), b.slug.clone(), b.claim.clone(), Some(score)));
    }
    hits.sort_by(|a, b| b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal));
    hits
}

/// The vectors of `current`, embedding the missing ones; a server leaves those to its background.
fn vectors_for(dir: &PathBuf, current: &[&Belief]) -> Result<HashMap<String, Vec<f32>>, memory_embed::EmbedError> {
    let emb = memory_embed::Embedder::from_env();
    let store = memory_store::open(dir);
    let mut cache = store.vectors(emb.model());
    let need: Vec<&Belief> = current.iter().copied().filter(|b| !cache.contains_key(&b.id)).collect();
    if !need.is_empty() && backlog::on() {
        backlog::wake();
        return Ok(cache);
    }
    for some in need.chunks(emb.batch()) {
        let claims: Vec<&str> = some.iter().map(|b| b.claim.as_str()).collect();
        for (b, v) in some.iter().zip(emb.docs(&claims, memory_embed::PATIENT)?) {
            cache.extend(v.map(|v| (b.id.clone(), v)));
        }
        // Saved as it goes, so a failure half way doesn't lose what came before.
        keep_vectors(store.save_vectors(emb.model(), &cache, &ids_of(some)));
    }
    Ok(cache)
}

/// The query's vector. On a server it goes ahead of memories waiting to be embedded, and gives up
/// while there is still time to answer by words.
fn embed_query(query: &str) -> Result<Vec<f32>, memory_embed::EmbedError> {
    let emb = memory_embed::Embedder::from_env();
    if !backlog::on() {
        return emb.query(query, if emb.remote() { std::time::Duration::from_secs(10) } else { memory_embed::PATIENT });
    }
    let gate = if emb.remote() { &backlog::REMOTE } else { &backlog::MODEL };
    let _turn = gate.enter(std::time::Duration::from_secs(1)).ok_or(memory_embed::EmbedError::Busy(None))?;
    let _asking = backlog::asking();
    emb.query(query, backlog::QUERY_WAIT)
}

/// No embeddings: rank by keyword match alone (the same BM25 the hybrid uses), dropping beliefs
/// that share no term with the query. Scores stay `None`: they are not similarities.
fn lexical(current: &[&Belief], query: &str) -> Vec<Hit> {
    let texts: Vec<String> = current.iter().map(|b| format!("{} {}", b.slug, b.claim)).collect();
    let scores = keyword::Bm25::new(texts.iter().map(String::as_str)).scores(query);
    let mut ranked: Vec<(f32, Hit)> = current
        .iter()
        .zip(scores)
        .filter(|(_, s)| *s > 0.0)
        .map(|(b, s)| (s, (b.id.clone(), b.slug.clone(), b.claim.clone(), None)))
        .collect();
    ranked.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.1 .1.cmp(&b.1 .1)));
    ranked.into_iter().map(|(_, h)| h).collect()
}

// --- scope (git-derived) ---------------------------------------------------------------

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

/// Stable across worktrees: every worktree of a repo gets the main checkout's name (see
/// `memory_onboard::repo_id`).
fn repo_id() -> Option<String> {
    memory_onboard::repo_id(std::path::Path::new("."))
}

fn current_branch() -> Option<String> {
    git(&["branch", "--show-current"])
}

/// The branch that is repo canon here: `origin/HEAD`'s target (e.g. `dev`), else main/master.
fn is_default_branch(b: &str) -> bool {
    static DEFAULT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    match DEFAULT.get_or_init(|| memory_onboard::default_branch(std::path::Path::new("."))) {
        Some(d) => b == d,
        None => b == "main" || b == "master",
    }
}

/// The scope tags active here, broadest first: global, this machine, the repo's toolchains and
/// products, the repo, this feature branch (see `context.rs`).
fn active_scopes() -> Vec<String> {
    context::Context::detect().tags()
}

/// Scope to TAG a new belief by default: this branch, this repo, or global outside a repo.
fn write_scope(global: bool) -> String {
    if global {
        return "global".into();
    }
    context::Context::detect().write_home()
}

/// A belief's scope as recall/promote see it: its stored scope, with `scope-aliases.json` applied
/// (written by `mem scope adopt`). Belief files are never rewritten; aliases re-home old scopes.
/// The aspects the author gave: `MEM_ASPECTS` session defaults (`key=value,…`, e.g. set once at
/// the start of a piece of work: `MEM_ASPECTS="context=staging,audience=team"`), then flags,
/// which win. `--until` implies `temporality: until`, `--as-of` implies `snapshot`.
fn author_aspects(flags: &cli::AspectArgs) -> Result<Aspects, String> {
    let mut a = Aspects::default();
    if let Ok(defaults) = std::env::var("MEM_ASPECTS") {
        for pair in defaults.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (k, v) = pair.split_once('=').ok_or_else(|| format!("MEM_ASPECTS: `{pair}` is not key=value"))?;
            a.set(k, v).map_err(|e| format!("MEM_ASPECTS: {e}"))?;
        }
    }
    let given: [(&str, &Option<String>); 9] = [
        ("kind", &flags.kind),
        ("grounding", &flags.grounding),
        ("force", &flags.force),
        ("temporality", &flags.temporality),
        ("generality", &flags.generality),
        ("audience", &flags.audience),
        ("context", &flags.context),
        ("until", &flags.until),
        ("as_of", &flags.as_of),
    ];
    for (k, v) in given {
        if let Some(v) = v {
            a.set(k, v).map_err(|e| format!("--{}: {e}", k.replace('_', "-")))?;
        }
    }
    if flags.negative {
        a.negative = true;
    }
    if a.until.is_some() && a.temporality.is_none() {
        a.temporality = Some("until".into());
    }
    if a.as_of.is_some() && a.temporality.is_none() {
        a.temporality = Some("snapshot".into());
    }
    Ok(a)
}

/// Compact aspect tags for display. `all` = every recorded aspect (remember/expand); otherwise
/// only the ones that change how to read a hit (recall): non-finding kinds, shaky grounding,
/// imperative force, time-bound validity, context, negative results, non-default audience.
fn aspect_tags(a: &Aspects, all: bool) -> String {
    let mut t: Vec<String> = Vec::new();
    if let Some(k) = &a.kind {
        if all || k != "finding" {
            t.push(k.clone());
        }
    }
    if let Some(g) = &a.grounding {
        if all || matches!(g.as_str(), "inferred" | "hypothesis" | "mined") {
            t.push(g.replace('_', " "));
        }
    }
    if let Some(f) = &a.force {
        if all || matches!(f.as_str(), "must" | "should") {
            t.push(f.clone());
        }
    }
    match a.temporality.as_deref() {
        Some("snapshot") => t.push(format!("as of {}", a.as_of.as_deref().unwrap_or("?"))),
        Some("until") => t.push(format!("until {}", a.until.as_deref().unwrap_or("?"))),
        Some(other) if all => t.push(other.into()),
        _ => {}
    }
    if all {
        if let Some(g) = &a.generality {
            t.push(g.replace('_', "-"));
        }
    }
    if let Some(c) = &a.context {
        t.push(format!("@{c}"));
    }
    if a.negative {
        t.push("ruled out".into());
    }
    match a.audience.as_deref() {
        Some(au) if all || au != "team" => t.push(au.into()),
        _ => {}
    }
    if t.is_empty() { String::new() } else { format!("‹{}›", t.join(" · ")) }
}

/// Single-quote for a copy-pasteable shell line.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The shared tag that made a belief visible here, when none of its tags is global or this repo.
fn via_tag(b: &Belief, active: &[String]) -> Option<String> {
    let home = belief_scope(b);
    let tags: Vec<&str> = std::iter::once(home.as_ref()).chain(b.also_in.iter().map(String::as_str)).collect();
    if tags.iter().any(|t| *t == "global" || (t.starts_with("repo:") && active.iter().any(|a| a == t))) {
        return None;
    }
    tags.into_iter().find(|t| active.iter().any(|a| a == t)).map(str::to_string)
}

fn belief_scope(b: &Belief) -> std::borrow::Cow<'_, str> {
    home_scope(&b.scope)
}

/// `belief_scope` from the scope as written in the file.
fn home_scope(raw: &str) -> std::borrow::Cow<'_, str> {
    if raw.is_empty() {
        return "global".into();
    }
    let renames = memory_store::renames();
    let aliases = scope_aliases().read().unwrap_or_else(|e| e.into_inner());
    if renames.is_empty() {
        return normalize_scope(raw, &aliases);
    }
    // A worktree's old name leads to its repo, whose own old name leads to its new one, and that
    // one's default branch folds into canon.
    let adopted = normalize_scope(raw, &aliases).into_owned();
    normalize_scope(&renamed(&adopted, &renames), &aliases).into_owned().into()
}

/// `scope` under its repo's current name, following a chain of renames.
fn renamed(scope: &str, renames: &memory_store::Renames) -> String {
    let (repo, branch) = scope.split_once('@').map_or((scope, None), |(r, b)| (r, Some(b)));
    let mut at = repo;
    // At most one step per rename, so a loop two writers made between them ends too.
    for _ in 0..renames.len() {
        match renames.get(at) {
            Some(to) => at = to,
            None => break,
        }
    }
    branch.map_or_else(|| at.to_string(), |b| format!("{at}@{b}"))
}

const SCOPE_ALIASES_FILE: &str = "scope-aliases.json";

/// `{ "repo:<old-id>": "repo:<id>", "repo:<id>@<default-branch>": "repo:<id>" }`. A bare
/// `repo:<id>` key re-homes that id and all its branches; a key with `@branch` maps one scope.
fn scope_aliases() -> &'static std::sync::RwLock<HashMap<String, String>> {
    // One map per store, kept for good: there are only as many as this server has stores.
    static ALIASES: std::sync::Mutex<Vec<(Option<String>, &'static std::sync::RwLock<HashMap<String, String>>)>> = std::sync::Mutex::new(Vec::new());
    let mut all = ALIASES.lock().unwrap_or_else(|e| e.into_inner());
    let here = memory_store::store_here();
    if let Some((_, a)) = all.iter().find(|(s, _)| *s == here) {
        return a;
    }
    let a: &'static _ = Box::leak(Box::new(std::sync::RwLock::new(load_scope_aliases(&store_dir()))));
    all.push((here, a));
    a
}

/// Write the alias map and make this process see it (the worker adopts, then promotes and
/// consolidates in the same run).
fn save_scope_aliases(dir: &std::path::Path, aliases: &HashMap<String, String>) -> Result<(), String> {
    let mut sorted: Vec<(&String, &String)> = aliases.iter().collect();
    sorted.sort();
    let map: serde_json::Map<String, serde_json::Value> =
        sorted.into_iter().map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone()))).collect();
    let json = serde_json::to_string_pretty(&serde_json::Value::Object(map)).map_err(|e| e.to_string())?;
    memory_store::side(dir).write(SCOPE_ALIASES_FILE, &(json + "\n"))?;
    if dir == store_dir() {
        *scope_aliases().write().unwrap_or_else(|e| e.into_inner()) = aliases.clone();
    }
    Ok(())
}

fn load_scope_aliases(dir: &std::path::Path) -> HashMap<String, String> {
    memory_store::side(dir)
        .read(SCOPE_ALIASES_FILE)
        .ok()
        .flatten()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn normalize_scope<'a>(raw: &'a str, aliases: &HashMap<String, String>) -> std::borrow::Cow<'a, str> {
    use std::borrow::Cow;
    if aliases.is_empty() || !raw.starts_with("repo:") {
        return Cow::Borrowed(raw);
    }
    let (repo, branch) = match raw.split_once('@') {
        Some((r, b)) => (r, Some(b)),
        None => (raw, None),
    };
    let mut out: Cow<'a, str> = match (aliases.get(repo), branch) {
        (Some(to), Some(b)) => Cow::Owned(format!("{to}@{b}")),
        (Some(to), None) => Cow::Owned(to.clone()),
        (None, _) => Cow::Borrowed(raw),
    };
    if let Some(to) = aliases.get(out.as_ref()) {
        out = Cow::Owned(to.clone());
    }
    out
}

/// Clone the visible beliefs (content + edge-beliefs) into a sub-graph, so frontier resolution is
/// scope-relative. Soft reach: other branches of this repo show, but their defeats stay on their
/// branch (see `context::view`).
fn scoped_graph(g: &Graph, scopes: &[String]) -> Graph {
    scoped_view(g, scopes, context::Reach::Soft).graph
}

/// Only the active tags, no other branches: for passes that write edges in the background.
fn strict_graph(g: &Graph, scopes: &[String]) -> Graph {
    scoped_view(g, scopes, context::Reach::Strict).graph
}

fn scoped_view(g: &Graph, scopes: &[String], reach: context::Reach) -> context::View {
    scoped_view_at(g, scopes, reach, None)
}

/// `scoped_view` in a security context: `clearance` (an `Aspects::audience_rank`) can only
/// lower the configured one, never raise it.
pub(crate) fn scoped_view_at(g: &Graph, scopes: &[String], reach: context::Reach, clearance: Option<u8>) -> context::View {
    let mut v = context::view(g, scopes, reach);
    v.graph = audience_filter(v.graph, clearance);
    v
}

pub(crate) fn configured_clearance() -> u8 {
    Aspects::audience_rank(&load_settings().recall.audience)
}

pub(crate) fn audience_filter(in_scope: Graph, clearance: Option<u8>) -> Graph {
    let configured = configured_clearance();
    let clearance = clearance.map(|c| c.min(configured)).unwrap_or(configured);
    if clearance >= Aspects::audience_rank("private") {
        return in_scope;
    }
    // A less trusted context: drop content above the clearance, then any edge touching it.
    let hidden: std::collections::HashSet<String> = in_scope
        .iter()
        .filter(|b| b.relation.is_none() && Aspects::audience_rank(b.aspects.audience()) > clearance)
        .map(|b| b.id.clone())
        .collect();
    let kept: Vec<Belief> = in_scope
        .iter()
        .filter(|b| !hidden.contains(&b.id))
        .filter(|b| b.relation.as_ref().is_none_or(|r| !hidden.contains(&r.subject) && !hidden.contains(&r.object)))
        .cloned()
        .collect();
    Graph::from_beliefs(kept)
}

// --- belief writing --------------------------------------------------------------------

fn store_dir() -> PathBuf {
    // MEMORY_DIR > $XDG_DATA_HOME/agentic-memory/beliefs > ~/.local/share/agentic-memory/beliefs
    let dir = if let Ok(d) = std::env::var("MEMORY_DIR") {
        PathBuf::from(d)
    } else if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        PathBuf::from(xdg).join("agentic-memory/beliefs")
    } else {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
        PathBuf::from(home).join(".local/share/agentic-memory/beliefs")
    };
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// A memory's name: its first six words, and a tag of the whole claim, because many claims start alike.
/// Copies of one claim get the same name.
fn slugify(claim: &str) -> String {
    let mut s = String::new();
    let mut dash = false;
    for c in claim.chars() {
        if c.is_ascii_alphanumeric() {
            s.push(c.to_ascii_lowercase());
            dash = false;
        } else if !s.is_empty() && !dash {
            s.push('-');
            dash = true;
        }
    }
    let words: Vec<&str> = s.trim_matches('-').split('-').filter(|w| !w.is_empty()).take(6).collect();
    let words = if words.is_empty() { "belief".into() } else { words.join("-") };
    format!("{words}-{}", &memory_core::hash::sha256_hex(claim.trim().replace('\n', " ").as_bytes())[..6])
}

#[allow(clippy::too_many_arguments)]
fn belief_md(id: &str, slug: &str, scope: &str, claim: &str, refs: &[String], body: &str, txn: &str, aspects: &Aspects, author: &Author) -> String {
    let line = memory_core::one_line;
    let mut fm = String::new();
    fm.push_str("---\n");
    fm.push_str(&format!("id: {id}\n"));
    fm.push_str(&format!("slug: {slug}\n"));
    fm.push_str(&format!("scope: {}\n", line(scope)));
    fm.push_str("claim:\n  kind: text\n  text: >-\n");
    fm.push_str(&format!("    {}\n", line(claim)));
    fm.push_str(&format!("author:\n  kind: {}\n  id: {}\n", line(&author.kind), line(&author.id)));
    fm.push_str(&format!("provenance:\n  txn_time: {txn}\n  valid_time: null\n"));
    fm.push_str(&format!("  source:\n    kind: {}\n    session: {}\n    turn: 0\n", line(&author.source), line(&author.session)));
    if !author.client.is_empty() {
        fm.push_str(&format!("    client: {}\n", line(&author.client)));
    }
    if refs.is_empty() {
        fm.push_str("  refs: []\n");
    } else {
        fm.push_str("  refs:\n");
        for r in refs {
            fm.push_str(&format!("    - {}\n", line(r)));
        }
    }
    fm.push_str("  derived_from: []\n");
    push_received(&mut fm, &author.received);
    fm.push_str("confidence:\n  directness: stated\n  observation_count: 1\n  source_weight: 0.8\n  asserted: null\n");
    fm.push_str(&aspects.to_frontmatter());
    fm.push_str("edges: []\ncoord: null\n---\n\n");
    fm.push_str(if !body.is_empty() { body } else if author.source == "viewer" { NO_NOTES[1] } else { NO_NOTES[0] });
    fm.push('\n');
    fm
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_aliases_rehome_ids_and_fold_default_branch() {
        let a: HashMap<String, String> = [
            ("repo:wt-1", "repo:app"),
            ("repo:app@dev", "repo:app"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        assert_eq!(normalize_scope("repo:wt-1", &a), "repo:app");
        assert_eq!(normalize_scope("repo:wt-1@feat/x", &a), "repo:app@feat/x");
        assert_eq!(normalize_scope("repo:wt-1@dev", &a), "repo:app");
        assert_eq!(normalize_scope("repo:app@dev", &a), "repo:app");
        assert_eq!(normalize_scope("repo:other@feat/x", &a), "repo:other@feat/x");
        assert_eq!(normalize_scope("global", &a), "global");
    }

    fn rel(kind: &str, s: &str, o: &str) -> Relation {
        Relation { kind: EdgeKind::parse(kind), subject: s.into(), object: o.into() }
    }

    fn content_belief(id: &str, slug: &str, claim: &str) -> Belief {
        Belief { id: id.into(), slug: slug.into(), claim: claim.into(), ..Belief::default() }
    }

    fn same_as_edge(id: &str, member: &str, rep: &str) -> Belief {
        Belief {
            id: id.into(),
            slug: format!("rel-{id}"),
            relation: Some(Relation {
                kind: EdgeKind::Other("same-as".into()),
                subject: member.into(),
                object: rep.into(),
            }),
            ..Belief::default()
        }
    }

    #[test]
    fn collapse_map_folds_members_onto_rep_with_counts() {
        // two members fold onto one rep via current `same-as` edges
        let g = Graph::from_beliefs(vec![
            content_belief("b_rep", "rep", "the claim"),
            content_belief("b_m1", "m1", "the claim"),
            content_belief("b_m2", "m2", "the claim"),
            same_as_edge("e1", "b_m1", "b_rep"),
            same_as_edge("e2", "b_m2", "b_rep"),
        ]);
        let (map, counts) = collapse_map(&g, &g.defeated());
        assert_eq!(map.get("b_m1"), Some(&"b_rep".to_string()));
        assert_eq!(map.get("b_m2"), Some(&"b_rep".to_string()));
        assert_eq!(map.get("b_rep"), None, "the rep is not folded onto anything");
        assert_eq!(counts.get("b_rep"), Some(&2), "rep absorbed two members");
    }

    #[test]
    fn collapse_map_resolves_transitive_chain() {
        // m → x → rep must resolve m all the way to rep (hop guard, no runaway)
        let g = Graph::from_beliefs(vec![
            content_belief("b_rep", "rep", "c"),
            content_belief("b_x", "x", "c"),
            content_belief("b_m", "m", "c"),
            same_as_edge("e1", "b_x", "b_rep"),
            same_as_edge("e2", "b_m", "b_x"),
        ]);
        let (map, _counts) = collapse_map(&g, &g.defeated());
        assert_eq!(map.get("b_m"), Some(&"b_rep".to_string()), "chain resolves to the final rep");
        assert_eq!(map.get("b_x"), Some(&"b_rep".to_string()));
    }

    #[test]
    fn collapse_drops_generic_when_specific_links_same_pair() {
        let rels = vec![rel("refines", "A", "B"), rel("relates-to", "A", "B")];
        let out = collapse("A", &rels);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].kind.as_str(), "refines");
    }

    #[test]
    fn collapse_keeps_generic_when_it_is_the_sole_link() {
        let rels = vec![rel("relates-to", "A", "C")];
        assert_eq!(collapse("A", &rels).len(), 1);
    }

    #[test]
    fn collapse_is_per_neighbor_not_global() {
        // relates-to→B is subsumed (refines exists); relates-to→C survives (sole link to C)
        let rels = vec![rel("refines", "A", "B"), rel("relates-to", "A", "B"), rel("relates-to", "A", "C")];
        let out = collapse("A", &rels);
        let kinds: Vec<(&str, String)> = out
            .iter()
            .map(|r| (r.kind.as_str(), if r.subject == "A" { r.object.clone() } else { r.subject.clone() }))
            .collect();
        assert_eq!(kinds.len(), 2);
        assert!(kinds.contains(&("refines", "B".into())));
        assert!(kinds.contains(&("relates-to", "C".into())));
    }

    #[test]
    fn promoted_md_stamps_derived_from_provenance() {
        let md = promoted_belief_md(
            "b_new", "branch-fact", "repo:proj", "body", "2026-01-01T00:00:00.000Z",
            &Belief {
                id: "b_orig".into(),
                claim: "the fact".into(),
                author_id: "mcp".into(),
                session: "s1".into(),
                refs: vec!["a.rs".into()],
                received: vec![("via".into(), "mcp".into()), ("account".into(), "abc".into())],
                ..Belief::default()
            },
        );
        assert!(md.contains("derived_from:\n    - b_orig"), "promoted belief must point back at its origin");
        assert!(!md.contains("derived_from: []"), "the empty derived_from must be replaced");
        let b = Belief::parse(&md).expect("promoted md parses");
        assert_eq!(b.scope, "repo:proj");
        assert_eq!(b.id, "b_new");
        assert_eq!((b.author_id.as_str(), b.session.as_str(), b.refs.as_slice()), ("mcp", "s1", &["a.rs".to_string()][..]));
        assert_eq!(b.received[1], ("account".into(), "abc".into()), "whoever saved the original still did");
    }

    #[test]
    fn collapse_handles_incoming_direction() {
        // anchor is the OBJECT of the specific edge; generic to same neighbor still collapses
        let rels = vec![rel("refines", "B", "A"), rel("relates-to", "B", "A")];
        let out = collapse("A", &rels);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].kind.as_str(), "refines");
    }

    #[test]
    fn confidence_boost_is_monotone_and_capped() {
        // factor grows with structural weight, bounded in [1.0, 1.12].
        let b0 = confidence_boost(0.0);
        let bmid = confidence_boost(0.5);
        let bmax = confidence_boost(1.0);
        assert_eq!(b0, 1.0, "zero-confidence → no boost");
        assert!(bmid > b0 && bmax > bmid, "higher confidence ⇒ higher boost");
        assert!(bmax <= 1.12 + 1e-6, "boost is capped at ≤12%");
        assert_eq!(confidence_boost(5.0), bmax, "weight is clamped to 1.0");
    }

    #[test]
    fn nearer_hit_still_outranks_far_but_confident_one() {
        // A clearly-nearer belief (cosine 0.80, low confidence) must beat a far one (0.62) even when
        // the far one is maximally confident — similarity stays dominant.
        let near = 0.80f32 * confidence_boost(0.0);
        let far_confident = 0.62f32 * confidence_boost(1.0);
        assert!(near > far_confident, "boost must not let a far belief leapfrog a clearly nearer one");

        // But it DOES break a near-tie: 0.70 high-confidence beats a bare 0.70 low-confidence.
        let tie_a = 0.70f32 * confidence_boost(0.9);
        let tie_b = 0.70f32 * confidence_boost(0.1);
        assert!(tie_a > tie_b, "confidence breaks a near-tie");
    }

    #[test]
    fn contest_str_names_the_other_endpoint() {
        let slug_of = |id: &str| match id {
            "B" => Some("rival-belief".to_string()),
            "C" => Some("other-rival".to_string()),
            _ => None,
        };
        // anchor A is attacked-by B (A is object) and attacks C (A is subject); both name the other end
        let edges = vec![rel("attacks", "B", "A"), rel("attacks", "A", "C")];
        let s = contest_str("A", &edges, &slug_of);
        assert!(s.contains("[rival-belief]"), "names the attacker: {s}");
        assert!(s.contains("[other-rival]"), "names the attacked: {s}");
        assert!(s.starts_with("contested by "), "{s}");

        // uncontested → empty
        assert_eq!(contest_str("A", &[rel("supports", "B", "A")], &slug_of), "");
    }

    #[test]
    fn jget_num_parses_bare_sim_from_a_ledger_line() {
        let line = r#"{"a":"b_4fa17525cfed","b":"b_d7ccca88b5b1","sim":0.595,"bridged":true,"insight":"Both curate initial conditions.","at":"2026-06-09T06:50:05.662Z"}"#;
        assert_eq!(jget_num(line, "\"sim\":"), Some(0.595));
        // quoted-string jget still reads the string fields
        assert_eq!(jget(line, "\"a\":\""), Some("b_4fa17525cfed".to_string()));
        // a sim that ends the object (before `}`) still parses
        let tail = r#"{"x":1,"sim":0.872}"#;
        assert_eq!(jget_num(tail, "\"sim\":"), Some(0.872));
        // missing marker → None
        assert_eq!(jget_num(line, "\"nope\":"), None);
    }

    /// Mirror the show_bridge resolution in cmd_recall (settings.bridges && !no_bridges) so the
    /// toggle precedence is pinned: default true; --no-bridges or MEM_RECALL_BRIDGES=false → false.
    fn show_bridge(bridges_setting: bool, no_bridges_flag: bool) -> bool {
        bridges_setting && !no_bridges_flag
    }

    #[test]
    fn bridge_toggle_defaults_true() {
        // the default RecallSettings enables bridges, and no flag is set
        assert!(RecallSettings::default().bridges);
        assert!(show_bridge(RecallSettings::default().bridges, false));
    }

    #[test]
    fn bridge_toggle_suppressed_by_flag_or_env() {
        // --no-bridges suppresses even when the setting is on
        assert!(!show_bridge(true, true));
        // MEM_RECALL_BRIDGES=false (parsed into the setting) suppresses with no flag
        assert!(!show_bridge(false, false));
        // both off → off
        assert!(!show_bridge(false, true));
    }
}
