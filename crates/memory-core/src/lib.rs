//! memory-core — the deterministic heart of the belief-memory system.
//!
//! Pure, no-LLM, no-network: belief model + loader + **frontier resolver** + the **relation
//! semantics registry** (which edge kinds defeat vs merely annotate) + the **Linker trait**
//! and value types (impls live in `memory-consolidate`; the trait stays here so it pulls no
//! LLM into core). First cut is hacky above L0; the belief *file format* is the durable part.

pub mod confidence;
pub mod hash;
pub mod keyword;
pub use confidence::StructuralConfidence;
pub use hash::{sha256, sha256_hex};

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub type Id = String;

/// Relation/edge kind. Core kinds are named; anything else is a namespaced plugin kind
/// (`Other("myplugin:analogous")`) — the registry decides its semantics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EdgeKind {
    Supports,
    Attacks,
    Supersedes,
    /// A deliberate retraction ("forget"): defeats its target with NO replacement claim — the
    /// distinction from `supersedes` (which means "a newer version of the same thing") matters,
    /// so `mem forget` doesn't masquerade as an update.
    Retracts,
    DerivedFrom,
    Refines,
    Adjudicates,
    /// JTMS assumption link: this belief is held *only because of* its target(s). It DOES NOT
    /// defeat its target — it points the other way (dependent → justification). A belief with
    /// `depends_on` edges goes OUT when ALL of its (in-force) justifications are defeated (proper
    /// Doyle in/out). Distinct from `supports` on purpose: `supports` is corroboration (V5 found
    /// 95% of sole-`supports` dependents are independently grounded, so withdrawing a supporter
    /// must NOT retract); only a separately-authored `depends_on` carries the justification contract.
    DependsOn,
    Other(String),
}

/// What a relation kind *does* to recall — the registry seam. Frontier-stage semantics
/// change the *current* set; surfacing-stage semantics (Annotate, and later Collapse/Boost)
/// change the ranked/deduped set without changing truth. First cut ships Defeat + Annotate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Semantic {
    /// Frontier-stage: an undefeated edge of this kind defeats its target.
    Defeat,
    /// Surfacing-stage default: records a relation, does not change the frontier.
    Annotate,
    /// Surfacing-stage — subject and object are the SAME proposition; recall shows ONE
    /// representative and folds the rest behind it. Does NOT touch the frontier — members
    /// stay current/durable/relivable; only the DISPLAY folds.
    Collapse,
    /// Frontier-stage, JTMS in/out: a `depends_on` edge runs *backwards* of a defeat — the
    /// SOURCE (dependent) belief is defeated when ALL of its in-force justification targets are
    /// defeated. It never defeats its target. See `defeated()`.
    Justify,
}

impl EdgeKind {
    /// Infallible: an unknown string becomes a namespaced `Other`.
    pub fn parse(s: &str) -> EdgeKind {
        match s {
            "supports" => EdgeKind::Supports,
            "attacks" => EdgeKind::Attacks,
            "supersedes" => EdgeKind::Supersedes,
            "retracts" => EdgeKind::Retracts,
            "derived_from" => EdgeKind::DerivedFrom,
            "refines" => EdgeKind::Refines,
            "adjudicates" => EdgeKind::Adjudicates,
            "depends_on" => EdgeKind::DependsOn,
            other => EdgeKind::Other(other.to_string()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            EdgeKind::Supports => "supports",
            EdgeKind::Attacks => "attacks",
            EdgeKind::Supersedes => "supersedes",
            EdgeKind::Retracts => "retracts",
            EdgeKind::DerivedFrom => "derived_from",
            EdgeKind::Refines => "refines",
            EdgeKind::Adjudicates => "adjudicates",
            EdgeKind::DependsOn => "depends_on",
            EdgeKind::Other(s) => s,
        }
    }

    /// THE registry seam. Today a match; later a pluggable `HashMap<String, Semantic>` that
    /// `memory-consolidate` / plugins populate when they register a relation type.
    pub fn semantic(&self) -> Semantic {
        match self {
            EdgeKind::Supersedes | EdgeKind::Adjudicates | EdgeKind::Retracts => Semantic::Defeat,
            // `depends_on` is JTMS: it moves the frontier, but backwards (defeats its SOURCE when
            // its targets all die), so it is its OWN stage — never `Defeat` (it must not defeat its
            // target) and never `Annotate` (it does change the frontier). See `defeated()`.
            EdgeKind::DependsOn => Semantic::Justify,
            // `same-as` is the Reducer's duplicate-fold edge: surfacing-stage, NOT a defeat — a
            // duplicate isn't false, just redundant, so it stays current and only the display folds.
            EdgeKind::Other(s) if s == "same-as" => Semantic::Collapse,
            _ => Semantic::Annotate, // supports/refines/attacks/derived_from/Other(..) annotate
        }
    }

    /// `attacks` alone is a *surfaced* conflict (Annotate), NOT a defeat — only an
    /// `adjudicates` verdict or a `supersedes` defeats.
    pub fn is_defeating(&self) -> bool {
        self.semantic() == Semantic::Defeat
    }

    /// Surfacing-stage duplicate fold: this edge marks subject and object as the SAME
    /// proposition. Recall shows one representative and folds the rest; the frontier is
    /// untouched (a collapsing edge never defeats — see `defeated()`).
    pub fn is_collapsing(&self) -> bool {
        self.semantic() == Semantic::Collapse
    }

    /// JTMS justification link (`depends_on`): frontier-stage, but defeats its SOURCE (not its
    /// target) once all the source's justifications are gone. See `defeated()`.
    pub fn is_justifying(&self) -> bool {
        self.semantic() == Semantic::Justify
    }

    /// Surfacing-stage subsumption: a "generic" relatedness edge (the proximity linker's
    /// `relates-to`, or `analogous`) is hidden at recall when a SPECIFIC edge already connects
    /// the same pair — it only surfaces when it's the sole link. Keeps expand/affordances clean.
    /// Truth/frontier are untouched; this purely dedupes the displayed set.
    pub fn is_generic(&self) -> bool {
        matches!(self, EdgeKind::Other(s) if s == "relates-to" || s == "analogous")
    }
}

/// The edge kind that says a repo id is now called something else (`Graph::renames`).
pub const RENAMED_TO: &str = "renamed-to";

#[derive(Debug, Clone)]
pub struct Edge {
    pub kind: EdgeKind,
    pub target: Id,
}

/// A reified relational belief: its claim is a triple `(subject) -kind-> (object)`. Every
/// *assertional* edge reifies into one of these so the relation can be argued/defeated
/// without touching either endpoint; only self-provenance (`derived_from`) stays inline.
#[derive(Debug, Clone)]
pub struct Relation {
    pub kind: EdgeKind,
    pub subject: Id,
    pub object: Id,
}

/// The deficiency / known-debt axis (design §3b) — ORTHOGONAL to confidence. A belief can be
/// maximally entrenched (definitely true) AND maximally deficient (a known compromise that should
/// change). None for ordinary beliefs. `forcing_constraint` is *why* the debt is accepted;
/// `revisit_when` is the trigger to rework it (when the constraint lifts, the debt should resurface —
/// modelled as a `blocked_on` edge to the constraint belief when one exists).
#[derive(Debug, Clone)]
pub struct Deficiency {
    pub severity: String,           // "low" | "medium" | "high"
    pub forcing_constraint: String, // why we accept the debt
    pub revisit_when: Option<String>, // the condition under which to rework it
}

/// Named aspects of HOW a belief is held (docs/design/aspects.md): small closed vocabularies,
/// never a number. Every field is optional; absent = unknown. Written at `mem remember` time by the
/// author (flags) and/or the prejudge, in an `aspects:` frontmatter block.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Aspects {
    /// finding | decision | rule | preference | procedure | warning | pointer | plan | lead |
    /// hypothesis | event | status
    pub kind: Option<String>,
    /// measured | observed | root_caused | read_in_code | inferred | hypothesis | told_by_user | mined
    pub grounding: Option<String>,
    /// descriptive | must | should | may
    pub force: Option<String>,
    /// durable | until | snapshot | historical
    pub temporality: Option<String>,
    /// branch | repo | cross_project | personal
    pub generality: Option<String>,
    /// Who may see it: public | team | private. Unknown is treated as private (fail closed).
    pub audience: Option<String>,
    /// Where it holds, free text: "staging", "this machine", "Next 16".
    pub context: Option<String>,
    /// For `temporality: until` — the condition that ends it.
    pub until: Option<String>,
    /// For `temporality: snapshot` — when it was true.
    pub as_of: Option<String>,
    /// Records something that failed, was ruled out, or a corrected misconception.
    pub negative: bool,
    /// Who set the aspects: `author`, `judge:<model>`, or `author+judge:<model>`.
    pub tagged_by: Option<String>,
}

