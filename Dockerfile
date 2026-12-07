# syntax=docker/dockerfile:1

# ---- Build stage: compile the Rust binary ----
FROM rust:1-slim-trixie AS build
WORKDIR /app

# Build dependencies first with a dummy main.rs. This layer only changes when
# Cargo.toml/Cargo.lock change, so code-only rebuilds skip compiling all crates.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo "fn main() {}" > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src

COPY migrations migrations
COPY src src
# touch: make sure cargo sees the real main.rs as newer than the dummy build.
RUN touch src/main.rs && cargo build --release --locked
# Distroless has no shell to mkdir/chown at runtime, so prepare /data here.
RUN mkdir -p /out/data

# ---- ffmpeg: prebuilt static binaries, no compiling, no extra libraries ----
FROM mwader/static-ffmpeg:8.0 AS ffmpeg

# ---- Runtime: distroless = just glibc + CA certs, no shell or package manager ----
FROM gcr.io/distroless/cc-debian13
COPY --from=ffmpeg /ffmpeg /ffprobe /usr/local/bin/
COPY --from=build /app/target/release/sound-meme-bot /usr/local/bin/sound-meme-bot
# A fresh named volume copies this ownership, so the non-root user can write it.
COPY --from=build --chown=65532:65532 /out/data /data

ENV DATA_DIR=/data \
    RUST_LOG=info
VOLUME /data
# Unprivileged by default; compose.yaml overrides this with Unraid's nobody:users.
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/sound-meme-bot"]
