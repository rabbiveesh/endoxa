# Nudge hooks

Status: provisional. Each hook is built on its own branch over `claude/hooks-core`, to be calibrated
one at a time against real session transcripts before it is turned on by default.

The endoxa plugin (`plugins/endoxa`) wires Claude Code's hook events to a single command,
`mem hook`, which reads one event on stdin and may answer with context for Claude. The rules:

- **Mechanical triggers.** Events, exit codes, a status change, fixed phrases. There is no LLM call
  on the hook path, and a hook never fails the agent's action.
- **Nudge, don't write.** Plan leads are the only automatic write (`plan.rs`). Everything else asks
  Claude to `mem remember`, and the prejudge still gates the write.
- **A noise budget.** Each signal fires at most once per session, the session has a total cap
  (`hooks.cap`, default 3), and a belief is shown at most once per session.
- **Calibrate before default-on.** Signals get tuned on transcripts that stay on the laptop. Only
  per-signal counts reach the repo.

| Module | Events | Switch (`[hooks]` / `MEM_HOOKS_*`) | Default |
|---|---|---|---|
| `plan.rs` | SessionStart, TaskCreated, TaskCompleted, PostToolUse (Task tools, TodoWrite, ExitPlanMode) | always on | on |
| `hooks/failure.rs` | PostToolUseFailure, PermissionDenied | `failures` | on |
| `hooks/stop.rs` | Stop | `stop` | off until calibrated |
| `hooks/cwd.rs` | CwdChanged | `cwd` | on |
| `hooks/end.rs` | SessionEnd, plus a line on later `mem` commands | `end` | on |
| `hooks/recall.rs` | UserPromptSubmit | `recall` | off (opt-in experiment) |

The shared session record lives in `.hook-state.json` in the store. It's derived and disposable,
and sessions are pruned after 30 days. It holds each session's repos and branch, failures and
whether a later run of the same command passed, auto-mode denials, Bash call and `mem` write
counts, nudges spent, and beliefs already shown. It also counts repo pairs seen in the same session.

Decided against for now: rules before risky commands (PreToolUse), and re-injecting context after
compaction.

## Per-prompt recall (`hooks/recall.rs`), opt-in experiment

Off unless `hooks.recall = true` (or `MEM_HOOKS_RECALL=true`). On UserPromptSubmit it recalls over
the typed prompt and attaches up to 3 beliefs that clear the bar, each once per session. The bar is
cosine 0.70 (calibrated on 613 real prompts: 8 in 9 relevant above it, mostly noise below 0.65),
or 3+ shared content words when ollama is slow; rules get 0.04 off. It skips prompts that start
with `<` (task notifications, subagent reports, cross-session messages), slash commands, and
prompts under three words, and "[Request interrupted…]" lines, and pasted blocks are cut from the
query. Each lookup is logged on the `hook` analytics line as ids and scores only, never prompt text.
## A/B and logging

Every hook call that does something writes a `hook` line to the local event log (`.events.jsonl`,
see the analytics section of `CLAUDE.md`). The line holds the event name, the features that
`fired`, whether they were `held`, the context size and the session's arm. SessionStart is always
logged, since it is the denominator.

SessionStart appends `export MEM_SESSION=<id>` to `CLAUDE_ENV_FILE`. From then on, every `mem`
call in that session logs under the same session id and arm.

To run the A/B, set `[analytics] experiment = "hooks"` (or `MEM_ANALYTICS_EXPERIMENT=hooks`). Each
session is hashed into arm `on` or `off`:
- In the `off` arm every feature still runs, so state and budgets match across arms, but what it
  would have said is held back and logged as `held`. That gives the counterfactual for free.
- Plan leads and the plan conventions run in both arms, because they are a write, not a nudge.

Compare the arms with `mem stats --by arm`. Look at re-query, zero-hit, rated precision and
verdicts, drill-downs, and how often a remember follows a nudge.
