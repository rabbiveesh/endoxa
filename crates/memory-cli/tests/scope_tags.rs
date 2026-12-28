//! Scope as typed tags, end to end against real git repos: product, toolchain and machine tags
//! carry a belief across repos that share them (and only those), the repo boundary holds, and
//! branches are soft: visible elsewhere in the repo at reduced weight, their supersedes shown as
//! contests instead of defeating canon. All fixtures are synthetic.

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
            .join(format!("tags-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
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

    /// A repo `name` with one commit on `master` and the given marker files.
    fn repo(&self, name: &str, markers: &[&str]) -> PathBuf {
        let p = self.root.join(name);
        std::fs::create_dir_all(&p).unwrap();
        for m in markers {
            std::fs::write(p.join(m), "").unwrap();
        }
        self.git(&p, &["init", "-q", "-b", "master"]);
        self.git(&p, &["commit", "-q", "--allow-empty", "-m", "init"]);
        p
    }

    fn run(&self, cwd: &Path, machine: &str, extra_env: &[(&str, &str)], args: &[&str]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_mem"));
        c.args(args)
            .current_dir(cwd)
            .env("MEMORY_DIR", self.store())
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("MEM_NO_BG", "1")
            .env("MEM_REMEMBER_PREJUDGE", "false")
            .env("MEM_NO_GH", "1")
            .env("MEM_MACHINE", machine)
            .env_remove("MEM_SCOPES")
            .env_remove("MEM_RECALL_BRANCHES")
            .env("OLLAMA_URL", "http://127.0.0.1:9");
        for (k, v) in extra_env {
            c.env(k, v);
        }
        c.output().unwrap()
    }

    /// `mem` on machine `xps`, must succeed; stdout.
    fn mem(&self, cwd: &Path, args: &[&str]) -> String {
        self.mem_on(cwd, "xps", args)
    }

    fn mem_on(&self, cwd: &Path, machine: &str, args: &[&str]) -> String {
        let o = self.run(cwd, machine, &[], args);
        assert!(o.status.success(), "mem {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    fn recall(&self, cwd: &Path, q: &str) -> String {
        self.mem(cwd, &["recall", q])
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn product_tags_reach_sibling_repos_and_nothing_else() {
    let sb = Sandbox::new();
    let admin = sb.repo("PoolAdmin", &[]);
    let app = sb.repo("PoolApp", &[]);
    let other = sb.repo("Unrelated", &[]);

    // a product needs members before anything can be filed there
    let o = sb.run(&admin, "xps", &[], &["remember", "--scope", "product", "zebra bookings are refundable for 24h"]);
    assert_eq!(o.status.code(), Some(2), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(String::from_utf8_lossy(&o.stderr).contains("mem scope join"));

    assert!(sb.mem(&admin, &["scope", "join", "Pool"]).contains("joined product:pool"));
    sb.mem(&app, &["scope", "join", "pool"]);
    assert!(sb.mem(&app, &["scope"]).contains("product:pool"));

    let out = sb.mem(&admin, &["remember", "--scope", "product", "zebra bookings are refundable for 24h"]);
    assert!(out.contains("scope=product:pool"), "{out}");
    sb.mem(&admin, &["remember", "zebra admin panel caches for 5m"]);

    let in_app = sb.recall(&app, "zebra");
    assert!(in_app.contains("refundable") && in_app.contains("⌖ product:pool"), "{in_app}");
    assert!(!in_app.contains("admin panel"), "a repo belief stays in its repo: {in_app}");
    let in_admin = sb.recall(&admin, "zebra");
    assert!(in_admin.contains("refundable") && in_admin.contains("admin panel"), "{in_admin}");
    assert!(!sb.recall(&other, "zebra").contains("refundable"));

    // the hard boundary: no filing into another repo, or a product this repo isn't in
    for bad in ["repo:PoolApp", "product:elsewhere"] {
        let o = sb.run(&other, "xps", &[], &["remember", "--scope", bad, "zebra x"]);
        assert_eq!(o.status.code(), Some(2), "{bad}");
    }

    // leaving the product takes the shared beliefs out of view
    sb.mem(&app, &["scope", "leave", "pool"]);
    assert!(!sb.recall(&app, "zebra").contains("refundable"));
}

#[test]
fn toolchain_tags_follow_marker_files() {
    let sb = Sandbox::new();
    let a = sb.repo("crate-a", &["Cargo.toml"]);
    let b = sb.repo("crate-b", &["Cargo.toml"]);
    let web = sb.repo("site", &["package.json"]);
    assert!(sb.mem(&a, &["scope"]).contains("toolchain:rust"));

    let out = sb.mem(&a, &["remember", "--scope", "toolchain", "walrus: cargo test also runs doc tests"]);
    assert!(out.contains("scope=toolchain:rust"), "{out}");
    // and an explicit one that isn't detected here still lands (and links) fine
    let out = sb.mem(&web, &["remember", "--scope", "repo", "--scope", "toolchain:Zig", "walrus: zig fmt is opinionated"]);
    assert!(out.contains("scope=repo:site+toolchain:zig"), "{out}");
    let file = std::fs::read_dir(sb.store())
        .unwrap()
        .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap_or_default())
        .find(|t| t.contains("zig fmt"))
        .unwrap();
    assert!(file.contains("scope: repo:site\nalso_in: [toolchain:zig]\n"), "{file}");

    assert!(sb.recall(&b, "walrus").contains("⌖ toolchain:rust"));
    assert!(!sb.recall(&web, "walrus").contains("doc tests"));
    assert!(sb.recall(&web, "walrus").contains("zig fmt"), "home repo still sees it");
}

#[test]
fn machine_tags_follow_the_machine_not_the_repo() {
    let sb = Sandbox::new();
    let a = sb.repo("one", &[]);
    let b = sb.repo("two", &[]);
    let out = sb.mem_on(&a, "Laptop.local", &["remember", "--scope", "machine", "heron: ollama listens on port 11500 here"]);
    assert!(out.contains("scope=machine:laptop"), "{out}");

    assert!(sb.mem_on(&b, "laptop", &["recall", "heron"]).contains("⌖ machine:laptop"));
    assert!(!sb.mem_on(&b, "mac", &["recall", "heron"]).contains("11500"));
    assert!(!sb.mem_on(&a, "mac", &["recall", "heron"]).contains("11500"), "the repo it was written in doesn't carry it");
    // outside any repo too
    let nowhere = sb.root.join("plain");
    std::fs::create_dir_all(&nowhere).unwrap();
    assert!(sb.mem_on(&nowhere, "laptop", &["recall", "heron"]).contains("11500"));
}

#[test]
fn branch_beliefs_are_soft_elsewhere_in_the_repo() {
    let sb = Sandbox::new();
    let r = sb.repo("svc", &[]);
    sb.git(&r, &["checkout", "-q", "-b", "spike/cache"]);
    sb.git(&r, &["commit", "-q", "--allow-empty", "-m", "wip"]);
    sb.mem(&r, &["remember", "otter: the redis cache spike doubled p99 latency", "--negative"]);
    sb.mem(&r, &["remember", "otter: this branch pins redis to 7.0", "--generality", "branch"]);
    sb.git(&r, &["checkout", "-q", "master"]);

    let out = sb.recall(&r, "otter");
    assert!(out.contains("doubled p99") && out.contains("⎇ spike/cache (open)"), "{out}");
    assert!(!out.contains("pins redis"), "generality: branch stays on its branch: {out}");

    let strict = sb.run(&r, "xps", &[("MEM_RECALL_BRANCHES", "strict")], &["recall", "otter"]);
    assert!(!String::from_utf8_lossy(&strict.stdout).contains("doubled p99"));

    // another repo never sees it
    let other = sb.repo("elsewhere", &[]);
    assert!(!sb.recall(&other, "otter").contains("doubled"));
}

#[test]
fn a_branch_supersede_is_a_contest_off_its_branch() {
    let sb = Sandbox::new();
    let r = sb.repo("api", &[]);
    sb.mem(&r, &["remember", "lynx: sessions expire after 30 minutes"]);
    sb.git(&r, &["checkout", "-q", "-b", "feat/long-sessions"]);
    let out = sb.mem(&r, &["remember", "lynx: sessions expire after 8 hours", "--supersedes", "lynx-sessions-expire-after-30-minutes-d3d4ea"]);
    assert!(out.contains("Linker drew 1 edge"), "{out}");
    // on the branch the supersede bites
    let on = sb.recall(&r, "lynx");
    assert!(on.contains("8 hours") && !on.contains("30 minutes"), "{on}");

    // on master canon still holds, marked as contested by the branch, with the branch's belief beside it
    sb.git(&r, &["checkout", "-q", "master"]);
    let off = sb.recall(&r, "lynx");
    assert!(off.contains("30 minutes") && off.contains("⚑ superseded on feat/long-sessions by [lynx-sessions-expire-after-8-hours-05b3e5]"), "{off}");
    assert!(off.contains("8 hours") && off.contains("⎇ feat/long-sessions"), "{off}");
    let ex = sb.mem(&r, &["expand", "lynx-sessions-expire-after-30-minutes-d3d4ea"]);
    assert!(ex.contains("⚑ superseded on feat/long-sessions"), "{ex}");

    // a third branch sees the same contest
    sb.git(&r, &["checkout", "-q", "-b", "feat/other"]);
    assert!(sb.recall(&r, "lynx").contains("⚑ superseded on feat/long-sessions"));

    // once merged and promoted, the supersede is canon: no contest, no branch marker
    sb.git(&r, &["checkout", "-q", "master"]);
    sb.git(&r, &["merge", "-q", "--no-ff", "-m", "Merge branch 'feat/long-sessions'", "feat/long-sessions"]);
    sb.mem(&r, &["promote", "feat/long-sessions"]);
    let after = sb.recall(&r, "lynx");
    assert!(after.contains("8 hours") && !after.contains("30 minutes") && !after.contains('⚑') && !after.contains('⎇'), "{after}");
}
