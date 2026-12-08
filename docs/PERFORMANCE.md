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
| Release binary | 10.2 MB | 8.0 MB with LTO; back to 10.5 MB without | LTO was tried, then dropped (see "Build speed") |
| Inline search, 50k sounds, typical keystroke | 0.24-0.3 ms | unchanged | median of 200-300 queries |
| Inline search, 50k, 2 words | 2.0-2.7 ms | unchanged | |
| Inline search, 50k, no match (full scan) | 6 ms | unchanged | worst case |
| Search at 1k / 10k, worst case | 0.1 / 1.4 ms | unchanged | |
| RSS: tokio + sqlx pool + 50k-row DB + searches | 12 MB | unchanged | the real bot adds teloxide, not measurable here |
| ffmpeg peak RSS, 20 MB wav, 20 s slice, two outputs | 26 MB | | 2 jobs at once is ~52 MB of the 512 MB limit |

## Changes

- **One ffmpeg run for original + voice** (`media::extract_original_and_voice`). Each process start costs about 30 ms of CPU. The voice used to be converted from the stored original in a third process. Voice notes resent by `file_id` still run only the single-output extraction. Side effect: a job that turns out to exceed the storage budget now converts the voice before the budget check; that is rare and cheap.
- **Release profile**: back to Rust's defaults (no LTO), only `strip = true`. LTO plus one codegen unit shrank the binary by 2.5 MB but made builds about 3x slower (below). `opt-level = "s"` gives 6.2 MB but scans were about 10% slower. The Docker image is dominated by the static ffmpeg, so the binary size is a minor concern.

## Similar-sound check (measured in Docker, not on the Mac)

Everything above is native macOS. This section was measured **inside Docker with
the production limits** (`--memory 512m --memory-swap 512m --cpus 2`), on the
same M-series Mac (arm64 Linux VM, so absolute times on the NAS will be higher;
the ratios are what carry over). Release build, the bot's own static ffmpeg 8.0,
speech clips, medians. "Before" is the first working version of the feature
(image built from that commit), "after" the final code, both through the same
harness (`examples/fingerprint_perf.rs`, see "Profiling the similarity check" in
`DEVELOPMENT.md`; synthetic libraries, nothing on the real data).

A fingerprint is computed **once**, when the sound is saved (or by the startup
backfill), and stored in SQLite. Checking a new clip later only reads stored
fingerprints.

### Extracting a fingerprint

Where the time went (3 s clip, before): ffmpeg decode 8.9 ms (a whole extra
process), window + FFT 0.95 ms, neighbourhood max 1.10 ms, peak selection
0.05 ms, pairing + hashing 0.01 ms.

| Clip | Fingerprint compute, before | after | of which FFT before -> after | max filter before -> after |
|---|---|---|---|---|
| 1 s | 0.66 ms | 0.38 ms | 0.32 -> 0.23 | 0.33 -> 0.15 |
| 3 s | 2.08 ms | 1.21 ms | 0.95 -> 0.65 | 1.10 -> 0.49 |
| 5 s | 3.60 ms | 1.96 ms | 1.58 -> 1.04 | 1.86 -> 0.82 |
| 10 s | 7.10 ms | 3.91 ms | 3.13 -> 2.07 | 3.71 -> 1.62 |
| 20 s (limit) | 14.69 ms | 8.19 ms | 6.33 -> 4.10 | 7.45 -> 3.19 |

The decode is the biggest piece, so the main change is not computing faster but
**not starting a second ffmpeg**: the job's own ffmpeg run (which already
writes the original and the voice) gets a third output, raw 8 kHz samples. One
upload, CPU of the bot plus ffmpeg, wall time of the whole media step:

| Clip | Separate decode: wall / CPU | Third output, one run: wall / CPU |
|---|---|---|
| 3 s | 33.6 ms / 47.7 ms | 25.2 ms / 37.2 ms (-25% / -22%) |
| 10 s | 76.8 ms / 120.1 ms | 67.9 ms / 104.2 ms (-12% / -13%) |
| 20 s | 149.1 ms / 238.2 ms | 136.0 ms / 217.7 ms (-9% / -9%) |

