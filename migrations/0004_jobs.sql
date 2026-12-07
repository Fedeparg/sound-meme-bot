-- Sounds the bot has accepted but not finished (see src/persist.rs). A row is
-- written before the job starts and deleted when it ends: saved (in the same
-- transaction as the sound), failed, refused, or given up. A restart (deploy,
-- crash, power cut) leaves the row here, and the next start runs the job again
-- from the beginning.
CREATE TABLE jobs (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_id           INTEGER NOT NULL,
    user_id           INTEGER NOT NULL,
    message_id        INTEGER NOT NULL,  -- the user's message with the file or link
    -- Where the audio comes from:
    --   'telegram': file_id (+ is_voice), and start_ms/end_ms if only a slice was asked for
    --   'youtube':  video_id, start_ms and end_ms
    kind              TEXT    NOT NULL CHECK (kind IN ('telegram', 'youtube')),
    file_id           TEXT,
    is_voice          INTEGER NOT NULL DEFAULT 0,
    video_id          TEXT,
    start_ms          INTEGER,
    end_ms            INTEGER,
    -- Same file (or same video and times) queued twice: refused. Also guards
    -- against Telegram delivering the same message again after a crash.
    source_unique_id  TEXT    NOT NULL UNIQUE,
    title             TEXT,              -- NULL: no caption, use the fallback
    tags              TEXT    NOT NULL DEFAULT '',  -- space-separated, like sounds.tags
    fallback_title    TEXT,
    status_message_id INTEGER,           -- the live status, edited on resume
    voice_message_id  INTEGER,           -- a voice sent but not saved yet, deleted on resume
    -- How many times the job got a processing slot and started. A job that
    -- keeps killing the bot is given up after a few, instead of looping on
    -- every start. Waiting in the queue does not count.
    attempts          INTEGER NOT NULL DEFAULT 0,
    created_at        TEXT    NOT NULL DEFAULT (datetime('now'))
);
