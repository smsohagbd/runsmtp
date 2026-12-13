CREATE TABLE IF NOT EXISTS tracking_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    event_id TEXT NOT NULL UNIQUE,
    event_type TEXT NOT NULL,
    email TEXT NOT NULL,
    broadcast_id TEXT,
    link TEXT,
    subject TEXT,
    occurred_at INTEGER NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_tracking_time ON tracking_events (occurred_at);
CREATE INDEX IF NOT EXISTS idx_tracking_email ON tracking_events (email, occurred_at);
CREATE INDEX IF NOT EXISTS idx_tracking_broadcast ON tracking_events (broadcast_id, occurred_at);