impl Aspects {
    /// The closed vocabularies. Free-text aspects (context/until/as_of) aren't listed.
    pub const VOCAB: &'static [(&'static str, &'static [&'static str])] = &[
        ("kind", &["finding", "decision", "rule", "preference", "procedure", "warning", "pointer", "plan", "lead", "hypothesis", "event", "status"]),
        ("grounding", &["measured", "observed", "root_caused", "read_in_code", "inferred", "hypothesis", "told_by_user", "mined"]),
        ("force", &["descriptive", "must", "should", "may"]),
        ("temporality", &["durable", "until", "snapshot", "historical"]),
        ("generality", &["branch", "repo", "cross_project", "personal"]),
        ("audience", &["public", "team", "private"]),
    ];

    pub fn is_empty(&self) -> bool {
        *self == Aspects { tagged_by: self.tagged_by.clone(), ..Aspects::default() }
    }

    /// Set one aspect by name, validating closed vocabularies (`-` and `_` are interchangeable).
    pub fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
        let key = key.trim().replace('-', "_");
        let v = value.trim();
        if v.is_empty() || v == "null" {
            return Ok(());
        }
        if let Some((_, allowed)) = Self::VOCAB.iter().find(|(k, _)| *k == key) {
            let norm = v.to_lowercase().replace(['-', ' '], "_");
            if !allowed.contains(&norm.as_str()) {
                return Err(format!("{key} must be one of: {}", allowed.join(", ")));
            }
            let slot = match key.as_str() {
                "kind" => &mut self.kind,
                "grounding" => &mut self.grounding,
                "force" => &mut self.force,
                "temporality" => &mut self.temporality,
                "generality" => &mut self.generality,
                _ => &mut self.audience,
            };
            *slot = Some(norm);
            return Ok(());
        }
        let one_line = v.replace('\n', " ");
        match key.as_str() {
            "context" => self.context = Some(one_line),
            "until" => self.until = Some(one_line),
            "as_of" => self.as_of = Some(one_line),
            "negative" => self.negative = matches!(v, "true" | "yes" | "1"),
            "tagged_by" => self.tagged_by = Some(one_line),
            _ => return Err(format!("unknown aspect `{key}`")),
        }
        Ok(())
    }

    /// Fill every unset aspect from `other` (author values win over judge values).
    pub fn fill_from(&mut self, other: &Aspects) {
        fn f(a: &mut Option<String>, b: &Option<String>) {
            if a.is_none() {
                a.clone_from(b);
            }
        }
        f(&mut self.kind, &other.kind);
        f(&mut self.grounding, &other.grounding);
        f(&mut self.force, &other.force);
        f(&mut self.temporality, &other.temporality);
        f(&mut self.generality, &other.generality);
        f(&mut self.audience, &other.audience);
        f(&mut self.context, &other.context);
        f(&mut self.until, &other.until);
        f(&mut self.as_of, &other.as_of);
        self.negative |= other.negative;
    }

    /// Who may see this belief; unknown is private (fail closed: nothing untagged leaks when a
    /// store is read in a less trusted context).
    pub fn audience(&self) -> &str {
        self.audience.as_deref().unwrap_or("private")
    }

    /// Rank for audience comparisons: public 0 < team 1 < private 2.
    pub fn audience_rank(a: &str) -> u8 {
        match a {
            "public" => 0,
            "team" => 1,
            _ => 2,
        }
    }

    /// The `aspects:` frontmatter block (empty string when there's nothing to write).
    pub fn to_frontmatter(&self) -> String {
        if self.is_empty() {
            return String::new();
        }
        let mut s = String::from("aspects:\n");
        let mut put = |k: &str, v: &Option<String>| {
            if let Some(v) = v {
                s.push_str(&format!("  {k}: {}\n", one_line(v)));
            }
        };
        put("kind", &self.kind);
        put("grounding", &self.grounding);
        put("force", &self.force);
        put("temporality", &self.temporality);
        put("generality", &self.generality);
        put("audience", &self.audience);
        put("context", &self.context);
        put("until", &self.until);
        put("as_of", &self.as_of);
        put("negative", &self.negative.then(|| "true".to_string()));
        put("tagged_by", &self.tagged_by);
        s
    }
}

#[derive(Debug, Clone, Default)]
pub struct Belief {
    pub id: Id,
    pub slug: String,
    pub claim: String,
    pub project_scope: bool,
    pub author_kind: String,
    /// Author identity (e.g. a linker id like `judge@1` / `proximity@1`, or `cli`). Lets the
    /// CLI tell a regenerable machine edge from a human-authored one.
    pub author_id: String,
    /// Whom the writer says it was: its conversation, the program it used, and what backs the claim.
    /// Like the author, these are the writer's own words.
    pub session: String,
    pub client: String,
    pub refs: Vec<String>,
    /// What the `mem` that filed it saw for itself, in the order it was written: `via`, `signin`,
    /// `account`, … A writer can't set these. Empty for memories filed before 2026-12-29.
    pub received: Vec<(String, String)>,
    pub directness: String,
    pub source_weight: f32,
    pub asserted: Option<f32>,
    pub edges: Vec<Edge>,
    /// Set iff this belief IS a reified relation (an edge-belief). When present, the belief
    /// asserts *about* two other beliefs and is hidden from recall's surfaced set.
    pub relation: Option<Relation>,
    /// Home scope tag: "" / "global" (everywhere), "repo:<id>" (repo canon),
    /// "repo:<id>@<branch>" (written on a branch), "product:<p>", "machine:<host>" or
    /// "toolchain:<t>". Recall filters by the active tags (see `also_in`); filtering the subgraph
    /// BEFORE resolving the frontier gives branch divergence for free.
    pub scope: String,
    /// More scope tags the belief also holds in (`also_in: [product:swimply, toolchain:rust]`),
    /// beside its home `scope`. Visible wherever ANY of them is active. Kept out of `scope` so a
    /// binary that predates scope sets still files the belief under its home.
    pub also_in: Vec<String>,
    /// ISO-8601 transaction time (when recorded). Lexically ordered. Lets the judge only
    /// propose supersedes from the genuinely-newer belief.
    pub txn_time: String,
    /// What it was made from (`derived_from`, the first). For a promoted memory, its branch original.
    pub derived_from: Option<Id>,
    /// When the original of a copy was recorded, once looked up ([`Graph::date_copies`]); else empty.
    pub first_said: String,
    /// Bitemporal validity window: when the claim was true IN THE WORLD, as opposed to when
    /// we recorded it (`txn_time`). ISO dates, lexically ordered; either bound may be absent
    /// (`valid_time: null` → both None = "no dated validity claimed"). A belief with
    /// `valid_until` in the past is not *wrong*, it's *historical* — `mem relive` uses this
    /// to separate "we believed it then" from "and it was still true of the world then".
    pub valid_from: Option<String>,
    pub valid_until: Option<String>,
    /// Known-debt envelope (§3b), present iff this belief records a compromise. Orthogonal to
    /// confidence: a deficient belief is still true and current — it just should change.
    pub deficiency: Option<Deficiency>,
    /// How it is held (kind, grounding, force, …); see [`Aspects`].
    pub aspects: Aspects,
    /// Free-text markdown body (everything after the frontmatter). For a reified edge-belief this
    /// is the Linker's rationale / carry-over note; for a content belief it's the `--body` detail.
    /// Empty when absent. Surfaced by `mem expand` so a defeating edge can carry the displaced point.
    pub body: String,
}

impl Belief {
    /// When this was first claimed. Compare two beliefs' ages by this, never by `txn_time`: promoting a
    /// June memory in December records a copy dated December, which looked newer than its own correction.
    pub fn said(&self) -> &str {
        if self.first_said.is_empty() { &self.txn_time } else { &self.first_said }
    }

    /// It is the user's own word: they told an agent, or wrote it themselves.
    pub fn from_user(&self) -> bool {
        self.author_kind == "human" || self.aspects.grounding.as_deref() == Some("told_by_user")
    }

