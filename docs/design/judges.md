# Which model judges what

| Job | Default | Override |
|---|---|---|
| The check on every save (`prejudge.rs`) | `claude:sonnet` | `PREJUDGE_MODEL`, `remember.prejudge_model` |
| Background: consolidate, dream | `claude:haiku` | `JUDGE_MODEL` |
| Background: sweep, first answer | `claude:haiku` | `SWEEP_MODEL`, then `JUDGE_MODEL` |
| Background: sweep, check of each "stale" | `claude:sonnet` | `REFUTE_MODEL`, then the two above |
| `mem ask`, `mem onboard --escalate` | `qwen2.5:7b` | `ASK_MODEL` / `TIER2_MODEL`, then `JUDGE_MODEL` |

`mem ask` and `mem onboard` were not part of the test below, so their defaults did not move.

## The test (2026-12-27)

627 judgments replayed with the production prompts on copies of two live stores, by Haiku 5.5 and
Sonnet 5.6. Opus 5.6 settled the disagreements without knowing which model gave which answer.

**Saves.** 138 memories were accepted by Sonnet in both of its two runs. Haiku rejected 71 of them
as bundles, mostly by splitting evidence out of the body. Opus sided with Sonnet in 70 of the 73
disagreements over one claim or several. Haiku also loosened 10 of 29 `private` audience tags
(Sonnet, run again: 3). A prompt that judges the claim line alone cut the wrong rejections to 19 of
138, but it caught 16 of the 26 real bundles where the current prompt caught 25.

**Background.** Haiku and Sonnet disagreed on 14 of 300 consolidate pairs and 11 of 158 sweep pairs.
Opus called none of those serious. The local judges did worse on the same consolidate pairs:
`ministral-3:14b` marked 15 of 150 as superseded where Sonnet marked 3, and Opus called most of the
extra ones serious, because a wrong `supersedes` hides a live memory. Dream was not measured.

Limits: the newer memories in the sample had already passed a Sonnet check when they were saved,
which favours Sonnet on those. On the older, unchecked ones Haiku still rejected 57 of 80 and Sonnet
20 of 80.

## The sweep's rule (2026-12-28)

The first clean-up of the live store judged 305 pairs and hid 21 memories. Read by hand, 11 were wrong:
the newer memory changed one detail of a longer one that explained how something works. The prompts
asked only whether the older memory had become misleading. They now ask about its main point.

Replayed twice through `claude -p`, Haiku answering and Sonnet checking:

| Pairs | Before | After (two runs) |
|---|---|---|
| The 21: 10 rightly hidden, 11 wrongly | 10 right, 11 wrong | 8 right, 0 wrong, both times |
| 24 from earlier sweeps: 18 rightly, 6 wrongly | 18 right, 6 wrong | 12 right, 0 and 1 wrong |
| 12 the old check had refuted, 60 judged independent | none hidden | none hidden |

A rule that kept a memory if anything in it was still useful hid none at all, the 10 right ones
included. With Haiku checking its own answers there were 2 wrong hides over the two runs instead of 1.

Limits: the 21 and the 24 were seen while the wording was tuned, so they are no blind test. `mem forget
<edge>` brings a memory back, and the pair is never judged again.

**Which of the two is newer.** The first live run under this rule hid 12 memories, 6 of them wrongly, and
all 6 for another reason: `mem promote` dates its copy with the moment of promotion. A June note promoted
in December looked newer than the June note that corrected it, so "still open" hid "fixed". A copy now
counts as old as its original (`Belief::said`). 82 of the 745 pairs judged before had the wrong order;
their verdicts no longer count, and the walk over the store starts again (`SWEEP_RULE`).

**The check reads the notes too.** Both judges saw only each memory's claim. A personal note was hidden
because a newer one named a second criterion: from the two headlines it looked replaced, and the 2,500
characters under it said otherwise. Sonnet now also gets what stands under both claims. Replayed twice on
pairs read by hand, with the same Haiku answers for both rules (right / wrong hides, run 1 and run 2):

| Pairs | Claims only | With notes |
|---|---|---|
| 25 hides of three live runs: 24 rightly, 1 wrongly | 22 / 1, 21 / 0 | 23 / 0, 22 / 0 |
| The 21: 10 rightly, 11 wrongly | 8 / 0, 8 / 0 | 8 / 0, 8 / 0 |
| The 24: 18 rightly, 6 wrongly | 12 / 0, 12 / 1 | 12 / 0, 13 / 0 |

Asked four more times about that note, claims alone hid it 4 times and with its notes it was kept 4 times.
The gain in right hides may be chance, and these pairs are no blind test either.

## Cost

A save costs one prejudge call and about 3.5 background calls. At list prices, through `claude -p`,
that was $0.027 to $0.037 all on Sonnet, $0.007 to $0.011 with this split, and about $0.0024 all on
Haiku.
