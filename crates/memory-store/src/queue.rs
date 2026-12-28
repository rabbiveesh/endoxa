//! What a hosted server keeps besides the beliefs: the saves it has accepted and the work it owes.
//! Only Postgres has this. On files each `mem` does its own work start to finish.

use crate::Result;

/// One accepted save. `req` and `result` are JSON text: what is in them is the caller's business.
#[derive(Debug, Clone, PartialEq)]
pub struct Save {
    pub id: i64,
    pub req: String,
    /// When it was accepted, as a belief's `txn_time`.
    pub at: String,
    pub age_secs: i64,
    /// checking | filed | split | returned | resaved | refused
    pub state: String,
    pub result: String,
    /// What it was accepted under: a hash of what was sent.
    pub key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    pub id: i64,
    pub kind: String,
    pub target: String,
    /// Times it was taken, this one included.
    pub tries: i32,
}

/// Work to add: kind, what it is about, and in how many seconds it is due.
pub type Todo<'a> = (&'a str, String, f64);

#[derive(Debug, PartialEq)]
pub enum NotAccepted {
    /// Nothing was stored.
    No(String),
    /// The database went away while committing, so nobody can say. Sending it again is safe.
    Unknown(String),
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Backlog {
    /// Due now or being worked on.
    pub open: i64,
    /// How long the oldest of those has been due.
    pub oldest_secs: i64,
    /// Failed three times or more.
    pub failing: i64,
}

pub trait Queue: Send + Sync {
    /// Take on a save, and the job of checking it, in one transaction. The same `key` while the
    /// earlier one is undecided is that earlier one (`false` = it was there already).
    fn accept(&self, key: &str, req: &str) -> std::result::Result<(Save, bool), NotAccepted>;
    fn save(&self, id: i64) -> Result<Option<Save>>;
    /// The kinds of work there are due jobs of. One question for all of them, because it is asked all day.
    fn due(&self) -> Result<Vec<String>>;
    /// Take up to `n` due jobs of `kind` for `lease_secs`.
    fn take(&self, kind: &str, n: i64, lease_secs: f64) -> Result<Vec<Job>>;
    /// Still working on these: keep them another `lease_secs`.
    fn hold(&self, ids: &[i64], lease_secs: f64) -> Result<()>;
    /// The job is done: record what became of its save, and what is to do next, with it.
    fn done(&self, job: &Job, decided: Option<(i64, &str, &str)>, next: &[Todo]) -> Result<()>;
    /// Give the job back, due again in `delay_secs`.
    fn again(&self, job: &Job, delay_secs: f64, error: &str) -> Result<()>;
    /// Add work. What is already there stays as it is.
    fn add(&self, jobs: &[Todo]) -> Result<()>;
    /// The caller sent the parts of save `id` itself: don't file our split of it.
    fn resaved(&self, id: i64) -> Result<bool>;
    /// The oldest saves filed without a check, because the judge was away.
    fn unchecked(&self, max: i64) -> Result<Vec<Save>>;
    /// Record what became of a save that no job is about any more.
    fn settle(&self, id: i64, state: &str, result: &str) -> Result<()>;
    /// Drop the records of saves decided more than `days` ago. The memories stay.
    fn forget_saves(&self, days: i32) -> Result<u64>;
    /// The daily clean-up isn't counted: nobody waits for it.
    fn backlog(&self) -> Result<Backlog>;
}

/// The queue, when the store is in Postgres.
pub fn queue() -> Option<Box<dyn Queue>> {
    #[cfg(feature = "postgres")]
    if let Some(u) = crate::url() {
        return crate::pg::shared(&u).ok().map(|p| Box::new(p) as Box<dyn Queue>);
    }
    None
}
