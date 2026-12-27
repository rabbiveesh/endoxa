# Belief aspects: named ways a belief is held

Status: grounded in a judge pass over two live stores (2026-12-16). The write path (aspects in the
belief format, author flags, the prejudge, the audience filter) and soft worlds (`scopes.md`) are
implemented; aspect-keyed surfacing and defeat rules are still proposals.

## Why

endoxa already avoids a confidence float. The asserted number is stored but never trusted (§13B).
What's left is a structural weight that recall uses only as a ≤12% tie-breaker. Truth comes from
the defeat graph. So today a belief has exactly one epistemic signal: current or defeated.

Real memories carry much more than that. "Staging is broken right now", "never force-push the
release branch", "approach X was tried and failed" and "the user prefers terse PR bodies" are
held in very different ways. Recall treats them all the same. The known-debt axis (§3b) was the
first time we named one of these ways. It came out of looking at real beliefs, it's orthogonal to
confidence, and a named category did better than a number. This proposal takes that further.

A second motivation: branch scopes. Today a `repo:<id>@<branch>` belief is invisible off its
branch until it's promoted. The proposal below makes branches a soft signal. A branch belief has
more weight in its own world but stays visible elsewhere, and a branch's supersedes surface
off-branch as a contest instead of being hidden, because a failed spike is still worth seeing.

## The experiment

1,306 content beliefs from two real stores (905 + 401; promoted copies and edge-beliefs excluded).

1. **Open coding.** A judge (Claude Sonnet via `claude -p`, no tools) read every belief in
   batches of 30. For each one it invented 2–6 `dimension: value` facets describing *how* the belief
   is held, with no taxonomy given. That produced 566 distinct dimension names.
2. **Clustering.** The dimensions were grouped by hand into the candidate axes below.
3. **Closed tagging.** A second judge pass tagged every belief on those axes with fixed values
   (1,293 tagged). Belief text never leaves the machine except to the judge; only aggregates are
   recorded here.

The most frequent open-coding dimensions were kind (671), epistemic status (389), scope (374),
durability (251), actionability (243), verification (203), work status (178), environment (150),
time sensitivity (142), provenance (130) and authority (129). The long tail kept coming back to a
few more: known compromise, sensitivity, derivability, negative results, revisit conditions and
completeness.

## What the tags say

| Axis | Distribution |
|---|---|
| kind | finding 33%, decision 13%, rule 12%, status 9%, warning 8%, event 6%, procedure 5%, preference 4%, pointer 3%, plan 3%, open question <1% |
| grounding | told by user 27%, observed 25%, measured 12%, read in code 12%, root-caused 9%, mined 5%, inferred 3%, hypothesis <1% |
| force | descriptive 65%, should 22%, must 10% |
| temporality | durable 53%, snapshot 24%, until-condition 15%, historical 7% |
| generality | repo 57%, cross-project 17%, personal 13%, branch 11% |
| scope fits stored scope | yes 63%, **no 36%** |
| env-specific | 26% |
| negative (failed / ruled out / corrected) | 22% |
| deficiency (live compromise) | 15% |
| sensitive | 11% |
| derivable from code/git/docs | none 54%, partly 37%, fully 7% |
| bundled (2+ separable claims) | **59%** |
| states its rationale | 63% |

Five findings matter for the design:

1. **Branch scope is mostly wrong.** Of 525 branch-scoped beliefs, only 151 (29%) are really about
   that branch. 337 are repo-wide truths and 36 are cross-project. The hard branch wall hides
   mostly-true knowledge, which is the stranding problem from the other direction. 116 of the
   branch beliefs are negative results, exactly the "failed spike worth seeing" case.
2. **Global is leaky too.** 80 globally-scoped beliefs are about one repo. They show up as noise
   everywhere else.
3. **Snapshots go stale silently.** A quarter of beliefs are snapshots, but they're defeated no more
   often than durable ones (6% each). Nothing supersedes "the queue is at 40k jobs", it just quietly
   stops being true. Temporality is the signal recall is missing.
