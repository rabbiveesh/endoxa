#!/bin/sh
# Runs the embedding model and the server in one machine. Without the model `mem` still answers,
# matching on words, so the model is restarted on its own and never takes the server down.
set -eu
mkdir -p "$MEMORY_DIR"
(while true; do ollama serve || true; sleep 2; done) &
(
  for _ in $(seq 60); do
    curl -sf "$OLLAMA_URL/api/embed" -d "{\"model\":\"nomic-embed-text\",\"input\":\"warm\",\"keep_alive\":\"$MEM_EMBED_KEEP_ALIVE\"}" >/dev/null && break
    sleep 1
  done
) &
exec mem serve --host 0.0.0.0 --port 8080
