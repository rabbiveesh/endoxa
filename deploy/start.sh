#!/bin/sh
# Runs the embedding model and the server in one machine, or with `cleanup` the daily clean-up of a store in
# Postgres (deploy/ship.sh makes the machine for that). Without the model `mem` still answers,
# matching on words, so the model is restarted on its own and never takes the server down.
set -eu
case "${1:-}" in
  cleanup) set -- mem __worker --cleanup ;;
  *) set -- mem serve --host 0.0.0.0 --port 8080 ;;
esac
# A Fly machine's own disk is gone when the machine is.
if [ -n "${FLY_APP_NAME:-}" ] && [ -z "${MEM_DATABASE_URL:-}" ] && ! grep -q ' /data ' /proc/mounts; then
  echo 'no MEM_DATABASE_URL and no volume at /data: memories would be lost' >&2
  exit 1
fi
mkdir -p "$MEMORY_DIR"
# Nothing is running yet, so a worker's lock left by a machine stopped mid-pass is stale. Its pid may
# belong to another process by now, which would hold up background work for hours.
rm -f "$MEMORY_DIR/.worker.lock" "$MEMORY_DIR/.worker-state.lock"
# Embeddings from Cloudflare leave nothing to run here. Without Cloudflare `mem` matches on words too.
case "${EMBED_MODEL:-}" in cloudflare:*) exec "$@" ;; esac
(while true; do ollama serve || true; sleep 2; done) &
(
  for _ in $(seq 60); do
    curl -sf "$OLLAMA_URL/api/embed" -d "{\"model\":\"nomic-embed-text\",\"input\":\"warm\",\"keep_alive\":\"$MEM_EMBED_KEEP_ALIVE\"}" >/dev/null && break
    sleep 1
  done
) &
# A request can be what woke the machine. Once ollama listens, that request waits for the model;
# before that, its recall would fall back to matching on words.
for _ in $(seq 100); do
  curl -sf "$OLLAMA_URL/api/version" >/dev/null && break
  sleep 0.1
done
exec "$@"
