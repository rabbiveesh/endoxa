# endoxa plugin for Claude Code

Plans are where an agent's open questions live. When a hypothesis turns out to be a dead end, the
plan item gets ticked off and the knowledge that "we checked X, and it isn't X because Y" is lost,
so the next session checks X again. This plugin keeps it.

- **Leads become beliefs.** A plan item that investigates something becomes an open `lead` or
  `hypothesis` belief in endoxa, in the current scope, as soon as it's planned. That covers items
  starting with `Lead:` or `Hypothesis:`, and items worded like "check whether…" or "figure out
  why…". Each item is written once.
- **Closing one asks what came of it.** When Claude marks a lead done, the completion is held once
  and Claude is asked to run one of these:
  - `mem plan resolve <lead> --dead-end "why"`
  - `mem plan resolve <lead> --confirmed "finding"`
  - `mem plan resolve <lead> --dropped "why"`

  The outcome supersedes the lead, so `mem recall` shows "Dead end: … because …". If an item is
  deleted instead, Claude gets the same prompt.
- **Steps aren't recorded.** Items like "run the tests" stay out of the belief log.
- **Open leads carry over.** A new session in the same scope starts with the leads still open there.

- **Saves say where they came from.** On a save to a hosted endoxa over its connector, the session's own id is
  filled in (`hooks/session.sh`; needs node, jq or python3, not `mem`).

- **MCP or CLI.** While `[analytics] experiment = "surface"` is set, it tells each session and subagent how to reach its
  memory, in the words of its arm ([surface-test.md](../../docs/design/surface-test.md)).

Hooks used: `SessionStart`, `SubagentStart`, `TaskCreated`, `TaskCompleted`, and `PostToolUse` on
`TaskUpdate|TodoWrite|ExitPlanMode` and the Claude desktop app's plan tool (`mcp__ccd_turn__update_plan`,
matched as `mcp__.*__update_plan`). From an approved plan file, only lines marked `Lead:` or
`Hypothesis:` are filed. Every hook runs `mem plan hook`, which needs no LLM call and never blocks
an action, except for the single "what came of it?" hold on closing a lead.

## Install

For cloud sessions, add this marketplace and plugin at claude.ai/customize/plugins instead
([hosting.md](../../docs/hosting.md)). On your own machine:

1. Install `mem` from this repo and make sure it's on your `PATH`:
   `cargo install --path crates/memory-cli`
2. Add the marketplace and install the plugin in Claude Code:

```
/plugin marketplace add rabbiveesh/endoxa
/plugin install endoxa@endoxa
```

Having `ExitPlanMode` in a hook matcher makes `/plan` use plan mode instead of the plan sidebar.
