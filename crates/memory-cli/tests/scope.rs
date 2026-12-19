//! Scope derivation end to end, against real git repos and worktrees: a worktree's beliefs belong
//! to its repo (not to a repo named after the worktree folder), the default branch comes from
//! `origin/HEAD`, and `mem scope adopt` re-homes beliefs stranded under the old per-worktree ids.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("scope-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("store")).unwrap();
        Sandbox { root }
    }

    fn store(&self) -> PathBuf {
        self.root.join("store")
    }

    fn git(&self, cwd: &Path, args: &[&str]) {
        let o = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    }

    /// A repo `name` with one commit on `master`, returned as its path.
    fn repo(&self, name: &str) -> PathBuf {
        let p = self.root.join(name);
        std::fs::create_dir_all(&p).unwrap();
        self.git(&p, &["init", "-q", "-b", "master"]);
        self.git(&p, &["commit", "-q", "--allow-empty", "-m", "init"]);
        p
    }

    fn mem(&self, cwd: &Path, args: &[&str]) -> String {
        let o: Output = Command::new(env!("CARGO_BIN_EXE_mem"))
            .args(args)
            .current_dir(cwd)
            .env("MEMORY_DIR", self.store())
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("MEM_NO_BG", "1")
            .env("MEM_REMEMBER_PREJUDGE", "false")
            .env("MEM_NO_GH", "1")
            .env("OLLAMA_URL", "http://127.0.0.1:9")
            .output()
            .unwrap();
        assert!(o.status.success(), "mem {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    /// Plant a belief the way an older `mem` would have written it.
    fn plant(&self, id: &str, scope: &str, claim: &str) {
        let md = format!(
            "---\nid: {id}\nslug: {id}\nscope: {scope}\nclaim:\n  kind: text\n  text: >-\n    {claim}\n\
             author:\n  kind: agent\n  id: cli\nprovenance:\n  txn_time: 2026-11-01T00:00:00.000Z\n  valid_time: null\n\
             \x20 source:\n    kind: cli\n    session: mem\n    turn: 0\n  refs: []\n  derived_from: []\n\
             confidence:\n  directness: stated\n  observation_count: 1\n  source_weight: 0.8\n  asserted: null\n\
             edges: []\ncoord: null\n---\n\nbody\n"
        );
        std::fs::write(self.store().join(format!("{id}.md")), md).unwrap();
    }

    fn scopes(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(self.store())
            .unwrap()
            .filter_map(|e| {
                let p = e.unwrap().path();
                (p.extension()? == "md").then_some(p)
            })
            .map(|p| {
                let t = std::fs::read_to_string(p).unwrap();
                t.lines().find_map(|l| l.strip_prefix("scope: ")).unwrap().to_string()
            })
            .collect();
        v.sort();
        v
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn a_worktree_writes_under_its_repos_id() {
    let sb = Sandbox::new();
    let repo = sb.repo("app");
    let wt = sb.root.join("wt-folder-xyz");
    sb.git(&repo, &["worktree", "add", "-q", "-b", "feat/x", wt.to_str().unwrap()]);

    assert!(sb.mem(&wt, &["scope"]).contains("repo:app@feat/x"));
    sb.mem(&wt, &["remember", "worktree fact"]);
    assert_eq!(sb.scopes(), vec!["repo:app@feat/x"]);

    // the main checkout can promote it straight away
    let out = sb.mem(&repo, &["promote", "feat/x"]);
    assert!(out.contains("promoted 1 belief"), "{out}");
    assert_eq!(sb.scopes(), vec!["repo:app", "repo:app@feat/x"]);
}

#[test]
fn origin_head_decides_the_default_branch() {
    let sb = Sandbox::new();
    let repo = sb.repo("mobile");
    sb.git(&repo, &["update-ref", "refs/remotes/origin/dev", "HEAD"]);
    sb.git(&repo, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/dev"]);
    sb.git(&repo, &["checkout", "-q", "-b", "dev"]);
    let s = sb.mem(&repo, &["scope"]);
    assert!(s.contains("repo:mobile") && !s.contains('@'), "{s}");

    // and master is now just a branch there
    sb.git(&repo, &["checkout", "-q", "master"]);
    assert!(sb.mem(&repo, &["scope"]).contains("repo:mobile@master"));
}

#[test]
fn adopt_rehomes_stranded_worktree_scopes_and_promote_reaches_them() {
    let sb = Sandbox::new();
    let repo = sb.repo("admin");
    sb.git(&repo, &["update-ref", "refs/remotes/origin/dev", "HEAD"]);
    sb.git(&repo, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/dev"]);
    sb.git(&repo, &["branch", "feat/pay"]);
    let live_wt = sb.root.join("happy-turing-1a2b3c");
    sb.git(&repo, &["worktree", "add", "-q", "-b", "claude/happy", live_wt.to_str().unwrap()]);

    sb.plant("b_branchref", "repo:gone-wt-111111@feat/pay", "found by branch ref");
    sb.plant("b_livewt", "repo:happy-turing-1a2b3c@claude/happy", "found as a live worktree");
    sb.plant("b_explicit", "repo:long-gone-222222@claude/vanished", "named explicitly");
    sb.plant("b_atdev", "repo:gone-wt-111111@dev", "written on the default branch");
    sb.plant("b_otherrepo", "repo:elsewhere@dev", "another repo; dev alone is no evidence");

    let dry = sb.mem(&repo, &["scope", "adopt", "--dry-run"]);
    assert!(dry.contains("would adopt repo:gone-wt-111111"), "{dry}");
    assert!(dry.contains("would adopt repo:happy-turing-1a2b3c"), "{dry}");
    assert!(!dry.contains("elsewhere") && !dry.contains("long-gone"), "{dry}");
    assert!(!sb.store().join("scope-aliases.json").exists());

    let out = sb.mem(&repo, &["scope", "adopt", "long-gone-222222"]);
    assert!(out.contains("folded 1 belief(s) on the default branch"), "{out}");
    let aliases = std::fs::read_to_string(sb.store().join("scope-aliases.json")).unwrap();
    assert!(aliases.contains("\"repo:admin@dev\": \"repo:admin\""), "{aliases}");

    // re-running finds nothing new
    assert!(sb.mem(&repo, &["scope", "adopt"]).contains("Nothing to adopt"));

    // promote now reaches the re-homed branch belief; the original file is untouched
    let out = sb.mem(&repo, &["promote", "feat/pay"]);
    assert!(out.contains("promoted 1 belief"), "{out}");
    let out = sb.mem(&repo, &["promote", "claude/vanished"]);
    assert!(out.contains("promoted 1 belief"), "{out}");
    let scopes = sb.scopes();
    assert_eq!(scopes.iter().filter(|s| *s == "repo:admin").count(), 2, "{scopes:?}");
    assert!(scopes.contains(&"repo:gone-wt-111111@feat/pay".to_string()));
}

#[test]
fn the_worker_promotes_merged_branches_and_mentions_abandoned_ones_once() {
    let sb = Sandbox::new();
    let repo = sb.repo("svc");
    // merged with a merge commit
    sb.git(&repo, &["checkout", "-q", "-b", "feat/done"]);
    sb.git(&repo, &["commit", "-q", "--allow-empty", "-m", "work"]);
    sb.git(&repo, &["checkout", "-q", "master"]);
    sb.git(&repo, &["merge", "-q", "--no-ff", "-m", "Merge branch 'feat/done'", "feat/done"]);
    sb.git(&repo, &["branch", "-q", "-D", "feat/done"]);
    // merged, branch kept (no telltale subject)
    sb.git(&repo, &["checkout", "-q", "-b", "feat/kept"]);
    sb.git(&repo, &["commit", "-q", "--allow-empty", "-m", "more"]);
    sb.git(&repo, &["checkout", "-q", "master"]);
    sb.git(&repo, &["merge", "-q", "--no-ff", "-m", "land it", "feat/kept"]);
    // open: has its own commit; fresh: never moved past its fork point (must NOT count as merged)
    sb.git(&repo, &["checkout", "-q", "-b", "feat/open"]);
    sb.git(&repo, &["commit", "-q", "--allow-empty", "-m", "wip"]);
    sb.git(&repo, &["checkout", "-q", "master"]);
    sb.git(&repo, &["branch", "feat/fresh"]);

    sb.plant("b_done", "repo:svc@feat/done", "done fact");
    sb.plant("b_kept", "repo:svc@feat/kept", "kept fact");
    sb.plant("b_open", "repo:svc@feat/open", "open fact");
    sb.plant("b_fresh", "repo:svc@feat/fresh", "fresh fact");
    sb.plant("b_gone", "repo:svc@feat/gone", "abandoned fact");

    let status = sb.mem(&repo, &["scope"]);
    assert!(status.contains("5 memories on 5 branch(es) — 2 merged, 2 open, 1 closed/gone"), "{status}");

    sb.mem(&repo, &["__worker", "--promote"]);
    let scopes = sb.scopes();
    assert_eq!(scopes.iter().filter(|s| *s == "repo:svc").count(), 2, "{scopes:?}");

    // the summary surfaces once on the next recall, naming the promotion and the abandoned branch
    let first = sb.mem(&repo, &["recall", "fact"]);
    assert!(first.contains("promoted 2 memories from 2 merged branch(es)"), "{first}");
    assert!(first.contains("1 memory on feat/gone has no merge I can find"), "{first}");
    assert!(!sb.mem(&repo, &["recall", "fact"]).contains("promoted"));

    // a second pass promotes nothing new and doesn't repeat the abandoned mention
    sb.mem(&repo, &["__worker", "--promote"]);
    let again = sb.mem(&repo, &["recall", "fact"]);
    assert!(!again.contains("has no merge I can find"), "{again}");
    // the abandoned branch's belief still shows (a failed spike is worth seeing), marked and discounted
    assert!(again.contains("abandoned fact") && again.contains("⎇ feat/gone (gone unmerged)"), "{again}");
    let status = sb.mem(&repo, &["scope"]);
    assert!(status.contains("3 memories on 3 branch(es) — 0 merged, 2 open, 1 closed/gone"), "{status}");
}

#[test]
fn the_worker_adopts_live_worktree_ids_silently() {
    let sb = Sandbox::new();
    let repo = sb.repo("web");
    let wt = sb.root.join("calm-hopper-9f9f9f");
    sb.git(&repo, &["worktree", "add", "-q", "-b", "feat/w", wt.to_str().unwrap()]);
    sb.plant("b_wt", "repo:calm-hopper-9f9f9f@feat/w", "worktree fact");
    assert!(sb.mem(&repo, &["scope"]).contains("look like this repo's"));
    sb.mem(&repo, &["__worker", "--promote"]);
    let aliases = std::fs::read_to_string(sb.store().join("scope-aliases.json")).unwrap();
    assert!(aliases.contains("\"repo:calm-hopper-9f9f9f\": \"repo:web\""), "{aliases}");
    assert!(sb.mem(&repo, &["scope"]).contains("1 memory on 1 branch(es) — 0 merged, 1 open"));
}