(Both columns use the new fingerprint code, so this isolates the ffmpeg
change.) Peak memory is unchanged: ffmpeg 37 MB -> 39 MB, the bot's share 13 MB.
If that run fails with the extra output, it is repeated without it, so the
fingerprint can never make an otherwise good sound fail.

What was tried and what stayed:
- **realfft** (real-input FFT with a reused plan) instead of the hand-written
  complex FFT: 1.5x faster, and 50 lines of code deleted. It adds one
  dependency (`realfft`, pure Rust, with `rustfft`).
- **Neighbourhood max filter**: van Herk along frequency, a fixed-block loop
  along time: 2.3x faster, identical output (tests compare with the plain scan).
  A first version (plain slice loops) was 3x faster on the Mac but **2x slower in
  the container**, because the compiler vectorized it only on the Mac target.
  Hence the rule of measuring in Docker.
- Peak selection and pairing/hashing are under 0.1 ms for a 3 s clip: left alone.
- **Backfill**: 10.3 ms -> 11.6 ms per sound (1,000 sounds, 1-3 s), because
  every backfilled sound now also writes its index rows (+1.2 ms); the decode
  (11.5 ms of ffmpeg CPU) dominates it either way.

### Comparing a new clip with the library

Three ways to find the saved sounds that resemble a new clip, one query clip
that matches one saved sound (a second query gave the same picture):

| Saved sounds | **Index in SQLite** (shipped) | Scan every blob (the first version) | Scan with everything decoded in memory |
|---|---|---|---|
| 100 | 0.65 ms | 0.60 ms | 0.13 ms |
| 1,000 | 0.81 ms | 6.70 ms | 1.31 ms |
| 10,000 | **1.88 ms** | 64.0 ms | 12.9 ms |
| 10,000, CPU of the check | 2.5 ms | 84 ms | 16 ms |
| 10,000, peak memory of the process | 8 MB | 12 MB | 53 MB |

The index looks up only the new clip's hashes (a few hundred b-tree lookups,
`EXPLAIN QUERY PLAN` confirms `SEARCH ... USING PRIMARY KEY (hash=?)`), counts
per saved sound how many agree on one time offset, and compares the few
candidates exactly. A test checks that it returns the same sounds with the same
scores as the scan on a library where unrelated sounds share many hashes.

What it costs (flat hash spread, the realistic case):

| Saved sounds | Save one sound (blob + index rows) | Delete one sound |
|---|---|---|
| 100 | 1.33 ms | 1.11 ms |
| 1,000 | 2.52 ms | 1.49 ms |
| 10,000 | 5.31 ms | 2.45 ms |

