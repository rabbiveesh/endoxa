//! Which model judges a background pass, how it is called, and what happens when it is down.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    /// Two near-identical global beliefs with cached vectors, so no embedder is needed.
    fn new(name: &str) -> Sandbox {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("judges-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("store")).unwrap();
        std::fs::create_dir_all(root.join("cwd")).unwrap();
        for i in 1..=2 {
            let md = format!(
                "---\nid: b_{i}\nslug: s{i}\nscope: global\nclaim:\n  kind: text\n  text: >-\n    claim {i}\nprovenance:\n  txn_time: 2026-01-0{i}T00:00:00.000Z\nedges: []\n---\n"
            );
            std::fs::write(root.join(format!("store/b_{i}.md")), md).unwrap();
        }
        let cache = r#"{"model":"nomic-embed-text","vectors":{"b_1":[1.0,0.0],"b_2":[1.0,0.1]}}"#;
        std::fs::write(root.join("store/.embeddings.json"), cache).unwrap();
        Sandbox { root }
    }

    fn consolidate(&self, claude: &str) -> Output {
        Command::new(env!("CARGO_BIN_EXE_mem"))
            .args(["consolidate", "--fg"])
            .current_dir(self.root.join("cwd"))
            .env("MEMORY_DIR", self.root.join("store"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("MEM_NO_BG", "1")
            .env("OLLAMA_URL", "http://127.0.0.1:9")
            .env("CLAUDE_BIN", claude)
            .env_remove("JUDGE_MODEL")
            .env_remove("CLAUDE_CHAT_ARGS")
            .output()
            .unwrap()
    }

    fn metrics(&self) -> String {
        std::fs::read_to_string(self.root.join("store/.worker-metrics.jsonl")).unwrap()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn background_judging_defaults_to_haiku_without_the_users_connectors() {
    let sb = Sandbox::new("default");
    let (bin, args) = (sb.root.join("claude"), sb.root.join("args"));
    let reply = r#"{"result":"{\"relation\":\"none\"}","is_error":false}"#;
    std::fs::write(&bin, format!("#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' \"$@\" >> '{}'\necho '{reply}'\n", args.display())).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let o = sb.consolidate(bin.to_str().unwrap());
    assert!(o.status.success());
    let args = std::fs::read_to_string(args).unwrap();
    let args: Vec<&str> = args.lines().collect();
    assert!(args.contains(&"--safe-mode"), "{args:?}");
    assert!(args.windows(2).any(|w| w == ["--model", "haiku"]), "{args:?}");
    let m = sb.metrics();
    assert!(m.contains(r#""judge":"claude:haiku""#) && m.contains(r#""chat_errors":0"#) && m.contains(r#""ok":true"#), "{m}");
}

#[test]
fn a_pass_whose_judge_never_answers_fails_instead_of_counting_as_judged() {
    let sb = Sandbox::new("down");
    let o = sb.consolidate("/nonexistent/claude");
    let err = String::from_utf8_lossy(&o.stderr).into_owned();
    assert!(err.contains("judge claude:haiku gave no answer"), "{err}");
    let m = sb.metrics();
    assert!(m.contains(r#""ok":false"#) && m.contains(r#""chat_errors":1"#), "{m}");
}
