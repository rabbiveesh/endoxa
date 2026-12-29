//! Which way a session reaches endoxa: the `mem` command, or the tools of a local `mem mcp`.
//!
//! Set `[analytics] experiment = "surface"` and each Claude Code session gets one of the two, "cli" or
//! "mcp", from a hash of its id (`analytics::arm_for`). Everything a session is told follows its arm:
//! the instructions at its start and at each subagent's (`instructions`), and the hints in recalls and
//! hook nudges (`say`). `docs/design/surface-test.md` has the test and how it is read.

use std::sync::atomic::{AtomicBool, Ordering};

pub const EXPERIMENT: &str = "surface";
/// On the `mem` that `mem mcp` runs for a tool call, and in the event log's `via`.
pub const VIA_ENV: &str = "MEM_VIA";
pub const LOCAL: &str = "mcp-local";

static HOOK_TOOLS: AtomicBool = AtomicBool::new(false);

/// The surface test is on.
pub fn testing() -> bool {
    crate::load_settings().analytics.experiment == EXPERIMENT
}

/// This process answers a tool call of the local server.
pub fn local() -> bool {
    std::env::var(VIA_ENV).is_ok_and(|v| v == LOCAL)
}

/// A hook speaks to a session that has the tools.
pub fn hook_speaks_tools(yes: bool) {
    HOOK_TOOLS.store(yes, Ordering::Relaxed);
}

/// The wording for whoever reads this: `cli` names commands, `tools` names the MCP tools.
pub fn say<'a>(cli: &'a str, tools: &'a str) -> &'a str {
    if local() || HOOK_TOOLS.load(Ordering::Relaxed) { tools } else { cli }
}

/// What a session is told about its memory, in the words Veesh's CLAUDE.md used. The two differ only
/// in what they name, so that a difference between the arms comes from the route.
pub fn instructions() -> String {
    format!(
        "# Memory ({})\n\
         You have a persistent long-term memory. Use it every session:\n\
         - Before a task: {}. NEVER skip this, there are important steps for how we like to run the project\n\
         - When you learn something durable: {}.\n\n\
         After a recall, it asks you to rate how it was. ALWAYS do this{} - this is how it gets better for us.\n\n\
         Just state things as they are now, and don't go looking for old memories to update. But when a memory you were shown is no longer true, put it right then and there: {}. A decision or preference of the user's only changes when they say so.",
        say("`mem` CLI", "endoxa tools"),
        say("`mem recall \"<what you need>\"`", "call endoxa's `recall` tool with what you need"),
        say(
            "`mem remember \"<the point, in one line>\"`, one fact per call, claim crisp, detail in `--body \"...\"`",
            "call endoxa's `remember` tool with the point, in one line, one fact per call, claim crisp, detail in `evidence`"
        ),
        say(", with `mem rate`", ", with endoxa's `rate` tool"),
        say(
            "`mem remember --supersedes <its name> \"<what is true now>\"`, with what you saw in `--body`",
            "call `remember` with what is true now, `supersedes` naming it, and what you saw in `evidence`"
        ),
    )
}
