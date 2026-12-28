# Embedding model test, 2026-12-27

Cloudflare Workers AI's EmbeddingGemma 2 and Qwen3 Embedding 0.6B against nomic-embed-text in ollama.

273 current claims from the public corpora, each searched within its own corpus. 132 hand-written
questions: 98 with a known answer, 34 with none. The same author wrote the questions and picked the
answers, after reading the claims. No claims from a real store. Ranking is cosine + keyword share x BM25,
as in `rank()`; the floor judges the best plain cosine.

| | nomic today | nomic retuned | EmbeddingGemma 2 | Qwen3 0.6B |
|---|---|---|---|---|
| keyword share / floor | 0.15 / 0.62 | 0.05 / 0.635 | 0.05 / 0.72 | 0.05 / 0.42 |
| right answer first | 81% | 84% | 86% | 88% |
| right answers in the top 8 | 96% | 97% | 96% | 98% |
| right answer first, share kept at 0.15 | 81% | 81% | 80% | 86% |
| answerable questions let through | 92% | 91% | 96% | 95% |
| unanswerable questions stopped | 88% | 97% | 100% | 91% |

Settings are tuned on the same questions they are scored on. Tuned on eight corpora and scored on the
ninth: right answer first 84% / 86% / 86%, let through 89% / 96% / 96%, stopped 97% / 100% / 88%
(nomic / Gemma / Qwen). The gaps in ranking between the retuned models are within noise.

Speed, one question at a time through Cloudflare's MCP tool: Qwen median about 0.33 s and never over
0.6 s in 177 calls. 20 at once: median 0.8 s, longest 1.6 s. Gemma was often as fast, but 53 of 132 calls took
over 1 s in the first run and 5 of 45 in a re-test, up to 2.8 s.

These questions hold few of the comma lists of names that the 0.15 share was set for, so don't lower
it on this evidence alone.

Two memories next to each other (`pairs.py`, all 7,080 pairs within a corpus) set the near-duplicate
thresholds: Qwen's is the cosine that as many pairs reach as reach nomic's.

| | nomic | pairs over it | Qwen3 |
|---|---|---|---|
| near (sweep candidates, `relates-to`) | 0.80 | 221 | 0.68 |
| same | 0.88 | 29 | 0.83 |
| fold two linked memories into one row | 0.94 | 3 | 0.92 |

The hooks' bars were set the same way on the questions: at nomic's 0.70 with a margin of 0.05, 48 of 132 were
shown a memory and 45 of those were right; at Qwen's 0.56 with 0.10 it is 44 and 42. These are sample memories
and made-up questions, so check all of it against rated recalls once Qwen is in use.

**The floor on a real store, 2026-12-28.** 59 questions, most of one or two words, put to a store of 1,462
memories: 25 with a relevant memory near the top (judged from titles by one reader), 21 about things it doesn't
hold, 13 unclear and left out.

| | kept, of 25 | let in, of 21 |
|---|---|---|
| nomic, floor 0.62 | 23 | 4 |
| Qwen3, 0.42 (from the sample questions) | 20 | 1 |
| Qwen3, 0.40 (now) | 22 | 4 |
| Qwen3, 0.38 | 24 | 7 |

Short questions sit further from a sentence than full ones: "release process" reached 0.38, "how do we release a
new version" 0.73 on the same subject. So under the floor, a memory that holds every word asked for is kept too. That
should bring back "physics" (0.26). "release process" stays a miss: those memories say "release" and never
"process". The floor was picked on the questions it is scored on.

`build.py` writes `calls/`, the code run in the tool; `scores/` holds what came back, `nomic.py` the
local run.
