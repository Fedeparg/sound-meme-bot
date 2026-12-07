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
- [Tests (and how Rust does them)](#tests-and-how-rust-does-them)

## How it works

```
you ──file──▶ handler ──spawn──▶ background job (max MAX_JOBS at once, rest queue)
                │                  ⬇️ download from Telegram (or yt-dlp for YouTube)
                │                  🎛️ ffprobe + keep original audio (copy, or FLAC for WAV)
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
  see their place in line. Each user can have 3 jobs in flight.
- **Duplicates.** Telegram's `file_unique_id` identifies a file across
  uploads, so the same file is stored once. A save lock covers the duplicate
  check, the budget check and the insert, so two parallel jobs can't both save
  the same sound or both squeeze under the budget.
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
    so deploys and `docker stop` count as clean.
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
| `src/media.rs` | ffmpeg/ffprobe wrappers |
| `src/youtube.rs` | YouTube message parsing + yt-dlp download |
| `src/db.rs` + `migrations/` | SQLite (sqlx), search |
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
their own cached layer. ffmpeg comes as prebuilt static binaries (not
compiled), and the runtime is distroless: no shell, just glibc and CA
certificates.

YouTube support adds two prebuilt binaries (about 41 MB in total): the official
standalone `yt-dlp_linux` (`_aarch64` on arm64), checked against the release's
`SHA2-256SUMS`, and a **QuickJS-NG** JavaScript engine (~2.5 MB). Since late
2025 yt-dlp must run JavaScript to get YouTube audio. Its default runtime, Deno,
is about 130 MB; QuickJS-NG does the job in a single static file, selected by
`/etc/yt-dlp.conf`. The standalone yt-dlp needs a writable `/tmp` (distroless
has one) and nothing else; its cache goes to `/data/.cache`. Don't run the
container with a read-only `/tmp`.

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
| `MAX_JOBS` | `2` | Parallel downloads/conversions; the rest queue |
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
