//! The Postgres store against the in-memory graph, which is the reference. Needs a database with
//! pgvector: set MEM_TEST_DATABASE_URL. Without it these tests say so and pass, except in CI.
#![cfg(feature = "postgres")]

use memory_core::{keyword, Belief, Graph};
use memory_store::pg::Pg;
use memory_store::{Query, Scope, Store};
use std::collections::HashSet;
use std::path::Path;

fn url() -> Option<String> {
    let u = std::env::var("MEM_TEST_DATABASE_URL").ok();
    assert!(u.is_some() || std::env::var_os("CI").is_none(), "CI must set MEM_TEST_DATABASE_URL");
    if u.is_none() {
        eprintln!("skipped: MEM_TEST_DATABASE_URL is not set");
    }
    u
}

/// A schema of its own, dropped at the end.
struct Db {
    pg: Pg,
    url: String,
    schema: String,
}
impl Db {
    fn new(name: &str) -> Option<Db> {
        let url = url()?;
        let schema = format!("t_{name}_{}", std::process::id());
        Some(Db { pg: Pg::connect(&url, &schema).unwrap(), url, schema })
    }
    fn sql(&self, q: &str) -> Result<(), postgres::Error> {
        let mut c = postgres::Client::connect(&self.url, postgres::NoTls)?;
        c.batch_execute(&format!("SET search_path TO {}, public; {q}", self.schema))
    }
}
impl Drop for Db {
    fn drop(&mut self) {
        let _ = self.sql(&format!("DROP SCHEMA {} CASCADE", self.schema));
    }
}

fn md(id: &str, scope: &str, claim: &str, extra: &str) -> (String, String) {
    (id.into(), format!("---\nid: {id}\nslug: s-{id}\nscope: {scope}\nclaim:\n  kind: text\n  text: >-\n    {claim}\nprovenance:\n  txn_time: 2026-01-01T00:00:00.000Z\n{extra}---\n\nbody of {id}\n"))
}
fn edge(id: &str, kind: &str, s: &str, o: &str) -> (String, String) {
    md(id, "global", "edge", &format!("relation:\n  kind: {kind}\n  subject: {s}\n  object: {o}\n"))
}
fn everything() -> Scope {
    Scope { home: vec!["global".into()], ..Scope::default() }
}

/// xorshift: the same graphs on every run.
struct Rng(u64);
impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// THE property the design rests on: a belief's standing, resolved in its neighbourhood alone, is
/// its standing in the whole store. Dense random graphs, edges on edges and cycles included.
#[test]
fn a_neighbourhood_resolves_like_the_whole_store() {
    let Some(db) = Db::new("closure") else { return };
    let kinds = ["supersedes", "supersedes", "retracts", "adjudicates", "depends_on", "depends_on", "same-as", "supports", "attacks"];
    let mut rng = Rng(0x9e3779b97f4a7c15);
    let mut items = Vec::new();
    for w in 0..60 {
        let n = 6 + rng.below(10);
        let id = |i: usize| format!("b_{w}_{i}");
        for i in 0..n {
            let inline = if rng.below(3) == 0 {
                format!("edges:\n  - kind: {}\n    target: {}\n", kinds[rng.below(kinds.len())], id(rng.below(n)))
            } else {
                String::new()
            };
            items.push(md(&id(i), "global", "claim", &inline));
        }
        for e in 0..n {
            // an edge may point at an earlier edge: a verdict on a verdict
            let any = |r: usize| if r < n { id(r) } else { format!("e_{w}_{}", r - n) };
            let (s, o) = (rng.below(n), rng.below(n + e));
            items.push(edge(&format!("e_{w}_{e}"), kinds[rng.below(kinds.len())], &id(s), &any(o)));
        }
    }
    assert_eq!(db.pg.put_all(&items).unwrap(), (items.len(), vec![]));
    let whole = db.pg.load().unwrap();
    assert_eq!(whole.len(), items.len());
    let defeated = whole.defeated();
    assert!(defeated.len() > 100 && defeated.len() < items.len() - 100, "the graphs should be mixed: {}", defeated.len());
    // A belief that retracts itself, directly or around a loop, has no stable standing: the fixpoint
    // flips until it runs out of rounds, so one unrelated belief more changes the answer. There is
    // nothing to compare there.
    let mut padded: Vec<Belief> = whole.iter().cloned().collect();
    padded.push(Belief { id: "b_unrelated".into(), ..Belief::default() });
    let again = Graph::from_beliefs(padded).defeated();
    let settled = |id: &str| again.contains(id) == defeated.contains(id);
    let (mut smaller, mut paradoxes) = (0, 0);
    for b in whole.iter() {
        let near = db.pg.around(&[&b.id]).unwrap();
        if settled(&b.id) {
            assert_eq!(near.defeated().contains(&b.id), defeated.contains(&b.id), "{}", b.id);
        } else {
            paradoxes += 1;
        }
        smaller += (near.len() < 40) as usize;
    }
    assert_eq!(smaller, whole.len(), "a neighbourhood stays inside its own component");
    assert!(paradoxes < whole.len() / 50, "{paradoxes}");
}

