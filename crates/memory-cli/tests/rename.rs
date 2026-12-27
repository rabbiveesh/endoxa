//! `mem scope rename`: memories filed under a repo's old name show under its new one, and nothing that
//! was already stored changes.

mod common;
use common::Sandbox;
use std::collections::BTreeMap;

fn files(sb: &Sandbox) -> BTreeMap<String, String> {
    std::fs::read_dir(sb.store())
        .unwrap()
        .map(|f| f.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "md"))
        .map(|p| (p.file_name().unwrap().to_string_lossy().into_owned(), std::fs::read_to_string(&p).unwrap()))
        .collect()
}

#[test]
fn a_rename_moves_the_view_and_can_be_taken_back() {
    let sb = Sandbox::new("rename");
    let old = sb.repo("parser-folder");
    let new = sb.repo("parser");
    let other = sb.repo("unrelated");
    sb.mem(&old, &["remember", "the parser caches its grammar", "--scope", "repo"]);
    sb.git(&old, &["checkout", "-q", "-b", "feat/x"]);
    sb.mem(&old, &["remember", "the parser grammar has a fast path"]);
    let before = files(&sb);
    let recall = |cwd| sb.mem(cwd, &["recall", "parser", "grammar"]);
    let shown = |out: &str| ["caches its grammar", "fast path"].iter().filter(|c| out.split("elsewhere").next().unwrap().contains(**c)).count();
    assert_eq!(shown(&recall(&new)), 0);

    // From anywhere, and as GitHub writes it.
    let said = sb.mem(&sb.root, &["scope", "rename", "parser-folder", "someone/parser"]);
    assert!(said.contains("repo:parser-folder → repo:parser: 2 memories"), "{said}");
    assert_eq!(shown(&recall(&new)), 2, "{}", recall(&new));
    assert_eq!(shown(&recall(&old)), 2, "the old checkout still sees them");
    assert_eq!(shown(&recall(&other)), 0);
    sb.mem(&new, &["remember", "the parser grammar is written in rust", "--scope", "repo"]);
    assert!(recall(&old).contains("written in rust"), "and what is saved under the new name");

    // Saying it again adds nothing; saying the reverse is refused.
    let n = files(&sb).len();
    assert!(sb.mem(&sb.root, &["scope", "rename", "parser-folder", "parser"]).contains("already leads"));
    assert!(!sb.cmd(&sb.root).args(["scope", "rename", "parser", "parser-folder"]).output().unwrap().status.success());
    assert_eq!(files(&sb).len(), n);

    // Back, then again, then elsewhere: each is a new record.
    sb.mem(&sb.root, &["scope", "unrename", "parser-folder"]);
    assert_eq!(shown(&recall(&new)), 0);
    assert!(sb.mem(&sb.root, &["scope", "renames"]).contains("No renames"));
    sb.mem(&sb.root, &["scope", "rename", "parser-folder", "parser"]);
    assert_eq!(shown(&recall(&new)), 2);
    sb.mem(&sb.root, &["scope", "rename", "parser-folder", "unrelated"]);
    assert_eq!((shown(&recall(&new)), shown(&recall(&other))), (0, 2));
    // A chain leads to its end.
    sb.mem(&sb.root, &["scope", "rename", "unrelated", "parser"]);
    assert_eq!(shown(&recall(&new)), 2);

    let after = files(&sb);
    assert!(before.iter().all(|(k, v)| after.get(k) == Some(v)), "no memory was touched");
    assert!(!sb.store().join("scope-aliases.json").exists());
}
