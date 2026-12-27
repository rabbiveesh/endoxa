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
0.6 s in 177 calls. Gemma was often as fast, but 5 of 45 calls took over 1 s in a re-test, up to 2.8 s.

These questions hold few of the comma lists of names that the 0.15 share was set for, so don't lower
it on this evidence alone.

`build.py` writes `calls/`, the code run in the tool; `scores/` holds what came back, `nomic.py` the
local run.
