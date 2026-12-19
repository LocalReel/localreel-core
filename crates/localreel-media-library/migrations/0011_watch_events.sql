-- Watch history: one row per viewing, written only when the history extension is
-- installed and the person has agreed to record.
--
-- `event_id` is the phone's stable id for one viewing and carries the idempotency:
-- a retried write after a network drop must not create a second row.
CREATE TABLE IF NOT EXISTS watch_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id INTEGER NOT NULL,
    event_id TEXT NOT NULL,
    media_id INTEGER NOT NULL,
    work_id TEXT,
    episode INTEGER,
    position REAL NOT NULL DEFAULT 0,
    duration REAL NOT NULL DEFAULT 0,
    watched_at INTEGER NOT NULL,
    UNIQUE (user_id, event_id)
);

CREATE INDEX IF NOT EXISTS idx_watch_events_user_time
    ON watch_events (user_id, watched_at DESC, id DESC);

CREATE INDEX IF NOT EXISTS idx_watch_events_media
    ON watch_events (user_id, media_id);