    /// A decision, rule or preference of the user's. Only their own word replaces it: anything else that
    /// goes against it is shown beside it, for them to settle (docs/design/settling.md).
    pub fn users_call(&self) -> bool {
        self.from_user() && matches!(self.aspects.kind.as_deref(), Some("decision" | "rule" | "preference"))
    }

    /// Was this claim — per its declared validity window — true of the world at `date`?
    /// (ISO date or datetime; only date parts are compared.) A belief with no window claims
    /// no dated validity → true. This is the bitemporal second axis: `as_of` answers "did we
    /// BELIEVE it then", `valid_at` answers "was it true OF THE WORLD then".
    pub fn valid_at(&self, date: &str) -> bool {
        let d = &date[..date.len().min(10)];
        if let Some(from) = &self.valid_from {
            if d < &from[..from.len().min(10)] {
                return false;
            }
        }
        if let Some(until) = &self.valid_until {
            if d > &until[..until.len().min(10)] {
                return false;
            }
        }
        true
    }

    /// Parse one belief markdown file (YAML-ish frontmatter). Hand-rolled, zero-dep.
    pub fn parse(text: &str) -> Option<Belief> {
        let mut fm: Vec<&str> = Vec::new();
        let mut body_lines: Vec<&str> = Vec::new();
        let mut state = 0u8; // 0 = before frontmatter, 1 = inside frontmatter, 2 = body
        for line in text.lines() {
            if state < 2 && line.trim_end() == "---" {
                state += 1;
                continue;
            }
            match state {
                1 => fm.push(line),
                2 => body_lines.push(line),
                _ => {}
            }
        }
        if fm.is_empty() {
            return None;
        }

        let mut b = Belief::default();
        let mut section = String::new();
        let mut collecting_claim = false;
        let mut pending_edge_kind: Option<EdgeKind> = None;
        let mut in_derived = false; // inside provenance's `derived_from:` list
        let mut in_refs = false; // ... or its `refs:` list
        let (mut rel_kind, mut rel_subj, mut rel_obj) =
            (None::<EdgeKind>, String::new(), String::new());
        let (mut def_sev, mut def_fc, mut def_rw) =
            (String::new(), String::new(), None::<String>);

        for line in fm {
            let indent = line.len() - line.trim_start().len();
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if collecting_claim {
                if indent >= 4 {
                    if !b.claim.is_empty() {
                        b.claim.push(' ');
                    }
                    b.claim.push_str(trimmed);
                    continue;
                }
                collecting_claim = false;
            }

            if indent == 0 {
                let key = trimmed.split(':').next().unwrap_or("");
                let val = trimmed.splitn(2, ':').nth(1).unwrap_or("").trim();
                match key {
                    "id" => b.id = val.to_string(),
                    "slug" => b.slug = val.to_string(),
                    "scope" => b.scope = val.to_string(),
                    "also_in" => {
                        b.also_in = val
                            .trim_start_matches('[')
                            .trim_end_matches(']')
                            .split(',')
                            .map(|t| t.trim().trim_matches(|c| c == '"' || c == '\'').to_string())
                            .filter(|t| !t.is_empty())
                            .collect();
                        section = "also_in".into();
                    }
                    "kind" => {
                        if val == "project-scope" {
                            b.project_scope = true;
                        }
                    }
                    other => section = other.to_string(),
                }
            } else {
                match section.as_str() {
                    "claim" => {
                        if trimmed.starts_with("text:") {
                            collecting_claim = true;
                            b.claim.clear();
                        }
                    }
                    "author" => {
                        if let Some(v) = trimmed.strip_prefix("kind:") {
                            b.author_kind = v.trim().to_string();
                        } else if let Some(v) = trimmed.strip_prefix("id:") {
                            b.author_id = v.trim().to_string();
                        }
                    }
                    "confidence" => {
                        if let Some(v) = trimmed.strip_prefix("directness:") {
                            b.directness = v.trim().to_string();
                        } else if let Some(v) = trimmed.strip_prefix("source_weight:") {
                            b.source_weight = v.trim().parse().unwrap_or(0.0);
                        } else if let Some(v) = trimmed.strip_prefix("asserted:") {
                            let v = v.trim();
                            b.asserted = if v == "null" { None } else { v.parse().ok() };
                        }
                    }
                    "edges" => {
                        if let Some(v) = trimmed.strip_prefix("- kind:") {
                            pending_edge_kind = Some(EdgeKind::parse(v.trim()));
                        } else if let Some(v) = trimmed.strip_prefix("target:") {
                            if let Some(k) = pending_edge_kind.take() {
                                let target =
                                    v.trim().split_whitespace().next().unwrap_or("").to_string();
                                if !target.is_empty() {
                                    b.edges.push(Edge { kind: k, target });
                                }
                            }
                        }
                    }
                    "also_in" => {
                        if let Some(t) = trimmed.strip_prefix("- ") {
                            let t = t.trim().trim_matches(|c| c == '"' || c == '\'');
                            if !t.is_empty() {
                                b.also_in.push(t.to_string());
                            }
                        }
                    }
                    // reified relation (edge-belief): kind/subject/object over two belief-ids
                    "relation" => {
                        if let Some(v) = trimmed.strip_prefix("kind:") {
                            rel_kind = Some(EdgeKind::parse(v.trim()));
                        } else if let Some(v) = trimmed.strip_prefix("subject:") {
                            rel_subj = v.trim().split_whitespace().next().unwrap_or("").to_string();
                        } else if let Some(v) = trimmed.strip_prefix("object:") {
                            rel_obj = v.trim().split_whitespace().next().unwrap_or("").to_string();
                        }
                    }
                    // `valid_time` nests one level deeper (start:/end: at indent 4); those two
                    // key names appear nowhere else under provenance, so flat matching is safe.
                    "provenance" => {
                        if let Some(v) = trimmed.strip_prefix("- ") {
                            if in_derived && b.derived_from.is_none() {
                                b.derived_from = v.split_whitespace().next().map(String::from);
                            }
                            if in_refs {
                                b.refs.push(v.trim().to_string());
                            }
                        } else {
                            in_derived = trimmed == "derived_from:";
                            in_refs = trimmed == "refs:";
                        }
                        if let Some(v) = trimmed.strip_prefix("session:") {
                            b.session = v.trim().to_string();
                        } else if let Some(v) = trimmed.strip_prefix("client:") {
                            b.client = v.trim().to_string();
                        }
                        if let Some(v) = trimmed.strip_prefix("txn_time:") {
                            b.txn_time = v.trim().to_string();
                        } else if let Some(v) = trimmed.strip_prefix("start:") {
                            let v = v.trim();
                            if !v.is_empty() && v != "null" && b.valid_from.is_none() {
                                b.valid_from = Some(v.to_string());
                            }
                        } else if let Some(v) = trimmed.strip_prefix("end:") {
                            let v = v.trim();
                            if !v.is_empty() && v != "null" && b.valid_until.is_none() {
                                b.valid_until = Some(v.to_string());
                            }
                        }
                    }
                    "received" => {
                        if let Some((k, v)) = trimmed.split_once(':') {
                            b.received.push((k.trim().to_string(), v.trim().to_string()));
                        }
                    }
                    // named aspects: `key: value`, single line each; unknown values are ignored
                    // on read (a newer vocabulary must not make old binaries drop the belief).
                    "aspects" => {
                        if let Some((k, v)) = trimmed.split_once(':') {
                            let _ = b.aspects.set(k, v);
                        }
                    }
                    // known-debt envelope (§3b): free-text values, single line each.
                    "deficiency" => {
                        if let Some(v) = trimmed.strip_prefix("severity:") {
                            def_sev = v.trim().to_string();
                        } else if let Some(v) = trimmed.strip_prefix("forcing_constraint:") {
                            def_fc = v.trim().to_string();
                        } else if let Some(v) = trimmed.strip_prefix("revisit_when:") {
                            let v = v.trim();
                            def_rw = if v.is_empty() || v == "null" { None } else { Some(v.to_string()) };
                        }
                    }
                    _ => {}
                }
            }
        }

        if b.id.is_empty() {
            return None;
        }
        b.body = body_lines.join("\n").trim().to_string();
        if let (Some(kind), false, false) = (rel_kind, rel_subj.is_empty(), rel_obj.is_empty()) {
            b.relation = Some(Relation { kind, subject: rel_subj, object: rel_obj });
        }
        // a deficiency needs at least its forcing_constraint to be meaningful
        if !def_fc.is_empty() {
            b.deficiency = Some(Deficiency {
                severity: if def_sev.is_empty() { "medium".into() } else { def_sev },
                forcing_constraint: def_fc,
                revisit_when: def_rw,
            });
        }
        Some(b)
    }
}

