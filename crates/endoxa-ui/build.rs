//! Builds the Svelte UI (if it can) and generates `assets.rs`: a table of `include_bytes!`.
//!
//! Order: (1) Node + ui/node_modules present → `npm run build` into OUT_DIR, rerun when the UI
//! sources change (a failed build fails the cargo build: node_modules means the UI was wanted); (2) a prebuilt ui/dist/ → embed it; (3) otherwise a placeholder page.
//! Never touches the network: installing node_modules (`npm ci`) is a manual, one-time step.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let ui = root.join("ui");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    for p in ["src", "index.html", "package.json", "package-lock.json", "vite.config.js", "public", "dist", "node_modules/.package-lock.json"] {
        println!("cargo:rerun-if-changed=ui/{p}");
    }
    println!("cargo:rerun-if-env-changed=ENDOXA_UI_SKIP_BUILD");

    let built_dir = out.join("dist");
    let mut dist: Option<PathBuf> = None;
    let skip = std::env::var("ENDOXA_UI_SKIP_BUILD").is_ok();
    if !skip && ui.join("node_modules").is_dir() {
        let npm = if cfg!(windows) { "npm.cmd" } else { "npm" };
        let out = Command::new(npm).args(["run", "build", "--silent"]).current_dir(&ui).env("ENDOXA_UI_OUT", &built_dir).output();
        // node_modules is there, so a UI was wanted: a failed build stops here, loudly, instead of
        // quietly shipping the placeholder (cargo hides build-script warnings on `cargo install`).
        match out {
            Ok(o) if o.status.success() => dist = Some(built_dir.clone()),
            Ok(o) => fail(&format!(
                "`npm run build` failed ({}).\n{}{}\nIf it is the Node version: Vite needs Node >= 20.19 (see ui/.node-version), and this is {}. After switching Node, run `npm ci` again in crates/endoxa-ui/ui.",
                o.status,
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr),
                node_version()
            )),
            Err(e) => fail(&format!("couldn't run npm ({e}), but ui/node_modules exists.")),
        }
    } else if !skip && ui.join("package.json").is_file() && !ui.join("dist/index.html").is_file() {
        println!("cargo:warning=endoxa-ui: UI not built (run `npm ci` in crates/endoxa-ui/ui to include it); `mem serve` will say so");
    }
    if dist.is_none() && ui.join("dist/index.html").is_file() {
        dist = Some(ui.join("dist"));
    }

    let mut files: Vec<(String, PathBuf)> = Vec::new();
    let built = match &dist {
        Some(d) => {
            walk(d, d, &mut files);
            true
        }
        None => {
            let p = out.join("placeholder.html");
            std::fs::write(&p, PLACEHOLDER).unwrap();
            files.push(("index.html".into(), p));
            false
        }
    };
    files.sort();
    let mut code = String::from("static ASSETS: &[(&str, &[u8])] = &[\n");
    for (rel, path) in &files {
        code.push_str(&format!("    ({rel:?}, include_bytes!({:?})),\n", path.display().to_string()));
    }
    code.push_str("];\n");
    code.push_str(&format!("static BUILT: bool = {built};\n"));
    std::fs::write(out.join("assets.rs"), code).unwrap();
}

fn fail(why: &str) -> ! {
    eprintln!("endoxa-ui: {why}");
    eprintln!("To build mem without the UI anyway, set ENDOXA_UI_SKIP_BUILD=1 (or delete crates/endoxa-ui/ui/node_modules).");
    std::process::exit(1);
}

fn node_version() -> String {
    Command::new("node").arg("--version").output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).filter(|v| !v.is_empty()).unwrap_or_else(|| "no node on PATH".into())
}

fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(base, &p, out);
        } else if let Ok(rel) = p.strip_prefix(base) {
            out.push((rel.to_string_lossy().replace('\\', "/"), p.clone()));
        }
    }
}

const PLACEHOLDER: &str = r#"<!doctype html><html lang="en"><meta charset="utf-8"><title>endoxa</title>
<body style="font:16px system-ui;max-width:40rem;margin:4rem auto;padding:0 1rem;color:#1a1a18">
<h1 style="font-size:1.4rem">The viewer's UI isn't in this build</h1>
<p>This <code>mem</code> was built without Node, so only the API is here (try <a href="/api/context">/api/context</a>).</p>
<p>To include the UI: run <code>npm ci</code> in <code>crates/endoxa-ui/ui</code> and rebuild <code>mem</code>,
or point <code>MEM_UI_DIR</code> at a built <code>dist/</code>.</p></body></html>"#;