#[test]
fn the_corpora_survive_a_round_trip_and_resolve_the_same() {
    let Some(db) = Db::new("corpora") else { return };
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus");
    let mut seen = 0;
    for c in std::fs::read_dir(root).unwrap() {
        let dir = c.unwrap().path().join("beliefs");
        let Ok(files) = std::fs::read_dir(&dir) else { continue };
        let items: Vec<(String, String)> = files
            .map(|f| std::fs::read_to_string(f.unwrap().path()).unwrap())
            .filter_map(|t| Belief::parse(&t).map(|b| (b.id, t)))
            .collect();
        db.pg.put_all(&items).unwrap();
        let stored: std::collections::HashMap<String, String> = db.pg.texts().unwrap().into_iter().collect();
        let g = Graph::load_dir(&dir).unwrap();
        let defeated = g.defeated();
        for (id, text) in &items {
            assert_eq!(&stored[id], text, "stored verbatim");
            assert_eq!(db.pg.around(&[id]).unwrap().defeated().contains(id), defeated.contains(id), "{id}");
            seen += 1;
        }
    }
    assert!(seen > 300, "{seen}");
}

#[test]
fn beliefs_are_append_only_and_the_index_can_be_rebuilt() {
    let Some(db) = Db::new("log") else { return };
    let (id, text) = md("b_1", "global", "searchV2 is the live path", "");
    assert!(db.pg.put(&id, &text).unwrap());
    assert!(!db.pg.put(&id, &text).unwrap(), "already there");
    let other = md("b_1", "global", "something else", "");
    assert_eq!(db.pg.put_all(std::slice::from_ref(&other)).unwrap(), (0, vec!["b_1".to_string()]), "a clash is reported, not written");
    assert_eq!(db.pg.texts().unwrap(), vec![(id, text)]);
    for q in ["UPDATE log SET md = 'x'", "DELETE FROM log", "TRUNCATE log"] {
        assert!(db.sql(q).unwrap_err().as_db_error().unwrap().message().contains("append-only"), "{q}");
    }

    let find = || db.pg.gather(&Query { scope: &everything(), outside: false, clearance: 2, text: "search_v2", vector: None, k: 5, most: 100, keyword: 0.15, over: None }).unwrap().bm25.len();
    assert_eq!(find(), 1, "identifiers split as they do in memory");
    db.sql("TRUNCATE beliefs, edges, terms; UPDATE meta SET value = '0' WHERE key = 'derived'").unwrap();
    assert_eq!(find(), 0);
    Pg::connect(&db.url, &db.schema).unwrap();
    assert_eq!(find(), 1, "a build that derives differently rebuilds the index when it connects");
    db.sql("UPDATE meta SET value = '999' WHERE key = 'schema'").unwrap();
    assert!(Pg::connect(&db.url, &db.schema).err().unwrap().contains("newer"));
}

