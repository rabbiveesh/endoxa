//! The same `mem` commands on files and on Postgres must say the same things. Needs a database with
//! pgvector: set MEM_TEST_DATABASE_URL (CI does). Runs with `--features postgres`.
#![cfg(feature = "postgres")]

mod common;
use common::Sandbox;
use serde_json::Value;
use std::path::PathBuf;

fn url() -> Option<String> {
    let u = std::env::var("MEM_TEST_DATABASE_URL").ok();
    assert!(u.is_some() || std::env::var_os("CI").is_none(), "CI must set MEM_TEST_DATABASE_URL");
    if u.is_none() {
        eprintln!("skipped: MEM_TEST_DATABASE_URL is not set");
    }
    u
}

/// Words hashed into 64 buckets: texts that share words point the same way. The last two numbers are
/// the text's own, so that no two texts tie and leave their order to rounding.
fn bag(text: &str) -> Vec<f32> {
    let hash = |w: &str| w.bytes().fold(5381usize, |h, b| h.wrapping_mul(33) ^ b as usize);
    let mut v = vec![0.3f32; 66];
    for w in memory_core::keyword::tokens(text.split_once(": ").map_or(text, |x| x.1)) {
        v[hash(&w) % 64] += 1.0;
    }
    v[64] = (hash(text) % 1009) as f32 / 1009.0;
    v[65] = (hash(text) / 1009 % 1013) as f32 / 1013.0;
    v
}

/// One sandbox on files and one on its own Postgres schema, with the same embedding model.
struct Pair {
    files: Sandbox,
    pg: Sandbox,
    url: String,
    schema: String,
}

impl Pair {
    fn new(tag: &str) -> Option<Pair> {
        let url = url()?;
        let schema = format!("t_{}_{}", tag, std::process::id());
        let ollama = common::fake_ollama(bag);
        let mut files = Sandbox::new(&format!("{tag}-files"));
        let mut pg = Sandbox::new(&format!("{tag}-pg"));
        for sb in [&mut files, &mut pg] {
            sb.env.push(("OLLAMA_URL".into(), ollama.clone()));
            sb.env.push(("MEM_ANALYTICS_EVERY".into(), "0".into()));
            sb.env.push(("MEM_RECALL_FLOOR".into(), "0.3".into()));
        }
        pg.env.push(("MEM_DATABASE_URL".into(), url.clone()));
        pg.env.push(("MEM_DATABASE_SCHEMA".into(), schema.clone()));
        Some(Pair { files, pg, url, schema })
    }

    /// Run on both; stdout of each.
    fn both(&self, cwd: &[PathBuf; 2], args: &[&str]) -> [String; 2] {
        [self.files.mem(&cwd[0], args), self.pg.mem(&cwd[1], args)]
    }

    fn repo(&self, name: &str) -> [PathBuf; 2] {
        [self.files.repo(name), self.pg.repo(name)]
    }
}

impl Drop for Pair {
    fn drop(&mut self) {
        if let Ok(mut c) = postgres::Client::connect(&self.url, postgres::NoTls) {
            let _ = c.batch_execute(&format!("DROP SCHEMA {} CASCADE", self.schema));
        }
    }
}

/// The last recall's hits (ids, in the order shown) and what came from elsewhere.
fn last_recall(sb: &Sandbox) -> (Value, Value) {
    let var = |name: &str| sb.env.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
    let log = match (var("MEM_DATABASE_URL"), var("MEM_DATABASE_SCHEMA")) {
        (Some(url), Some(schema)) => memory_store::Side::lines(&memory_store::pg::Pg::connect(&url, &schema).unwrap(), ".events.jsonl").unwrap(),
        _ => std::fs::read_to_string(sb.store().join(".events.jsonl")).unwrap(),
    };
    let ev = log.lines().rev().map(|l| serde_json::from_str::<Value>(l).unwrap()).find(|e| e["cmd"] == "recall").unwrap();
    assert_eq!(ev["store"].as_str(), var("MEM_DATABASE_URL").map(|_| "postgres"));
    (ev["hits"].clone(), ev["elsewhere"].clone())
}

