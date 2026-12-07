# sound-meme-bot

A Telegram bot for sound memes, written in Rust for fun and learning.

- **Add a sound:** send the bot a voice message, audio file or video. Put the title and `#tags` in the caption: `bruh moment #bruh #classic`.
- **Use a sound:** in any chat, type `@yourbot bruh` and tap a result. It's sent as a voice message.
- **One shared library.** Anyone can add sounds. You can rename or delete only your own (`/mine`, `/rename 12 new title #tags`, `/delete 12`). An optional admin can manage everything.

- **Keep only part of a sound:** start the caption with times, or reply to a forwarded voice note with them (see below).
- **Add a sound from YouTube:** send the link with a start time (see below).

Coming next: duplicate detection by acoustic fingerprint.

## Keep only part of an upload

Voice notes, audio files and videos can be trimmed with the same times as YouTube (`83`, `1:23`, `1:02:03`, decimals): a start, an optional end, then the title and `#tags`.

- **Caption:** `0:05 0:12 bruh moment #bruh` keeps 0:05 to 0:12. `0:05 bruh` keeps `MAX_CLIP_SECONDS` (20 s) from 0:05. No leading time means the whole file, as before.
- **Forwards:** Telegram can't add a caption when you forward, so forward the voice note to the bot and **reply to it** with `0:05 0:12 bruh #bruh` (or just a title). The reply carries the audio, so the bot keeps no state. Replying to the bot's own "Saved as sound #N" message still renames.
- **Too long?** A file over the limit with no times gets a hint to reply with the part you want. With times, only the kept part must fit the limit, so a 3-minute recording is fine if you keep 12 s of it.
- **Past the end:** an end after the media is clamped; a start after it is an error.
- **Duplicates:** a slice is saved as `<file_unique_id>-<start ms>-<end ms>`, so different slices of one voice note are different sounds and the same slice twice is a duplicate. Whole uploads keep the plain id.
- **Cutting:** only the slice is stored. The cut is done on the output with stream copy (no re-encode, so Opus stays Opus; WAV and FLAC slices become FLAC) and lands within about 40 ms. Cutting before the input instead made Opus 0.3 s too long and an MP4 with video 4 s too long.

**When do leading times count?** A title can start with a number, so the rule is:

| Text | Meaning |
|---|---|
| `0:05 bruh`, `1:02:03 x`, `0:05-0:12 x` | times (a colon or a `a-b` range always counts) |
| `5`, `12.5` (nothing else) | start time |
| `5 12 bruh`, `5 0:12 x`, `5 - 12 x` | start and end |
| `300 spartans #epic`, `5 minutes of silence`, `3.5 stars` | titles: a plain number followed by a word is not a time |
| `1:5 title` | an error: a malformed colon time is never silently a title |

Two traps: a lone number such as `1917` is a start time, and after a start the next number is read as the end (`0:05 300 spartans` is a 0:05 to 5:00 span, which is too long). Write `0:05 0:12 300 spartans`.

## Add a sound from YouTube

Send the bot a private message with the link, a start time, and optionally an end time, title and `#tags`:

```
🎬 youtu.be/ID 1:23                          → 20 s from 1:23
   youtu.be/ID 1:23 1:30 bruh moment #bruh   → just 1:23–1:30
   youtu.be/ID?t=83                          → uses the link's own timestamp
```

- **Times** can be `83`, `1:23` or `1:02:03`, with optional decimals (`1:23.5`). After a colon, seconds and minutes take two digits and stay below 60, so `1:5` is rejected instead of guessed. `1:23-1:30`, `1:23 - 1:30` and `1:23 to 1:30` all work.
- **No end time:** the clip is `MAX_CLIP_SECONDS` long (20 s by default), or shorter if the video ends first.
- **Start in the link:** `?t=83`, `?t=1m23s`, `&start=83` and `#t=83` work. A time typed after the link overrides the link's own `t=`.
- **Links:** `youtu.be`, `youtube.com/watch`, `/shorts/`, `/embed/`, `/live/`, `m.` and `music.` hosts, with or without `https://`. Playlist parameters are ignored: it's always one video.
- **Limit:** a span longer than `MAX_CLIP_SECONDS` is refused with a message that names the limit. The real length is checked again after downloading.
- **Duplicates:** the same video, start and end is saved once (`yt-<id>-<start ms>-<end ms>`). Without a title, the video's own title is used.
- When a link can't be used the bot replies with this same how-to, and it is in `/help`.

