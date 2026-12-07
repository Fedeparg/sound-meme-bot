# Using the bot

Everything [@BruhBoxBot](https://t.me/BruhBoxBot) can do, with the exact
syntax. The short version is in the [README](../README.md); `/help` in the bot
shows the essentials too. If you run your own copy, use its username instead.

- [Add a sound](#add-a-sound)
- [Find and send a sound](#find-and-send-a-sound)
- [Manage your sounds](#manage-your-sounds)
- [Keep only part of an upload](#keep-only-part-of-an-upload)
- [Add a sound from YouTube](#add-a-sound-from-youtube)
- [Add many sounds at once](#add-many-sounds-at-once)
- [Limits and duplicates](#limits-and-duplicates)
- [When a sound already exists](#when-a-sound-already-exists)
- [Usage numbers](#usage-numbers)
- [A note for whoever runs the bot](#a-note-for-whoever-runs-the-bot)

## Add a sound

Send the bot, in a private chat, a **voice message, audio file, video, round
video message or file**. Put the title and `#tags` in the caption:

```
bruh moment #bruh #classic
```

- The title is everything that isn't a tag, up to 64 characters.
- With only tags (`#wow #epic`), the tags become the title (`wow epic`).
- With no caption, the bot uses the song title or the file name. A voice
  message has neither, so it's saved as `untitled`: rename it afterwards.
- The bot answers with a status message that it keeps updated, then
  **"✅ Saved as sound #12"**. Reply to that message with a new title and tags
  to rename the sound.

## Find and send a sound

In **any** chat, type the bot's username and a few words:

```
@BruhBoxBot bruh
```

Tap a result and it's sent as a voice message, as if you'd recorded it.

- Every word must match, in the title or the tags, in any order.
- Case and accents don't matter: `cancion` finds `Canción`.
- Newest sounds come first. Scroll the results to load more (50 at a time).
- **With nothing typed**, you get one short list: the 5 sounds you sent most
  recently, then the 5 most sent by everyone in the last 8 hours (updated once
  an hour), topped up with the newest sounds.

## Manage your sounds

| Command | What it does |
|---|---|
| `/mine` | Lists the sounds you added, with their numbers |
| `/rename 12 new title #tags` | Renames sound 12 |
| `/delete 12` | Deletes sound 12 |
| `/storage` | Shows how much of the storage budget is used |
| `/stats` | Usage numbers (admin only, see [below](#usage-numbers)) |
| `/help` | Shows the how-to |

The library is shared: anyone can add sounds and everyone can use them. You
can rename or delete **only your own** sounds. Whoever runs the bot can set an
admin (`ADMIN_ID`) who can manage all of them.

## Add many sounds at once

Name the files like captions, with the title then `#tags`, for example
`vine boom #boom #classic.mp3`. Then select them all in Telegram Desktop and
drop them into the chat with no caption. Each file's name becomes its title
and tags, with underscores read as spaces, so `vine_boom_#boom.mp3` works too.
An audio file's own title tag (ID3) is used instead of the file name when it
has one.

Most people can have 3 files processing at a time. The admin can queue up to
200, so a whole folder just waits its turn. The bot paces its messages to
Telegram's rate limits, so a big batch takes a while but nothing is lost.

## Keep only part of an upload

Voice notes, audio files and videos can be trimmed. Put a start time, an
optional end time, then the title and `#tags`:

```
0:05 0:12 bruh moment #bruh     → keeps 0:05 to 0:12
0:05 bruh                       → keeps 20 s from 0:05
bruh                            → keeps the whole file
```

- **Times** can be `83`, `1:23` or `1:02:03`, with optional decimals
  (`1:23.5`). After a colon, minutes and seconds take two digits and stay below
  60, so `1:5` is rejected instead of guessed. `1:23-1:30`, `1:23 - 1:30` and
  `1:23 to 1:30` all work.
- **Forwarded voice notes:** Telegram can't add a caption when you forward. So
  forward the voice note to the bot, then **reply to it** with
  `0:05 0:12 bruh #bruh` (or just a title).
- **Too long?** A file over the limit with no times gets a hint to reply with
  the part you want. With times, only the kept part must fit, so a 3-minute
  recording is fine if you keep 12 s of it.
- **Past the end:** an end time after the end of the file is clamped. A start
  time after it is an error.

**When does a leading number count as a time?** A title can start with a
number, so the rule is:

| Text | Meaning |
|---|---|
| `0:05 bruh`, `1:02:03 x`, `0:05-0:12 x` | times (a colon or an `a-b` range always counts) |
| `5`, `12.5` (nothing else) | start time |
| `5 12 bruh`, `5 0:12 x`, `5 - 12 x` | start and end |
| `300 spartans #epic`, `5 minutes of silence`, `3.5 stars` | titles: a plain number followed by a word is not a time |
| `1:5 title` | an error: a malformed colon time is never quietly read as a title |

Two traps: a lone number such as `1917` is a start time. And after a start, the
next number is read as the end, so `0:05 300 spartans` means 0:05 to 5:00, which
is too long. Write `0:05 0:12 300 spartans` instead.

## Add a sound from YouTube

Send the bot the link, a start time, and optionally an end time, title and
`#tags`:

```
youtu.be/dQw4w9WgXcQ 0:43                         → 20 s from 0:43
youtu.be/dQw4w9WgXcQ 0:43 0:50 bruh moment #bruh  → just 0:43 to 0:50
youtu.be/dQw4w9WgXcQ?t=43                         → uses the link's own timestamp
```

- **Times** work as in [trimming](#keep-only-part-of-an-upload).
- **No end time:** the clip is 20 s long, or shorter if the video ends first.
- **Start in the link:** `?t=83`, `?t=1m23s`, `&start=83` and `#t=83` work. A
  time typed after the link wins over the link's own.
- **Links:** `youtu.be`, `youtube.com/watch`, `/shorts/`, `/embed/`, `/live/`,
  `m.` and `music.` hosts, with or without `https://`. Playlist parameters are
  ignored: it's always one video.
- **No title?** The video's own title is used.
- When a link can't be used, the bot replies with this same how-to.

## Limits and duplicates

- **Length:** clips can be up to 20 s (the operator can change this with
  `MAX_CLIP_SECONDS`). The real length is checked again after downloading.
- **File size:** Telegram lets bots download files up to 20 MB.
- **Queue:** a couple of files are processed at once and the rest wait their
  turn, with a live status message. Each person can have 3 files processing at
  a time (the admin, 200).
- **Restarts:** the bot restarts when it is updated. Files that were waiting
  or being processed are not lost: the status changes to "🔄 The bot
  restarted. Picking your file up again…" and it carries on. If the bot stops
  on the same file 3 times in a row, it gives up and asks you to send it again
  later.
- **Storage budget:** the bot refuses new sounds once its storage is full.
- **Duplicates:** the same file is saved once; sending it again points you to
  the existing sound, and sending it again while the first is still queued
  gets "already in the queue". Different slices of one voice note are different sounds,
  and the same YouTube video with the same start and end is one sound.
  Different files that *sound* the same are handled below.

## When a sound already exists

The bot listens to every new sound and compares it with all the saved ones, so
the same meme doesn't end up in the library five times (a voice note, an MP3
of it and a YouTube clip of it all sound alike to the bot). It is not a
filter: **you always get the last word on your own sound.**

If your new sound is very similar to one or more saved sounds, the bot:

1. sends you the existing sound(s) (up to 3, marked "almost identical", "very
   similar" or "similar"), so you can listen to them;
2. sends your new sound with two buttons: **✅ Keep mine** (it is saved like
   any other) or **🗑️ Discard** (it is deleted, and so is its message in
   the chat: it was never added to the library);
3. reminds you, politely, that one person runs this bot on their own computer
   and storage, so please don't re-add sounds that already exist.

Good to know:

- Only you can press the buttons on your sound, and they can only keep or
  discard *your new one*. Nobody can replace or delete a sound that someone
  else added (you can still `/rename` and `/delete` your own).
- The question stays open for 24 hours, even if the bot restarts. After that
  the sound is discarded. You can have 5 questions open at once.
- It recognises the same sound re-encoded (voice note, MP3, AAC...), louder or
  quieter, with a bit of noise, with silence added or trimmed, or a piece cut
  out of a longer clip. It does **not** recognise a sound that was sped up or
  slowed down, pitch-shifted, or a different recording or voice of the same
  words. Very short or noisy effects (an explosion, a bass boom) may not have
  enough to compare, so they are saved without a question.
- Sending the *exact same file* again is not a question: it points you to the
  existing sound, as before.

## Usage numbers

`/stats` (admin only) shows:
- the library size and how many people added to it;
- sounds added and sent today, this week and in the last 30 days;
- how many people sent sounds this week, and this week's top 5;
- average and slowest processing times, failures and their most common
  reasons, and files turned away (duplicates, queue limit).

Sends are counted only with BotFather's `/setinlinefeedback` turned on
([botfather.md](botfather.md#6-setinlinefeedback)). Usage history is kept for
30 days.

## A note for whoever runs the bot

Anyone who can message the bot can make it fetch audio from YouTube, so the
**operator is responsible** for what the bot stores and shares. Short clips
suit memes, but that isn't a licence, and YouTube's terms restrict
downloading. Keep the bot for people you trust, use `/delete` (or an admin) to
remove anything that shouldn't be there, and don't make it public if that
worries you.
