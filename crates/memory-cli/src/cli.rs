//! The argument grammar of `mem`. Parsing happens once, up front, in `main` — before any command
//! runs — so `--help`, an unknown flag, a missing value or a bad number can never reach a command
//! that writes to the store or spends LLM calls.
//!
//! Free-text VALUES (`--body`, `--reason`, `--rationale`, `--ref`) accept a leading hyphen, because
//! `--body "- a bullet"` is ordinary prose. Free-text POSITIONALS (claims, queries) don't: a stray
//! flag must not become a belief. To store a claim that starts with a hyphen, use
//! `mem remember -- "--foo is a flag"`.

use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(name = "mem", version, about = "Belief-based agentic memory", arg_required_else_help = true)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Store a belief (multiple words join into one claim)
    Remember {
        #[arg(required = true, value_name = "CLAIM")]
        claim: Vec<String>,
        /// The belief this one replaces
        #[arg(long, value_name = "SLUG|ID")]
        supersedes: Option<String>,
        /// Two contested memories that don't really clash, when the claim says how both hold (once for each)
        #[arg(long = "both-hold", value_name = "SLUG|ID")]
        both_hold: Vec<String>,
        /// Write to the global scope instead of this repo
        #[arg(long)]
        global: bool,
        /// Where it holds (repeatable): repo, product, toolchain, machine, global, or type:value
        /// like toolchain:rust. Bare names take the active one. Default: the prejudge picks,
        /// else this branch/repo
        #[arg(long = "scope", value_name = "TAG")]
        scopes: Vec<String>,
        /// A reference to attach (repeatable)
        #[arg(long = "ref", value_name = "R", allow_hyphen_values = true)]
        refs: Vec<String>,
        /// Longer detail behind the claim: evidence, numbers, rationale
        #[arg(long, value_name = "B", default_value = "", allow_hyphen_values = true)]
        body: String,
        #[command(flatten)]
        aspects: AspectArgs,
        /// Skip the prejudge (one-claim check + aspect fill)
        #[arg(long, hide = true)]
        no_prejudge: bool,
    },
    /// Recall current beliefs: frontier-resolved, scope-filtered, semantic
    Recall {
        #[arg(required = true, value_name = "QUERY")]
        query: Vec<String>,
        #[arg(long, value_name = "N", default_value_t = 10)]
        limit: usize,
        /// Don't show the novelty-bridge line
        #[arg(long)]
        no_bridges: bool,
    },
    /// Open the memory viewer: a local web UI (and HTTP API) over this store
    Serve {
        /// Port to listen on. Default: 7316, or the next free one if another `mem serve` has it
        #[arg(long)]
        port: Option<u16>,
        /// Open the viewer reading in this world (from worlds.json)
        #[arg(long, value_name = "NAME")]
        world: Option<String>,
        /// Serve this store instead of $MEMORY_DIR / the default one (e.g. corpus/helix/beliefs)
        #[arg(long, value_name = "DIR")]
        store: Option<std::path::PathBuf>,
        /// Address to bind. Anything but loopback needs MEM_SERVE_TOKEN
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Open it in a browser
        #[arg(long)]
        open: bool,
    },
    /// This store as MCP tools on stdin/stdout, for a Claude Code session on this machine
    #[command(after_help = "Add it to Claude Code:  claude mcp add-json --scope user endoxa '{\"type\":\"stdio\",\"command\":\"mem\",\"args\":[\"mcp\"],\"alwaysLoad\":true}'")]
    Mcp,
    /// Rate the last recall's hits (local analytics; see `mem stats`)
    Rate {
        /// [rXXXXXX] then N:label for each hit (used, relevant, irrelevant, stale, wrong); `*:label` for the rest
        #[arg(value_name = "LABELS")]
        items: Vec<String>,
        /// How the recall did overall: answered | partial | missed
        #[arg(long, value_name = "V")]
        verdict: Option<String>,
        /// A free-text remark kept with the rating
        #[arg(long, value_name = "TEXT", default_value = "", allow_hyphen_values = true)]
        note: String,
    },
    /// Usage report from the local event log (nothing leaves the machine)
    Stats {
        /// Group rows by arm | session | week | repo
        #[arg(long, value_name = "KEY")]
        by: Option<String>,
        /// Only the last N days
        #[arg(long, value_name = "DAYS")]
        since: Option<u64>,
        /// Only this repo id
        #[arg(long, value_name = "ID")]
        repo: Option<String>,
    },
    /// The Postgres store (`MEM_DATABASE_URL`): size, import from files, export back, reindex
    Db {
        #[command(subcommand)]
        action: DbCmd,
    },
    /// One hop: show a belief's linked context
    Expand {
        #[arg(value_name = "SLUG|ID")]
        reference: String,
    },
    /// LLM-synthesized grounded answer (opt-in; world-relative with --world)
    Ask {
        #[arg(required = true, value_name = "QUESTION")]
        question: Vec<String>,
        #[arg(long, value_name = "N", default_value_t = 8)]
        limit: usize,
        /// Reduce under this world's assumption
        #[arg(long, value_name = "W")]
        world: Option<String>,
    },
    /// Retract a belief: recall drops it (file kept)
    Forget {
        #[arg(value_name = "SLUG|ID")]
        reference: String,
        #[arg(long, value_name = "R", default_value = "", allow_hyphen_values = true)]
        reason: String,
    },
    /// Lift a merged branch's beliefs into repo canon
    Promote {
        /// Defaults to the current branch
        #[arg(value_name = "BRANCH")]
        branch: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Run the LLM judge over recent beliefs (detached by default)
    Consolidate {
        #[arg(long, value_name = "N", default_value_t = 12)]
        limit: usize,
        /// Run inline instead of detached
        #[arg(long)]
        fg: bool,
    },
    /// Embed every memory that has no vector from EMBED_MODEL yet. Run it with the new model before switching to it
    Embed,
    /// Find and mark SILENT staleness across the frontier (double-verified supersedes)
    Sweep {
        #[arg(long, value_name = "N", default_value_t = 25)]
        limit: usize,
        /// Similarity floor for candidate pairs. Default: the embedding model's own (0.80 with nomic)
        #[arg(long, value_name = "T")]
        threshold: Option<f32>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Collapse duplicate beliefs: recall folds them behind one representative
    Reduce {
        #[arg(long)]
        dry_run: bool,
    },
    /// REM/novelty pass: bridge the most-unrelated pairs
    Dream {
        #[arg(long, value_name = "N", default_value_t = 8)]
        limit: usize,
    },
    /// List edges flagged for frontier review (candidate depends_on)
    Review {
        #[arg(long, value_name = "N", default_value_t = 20)]
        limit: usize,
    },
    /// Author a durable edge (frontier/human adjudication)
    Link {
        #[arg(value_name = "SUBJECT")]
        subject: String,
        /// Edge kind, e.g. depends_on
        #[arg(value_name = "KIND")]
        kind: String,
        #[arg(value_name = "OBJECT")]
        object: String,
        #[arg(long, value_name = "R", default_value = "", allow_hyphen_values = true)]
        rationale: String,
    },
    /// List known-debt beliefs; resurfaces when a blocked_on constraint lifts
    Debt {
        #[arg(value_name = "QUERY")]
        query: Vec<String>,
    },
    /// Lead harvest, then claim drafts, then store
    Onboard {
        #[arg(value_name = "REPO", default_value = ".")]
        repo: PathBuf,
        /// Where to write the lead and draft files
        #[arg(long, value_name = "DIR")]
        out: Option<PathBuf>,
        /// How many leads to report
        #[arg(long, value_name = "N", default_value_t = 25)]
        top: usize,
        /// Draft claims from the best N leads (LLM)
        #[arg(long, value_name = "N", default_value_t = 0)]
        escalate: usize,
        /// Add debt envelopes to kludge leads
        #[arg(long)]
        tier2: bool,
        /// Write the drafts into the store
        #[arg(long)]
        commit: bool,
    },
    /// Parallel realities: per-world frontiers from worlds.json
    World {
        #[command(subcommand)]
        action: Option<WorldCmd>,
    },
    /// Bitemporal replay: the frontier as it stood then, diffed vs now
    Relive {
        /// YYYY-MM-DD (end of that day) or an ISO timestamp
        #[arg(value_name = "AS_OF_TIME", value_parser = parse_as_of)]
        time: String,
        #[arg(long)]
        all: bool,
    },
    /// Background maintenance: show status (--now forces a pass)
    Worker {
        #[arg(long)]
        now: bool,
    },
    /// The detached worker body, spawned by `worker.rs`
    #[command(name = "__worker", hide = true)]
    InternalWorker {
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        cli: bool,
        /// Only the automatic promotion pass (kicked by reads in a repo)
        #[arg(long, conflicts_with_all = ["limit", "cli"])]
        promote: bool,
        /// A hosted store's daily clean-up, on a machine of its own (`clean.rs`)
        #[arg(long, conflicts_with_all = ["limit", "cli", "promote"])]
        cleanup: bool,
    },
    /// The Claude Code hook entry point (plugins/endoxa): one event as JSON on stdin.
    /// `replay` runs the end-of-turn signals over past session transcripts, offline
    #[command(hide = true)]
    Hook {
        #[command(subcommand)]
        action: Option<HookCmd>,
    },
    /// Open leads from plans; `resolve` records what came of one (dead end, finding, dropped)
    Plan {
        #[command(subcommand)]
        action: Option<PlanCmd>,
    },
    /// Show the active scopes here (`adopt` re-homes beliefs filed under a worktree's name)
    Scope {
        #[command(subcommand)]
        action: Option<ScopeCmd>,
    },
}

#[derive(Subcommand, Debug)]
pub enum HookCmd {
    /// Show where the end-of-turn nudge would have fired in past sessions (nothing is written)
    Replay {
        #[arg(required = true, value_name = "TRANSCRIPT.jsonl")]
        transcripts: Vec<PathBuf>,
        /// Nudges per session (default: hooks.cap)
        #[arg(long, value_name = "N")]
        cap: Option<u32>,
        /// Only the per-signal counts
        #[arg(long)]
        quiet: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum PlanCmd {
    /// Record what came of a lead; the outcome supersedes it
    #[command(group(clap::ArgGroup::new("outcome").required(true).args(["dead_end", "confirmed", "dropped"])))]
    Resolve {
        #[arg(value_name = "LEAD")]
        reference: String,
        /// It isn't this: the evidence that ruled it out
        #[arg(long, value_name = "WHY", allow_hyphen_values = true)]
        dead_end: Option<String>,
        /// It is this: the finding, as a standalone fact
        #[arg(long, value_name = "FINDING", allow_hyphen_values = true)]
        confirmed: Option<String>,
        /// Not pursued, and why
        #[arg(long, value_name = "WHY", allow_hyphen_values = true)]
        dropped: Option<String>,
        /// More detail: commands run, numbers, links
        #[arg(long, value_name = "B", default_value = "", allow_hyphen_values = true)]
        body: String,
    },
    /// Older name for `mem hook`
    #[command(hide = true)]
    Hook,
}

#[derive(Subcommand, Debug)]
pub enum ScopeCmd {
    /// Re-home beliefs filed under this repo's worktree names (or the given old repo ids) into
    /// this repo, and fold `@<default-branch>` scopes into repo canon. Belief files are untouched;
    /// the mapping goes to scope-aliases.json in the store.
    Adopt {
        /// Old repo ids to adopt explicitly (default: auto-detect worktrees and matching branches)
        ids: Vec<String>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Say that a repo's memories were filed under an old name: from now on they show under the new
    /// one, branches included. Memories are untouched; the rename is a record in the store beside
    /// them. Works from anywhere, and takes `name` or `owner/name`
    Rename { old: String, new: String },
    /// Take a rename back
    Unrename { old: String },
    /// List the renames in force
    Renames,
    /// Put this repo (or --repo) in a product, so beliefs filed under `product:<name>` show in
    /// every repo of it. The map lives in scope-map.json in the store
    Join {
        #[arg(value_name = "PRODUCT")]
        product: String,
        /// A repo id other than this one
        #[arg(long, value_name = "ID")]
        repo: Option<String>,
    },
    /// Take this repo (or --repo) out of a product
    Leave {
        #[arg(value_name = "PRODUCT")]
        product: String,
        #[arg(long, value_name = "ID")]
        repo: Option<String>,
    },
}

/// How a belief is held (docs/design/aspects.md). Any you leave out, the prejudge fills in.
/// Session defaults: MEM_ASPECTS="context=staging,audience=team".
#[derive(Args, Debug, Default)]
pub struct AspectArgs {
    /// finding|decision|rule|preference|procedure|warning|pointer|plan|lead|hypothesis|event|status
    #[arg(long, value_name = "KIND")]
    pub kind: Option<String>,
    /// measured|observed|root_caused|read_in_code|inferred|hypothesis|told_by_user|mined
    #[arg(long, value_name = "HOW")]
    pub grounding: Option<String>,
    /// descriptive|must|should|may
    #[arg(long, value_name = "FORCE")]
    pub force: Option<String>,
    /// durable|until|snapshot|historical
    #[arg(long, value_name = "T")]
    pub temporality: Option<String>,
    /// branch|repo|cross_project|personal
    #[arg(long, value_name = "G")]
    pub generality: Option<String>,
    /// Who may see it: public|team|private
    #[arg(long, value_name = "WHO")]
    pub audience: Option<String>,
    /// Where it holds, e.g. staging, "this machine", "Next 16"
    #[arg(long, value_name = "WHERE", allow_hyphen_values = true)]
    pub context: Option<String>,
    /// True until this condition (implies --temporality until)
    #[arg(long, value_name = "CONDITION", allow_hyphen_values = true)]
    pub until: Option<String>,
    /// True as of this time (implies --temporality snapshot)
    #[arg(long, value_name = "WHEN")]
    pub as_of: Option<String>,
    /// It records something that failed, was ruled out, or a corrected misconception
    #[arg(long)]
    pub negative: bool,
}

#[derive(Subcommand, Debug)]
pub enum WorldCmd {
    /// List worlds and how each diverges from the default (the default action)
    List,
    /// Show one world's frontier
    Show { name: String },
    /// Beliefs whose current-status flips between two worlds
    Diff { a: String, b: String },
}

/// `as_of` compares timestamps as strings, so anything that isn't a date would "work" and print a
/// confident answer about nothing. Reject it here instead.
fn parse_as_of(s: &str) -> Result<String, String> {
    let b = s.as_bytes();
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    let two = |i: usize| (b[i] - b'0') * 10 + (b[i + 1] - b'0');
    let ok = b.len() >= 10
        && digits(0..4)
        && b[4] == b'-'
        && digits(5..7)
        && b[7] == b'-'
        && digits(8..10)
        && (1..=12).contains(&two(5))
        && (1..=31).contains(&two(8))
        && (b.len() == 10 || (b[10] == b'T' && b.len() >= 13 && digits(11..13)));
    if ok {
        Ok(s.to_string())
    } else {
        Err("expected YYYY-MM-DD or an ISO timestamp like 2026-03-01T12:00:00Z".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::error::ErrorKind;
    use clap::CommandFactory;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("mem").chain(args.iter().copied()))
    }

    fn kind(args: &[&str]) -> ErrorKind {
        parse(args).err().unwrap_or_else(|| panic!("{args:?} should not parse")).kind()
    }

    #[test]
    fn grammar_is_well_formed() {
        Cli::command().debug_assert();
    }

    /// Walks the real command tree, so a subcommand added later is covered automatically.
    #[test]
    fn every_subcommand_answers_help_without_dispatching() {
        fn walk(cmd: &clap::Command, path: &mut Vec<String>, seen: &mut usize) {
            for sub in cmd.get_subcommands() {
                if sub.get_name() == "help" {
                    continue;
                }
                path.push(sub.get_name().to_string());
                for flag in ["--help", "-h"] {
                    let mut argv: Vec<&str> = path.iter().map(String::as_str).collect();
                    argv.push(flag);
                    assert_eq!(kind(&argv), ErrorKind::DisplayHelp, "{argv:?}");
                    *seen += 1;
                }
                walk(sub, path, seen);
                path.pop();
            }
        }
        let mut seen = 0;
        walk(&Cli::command(), &mut Vec::new(), &mut seen);
        assert!(seen >= 40, "expected the whole tree to be walked, saw {seen}");
    }

    #[test]
    fn stray_flags_never_become_a_claim() {
        assert_eq!(kind(&["remember", "--glboal", "real claim"]), ErrorKind::UnknownArgument);
        assert_eq!(kind(&["remember", "--bogus"]), ErrorKind::UnknownArgument);
        assert_eq!(kind(&["remember", "x", "--supersedes"]), ErrorKind::InvalidValue);
        assert_eq!(kind(&["remember"]), ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn bad_values_are_errors_not_defaults() {
        assert_eq!(kind(&["recall", "q", "--limit", "abc"]), ErrorKind::ValueValidation);
        assert_eq!(kind(&["sweep", "--threshold", "high"]), ErrorKind::ValueValidation);
        assert_eq!(kind(&["sweep", "--bogus"]), ErrorKind::UnknownArgument);
    }

    #[test]
    fn words_join_and_flags_can_sit_between_them() {
        let Cmd::Remember { claim, .. } = parse(&["remember", "two", "words"]).unwrap().command else {
            panic!()
        };
        assert_eq!(claim.join(" "), "two words");
        let Cmd::Recall { query, limit, .. } =
            parse(&["recall", "foo", "--limit", "3", "bar"]).unwrap().command
        else {
            panic!()
        };
        assert_eq!((query.join(" ").as_str(), limit), ("foo bar", 3));
    }

    #[test]
    fn hyphens_are_allowed_where_they_are_prose() {
        let Cmd::Remember { claim, .. } = parse(&["remember", "--", "--foo is a flag"]).unwrap().command
        else {
            panic!()
        };
        assert_eq!(claim, ["--foo is a flag"]);
        let Cmd::Remember { body, .. } =
            parse(&["remember", "x", "--body", "- a bullet"]).unwrap().command
        else {
            panic!()
        };
        assert_eq!(body, "- a bullet");
    }

    /// `spawn_detached_args` in worker.rs builds these exact argv shapes; a mismatch would make
    /// the detached worker die silently.
    #[test]
    fn worker_spawn_contract() {
        let worker = |args: &[&str]| match parse(args).unwrap().command {
            Cmd::InternalWorker { limit, cli, .. } => (limit, cli),
            other => panic!("{other:?}"),
        };
        assert_eq!(worker(&["__worker"]), (None, false), "bare = due-check semantics");
        assert_eq!(worker(&["__worker", "--limit", "30", "--cli"]), (Some(30), true));
        let Cmd::InternalWorker { promote, .. } = parse(&["__worker", "--promote"]).unwrap().command else { panic!() };
        assert!(promote);
        assert!(parse(&["__worker", "--promote", "--cli"]).is_err());
    }

    #[test]
    fn internal_worker_stays_out_of_help() {
        let help = Cli::command().render_help().to_string();
        assert!(!help.contains("__worker"), "{help}");
        assert!(help.contains("remember"), "{help}");
    }

    #[test]
    fn world_defaults_to_list_and_checks_arity() {
        let Cmd::World { action } = parse(&["world"]).unwrap().command else { panic!() };
        assert!(action.is_none());
        assert_eq!(kind(&["world", "show"]), ErrorKind::MissingRequiredArgument);
        assert_eq!(kind(&["world", "nope"]), ErrorKind::InvalidSubcommand);
    }

    #[test]
    fn relive_accepts_dates_and_rejects_nonsense() {
        for good in ["2026-03-01", "2026-03-01T12:00:00Z", "2026-03-01T12"] {
            assert!(parse(&["relive", good]).is_ok(), "{good}");
        }
        for bad in ["garbage", "2026-13-01", "2026-03-00", "2026-03", "2026-03-01x", "2026-03-01Tx", "מחר-מחר-מחר"] {
            assert_eq!(kind(&["relive", bad]), ErrorKind::ValueValidation, "{bad}");
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum DbCmd {
    /// Rows and bytes per table
    Status,
    /// Copy a directory of belief files (and its cached vectors) into the database
    ///
    /// Safe to repeat: beliefs already there are skipped, never overwritten.
    Import {
        #[arg(value_name = "DIR")]
        dir: std::path::PathBuf,
    },
    /// Write every belief to an empty directory as files, with its cached vectors
    Export {
        #[arg(value_name = "DIR")]
        dir: std::path::PathBuf,
    },
    /// Rebuild the search tables from the belief texts
    Reindex,
    /// Let one database hold several stores, or go back to one; servers go on meanwhile (docs/hosting.md)
    Tenants {
        /// `on` or `off`, then restart the servers, then `finish`. Without: how far it is
        #[arg(value_parser = ["on", "off", "finish"])]
        step: Option<String>,
    },
}