How it works: the bot extracts the 11-character video ID, validates it, and builds `https://www.youtube.com/watch?v=<id>` itself. **No text from the message ever reaches yt-dlp** except that ID and the numeric times. yt-dlp downloads only the requested section (`--download-sections`, with `--force-keyframes-at-cuts` so the cut is accurate), then the usual pipeline runs: probe, keep the original, convert to a voice message.

**Copyright.** Anyone who can message the bot can make it fetch audio from YouTube, so the **operator is responsible** for what the bot stores and shares. Clips are capped at a few seconds, which suits memes, but that isn't a licence. YouTube's terms also restrict downloading. Keep the bot for people you trust, use `/delete` (or `ADMIN_ID`) to remove anything that shouldn't be there, and don't expose it to the public if that worries you.

### Keeping yt-dlp up to date

YouTube changes often and yt-dlp releases fixes within days, so **an old yt-dlp stops working**. The bot then replies with the generic error and logs `yt-dlp failed: ...`. To bump it:

1. Find the latest tag on <https://github.com/yt-dlp/yt-dlp/releases> (for example `2026.12.06`).
2. Change `ARG YTDLP_VERSION=` in the `Dockerfile` and rebuild (`docker compose build --pull`, or merge and let CI publish). The build downloads that release's `SHA2-256SUMS` and refuses a binary that doesn't match.
3. Check it: `docker run --rm --entrypoint /usr/local/bin/yt-dlp <image> --version`.

