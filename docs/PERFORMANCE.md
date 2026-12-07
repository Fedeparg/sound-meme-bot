# Performance notes

Machine: MacBook Pro, Apple M1 Pro (arm64), macOS 27.2, ffmpeg 9.1 (Homebrew), Rust 1.100.
Harness: `examples/perf.rs` (reuses the bot's own `db`, `media` and `text` modules).
Memory and CPU: `/usr/bin/time -l` (it includes child processes such as ffmpeg).
The bot itself can't run here (no Telegram token), so the pieces were profiled directly.

```
cargo run --release --example perf -- seed   <db> 50000
cargo run --release --example perf -- search <db> 300
cargo run --release --example perf -- media  <dir with audio files> 15   # PERF_MODE=old|new
```

## Results

| What | Before | After | How |
|---|---|---|---|
| Media work per job (probe + original + voice), median wall | 114-183 ms | 84-150 ms (-27 to -31 ms) | 5 clips: wav 5 s, mp3 12 s, m4a 20 s, opus 8 s, mp4 6 s; 15 rounds |
| Same, total CPU (user+sys incl. children) | 15.7 s | 13.5 s (-14%) | 5 clips x 20 rounds |
| Processes spawned per job | 3 | 2 | ffprobe + ffmpeg (two outputs) |
| Release binary | 10.2 MB | 8.0 MB (-22%) | `lto = true`, `codegen-units = 1` |
| Clean release build (10 cores) | 48 s wall, 225 s CPU | 81 s wall, 198 s CPU | `time cargo build --release` |
| Inline search, 50k sounds, typical keystroke | 0.24-0.3 ms | unchanged | median of 200-300 queries |
| Inline search, 50k, 2 words | 2.0-2.7 ms | unchanged | |
| Inline search, 50k, no match (full scan) | 6 ms | unchanged | worst case |
| Search at 1k / 10k, worst case | 0.1 / 1.4 ms | unchanged | |
| RSS: tokio + sqlx pool + 50k-row DB + searches | 12 MB | unchanged | the real bot adds teloxide, not measurable here |
| ffmpeg peak RSS, 20 MB wav, 20 s slice, two outputs | 26 MB | | 2 jobs at once is ~52 MB of the 512 MB limit |

## Changes

- **One ffmpeg run for original + voice** (`media::extract_original_and_voice`). Each process start costs about 30 ms of CPU. The voice used to be converted from the stored original in a third process. Voice notes resent by `file_id` still run only the single-output extraction. Side effect: a job that turns out to exceed the storage budget now converts the voice before the budget check; that is rare and cheap.
- **Release profile**: LTO plus one codegen unit. `opt-level = "s"` gives 6.2 MB but scans were about 10% slower, so it was left out. The Docker image is dominated by the static ffmpeg, so the binary size is a minor concern.

## Measured and left alone

- **Inline search.** `LIKE '%word%'` is a full scan only when few rows match. With `LIMIT 50` and newest first, common words stop after 50 hits (0.25 ms). The worst case (a word that matches nothing) is 6 ms at 50k sounds, which a friends' bot will not reach. An FTS5 trigram index would add a migration, triggers, and a second copy of the text for no visible gain.
- **ffprobe.** It still runs first: the codec decides copy vs FLAC and the duration decides the cut and the length limit, both before any work is done. About 30 ms.
- **Download.** The file goes straight from the HTTP stream into one file; the original is `rename`d from `data/tmp` to `data/originals` (same filesystem), so there is no copy. Not measurable without a token.
- **Pool size / memory.** 4 connections and 12 MB are fine for a 512 MB container.
