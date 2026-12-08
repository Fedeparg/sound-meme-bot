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

# ---- yt-dlp + a tiny JavaScript runtime, verified and pinned ----
# YouTube makes yt-dlp solve JavaScript challenges, so it needs an external JS
# runtime. Deno (yt-dlp's default) is ~130 MB; QuickJS-NG is a single ~2.5 MB
# static binary that yt-dlp supports, so we use that.
#
# yt-dlp breaks whenever YouTube changes: bump YTDLP_VERSION often (see README).
FROM debian:trixie-slim AS ytdlp
ARG TARGETARCH
ARG YTDLP_VERSION=2026.12.06
ARG QJS_VERSION=v0.18.0
# SHA-256 of the QuickJS-NG binaries (GitHub shows them next to each release asset).
ARG QJS_SHA256_AMD64=85ded23b9fabe8c1644fc40a8d2bbdd71157affcbd807359c618cc717ee24d7d
ARG QJS_SHA256_ARM64=2c005c7171424a598d31c53c8dc4a0ae2e4958eb6fbb37908c885a307c78187c
RUN apt-get update \
    && apt-get install -y --no-install-recommends curl ca-certificates unzip \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /dl
RUN set -eux; \
    case "$TARGETARCH" in \
      amd64) YT=yt-dlp_linux;         QJS=qjs-linux-x86_64;  QJS_SHA="$QJS_SHA256_AMD64" ;; \
      arm64) YT=yt-dlp_linux_aarch64; QJS=qjs-linux-aarch64; QJS_SHA="$QJS_SHA256_ARM64" ;; \
      *) echo "unsupported architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    base="https://github.com/yt-dlp/yt-dlp/releases/download/${YTDLP_VERSION}"; \
    # The "onedir" build (a .zip): yt-dlp already unpacked. The single-file
    # build unpacks its ~90 MB of Python into /tmp on every run, which took
    # ~0.75 s and wrote ~90 MB to the NAS's disk per YouTube import.
    curl -fsSLO "$base/$YT.zip"; \
    curl -fsSLO "$base/SHA2-256SUMS"; \
    # Check the zip against the release's checksum list (only that one line).
    grep " $YT.zip\$" SHA2-256SUMS | sha256sum -c -; \
    curl -fsSL -o qjs "https://github.com/quickjs-ng/quickjs/releases/download/${QJS_VERSION}/$QJS"; \
    echo "$QJS_SHA  qjs" | sha256sum -c -; \
    mkdir -p /out/usr/local/bin /out/etc /out/opt; \
    unzip -q "$YT.zip" -d /out/opt/yt-dlp; \
    # The launcher finds its _internal/ folder through its real path, so a
    # symlink on the PATH works.
    test -x "/out/opt/yt-dlp/$YT"; \
    ln -s "/opt/yt-dlp/$YT" /out/usr/local/bin/yt-dlp; \
    install -m 0755 qjs /out/usr/local/bin/qjs; \
    # yt-dlp reads /etc/yt-dlp.conf: use QuickJS instead of the default (Deno).
    echo "--js-runtimes quickjs" > /out/etc/yt-dlp.conf

# ---- Runtime: distroless = just glibc + CA certs, no shell or package manager ----
FROM gcr.io/distroless/cc-debian13
COPY --from=ffmpeg /ffmpeg /ffprobe /usr/local/bin/
COPY --from=ytdlp /out/ /
COPY --from=build /app/target/release/sound-meme-bot /usr/local/bin/sound-meme-bot
# A fresh named volume copies this ownership, so the non-root user can write it.
COPY --from=build --chown=65532:65532 /out/data /data

# yt-dlp's cache (solved YouTube player scripts) goes on the volume: the user has
# no home directory.
ENV DATA_DIR=/data \
    XDG_CACHE_HOME=/data/.cache \
    RUST_LOG=info
VOLUME /data
# Unprivileged by default; compose.yaml overrides this with Unraid's nobody:users.
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/sound-meme-bot"]
