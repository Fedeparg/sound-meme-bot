# sound-meme-bot

A Telegram bot for sound memes, written in Rust for fun and learning.

- **Add a sound:** send the bot a voice message, audio file or video. Put the title and `#tags` in the caption: `bruh moment #bruh #classic`.
- **Use a sound:** in any chat, type `@yourbot bruh` and tap a result. It's sent as a voice message.
- **One shared library.** Anyone can add sounds. You can rename or delete only your own (`/mine`, `/rename 12 new title #tags`, `/delete 12`). An optional admin can manage everything.

Coming next: duplicate detection by acoustic fingerprint, and importing a clip from a YouTube link with start and end timestamps.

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
| `src/db.rs` + `migrations/` | SQLite (sqlx), search |
| `src/text.rs` | Caption parsing, accent-insensitive search text |
| `src/storage.rs` | Storage budget + NAS-bot warning |
| `src/status.rs` | Live status messages |
| `src/config.rs` | Settings from env vars |

## Run it locally

Needs Rust, `ffmpeg` and `ffprobe`.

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
| `MAX_CLIP_SECONDS` | `20` | Longest clip accepted (uploads and, later, YouTube) |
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
