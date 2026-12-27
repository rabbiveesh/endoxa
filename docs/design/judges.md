# Which model judges what

| Job | Default | Override |
|---|---|---|
| The check on every save (`prejudge.rs`) | `claude:sonnet` | `PREJUDGE_MODEL`, `remember.prejudge_model` |
| Background: consolidate, dream | `claude:haiku` | `JUDGE_MODEL` |
| Background: sweep | `claude:haiku` | `SWEEP_MODEL`, then `JUDGE_MODEL` |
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

## Cost

A save costs one prejudge call and about 3.5 background calls. At list prices, through `claude -p`,
that was $0.027 to $0.037 all on Sonnet, $0.007 to $0.011 with this split, and about $0.0024 all on
Haiku.
