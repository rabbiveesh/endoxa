//! The write-time prejudge: before a belief is stored, a judge checks it holds ONE claim and
//! fills in the aspects the author didn't give (docs/design/aspects.md).
//!
//! Why at write time: belief files are append-only, so a bundle of five claims stored today is a
//! bundle forever, and an untagged belief can only be tagged by a derived side layer. A judged
//! write costs one fast model call; fixing it afterwards costs a supersede per claim.

use memory_core::Aspects;
use serde_json::Value;

pub struct Verdict {
    pub single_claim: bool,
    /// When it's a bundle: the separate claims, each standalone, ready to store one by one.
    pub claims: Vec<String>,
    pub reason: String,
    pub aspects: Aspects,
    /// Where it holds, picked from the choices offered (`repo` = this repo, as written from here).
    /// Empty when no choices were offered or the judge picked none of them.
    pub scopes: Vec<String>,
}

const SYSTEM: &str = r#"You gatekeep writes to a belief-based memory used by AI coding agents. Every stored belief must be ONE claim: a single proposition that could be true or false, or later superseded, on its own. Evidence, numbers, examples and the reason WHY all belong with that claim (they go in its body) and do not make it a bundle. A fact together with its cause, consequence, mechanism or condition is ONE claim ("X restarts every 6h, which drops in-flight jobs" is one claim: the consequence is the point). It IS a bundle only when it joins claims a careful human would file separately because each would be looked up or superseded on its own: e.g. a finding plus a decision it led to plus a standing rule; two unrelated facts; a status report listing several results. When unsure, it is single.

