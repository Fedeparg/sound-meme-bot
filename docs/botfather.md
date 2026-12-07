# BotFather setup

Copy-paste guide, in order. Open [@BotFather](https://t.me/BotFather) and send each command, then paste the value it asks for.

## 1. Pick a name (`/newbot`)

BotFather asks for a display name first, then a username (5-32 chars, letters/digits/underscore, must end in `bot`).

Availability was checked on 2026-12-07 by fetching `https://t.me/<username>`: an unused username shows a generic "Contact @name" page, a taken one shows that account's name. This is best-effort only. **The only real check is BotFather itself**; names can also be reserved or recently released.

| # | Display name | Username | Chars | Status |
|---|--------------|----------|-------|--------|
| 1 | Bruh Box | `BruhBoxBot` | 10 | looks free |
| 2 | Bonk Board | `BonkBoardBot` | 12 | looks free |
| 3 | Earworm Depot | `EarwormDepotBot` | 15 | looks free |
| 4 | Decibel Drip | `DecibelDripBot` | 14 | looks free |
| 5 | Bleep Bloop Box | `BleepBloopBoxBot` | 16 | looks free |
| 6 | Noisy Neighbors | `NoisyNeighborsBot` | 17 | looks free |
| 7 | Meme Bells | `MemeBellsBot` | 12 | looks free |
| 8 | Waveform Fun | `WaveformFunBot` | 14 | looks free |
| 9 | Audio Bruh | `AudioBruhBot` | 12 | looks free |
| 10 | Honk Hub | `HonkHubBot` | 10 | taken |

**Recommended:** Bruh Box, `@BruhBoxBot` (short, memorable, says what it does).
**Backups:** Bonk Board, `@BonkBoardBot`, then Earworm Depot, `@EarwormDepotBot`.

If you pick a different username, replace `@BruhBoxBot` in the texts below.

## 2. `/setdescription` (max 512 chars; used 369)

Shown on the empty chat screen under "What can this bot do?".

```
Send me a voice message, audio file or video with a caption like "bruh moment #bruh #classic" and I'll turn the sound into a voice message you can reuse.

In ANY chat, type @BruhBoxBot bruh and tap a result to send that sound. One shared library for everybody. Rename or delete only your own sounds.

Soon: import from YouTube links, and duplicate detection. Try /help!
```

## 3. `/setabouttext` (max 120 chars; used 80)

Shown on the bot's profile page.

```
Shared sound-meme library. DM me a clip, then send it anywhere: @BruhBoxBot bruh
```

## 4. `/setcommands`

Paste this whole block as one message. (Limits: command 1-32 chars lowercase; description 3-256 chars; longest here is 42.) The bot also sets these itself at startup, so this is just a fallback.

```
start - Say hi and see how it works
help - What I can do (and how)
mine - List the sounds you added
rename - Rename a sound: /rename <id> <title #tags>
delete - Delete one of your sounds: /delete <id>
storage - How full the sound closet is
stats - Usage numbers (admin only)
```

## 5. `/setinline`

Choose the bot, enable inline mode, then send the placeholder (max 64 chars; used 14):

```
search sounds…
```

## 6. `/setinlinefeedback`

**Turn it on, at 100%.** It tells the bot which sound someone picked in inline
mode. That powers "your recent sounds first, then the popular ones" when you
type `@BruhBoxBot` with nothing after it, and the counts in `/stats`. With it
off, the bot still works, but those lists fall back to newest first and
`/stats` shows no sends.

## 7. `/setuserpic`

Choose the bot, then upload `assets/avatar.png` (640x640) as a photo.

## 8. Token hygiene

- BotFather gives you a token once the bot is created. Put it in `.env` as `TELOXIDE_TOKEN=...`.
- `.env` is git-ignored. Never commit the token, paste it in a chat, issue or screenshot.
- If it leaks: `/revoke` in BotFather, pick the bot, and update `.env` with the new token.
