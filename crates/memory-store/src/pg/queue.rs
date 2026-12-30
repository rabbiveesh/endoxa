//! `Queue` in Postgres: rows in `saves` and `jobs`, taken with SKIP LOCKED so that any number of
//! servers can share them.

use super::{set_timeout, Pg, Tx};
use crate::{Backlog, Job, NotAccepted, Queue, Result, Save, Todo};
use postgres::{Error, Row};

const SAVE: &str = "id, req::text, to_char(at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'), extract(epoch FROM now() - at)::bigint, state, result::text, key";

fn save(r: &Row) -> Save {
    Save { id: r.get(0), req: r.get(1), at: r.get(2), age_secs: r.get(3), state: r.get(4), result: r.get(5), key: r.get(6) }
}

fn add(t: &mut Tx, jobs: &[Todo]) -> std::result::Result<(), Error> {
    for (kind, target, secs) in jobs {
        t.execute("INSERT INTO jobs (tenant_id, kind, ref, due) VALUES (@tenant, $1, $2, now() + $3 * interval '1 second') ON CONFLICT DO NOTHING", &[kind, target, secs])?;
    }
    Ok(())
}

impl Queue for Pg {
    fn accept(&self, key: &str, req: &str) -> std::result::Result<(Save, bool), NotAccepted> {
        let mut committing = false;
        let r = self.with(|c| {
            committing = false;
            let mut t = c.transaction()?;
            set_timeout(&mut t, "2s")?;
            t.execute("SELECT pg_advisory_xact_lock(hashtextextended($1, @tenant::int8 - 1))", &[&key])?;
            let there = t.query_opt(&format!("SELECT {SAVE} FROM @saves WHERE key = $1 ORDER BY id DESC LIMIT 1"), &[&key])?.map(|r| save(&r));
            if let Some(s) = there.filter(|s| matches!(s.state.as_str(), "checking" | "split")) {
                return Ok((s, false));
            }
            let s = save(&t.query_one(&format!("INSERT INTO saves (tenant_id, key, req) VALUES (@tenant, $1, $2::text::jsonb) RETURNING {SAVE}"), &[&key, &req])?);
            add(&mut t, &[("check", s.id.to_string(), 0.0)])?;
            committing = true;
            t.commit()?;
            Ok((s, true))
        });
        r.map_err(|e| if committing { NotAccepted::Unknown(e) } else { NotAccepted::No(e) })
    }

    fn save(&self, id: i64) -> Result<Option<Save>> {
        self.with(|c| Ok(c.query_opt(&format!("SELECT {SAVE} FROM @saves WHERE id = $1"), &[&id])?.map(|r| save(&r))))
    }

    fn due(&self) -> Result<Vec<String>> {
        self.with(|c| {
            let rows = c.query("SELECT DISTINCT kind FROM @jobs WHERE due <= now() AND (leased IS NULL OR leased < now())", &[])?;
            Ok(rows.iter().map(|r| r.get(0)).collect())
        })
    }

    fn take(&self, kind: &str, n: i64, lease_secs: f64) -> Result<Vec<Job>> {
        self.with(|c| {
            let rows = c.query(
                "UPDATE jobs SET leased = now() + $3 * interval '1 second', tries = tries + 1 WHERE tenant_id = @tenant AND id IN (
                   SELECT id FROM jobs WHERE tenant_id = @tenant AND kind = $1 AND due <= now() AND (leased IS NULL OR leased < now())
                   ORDER BY due LIMIT $2 FOR UPDATE SKIP LOCKED
                 ) RETURNING id, kind, ref, tries",
                &[&kind, &n, &lease_secs],
            )?;
            Ok(rows.iter().map(|r| Job { id: r.get(0), kind: r.get(1), target: r.get(2), tries: r.get(3) }).collect())
        })
    }

    fn hold(&self, ids: &[i64], lease_secs: f64) -> Result<()> {
        self.with(|c| c.execute("UPDATE jobs SET leased = now() + $2 * interval '1 second' WHERE tenant_id = @tenant AND id = ANY($1) AND leased > now()", &[&ids, &lease_secs]).map(|_| ()))
    }

    fn done(&self, job: &Job, decided: Option<(i64, &str, &str)>, next: &[Todo]) -> Result<()> {
        self.with(|c| {
            let mut t = c.transaction()?;
            // Someone else has it now if our lease ran out; then theirs is the word that counts.
            if t.execute("DELETE FROM jobs WHERE tenant_id = @tenant AND id = $1 AND tries = $2", &[&job.id, &job.tries])? == 0 {
                return Ok(());
            }
            if let Some((id, state, result)) = decided {
                t.execute("UPDATE saves SET state = $2, result = $3::text::jsonb WHERE tenant_id = @tenant AND id = $1", &[&id, &state, &result])?;
            }
            add(&mut t, next)?;
            t.commit()
        })
    }

    fn again(&self, job: &Job, delay_secs: f64, error: &str) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE jobs SET leased = NULL, due = now() + $3 * interval '1 second', error = $4 WHERE tenant_id = @tenant AND id = $1 AND tries = $2",
                &[&job.id, &job.tries, &delay_secs, &error],
            )
            .map(|_| ())
        })
    }

    fn add(&self, jobs: &[Todo]) -> Result<()> {
        self.with(|c| {
            let mut t = c.transaction()?;
            add(&mut t, jobs)?;
            t.commit()
        })
    }

    fn resaved(&self, id: i64) -> Result<bool> {
        self.with(|c| {
            let mut t = c.transaction()?;
            let was = t.execute("UPDATE saves SET state = 'resaved' WHERE tenant_id = @tenant AND id = $1 AND state IN ('split', 'resaved')", &[&id])?;
            // Only a split nobody is filing right now can still be called off.
            t.execute("DELETE FROM jobs WHERE tenant_id = @tenant AND kind = 'split' AND ref = $1 AND (leased IS NULL OR leased < now())", &[&id.to_string()])?;
            t.commit()?;
            Ok(was > 0)
        })
    }

    fn unchecked(&self, max: i64) -> Result<Vec<Save>> {
        let sql = format!("SELECT {SAVE} FROM @saves WHERE state = 'filed' AND result->>'prejudge' = 'unavailable' ORDER BY id LIMIT $1");
        self.with(|c| Ok(c.query(&sql, &[&max])?.iter().map(save).collect()))
    }

    fn settle(&self, id: i64, state: &str, result: &str) -> Result<()> {
        self.with(|c| c.execute("UPDATE saves SET state = $2, result = $3::text::jsonb WHERE tenant_id = @tenant AND id = $1", &[&id, &state, &result]).map(|_| ()))
    }

    fn forget_saves(&self, days: i32) -> Result<u64> {
        self.with(|c| {
            c.execute("DELETE FROM saves WHERE tenant_id = @tenant AND state NOT IN ('checking', 'split') AND coalesce(result->>'prejudge', '') <> 'unavailable' AND at < now() - make_interval(days => $1)", &[&days])
        })
    }

    fn backlog(&self) -> Result<Backlog> {
        self.with(|c| {
            let r = c.query_one(
                "SELECT count(*), coalesce(extract(epoch FROM now() - min(due)), 0)::bigint, count(*) FILTER (WHERE tries >= 3) FROM @jobs WHERE (due <= now() OR leased > now()) AND kind <> 'cleanup'",
                &[],
            )?;
            Ok(Backlog { open: r.get(0), oldest_secs: r.get::<_, i64>(1).max(0), failing: r.get(2) })
        })
    }
}

