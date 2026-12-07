# Profiling image for the similar-audio check: the harness in
# examples/fingerprint_perf.rs plus the same static ffmpeg and distroless base
# as the real bot image, so numbers are measured under production conditions.
#
#   docker build -f examples/fingerprint_perf.Dockerfile -t fingerprint-perf .
#   docker run --rm --memory 512m --memory-swap 512m --cpus 2 \
#     -v "$PWD/clips:/clips:ro" fingerprint-perf clip /clips/3s.mka
#
# (see "Profiling the similarity check" in docs/DEVELOPMENT.md for every mode)

FROM rust:1-slim-trixie AS build
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY migrations migrations
COPY src src
COPY examples examples
RUN cargo build --release --locked --example fingerprint_perf

FROM mwader/static-ffmpeg:8.0 AS ffmpeg

FROM gcr.io/distroless/cc-debian13
COPY --from=ffmpeg /ffmpeg /ffprobe /usr/local/bin/
COPY --from=build /app/target/release/examples/fingerprint_perf /usr/local/bin/fingerprint_perf
ENTRYPOINT ["/usr/local/bin/fingerprint_perf"]