Running without Docker: install yt-dlp yourself (`brew install yt-dlp`, `pipx install yt-dlp`), keep it current (`brew upgrade yt-dlp`) and install a JavaScript runtime that yt-dlp supports (Deno, Node 22+, QuickJS or Bun; see the [yt-dlp EJS page](https://github.com/yt-dlp/yt-dlp/wiki/EJS)). Point `YTDLP_PATH` at the binary if it isn't on your `PATH`. To try the real download: `cargo test -- --ignored`.

## How it works

```
you ──file──▶ handler ──spawn──▶ background job (max MAX_JOBS at once, rest queue)
                │                  ⬇️ download from Telegram
                │                  🎛️ ffprobe + keep original audio (copy, or FLAC for WAV)
                │                  🎛️ ffmpeg → OGG/Opus voice
                │                  📤 send as voice → Telegram file_id
                │                  💾 SQLite row + data/originals/<id>.mka
                └─ replies right away; a status message is edited as the job progresses

@bot query ──▶ inline handler ──▶ SQLite search ──▶ cached voices (Telegram hosts them)
```

- **Storage.** Telegram serves the voice files by `file_id`. That ID only works for this bot, and Telegram doesn't promise it lasts forever, so the bot also keeps the **original audio** on disk. Original audio is stream-copied with no re-encode, video is dropped, and uncompressed WAV is turned into lossless FLAC. A storage budget (`STORAGE_LIMIT_MB`) caps it all. Crossing `STORAGE_WARN_MB` sends you one message through another bot (for example a NAS bot).
- **Live status.** Each job edits one status message. If you've written something since that message was posted, the bot posts a new status at the bottom and deletes the old one.

## Code map

| File | What it does |
|---|---|
| `src/main.rs` | Startup, shared state, routing |
| `src/bot.rs` | Telegram handlers + pure helpers (what's in a message, prechecks, paging) |
| `src/commands.rs` | `/start /help /mine /rename /delete /storage` |
| `src/jobs.rs` | Background pipeline and queue |
| `src/media.rs` | ffmpeg/ffprobe wrappers |
| `src/youtube.rs` | YouTube message parsing + yt-dlp download |
| `src/db.rs` + `migrations/` | SQLite (sqlx), search |
| `src/text.rs` | Caption parsing, accent-insensitive search text |
| `src/storage.rs` | Storage budget + NAS-bot warning |
| `src/status.rs` | Live status messages |
| `src/config.rs` | Settings from env vars |

## Run it locally

Needs Rust, `ffmpeg` and `ffprobe`. For YouTube imports also `yt-dlp` and a JS runtime (see above).

1. Create the bot in @BotFather (see `docs/botfather.md`) and **enable inline mode** (`/setinline`).
2. `cp .env.example .env`, then put the token in `TELOXIDE_TOKEN`. `.env` is git-ignored, so never commit it.
3. `cargo run`

## Run it with Docker (Unraid)

```bash
mkdir -p data && chown 99:100 data   # the bot runs as 99:100 and must own its data folder
docker compose up -d --build
```

`compose.yaml` limits the container to 2 CPUs and 512 MB of RAM, runs it as `99:100` (Unraid's `nobody:users`), and stores everything in `./data`. CI publishes `ghcr.io/fedeparg/sound-meme-bot:latest` on every merge to `main`, so on the NAS you can `docker compose pull && docker compose up -d` without building.

The image is a multi-stage build. Dependencies are compiled in their own cached layer. ffmpeg comes as prebuilt static binaries (not compiled), and the runtime is distroless: no shell, just glibc and CA certificates.

YouTube support adds two prebuilt binaries (about 41 MB in total): the official standalone `yt-dlp_linux` (`_aarch64` on arm64), checked against the release's `SHA2-256SUMS`, and a **QuickJS-NG** JavaScript engine (~2.5 MB). Since late 2025 yt-dlp must run JavaScript to get YouTube audio. Its default runtime, Deno, is about 130 MB; QuickJS-NG does the job in a single static file, selected by `/etc/yt-dlp.conf`. The standalone yt-dlp needs a writable `/tmp` (distroless has one) and nothing else; its cache goes to `/data/.cache`. Don't run the container with a read-only `/tmp`.

## Where the token lives

Only where the bot runs. It's never in git, the Docker image (which is public) or CI.

- **NAS (production):** `/mnt/user/appdata/sound-meme-bot/.env`, next to `compose.yaml`, with `chmod 600`. If you use Unraid's Docker UI instead of compose, add `TELOXIDE_TOKEN` as a variable in the container template. Keep a copy in your password manager.
- **Mac (development):** use a **separate test bot** (a second `/newbot` in BotFather) in your local `.env`. Two copies of the bot running with the same token kick each other off Telegram's update stream.
- **Updates:** CI publishes the image, and the NAS pulls it (`docker compose pull && docker compose up -d`). Nothing has to reach into the NAS, so GitHub never needs the token.
- **Leaked token:** `/revoke` in BotFather, then update `.env`.

## Configuration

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

## Tests (and how Rust does them)

```bash
cargo test                      # everything
cargo test db::                 # only tests whose path contains "db::"
cargo test -- --nocapture       # show println! output
```

In Rust, unit tests live **in the same file** as the code, in a module at the bottom:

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

`assert!`, `assert_eq!` and `assert_ne!` fail the test with a readable diff. A test that panics fails. Tests run in parallel by default, so they must not share state. That's why DB tests each use a fresh in-memory SQLite and media tests each use their own temp dir.

What's covered:

- **Pure logic:** caption parsing, search normalization, storage math, paging, permissions, command parsing, status freshness.
- **The DB:** real SQLite in memory with the real migrations.
- **ffmpeg:** real runs on tones that ffmpeg generates itself, so there are no test files in the repo.
- **Telegram messages:** built from JSON, the same way real updates are parsed.

Talking to Telegram itself (sending, editing) isn't unit-tested. That part is kept thin on purpose.

CI (`.github/workflows/ci.yml`) runs `cargo fmt --check`, `cargo clippy -D warnings` and `cargo test` on every PR, and builds the Docker image.
