-- Acoustic fingerprints (see src/fingerprint.rs): one row per sound.
--   landmarks: the sorted landmarks as 8-byte little-endian integers. An empty
--              blob means "decoded fine, nothing to fingerprint" (silence, a
--              file that no longer exists): it is kept so the backfill does
--              not retry it on every start.
--   version:   fingerprint::VERSION when it was computed. A newer algorithm
--              makes the backfill recompute older rows.
-- Deleting a sound deletes its fingerprint (foreign keys are on in SQLite via sqlx).
CREATE TABLE fingerprints (
    sound_id  INTEGER PRIMARY KEY REFERENCES sounds (id) ON DELETE CASCADE,
    version   INTEGER NOT NULL,
    landmarks BLOB    NOT NULL
);

-- The same landmarks, one row each, ordered by hash: an inverted index. To
-- find sounds that resemble a new clip, look up only the new clip's hashes
-- (a few hundred b-tree lookups) instead of reading every stored fingerprint.
-- Always written in the same transaction as the blob above, which stays the
-- source of truth (the index only picks candidates; the blob is compared).
--   frame: when in the sound the landmark occurs (16 ms steps).
CREATE TABLE landmark_index (
    hash     INTEGER NOT NULL,
    sound_id INTEGER NOT NULL REFERENCES sounds (id) ON DELETE CASCADE,
    frame    INTEGER NOT NULL,
    PRIMARY KEY (hash, sound_id, frame)
) WITHOUT ROWID;

-- So that deleting or re-fingerprinting one sound finds its rows without
-- scanning the whole index.
CREATE INDEX idx_landmark_index_sound ON landmark_index (sound_id);

-- A new sound that sounds a lot like a saved one waits here until its owner
-- picks "Keep mine" or "Discard". The audio file waits in DATA_DIR/pending/.
-- Rows live in the database (not in memory) so a restart or a deploy in the
-- middle of the wait loses nothing.
CREATE TABLE pending_sounds (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_id          INTEGER NOT NULL,  -- where the question was asked...
    message_id       INTEGER NOT NULL,  -- ...and the message holding the buttons
    added_by         INTEGER NOT NULL,  -- only this Telegram user may answer
    title            TEXT    NOT NULL,
    tags             TEXT    NOT NULL DEFAULT '',  -- space-separated, like sounds.tags
    voice_file_id    TEXT    NOT NULL,
    voice_unique_id  TEXT    NOT NULL,
    source_unique_id TEXT    NOT NULL UNIQUE,      -- same file twice: refused
    original_bytes   INTEGER NOT NULL,
    duration_secs    REAL    NOT NULL,
    landmarks        BLOB    NOT NULL,
    created_at       TEXT    NOT NULL DEFAULT (datetime('now'))
);

CREATE INDEX idx_pending_user ON pending_sounds (added_by);
