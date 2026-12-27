async () => {
  const D = [
"All randomness in domain functions is seeded. Domain functions take `&mut impl Rng`; tests use `SmallRng::seed_from_u64(42)`. There is no global RNG state.",
"Band progression uses a weighted probability distribution (ADR-001), not hard levels. `math_band` is a center of a bell-curve spread, not a wall.",
"The WASM binary is named robot-buddy-game.wasm.",
"In the JS prototype, ElevenLabs audio blob URLs were only revoked in `onended`, not when audio was interrupted by rapid dialogue advancement, causing a memory leak over long sessions.",
"VERDICT: FALSE. The guard is `if entries.len() < 2 { return false; }`, so it proceeds with as few as 2 entries: prev1=entries[1], prev2=entries[0]. Two prior corrects is enough to return true; the minimum is 2, not 3.",
"CI runs on GitHub Actions: `cargo test`, WASM build, and deploy to GitHub Pages. No Node, no npm in CI.",
"CRA stage (Concrete/Representational/Abstract) is tracked independently per `Operation`, so a child can be Abstract for addition but still Concrete for division.",
"CRA stage advances after 3 consecutive no-hint, no-told-me correct answers at the same CRA stage for the same operation.",
"The game entry point is `robot-buddy-game/src/main.rs`, a thin macroquad shim that captures `FrameInput`, calls `Game::step`, then `Game::render`, and awaits `next_frame`.",
"Player followers (Sparky, companion NPC) have `phase_through_entities: true`, letting them retrace the player's path through wandering NPCs without getting wedged. Walls still block them.",
"A `FrustrationDetected { level: \"high\" }` event handled by `learner_reducer` drops `math_band` by 1, sets `wrongs_before_teach` to 1, reduces pace by 0.2, and tightens `spread_width`.",
"Three or more consecutive wrong answers triggers `FrustrationLevel::High` with a `drop_band` recommendation, regardless of overall accuracy.",
"The vanilla-JS prototype is likely still deployed at rabbiveesh.github.io/robot-game even after the macroquad migration, since the CI workflow deploys from `main` and the migration is on a separate branch.",
"The `migrate_legacy` method for saves might not handle all old field shapes — the `math_band` migration only runs if the saved band differs from 1, which would silently fail to upgrade a player who legitimately has math_band=1.",
"When a child is promoted to a larger KenKen grid size, `logic_confidence` resets to 0.5 to keep difficulty fair at the new level.",
"The workspace pins `miniquad` to a specific git commit (350cb91b6f13) that includes a macOS focus bug fix not yet in any tagged release, bypassing crates.io.",
"The `resolve_moves` function gives priority to the first intent when two entities target the same tile. The caller should pass intents in (Player, Sparky, NPCs) order so the player has frame-priority.",
"The child never sees labels like 'Easy', 'Band 3', or skill levels. The adaptive system is invisible to children; only the parent dashboard exposes it.",
"Children never see a countdown timer on math challenges. Response time is measured silently for the adaptive system but never displayed.",
"The correct `OperationStats` serialization shape is `{ coarse: { add: {...}, ... }, fine: { add_single: {...}, ... } }` — a nested struct, not a flat map.",
"Phonics challenges existed from day 1 of the project but were removed entirely on 2026-03-26 because text was deemed the wrong medium for that skill.",
"From 2026-04-26 onward, the project is pure Rust: domain crate + macroquad game crate, single WASM binary, no JS, no adapter, no JSON boundary at runtime.",
"Band promotion requires at least 4 attempts at the center band in the rolling window, not just hitting the accuracy threshold.",
"When a push succeeds, the pushee's `Granted` resolution is appended to `resolutions` BEFORE the pusher's `Granted`. The pushee's own `Stay` intent later collapses to `Stayed`.",
"A pushable NPC that is mid-step (moving_to is Some) cannot be pushed even when pressure threshold is met. The pusher is blocked until the pushee settles.",
"Band promotion is accuracy-only; streak is a display counter with zero mechanical effect on promotion or demotion",
"Difficulty is a weighted probability distribution centered on mathBand, not a hard level — the center is a magnet, not a wall",
"The domain crate is and will remain browser-agnostic: pure reducers, no IO, no macroquad, no extern C",
"Dot-counting visuals on 2-wrong trigger are sufficient to teach addition/subtraction at any band",
"The disable of the hint system was itself wrong — the correct response was a proper CRA- aware re-implementation, not removal",
"LocalStorageBackend and InMemoryBackend share no automated cross-implementation contract test, relying on behavioral simplicity instead",
"Hand-picked seeds break silently if any rng.gen() call is re-ordered before the tested path, hanging tests in wait_until",
"Hand-picked integer seeds give story tests deterministic, readable, and fast determinism without extra infrastructure",
"The JS prototype had a race condition on secret area entry: `GAME.state` was only set to `DIALOGUE` inside a 300ms `setTimeout`, leaving a window where the player could move and exit the map before the speech box appeared.",
"The adaptive learning system is architecturally invisible to the child: assessment happens through gameplay, difficulty adjusts silently, and nothing in the UI exposes bands, CRA stages, or frustration levels to the player.",
"All game domain state is immutable and event-sourced: every change produces a new state value rather than mutating the old one. This is enforced by Rust ownership, not discipline.",
"VERDICT: FALSE. resolve_moves returns 3 resolutions — the test pushable_grants_pushee_and_pusher_when_destination_is_free asserts len==3. The pushed_this_frame check does NOT skip appending: it pushes MoveResolution::Stayed for the pushee's own intent and then continues, so a third entry r[2]=Stayed{Npc(1)} always appears.",
"The `RollingWindow` is fixed at `max_size = 20` entries for a new `LearnerProfile`.",
"Save persistence is abstracted behind a `SaveBackend` trait with two implementations: `LocalStorageBackend` (browser localStorage in WASM, /tmp files in native) and `InMemoryBackend` for tests.",
"Save data is stored in browser localStorage under the key `robotBuddySaves`.",
"The `streak` field in `LearnerProfile` is display-only — it has zero mechanical effect on band promotion or demotion.",
"The test suite has 62 domain unit tests and 7 game integration tests, running as plain `cargo test` with no window or browser.",
"The game has exactly 3 save slots, typed as `[Option<SaveData>; 3]`.",
"Voice answer submission must go through the adapter reducer (`_submitVoiceAnswer`), not `recordResult` directly, so the adaptive system sees voice attempts as enriched events.",
"The Cargo workspace has exactly two members: `robot-buddy-domain` (pure Rust library) and `robot-buddy-game` (macroquad binary).",
"Wrong answers produce natural in-game consequences (Sparky's battery drains, door doesn't open) — never a red X or the word 'WRONG!'."
];
  const Q = [
"when does difficulty go up",
"do winning streaks matter",
"child gets three answers wrong in a row",
"how do we show a mistake without discouraging",
"is there a countdown on problems",
"what the kid can see about their level",
"number of saved games",
"robotBuddySaves localStorage",
"why were reading and letter sounds exercises dropped",
"two characters moving to the same square",
"pushing someone who is still walking",
"companions getting stuck behind other characters",
"repeatable random numbers in tests",
"miniquad git pin macOS",
"memory leak from audio playback",
"is javascript still used",
"multiplayer networking",
"in-app purchases",
"screen reader accessibility",
"translation into other languages",
"terraform state locking"
];
  let h = 2166136261;
  for (const c of D.join("\n") + "\n" + Q.join("\n")) { h = Math.imul(h ^ c.codePointAt(0), 16777619) >>> 0; }
  if (h !== 2100811972) return { corpus: "robot-game", error: "text differs from the file", hash: h };
  const run = async (model, body) => {
    const r = await cloudflare.request({ method: "POST", path: `/accounts/${accountId}/ai/run/${model}`, body });
    return (r.result ?? r).data.map((x) => x.embedding ?? x);
  };
  const timed = async (f) => { const t = Date.now(); const v = await f(); return [v, Date.now() - t]; };
  const enc = (qs, ds) => qs.map((q) => ds.map((d) => {
    const s = Math.round(1000 * q.reduce((a, x, i) => a + x * d[i], 0) / Math.hypot(...q) / Math.hypot(...d));
    return Math.max(0, Math.min(1295, s)).toString(36).padStart(2, "0");
  }).join(""));
  const G = "@cf/google/embeddinggemma-2", W = "@cf/qwen/qwen3-embedding-0.6b";
  const [gd, gdMs] = await timed(() => run(G, { input: D.map((t) => "title: none | text: " + t) }));
  const [wd, wdMs] = await timed(() => run(W, { documents: D }));
  const gq = [], wq = [], gMs = [], wMs = [];
  for (const q of Q) {
    const [g, a] = await timed(() => run(G, { input: ["task: search result | query: " + q] }));
    const [w, b] = await timed(() => run(W, { queries: [q] }));
    gq.push(g[0]); wq.push(w[0]); gMs.push(a); wMs.push(b);
  }
  return { corpus: "robot-game", gemma: enc(gq, gd), qwen: enc(wq, wd), ms: { gemmaDocs: gdMs, qwenDocs: wdMs, gemma: gMs, qwen: wMs } };
}
