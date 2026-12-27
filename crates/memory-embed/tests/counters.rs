//! Alone in its process: the counters are process-global, and other tests' calls would show in the deltas.

use memory_embed::{chat_json, counters, Embedder, LlmCounters, PATIENT};

#[test]
fn counters_track_attempts_and_skip_empty_batches() {
    // A port nothing listens on: fails fast, no network needed, and still counts as an attempt.
    std::env::set_var("OLLAMA_URL", "http://127.0.0.1:9");
    std::env::remove_var("EMBED_MODEL");
    let emb = Embedder::from_env();
    let before = counters();
    assert!(emb.docs::<&str>(&[], PATIENT).unwrap().is_empty());
    assert_eq!(counters().delta(&before), LlmCounters::default(), "empty batch touches no backend — not counted");
    let _ = chat_json("http://127.0.0.1:9", "x", "s", "u");
    assert_eq!(emb.docs(&["a", "b"], PATIENT).unwrap_err().kind(), "down");
    let d = counters().delta(&before);
    assert_eq!(d.chat_calls, 1, "failed chat still counts as an attempt");
    assert_eq!(d.chat_errors, 1);
    assert_eq!(d.embed_calls, 1);
    assert_eq!(d.embed_errors, 1);
    assert_eq!(d.embed_texts, 2, "texts counted per input, not per call");
}
