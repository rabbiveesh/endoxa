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
| `plan.rs` | SessionStart, TaskCreated, TaskCompleted, PostToolUse (Task tools, TodoWrite, ExitPlanMode, the desktop app's `update_plan`) | always on | on |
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

## Failure recall (`hooks/failure.rs`)

- **PostToolUseFailure.** The query is the command's key (e.g. `cargo test`) plus the first
  meaningful error line, scrubbed of paths, numbers and words every error shares. Up to two beliefs
  that clear the bar come back as context: cosine 0.62, or 0.5 word overlap when ollama doesn't
  answer within 2 s. Warnings, rules and procedures clear a bar 0.04 lower.
- **PermissionDenied.** Same recall, keyed on what was touched and the classifier's reason. A miss
  spends one nudge asking Claude to remember the workaround it finds.
- Every belief is shown at most once per session, and interrupts are ignored. Calibrate the bars
  and the noise-word list on real failures.

## End-of-turn nudge (`hooks/stop.rs`)

Off by default (`hooks.stop`). At most one nudge per Stop, each signal once per session, all of
them under the session cap. It returns `additionalContext`, never a block, and stays silent while
`stop_hook_active`. The signals are tried in this order:

1. `lead-hanging`: a lead's completion was held for its outcome and never resolved.
2. `fail-pass`: a command failed, the same command (by key) later passed, and nothing was
   remembered after the pass.
3. `denial-workaround`: auto mode blocked something, work carried on, and nothing was remembered.
4. `discovery`: the turn's last message contains a finding phrase ("turns out", "root cause", "the
   issue was", …), and nothing was remembered during the turn.

**Calibration:** `mem hook replay ~/.claude/projects/<project>/*.jsonl [--cap N] [--quiet]` rebuilds
Bash results and turn ends from transcripts and prints where each signal would have fired, with the
turn's closing line. Then it prints per-signal counts. The session record goes to a scratch file,
so the store is untouched and transcripts never leave the machine.

## Crossing repos (`hooks/cwd.rs`)

A `cd` from one repo into another means they're connected. CwdChanged suggests a product, and
never joins one itself:

- **One repo is in a product:** suggest joining it.
- **Neither is:** suggest a name from their common prefix (`Swimply_Admin` + `Swimply_App` →
  `swimply`) and the two join commands.
- **They already share a product:** say nothing.

It fires once per pair per session, outside the nudge cap. Repo pairs are counted across sessions,
and `mem scope` lists repos often worked on together that don't share a product.

## Session end (`hooks/end.rs`)

SessionEnd has about 1.5 s and can't talk to Claude, so it hands a `__BranchStatus` event to a
detached `mem hook` and returns. That job writes `.branch-status.json` per `repo@branch`, derived
and never part of the log:

- **Loose ends (mechanical):** leads still open on the branch, leads closed without an outcome,
  failures that never passed, and commits made during the session with nothing remembered.
- **Summary (judge, optional):** what the branch was trying and what's done, from commit subjects,
  the session's beliefs and the open leads. It uses `BRANCH_STATUS_MODEL`, defaulting to the
  prejudge model; `off` skips it.

`recall`, `plan` and `scope` print one `⚐ loose ends` line per new status, and the next session
start on that branch includes the list.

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

## Calibration (2026-12-16)

The hooks were tuned in four rounds with `mem hook replay` and piped hook events, against 80 real
sessions: 40 from each of two machines. The store snapshots were taken after those sessions, so
recall scores lean optimistic. Transcripts and stores stayed on the owner's laptop. Only counts
are recorded here.

| hook | round 1 | round 4 |
|---|---|---|
| per-prompt recall (bar 0.70) | shown on ~45% of prompts, ~30–35% relevant | shown on 4–5%, ~72–86% relevant |
| failure recall (bar 0.72) | surfaced on ~43% of failures, ~10–22% relevant | 18 surfaced on 659 events, ~12 relevant |
| discovery nudge | ~36% useful | ~35–50% useful |
| denial-workaround nudge | could not be replayed | ~30–45% useful |
| fail-pass nudge | ~9% useful | ~20–30% useful → off by default (`hooks.failpass`) |

What moved the numbers:
- With nomic, unrelated text scores 0.60–0.70. Hence the bars, the 3-content-word minimum, and the
  0.05 margin over the next five hits, which cut "hub" beliefs that matched everything.
- Benign failures are not failures: nothing-found exits, harness errors, rejections and classifier
  refusals.
- Command keys are taken from the real work segment. Heredocs and quoted strings are blanked,
  keywords and read-only tools skipped, interpreters keyed by script, network tools by host.
- Hedges are checked per sentence, and discovery is tried first.
- `keep_alive` on embeds, plus a warm-up at SessionStart. A cold model load cancelled by the 2 s
  deadline never finished, and lookups stayed lexical.
- Lookups log `mode` as semantic, lexical or skipped, so the fallback rate is honest.