/// Every committed corpus, as one store: each corpus is a repo, read from inside `helix`.
#[test]
fn recall_finds_the_same_beliefs() {
    let Some(p) = Pair::new("recall") else { return };
    let here = p.repo("helix");
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus");
    let mut queries = Vec::new();
    for c in std::fs::read_dir(root).unwrap() {
        let c = c.unwrap();
        let Ok(files) = std::fs::read_dir(c.path().join("beliefs")) else { continue };
        for f in files {
            let text = std::fs::read_to_string(f.unwrap().path()).unwrap();
            let Some(b) = memory_core::Belief::parse(&text) else { continue };
            let text = text.replacen("---\n", &format!("---\nscope: repo:{}\n", c.file_name().to_string_lossy()), 1);
            std::fs::write(p.files.store().join(format!("{}.md", b.id)), text).unwrap();
            queries.push((b.id.clone(), b.claim.split_whitespace().skip(2).take(6).collect::<Vec<_>>().join(" ")));
        }
    }
    let said = p.pg.mem(&here[1], &["db", "import", p.files.store().to_str().unwrap()]);
    assert!(said.contains(&format!("imported {} belief(s)", queries.len())), "{said}");
    queries.sort();
    // Meaning alone: frontier, scope, confidence, elsewhere and the first hit must agree. Ties may
    // swap, at the end of the list too, because Postgres keeps vectors in half precision. With
    // keywords, a word's rarity counts superseded beliefs too on Postgres (in memory, only current
    // ones), so near-ties may swap.
    let mut p = p;
    let list = |v: &Value| v.as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect::<Vec<_>>();
    let mut plain = (0, 0);
    let (mut elsewhere, mut shown, mut shared, mut same_first, mut n) = (0, 0, 0, 0, 0);
    for keyword in ["0", "0.15"] {
        for sb in [&mut p.files, &mut p.pg] {
            sb.env.push(("MEM_RECALL_KEYWORD".into(), keyword.into()));
        }
        for (_, q) in queries.iter().step_by(12) {
            p.both(&here, &["recall", "--", q]);
            let (f, d) = (last_recall(&p.files), last_recall(&p.pg));
            if keyword == "0" {
                for (f, d) in [(list(&f.0), list(&d.0)), (list(&f.1), list(&d.1))] {
                    assert_eq!((f.len(), f.first()), (d.len(), d.first()), "{q}");
                    plain.0 += f.len();
                    plain.1 += f.iter().filter(|id| d.contains(id)).count();
                }
                elsewhere += (f.1 != serde_json::json!([])) as usize;
                continue;
            }
            let (f, d) = (list(&f.0), list(&d.0));
            n += 1;
            shown += f.len();
            shared += f.iter().filter(|id| d.contains(id)).count();
            same_first += (f.first() == d.first()) as usize;
        }
    }
    assert!(plain.1 * 1000 >= plain.0 * 995, "without keywords {} of {} hits shared", plain.1, plain.0);
    assert!(elsewhere > 5, "the elsewhere pass ran too: {elsewhere}");
    eprintln!("with keywords: {shared} of {shown} hits shared, first hit the same in {same_first} of {n}");
    assert!(shared * 100 >= shown * 98 && same_first + 1 >= n, "{shared} of {shown}, {same_first} of {n}");
    // Without the embedding model both fall back to keywords.
    for sb in [&mut p.files, &mut p.pg] {
        sb.env.push(("OLLAMA_URL".into(), "http://127.0.0.1:9".into()));
    }
    let [f, d] = p.both(&here, &["recall", "tree", "sitter", "grammar"]);
    assert!(f.contains("lexical fallback") && d.contains("lexical fallback"), "{f}\n{d}");
}

