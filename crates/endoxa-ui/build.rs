//! Builds the Svelte UI (if it can) and generates `assets.rs`: a table of `include_bytes!`.
//!
//! Order: (1) Node + ui/node_modules present → `npm run build` into OUT_DIR, rerun when the UI
//! sources change; (2) a prebuilt ui/dist/ → embed it; (3) otherwise a placeholder page.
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
        let status = Command::new(npm).args(["run", "build", "--silent"]).current_dir(&ui).env("ENDOXA_UI_OUT", &built_dir).status();
        match status {
            Ok(s) if s.success() => dist = Some(built_dir.clone()),
            Ok(s) => println!("cargo:warning=endoxa-ui: `npm run build` failed ({s}); embedding the placeholder"),
            Err(e) => println!("cargo:warning=endoxa-ui: couldn't run npm ({e}); embedding the placeholder"),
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