Space at 10,000 sounds (277 landmarks on average): blobs 28.8 MB, index
40.5 MB, and a second index on `sound_id` 41.7 MB, so the database goes from
about 29 MB to 112 MB. Per landmark: **8 bytes** in the blob (about 10 with
SQLite's overhead), **about 30 bytes** in the two index b-trees. One stored
fingerprint, blob + index:

| Clip | Landmarks | Blob | Index | Total |
|---|---|---|---|---|
| 1 s | 174 | 1.4 KB | 5.2 KB | 6.6 KB |
| 3 s | 485 | 3.9 KB | 14.5 KB | 18 KB |
| 20 s | 3,752 | 30 KB | 112 KB | 142 KB |

The `sound_id` index is only there so that deleting or re-fingerprinting a sound
does not scan the whole index (without it, every delete would read every row).

**The index's bad case.** Its speed comes from each hash occurring in few
saved sounds. A library made of many near-copies of the same sounds (the test
library stores each of 19 clips about N/19 times, only shifted in time) breaks
that: every hash occurs in hundreds of sounds and the index returns more rows
than a scan reads blobs.

| Saved sounds (each clip stored N/19 times) | Index, no fallback | Scan | Index with the fallback (shipped) |
|---|---|---|---|
| 1,000 | 15.2 ms | 6.9 ms | 9.7 ms |
| 10,000 | 144 ms | 63 ms | 92 ms |

So a check that would read more than 2 index rows per saved sound gives up and
runs the scan instead: the same answer, and at worst about 1.5x the scan's
time. Nothing like this is expected from a real library, where the same sound is
saved once (the bot asks first), but the cost of being wrong is bounded.

Not built: a sorted array of packed (hash, sound, frame) held in memory (about
22-33 MB at 10,000 sounds, rebuilt or merged on every save; not worth it next to
2 ms), a MinHash pre-filter (a second approximation on top of one), and
splitting the scan over the 2 CPUs (the scan is not what is slow any more).

## YouTube import memory

Measured on 2026-12-08 with the deployed binaries (yt-dlp 2026.12.06, QuickJS-NG
0.18, static ffmpeg 8.0) in a container capped like production (512 MB,
2 CPUs), on a 10 s clip of three videos. Peak memory per process, sampled
every 50 ms; native arm64 and emulated amd64 agree within a few MB.

| Process | With JavaScript (QuickJS) | Without (`--no-js-runtimes`) |
|---|---|---|
| QuickJS solving YouTube's challenge | ~213 MB | not run |
| yt-dlp (Python) | 75-100 MB | ~82 MB |
| ffmpeg (cutting the section) | ~43 MB | ~43 MB |
| Time | 5.8-10.2 s | 2.2-2.9 s |
| Audio track | Opus 251 | Opus 251 (the same) |

- Deno (239 MB) and Node (222 MB) were no lighter than QuickJS: the size comes
  from YouTube's script, not the engine. yt-dlp's cache didn't help either.
- `qjs --memory-limit` can't be used: yt-dlp doesn't accept a wrapper script as
  its runtime.
- Two imports with JavaScript at once went over the 512 MB cap and the kernel
  killed a process. On the NAS, a single import reached the cap too (the rest
  was page cache, which the kernel reclaimed 35 times without killing anything).

So imports try without JavaScript first (falling back to it on an
unrecognised failure) and run one at a time (`Queue::youtube` in `jobs.rs`).
YouTube calls the path without JavaScript deprecated: if the log line
"yt-dlp without JavaScript failed" starts showing up for every import, it has
stopped working and every import pays for both attempts.

## Load test: many users at once (measured in Docker)

The whole bot in Docker with the production limits (2 CPUs, 512 MB, no swap,
job files on a 96 MB RAM disk), talking to a fake Bot API that plays a
scripted burst and timestamps every reply. The library was seeded with 2,000
fingerprinted sounds (61 MB database). Same M-series Mac as above, so CPU
times on the NAS will be higher; the shape of the results is what carries
over.

The burst: 80 users send 168 uploads within 20 s (voice notes, mp3/m4a, wav
documents, 720p and 1080p phone videos with times, 24 real YouTube links),
while 300 other users run 20 inline searches per second for 4 minutes.

| | Before | Slot freed early | Slot freed early, `MAX_JOBS=3` |
|---|---|---|---|
| Queue wait, file uploads (median / max) | 29 / 101 s | 1.4 / 4.4 s | 0.4 / 2.8 s |
| Answer, median (update to final reply) | 31 s | 4 s | 4 s |
| CPU while uploads run (median / max of 2) | 0.33 / 1.1 | 0.63 / 1.7 | 0.67 / 1.9 |
| Peak memory (cgroup) | 141 MB | 149 MB | 156 MB |
| Inline search (median / p99) | 60 / 100 ms | 60 / 100 ms | 60 / 100 ms |

(The last two columns also use the minimal ffmpeg; `MAX_JOBS=4` gave the same
waits as 3, with more time spent waiting for a CPU.)

What limited it:

- **Before: Telegram's rate limit, while holding a slot.** A voice note needs
  about 0.3 s of work but kept its slot for about 1.3 s: Telegram allows about
  one message per second per chat, so the voice (and each similar sound shown
  for a near-duplicate) waited for the previous message in that chat. The
  CPU sat at a third of a core while a hundred jobs queued. Jobs now give
  their slot back once the fingerprint is done (see `run` in `jobs.rs`).
- **With 3x the users (504 distinct uploads in 20 s):** 2 slots kept the CPU
  at about 1.2 cores even with 300 jobs queued (a slot is still part I/O:
  the download, status edits, SQLite). 3 slots reached the 2-CPU ceiling
  (1.6-1.8 cores) and drained the queue about 37% faster. More slots only
  add waiting for a CPU. Hence the default of 3.
- **The final ceiling is Telegram's 30 messages per second per bot.** In
  that burst, sends were pinned at exactly 30/s for about 50 s; at 2-4
  messages per upload that is 8-15 uploads per second, whatever the CPU.
- **YouTube imports** run one at a time on purpose and wait on YouTube's
  servers (2-3 s each, CPU nearly idle). In 3 of 10 runs one import failed
  without JavaScript and retried with QuickJS (213 MB on its own); once that
  coincided with the heaviest burst and memory reached the 512 MB limit (the
  kernel dropped cached files, nothing was killed). So 512 MB stays.
- **Searches** cost about 3.5 ms of CPU each and were unaffected by uploads.
- **The bot itself** grows from 15 to 45-65 MB under load (SQLite caches,
  allocator, jobs waiting on Telegram) and stays there; it does not keep
  growing.

## Build speed (CI and deploys)

Release builds on the same Mac, 10 cores. "Code-only" is what CI pays on almost
every merge: dependencies come from the cache, only this crate is rebuilt.

| Release setting | Clean build | Code-only rebuild | Binary |
|---|---|---|---|
| `lto = true`, `codegen-units = 1` | 94 s | 54 s | 8.0 MB |
| `lto = "thin"`, `codegen-units = 1` | 72 s | 39 s | 8.6 MB |
| `lto = "thin"`, 16 units | 53 s | 20 s | 10.6 MB |
| **default (no LTO)** | 54 s | **16 s** | 10.5 MB |

CI on GitHub's runners, one merge to `main`, before this change:

| Step | Time |
|---|---|
| Tests job | 66-104 s, of which `apt-get install ffmpeg` 30-70 s and the tests ~10 s |
| Docker job, started only after the tests | 78-100 s; 4.3 min when `Cargo.toml` changed |
| Deploy on the NAS | ~45 s, 20 s of which is the "stayed up" check |

What changed in `.github/workflows/ci.yml`:
- ffmpeg is copied out of the `mwader/static-ffmpeg` image the Dockerfile uses instead of installed with `apt-get`: seconds instead of 30-70 s. (Production now runs a minimal build of the same ffmpeg version; the image build checks it against the bot's commands, see DEVELOPMENT.md.)
- The Docker build runs alongside the tests instead of after them. On `main` it publishes `:<sha>` only; `:latest` moves in a small job once both pass. Deploys still wait for the whole workflow to be green.
- Merges to `main` that only touch docs (`*.md`, `docs/`, `assets/`) skip CI: no image, no deploy.

## Measured and left alone

- **Inline search.** `LIKE '%word%'` is a full scan only when few rows match. With `LIMIT 50` and newest first, common words stop after 50 hits (0.25 ms). The worst case (a word that matches nothing) is 6 ms at 50k sounds, which a friends' bot will not reach. An FTS5 trigram index would add a migration, triggers, and a second copy of the text for no visible gain.
- **ffprobe.** It still runs first: the codec decides copy vs FLAC and the duration decides the cut and the length limit, both before any work is done. About 30 ms.
- **Download.** The file goes straight from the HTTP stream into one file; the original is moved from the work folder to `data/originals`. In production the work folder is a RAM disk (`WORK_DIR=/work`, a tmpfs), so that move is the job's only disk write besides the database: a copy of the finished original (tens of KB). Not measurable without a token.
- **Pool size / memory.** 4 connections and 12 MB are fine for a 512 MB container.
