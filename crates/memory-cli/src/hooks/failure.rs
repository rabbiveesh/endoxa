//! Provisional slot; filled on its own branch (see `mod.rs`).

use super::{HookSettings, Session};
use serde_json::Value;

pub fn handle(_ev: &Value, _sess: &mut Session, _cfg: &HookSettings) -> Option<String> {
    None
}
