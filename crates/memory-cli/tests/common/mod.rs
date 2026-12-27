//! A sandbox for driving `mem hook` the way Claude Code does: a store, git repos, and hook events
//! as JSON on stdin. Synthetic fixtures only.
#![allow(dead_code)]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

pub struct Sandbox {
    pub root: PathBuf,
    pub env: Vec<(String, String)>,
}

impl Sandbox {
    pub fn new(tag: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("store")).unwrap();
        Sandbox { root, env: Vec::new() }
    }

    pub fn store(&self) -> PathBuf {
        self.root.join("store")
    }

    pub fn git(&self, cwd: &Path, args: &[&str]) {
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

    /// A repo `name` with one commit on `master`.
    pub fn repo(&self, name: &str) -> PathBuf {
        let p = self.root.join(name);
        std::fs::create_dir_all(&p).unwrap();
        self.git(&p, &["init", "-q", "-b", "master"]);
        self.git(&p, &["commit", "-q", "--allow-empty", "-m", "init"]);
        p
    }

    pub fn cmd(&self, cwd: &Path) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_mem"));
        c.current_dir(cwd)
            .env("MEMORY_DIR", self.store())
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("MEM_NO_BG", "1")
            .env("MEM_REMEMBER_PREJUDGE", "false")
            .env("MEM_NO_GH", "1")
            .env("MEM_MACHINE", "xps")
            .env("OLLAMA_URL", "http://127.0.0.1:9");
        for (k, v) in &self.env {
            c.env(k, v);
        }
        c
    }

    pub fn mem(&self, cwd: &Path, args: &[&str]) -> String {
        let o = self.cmd(cwd).args(args).output().unwrap();
        assert!(o.status.success(), "mem {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    /// Send one hook event from `cwd` (filled in as the event's cwd); stdout, trimmed. Must exit 0.
    pub fn hook(&self, cwd: &Path, ev: Value) -> String {
        let mut ev = ev;
        ev["cwd"] = Value::String(cwd.to_string_lossy().into_owned());
        let mut child = self.cmd(&self.root).arg("hook").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        // A hook that has nothing to do may exit before it reads this.
        let _ = child.stdin.take().unwrap().write_all(ev.to_string().as_bytes());
        let o = child.wait_with_output().unwrap();
        assert!(o.status.success());
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    /// The additionalContext of a hook reply ("" when none).
    pub fn context(reply: &str) -> String {
        serde_json::from_str::<Value>(reply)
            .ok()
            .and_then(|v| v["hookSpecificOutput"]["additionalContext"].as_str().map(str::to_string))
            .unwrap_or_default()
    }

    pub fn state(&self) -> Value {
        std::fs::read_to_string(self.store().join(".hook-state.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null)
    }

    /// Plant a belief file directly (kind/negative aspects optional).
    pub fn plant(&self, id: &str, scope: &str, claim: &str, aspects: &str) {
        let md = format!(
            "---\nid: {id}\nslug: {id}\nscope: {scope}\nclaim:\n  kind: text\n  text: >-\n    {claim}\n\
             author:\n  kind: agent\n  id: cli\nprovenance:\n  txn_time: 2026-11-01T00:00:00.000Z\n  valid_time: null\n\
             \x20 source:\n    kind: cli\n    session: mem\n    turn: 0\n  refs: []\n  derived_from: []\n\
             confidence:\n  directness: stated\n  observation_count: 1\n  source_weight: 0.8\n  asserted: null\n{aspects}\
             edges: []\ncoord: null\n---\n\nbody\n"
        );
        std::fs::write(self.store().join(format!("{id}.md")), md).unwrap();
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

pub fn bash_ok(session: &str, command: &str) -> Value {
    json!({"session_id": session, "hook_event_name": "PostToolUse", "tool_name": "Bash", "tool_input": {"command": command}, "tool_response": {"stdout": "", "stderr": ""}})
}

pub fn bash_fail(session: &str, command: &str, error: &str) -> Value {
    json!({"session_id": session, "hook_event_name": "PostToolUseFailure", "tool_name": "Bash", "tool_input": {"command": command}, "error": error})
}

/// A port for a server under test. Not one the system hands out (those start at 32768 on Linux): between
/// asking for one and the server listening on it, another test's stand-in or connection could be given the
/// same, and the test would then talk to that.
pub fn free_port() -> u16 {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let from = std::process::id() as usize * 50;
    loop {
        let p = 10_000 + ((from + NEXT.fetch_add(1, Ordering::Relaxed)) % 20_000) as u16;
        if TcpListener::bind(("127.0.0.1", p)).is_ok() {
            return p;
        }
    }
}

/// A stand-in for ollama's /api/embed, with `embed` as the model.
pub fn fake_ollama(embed: fn(&str) -> Vec<f32>) -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; len];
            let _ = r.read_exact(&mut body);
            let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let vecs: Vec<Vec<f32>> = req["input"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|t| embed(t.as_str().unwrap_or("")))
                .collect();
            let out = json!({ "embeddings": vecs }).to_string();
            let mut s = s;
            let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}", out.len());
        }
    });
    url
}
