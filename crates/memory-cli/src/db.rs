//! `mem db` — looking after the Postgres store: size, moving beliefs in and out, rebuilding the index.

use crate::cli::DbCmd;

#[cfg(not(feature = "postgres"))]
pub fn cmd_db(_: DbCmd) {
    eprintln!("this `mem` was built without Postgres support (cargo build --features postgres)");
    std::process::exit(1);
}

#[cfg(feature = "postgres")]
pub fn cmd_db(action: DbCmd) {
    let mut ev = crate::analytics::Event::start("db");
    let name = match &action {
        DbCmd::Status => "status",
        DbCmd::Import { .. } => "import",
        DbCmd::Export { .. } => "export",
        DbCmd::Reindex => "reindex",
        DbCmd::Tenants { .. } => "tenants",
    };
    ev.set("action", name);
    if let Err(e) = run(action, &mut ev) {
        ev.set("failed", true);
        ev.finish();
        eprintln!("mem db {name}: {e}");
        std::process::exit(1);
    }
}

#[cfg(feature = "postgres")]
fn run(action: DbCmd, ev: &mut crate::analytics::Event) -> Result<(), String> {
    use memory_core::Belief;
    use memory_store::{pg, Files, Store};
    let url = memory_store::url().ok_or_else(|| format!("set {} to the database first", memory_store::URL_ENV))?;
    let db = pg::shared(&url)?;
    let model = memory_embed::Embedder::from_env().model().to_string();
    match action {
        DbCmd::Status => {
            for (table, rows, bytes) in db.status()? {
                println!("{table:<11} {rows:>9} rows  {:>9.1} MB", bytes as f64 / 1e6);
            }
        }
        DbCmd::Reindex => {
            let n = db.reindex()?;
            ev.set("beliefs", n);
            println!("rebuilt the search tables from {n} belief(s)");
        }
        DbCmd::Tenants { step } => {
            ev.set("step", step.as_deref().unwrap_or("status"));
            match step.as_deref() {
                Some("on") => db.tenants_on()?,
                Some("off") => db.tenants_off()?,
                Some(_) => db.tenants_finish()?,
                None => (),
            }
            let state = db.state()?;
            ev.set("state", match state { pg::State::Alone => "alone", pg::State::Both(_) => "both", pg::State::Split => "split" });
            println!("{}", match state {
                pg::State::Alone => "One store, and tables that know of no other.",
                pg::State::Both(true) => "Half-way to several stores: restart the servers and the clean-up machine, then `mem db tenants finish`. `mem db tenants off` goes back.",
                pg::State::Both(false) => "Half-way back to one store: restart the servers and the clean-up machine, then `mem db tenants finish`. `mem db tenants on` goes on to several.",
                pg::State::Split => "Ready for several stores.",
            });
            for (name, n) in db.tenants()? {
                println!("  {name}: {n} records");
            }
        }
        DbCmd::Import { dir } => {
            let mut items = Vec::new();
            let mut unreadable = Vec::new();
            for entry in std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))? {
                let path = entry.map_err(|e| e.to_string())?.path();
                if path.extension().and_then(|e| e.to_str()) != Some("md") {
                    continue;
                }
                match std::fs::read_to_string(&path).ok().and_then(|t| Belief::parse(&t).map(|b| (b.txn_time, b.id, t))) {
                    Some(x) => items.push(x),
                    None => unreadable.push(path.file_name().unwrap_or_default().to_string_lossy().into_owned()),
                }
            }
            items.sort(); // recorded in the order they were believed
            let items: Vec<(String, String)> = items.into_iter().map(|(_, id, md)| (id, md)).collect();
            let (added, differ) = db.put_all(&items)?;
            let there: std::collections::HashSet<&str> = items.iter().map(|x| x.0.as_str()).collect();
            let vectors = Files(dir.clone()).vectors(&model);
            let keep: Vec<(&str, &[f32])> =
                vectors.iter().filter(|(id, _)| there.contains(id.as_str()) && !differ.contains(id)).map(|(id, v)| (id.as_str(), v.as_slice())).collect();
            db.put_vectors(&model, &keep)?;
            // A server embeds what came without a vector for its model.
            memory_store::Queue::add(&db, &[("embed_all", String::new(), 0.0)])?;
            let beside = import_side(&dir, &db)?;
            ev.set("beside", beside);
            ev.set("added", added);
            ev.set("skipped", items.len() - added);
            ev.set("conflicts", differ.len());
            ev.set("unreadable", unreadable.len());
            ev.set("vectors", keep.len());
            println!("imported {added} belief(s) from {} ({} already there), {} vector(s), {beside} side note(s) and log line(s)", dir.display(), items.len() - added, keep.len());
            for name in &unreadable {
                println!("  not a belief, left out: {name}");
            }
            if !differ.is_empty() {
                return Err(format!("{} belief(s) are in the database with different text, which was kept: {}", differ.len(), differ.join(", ")));
            }
        }
        DbCmd::Export { dir } => {
            let (beliefs, vectors) = export(&dir)?;
            ev.set("beliefs", beliefs);
            println!("exported {beliefs} belief(s) and {vectors} vector(s) to {}", dir.display());
        }
    }
    Ok(())
}

