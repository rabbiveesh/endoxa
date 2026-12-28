# The hosted store: `mem serve` with its embedding model beside it (idle when EMBED_MODEL is Cloudflare's). See docs/hosting.md.

FROM node:22-bookworm-slim AS ui
WORKDIR /ui
COPY crates/endoxa-ui/ui/package.json crates/endoxa-ui/ui/package-lock.json crates/endoxa-ui/ui/.npmrc ./
RUN npm ci
COPY crates/endoxa-ui/ui ./
RUN npm run build

FROM rust:1-bookworm AS mem
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
COPY --from=ui /ui/dist crates/endoxa-ui/ui/dist
# Postgres is only used when MEM_DATABASE_URL is set; without it beliefs are files in MEMORY_DIR.
RUN cargo build --release --locked -p memory-cli --bin mem --features postgres

# The embedding model is baked in: a machine that starts can answer without a download.
FROM ollama/ollama:0.40.26 AS ollama
RUN (ollama serve & for i in $(seq 30); do ollama list >/dev/null 2>&1 && break; sleep 1; done; ollama pull nomic-embed-text)
# CPU only: the GPU runtimes are most of the image.
RUN cd /usr/lib/ollama && rm -rf cuda* vulkan* mlx* rocm* jetpack*

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl && rm -rf /var/lib/apt/lists/*
COPY --from=ollama /usr/bin/ollama /usr/bin/ollama
COPY --from=ollama /usr/lib/ollama /usr/lib/ollama
COPY --from=ollama /root/.ollama/models /models
COPY --from=mem /src/target/release/mem /usr/local/bin/mem
COPY deploy/start.sh /usr/local/bin/start
# MALLOC_ARENA_MAX: each request has its own thread, and glibc would keep freed memory for each.
# MEM_CHAT_SECS: a save waits for its judge, and Claude's client hangs up after 60 s.
# The model stays loaded (-1m = no limit), so no recall waits for it to load.
ENV MEMORY_DIR=/data/beliefs \
    OLLAMA_MODELS=/models \
    OLLAMA_HOST=127.0.0.1:11434 \
    OLLAMA_URL=http://127.0.0.1:11434 \
    MEM_EMBED_KEEP_ALIVE=-1m \
    MEM_AUTHOR=owner \
    MALLOC_ARENA_MAX=2 \
    MEM_CHAT_SECS=20
EXPOSE 8080
CMD ["sh", "/usr/local/bin/start"]
