//! The nightly copy of a hosted store: everything in it as the files a laptop's `mem` reads, packed
//! into one archive in a bucket. Any S3-compatible bucket does, and one that isn't with the database's
//! host is the point: it is what is left if that account is lost.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// Copies older than this are deleted.
const DAYS_KEPT: i64 = 30;

/// Where the copies go: the names `fly storage create` sets, which other providers' keys fit too.
struct Bucket {
    /// https://<endpoint>/<bucket>
    url: String,
    region: String,
    key: String,
    secret: String,
}

fn bucket() -> Option<Bucket> {
    let var = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    Some(Bucket {
        url: format!("{}/{}", var("AWS_ENDPOINT_URL_S3")?.trim_end_matches('/'), var("BUCKET_NAME")?),
        region: var("AWS_REGION").unwrap_or_else(|| "auto".into()),
        key: var("AWS_ACCESS_KEY_ID")?,
        secret: var("AWS_SECRET_ACCESS_KEY")?,
    })
}

impl Bucket {
    fn call(&self, method: &str, name: &str, file: Option<&Path>) -> Result<(), String> {
        let mut c = Command::new("curl");
        c.args(["--config", "-", "--silent", "--show-error", "--fail", "--max-time", "600", "--output", "/dev/null", "--aws-sigv4", &format!("aws:amz:{}:s3", self.region)]);
        match file {
            Some(f) => c.arg("--upload-file").arg(f),
            None => c.args(["--request", method]),
        };
        // The secret goes in on stdin, where a process list doesn't show it.
        let quoted = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
        let conf = format!("url = \"{}/{name}\"\nuser = \"{}:{}\"\n", quoted(&self.url), quoted(&self.key), quoted(&self.secret));
        let mut child = c.stdin(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("curl: {e}"))?;
        child.stdin.take().ok_or("no stdin")?.write_all(conf.as_bytes()).map_err(|e| e.to_string())?;
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        if out.status.success() { Ok(()) } else { Err(String::from_utf8_lossy(&out.stderr).trim().chars().take(300).collect()) }
    }
}

/// Copy the store into the bucket: the archive's size, or None when no bucket is set.
pub fn nightly() -> Result<Option<u64>, String> {
    let Some(b) = bucket() else { return Ok(None) };
    let tmp = std::env::temp_dir().join(format!("mem-export-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let r = (|| {
        let beliefs = tmp.join("beliefs");
        crate::db::export(&beliefs)?;
        let tar = tmp.join("store.tgz");
        let ok = Command::new("tar").arg("-C").arg(&tmp).arg("-czf").arg(&tar).arg("beliefs").status().map_err(|e| format!("tar: {e}"))?;
        if !ok.success() {
            return Err("tar failed".into());
        }
        let size = std::fs::metadata(&tar).map_err(|e| e.to_string())?.len();
        b.call("PUT", &format!("{}.tgz", day(0)), Some(&tar))?;
        for old in DAYS_KEPT..DAYS_KEPT + 7 {
            let _ = b.call("DELETE", &format!("{}.tgz", day(old)), None); // it may not be there
        }
        Ok(Some(size))
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    r
}

/// The date `ago` days back.
fn day(ago: i64) -> String {
    let days = crate::clean::now() as i64 / 86_400 - ago;
    // Howard Hinnant's days-to-civil.
    let z = days + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{:04}-{m:02}-{:02}", yoe + era * 400 + i64::from(m <= 2), doy - (153 * mp + 2) / 5 + 1)
}

#[cfg(test)]
mod tests {
    #[test]
    fn today_is_today() {
        assert_eq!(super::day(0), memory_core::iso_now()[..10]);
    }
}
