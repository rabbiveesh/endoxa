//! Is the hosted store all right? What is waiting, what went wrong in the last hours, and whether the
//! nightly work is done, as numbers and as sentences for whoever has to act. Counts only, never what
//! a memory says. The `status` tool of `/mcp` serves it, for a check that runs outside the server.

use crate::clean;
use memory_store::{Queue, Side, Store};
use serde_json::{json, Value};

/// How far back it looks.
const HOURS: i64 = 3;

/// `problems` is empty when all is well.
pub fn check(q: &dyn Queue, store: &dyn Store, side: &dyn Side) -> Result<Value, String> {
    let mut problems: Vec<String> = Vec::new();
    let b = q.backlog()?;
    if b.oldest_secs > 300 {
        problems.push(format!("{} job(s) are waiting, the oldest for {} minutes. Saves are safe, but may not be filed yet.", b.open, b.oldest_secs / 60));
    }
    if b.failing > 0 {
        problems.push(format!("{} job(s) failed three times or more and are being retried.", b.failing));
    }
    let unchecked = q.unchecked(100)?.len();
    if unchecked > 0 {
        problems.push(format!("{unchecked} save(s) were filed unchecked, because Claude didn't answer. The clean-up checks them again."));
    }

    // By each line's own time: an imported log's lines are all stored at the moment of the import.
    let from = clean::now().saturating_sub(HOURS as u64 * 3600);
    let events: Vec<Value> = side.since(".events.jsonl", HOURS * 3600)?.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter(|e| e["t"].as_u64().is_some_and(|t| t >= from)).collect();
    let of = |cmds: &[&str]| events.iter().filter(|e| e["via"] == "mcp" && cmds.iter().any(|c| e["cmd"] == *c)).collect::<Vec<_>>();
    let calls = of(&["recall", "accept", "expand", "ask", "rate"]);
    let away = calls.iter().filter(|e| e["busy"] == true).count();
    if away >= 3 && away * 100 > calls.len() {
        problems.push(format!("{away} of {} calls in the last {HOURS} hours were turned away.", calls.len()));
    }
    let recalls = of(&["recall"]);
    let words = recalls.iter().filter(|e| e["mode"] == "lexical").count();
    if words >= 5 && words * 2 > recalls.len() {
        problems.push(format!("{words} of {} recalls in the last {HOURS} hours matched on words only, because the embedding model didn't answer.", recalls.len()));
    }
    let mut ms: Vec<u64> = recalls.iter().filter_map(|e| e["ms"].as_u64()).collect();
    ms.sort_unstable();
    let p95 = ms.get((ms.len() * 95 / 100).min(ms.len().saturating_sub(1))).copied();
    if let Some(p) = p95.filter(|p| ms.len() >= 20 && *p > 1500) {
        problems.push(format!("Recalls are slow: 1 in 20 took over {:.1} s in the last {HOURS} hours.", p as f64 / 1000.0));
    }

    // Nightly work that was never done counts from the first clean-up that began.
    let at: Value = side.read(clean::NOTE)?.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    let age = |k: &str| at[k].as_u64().map(|t| clean::now().saturating_sub(t) / 3600);
    for (k, what) in [("finished_at", "The daily clean-up hasn't finished"), ("exported_at", "There has been no export")] {
        match age(k) {
            Some(h) if h > 48 => problems.push(format!("{what} for {} days.", h / 24)),
            None if age("since").is_some_and(|h| h > 48) => problems.push(format!("{what} since the store was set up.")),
            _ => {}
        }
    }
    // More is saved than the clean-up looks at.
    let left = clean::waiting(store, &at)?;
    if let (Some(was), Some(is)) = (at["waiting"][0].as_u64(), at["waiting"][1].as_u64()) {
        if is > was {
            problems.push(format!("The check for outdated memories is falling behind: {is} were left after the last clean-up, {was} the day before."));
        }
    }
    Ok(json!({
        "ok": problems.is_empty(), "problems": problems,
        "waiting": b.open, "failing": b.failing, "unchecked": unchecked, "hours": HOURS,
        "calls": calls.len(), "turned_away": away, "recalls": recalls.len(), "by_words": words, "recall_p95_ms": p95,
        "cleaned_hours_ago": age("finished_at"), "unswept": left, "exported_hours_ago": age("exported_at"),
    }))
}
