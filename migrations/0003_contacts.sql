CREATE TABLE IF NOT EXISTS contacts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    contact_id TEXT NOT NULL,
    email TEXT NOT NULL,
    segment_id TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    removed_at INTEGER,
    deleted_at INTEGER
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_contacts_account_contact
    ON contacts (account_id, contact_id);

CREATE INDEX IF NOT EXISTS idx_contacts_prune
    ON contacts (account_id, deleted_at, removed_at, id);