/// `s` on one line. Frontmatter is read a line at a time, so a line break in a value would start a
/// field of its own: that is how a save once forged another author and hid a true memory.
pub fn one_line(s: &str) -> String {
    s.split(|c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')).filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" ").trim().to_string()
}

/// Cosine similarity between two equal-length vectors; 0.0 on degenerate input.
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let (mut dot, mut na, mut nb) = (0.0f32, 0.0f32, 0.0f32);
    for i in 0..a.len() {
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    dot / (na.sqrt() * nb.sqrt())
}

// --- the Linker surface (trait + value types; impls live in memory-consolidate) ----------

/// A single ordinal confidence scale (no float, no taxonomy — add dimensions later if forced).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confidence {
    Weak,
    Plausible,
    Strong,
}
impl Confidence {
    pub fn weight(self) -> f32 {
        match self {
            Confidence::Weak => 0.4,
            Confidence::Plausible => 0.65,
            Confidence::Strong => 0.9,
        }
    }
}

/// Cost class — the gate for cheaper-model tiering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Cheap,
    Mid,
    Expensive,
}

/// When a linker runs — the "sleep stages".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cadence {
    OnWrite,
    Nrem,
    Rem,
    OnDemand,
}

/// An author's relationship *hint* — a low-trust proposal the Linker consumes (never an edge).
#[derive(Debug, Clone)]
pub struct Hint {
    pub kind: EdgeKind,
    pub target_ref: String, // slug or id
}

/// A drafted edge — what a Linker PROPOSES. The consolidator is the sole writer; linkers
/// never commit, which keeps BYO-linkers safe and lets the agreement layer be one-point-reversible.
#[derive(Debug, Clone)]
pub struct LinkProposal {
    pub kind: EdgeKind,
    pub subject: Id,
    pub object: Id,
    pub confidence: Confidence,
    pub rationale: String,
    pub linker: String, // id@version of the proposing linker
}

/// What a linker gets to look at.
pub struct LinkCtx<'a> {
    pub new: &'a Belief,
    pub graph: &'a Graph,
    pub vectors: &'a HashMap<Id, Vec<f32>>,
    pub hints: &'a [Hint],
}

/// Bring-your-own-linker. Declares its cost/cadence so the orchestrator can schedule + budget;
/// `link` returns drafts, never writes.
pub trait Linker {
    fn id(&self) -> &str;
    fn tier(&self) -> Tier;
    fn cadence(&self) -> Cadence;
    fn link(&self, ctx: &LinkCtx) -> Vec<LinkProposal>;
}

// --- ids + time (shared by the surface so edge-beliefs get stable ids) -------------------

/// Content id: `b_` + first 12 hex chars of sha256(seed) — the ROADMAP "real content ids"
/// scheme, replacing the SipHash placeholder (same `b_` + 12-hex shape, so old and new ids
/// coexist; ids are opaque and the store is append-only, so nothing re-keys). The id hashes
/// the OBSERVATION (callers seed with claim + txn_time, or a full idempotency key for
/// derived beliefs like promotes/edges), so re-observing the same fact is a NEW belief and
/// dedup stays a recall-time clustering problem (the Reducer), not an ingest-time identity
/// problem. Stable for a given seed → idempotent edge/promote ids, exactly as before.
pub fn content_id(seed: &str) -> String {
    format!("b_{}", &hash::sha256_hex(seed.as_bytes())[..12])
}

pub fn iso_now() -> String {
    let dur = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = dur.as_secs();
    let millis = dur.subsec_millis();
    let z = (secs / 86400) as i64 + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let (y, m, d) = (y + if m <= 2 { 1 } else { 0 }, m, d);
    let sod = secs % 86400;
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{millis:03}Z", sod / 3600, (sod % 3600) / 60, sod % 60)
}

// --- worlds (design §5 / V3) -------------------------------------------------------------
//
// A world is a NAMED SET OF HEADS over the one shared, immutable belief DAG: an `assumption`
// (its identity — the tie-breaker a reducer needs to *select* among co-live beliefs) plus a
// `suppress` set (belief refs whose *defeating* edges are dropped before frontier resolution,
// so the beliefs they defeated stay live). V3 measured that BOTH halves are load-bearing:
// bi-temporal soft-delete alone reconstructs a dissent world 0/3; suppress-then-refixpoint
// reinstates it 3/3, and the assumption is what lets the L3 reducer pick the dissent answer.

/// A parallel reality over the shared belief DAG. Pure value type — loading (worlds.json)
/// lives in the surface layer; core only *resolves* a world into a frontier.
#[derive(Debug, Clone, Default)]
pub struct World {
    pub name: String,
    /// The world's identity: the working assumption under which its frontier is the truth.
    /// Threaded into the L3 reduction prompt so the reducer can select world-relatively.
    pub assumption: String,
    /// Belief refs (slug or id) whose defeating edges are dropped on this world's frontier.
    /// Suppressing the RELATION (the defeat), not the proposition — the belief itself stays.
    pub suppress: Vec<String>,
    pub is_default: bool,
}

/// An in-memory belief graph for one corpus / world `main`.
///
/// THE BACKEND SEAM. Fields are private; every consumer goes through the accessors below
/// (`iter`/`content`/`relations`/`by_id`/`current_content`/`adjacency`), so this struct is the
/// only thing that knows beliefs live in a `Vec` loaded from `.md` files. Swapping in an
/// embedded database means reimplementing THIS, not touching the callers. Per the L0 contract
/// (belief files are the durable part, everything above is derived and disposable), a DB
/// backend should be a regenerable INDEX over the files, not a second source of truth.
/// See `docs/design/storage-backends.md` — LadybugDB (`lbug`) is the standing candidate.
pub struct Graph {
    beliefs: Vec<Belief>,
    id_index: HashMap<Id, usize>,
    slug_index: HashMap<String, Vec<usize>>,
}

