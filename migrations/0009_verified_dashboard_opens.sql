CREATE TABLE tracking_sent_times (email_id TEXT PRIMARY KEY, sent_at INTEGER NOT NULL);
CREATE TABLE tracking_open_messages (event_id TEXT PRIMARY KEY, email_id TEXT NOT NULL);
CREATE VIEW dashboard_tracking_events AS
SELECT e.* FROM tracking_events e
WHERE e.event_type != 'email.opened' OR EXISTS (
    SELECT 1 FROM tracking_open_messages o JOIN tracking_sent_times s USING (email_id)
    WHERE o.event_id=e.event_id AND e.occurred_at > s.sent_at
);