#[test]
fn keyword_scores_match_the_in_memory_bm25() {
    let Some(db) = Db::new("bm25") else { return };
    let claims = ["SOF-2367 auto_block needs the flag", "auto blocking hours are an experiment", "pools and pool bookings", "searchV2 pool search", "nothing here"];
    let items: Vec<_> = claims.iter().enumerate().map(|(i, c)| md(&format!("b_{i}"), "global", c, "")).collect();
    db.pg.put_all(&items).unwrap();
    let index = keyword::Bm25::new(claims.iter().copied());
    for q in ["SOF-2367 auto-block", "pool search", "booking pools", "zzz", ""] {
        let n = db.pg.gather(&Query { scope: &everything(), outside: false, clearance: 2, text: q, vector: None, k: 5, most: 100, keyword: 0.15, over: None }).unwrap();
        for (i, want) in index.scores(q).into_iter().enumerate() {
            let got = n.bm25.get(&format!("b_{i}")).copied().unwrap_or(0.0);
            assert!((got - want).abs() < 1e-4, "{q} / {}: {got} vs {want}", claims[i]);
        }
    }
}

/// Of the candidates only the likeliest are read; the best by words alone stays whatever its cosine.
#[test]
fn a_read_leaves_unlikely_candidates_out() {
    let Some(db) = Db::new("most") else { return };
    let items: Vec<_> = (0..40).map(|i| md(&format!("b_{i:02}"), "global", if i == 39 { "the zebra note" } else { "a note" }, "")).collect();
    db.pg.put_all(&items).unwrap();
    let vectors: Vec<(String, [f32; 2])> = (0..40).map(|i| (format!("b_{i:02}"), [1.0, i as f32 / 40.0])).collect();
    db.pg.put_vectors("m", &vectors.iter().map(|(id, v)| (id.as_str(), &v[..])).collect::<Vec<_>>()).unwrap();
    let ask = |most, over| {
        let n = db.pg.gather(&Query { scope: &everything(), outside: false, clearance: 2, text: "zebra", vector: Some(("m", &[1.0, 0.0])), k: 50, most, keyword: 0.15, over }).unwrap();
        let mut ids: Vec<String> = n.graph.iter().map(|b| b.id.clone()).collect();
        ids.sort();
        assert!(n.cosine.len() == ids.len(), "scores only for what was read");
        (ids, n.cut)
    };
    assert_eq!(ask(40, None).0.len(), 40);
    assert_eq!(ask(4, None), (["b_00", "b_01", "b_02", "b_03", "b_39"].map(String::from).to_vec(), true));
    assert_eq!(ask(40, Some(0.9985)), (["b_00", "b_01", "b_02"].map(String::from).to_vec(), false), "an outside read wants only what is over the bar");
}

#[test]
fn a_read_sees_only_its_scope_and_audience() {
    let Some(db) = Db::new("scope") else { return };
    let team = "aspects:\n  audience: team\n";
    db.pg
        .put_all(&[
            md("b_home", "repo:a", "pool one", team),
            md("b_tag", "repo:b", "pool two", &format!("also_in: [product:p]\n{team}")),
            md("b_soft", "repo:a@x", "pool three", team),
            md("b_stays", "repo:a@x", "pool four", "aspects:\n  audience: team\n  generality: branch\n"),
            md("b_away", "repo:c", "pool five", team),
            md("b_private", "repo:a", "pool six", ""),
        ])
        .unwrap();
    let scope = Scope { home: vec!["repo:a".into()], tags: vec!["product:p".into()], soft: vec!["repo:a@x".into()], canon: Some("repo:a".into()) };
    let see = |outside, clearance| -> HashSet<String> {
        db.pg.gather(&Query { scope: &scope, outside, clearance, text: "pool", vector: None, k: 50, most: 100, keyword: 0.15, over: None }).unwrap().bm25.into_keys().collect()
    };
    let set = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<HashSet<_>>();
    assert_eq!(see(false, 1), set(&["b_home", "b_tag", "b_soft"]));
    assert_eq!(see(false, 2), set(&["b_home", "b_tag", "b_soft", "b_private"]));
    assert_eq!(see(true, 2), set(&["b_away"]));
}
