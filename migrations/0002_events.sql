-- Usage events: one row per thing that happened. Powers "your recent sounds
-- first, then the popular ones" in inline mode, and the admin's /stats.
--   sent     a user picked a sound in inline mode (needs /setinlinefeedback)
--   added    a sound was saved (ms = how long processing took)
--   failed   processing failed (detail = the reason shown, or "internal")
--   refused  turned away before processing (detail = "duplicate" or "limit")
-- sound_id is not a foreign key on purpose: deleting a sound keeps its
-- history (queries join with `sounds`, so deleted sounds drop out).
CREATE TABLE events (
    id       INTEGER PRIMARY KEY,
    at       INTEGER NOT NULL,   -- unix seconds
    kind     TEXT    NOT NULL,
    user_id  INTEGER NOT NULL,   -- Telegram user id
    sound_id INTEGER,
    ms       INTEGER,
    detail   TEXT
);

-- "My recent sounds" and per-kind counts over a time window.
CREATE INDEX idx_events_user_kind_at ON events (user_id, kind, at);
CREATE INDEX idx_events_kind_at ON events (kind, at);
-- Popularity: sends per sound.
CREATE INDEX idx_events_kind_sound ON events (kind, sound_id);
