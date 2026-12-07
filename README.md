<p align="center">
  <img src="assets/avatar.png" alt="The bot's avatar: a laughing purple speaker" width="150">
</p>

<h1 align="center">sound-meme-bot</h1>

<p align="center">
  <b>A soundboard that lives in your Telegram chats.</b><br>
  Save a clip once, then send it anywhere by typing <code>@BruhBoxBot bruh</code>.
</p>

<p align="center">
  <a href="https://t.me/BruhBoxBot"><img src="assets/try-it.svg" alt="Try it: @BruhBoxBot on Telegram" height="48"></a>
</p>

<p align="center">
  <a href="https://github.com/Fedeparg/sound-meme-bot/actions/workflows/ci.yml"><img src="https://github.com/Fedeparg/sound-meme-bot/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <img src="https://img.shields.io/badge/made%20with-Rust-B7410E?logo=rust&logoColor=white" alt="Made with Rust">
  <img src="https://img.shields.io/badge/Telegram-bot-26A5E4?logo=telegram&logoColor=white" alt="Telegram bot">
  <img src="https://img.shields.io/badge/self--hosted-Docker-2496ED?logo=docker&logoColor=white" alt="Self-hosted with Docker">
</p>

<p align="center">
  <img src="assets/demo.svg" alt="1: send the bot a voice note captioned 'bruh moment #bruh' and it replies 'Saved as sound #12'. 2: in a group chat, type '@BruhBoxBot bruh' and pick from a list of matching sounds. 3: the sound is sent to the group as a voice message." width="100%">
</p>

## What it does

| | |
|---|---|
| 🎙️ **Add anything** | Voice notes, audio files, videos. Caption them with a title and `#tags`. |
| 🔎 **Find it anywhere** | Type `@BruhBoxBot` and a few words in any chat. Accents and case don't matter. |
| ✂️ **Keep the good bit** | `0:05 0:12 bruh` keeps just those seconds. Works on forwarded voice notes too. |
| 🎬 **Grab it from YouTube** | Send a link and a start time, and the bot cuts the clip for you. |
| 👥 **One shared library** | Everyone adds, everyone uses. You can rename or delete only your own sounds. |
| ⏳ **No waiting around** | Clips are processed in the background, with a live status message. |

## Cheat sheet

Send these to [@BruhBoxBot](https://t.me/BruhBoxBot) in a private chat:

```text
bruh moment #bruh #classic       ← caption on a voice note, audio or video
0:05 0:12 bruh moment #bruh      ← caption: keep only 0:05 to 0:12
youtu.be/ID 1:23 bruh #bruh      ← YouTube: 20 s from 1:23
youtu.be/ID 1:23 1:30            ← YouTube: just 1:23 to 1:30
```

Then, in any chat: **`@BruhBoxBot bruh`** and tap a result.

| Command | |
|---|---|
| `/mine` | Your sounds |
| `/rename 12 new title #tags` | Rename one of yours (or reply to its "Saved" message) |
| `/delete 12` | Delete one of yours |
| `/storage` | How full the library is |

Clips can be up to 20 seconds. Every rule and edge case is in the
**[user guide](docs/USAGE.md)**.

## Docs

| | |
|---|---|
| 📖 [User guide](docs/USAGE.md) | Everything the bot understands: captions, trimming, YouTube, limits |
| 🛠️ [Development](docs/DEVELOPMENT.md) | How it works, running it locally, configuration, tests |
| ⏱️ [Performance](docs/PERFORMANCE.md) | Measured CPU, memory and timings per job, and what was optimised |
| 🚀 [Deploying](docs/DEPLOY.md) | The self-hosted setup: GitHub runner, secrets, rollback |
| 🤖 [BotFather setup](docs/botfather.md) | Name, description, commands and avatar for the bot |

## Run your own

Want your own copy, with its own library? Create a bot with
[@BotFather](https://t.me/BotFather), turn on inline mode (`/setinline`), then:

```bash
cp .env.example .env                  # put the token in TELOXIDE_TOKEN
mkdir -p data && chown 99:100 data    # the bot runs as 99:100
docker compose up -d --build
```

Without Docker you'll need Rust, ffmpeg and yt-dlp: see
[Development](docs/DEVELOPMENT.md#run-it-locally).

Whoever runs the bot is responsible for the sounds it stores, including clips
from YouTube: see the [note for operators](docs/USAGE.md#a-note-for-whoever-runs-the-bot).

---

<p align="center"><sub>Written in Rust, for fun and for learning.</sub></p>