4. **Leads and hypotheses are nearly absent** (<1% each), and "inferred" grounding is 3%. Agents
   store conclusions, not open threads. If we want leads and hypotheses, the write path has to
   invite them; they won't show up on their own.
5. **Most memories are bundles.** 59% pack several separable claims, typically a finding plus the
   decision it led to plus a rule. Aspects are per-claim, so a bundle can't be tagged honestly.

## Proposed aspects

Each aspect is a small closed vocabulary on the belief, stored in frontmatter beside `deficiency`.
None of them is a number, and all are optional (absent means unknown).

| Aspect | Values | What it changes |
|---|---|---|
| `kind` | finding, decision, rule, preference, procedure, warning, pointer, plan, lead, hypothesis, event, status | Intent-keyed recall: "how do I…" pulls procedures, "why…" pulls decisions and negatives, "what should I look into" pulls leads |
| `grounding` | measured, observed, root_caused, read_in_code, inferred, hypothesis, told_by_user, mined | Defeat eligibility (below); replaces `directness` (stated/inferred/reduced) as the input to the structural weight |
| `force` | descriptive, must, should, may | `must` rules surface regardless of query similarity when in scope; `may` never outranks a finding |
| `temporality` | durable, until (with a condition), snapshot (with an as-of time), historical | Snapshots age out of default recall and are shown with their date; `until` reuses the `blocked_on` resurfacing from §3b |
| `generality` | branch, repo, cross_project, personal | Replaces the scope tag as the visibility rule (see worlds below); `personal` never leaks into repo context |
| `context` | free text, such as "staging", "this machine" or "Next 16" | Shown inline; filtered when the active context contradicts it |
| `negative` | true | Kept visible when superseded; surfaced on "why" and "has anyone tried" asks |
| `audience` | public, team, private | Who may see it. Reads run in a security context (`recall.audience`, env `MEM_RECALL_AUDIENCE`, default `private` = everything); anything above it is invisible, along with every edge touching it. **Untagged counts as private**, so nothing leaks when a store is later shared |

`sensitive` from the experiment folds into `audience`: a sensitive belief is a private one. The
audience axis matters most once stores are shared at team level, but it's cheap to record now and
it fails closed, so the 1,300 untagged beliefs stay private by default.

Two of the axes from the experiment are better as hygiene than as stored aspects. `derivable`
(8% fully derivable) is a write-time filter: tell the agent not to store it. `bundled` is a
write-time split: one remember call per claim, which the CLI already asks for.

### Defeat rules keyed on aspects

Names make rules possible that a float can't express:

- A `lead` or `hypothesis` can never defeat a `finding` or `decision`. It can only `attack` it,
  which shows up as contested.
- `told_by_user` beats agent grounding on the same claim unless the agent's belief is `measured`
  or `root_caused` and newer. In that case it's contested, not silently flipped.
- A `snapshot` is defeated by any newer snapshot on the same subject without a judge call.

### Soft worlds

Implemented, with scope generalized into typed tags (product, machine, toolchain, repo, branch):
see `scopes.md`. Branch beliefs now show elsewhere in the repo at reduced weight, and a branch's
supersedes show off-branch as contests. Promotion still runs on merge, and is what turns a contest
into a canon supersede. The original proposal follows.

Before this, a world was a hard filter, and the experiment says the filter is wrong 64% of the time for
branches. The proposal:

- **Visibility comes from `generality`, not from where the belief was written.** A belief written on
  `feat/x` with `generality: repo` is visible on master straight away. `generality: branch` stays
  attached to its branch.
- **Weight comes from the world.** In its own branch a belief gets full weight. Elsewhere it's
  discounted by the branch's merge status: merged = none, open = small, closed without merging =
  larger, plus a marker. The merge detection shipped in PR #12 becomes this signal instead of a
  promotion gate.
- **Defeats stay local, contests travel.** A supersede authored on a branch defeats only on that
  branch. Elsewhere the canon belief stays current and is shown as "contested on feat/x", with the
  branch's belief beside it. A failed spike's lesson is visible without overruling master.
- **Demotion is explicit.** `mem forget` (a `retracts` edge) is how you take something out.
  Promotion stops being a required step.

