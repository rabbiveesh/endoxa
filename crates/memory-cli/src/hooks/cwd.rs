//! Crossing repos: a `cd` from one repo into another in the same session means the two are
//! connected, so this is the moment to get scope right. Suggests, never joins (joining a product
//! changes what every later session sees):
//!
//! - both repos already share a product → nothing;
//! - one is in a product, the other isn't → suggest joining that product;
//! - neither is → suggest a product for both, offering a name from their common prefix
//!   (`Swimply_Admin` + `Swimply_App` → `swimply`), never assuming it.
//!
//! Once per repo pair per session, outside the nudge cap (it isn't a memory nudge). The core counts
//! repo pairs across sessions (`repo_pairs`); a pair seen before says so, and `mem scope` lists
//! the repos often worked on together.

use super::{HookSettings, Session};
use crate::context::ScopeMap;
use crate::plan::s;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

pub fn handle(ev: &Value, sess: &mut Session, _cfg: &HookSettings, pairs: &BTreeMap<String, u32>) -> Option<String> {
    if s(ev, "hook_event_name") != "CwdChanged" {
        return None;
    }
    let old = memory_onboard::repo_id(Path::new(s(ev, "old_cwd")))?;
    let new = memory_onboard::repo_id(Path::new(s(ev, "new_cwd")))?;
    if old == new {
        return None;
    }
    let key = {
        let mut p = [old.clone(), new.clone()];
        p.sort();
        p.join("|")
    };
    let signal = format!("scope:{key}");
    if sess.nudges.contains_key(&signal) {
        return None;
    }
    let map = ScopeMap::load(&crate::store_dir());
    let (po, pn) = (map.products_of(&old), map.products_of(&new));
    if po.iter().any(|p| pn.contains(p)) {
        return None;
    }
    sess.nudges.insert(signal, 0); // recorded, not counted against the cap
    let seen = pairs.get(&key).copied().unwrap_or(0);
    let history = if seen >= 2 { format!(" You've worked on these two together in {seen} sessions.") } else { String::new() };
    let msg = match (po.first(), pn.first()) {
        (Some(p), None) => format!(
            "endoxa: you moved from {old} (product {p}) into {new}, which isn't in a product.{history} If {new} is part of {p}, \
             run `mem scope join {p}` here so knowledge filed under product:{p} shows in both."
        ),
        (None, Some(p)) => format!(
            "endoxa: you moved from {old} into {new} (product {p}).{history} If {old} is part of {p} too: \
             `mem scope join {p} --repo {old}`."
        ),
        (Some(a), Some(b)) => format!(
            "endoxa: you moved from {old} (product {a}) into {new} (product {b}).{history} If they share knowledge, \
             put one in the other's product: `mem scope join {a}` here, or `mem scope join {b} --repo {old}`."
        ),
        (None, None) => {
            let name = common_prefix(&old, &new).map(|n| format!(" (e.g. `{n}`)")).unwrap_or_default();
            format!(
                "endoxa: you moved from {old} into {new}.{history} If they're one product, give it a name{name} and join both: \
                 `mem scope join <name> --repo {old}` and `mem scope join <name>`. Then {} \
                 files knowledge both repos share.",
                crate::route::say("`mem remember --scope product`", "endoxa's `remember` tool with scope product")
            )
        }
    };
    Some(msg)
}

/// A shared leading word of two repo names, as a product name suggestion (3+ letters).
pub fn common_prefix(a: &str, b: &str) -> Option<String> {
    let words = |s: &str| -> Vec<String> {
        s.split(|c: char| c == '_' || c == '-' || c == '.' || c == ' ').filter(|w| !w.is_empty()).map(|w| w.to_lowercase()).collect()
    };
    let (wa, wb) = (words(a), words(b));
    let shared: Vec<&String> = wa.iter().zip(wb.iter()).take_while(|(x, y)| x == y).map(|(x, _)| x).collect();
    let name = shared.iter().map(|w| w.as_str()).collect::<Vec<_>>().join("-");
    (name.len() >= 3).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes() {
        assert_eq!(common_prefix("Swimply_Admin", "Swimply_App").as_deref(), Some("swimply"));
        assert_eq!(common_prefix("acme-web-ui", "acme-web-api").as_deref(), Some("acme-web"));
        assert_eq!(common_prefix("alpha", "beta"), None);
        assert_eq!(common_prefix("ab_x", "ab_y"), None);
    }
}
