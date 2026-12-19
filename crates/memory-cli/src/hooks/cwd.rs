//! Provisional slot; filled on its own branch (see `mod.rs`).

use super::{HookSettings, Session};
use serde_json::Value;
use std::collections::BTreeMap;

pub fn handle(_ev: &Value, _sess: &mut Session, _cfg: &HookSettings, _pairs: &BTreeMap<String, u32>) -> Option<String> {
    None
}
