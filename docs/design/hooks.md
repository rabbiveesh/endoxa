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
cosine 0.6, or 0.5 word overlap when ollama is slow; rules get 0.04 off. It skips prompts that start
with `<` (task notifications, subagent reports, cross-session messages), slash commands, and
prompts under three words, and pasted blocks are cut from the query. Each attachment is logged to
`.hook-metrics.jsonl` as ids and scores only, never prompt text, for comparing sessions with and
without it.
