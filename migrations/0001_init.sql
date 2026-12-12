CREATE TABLE IF NOT EXISTS messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    content_hash TEXT NOT NULL,
    from_addr TEXT NOT NULL,
    subject TEXT NOT NULL DEFAULT '',
    html TEXT,
    text TEXT,
    headers TEXT NOT NULL DEFAULT '{}',
    created_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_messages_hash ON messages (content_hash);

CREATE TABLE IF NOT EXISTS batches (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    content_hash TEXT NOT NULL,
    account_id INTEGER NOT NULL,
    status TEXT NOT NULL DEFAULT 'creating',
    broadcast_id TEXT,
    error TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_batches_account ON batches (account_id, status);

CREATE TABLE IF NOT EXISTS queue (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    message_id INTEGER NOT NULL REFERENCES messages (id),
    email TEXT NOT NULL,
    content_hash TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    attempts INTEGER NOT NULL DEFAULT 0,
    resend_account_id INTEGER,
    resend_contact_id TEXT,
    broadcast_id TEXT,
    batch_id INTEGER REFERENCES batches (id),
    error TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_queue_status ON queue (status, id);
CREATE UNIQUE INDEX IF NOT EXISTS idx_queue_email_hash ON queue (email, content_hash);

CREATE TABLE IF NOT EXISTS accounts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL UNIQUE,
    api_key_enc TEXT NOT NULL,
    segment_id TEXT NOT NULL,
    from_address TEXT NOT NULL,
    reply_to TEXT,
    enabled INTEGER NOT NULL DEFAULT 1,
    last_used_at INTEGER,
    cooldown_until INTEGER,
    fail_count INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
