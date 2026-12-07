-- One row per sound. The audio itself: Telegram hosts the voice version
-- (voice_file_id), and we keep the original audio stream on disk (original_path).
CREATE TABLE sounds (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    title            TEXT    NOT NULL,
    tags             TEXT    NOT NULL DEFAULT '',  -- space-separated, lowercase, no '#'
    search_text      TEXT    NOT NULL,             -- normalized title + tags (see text.rs)
    voice_file_id    TEXT    NOT NULL,             -- for InlineQueryResultCachedVoice (bot-specific)
    voice_unique_id  TEXT    NOT NULL,
    source_unique_id TEXT    NOT NULL UNIQUE,      -- file_unique_id of what the user sent: exact-dup check
    original_path    TEXT    NOT NULL,             -- relative to DATA_DIR
    original_bytes   INTEGER NOT NULL,
    duration_secs    REAL    NOT NULL,
    added_by         INTEGER NOT NULL,             -- Telegram user id
    created_at       TEXT    NOT NULL DEFAULT (datetime('now'))
);

CREATE INDEX idx_sounds_voice_unique ON sounds (voice_unique_id);