/// What a ref (id or slug) names in a graph.
pub enum Named<'a> {
    Nothing,
    One(&'a Belief),
    /// Different memories share this slug, newest first. Only an id tells them apart.
    Several(Vec<&'a Belief>),
}

impl Graph {
    pub fn from_beliefs(beliefs: Vec<Belief>) -> Graph {
        let mut id_index = HashMap::new();
        let mut slug_index: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, b) in beliefs.iter().enumerate() {
            id_index.insert(b.id.clone(), i);
            slug_index.entry(b.slug.clone()).or_default().push(i);
        }
        Graph { beliefs, id_index, slug_index }
    }

    /// Copies (promoted memories) whose original's date isn't known yet, with that original.
    pub fn undated_copies(&self) -> Vec<Id> {
        self.beliefs.iter().filter(|b| b.relation.is_none() && b.first_said.is_empty()).filter_map(|b| b.derived_from.clone()).collect()
    }

    /// Give each copy the date of its original, found in `from`. Only a belief with the very same claim
    /// is a copy: one that was worked out from another is as new as it says.
    pub fn date_copies(&mut self, from: &Graph) {
        for b in &mut self.beliefs {
            let of = b.derived_from.as_ref().and_then(|id| from.by_id(id));
            if let Some(o) = of.filter(|o| o.claim == b.claim && !o.said().is_empty() && o.said() < b.said()) {
                b.first_said = o.said().to_string();
            }
        }
    }

    pub fn load_dir(dir: &Path) -> std::io::Result<Graph> {
        let mut beliefs = Vec::new();
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) == Some("md") {
                let text = fs::read_to_string(&path)?;
                if let Some(b) = Belief::parse(&text) {
                    beliefs.push(b);
                }
            }
        }
        beliefs.sort_by(|a, b| a.slug.cmp(&b.slug));
        Ok(Graph::from_beliefs(beliefs))
    }

    pub fn get(&self, slug: &str) -> Option<&Belief> {
        self.slug_index.get(slug).and_then(|v| v.last()).map(|&i| &self.beliefs[i])
    }

    /// O(1) lookup by belief id.
    pub fn by_id(&self, id: &str) -> Option<&Belief> {
        self.id_index.get(id).map(|&i| &self.beliefs[i])
    }

    /// What an id or a slug names (an id wins). Slugs written before they carried a tag of the whole
    /// claim are its first six words, so unrelated memories can share one. Copies of one claim (a
    /// promoted memory and its branch original) are the same memory: the newest answers for them.
    pub fn named(&self, r: &str) -> Named<'_> {
        if let Some(b) = self.by_id(r) {
            return Named::One(b);
        }
        let mut all: Vec<&Belief> = self.slug_index.get(r).into_iter().flatten().map(|&i| &self.beliefs[i]).collect();
        all.sort_by(|a, b| b.txn_time.cmp(&a.txn_time).then_with(|| b.id.cmp(&a.id)));
        match all[..] {
            [] => Named::Nothing,
            [first, ref rest @ ..] if rest.iter().all(|b| b.claim == first.claim) => Named::One(first),
            _ => Named::Several(all),
        }
    }

    /// id-or-slug → canonical id. None when the slug is shared by different memories: see [`Graph::named`].
    pub fn resolve_ref(&self, r: &str) -> Option<Id> {
        match self.named(r) {
            Named::One(b) => Some(b.id.clone()),
            _ => None,
        }
    }

    /// What to call a belief so that the name leads back to it: its slug, or its id when a different
    /// memory here has the same slug.
    pub fn name<'a>(&self, b: &'a Belief) -> &'a str {
        let shared = self.slug_index.get(&b.slug).into_iter().flatten().any(|&i| self.beliefs[i].claim != b.claim);
        if shared { &b.id } else { &b.slug }
    }

    pub fn len(&self) -> usize {
        self.beliefs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.beliefs.is_empty()
    }

    /// Every belief — content AND edge-beliefs.
    pub fn iter(&self) -> impl Iterator<Item = &Belief> {
        self.beliefs.iter()
    }

    /// Content beliefs only (the propositions; edge-beliefs excluded).
    pub fn content(&self) -> impl Iterator<Item = &Belief> {
        self.beliefs.iter().filter(|b| b.relation.is_none())
    }

    /// Edge-beliefs, each with its reified relation.
    pub fn relations(&self) -> impl Iterator<Item = (&Belief, &Relation)> {
        self.beliefs.iter().filter_map(|b| b.relation.as_ref().map(|r| (b, r)))
    }

    /// The repo renames in force: (edge-belief id, old scope, new scope), both `repo:<id>`. A rename is
    /// an edge-belief of kind [`RENAMED_TO`] between two scope names instead of two beliefs, and a
    /// retraction takes it back, as for any edge. Works on a graph that holds only the renames and
    /// what can defeat them, which is all this resolves.
    pub fn renames(&self) -> Vec<(Id, String, String)> {
        let mut near: HashSet<&str> =
            self.relations().filter(|(_, r)| r.kind.as_str() == RENAMED_TO).map(|(b, _)| b.id.as_str()).collect();
        if near.is_empty() {
            return Vec::new();
        }
        loop {
            let more: Vec<&str> = self
                .relations()
                .filter(|(b, r)| r.kind.is_defeating() && near.contains(r.object.as_str()) && !near.contains(b.id.as_str()))
                .map(|(b, _)| b.id.as_str())
                .collect();
            if more.is_empty() {
                break;
            }
            near.extend(more);
        }
        let part = Graph::from_beliefs(self.iter().filter(|b| near.contains(b.id.as_str())).cloned().collect());
        let defeated = part.defeated();
        let mut out: Vec<(&str, Id, String, String)> = part
            .relations()
            .filter(|(b, r)| r.kind.as_str() == RENAMED_TO && !defeated.contains(&b.id))
            .map(|(b, r)| (b.txn_time.as_str(), b.id.clone(), r.subject.clone(), r.object.clone()))
            .collect();
        out.sort(); // oldest first, so the newest of two wins in a map
        out.into_iter().map(|(_, id, from, to)| (id, from, to)).collect()
    }

    /// The surfaced set: undefeated content beliefs. Takes `defeated` so a caller that also
    /// needs the defeat set for adjacency/fold pays for ONE frontier resolution, not three.
    pub fn current_content(&self, defeated: &HashSet<Id>) -> Vec<&Belief> {
        self.content().filter(|b| !defeated.contains(&b.id)).collect()
    }

    /// Index from belief-id → the in-force (undefeated) edge-beliefs touching it (as subject
    /// or object). Deterministic; powers recall affordances + `mem expand`.
    pub fn adjacency(&self, defeated: &HashSet<Id>) -> HashMap<Id, Vec<Relation>> {
        let mut adj: HashMap<Id, Vec<Relation>> = HashMap::new();
        for (b, r) in self.relations() {
            if defeated.contains(&b.id) {
                continue; // a defeated edge is no longer in force
            }
            adj.entry(r.subject.clone()).or_default().push(r.clone());
            if r.object != r.subject {
                adj.entry(r.object.clone()).or_default().push(r.clone()); // avoid double-add on self-anchored edges (forget)
            }
        }
        adj
    }

    /// The current beliefs that `id` and a live `attacks` edge set against each other, whichever way
    /// it points. Nothing for a defeated belief: that dispute is settled.
    pub fn disputes(&self, id: &str, defeated: &HashSet<Id>) -> Vec<&Belief> {
        let mut out: Vec<&Belief> = Vec::new();
        if defeated.contains(id) {
            return out;
        }
        for (e, r) in self.relations() {
            if r.kind != EdgeKind::Attacks || defeated.contains(&e.id) {
                continue;
            }
            let other = if r.subject == id { &r.object } else if r.object == id { &r.subject } else { continue };
            if other == id || defeated.contains(other) || out.iter().any(|b| b.id == *other) {
                continue;
            }
            out.extend(self.by_id(other));
        }
        out
    }

    /// **Frontier resolution.** Returns the DEFEATED ids on `main`. Honors BOTH inline defeating
    /// edges (corpus back-compat) and reified `Relation` edge-beliefs, via `EdgeKind::semantic()`.
    ///
    /// Two defeat modes with DIFFERENT monotonicity (the eval caught the bug of conflating them):
    ///  - `supersedes` is a VERSION CHAIN → **monotonic**. Once a belief is superseded it stays
    ///    superseded even when its superseder is itself superseded — a newer version (v3) can't
    ///    revive the oldest (v1). So a belief defeated *by supersession* STILL fires its own
    ///    `supersedes` edges (the chain keeps biting forward). Only a *verdict* against the
    ///    superseder un-supersedes it.
    ///  - `adjudicates`/`retracts` are VERDICTS → **non-monotonic**. A defeated verdict bites
    ///    nothing, so a verdict-of-a-verdict (or forgetting a retraction) reinstates the original.
    ///    A belief defeated *by a verdict* fires nothing.
    pub fn defeated(&self) -> HashSet<Id> {
        self.defeated_with(&HashSet::new())
    }

    /// **World-relative frontier resolution** (design §5 / V3): `defeated()` with a suppress
    /// set. A defeating edge does NOT bite when its SOURCE is suppressed — for an inline edge
    /// the source is the belief carrying it; for a reified edge-belief either the relation's
    /// `subject` (the usual world author's handle) or the carrier edge-belief itself (to
    /// suppress one specific relation) may be named. Suppression drops the DEFEAT, never the
    /// belief: everything stays loaded, reachable, and relivable — the fixpoint just re-runs
    /// without those edges, which is exactly how a dissent world reinstates what `main` defeated.
    /// `suppress` holds resolved belief IDS — use `resolve_suppress` on a `World`'s refs first.
    pub fn defeated_with(&self, suppress: &HashSet<Id>) -> HashSet<Id> {
        let mut defeated: HashSet<Id> = HashSet::new(); // all defeated (supersession OR verdict)
        let mut by_verdict: HashSet<Id> = HashSet::new(); // defeated by a non-monotonic kind

        // JTMS justification map (`depends_on`): dependent-id → its justification targets, each
        // tagged with the carrier whose defeat removes that edge (None = inline edge, always in
        // force; Some(eb) = a reified edge-belief, in force only while undefeated). Built once;
        // empty on every corpus/real store today (no `depends_on` edges yet), so the closure below
        // is inert and `defeated()` is unchanged until a Linker authors them. (V5/N4.)
        let mut dep_map: HashMap<Id, Vec<(Id, Option<Id>)>> = HashMap::new();
        for b in &self.beliefs {
            for e in &b.edges {
                if matches!(e.kind, EdgeKind::DependsOn) && self.id_index.contains_key(&e.target) {
                    dep_map.entry(b.id.clone()).or_default().push((e.target.clone(), None));
                }
            }
            if let Some(r) = &b.relation {
                if matches!(r.kind, EdgeKind::DependsOn)
                    && self.id_index.contains_key(&r.subject)
                    && self.id_index.contains_key(&r.object)
                {
                    dep_map
                        .entry(r.subject.clone())
                        .or_default()
                        .push((r.object.clone(), Some(b.id.clone())));
                }
            }
        }

        for _ in 0..(self.beliefs.len() + 5) {
            let (mut next, mut next_v): (HashSet<Id>, HashSet<Id>) = (HashSet::new(), HashSet::new());
            for b in &self.beliefs {
                // `supersedes` (monotonic): fires unless this belief was VERDICT-defeated — a
                // supersession-defeated belief keeps superseding its own targets (chain persists).
                // A SUPPRESSED source (world semantics) never fires its defeats at all.
                if !by_verdict.contains(&b.id) && !suppress.contains(&b.id) {
                    for e in &b.edges {
                        if matches!(e.kind, EdgeKind::Supersedes) && self.id_index.contains_key(&e.target) {
                            next.insert(e.target.clone());
                        }
                    }
                    // A reified one is judged by the belief it speaks for too: once a verdict says that one
                    // is wrong, what it replaced holds again.
                    if let Some(r) = &b.relation {
                        if matches!(r.kind, EdgeKind::Supersedes) && self.id_index.contains_key(&r.object)
                            && !suppress.contains(&r.subject) && !by_verdict.contains(&r.subject)
                        {
                            next.insert(r.object.clone());
                        }
                    }
                }
                // verdicts (`adjudicates`/`retracts`/any other defeating kind): non-monotonic —
                // fire only if this belief is fully current (and not world-suppressed).
                if !defeated.contains(&b.id) && !suppress.contains(&b.id) {
                    for e in &b.edges {
                        if e.kind.is_defeating() && !matches!(e.kind, EdgeKind::Supersedes)
                            && self.id_index.contains_key(&e.target)
                        {
                            next.insert(e.target.clone());
                            next_v.insert(e.target.clone());
                        }
                    }
                    if let Some(r) = &b.relation {
                        if r.kind.is_defeating() && !matches!(r.kind, EdgeKind::Supersedes)
                            && self.id_index.contains_key(&r.object)
                            && !suppress.contains(&r.subject)
                            // A verdict one belief gives on another falls with the belief that gives it. A
                            // `forget` names its own target, so it has no such belief.
                            && (r.subject == r.object || !by_verdict.contains(&r.subject))
                        {
                            next.insert(r.object.clone());
                            next_v.insert(r.object.clone());
                        }
                    }
                }
            }
            // JTMS closure (`depends_on`): a belief goes OUT when it has ≥1 in-force justification
            // and ALL of them are defeated. Iterate to internal closure so a chain a→b→c collapses
            // fully within this outer step; cascades compose with the native defeat above. A belief
            // whose justification EDGES are all removed (carrier defeated) is left alone — that's a
            // retracted dependency, not a retracted belief (conservative: never over-retract).
            if !dep_map.is_empty() {
                loop {
                    let mut changed = false;
                    for (dependent, js) in &dep_map {
                        if next.contains(dependent) {
                            continue;
                        }
                        let active: Vec<&Id> = js
                            .iter()
                            .filter(|(_, carrier)| carrier.as_ref().map_or(true, |c| !next.contains(c)))
                            .map(|(tgt, _)| tgt)
                            .collect();
                        if !active.is_empty() && active.iter().all(|j| next.contains(*j)) {
                            next.insert(dependent.clone());
                            changed = true;
                        }
                    }
                    if !changed {
                        break;
                    }
                }
            }

            if next == defeated && next_v == by_verdict {
                return defeated;
            }
            defeated = next;
            by_verdict = next_v;
        }
        defeated
    }

    /// Beliefs on the current `main` frontier (not defeated). Includes edge-beliefs; callers
    /// that surface to a human should additionally drop `relation.is_some()`.
    pub fn current(&self) -> Vec<&Belief> {
        let d = self.defeated();
        self.beliefs.iter().filter(|b| !d.contains(&b.id)).collect()
    }

    /// Resolve a `World`'s suppress refs (slug or id) → canonical ids for `defeated_with`.
    /// Unknown refs are dropped silently — a world file may name beliefs outside this scope.
    pub fn resolve_suppress(&self, refs: &[String]) -> HashSet<Id> {
        refs.iter().filter_map(|r| self.resolve_ref(r)).collect()
    }

    /// The frontier a `World` sees: suppress-then-refixpoint (V3's load-bearing operation).
    pub fn defeated_in(&self, world: &World) -> HashSet<Id> {
        self.defeated_with(&self.resolve_suppress(&world.suppress))
    }

    /// **Bitemporal reliving**: the belief graph as it stood at transaction time `t` — only
    /// beliefs recorded at or before `t` (lexical ISO-8601 compare) exist in it. Beliefs with
    /// no `txn_time` (hand-authored, undated) are kept: they cannot be placed after `t`, and
    /// dropping them would make replay lie by omission. Resolve the returned graph's frontier
    /// to answer "what did we believe then?" — later supersessions/verdicts don't exist yet,
    /// so defeats that postdate `t` genuinely un-happen, which is the point of reliving.
    pub fn as_of(&self, t: &str) -> Graph {
        let sub: Vec<Belief> = self
            .beliefs
            .iter()
            .filter(|b| b.txn_time.is_empty() || b.txn_time.as_str() <= t)
            .cloned()
            .collect();
        Graph::from_beliefs(sub)
    }

    /// Divergence between two frontiers over THIS graph: content beliefs whose live-status
    /// differs, as `(belief, live_in_a, live_in_b)`. The world-diff / relive-diff primitive.
    pub fn frontier_flips<'a>(
        &'a self,
        defeated_a: &HashSet<Id>,
        defeated_b: &HashSet<Id>,
    ) -> Vec<(&'a Belief, bool, bool)> {
        self.content()
            .filter_map(|b| {
                let (la, lb) = (!defeated_a.contains(&b.id), !defeated_b.contains(&b.id));
                (la != lb).then_some((b, la, lb))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shared_slug_names_nothing_but_copies_are_one() {
        let b = |id: &str, slug: &str, claim: &str, at: &str| Belief { id: id.into(), slug: slug.into(), claim: claim.into(), txn_time: at.into(), ..Belief::default() };
        let g = Graph::from_beliefs(vec![
            b("b_1", "as-of", "as of now, x", "2026-01-02"),
            b("b_2", "as-of", "as of now, y", "2026-01-01"),
            b("b_3", "copy", "same", "2026-01-02"),
            b("b_4", "copy", "same", "2026-01-01"),
        ]);
        assert_eq!(g.resolve_ref("as-of"), None);
        assert!(matches!(g.named("as-of"), Named::Several(v) if v.iter().map(|b| b.id.as_str()).eq(["b_1", "b_2"])));
        assert_eq!(g.resolve_ref("b_2").as_deref(), Some("b_2"));
        assert_eq!(g.name(g.by_id("b_2").unwrap()), "b_2");
        assert_eq!(g.resolve_ref("copy").as_deref(), Some("b_3"));
        assert_eq!(g.name(g.by_id("b_4").unwrap()), "copy");
        assert!(matches!(g.named("nope"), Named::Nothing));
    }

    fn content(id: &str, slug: &str) -> Belief {
        Belief { id: id.into(), slug: slug.into(), claim: format!("claim {slug}"), ..Belief::default() }
    }

    #[test]
    fn a_promoted_copy_is_as_old_as_its_original() {
        let md = |id: &str, claim: &str, txn: &str, from: &str| {
            Belief::parse(&format!("---\nid: {id}\nslug: {id}\nclaim:\n  kind: text\n  text: >-\n    {claim}\nprovenance:\n  txn_time: {txn}\n  refs:\n    - hinted_by:b_x\n  derived_from:{from}\n---\n")).unwrap()
        };
        let mut g = Graph::from_beliefs(vec![
            md("b_june", "It is open.", "2026-06-01T00:00:00Z", " []"),
            md("b_copy", "It is open.", "2026-12-01T00:00:00Z", "\n    - b_june"),
            md("b_drawn", "So it needs work.", "2026-12-02T00:00:00Z", "\n    - b_june"),
        ]);
        assert_eq!(g.undated_copies(), ["b_june", "b_june"]);
        assert_eq!(g.by_id("b_copy").unwrap().said(), "2026-12-01T00:00:00Z");
        g.date_copies(&Graph::from_beliefs(g.iter().cloned().collect()));
        assert_eq!(g.by_id("b_copy").unwrap().said(), "2026-06-01T00:00:00Z");
        assert_eq!(g.by_id("b_copy").unwrap().txn_time, "2026-12-01T00:00:00Z");
        assert_eq!(g.by_id("b_drawn").unwrap().said(), "2026-12-02T00:00:00Z", "a conclusion is as new as it says");
    }

    #[test]
    fn same_as_is_a_collapse_semantic() {
        let k = EdgeKind::Other("same-as".into());
        assert_eq!(k.semantic(), Semantic::Collapse);
        assert!(k.is_collapsing());
        // and it is NOT a defeat — a duplicate isn't false, just redundant
        assert!(!k.is_defeating());
    }

    #[test]
    fn aspects_round_trip_and_validate() {
        let mut a = Aspects::default();
        a.set("kind", "Hypothesis").unwrap();
        a.set("grounding", "read-in-code").unwrap();
        a.set("temporality", "until").unwrap();
        a.set("until", "the upstream fix ships").unwrap();
        a.set("negative", "true").unwrap();
        a.set("audience", "team").unwrap();
        assert!(a.set("kind", "vibe").is_err());
        assert!(a.set("colour", "blue").is_err());
        let md = format!(
            "---\nid: b_x\nslug: x\nscope: global\nclaim:\n  kind: text\n  text: >-\n    c\n{}---\n\nbody\n",
            a.to_frontmatter()
        );
        let b = Belief::parse(&md).unwrap();
        assert_eq!(b.aspects, a);
        assert_eq!(b.aspects.grounding.as_deref(), Some("read_in_code"));
        assert_eq!(Belief::parse(&md.replace("aspects:\n", "aspects_x:\n")).unwrap().aspects.audience(), "private");
    }

    #[test]
    fn also_in_parses_flow_and_block_lists() {
        let base = "---\nid: b_x\nslug: x\nscope: repo:app@feat/x\n{}claim:\n  kind: text\n  text: >-\n    c\n---\n\nbody\n";
        let flow = Belief::parse(&base.replace("{}", "also_in: [product:swim, toolchain:rust]\n")).unwrap();
        assert_eq!(flow.scope, "repo:app@feat/x");
        assert_eq!(flow.also_in, ["product:swim", "toolchain:rust"]);
        let block = Belief::parse(&base.replace("{}", "also_in:\n  - machine:xps\n")).unwrap();
        assert_eq!(block.also_in, ["machine:xps"]);
        assert!(Belief::parse(&base.replace("{}", "")).unwrap().also_in.is_empty());
    }

    #[test]
    fn parses_the_deficiency_envelope() {
        let md = "---\n\
id: b_def\n\
slug: wasm-save-ts-hardcoded\n\
claim:\n  kind: text\n  text: >-\n    The WASM save timestamp is hardcoded to 0.\n\
confidence:\n  directness: stated\n  source_weight: 0.9\n\
deficiency:\n  severity: high\n  forcing_constraint: no wall-clock available in the WASM sandbox\n  revisit_when: when WASI clock support lands\n\
edges: []\n---\n\nbody\n";
        let b = Belief::parse(md).expect("parses");
        let d = b.deficiency.expect("has a deficiency envelope");
        assert_eq!(d.severity, "high");
        assert_eq!(d.forcing_constraint, "no wall-clock available in the WASM sandbox");
        assert_eq!(d.revisit_when.as_deref(), Some("when WASI clock support lands"));
        // an ordinary belief has none
        let plain = Belief::parse("---\nid: b_x\nslug: x\nclaim:\n  kind: text\n  text: >-\n    plain\n---\n").unwrap();
        assert!(plain.deficiency.is_none());
    }

    #[test]
    fn parses_the_markdown_body() {
        // a content belief's body (the `--body` detail) is captured, trimmed of edge whitespace
        let b = Belief::parse(
            "---\nid: b_x\nslug: x\nclaim:\n  kind: text\n  text: >-\n    claim\n---\n\nthe detail\n",
        )
        .unwrap();
        assert_eq!(b.body, "the detail");
        // no body → empty (not whitespace)
        let none = Belief::parse("---\nid: b_y\nslug: y\nclaim:\n  kind: text\n  text: >-\n    c\n---\n").unwrap();
        assert_eq!(none.body, "");
        // a reified edge-belief carries the Linker's rationale as its body — this is what
        // `mem expand` surfaces so a defeating edge can carry the displaced point forward
        let edge = Belief::parse(
            "---\nid: b_e\nslug: rel-e\nclaim:\n  kind: text\n  text: >-\n    [b_a] supersedes [b_b]\n\
relation:\n  kind: supersedes\n  subject: b_a\n  object: b_b\n---\n\n\
judge: A restates B\ncarries: the load-bearing mechanism\n",
        )
        .unwrap();
        assert!(edge.relation.is_some());
        assert_eq!(edge.body, "judge: A restates B\ncarries: the load-bearing mechanism");
    }

    #[test]
    fn depends_on_is_a_justify_semantic_not_a_defeat() {
        let k = EdgeKind::parse("depends_on");
        assert_eq!(k, EdgeKind::DependsOn);
        assert_eq!(k.as_str(), "depends_on");
        assert_eq!(k.semantic(), Semantic::Justify);
        assert!(k.is_justifying());
        assert!(!k.is_defeating(), "depends_on must NOT defeat its target");
    }

    #[test]
    fn depends_on_never_defeats_its_target() {
        // a depends_on b — b is live, so neither goes out (the edge points dependent→justification).
        let mut a = content("a", "a");
        a.edges.push(Edge { kind: EdgeKind::DependsOn, target: "b".into() });
        let g = Graph::from_beliefs(vec![a, content("b", "b")]);
        assert!(g.defeated().is_empty());
    }

    #[test]
    fn depends_on_retracts_dependent_when_sole_justification_dies_transitively() {
        // theorem ⟶depends_on⟶ lemma ⟶depends_on⟶ axiom. Retract the axiom: JTMS takes lemma AND
        // theorem OUT (the cascade). This is the unsound case `supports` alone leaves floating (V5).
        let mut lemma = content("lm", "lemma");
        lemma.edges.push(Edge { kind: EdgeKind::DependsOn, target: "ax".into() });
        let mut theorem = content("th", "theorem");
        theorem.edges.push(Edge { kind: EdgeKind::DependsOn, target: "lm".into() });

        // baseline: nothing retracted → all current
        let g = Graph::from_beliefs(vec![content("ax", "axiom"), lemma.clone(), theorem.clone()]);
        assert!(g.defeated().is_empty(), "no retraction → all current");

        // retract the axiom with a `retracts` verdict
        let mut retractor = content("r", "retractor");
        retractor.edges.push(Edge { kind: EdgeKind::Retracts, target: "ax".into() });
        let g = Graph::from_beliefs(vec![content("ax", "axiom"), lemma, theorem, retractor]);
        let d = g.defeated();
        assert!(d.contains("ax"), "axiom retracted");
        assert!(d.contains("lm"), "lemma depends on the dead axiom → OUT");
        assert!(d.contains("th"), "theorem transitively OUT");
    }

    #[test]
    fn depends_on_survives_while_one_justification_lives() {
        // thm depends on {ax1, ax2}. Retract ax1 only → survives; retract both → OUT. (No over-retraction.)
        let mut th = content("th", "thm");
        th.edges.push(Edge { kind: EdgeKind::DependsOn, target: "a1".into() });
        th.edges.push(Edge { kind: EdgeKind::DependsOn, target: "a2".into() });
        let mut r1 = content("r1", "retract1");
        r1.edges.push(Edge { kind: EdgeKind::Retracts, target: "a1".into() });

        let g = Graph::from_beliefs(vec![th.clone(), content("a1", "ax1"), content("a2", "ax2"), r1.clone()]);
        let d = g.defeated();
        assert!(d.contains("a1"));
        assert!(!d.contains("th"), "one justification still lives → thm survives");

        let mut r2 = content("r2", "retract2");
        r2.edges.push(Edge { kind: EdgeKind::Retracts, target: "a2".into() });
        let g = Graph::from_beliefs(vec![th, content("a1", "ax1"), content("a2", "ax2"), r1, r2]);
        assert!(g.defeated().contains("th"), "all justifications dead → thm OUT");
    }

    #[test]
    fn parses_the_valid_time_window_and_checks_validity() {
        let md = "---\nid: b_v\nslug: cap-3-months\nclaim:\n  kind: text\n  text: >-\n    The API cap was 3 months.\n\
provenance:\n  txn_time: 2026-06-04T12:00:00Z\n  valid_time:\n    start: 2020-12-13\n    end: 2024-03-09\n---\n";
        let b = Belief::parse(md).expect("parses");
        assert_eq!(b.valid_from.as_deref(), Some("2020-12-13"));
        assert_eq!(b.valid_until.as_deref(), Some("2024-03-09"));
        assert!(!b.valid_at("2020-01-01"), "before the window");
        assert!(b.valid_at("2021-06-01T23:59:59.999Z"), "inside (datetime input ok)");
        assert!(!b.valid_at("2025-01-01"), "after the window — historical, not wrong");
        // `valid_time: null` → no window → claims no dated validity
        let plain = Belief::parse(
            "---\nid: b_p\nslug: p\nclaim:\n  kind: text\n  text: >-\n    c\nprovenance:\n  txn_time: 2026-01-01T00:00:00Z\n  valid_time: null\n---\n",
        )
        .unwrap();
        assert!(plain.valid_from.is_none() && plain.valid_until.is_none());
        assert!(plain.valid_at("1990-01-01") && plain.valid_at("2999-01-01"));
    }

    #[test]
    fn suppression_reinstates_a_superseded_belief() {
        // v2 supersedes v1. On `main` v1 is defeated; a world suppressing v2's defeats relives v1.
        let mut v2 = content("v2", "claim-v2");
        v2.edges.push(Edge { kind: EdgeKind::Supersedes, target: "v1".into() });
        let g = Graph::from_beliefs(vec![content("v1", "claim-v1"), v2]);
        assert!(g.defeated().contains("v1"), "main: v1 superseded");
        let w = World {
            name: "dissent".into(),
            assumption: "v1 was right".into(),
            suppress: vec!["claim-v2".into()], // by SLUG — resolve_suppress canonicalizes
            is_default: false,
        };
        let d = g.defeated_in(&w);
        assert!(!d.contains("v1"), "suppressing v2's defeat relives v1");
        assert!(!d.contains("v2"), "the suppressed belief itself stays live — only its DEFEAT drops");
    }

    #[test]
    fn suppression_composes_with_verdict_reinstatement() {
        // The helix r3 shape: verdict1 adjudicates original; verdict2 adjudicates verdict1.
        // main: verdict2 kills verdict1, which REINSTATES original.
        // dissent (suppress verdict2): verdict1 lives → original is defeated again.
        let mut v1 = content("v1", "verdict1");
        v1.edges.push(Edge { kind: EdgeKind::Adjudicates, target: "orig".into() });
        let mut v2 = content("v2", "verdict2");
        v2.edges.push(Edge { kind: EdgeKind::Adjudicates, target: "v1".into() });
        let g = Graph::from_beliefs(vec![content("orig", "original"), v1, v2]);

        let main = g.defeated();
        assert!(main.contains("v1") && !main.contains("orig"), "main: verdict-of-verdict reinstates");

        let w = World { name: "w".into(), suppress: vec!["verdict2".into()], ..World::default() };
        let d = g.defeated_in(&w);
        assert!(!d.contains("v1"), "dissent: verdict1 relives");
        assert!(d.contains("orig"), "dissent: original is defeated by the relived verdict1");
    }

    /// A verdict given in a belief's name holds only as long as that belief isn't itself judged wrong. Being
    /// replaced by a newer version of it is no judgment, and a `forget` (which names its own target) stands alone.
    #[test]
    fn a_verdict_falls_with_the_belief_that_gives_it() {
        let rel = |id: &str, kind: EdgeKind, s: &str, o: &str| {
            let mut b = content(id, id);
            b.relation = Some(Relation { kind, subject: s.into(), object: o.into() });
            b
        };
        let mut all = vec![content("a", "a"), content("b", "b"), content("why", "why"), content("why2", "why2")];
        all.push(rel("clash", EdgeKind::Attacks, "a", "b"));
        all.push(rel("settle", EdgeKind::Retracts, "why", "clash"));
        assert!(Graph::from_beliefs(all.clone()).defeated().contains("clash"));
        let mut newer = all.clone();
        newer.push(rel("n", EdgeKind::Supersedes, "why2", "why"));
        assert!(Graph::from_beliefs(newer).defeated().contains("clash"), "a newer version keeps the verdict");
        all.push(rel("f", EdgeKind::Retracts, "why", "why"));
        let d = Graph::from_beliefs(all).defeated();
        assert!(d.contains("why") && !d.contains("clash"), "the clash shows again");
    }

    #[test]
    fn suppression_reaches_reified_relations_via_subject_or_carrier() {
        // A reified supersedes edge-belief (carrier `e`): [b_new] supersedes [b_old].
        let mut carrier = content("e", "rel-supersede");
        carrier.relation = Some(Relation {
            kind: EdgeKind::Supersedes,
            subject: "b_new".into(),
            object: "b_old".into(),
        });
        let g = Graph::from_beliefs(vec![content("b_new", "new"), content("b_old", "old"), carrier]);
        assert!(g.defeated().contains("b_old"));
        // suppress by the relation's SUBJECT (the world author's usual handle)…
        let by_subject = g.defeated_with(&g.resolve_suppress(&["new".into()]));
        assert!(!by_subject.contains("b_old"), "suppressing the subject drops the reified defeat");
        // …or by the carrier edge-belief itself (one specific relation)
        let by_carrier = g.defeated_with(&g.resolve_suppress(&["rel-supersede".into()]));
        assert!(!by_carrier.contains("b_old"), "suppressing the carrier drops the reified defeat");
    }

    #[test]
    fn as_of_relives_the_pre_supersession_world() {
        let mut v1 = content("v1", "cap-3-months");
        v1.txn_time = "2026-01-10T00:00:00.000Z".into();
        let mut v2 = content("v2", "cap-6-months");
        v2.txn_time = "2026-03-01T00:00:00.000Z".into();
        v2.edges.push(Edge { kind: EdgeKind::Supersedes, target: "v1".into() });
        let undated = content("u", "undated"); // no txn_time → always present
        let g = Graph::from_beliefs(vec![v1, v2, undated]);

        let then = g.as_of("2026-02-01T00:00:00.000Z");
        assert!(then.by_id("v2").is_none(), "v2 not yet recorded");
        assert!(then.by_id("u").is_some(), "undated beliefs are kept");
        assert!(!then.defeated().contains("v1"), "as-of Feb: v1 was still current");
        assert!(g.defeated().contains("v1"), "now: v1 superseded");
    }

    #[test]
    fn frontier_flips_reports_only_the_divergence() {
        let mut v2 = content("v2", "claim-v2");
        v2.edges.push(Edge { kind: EdgeKind::Supersedes, target: "v1".into() });
        let g = Graph::from_beliefs(vec![content("v1", "claim-v1"), v2, content("s", "stable")]);
        let a = g.defeated();
        let b = g.defeated_with(&g.resolve_suppress(&["claim-v2".into()]));
        let flips = g.frontier_flips(&a, &b);
        assert_eq!(flips.len(), 1, "only v1 flips; v2 and stable are live in both");
        let (belief, live_a, live_b) = flips[0];
        assert_eq!(belief.id, "v1");
        assert!(!live_a && live_b);
    }

    #[test]
    fn collapse_does_not_drop_the_folded_member_from_truth() {
        // a `same-as` edge member→rep must NOT defeat its object: both stay current.
        let mut edge = content("e_sameas", "rel-sameas");
        edge.relation = Some(Relation {
            kind: EdgeKind::Other("same-as".into()),
            subject: "b_member".into(),
            object: "b_rep".into(),
        });
        let g = Graph::from_beliefs(vec![content("b_member", "member"), content("b_rep", "rep"), edge]);
        let d = g.defeated();
        assert!(!d.contains("b_rep"), "same-as must not defeat its object (rep)");
        assert!(!d.contains("b_member"), "same-as must not defeat its subject (member)");
    }
}
