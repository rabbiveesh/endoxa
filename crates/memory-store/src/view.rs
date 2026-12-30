//! A store several people share (`MEM_TEAM=1`, Postgres only). A memory whose audience is `private`
//! is its saver's alone, and so is every edge that touches it. Who is reading is a property of the thread, and
//! `pg.rs` puts it into every query that reads a table of memories, so no read has to remember to.
//!
//! One server can also hold several stores (`MEM_STORES`), told apart by `tenant_id` in every table (`pg/tenants.rs`). Which one a
//! thread works in comes from the sign-in, and a thread that has none can't open any.

use memory_core::{Belief, Id};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::OnceLock;

/// Sees everything: the command line on the server, an export, the walk over the store.
pub const EVERYONE: &str = "*";
/// Owns what was saved privately by nobody we know, and sees nothing else that is private.
pub const NOBODY: &str = "!";

thread_local! { static VIEWER: RefCell<Option<String>> = const { RefCell::new(None) }; }

thread_local! { static STORE: RefCell<Option<String>> = const { RefCell::new(None) }; }

/// The stores this server holds and who may use each: `MEM_STORES=work=ana@x.org,ben@x.org;home=cy@y.org`. Empty:
/// the one store there is, `home`.
pub fn stores() -> &'static [(String, Vec<String>)] {
    static STORES: OnceLock<Vec<(String, Vec<String>)>> = OnceLock::new();
    STORES.get_or_init(|| {
        parse_stores(&std::env::var("MEM_STORES").unwrap_or_default()).unwrap_or_else(|e| {
            eprintln!("MEM_STORES: {e}");
            std::process::exit(2);
        })
    })
}

/// An address names its store, so it can be in one only.
fn parse_stores(text: &str) -> Result<Vec<(String, Vec<String>)>, String> {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for one in text.split(';').map(str::trim).filter(|x| !x.is_empty()) {
        let (name, who) = one.split_once('=').ok_or_else(|| format!("`{one}` isn't name=address,address"))?;
        let name = name.trim().to_string();
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_') {
            return Err(format!("bad store name `{name}`"));
        }
        let who: Vec<String> = who.split(',').map(|e| e.trim().to_lowercase()).filter(|e| !e.is_empty()).collect();
        if let Some(twice) = who.iter().find(|e| out.iter().any(|(_, w)| w.contains(e))) {
            return Err(format!("{twice} is in two stores"));
        }
        if out.iter().any(|(n, _)| *n == name) {
            return Err(format!("the store `{name}` is there twice"));
        }
        out.push((name, who));
    }
    Ok(out)
}

/// The database's first store: where sign-ins are kept, and the only one when there are no others.
pub fn home() -> String {
    std::env::var("MEM_STORE").ok().filter(|n| !n.is_empty()).unwrap_or_else(|| "endoxa".into())
}

/// The store a command works in.
fn told() -> String {
    std::env::var("MEM_IN_STORE").unwrap_or_else(|_| home())
}

/// The store this thread works in. None: it hasn't been given one.
pub fn store_here() -> Option<String> {
    STORE.with(|s| s.borrow().clone()).or_else(|| (stores().is_empty() || !crate::SERVING.load(std::sync::atomic::Ordering::SeqCst)).then(told))
}

/// From here on this thread works in `name`; None takes its store away.
pub fn enter(name: Option<&str>) {
    STORE.with(|s| *s.borrow_mut() = name.map(String::from));
}

/// Work in `name` for the length of `f`.
pub fn within_store<T>(name: &str, f: impl FnOnce() -> T) -> T {
    struct Back(Option<String>);
    impl Drop for Back {
        fn drop(&mut self) {
            STORE.with(|s| *s.borrow_mut() = self.0.take());
        }
    }
    let _back = Back(STORE.with(|s| s.borrow().clone()));
    enter(Some(name));
    f()
}

/// Every store of this server, or the one there is.
pub fn all_stores() -> Vec<String> {
    if stores().is_empty() { vec![told()] } else { stores().iter().map(|s| s.0.clone()).collect() }
}

pub fn team() -> bool {
    std::env::var("MEM_TEAM").is_ok_and(|v| v == "1")
}

/// Who this thread reads as: an account, `""` (what is shared, and the default on a server) or `EVERYONE`.
pub fn viewer() -> String {
    VIEWER.with(|v| v.borrow().clone()).unwrap_or_else(|| if crate::SERVING.load(std::sync::atomic::Ordering::SeqCst) { "" } else { EVERYONE }.into())
}

pub fn view_as(who: &str) {
    let who: String = who.chars().filter(|c| c.is_ascii_alphanumeric() || "*!".contains(*c)).collect();
    VIEWER.with(|v| *v.borrow_mut() = Some(who));
}

/// Read as `who` for the length of `f`.
pub fn viewing<T>(who: &str, f: impl FnOnce() -> T) -> T {
    struct Back(Option<String>);
    impl Drop for Back {
        fn drop(&mut self) {
            VIEWER.with(|v| *v.borrow_mut() = self.0.take());
        }
    }
    let _back = Back(VIEWER.with(|v| v.borrow().clone()));
    view_as(who);
    f()
}

pub fn account(received: &[(String, String)]) -> Option<&str> {
    received.iter().find(|(k, _)| k == "account").map(|(_, v)| v.as_str())
}

/// Whose `b` is, when it is private. An edge is as private as what it touches (`of`).
#[cfg_attr(not(feature = "postgres"), allow(dead_code))]
pub(crate) fn owner(b: &Belief, of: &HashMap<Id, String>) -> Option<String> {
    let Some(r) = &b.relation else {
        return (b.aspects.audience() == "private").then(|| account(&b.received).unwrap_or(NOBODY).to_string());
    };
    match (of.get(&r.subject), of.get(&r.object)) {
        (Some(a), Some(b)) if a != b => Some(NOBODY.into()),
        (a, b) => a.or(b).cloned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_names_one_store() {
        let s = parse_stores("work = Ana@x.org, ben@x.org; home=cy@y.org").unwrap();
        assert_eq!(s, [("work".to_string(), vec!["ana@x.org".to_string(), "ben@x.org".into()]), ("home".into(), vec!["cy@y.org".into()])]);
        for bad in ["a=x@x;b=X@x", "a=x@x;a=y@y", "A-b=x@x", "work"] {
            assert!(parse_stores(bad).is_err(), "{bad}");
        }
        assert!(parse_stores("").unwrap().is_empty());
    }

    #[test]
    fn a_store_lasts_as_long_as_its_work() {
        within_store("one", || {
            assert_eq!(store_here().as_deref(), Some("one"));
            within_store("two", || assert_eq!(store_here().as_deref(), Some("two")));
            assert_eq!(store_here().as_deref(), Some("one"));
        });
    }
}