## Write path (implemented)

Agents are bad at using memory: left alone they dump several claims per call and say nothing about
how they hold them. Belief files are append-only, so the cheapest place to fix that is before the
belief exists.

- **Aspects in the belief format.** An `aspects:` frontmatter block (`memory_core::Aspects`), closed
  vocabularies validated on write, unknown values ignored on read so old binaries never drop a
  belief.
- **Author flags.** `mem remember … --kind --grounding --force --temporality --generality
  --audience --context --until --as-of --negative`. `--until` implies `temporality: until`,
  `--as-of` implies `snapshot`. Bad values are usage errors (exit 2), nothing written.
- **Session defaults.** `MEM_ASPECTS="context=staging,audience=team"` applies to every write until
  unset, so an agent can declare its working context once. Flags win.
- **The prejudge** (`src/prejudge.rs`). Every `remember` asks a judge (`remember.prejudge_model`,
  default `claude:sonnet`; `PREJUDGE_MODEL` overrides) two things:
  - **Is this one claim?** If not, the write is rejected (exit 3) and the split is printed as ready
    to run `mem remember` lines. A fact with its cause, consequence or condition counts as one
    claim; evidence and rationale go in `--body`. When unsure, it's single.
  - **How is it held?** The judge fills every aspect the author left out. Author values always win;
    `tagged_by` records `author`, `judge:<model>` or `author+judge:<model>`. A snapshot with no
    date gets today's.

  An unreachable judge never blocks a write: the belief is stored with a note.
  `MEM_REMEMBER_PREJUDGE=false` turns it off.
- **Onboarding** writes `grounding: mined, generality: repo, audience: team`.
- **Recall and expand** show aspect tags. Recall shows only the ones that change how to read a hit
  (non-finding kinds, shaky grounding, must/should, time bounds, context, ruled out, non-team
  audience); expand shows all of them.

Measured on the prejudge: Sonnet and Haiku both take about 5 s per write through `claude -p`, but
Haiku over-split a fact-with-consequence and mis-tagged context and negatives, so Sonnet is the
default (measured again on 2026-12-27 with Haiku 5.5, same answer: [judges.md](judges.md)). Replaying 12 real memories (6 the experiment had flagged as bundles, 6 not), Sonnet
accepted all 6 singles and rejected 3 of the 6 flagged bundles. It errs toward accepting, which is
the right direction for a gate.

- **Leads from plans** (`src/plan.rs`, the Claude Code plugin in `plugins/endoxa`). Finding 4 says
  leads won't show up unless the write path invites them, and in practice they live only in the
  agent's plan, so a dead end vanishes when the item is ticked off. The plugin's hooks file each
  investigative plan item (marked `Lead:` / `Hypothesis:`, or worded like "check whether…") as a
  `lead` / `hypothesis` belief with `temporality: until investigated`, once per item. Closing one is
  held once to ask for the outcome, and `mem plan resolve <lead> --dead-end "why" | --confirmed
  "finding" | --dropped "why"` writes it as a belief that supersedes the lead (dead ends and drops
  are `negative`). Plain steps stay in `.plan-state.json` and never reach the log. Open leads are
  shown to the next session in the same scope.

Still to do on the write path: back-fill aspects for the existing untagged beliefs. Files are
immutable, so this belongs in a derived sidecar (`.aspects.json`, regenerable like the embedding
cache) written by the worker, with frontmatter aspects always winning.

## Open questions

- **Does tagging improve recall?** The next step is the same recall A/B harness as V1, run with and
  without aspect-keyed surfacing, on the same queries.
- **Judge agreement.** Re-tag a sample with a second model and measure agreement per axis; drop or
  merge any axis below a usable kappa.
- **Migration.** Back-fill `generality` for existing branch beliefs before visibility changes, or
  the 337 repo-wide branch beliefs flood in untagged.
- **More axes.** The judge's free-text `other` field (1,118 non-empty) mostly restated existing
  axes, but a few repeated: corrections of an earlier belief, workarounds tied to a device or
  upstream bug, and near-duplicates. Corrections may deserve to be an edge rather than an aspect.
