# Development

How the bot works inside, how to run it and how to test it. For using the bot
see [USAGE.md](USAGE.md); for production see [DEPLOY.md](DEPLOY.md).

- [How it works](#how-it-works)
- [Code map](#code-map)
- [Run it locally](#run-it-locally)
- [Run it with Docker](#run-it-with-docker)
- [Configuration](#configuration)
- [YouTube and yt-dlp](#youtube-and-yt-dlp)
- [Trimming internals](#trimming-internals)
- [Similar sounds (acoustic fingerprints)](#similar-sounds-acoustic-fingerprints)
- [Tests (and how Rust does them)](#tests-and-how-rust-does-them)

## How it works

```
you ──file──▶ handler ──spawn──▶ background job (max MAX_JOBS at once, rest queue)
                │                  ⬇️ download from Telegram (or yt-dlp for YouTube)
                │                  🎛️ ffprobe + keep original audio (copy, or FLAC for WAV)
                │                  🔎 fingerprint it, look it up in the index
                │                       similar? → show both, ask "Keep mine / Discard"
                │                  🎛️ ffmpeg → OGG/Opus voice
                │                  📤 send as voice → Telegram file_id
                │                  💾 SQLite row + data/originals/<id>.mka
                └─ replies right away; a status message is edited as the job progresses

@bot query ──▶ inline handler ──▶ SQLite search ──▶ cached voices (Telegram hosts them)
```

- **Storage.** Telegram serves the voice files by `file_id`. That ID only works
  for this bot, and Telegram doesn't promise it lasts forever, so the bot also
  keeps the **original audio** on disk. Original audio is stream-copied with no
  re-encode, video is dropped, and uncompressed WAV is turned into lossless
  FLAC. A storage budget (`STORAGE_LIMIT_MB`) caps it all. Crossing
  `STORAGE_WARN_MB` sends the owner one message through another bot (for
  example a NAS bot).
- **Live status.** Each job edits one status message. If the user has written
  something since that message was posted, the bot posts a new status at the
  bottom and deletes the old one, so the status is always the last message.
- **Queue.** A semaphore lets `MAX_JOBS` jobs run at once; the rest wait and
  see their place in line. A job holds its slot only for the heavy part
  (download, ffmpeg, fingerprint): it gives it back before sending anything
  to Telegram, because Telegram's limit of about one message per second per
  chat can keep a job waiting for seconds with nothing to compute. YouTube
  imports also take a second, one-slot semaphore before their download (one
  can need ~300 MB), so two never run yt-dlp at once; uploads don't wait for
  it. Each user can have 3 jobs in flight. Every
  accepted job is also written to SQLite, so a deploy or a crash doesn't lose
  it: see [Surviving restarts](#surviving-restarts-srcpersistrs).
- **Duplicates.** Telegram's `file_unique_id` identifies a file across
  uploads, so the same file is stored once. A save lock covers the duplicate
  check, the budget check and the insert, so two parallel jobs can't both save
  the same sound or both squeeze under the budget. Different files that
  *sound* the same are caught by [fingerprints](#similar-sounds-acoustic-fingerprints).
- **Search.** Titles and tags are stored lowercased and without accents in a
  `search_text` column. A query matches when every word appears in it
  (`LIKE`, with `%` and `_` escaped), newest first, 50 per page.
- **Usage events.** The `events` table gets one row per sound sent from
  inline mode (Telegram's `chosen_inline_result`, which needs
  `/setinlinefeedback`), sound added (with processing time and source), failure
  (with the reason) and refusal (duplicate, queue limit). Recording never
  fails a request: errors are only logged.
- **Suggestions (empty inline query).** Your 5 latest sends (one indexed
  lookup of your own rows), then 5 popular sounds, topped up with the newest:
  one page of up to 10, answered with `is_personal`. The popular list is a
  batch job: once an hour it counts the sends in the 8 hours up to the latest
  send and keeps the top 5 in memory, so a query never aggregates history.
  Ending the window at the latest send (not now) means that with no new sends
  the list stays the same, even after a restart. The same hourly job deletes
  events older than 30 days, so the table can't grow forever. `/stats` sums up
  those 30 days for the admin.
- **Logs.** Every event is also logged at `info` (`event sent user=… sound=…`),
  next to job errors and warnings. On the NAS: `docker logs sound-meme-bot-sound-meme-bot-1`.
  Set `RUST_LOG=debug` for more.
- **Alerts** (`src/health.rs`), sent through the NAS bot (`NOTIFY_*`):
  - *Out of memory:* every 30 s the bot reads the container's cgroup counter
    (`/sys/fs/cgroup/memory.events`, `oom_kill`) and reports new kills.
    `compose.yaml` caps memory at 512 MB with no swap on top
    (`memswap_limit`), so going over kills a process instead of swapping.
  - *Unclean restart:* a `.running` marker in `DATA_DIR` is removed only on a
    clean stop. Found at startup, it means the last run crashed, was killed or
    lost power. Compose sets `stop_signal: SIGINT`, the signal the bot handles,
    so deploys and `docker stop` count as clean. The shutdown is kept well
    inside Docker's 10 s (see [Shutting down](#shutting-down)), so a deploy
    never looks like a crash.
  - *yt-dlp looks broken:* the 3rd YouTube import in a row that fails with an
    error we don't recognise. Any successful import resets the count.
- **Rate limits.** Requests to Telegram go through teloxide's `Throttle`
  adaptor, which paces messages to about one per second per chat and waits and
  retries when Telegram answers "too many requests".

## Code map

| File | What it does |
|---|---|
| `src/main.rs` | Startup, shared state, routing |
| `src/bot.rs` | Telegram handlers + pure helpers (what's in a message, prechecks, paging) |
| `src/commands.rs` | `/start /help /mine /rename /delete /storage /stats` |
| `src/jobs.rs` | Background pipeline and queue |
| `src/persist.rs` + `migrations/0004_jobs.sql` | The queue on disk: resume unfinished jobs after a restart |
| `src/media.rs` | ffmpeg/ffprobe wrappers |
| `src/youtube.rs` | YouTube message parsing + yt-dlp download |
| `src/db.rs` + `migrations/` | SQLite (sqlx), search |
| `src/fingerprint.rs` | Acoustic fingerprints: decode, spectrogram, peaks, landmarks, compare |
| `src/similar.rs` + `migrations/0003_similar_audio.sql` | Fingerprint storage, the inverted index and search, sounds waiting for a decision, backfill |
| `src/offer.rs` | The Telegram side: show similar sounds, Keep/Discard buttons, expiry, background tasks |
| `src/fake_telegram.rs` | Test-only fake Telegram server (see [Tests](#tests-and-how-rust-does-them)) |
| `src/text.rs` | Caption parsing, accent-insensitive search text |
| `src/storage.rs` | Storage budget + NAS-bot warning |
| `src/status.rs` | Live status messages |
| `src/usage.rs` + `migrations/0002_events.sql` | Usage events, inline suggestions, `/stats` |
| `src/health.rs` | Owner alerts: out of memory, unclean restart, yt-dlp failing |
| `src/config.rs` | Settings from env vars |

## Run it locally

Needs Rust, `ffmpeg` and `ffprobe`. For YouTube imports also `yt-dlp` and a
JavaScript runtime (see [below](#youtube-and-yt-dlp)).

1. Create the bot in @BotFather ([botfather.md](botfather.md)) and **enable
   inline mode** (`/setinline`). Use a **separate test bot** for local work:
   two copies of the bot running with the same token kick each other off
   Telegram's update stream.
2. `cp .env.example .env`, then put the token in `TELOXIDE_TOKEN`. `.env` is
   git-ignored, so never commit it.
3. `cargo run`

## Run it with Docker

```bash
mkdir -p data && chown 99:100 data   # the bot runs as 99:100 and must own its data folder
docker compose up -d --build
```

`compose.yaml` limits the container to 2 CPUs and 512 MB of RAM (no swap), runs it as
`99:100` (Unraid's `nobody:users`), and stores everything in `./data`. CI
publishes `ghcr.io/fedeparg/sound-meme-bot:<sha>` for every commit on `main`
(and moves `:latest` to it once the tests pass too), and the NAS deploys it
automatically ([DEPLOY.md](DEPLOY.md)). Merges that only change docs (`*.md`,
`docs/`, `assets/`) skip CI on `main`: there is nothing new to build or deploy.

**What's in the image.** It's a multi-stage build. Dependencies are compiled in
their own cached layer, and the runtime is distroless: no shell, just glibc
and CA certificates.

**ffmpeg is a minimal static build** (stage `ffmpeg-build`): only the
containers and codecs people send (Ogg, MP4/M4A/MOV, Matroska/WebM, MP3, WAV,
FLAC, AAC, AMR...), Opus and FLAC to write, and HTTPS (via mbedtls) because
yt-dlp runs ffmpeg on YouTube's URLs to cut sections. About 4.5 MB per binary
instead of 100+ MB. The size isn't the point: a full build spends 30-45 MB of
memory and ~25 ms per run just starting (patching 160k pointers, running every
bundled library's init code), so ffprobe on a voice note took 31 MB; this one
takes 3-12 MB per run. Sources are checksum-pinned; the stage takes 2-3
minutes cold and comes from the build cache afterwards.

Stage `ffmpeg` then runs [`docker/ffmpeg-check.sh`](../docker/ffmpeg-check.sh):
it makes one test file per kind of upload with a full ffmpeg (`ffmpeg-full`,
`mwader/static-ffmpeg`) and runs the bot's exact ffprobe and ffmpeg commands
on each, whole and cut. If anything fails, the image doesn't build. When you
add a format to the bot, add it to the configure flags and to the check. The
tests in CI use that full ffmpeg too, since they generate their audio with
filters and encoders the minimal build doesn't have.

YouTube support adds two prebuilt pieces: the official yt-dlp release
(`yt-dlp_linux.zip`, `_aarch64` on arm64), checked against the release's
`SHA2-256SUMS`, and a **QuickJS-NG** JavaScript engine (~2.5 MB). Since late
2025 yt-dlp may need JavaScript to get YouTube audio. Its default runtime, Deno,
is about 130 MB; QuickJS-NG does the job in a single static file, selected by
`/etc/yt-dlp.conf`. The bot first runs yt-dlp with `--no-js-runtimes` (2-3 s,
~125 MB) and only falls back to QuickJS (6-10 s, ~300 MB) when that fails in a
way it doesn't recognise; the fallback is logged. See
[PERFORMANCE.md](PERFORMANCE.md#youtube-import-memory).

The yt-dlp release is the unpacked ("onedir") build, installed in `/opt/yt-dlp`
with a symlink at `/usr/local/bin/yt-dlp`: ~95 MB on disk instead of ~41 MB,
but the single-file build unpacks the same ~90 MB of Python into `/tmp` on
every run. Measured (arm64, `--version`): 746 ms and 86 MB written to `/tmp`
for the single file, 299 ms and nothing for the unpacked one; a YouTube import
peaked at 79 MiB for the container instead of 167 MiB. It works with a
read-only root filesystem; its cache goes to `/data/.cache`.

## Configuration

All settings are environment variables. In production they live in GitHub's
`production` environment ([DEPLOY.md](DEPLOY.md)); locally, in `.env`.

| Variable | Default | Meaning |
|---|---|---|
| `TELOXIDE_TOKEN` | required | Bot token from @BotFather |
| `DATA_DIR` | `./data` | SQLite DB, originals, scratch space |
| `STORAGE_LIMIT_MB` | `1024` | Refuse new sounds past this |
| `STORAGE_WARN_MB` | `800` | Notify once when crossed |
| `NOTIFY_BOT_TOKEN`, `NOTIFY_CHAT_ID` | unset | Bot + chat used for the warning |
| `ADMIN_ID` | unset | Telegram user ID that can rename/delete anything |
| `MAX_CLIP_SECONDS` | `20` | Longest clip accepted (uploads and YouTube) |
| `YTDLP_PATH` | `yt-dlp` | The yt-dlp program for YouTube imports |
| `MAX_JOBS` | `3` | Jobs converting at once (download, ffmpeg, fingerprint); the rest queue |
| `WORK_DIR` | `DATA_DIR/tmp` | Scratch folder for jobs. compose.yaml sets `/work`, a 128 MB RAM disk (tmpfs), so downloads never touch the disk |
| `RUST_LOG` | `info` | Log level |

**Leaked token:** `/revoke` in BotFather, then update the `TELOXIDE_TOKEN`
secret and re-run the deploy.

## YouTube and yt-dlp

**Safety.** The bot extracts the 11-character video ID, validates it, and
builds `https://www.youtube.com/watch?v=<id>` itself. **No text from the
message ever reaches yt-dlp** except that ID and the numeric times. yt-dlp
downloads only the requested section (`--download-sections`, with
`--force-keyframes-at-cuts` so the cut is accurate), then the usual pipeline
runs: probe, keep the original, convert to a voice message.

**Duplicates.** A clip is saved under `yt-<id>-<start ms>-<end ms>`, so the
same video, start and end is stored once.

**Keeping yt-dlp up to date.** YouTube changes often and yt-dlp releases fixes
within days, so **an old yt-dlp stops working**. The bot then replies with the
generic error and logs `yt-dlp failed: ...`.

This is mostly automatic. Every day, `.github/workflows/ytdlp-update.yml`
compares the latest yt-dlp release with `YTDLP_VERSION`. When there's a newer
one, it opens a PR that bumps it, starts CI on it, and sends you a Telegram
message with the link through the NAS bot. It proposes each version once,
even if you close the PR. Merge it to deploy. You can also run it by hand:
Actions → yt-dlp update → Run workflow.

To bump it by hand:

1. Find the latest tag on <https://github.com/yt-dlp/yt-dlp/releases> (for
   example `2026.12.06`).
2. Change `ARG YTDLP_VERSION=` in the `Dockerfile` and rebuild
   (`docker compose build --pull`, or merge and let CI publish). The build
   downloads that release's `SHA2-256SUMS` and refuses a binary that doesn't
   match.
3. Check it: `docker run --rm --entrypoint /usr/local/bin/yt-dlp <image> --version`.

**Without Docker:** install yt-dlp yourself (`brew install yt-dlp`,
`pipx install yt-dlp`), keep it current (`brew upgrade yt-dlp`) and install a
JavaScript runtime that yt-dlp supports (Deno, Node 22+, QuickJS or Bun; see the
[yt-dlp EJS page](https://github.com/yt-dlp/yt-dlp/wiki/EJS)). Point
`YTDLP_PATH` at the binary if it isn't on your `PATH`. To try the real
download: `cargo test -- --ignored`.

## Trimming internals

- **Forwards.** The reply to a forwarded voice note carries the voice note
  itself (`reply_to_message`), so the bot keeps no state between messages.
  Replying to the bot's own "Saved as sound #N" message still renames.
- **Duplicates.** A slice is saved as `<file_unique_id>-<start ms>-<end ms>`,
  so different slices of one voice note are different sounds and the same
  slice twice is a duplicate. Whole uploads keep the plain id.
- **Cutting.** Only the slice is stored. The cut is done on the output with
  stream copy (no re-encode, so Opus stays Opus; WAV and FLAC slices become
  FLAC) and lands within about 40 ms. Cutting before the input instead made
  Opus 0.3 s too long and an MP4 with video 4 s too long.

## Surviving restarts (`src/persist.rs`)

Every merge to `main` deploys, and every deploy restarts the container. The
queue (`jobs::Queue`) lives in memory, so before this a file being downloaded
or converted at that moment was simply lost: the user was left with a status
message that never finished.

Now each accepted job is also a row in the `jobs` table:

```
handler: duplicate? limit? ──▶ INSERT jobs row ──▶ spawn
job:     wait for a slot ──▶ attempts += 1 ──▶ download … send voice (row: voice id)
                                          ──▶ save: INSERT sound + DELETE job row, one transaction
         failed / refused / "keep or discard?" asked ──▶ DELETE job row
startup: clear tmp/ ──▶ for each row, oldest first: resume (or give up) ──▶ then take messages
```

The row has what is needed to do the job again: chat, user, the user's
message, the source (Telegram `file_id` + optional slice, or YouTube video and
times), caption labels, the fallback title, and the ids of the status message
and of any voice already sent.

### Start over, or resume from the last step?

A job is **run again from the start**. Checkpointing ("downloaded, now
converting") would mean keeping the download outside the scratch folder,
knowing whether it was complete, and cleaning it up when the job is dropped:
real complexity, and three new ways to leave files behind. What it would save:

- the media step (ffprobe + one ffmpeg run + fingerprint) takes 25-150 ms per
  clip ([PERFORMANCE.md](PERFORMANCE.md), measured in Docker on a Mac; the NAS
  is slower, not measured);
- a Telegram download is at most 20 MB (the Bot API's limit). A 20 s voice
  note is roughly 50-80 KB (Opus at 16-32 kbit/s, calculated). Only a large
  video file costs real time again: 20 MB at 50 Mbit/s is about 3 s (the NAS's
  link speed is not measured);
- a YouTube clip is at most `MAX_CLIP_SECONDS` of audio, cut by yt-dlp. Its
  wall time on the NAS has not been measured.

So redoing a job costs seconds at worst, and only when a restart lands on it.
The one step where "halfway" would matter, the save, is a single transaction
that inserts the sound **and** deletes the job row: a job is either saved or
still queued, never both.

### Safety rails

- **Never saved twice.** `jobs.source_unique_id` is `UNIQUE`: the same file
  sent twice while queued gets "already in the queue" (this also covers
  Telegram delivering a message again after a crash). The save still checks for
  an existing sound under the save lock. A resumed job whose sound is already
  waiting for "Keep mine / Discard" stops quietly: the question stands.
- **No endless loops.** `attempts` counts how often the job got a processing
  slot, committed before the download. After `MAX_ATTEMPTS` (3) the next start
  gives up: the row is deleted, the user is told, the owner gets an alert
  (that file may be what crashes the bot). Waiting in the queue doesn't count,
  so a deploy while the admin has 200 files queued costs them nothing. A job
  that *fails* (too long, not audio, storage full) is finished: the user saw
  the reason, and it is not retried.
- **Limits.** Resumed jobs take their users' slots (`job_limit`) before the bot
  takes new messages. Anything over the limit (say `ADMIN_ID` changed) is
  dropped, newest first, with a message.
- **Leftovers.** The work folder (`WORK_DIR`) is emptied at startup (its contents, since it can be a mount point): a resumed job starts in
  a fresh scratch folder and never needs the old files. A voice the old run
  sent with "💾 Saving…" but never saved is deleted (its id is in the row).
- **Unreadable rows** (only possible by editing the database by hand) are
  logged and deleted instead of stopping the bot.
- The status message is edited to "🔄 The bot restarted. Picking your file up
  again…" (or a new one is posted if it was deleted). When a status moves to
  the bottom of the chat, the row follows it.

### Shutting down

Compose stops the container with `SIGINT` and Docker kills it 10 s later. On
the signal:

1. queued jobs stop waiting at once and keep their rows (no status edits: 200
   queued files through the ~1 message/s/chat throttle wouldn't fit in 10 s,
   and the next start edits them anyway);
2. jobs already running get up to `SHUTDOWN_GRACE` (6 s from the signal) to
   finish;
3. then the bot exits cleanly. A job still running is cut off and simply runs
   again on the next start.

teloxide also finishes the updates it already received before `dispatch()`
returns, and a handler's reply can be stuck behind the throttle. So the bot
stops waiting for those at the same deadline.

The wait is a nicety, not what keeps jobs safe: the database is. It saves
redoing a job that was nearly done, and it closes the one gap a hard kill
leaves (the "💾 Saving…" voice) for normal deploys. 6 s leaves room for the
rest of the shutdown, so the `.running` marker is always removed and a deploy
is never reported as a crash.

Known limits: a job that panics (a bug) keeps its row until the next start,
which retries it (and gives up after 3). The retry cap can't tell which job
killed the bot: a job running next to the culprit (`MAX_JOBS` is 3 by default) loses an
attempt each time too, and can be given up alongside it. Telegram doesn't say whether a voice
upload cut off mid-request arrived, so a hard kill exactly then can leave one
stray voice.

## Similar sounds (acoustic fingerprints)

When a new sound is added (voice, upload or YouTube), the bot compares it with
every saved sound. If one is very similar, it does not refuse the new one: it
shows both and lets the owner of the new sound choose (see
[USAGE.md](USAGE.md#when-a-sound-already-exists)). Everything below is why and
how.

### What the "embedding" is (it is not machine learning)

The comparison needs a small number that stands for *what a clip sounds like*,
so that two files of the same meme give almost the same number even though
their bytes differ (MP3 vs Opus, louder, 0.4 s of silence in front). Comparing
bytes or `file_unique_id`s cannot do that. People say "embedding" for any such
signature; here it is an **acoustic fingerprint**: a hand-designed signature,
no model, no training data, no GPU.

| Option | How it works | For 1-5 s meme clips |
|---|---|---|
| **Chromaprint / AcoustID** (`fpcalc`) | Folds the spectrum into 12 pitch classes ("chroma") every 124 ms and compares the bit patterns | Built for songs, so it keys on melody and harmony, not on the timbre of a voice or an effect; AcoustID's own guidance is to fingerprint tens of seconds. It needs `fpcalc` (a C library) in the distroless image. Not measured here (not installed), judged a poor fit |
| **Landmark hashes** (Shazam-style, **chosen**) | Keep only the loudest spectral peaks, hash pairs of peaks, compare the hashes that agree on one time offset | Designed to find short fragments inside noisy audio, so it also handles an excerpt of a longer clip. Pure Rust (about 450 lines plus its tests); one small dependency for the FFT (`realfft`). Weak spot: sounds with almost no stable peaks (a bass boom, an explosion) |
| **Learned embedding** (CLAP, VGGish...) | A neural network turns a clip into a vector of a few hundred numbers; compare by cosine similarity | Great at "sounds like a dog bark", which is not what we want: two different dog barks would be flagged. Needs a model file of tens to hundreds of MB and an inference runtime. Not measured here; expect far more CPU per clip than the ~10-35 ms of the landmarks (see [PERFORMANCE.md](PERFORMANCE.md#similar-sound-check-measured-in-docker-not-on-the-mac)) |

### How a fingerprint is computed (`src/fingerprint.rs`)

1. ffmpeg gives mono 8 kHz samples. For a new sound they are a third output of
   the job's own ffmpeg run (no extra process; if that fails the run is repeated
   without it). The backfill decodes the stored original instead
   (`-protocol_whitelist file`, a 60 s timeout, at most 120 s of audio).
2. A 64 ms Hann window slides along the audio in 16 ms steps; a real-input FFT
   (`realfft`, one plan reused for every window) gives the loudness of 256
   frequencies (0-4 kHz). A test checks the result against the textbook formula.
3. A point is a *peak* if it is the loudest within about ±125 Hz and ±100 ms
   and within 50 dB of the clip's loudest point (so the volume does not
   matter). At most 40 per second, strongest first.
4. Each peak is paired with the next 6 peaks within 2 s. A pair becomes a
   22-bit hash `(frequency 1, frequency 2, time gap)` stored with the time of
   the first peak: a **landmark**. Landmarks are 64-bit integers
   `hash << 32 | frame`, sorted. A typical 3 s clip has about 500.

A time gap is stored in steps of 2 frames: cutting the clip somewhere else
moves where the 16 ms frames fall, so a peak can land one frame earlier or
later, and without the coarser step the hashes of a trimmed copy would not
match.

### The score and the threshold

`compare(a, b)` merges the two sorted lists. Landmarks with the same hash are
candidate matches, and each one votes for the time offset between the two
clips (offset = frame in b - frame in a). For a copy of the same sound nearly
all votes land on **one offset** (0, or 25 frames if one has 0.4 s of silence
in front); for unrelated clips the few hash collisions land at random offsets.
The score is the size of the biggest group of votes (±1 frame of slack):

- `aligned`: how many landmarks line up;
- `similarity = aligned / the smaller clip's landmark count` (0 to 1). Dividing
  by the *smaller* one means an excerpt contained in a longer clip scores high.

Two clips are "similar" when `aligned >= 8` **and** (`similarity >= 0.10`
**or** `aligned >= 24`).

The thresholds come from measurements, not guesses. A calibration corpus of 20
clips (macOS `say` speech in several voices and languages, novelty voices, and
synthetic tones and noise, 1-3 s each) was turned into 13 variants each (Opus
24 kbps, MP3 64 kbps, AAC 48 kbps, 0.3 s cut off the front, 0.4 s of silence
added, +6 dB, -6 dB, -20 dB, added noise, first 1 s, a 1 s excerpt from the
middle, 5% faster, 10% slower). Every variant was scored against its own
original, and every pair of different clips (37,240 pairs) against each other:

| | Result |
|---|---|
| Unrelated pairs | 0 false positives; **at most 3 aligned landmarks** (the threshold is 8; 24 is "no chance") |
| Variants of the same clip, 11 variants (all but speed) x 20 clips | 192 of 220 found (87%). Without the 5 clips that have under 40 landmarks (a sine boom, a noise explosion, a sweep, a 5-note trombone, a 0.5 s "bruh"): 160 of 165 (97%) |
| Per variant | re-encodes (AAC, MP3, Opus) 17-19 of 20; gain changes 16-19; added noise 19; padding 19; a trimmed start 15; a 1 s excerpt 15-17 |
| Sped up 5% / slowed 10% | 15 / 13 of 20: partly, but do not rely on it |

The same-words-different-voice case (the same words read by two different voices)
is correctly **not** flagged (`rick_daniel` vs `rick_fred`, `bruh_albert` vs
`bruh_fred` in the corpus): it is a different recording.

The rule `aligned >= 24` was added after the airhorn, a held chord, scored only
7% in the share test: a held note repeats the same landmark every few frames,
which inflates the clip's size without adding evidence.

### Storing and matching (`src/similar.rs`)

**A fingerprint is computed once** (when the sound is saved, or by the startup
backfill for older ones) and stored; it is never recomputed unless
`fingerprint::VERSION` changes. Checking a new clip only reads stored data.

- **Tables.** `fingerprints(sound_id, version, landmarks BLOB)` holds each
  sound's landmarks as 8-byte integers (the source of truth; an empty blob
  means "nothing to fingerprint" and is never matched or retried).
  `landmark_index(hash, sound_id, frame)`, `WITHOUT ROWID`, primary key
  `(hash, sound_id, frame)`, holds the same landmarks one per row, ordered by
  hash: an **inverted index**. A second index on `sound_id` lets a delete or a
  re-fingerprint find a sound's rows without scanning everything. Both tables
  are written in one transaction with the sound, and both go when the sound
  does (`ON DELETE CASCADE`). Cost: 8 bytes per landmark in the blob, about 30
  in the index (a 3 s clip: 3.9 KB + 14.5 KB).
- **Matching.** (1) Look up the new clip's distinct hashes in the index in one
  query (`WHERE hash IN (SELECT value FROM json_each(?))`, a few hundred b-tree
  lookups). (2) Every returned row votes for a time offset; per saved sound the
  biggest group of votes within the same +-1 frame `compare` allows is its
  score, and only sounds with at least `MIN_ALIGNED` votes continue. That score
  never underestimates `compare`'s (it skips the "too many pairs" rule), so a
  sound `compare` would accept is not missed. (3) The few candidates (at most
  200) are compared exactly, from their blobs, and the best three are shown. The
  index only picks candidates; the decision is always `compare`'s.
- **Fallback.** If a clip's hashes return more than 2 rows per saved sound (a
  library full of near-copies), the index is slower than a scan, so the check
  runs the scan instead: same answer, bounded cost. The scan
  (`find_similar_ids_scan`, every blob in batches of 1000 on a blocking
  thread) is also the reference the tests compare the index against.
- **Why an index now.** The first version scanned every blob: simple, and 4.7
  ms at 1,000 sounds, but linear: 64 ms and 84 ms of CPU at 10,000. With the
  index the same check takes 1.9 ms and 2.5 ms of CPU, at the price of about 4x
  the disk (blob 29 MB, index 82 MB at 10,000 sounds) and 1-3 ms more per save.
  The numbers, the break-even and the bad case are in
  [PERFORMANCE.md](PERFORMANCE.md#similar-sound-check-measured-in-docker-not-on-the-mac).
  An in-memory copy of every fingerprint was measured too (13 ms at 10,000
  sounds, 53 MB of RAM) and not built.
- **Race, accepted:** two near-identical sounds sent at the same moment both
  pass the check (each runs before the other is saved). Both are saved; the
  next one will be asked about. An admin dropping a whole folder of similar
  files gets one question per file.

### Waiting for the answer (`src/offer.rs`)

A similar new sound is parked in `pending_sounds` (a row) and `data/pending/`
(its audio), under its voice message with the two buttons. It lives in the
database, not in memory, because every deploy restarts the bot.

- The button data is `keep:<id>` / `drop:<id>`. A tap runs one
  `DELETE ... WHERE id = ? AND added_by = ? RETURNING *`, so a double tap, Keep
  racing Discard, a tap after expiry and a tap by someone else all end the same
  way: nothing to claim, a polite "no longer open". Only the owner can answer,
  once.
- **Keep mine** goes through the normal `jobs::save`, so the exact-duplicate
  check and the storage budget run again under the save lock.
- Nothing here can replace or delete a saved sound. The only things an answer
  can do are save or throw away the user's own new sound.
- At most 5 open questions per user, expiry after 24 h (an hourly task edits
  the message and deletes the audio), stray files in `pending/` with no row are
  deleted after an hour of grace. Waiting audio counts against the storage
  limit.
- The exact-duplicate refusal (same Telegram `file_unique_id`, or same YouTube
  video and times) is **kept as it was**. It costs nothing (no download, no
  ffmpeg), and "keep mine" would be meaningless there: the file name on disk is
  built from that id, so it cannot be stored twice. A re-encoded copy of the
  same audio has a different id, so it goes through the fingerprint path and
  the user gets the choice.
- If a fingerprint cannot be computed, the sound is saved normally and the
  backfill fills it in later: this check is a courtesy and never blocks adding.

### Backfill

At startup a background task fingerprints every sound that has none (or has an
older `version`), oldest first, one at a time, each waiting for a job-queue
slot like an upload. It never blocks the bot, never uses more than one job's
worth of CPU, and uploads queued meanwhile go first. A sound whose original is
missing gets an empty fingerprint (logged); one that fails to decode is logged
and retried on the next start. The task logs progress every 100 sounds and a
summary at the end (`RUST_LOG=info`).

### Profiling the similarity check

`examples/fingerprint_perf.rs` reuses the bot's own modules (like
`examples/perf.rs`). `examples/fingerprint_perf.Dockerfile` builds it with the
same ffmpeg and distroless base as the bot, so it can run under the compose
limits. The results are in
[PERFORMANCE.md](PERFORMANCE.md#similar-sound-check-measured-in-docker-not-on-the-mac).

```bash
docker build -f examples/fingerprint_perf.Dockerfile -t fingerprint-perf .
run="docker run --rm --memory 512m --memory-swap 512m --cpus 2 -v $PWD/clips:/clips:ro -v fp-perf-data:/data fingerprint-perf"
$run stages /clips/3s.mka 60                    # time per stage: decode, FFT, max filter, peaks, hashing
$run clip /clips/3s.mka 60                      # ffmpeg decode + fingerprint, CPU and peak memory
$run job /clips/3s.mka 40                       # one upload's media work: separate decode vs the samples output
$run seed /data/lib.db 10000 /clips/lib         # a fake library of 10,000 sounds (SEED_MODE=shift: near-copies)
$run search /data/lib.db /clips/query.mka 20 index   # one check (also: scan, mem)
$run writes /data/lib.db /clips/lib             # save/delete cost and table sizes
$run backfill /clips/lib 1000                   # fingerprint 1,000 stored sounds from disk
docker volume rm fp-perf-data; docker image rm fingerprint-perf
```

`seed` builds the fake library from the real fingerprints of the clips in the
folder, scrambled (a random mask on the low bits of each hash, a random time
shift), so landmark counts and hash spread are realistic but nothing matches.
`SEED_MODE=shift` skips the mask, so every hash repeats in many sounds: the
index's worst case. `lab <dir>` is the calibration run described above (a
directory of `<name>.wav` and `<name>__<variant>.<ext>` files). Measure in
Docker, not on a Mac: one loop was 3x faster natively and 2x slower in the
container.

## Tests (and how Rust does them)

```bash
cargo test                      # everything
cargo test db::                 # only tests whose path contains "db::"
cargo test -- --nocapture       # show println! output
```

In Rust, unit tests live **in the same file** as the code, in a module at the
bottom:

```rust
#[cfg(test)]          // compiled only for `cargo test`, never into the real binary
mod tests {
    use super::*;     // the tests can see the module's private functions too

    #[test]
    fn only_tags_becomes_title() {
        let l = parse_labels("#wow #epic").unwrap();
        assert_eq!(l.title, "wow epic");
    }

    #[tokio::test]    // same, but for async code
    async fn search_matches_accents() { /* ... */ }
}
```

`assert!`, `assert_eq!` and `assert_ne!` fail the test with a readable diff. A
test that panics fails. Tests run in parallel by default, so they must not
share state. That's why DB tests each use a fresh in-memory SQLite and media
tests each use their own temp dir.

What's covered:

- **Pure logic:** caption parsing, search normalization, storage math, paging,
  permissions, command parsing, status freshness.
- **The DB:** real SQLite in memory with the real migrations.
- **ffmpeg:** real runs on tones that ffmpeg generates itself, so there are no
  test files in the repo.
- **Telegram messages:** built from JSON, the same way real updates are parsed.

Talking to Telegram itself (sending, editing) isn't unit-tested. That part is
kept thin on purpose.

CI (`.github/workflows/ci.yml`) runs `cargo fmt --check`,
`cargo clippy -D warnings` and `cargo test` on every PR, and builds the Docker
image.
