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
          AND CAST(e.occurred_at / 60 AS INTEGER)
              > CAST(COALESCE(t.delivered_at, t.sent_at) / 60 AS INTEGER)
    )
  );