Also tag HOW the belief is held. Use exactly these values:
- kind: finding (a fact learned about code/systems/world), decision (a choice made), rule (a standing instruction), preference (about the user: taste, how they work), procedure (how-to), warning (a trap to avoid), pointer (where something lives / where to look), plan (intended work), lead (something worth investigating, not yet checked), hypothesis (a tentative explanation), event (something that happened), status (a snapshot of the state of some work or system).
- grounding: measured (numbers from a run), observed (seen directly), root_caused (cause confirmed), read_in_code (from source/config/docs), inferred (reasoned, not checked), hypothesis (tentative wording: maybe, might, likely), told_by_user (ONLY when the text says the user said or wants it), mined (extracted from commits/comments).
- force: descriptive, must, should, may.
- temporality: durable (true until something changes it, the default for facts about how things work), until (true until a stated condition), snapshot (a state expected to drift soon: counts, status, a current incident), historical (a past event).
- generality: branch (only this branch/feature), repo (one codebase), cross_project, personal (about the user's life).
- audience: public (fine for anyone), team (fine for collaborators on this repo), private (personal, career, money, credentials, account ids, anything the user would not share).
- context: ONLY an environment, machine or version where it holds ("staging", "this laptop", "Postgres 16"). Never the topic. "" when it holds everywhere.
- until: the ending condition when temporality is until, else "".
- negative: true ONLY if it records an attempt that failed, an option that was rejected, or an earlier belief shown wrong. A fact describing something bad (a bug, an outage, jobs dropped) is NOT negative.

The scope tells where the agent is working (repo:<name>@<branch> = on a branch); judge generality from the content, not the scope.

When SCOPE CHOICES are given, also pick WHERE the belief holds, so it shows up in the right places later. Pick from the choices only:
- repo: about this codebase (its code, config, conventions, bugs, decisions). The default; most beliefs are repo beliefs.
- product:<name>: holds for every repo of that product (shared domain rules, the product's infrastructure, team conventions across its repos).
- toolchain:<name>: holds for ANY project on that language or tool, not just this one ("cargo test runs doc tests too"). Not for how THIS repo uses it.
- machine:<name>: about this computer's setup: installed tools, paths, versions, hardware, local services, whatever project it's used from.
- global: about the user (preferences, how they work) or true everywhere.
Pick several only when it really holds in each (e.g. a toolchain quirk that only bites on this machine: toolchain + machine). When unsure, ["repo"].

Reply with ONLY JSON:
{"single_claim": true|false, "claims": ["<each separate claim, rewritten to stand alone>"], "reason": "<one short sentence>", "scopes": ["<from SCOPE CHOICES, or [] when none were given>"], "aspects": {"kind": "", "grounding": "", "force": "", "temporality": "", "generality": "", "audience": "", "context": "", "until": "", "negative": false}}
"claims" is [] when single_claim is true."#;

pub fn judge(model: &str, claim: &str, body: &str, scope: &str, given: &Aspects, choices: &[String]) -> Result<Verdict, String> {
    let mut user = format!("SCOPE: {scope}\n");
    if !choices.is_empty() {
        user.push_str(&format!("SCOPE CHOICES: {}\n", choices.join(", ")));
    }
    user.push_str(&format!("CLAIM: {claim}\n"));
    if !body.trim().is_empty() {
        let body: String = body.chars().take(2000).collect();
        user.push_str(&format!("BODY: {body}\n"));
    }
    if !given.is_empty() {
        user.push_str(&format!("ASPECTS THE AUTHOR ALREADY SET (keep them):\n{}", given.to_frontmatter()));
    }
    let oll = memory_embed::Ollama::from_env();
    let v = memory_embed::chat_json(&oll.url, model, SYSTEM, &user)?;
    parse_verdict(&v, choices)
}

fn parse_verdict(v: &Value, choices: &[String]) -> Result<Verdict, String> {
    let single_claim = v.get("single_claim").and_then(Value::as_bool).ok_or("judge reply has no single_claim")?;
    let claims: Vec<String> = v
        .get("claims")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();
    let reason = v.get("reason").and_then(Value::as_str).unwrap_or("").trim().to_string();
    // A "bundle" verdict without a usable split would leave the author stuck; treat it as single.
    let single_claim = single_claim || claims.len() < 2;
    let mut aspects = Aspects::default();
    if let Some(obj) = v.get("aspects").and_then(Value::as_object) {
        for (k, val) in obj {
            let s = match val {
                Value::String(s) => s.clone(),
                Value::Bool(b) => b.to_string(),
                _ => continue,
            };
            // A judge value outside the vocabulary is dropped, not fatal: the write still lands.
            let _ = aspects.set(k, &s);
        }
    }
    // Only tags that were on offer: a judge can't file a belief into a repo or product that isn't
    // this one's.
    let scopes: Vec<String> = v
        .get("scopes")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::trim).filter(|t| choices.iter().any(|c| c == t)).map(str::to_string).collect())
        .unwrap_or_default();
    Ok(Verdict { single_claim, claims, reason, aspects, scopes })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdicts_parse_and_bad_values_drop() {
        let v: Value = serde_json::json!({
            "single_claim": true, "claims": [], "reason": "",
            "aspects": {"kind": "lead", "grounding": "vibes", "audience": "team", "negative": false, "context": ""}
        });
        let d = parse_verdict(&v, &[]).unwrap();
        assert!(d.single_claim);
        assert_eq!(d.aspects.kind.as_deref(), Some("lead"));
        assert_eq!(d.aspects.grounding, None);
        assert_eq!(d.aspects.audience.as_deref(), Some("team"));
        assert_eq!(d.aspects.context, None);
    }

    #[test]
    fn scopes_are_kept_only_from_the_choices() {
        let choices = vec!["repo".to_string(), "toolchain:rust".to_string(), "global".to_string()];
        let v = serde_json::json!({"single_claim": true, "claims": [], "scopes": ["toolchain:rust", "repo:elsewhere", "product:x"]});
        assert_eq!(parse_verdict(&v, &choices).unwrap().scopes, ["toolchain:rust"]);
        assert!(parse_verdict(&v, &[]).unwrap().scopes.is_empty());
    }

    #[test]
    fn a_bundle_needs_a_usable_split() {
        let one = serde_json::json!({"single_claim": false, "claims": ["only one"], "reason": "x"});
        assert!(parse_verdict(&one, &[]).unwrap().single_claim);
        let two = serde_json::json!({"single_claim": false, "claims": ["a", "b"], "reason": "x"});
        let d = parse_verdict(&two, &[]).unwrap();
        assert!(!d.single_claim);
        assert_eq!(d.claims, ["a", "b"]);
    }
}