/// Write the whole store out as files, into an empty or new directory: (beliefs, vectors).
#[cfg(feature = "postgres")]
pub fn export(dir: &std::path::Path) -> Result<(usize, usize), String> {
    use memory_store::{pg, Files, Store};
    let db = pg::shared(&memory_store::url().ok_or("no database")?)?;
    let model = memory_embed::Embedder::from_env().model().to_string();
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    if std::fs::read_dir(dir).map_err(|e| e.to_string())?.next().is_some() {
        return Err(format!("{} isn't empty", dir.display()));
    }
    let files = Files(dir.to_path_buf());
    let texts = db.texts()?;
    for (id, md) in &texts {
        files.put(id, md)?;
    }
    let vectors = db.vectors(&model);
    let ids: Vec<String> = vectors.keys().cloned().collect();
    files.save_vectors(&model, &vectors, &ids)?;
    export_side(&db, dir)?;
    Ok((texts.len(), ids.len()))
}

#[cfg(not(feature = "postgres"))]
pub fn export(_: &std::path::Path) -> Result<(usize, usize), String> {
    Err("this `mem` was built without Postgres support".into())
}

/// Notes that are one file each, and the same in both homes. Sign-ins only ever come in.
#[cfg(feature = "postgres")]
const NOTES: [&str; 4] = [".oauth.json", crate::worlds::FILE, crate::context::SCOPE_MAP_FILE, "scope-aliases.json"];
#[cfg(feature = "postgres")]
const LOGS: [&str; 3] = [".events.jsonl", ".worker-metrics.jsonl", "novelty-probes.jsonl"];
#[cfg(feature = "postgres")]
const SWEEPS: &str = ".sweep-ledger.json";

/// Bring in what lies beside the beliefs. A note the database has stays as it is there; of a log only
/// the lines added since the last import come over.
#[cfg(feature = "postgres")]
fn import_side(dir: &std::path::Path, db: &memory_store::pg::Pg) -> Result<usize, String> {
    use memory_store::Side;
    use serde_json::Value;
    let files = memory_store::Beside(dir.to_path_buf());
    let mut n = 0;
    let mut keep = |name: &str, text: &str| {
        db.change(name, &mut |had| {
            n += had.is_none() as usize;
            had.is_none().then(|| text.to_string())
        })
    };
    for name in NOTES {
        if let Some(t) = files.read(name)? {
            keep(name, &t)?;
        }
    }
    // One file here is a note per thing there (`Side::many`).
    let json = |name: &str| -> Result<Value, String> { Ok(files.read(name)?.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null)) };
    for (pair, v) in json(SWEEPS)?.as_object().into_iter().flatten().filter(|(k, _)| k.contains('|') && !k.starts_with("__")) {
        keep(&format!("sweep/{pair}"), &v.to_string())?;
    }
    for (id, v) in json(".analytics-state.json")?["sessions"].as_object().into_iter().flatten() {
        keep(&format!("session/{id}"), &v.to_string())?;
    }
    for v in json(".recent-recalls.json")?.as_array().into_iter().flatten() {
        if let Some(id) = v["id"].as_str() {
            keep(&format!("recall/{id}"), &v.to_string())?;
        }
    }
    for name in LOGS {
        let text = files.lines(name)?;
        let all: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
        let mark = format!("imported/{name}");
        let had: usize = db.read(&mark)?.and_then(|t| t.parse().ok()).unwrap_or(0);
        for lines in all.get(had..).unwrap_or_default().chunks(2000) {
            db.append(name, &lines.join("\n"))?;
            n += lines.len();
        }
        if all.len() > had {
            db.write(&mark, &all.len().to_string())?;
        }
    }
    Ok(n)
}

#[cfg(feature = "postgres")]
fn export_side(db: &memory_store::pg::Pg, dir: &std::path::Path) -> Result<(), String> {
    use memory_store::Side;
    use serde_json::{Map, Value};
    let files = memory_store::Beside(dir.to_path_buf());
    for name in NOTES.into_iter().filter(|n| *n != ".oauth.json") {
        if let Some(t) = db.read(name)? {
            files.write(name, &t)?;
        }
    }
    let swept: Map<String, Value> = db
        .newest("sweep/", i64::MAX)?
        .into_iter()
        .filter_map(|(k, t)| Some((k.strip_prefix("sweep/")?.to_string(), serde_json::from_str(&t).ok()?)))
        .collect();
    if !swept.is_empty() {
        files.write(SWEEPS, &Value::Object(swept).to_string())?;
    }
    for name in LOGS {
        let text = db.lines(name)?;
        if !text.is_empty() {
            files.append(name, &text)?;
        }
    }
    Ok(())
}
