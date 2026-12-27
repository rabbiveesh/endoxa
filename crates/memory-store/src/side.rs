//! A store's side state: named texts (sign-ins, the scope map, worlds, worker state) and logs that
//! only grow (events, worker metrics). Files keep them beside the beliefs under the same names they
//! have always had; in Postgres they are the tables `notes` and `lines`, so a server needs no disk
//! and several servers see the same thing.

use crate::Result;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub trait Side {
    fn read(&self, name: &str) -> Result<Option<String>>;
    /// Read a note, and write what `f` makes of it (`None` = leave it), with nobody writing in
    /// between. `f` may run twice.
    fn change(&self, name: &str, f: &mut dyn FnMut(Option<&str>) -> Option<String>) -> Result<()>;
    fn write(&self, name: &str, text: &str) -> Result<()> {
        self.change(name, &mut |_| Some(text.to_string()))
    }
    /// Add whole lines to a log.
    fn append(&self, name: &str, lines: &str) -> Result<()>;
    fn lines(&self, name: &str) -> Result<String>;
    /// The lines of the last `secs` seconds, where that is cheaper than all of them.
    fn since(&self, name: &str, _secs: i64) -> Result<String> {
        self.lines(name)
    }
    /// Keeps a note per thing (`recall/r12ab34`) cheaply, and can list the newest of a kind. A
    /// directory can't, and keeps one bounded note for all of them.
    fn many(&self) -> bool {
        false
    }
    /// The newest `max` notes whose name starts with `prefix`, newest first.
    fn newest(&self, _prefix: &str, _max: i64) -> Result<Vec<(String, String)>> {
        Ok(Vec::new())
    }
    /// Forget notes under `prefix` untouched for `days`.
    fn forget(&self, _prefix: &str, _days: i32) -> Result<u64> {
        Ok(0)
    }
}

/// The side state of the store in `dir`, wherever `open(dir)` keeps its beliefs.
pub fn side(dir: &Path) -> Box<dyn Side> {
    #[cfg(feature = "postgres")]
    if let Some(u) = crate::url() {
        // `open` ends the process over a database it can't use; a log line isn't worth that.
        return match crate::pg::shared(&u) {
            Ok(p) => Box::new(p),
            Err(e) => Box::new(Unreachable(e)),
        };
    }
    Box::new(Beside(dir.to_path_buf()))
}

#[cfg(feature = "postgres")]
struct Unreachable(String);

#[cfg(feature = "postgres")]
impl Side for Unreachable {
    fn read(&self, _: &str) -> Result<Option<String>> {
        Err(self.0.clone())
    }
    fn change(&self, _: &str, _: &mut dyn FnMut(Option<&str>) -> Option<String>) -> Result<()> {
        Err(self.0.clone())
    }
    fn append(&self, _: &str, _: &str) -> Result<()> {
        Err(self.0.clone())
    }
    fn lines(&self, _: &str) -> Result<String> {
        Err(self.0.clone())
    }
}

/// Files in the store's directory.
pub struct Beside(pub PathBuf);

impl Side for Beside {
    fn read(&self, name: &str) -> Result<Option<String>> {
        match std::fs::read_to_string(self.0.join(name)) {
            Ok(t) => Ok(Some(t)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", self.0.join(name).display())),
        }
    }
    fn change(&self, name: &str, f: &mut dyn FnMut(Option<&str>) -> Option<String>) -> Result<()> {
        // One process at a time is all a directory promises: two commands at the same moment can
        // still lose one's change, never leave a torn file.
        static CHANGING: Mutex<()> = Mutex::new(());
        let _changing = CHANGING.lock().unwrap_or_else(|e| e.into_inner());
        let Some(text) = f(self.read(name)?.as_deref()) else { return Ok(()) };
        let (path, tmp) = (self.0.join(name), self.0.join(format!("{name}.{}.tmp", std::process::id())));
        // Sign-ins are only the owner's to read.
        let write = || -> std::io::Result<()> {
            let mut o = std::fs::OpenOptions::new();
            o.write(true).create(true).truncate(true);
            if name == ".oauth.json" {
                o.mode(0o600);
            }
            let mut w = o.open(&tmp)?;
            w.write_all(text.as_bytes())?;
            if name == ".oauth.json" {
                w.sync_all()?;
            }
            std::fs::rename(&tmp, &path)
        };
        write().map_err(|e| format!("{}: {e}", path.display()))
    }
    fn append(&self, name: &str, lines: &str) -> Result<()> {
        // One write with O_APPEND: concurrent `mem` calls don't interleave lines.
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.0.join(name))
            .and_then(|mut w| w.write_all(lines.as_bytes()))
            .map_err(|e| format!("{}: {e}", self.0.join(name).display()))
    }
    fn lines(&self, name: &str) -> Result<String> {
        Ok(self.read(name)?.unwrap_or_default())
    }
}
