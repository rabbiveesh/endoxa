//! Private memories in Postgres: no query may read past who asks (`pg.rs`, `seen_by`).
#![cfg(feature = "postgres")]

use memory_store::pg::Pg;
use memory_store::{Query, Scope, Store};

/// Every query in this crate says whose rows it means, and one that reads memories says who for. A new one that
/// doesn't fails here, and would stop at `know` before it got an answer.
#[test]
fn every_query_says_whose_rows() {
    let files = [include_str!("../src/pg.rs"), include_str!("../src/pg/queue.rs"), include_str!("../src/pg/side.rs")];
    let src: String = files.iter().map(|f| f.split("#[cfg(test)]").next().unwrap()).collect();
    // `seen_by` builds the forms the rest use.
    let (before, after) = (src.find("fn seen_by").unwrap(), src.find("type Asked<T>").unwrap());
    let src = format!("{}{}", &src[..before], &src[after..]);
    let src: String = src.lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join(" ");
    let words: Vec<&str> = src.split(|c: char| c.is_whitespace() || "(\"),;".contains(c)).filter(|w| !w.is_empty()).collect();
    let memories = ["log", "beliefs", "edges", "terms", "embeddings"];
    let working = ["saves", "jobs", "notes", "lines"];
    let (mut asked, mut whole, mut written) = (0, 0, 0);
    for (i, w) in words.windows(2).enumerate() {
        if !matches!(w[0], "FROM" | "JOIN" | "UPDATE" | "USING" | "INTO" | "TRUNCATE") {
            continue;
        }
        let t = w[1];
        asked += t.strip_prefix('@').is_some_and(|t| memories.contains(&t) || working.contains(&t)) as usize;
        whole += t.starts_with("@all_") as usize;
        if !memories.contains(&t) && !working.contains(&t) {
            continue;
        }
        written += 1;
        let rest = &words[i + 2..words.len().min(i + 60)];
        let says = rest.windows(3).any(|r| r[0].ends_with("tenant_id") && r[1] == "=" && r[2] == "@tenant");
        let ok = match w[0] {
            "FROM" => rest.starts_with(&["WHERE", "tenant_id", "=", "@tenant"]) && (words[i - 1] == "DELETE" || working.contains(&t)),
            "UPDATE" => says,
            "INTO" => rest[0] == "tenant_id" && rest.contains(&"@tenant"),
            _ => false,
        };
        assert!(ok, "`{} {t}` doesn't say whose rows it means", w[0]);
    }
    assert!(asked > 20 && written > 15, "{asked} {written}");
    // Meant to read all of a store: the rebuild (2), the clash check, table sizes, owners (2), new vectors, the walk (3, which read only ids and give those the reader may see).
    assert_eq!(whole, 10, "a query that reads everybody's memories was added or taken away: is it meant to?");
}

fn md(id: &str, claim: &str, who: &str, private: bool, extra: &str) -> (String, String) {
    let audience = if private { "private" } else { "team" };
    (id.into(), format!("---\nid: {id}\nslug: {id}\nscope: repo:x\nclaim:\n  kind: text\n  text: >-\n    {claim}\nauthor:\n  kind: agent\n  id: a\nprovenance:\n  txn_time: 2026-01-01T00:00:0{}Z\nreceived:\n  account: {who}\naspects:\n  audience: {audience}\n{extra}edges: []\n---\n", id.len() % 10))
}

/// Ask every question the store answers as somebody else, and as nobody.
#[test]
fn no_question_brings_back_somebody_elses_memory() {
    let Ok(url) = std::env::var("MEM_TEST_DATABASE_URL") else { return };
    std::env::set_var("MEM_TEAM", "1");
    std::env::set_var("MEM_STORES", "endoxa=ana@x.test;other=ben@x.test");
    let schema = format!("priv_{}", std::process::id());
    let pg = Pg::connect(&url, &schema).unwrap();
    pg.put_all(&[md("b_ana", "the zebra budget is wrong", "aaaaaaaaaaaa", true, ""), md("b_all", "the zebra budget is public", "aaaaaaaaaaaa", false, "")]).unwrap();
    pg.put_vectors("m", &[("b_ana", &[1.0, 0.0]), ("b_all", &[0.9, 0.1])]).unwrap();
    let scope = Scope { home: vec!["repo:x".into()], ..Scope::default() };
    let answers = |who: &str| {
        memory_store::viewing(who, || {
            let q = |outside, over| Query { scope: &scope, outside, clearance: 2, text: "zebra budget", vector: Some(("m", &[1.0, 0.0])), k: 10, most: 10, keyword: 0.15, over };
            let ids = |g: memory_core::Graph| g.iter().map(|b| b.id.clone()).collect::<Vec<_>>().join(" ");
            let n = pg.gather(&q(false, None)).unwrap();
            let mut said = vec![
                ("gather", format!("{} {:?} {:?}", ids(n.graph), n.cosine, n.bm25)),
                ("how many", format!("{}", if n.in_scope == 2 { "b_ana" } else { "" })),
                ("gather outside", ids(pg.gather(&q(true, None)).unwrap().graph)),
                ("load", ids(pg.load().unwrap())),
                ("texts", format!("{:?}", pg.texts().unwrap())),
                ("vectors", format!("{:?}", pg.vectors("m"))),
                ("around", ids(pg.around(&["b_ana"]).unwrap())),
                ("claim", format!("{:?}", pg.claim("b_ana").unwrap().map(|_| "b_ana"))),
                ("near", ids(pg.near(&scope, "m", "b_all", 5).unwrap().0)),
                ("far", ids(pg.far(&scope, "m", "b_all", 5).unwrap().0)),
                ("claimed", ids(pg.claimed("the zebra budget is wrong").unwrap())),
                ("alike", ids(pg.alike(&scope, "the zebra budget is wrong", 0.3, 5).unwrap())),
                ("missing", format!("{:?}", pg.missing("other", 5).unwrap())),
                ("unembedded", format!("{:?}", pg.unembedded(&scope, false, "other", 5).unwrap())),
            ];
            said.retain(|(_, a)| a.contains("b_ana"));
            said.into_iter().map(|(what, _)| what).collect::<Vec<_>>()
        })
    };
    let hers = answers("aaaaaaaaaaaa");
    assert_eq!(hers.len(), 13, "Ana finds hers wherever she asks (`outside` has none): {hers:?}");
    for who in ["bbbbbbbbbbbb", "", "!"] {
        assert_eq!(answers(who), Vec::<&str>::new(), "asked as `{who}`");
    }

    // And as everybody, in another store of the same database, which then says something under the same id.
    let there = pg.beside_it("other").unwrap();
    let count = |p: &Pg| p.load().unwrap().iter().count();
    assert_eq!((count(&pg), count(&there)), (2, 0));
    there.put_all(&[md("b_ana", "the yak ledger is right", "bbbbbbbbbbbb", false, "")]).unwrap();
    assert_eq!(there.claim("b_ana").unwrap().as_deref(), Some("the yak ledger is right"));
    assert_eq!(pg.claim("b_ana").unwrap().as_deref(), Some("the zebra budget is wrong"));
    there.put_vectors("m", &[("b_ana", &[0.0, 1.0])]).unwrap();
    there.reindex().unwrap();
    assert_eq!((count(&pg), count(&there), pg.vectors("m").len(), there.vectors("m").len()), (2, 1, 2, 1));
    assert!(pg.beside_it("nobody's").is_err());
    let mut c = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    c.batch_execute(&format!("DROP SCHEMA {schema} CASCADE")).unwrap();
}