/// Write, link, forget, expand: the ids differ between the two, the slugs and the answers don't.
#[test]
fn a_working_session_reads_the_same_on_both() {
    let Some(p) = Pair::new("session") else { return };
    let a = p.repo("alpha");
    let steps: &[&[&str]] = &[
        &["remember", "alpha ships with make ship"],
        &["remember", "alpha lints with clippy"],
        &["remember", "alpha ships with helm upgrade", "--supersedes", "alpha-ships-with-make-ship"],
        &["remember", "alpha helm charts live in deploy/"],
        &["link", "alpha-ships-with-helm-upgrade", "depends_on", "alpha-helm-charts-live-in-deploy"],
        &["expand", "alpha-ships-with-helm-upgrade"],
        &["recall", "how does alpha ship"],
        &["forget", "alpha-helm-charts-live-in-deploy"],
        &["recall", "how does alpha ship"],
        &["forget", "alpha-helm-charts-live-in-deploy"],
        &["expand", "no-such-thing"],
    ];
    // "[mode; N dropped]" counts the scope on files and the candidates on Postgres; ids are random, and edges list in id
    // order;
    // scores differ by a hair (see above).
    let clean = |s: &str| {
        s.lines()
            .filter(|l| !l.starts_with("Recalled "))
            .map(|l| l.split(' ').filter(|w| !w.contains("b_") && !w.contains("rel-") && !w.starts_with("(1.") && !w.starts_with("(0.")).collect::<Vec<_>>().join(" "))
            .collect::<std::collections::BTreeSet<_>>()
    };
    for step in steps {
        let [f, d] = p.both(&a, step);
        assert_eq!(clean(&f), clean(&d), "{step:?}");
    }
    let last = p.pg.mem(&a[1], &["recall", "how does alpha ship"]);
    assert!(!last.contains("make-ship") && !last.contains("helm-upgrade"), "superseded, and retracted with what it depends on: {last}");
    assert!(!std::fs::read_dir(p.pg.store()).unwrap().any(|f| f.unwrap().path().extension().is_some_and(|e| e == "md")), "nothing went to files");

    // Out to files and back in: the same store.
    let out = p.pg.root.join("out");
    p.pg.mem(&a[1], &["db", "export", out.to_str().unwrap()]);
    let again = p.pg.mem(&a[1], &["db", "import", out.to_str().unwrap()]);
    assert!(again.contains("imported 0 belief(s)"), "{again}");
    let n = std::fs::read_dir(&out).unwrap().filter(|f| f.as_ref().unwrap().path().extension().is_some_and(|e| e == "md")).count();
    assert_eq!(n, std::fs::read_dir(p.files.store()).unwrap().filter(|f| f.as_ref().unwrap().path().extension().is_some_and(|e| e == "md")).count());
}

/// Renames are read on the side there, and travel with an import.
#[test]
fn a_repo_rename_works_the_same_on_both() {
    let Some(p) = Pair::new("rename") else { return };
    let (old, new) = (p.repo("folder"), p.repo("app"));
    p.both(&old, &["remember", "app ships with make ship", "--scope", "repo"]);
    p.both(&old, &["scope", "rename", "folder", "app"]);
    let mine = |s: &str| s.split("elsewhere").next().unwrap().contains("make ship");
    let found = |cwd: &[PathBuf; 2]| p.both(cwd, &["recall", "how does app ship"]).map(|s| mine(&s));
    assert_eq!((found(&new), found(&old)), ([true; 2], [true; 2]));
    let [f, d] = p.both(&new, &["expand", "app-ships-with-make-ship"]);
    assert!(f.contains("make ship") && d.contains("make ship"), "{f}\n{d}");
    p.both(&old, &["scope", "unrename", "folder"]);
    assert_eq!(found(&new), [false; 2]);
    p.both(&old, &["scope", "rename", "folder", "app"]);

    let schema = format!("{}_in", p.schema);
    let mut fresh = Sandbox::new("rename-import");
    fresh.env = p.pg.env.iter().filter(|(k, _)| k != "MEM_DATABASE_SCHEMA").cloned().collect();
    fresh.env.push(("MEM_DATABASE_SCHEMA".into(), schema.clone()));
    let here = fresh.repo("app");
    fresh.mem(&here, &["db", "import", p.files.store().to_str().unwrap()]);
    let got = fresh.mem(&here, &["recall", "how does app ship"]);
    let _ = postgres::Client::connect(&p.url, postgres::NoTls).unwrap().batch_execute(&format!("DROP SCHEMA {schema} CASCADE"));
    assert!(mine(&got), "{got}");
}
