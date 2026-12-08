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

# ---- ffmpeg: a minimal static build with only what the bot and yt-dlp use ----
# A full static ffmpeg (100+ MB per binary, hundreds of codecs) spends 30-45 MB
# of memory per run just starting up: patching 160k pointers and running every
# bundled library's init code. This build has only the formats people send,
# Opus, and HTTPS for yt-dlp: ~4.5 MB per binary and 3-12 MB per run. It is
# compiled from checksum-pinned sources; Docker's layer cache keeps it until
# a version or a flag below changes. See docs/DEVELOPMENT.md.
FROM alpine:3.22 AS ffmpeg-build
ARG FFMPEG_VERSION=8.0
ARG FFMPEG_SHA256=b2751fccb6cc4c77708113cd78b561059b6fa904b24162fa0be2d60273d27b8e
ARG OPUS_VERSION=1.5.2
ARG OPUS_SHA256=65c1d2f78b9f2fb20082c38cbe47c951ad5839345876e46941612ee87f9a7ce1
RUN apk add --no-cache build-base curl xz pkgconf nasm mbedtls-dev mbedtls-static
WORKDIR /src
# libopus, static
RUN set -eu; \
    curl -fsSL -o opus.tgz "https://downloads.xiph.org/releases/opus/opus-${OPUS_VERSION}.tar.gz"; \
    echo "${OPUS_SHA256}  opus.tgz" | sha256sum -c -; \
    tar xf opus.tgz; cd "opus-${OPUS_VERSION}"; \
    ./configure --prefix=/deps --disable-shared --enable-static --disable-doc --disable-extra-programs; \
    make -j"$(nproc)"; make install
RUN set -eu; \
    curl -fsSL -o ffmpeg.txz "https://ffmpeg.org/releases/ffmpeg-${FFMPEG_VERSION}.tar.xz"; \
    echo "${FFMPEG_SHA256}  ffmpeg.txz" | sha256sum -c -; \
    tar xf ffmpeg.txz; cd "ffmpeg-${FFMPEG_VERSION}"; \
    PKG_CONFIG_PATH=/deps/lib/pkgconfig ./configure \
      --pkg-config-flags=--static --extra-ldflags=-static \
      --enable-static --disable-shared --disable-everything --disable-autodetect \
      --disable-doc --disable-debug --disable-ffplay --disable-avdevice --disable-swscale \
      --enable-ffmpeg --enable-ffprobe --enable-pthreads \
      # HTTPS, for yt-dlp (which runs ffmpeg on YouTube's URLs to cut sections).
      --enable-network --enable-mbedtls --enable-version3 \
      --enable-protocol=file,pipe,http,https,tcp,tls,crypto,data \
      --enable-libopus \
      --enable-demuxer=ogg,mov,matroska,wav,mp3,flac,aac,amr,amrnb,amrwb,aiff,caf,w64,hls \
      --enable-muxer=matroska,matroska_audio,webm,ogg,ipod,mp4,mov,pcm_f32le \
      --enable-decoder=opus,vorbis,aac,mp3float,mp3,flac,alac,amrnb,amrwb,pcm_s16le,pcm_s24le,pcm_s32le,pcm_f32le,pcm_u8,pcm_alaw,pcm_mulaw,pcm_s16be,pcm_s24be,pcm_f64le \
      --enable-encoder=flac,libopus,aac,pcm_f32le \
      --enable-parser=aac,aac_latm,mpegaudio,flac,opus,vorbis,amr \
      --enable-bsf=aac_adtstoasc,extract_extradata,opus_metadata \
      --enable-filter=aresample,aformat,anull,abuffer,abuffersink,atrim \
      || { tail -30 ffbuild/config.log; exit 1; }; \
    make -j"$(nproc)"; \
    mkdir -p /out; cp ffmpeg ffprobe /out/

# A full ffmpeg, only to make the test files below (and for the tests in CI,
# which generate their audio with it). Not part of the image.
FROM mwader/static-ffmpeg:8.0 AS ffmpeg-full

# Check the minimal build against the bot's exact commands before using it.
FROM alpine:3.22 AS ffmpeg
COPY --from=ffmpeg-build /out/ffmpeg /out/ffprobe /usr/local/bin/
COPY --from=ffmpeg-full /ffmpeg /opt/full/ffmpeg
COPY docker/ffmpeg-check.sh /ffmpeg-check.sh
RUN sh /ffmpeg-check.sh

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
COPY --from=ffmpeg /usr/local/bin/ffmpeg /usr/local/bin/ffprobe /usr/local/bin/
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
