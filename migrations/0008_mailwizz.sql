CREATE TABLE mailwizz_config (
    id INTEGER PRIMARY KEY CHECK (id = 1), enabled BOOLEAN NOT NULL DEFAULT 0,
    url TEXT NOT NULL DEFAULT '', key_enc TEXT NOT NULL DEFAULT ''
);
INSERT INTO mailwizz_config (id) VALUES (1);
CREATE TABLE mailwizz_forwarded (event_id TEXT PRIMARY KEY, claimed_at INTEGER NOT NULL, done BOOLEAN NOT NULL DEFAULT 0);
