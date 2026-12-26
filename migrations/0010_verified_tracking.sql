ALTER TABLE tracking_events ADD COLUMN source TEXT NOT NULL DEFAULT 'webhook';
UPDATE tracking_events SET source = 'resend' WHERE event_id LIKE 'resend:%';

CREATE TABLE IF NOT EXISTS tracking_message_times (
    email_id TEXT PRIMARY KEY,
    sent_at INTEGER,
    delivered_at INTEGER
);
INSERT OR IGNORE INTO tracking_message_times (email_id, sent_at)
SELECT email_id, sent_at FROM tracking_sent_times;
DROP TABLE IF EXISTS tracking_sent_times;

CREATE TABLE IF NOT EXISTS tracking_event_messages (
    event_id TEXT PRIMARY KEY,
    email_id TEXT NOT NULL
);
INSERT OR IGNORE INTO tracking_event_messages (event_id, email_id)
SELECT event_id, email_id FROM tracking_open_messages;
DROP TABLE IF EXISTS tracking_open_messages;

DROP VIEW IF EXISTS dashboard_tracking_events;
CREATE VIEW dashboard_tracking_events AS
SELECT e.* FROM tracking_events e
WHERE e.source = 'webhook'
  AND (
    e.event_type NOT IN ('email.opened', 'email.clicked')
    OR EXISTS (
        SELECT 1
        FROM tracking_event_messages m
        JOIN tracking_message_times t ON t.email_id = m.email_id
        WHERE m.event_id = e.event_id
          AND COALESCE(t.delivered_at, t.sent_at) IS NOT NULL
          AND e.occurred_at > COALESCE(t.delivered_at, t.sent_at)
    )
  );
