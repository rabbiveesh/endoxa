//! `Side` in Postgres: `notes`, one row per name, and `lines`, one row per logged line.

use super::Pg;
use crate::{Result, Side};

/// What a session was shown last: nobody should wait for the disk to have it. A recall that does stands still
/// whenever the disk does, and so do the callers behind it.
fn passing(name: &str) -> bool {
    name.starts_with("session/") || name.starts_with("recall/")
}

/// For the rest of the transaction, commit without waiting for the disk if $n is true.
macro_rules! unwaited {
    ($n:literal) => {
        concat!("set_config('synchronous_commit', CASE WHEN ", $n, " THEN 'off' ELSE current_setting('synchronous_commit') END, true)")
    };
}

impl Side for Pg {
    fn read(&self, name: &str) -> Result<Option<String>> {
        self.with(|c| Ok(c.query_opt("SELECT body FROM @notes WHERE name = $1", &[&name])?.map(|r| r.get(0))))
    }
    fn change(&self, name: &str, f: &mut dyn FnMut(Option<&str>) -> Option<String>) -> Result<()> {
        self.with(|c| {
            let mut t = c.transaction()?;
            // A lock on the name, not the row: the first writer has no row to lock.
            t.execute(concat!("SELECT pg_advisory_xact_lock(hashtextextended('note/' || $1, @tenant::int8 - 1)), ", unwaited!("$2")), &[&name, &passing(name)])?;
            let now: Option<String> = t.query_opt("SELECT body FROM @notes WHERE name = $1", &[&name])?.map(|r| r.get(0));
            if let Some(text) = f(now.as_deref()) {
                t.execute("INSERT INTO notes (tenant_id, name, body) VALUES (@tenant, $1, $2) ON CONFLICT (tenant_id, name) DO UPDATE SET body = excluded.body, at = now()", &[&name, &text])?;
            }
            t.commit()
        })
    }
    fn write(&self, name: &str, text: &str) -> Result<()> {
        let sql = concat!(
            "WITH w AS MATERIALIZED (SELECT ",
            unwaited!("$3"),
            ") INSERT INTO notes (tenant_id, name, body) SELECT @tenant, $1, $2 FROM w ON CONFLICT (tenant_id, name) DO UPDATE SET body = excluded.body, at = now()"
        );
        self.with(|c| c.execute(sql, &[&name, &text, &passing(name)]).map(|_| ()))
    }
    fn append(&self, name: &str, lines: &str) -> Result<()> {
        let all: Vec<&str> = lines.lines().filter(|l| !l.is_empty()).collect();
        self.with(|c| c.execute("INSERT INTO lines (tenant_id, log, body) SELECT @tenant, $1, b FROM unnest($2::text[]) WITH ORDINALITY AS l(b, n) ORDER BY n", &[&name, &all]).map(|_| ()))
    }
    fn lines(&self, name: &str) -> Result<String> {
        self.with(|c| {
            let mut out = String::new();
            for r in c.query("SELECT body FROM @lines WHERE log = $1 ORDER BY id", &[&name])? {
                out.push_str(r.get(0));
                out.push('\n');
            }
            Ok(out)
        })
    }
    fn since(&self, name: &str, secs: i64) -> Result<String> {
        self.with(|c| {
            let rows = c.query("SELECT body FROM @lines WHERE log = $1 AND at > now() - $2::float8 * interval '1 second' ORDER BY id", &[&name, &(secs as f64)])?;
            Ok(rows.iter().map(|r| r.get::<_, String>(0) + "\n").collect())
        })
    }
    fn many(&self) -> bool {
        true
    }
    fn newest(&self, prefix: &str, max: i64) -> Result<Vec<(String, String)>> {
        self.with(|c| Ok(c.query("SELECT name, body FROM @notes WHERE starts_with(name, $1) ORDER BY at DESC LIMIT $2", &[&prefix, &max])?.iter().map(|r| (r.get(0), r.get(1))).collect()))
    }
    fn forget(&self, prefix: &str, days: i32) -> Result<u64> {
        self.with(|c| c.execute("DELETE FROM notes WHERE tenant_id = @tenant AND starts_with(name, $1) AND at < now() - make_interval(days => $2)", &[&prefix, &days]))
    }
}
