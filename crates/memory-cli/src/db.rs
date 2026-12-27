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
    let model = memory_embed::Ollama::from_env().model;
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
            ev.set("added", added);
            ev.set("skipped", items.len() - added);
            ev.set("conflicts", differ.len());
            ev.set("unreadable", unreadable.len());
            ev.set("vectors", keep.len());
            println!("imported {added} belief(s) from {} ({} already there), {} vector(s)", dir.display(), items.len() - added, keep.len());
            for name in &unreadable {
                println!("  not a belief, left out: {name}");
            }
            if !differ.is_empty() {
                return Err(format!("{} belief(s) are in the database with different text, which was kept: {}", differ.len(), differ.join(", ")));
            }
        }
        DbCmd::Export { dir } => {
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            if std::fs::read_dir(&dir).map_err(|e| e.to_string())?.next().is_some() {
                return Err(format!("{} isn't empty", dir.display()));
            }
            let files = Files(dir.clone());
            let texts = db.texts()?;
            for (id, md) in &texts {
                files.put(id, md)?;
            }
            let vectors = db.vectors(&model);
            let ids: Vec<String> = vectors.keys().cloned().collect();
            files.save_vectors(&model, &vectors, &ids)?;
            ev.set("beliefs", texts.len());
            println!("exported {} belief(s) and {} vector(s) to {}", texts.len(), ids.len(), dir.display());
        }
    }
    Ok(())
}
