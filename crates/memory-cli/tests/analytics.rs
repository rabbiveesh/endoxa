//! Local analytics end to end: events carry session + arm, recall asks for a rating on 1 in N,
//! `mem rate` labels hits by rank, expands chain into drill-downs, `mem stats` reports it all.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    /// The full name of the memory whose name starts with these words.
    fn name(&self, words: &str) -> String {
        let md = std::fs::read_dir(self.root.join("store")).unwrap().flatten().filter_map(|e| std::fs::read_to_string(e.path()).ok());
        let mut names = md.filter_map(|t| t.lines().find_map(|l| l.strip_prefix("slug: ").map(String::from)));
        names.find(|n| n.strip_prefix(words).is_some_and(|t| t.len() == 7)).unwrap_or_else(|| panic!("no memory named {words}"))
    }

    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("analytics-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("store")).unwrap();
        std::fs::create_dir_all(root.join("work")).unwrap();
        Sandbox { root }
    }

    fn run(&self, env: &[(&str, &str)], args: &[&str]) -> (bool, String, String) {
        let mut c = Command::new(env!("CARGO_BIN_EXE_mem"));
        c.args(args)
            .current_dir(self.root.join("work"))
            .env("MEMORY_DIR", self.root.join("store"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CEILING_DIRECTORIES", &self.root)
            .env("MEM_NO_BG", "1")
            .env("MEM_REMEMBER_PREJUDGE", "false")
            .env("MEM_NO_GH", "1")
            .env("OLLAMA_URL", "http://127.0.0.1:9")
            .env_remove("MEM_SESSION")
            .env_remove("CLAUDE_SESSION_ID")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("CLAUDECODE")
            .env_remove("MEM_ARM");
        for (k, v) in env {
            c.env(k, v);
        }
        let o = c.output().unwrap();
        (o.status.success(), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
    }

    fn mem(&self, env: &[(&str, &str)], args: &[&str]) -> String {
        let (ok, out, err) = self.run(env, args);
        assert!(ok, "mem {args:?}: {err}");
        out
    }

    fn events(&self) -> Vec<serde_json::Value> {
        std::fs::read_to_string(self.root.join("store/.events.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn recall_id(out: &str) -> String {
    let at = out.find("rate this recall (").expect(out) + "rate this recall (".len();
    out[at..at + 7].to_string()
}

#[test]
fn events_carry_session_and_arm_and_no_query_text() {
    let sb = Sandbox::new();
    let s = [("MEM_SESSION", "sess-a"), ("MEM_ANALYTICS_EXPERIMENT", "hooks")];
    sb.mem(&s, &["remember", "the pool holds eight connections"]);
    sb.mem(&s, &["recall", "pool"]);
    let ev = sb.events();
    assert_eq!(ev.len(), 2);
    assert_eq!(ev[0]["cmd"], "remember");
    assert_eq!(ev[1]["cmd"], "recall");
    for e in &ev {
        assert_eq!(e["session"], "sess-a");
        assert!(e["arm"] == "on" || e["arm"] == "off", "{e}");
    }
    assert_eq!(ev[1]["mode"], "lexical");
    assert_eq!(ev[1]["hits"].as_array().unwrap().len(), 1);
    let raw = std::fs::read_to_string(sb.root.join("store/.events.jsonl")).unwrap();
    assert!(!raw.contains("eight connections") && !raw.contains("\"query\""), "{raw}");

    // MEM_ARM forces it; text = true keeps the query
    sb.mem(&[("MEM_SESSION", "sess-b"), ("MEM_ARM", "off"), ("MEM_ANALYTICS_TEXT", "true")], &["recall", "pool"]);
    let last = sb.events().pop().unwrap();
    assert_eq!(last["arm"], "off");
    assert_eq!(last["query"], "pool");
}

#[test]
fn rating_is_asked_one_in_n_and_labels_by_rank() {
    let sb = Sandbox::new();
    let s = [("MEM_SESSION", "s1")];
    sb.mem(&s, &["remember", "pool size is eight"]);
    sb.mem(&s, &["remember", "pool timeout is thirty seconds"]);

    let first = sb.mem(&s, &["recall", "pool"]);
    assert!(first.contains("rate this recall"), "{first}");
    let second = sb.mem(&s, &["recall", "pool"]);
    assert!(!second.contains("rate this recall"), "1 in 3 by default:\n{second}");
    // every = 1 asks every time
    let third = sb.mem(&[("MEM_SESSION", "s1"), ("MEM_ANALYTICS_EVERY", "1")], &["recall", "pool"]);
    let id = recall_id(&third);

    let out = sb.mem(&s, &["rate", &id, "1:used", "*:irrelevant", "--verdict", "answered"]);
    assert!(out.contains("2 label(s), verdict answered"), "{out}");
    // defaults to the session's last recall
    sb.mem(&s, &["rate", "2:stale"]);
    let rates: Vec<_> = sb.events().into_iter().filter(|e| e["cmd"] == "rate").collect();
    assert_eq!(rates.len(), 2);
    assert_eq!(rates[0]["recall"], id.as_str());
    assert_eq!(rates[1]["recall"], id.as_str());
    assert_eq!(rates[0]["labels"][1]["label"], "irrelevant");

    let (ok, _, err) = sb.run(&s, &["rate", "9:used"]);
    assert!(!ok && err.contains("2 hit(s)"), "{err}");
    let (ok, _, err) = sb.run(&s, &["rate", "1:great"]);
    assert!(!ok && err.contains("a label is one of"), "{err}");

    // rating never reads the log: with the log gone, a recent recall still rates
    std::fs::remove_file(sb.root.join("store/.events.jsonl")).unwrap();
    sb.mem(&s, &["rate", &id, "--verdict", "partial"]);
    let (ok, _, err) = sb.run(&s, &["rate", "r000000", "1:used"]);
    assert!(!ok && err.contains("last 20 recalls"), "{err}");
    std::fs::write(sb.root.join("store/.events.jsonl"), "").unwrap();

    // no session and not inside Claude Code: no prompt
    let plain = sb.mem(&[], &["recall", "pool"]);
    assert!(!plain.contains("rate this recall"), "{plain}");

    sb.mem(&s, &["recall", "pool"]);
    sb.mem(&s, &["recall", "pool"]);
    sb.mem(&s, &["rate", "1:used", "2:relevant", "--verdict", "answered"]);
    let stats = sb.mem(&[], &["stats"]);
    assert!(stats.contains("precision 1.00"), "{stats}");
    assert!(stats.contains("answered 1 partial 0 missed 0"), "{stats}");
    assert!(stats.contains("re-query 33%"), "two of s1's three recalls were back to back:\n{stats}");
}

#[test]
fn expands_chain_into_drill_downs() {
    let sb = Sandbox::new();
    let s = [("MEM_SESSION", "d1")];
    sb.mem(&s, &["remember", "the cache is keyed by tenant"]);
    sb.mem(&s, &["remember", "the cache key includes the locale", "--supersedes", &sb.name("the-cache-is-keyed-by-tenant")]);
    sb.mem(&s, &["remember", "unrelated: deploys go out on tuesday"]);
    sb.mem(&s, &["recall", "cache"]);
    let out = sb.mem(&s, &["expand", &sb.name("the-cache-key-includes-the-locale")]);
    assert!(out.contains("the-cache-is-keyed-by-tenant"), "{out}");
    sb.mem(&s, &["expand", &sb.name("the-cache-is-keyed-by-tenant")]);
    sb.mem(&s, &["expand", &sb.name("unrelated-deploys-go-out-on-tuesday")]);

    let ex: Vec<_> = sb.events().into_iter().filter(|e| e["cmd"] == "expand").collect();
    assert_eq!(ex[0]["from"], "hit");
    assert_eq!(ex[0]["rank"], 1);
    assert_eq!(ex[1]["from"], "neighbor");
    assert_eq!(ex[1]["depth"], 2);
    assert_eq!(ex[2]["from"], "cold");

    let stats = sb.mem(&[], &["stats", "--by", "session"]);
    assert!(stats.contains("session=d1"), "{stats}");
    assert!(stats.contains("expanded after recall 100%"), "{stats}");
    assert!(stats.contains("1 from a hit, 1 deeper, 1 cold"), "{stats}");
    assert!(stats.contains("max depth 2"), "{stats}");
}

#[test]
fn a_rejected_bundle_is_still_logged_and_analytics_can_be_off() {
    let sb = Sandbox::new();
    sb.mem(&[("MEM_ANALYTICS_ENABLED", "false")], &["remember", "nothing logged"]);
    assert!(sb.events().is_empty());
    let out = sb.mem(&[], &["stats", "--by", "arm"]);
    assert!(out.contains("No events logged yet"), "{out}");
    sb.mem(&[], &["remember", "one logged"]);
    let out = sb.mem(&[], &["stats", "--by", "arm"]);
    assert!(out.contains("arm=(none)") && out.contains("remember  1"), "{out}");
}

#[test]
fn forgetting_a_false_memory_brings_back_what_it_hid() {
    let sb = Sandbox::new();
    let session = [("MEM_SESSION", "s-77")];
    sb.mem(&session, &["remember", "the cache is keyed by tenant"]);
    let old = sb.name("the-cache-is-keyed-by-tenant");
    sb.mem(&session, &["remember", "--supersedes", &old, "the cache is keyed by user"]);
    assert!(!sb.mem(&[], &["recall", "cache"]).contains(&old));
    let new = sb.name("the-cache-is-keyed-by-user");
    let seen = sb.mem(&[], &["expand", &new]);
    assert!(seen.contains("Saved from the command line") && seen.contains("conversation s-77"), "{seen}");
    let out = sb.mem(&[], &["forget", &new]);
    assert!(out.contains("holds again") && out.contains(&old), "{out}");
    assert!(sb.mem(&[], &["recall", "cache"]).contains(&old));
    assert_eq!(sb.events().iter().find(|e| e["cmd"] == "forget").unwrap()["restored"], 1);
    assert!(sb.mem(&[], &["stats"]).contains("forget 1 (1 memories held again)"));
}

#[test]
fn a_memory_rated_stale_is_handed_back_to_its_rater() {
    let sb = Sandbox::new();
    let s = [("MEM_SESSION", "s-78")];
    sb.mem(&s, &["remember", "the queue holds ten jobs"]);
    let old = sb.name("the-queue-holds-ten-jobs");
    let id = recall_id(&sb.mem(&s, &["recall", "queue"]));
    assert!(!sb.mem(&s, &["rate", &id, "1:used"]).contains(&old));
    let said = sb.mem(&s, &["rate", &id, "1:stale"]);
    assert!(said.contains(&format!("[{old}]")) && said.contains("mem remember --supersedes"), "{said}");
    let said = sb.mem(&[("MEM_SESSION", "s-78"), ("MEM_VIA", "mcp-local")], &["rate", &id, "1:wrong"]);
    assert!(said.contains("call `remember`") && !said.contains("mem remember"), "{said}");
    sb.mem(&s, &["remember", "--supersedes", &old, "--body", "seen in queue.rs", "the queue holds fifty jobs"]);
    assert!(!sb.mem(&s, &["rate", &id, "1:stale"]).contains(&old), "it no longer stands");
    assert!(sb.mem(&[], &["stats"]).contains("settling  1 memories rated no longer true were handed back, 1 replaced since"));
}

#[test]
fn an_overloaded_server_shows_in_its_stats() {
    let sb = Sandbox::new();
    sb.mem(&[], &["remember", "the cache is keyed by tenant"]);
    let log = sb.root.join("store/.events.jsonl");
    let mut lines = std::fs::read_to_string(&log).unwrap();
    let t = sb.events()[0]["t"].as_u64().unwrap();
    for e in [
        r#""cmd":"recall","busy":true,"ms":2000"#,
        r#""cmd":"remember","busy":true,"ms":2000"#,
        r#""cmd":"remember","again":true,"ms":30"#,
        r#""cmd":"embed","embedded":3,"ms":4000"#,
        r#""cmd":"embed","failed":true,"ms":0"#,
        r#""cmd":"accept","stored":"yes","state":"checking","named":false,"ms":4000"#,
        r#""cmd":"accept","stored":"no","busy":true,"ms":2000"#,
        r#""cmd":"remember","retry":true,"ms":100"#,
        r#""cmd":"remember","recheck":true,"ms":100"#,
        r#""cmd":"job_failed","kind":"check","tries":1,"ms":0"#,
        r#""cmd":"link","edges":2,"ok":true,"ms":10"#,
        r#""cmd":"cleanup","ok":true,"swept":40,"pairs":3,"stale":1,"bridges":0,"rechecked":2,"split":1,"left":7,"ms":10,"tokens":{"claude-haiku-5-5":[1500,250]}"#,
        r#""cmd":"link","edges":0,"ok":true,"ms":10,"tokens":{"claude-haiku-5-5":[2000,1000]}"#,
        r#""cmd":"link","edges":0,"ok":true,"ms":10,"tokens":{"claude-haiku-5-5":[1000,1000]}"#,
    ] {
        lines += &format!("{{\"at\":\"2026-12-27T00:00:00.000Z\",\"t\":{t},{e}}}\n");
    }
    std::fs::write(&log, lines).unwrap();
    let out = sb.mem(&[], &["stats", "--by", "arm"]);
    assert!(out.contains("3 call(s) turned away busy · 1 repeated save(s)"), "{out}");
    assert!(out.contains("3 memories embedded afterwards in 4s · model failed 1 times"), "{out}");
    assert!(out.contains("1 stored first · 1 not stored · 1 answered before the check was done · 3 linked with 2 edge(s) · 1 job tries failed"), "{out}");
    assert!(out.contains("1 run(s), 0 stopped early · 40 memories looked at · 3 pairs judged, 1 stale · 0 connections · 2 checked late, 1 split"), "{out}");
    assert!(out.contains("7 memories left to look at after the last one"), "{out}");
    assert!(out.contains("tokens    cleanup claude-haiku-5-5 1.5k in, 0.2k out · link claude-haiku-5-5 3.0k in, 2.0k out"), "{out}");
    assert!(out.contains("0 of 1 agent saves named their conversation (0 a chat) · 0 sent back"), "{out}");
    // A call that was turned away recalled and saved nothing.
    assert!(out.contains("remember  1") && !out.contains("recall    1"), "{out}");
}
