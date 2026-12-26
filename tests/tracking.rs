use resend_relay::{
    db,
    tracking::{self, MessageTime, Query, Source},
};
use tempfile::tempdir;

async fn record_event(
    pool: &sqlx::SqlitePool,
    event_id: &str,
    event_type: &str,
    email: &str,
    link: Option<&str>,
    source: &str,
    occurred_at: i64,
) {
    if event_type == "email.opened" || event_type == "email.clicked" {
        sqlx::query("INSERT OR IGNORE INTO tracking_event_messages(event_id,email_id) VALUES(?,?)")
            .bind(event_id)
            .bind(email)
            .execute(pool)
            .await
            .unwrap();
    }
    tracking::record(
        pool,
        &tracking::Event {
            event_id,
            event_type,
            email,
            broadcast_id: Some("broadcast-1"),
            link,
            subject: Some("hello"),
            occurred_at,
            count: 1,
            source,
        },
    )
    .await
    .unwrap();
}

async fn store(
    pool: &sqlx::SqlitePool,
    event_id: &str,
    event_type: &str,
    email: &str,
    link: Option<&str>,
) {
    tracking::record_message_time(pool, email, MessageTime::Sent, resend_relay::now() - 60)
        .await
        .unwrap();
    record_event(
        pool,
        event_id,
        event_type,
        email,
        link,
        "webhook",
        resend_relay::now(),
    )
    .await;
}

fn main_query() -> Query {
    Query::new(tracking::Range::Daily)
}

/// A UTC minute boundary a few minutes in the past, so "same minute" and
/// "next minute" events are deterministic regardless of the current second.
fn base_minute() -> i64 {
    let now = resend_relay::now();
    (now / 60) * 60 - 600
}

#[tokio::test]
async fn late_sent_webhook_excludes_same_minute_open() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();
    let t = base_minute();
    for (id, at) in [("instant", t), ("same-minute", t + 30), ("later", t + 60)] {
        record_event(
            &pool,
            id,
            "email.opened",
            "a@example.com",
            None,
            "webhook",
            at,
        )
        .await;
    }
    assert_eq!(
        tracking::summary(&pool, &Query::new(tracking::Range::Weekly))
            .await
            .unwrap()
            .opens,
        0
    );
    tracking::record_message_time(&pool, "a@example.com", MessageTime::Sent, t)
        .await
        .unwrap();
    assert_eq!(
        tracking::summary(&pool, &Query::new(tracking::Range::Weekly))
            .await
            .unwrap()
            .opens,
        1
    );
}

#[tokio::test]
async fn same_minute_open_as_delivery_is_excluded() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();
    let t = base_minute();
    tracking::record_message_time(&pool, "a@example.com", MessageTime::Sent, t - 10)
        .await
        .unwrap();
    tracking::record_message_time(&pool, "a@example.com", MessageTime::Delivered, t)
        .await
        .unwrap();

    for (id, at) in [
        ("before", t - 1),
        ("bot", t),
        ("same-minute", t + 30),
        ("real", t + 60),
    ] {
        record_event(
            &pool,
            id,
            "email.opened",
            "a@example.com",
            None,
            "webhook",
            at,
        )
        .await;
    }

    let summary = tracking::summary(&pool, &Query::new(tracking::Range::Weekly))
        .await
        .unwrap();
    assert_eq!(summary.opens, 1);
    assert_eq!(summary.unique_opens, 1);
}

#[tokio::test]
async fn delivered_time_is_used_over_sent_time() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();
    let t = base_minute();
    tracking::record_message_time(&pool, "a@example.com", MessageTime::Sent, t - 30)
        .await
        .unwrap();
    tracking::record_message_time(&pool, "a@example.com", MessageTime::Delivered, t)
        .await
        .unwrap();

    // Between sent and delivered: still before delivery, so not real.
    record_event(
        &pool,
        "between",
        "email.opened",
        "a@example.com",
        None,
        "webhook",
        t - 5,
    )
    .await;
    assert_eq!(
        tracking::summary(&pool, &Query::new(tracking::Range::Weekly))
            .await
            .unwrap()
            .opens,
        0
    );

    // Same minute as delivery: still a bot open.
    record_event(
        &pool,
        "same-minute",
        "email.opened",
        "a@example.com",
        None,
        "webhook",
        t + 30,
    )
    .await;
    assert_eq!(
        tracking::summary(&pool, &Query::new(tracking::Range::Weekly))
            .await
            .unwrap()
            .opens,
        0
    );

    record_event(
        &pool,
        "after",
        "email.opened",
        "a@example.com",
        None,
        "webhook",
        t + 60,
    )
    .await;
    assert_eq!(
        tracking::summary(&pool, &Query::new(tracking::Range::Weekly))
            .await
            .unwrap()
            .opens,
        1
    );
}

#[tokio::test]
async fn without_delivered_same_minute_as_sent_is_excluded() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();
    let t = base_minute();
    tracking::record_message_time(&pool, "a@example.com", MessageTime::Sent, t + 10)
        .await
        .unwrap();
    for (id, at) in [("same-minute", t + 30), ("next-minute", t + 60)] {
        record_event(
            &pool,
            id,
            "email.opened",
            "a@example.com",
            None,
            "webhook",
            at,
        )
        .await;
    }
    assert_eq!(
        tracking::summary(&pool, &Query::new(tracking::Range::Weekly))
            .await
            .unwrap()
            .opens,
        1
    );
}

#[tokio::test]
async fn same_minute_click_as_delivery_is_excluded() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();
    let t = base_minute();
    tracking::record_message_time(&pool, "a@example.com", MessageTime::Delivered, t)
        .await
        .unwrap();

    for (id, at) in [("bot", t), ("same-minute", t + 30), ("real", t + 60)] {
        record_event(
            &pool,
            id,
            "email.clicked",
            "a@example.com",
            Some("https://example.com/a"),
            "webhook",
            at,
        )
        .await;
    }

    let query = Query::new(tracking::Range::Weekly);
    assert_eq!(tracking::summary(&pool, &query).await.unwrap().clicks, 1);
    let links = tracking::links(&pool, &query, 1, 20).await.unwrap();
    assert_eq!(links.total, 1);
    assert_eq!(links.items[0].clicks, 1);
    assert_eq!(links.items[0].unique_clicks, 1);
}

#[tokio::test]
async fn main_tracking_is_separate_from_resend_history() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();
    let t = base_minute();
    tracking::record_message_time(&pool, "a@example.com", MessageTime::Delivered, t)
        .await
        .unwrap();
    record_event(
        &pool,
        "live-open",
        "email.opened",
        "a@example.com",
        None,
        "webhook",
        t + 60,
    )
    .await;
    record_event(
        &pool,
        "resend:bc:opened:a@example.com",
        "email.opened",
        "a@example.com",
        None,
        "resend",
        t,
    )
    .await;
    record_event(
        &pool,
        "resend:bc:clicked:b@example.com",
        "email.clicked",
        "b@example.com",
        Some("https://example.com/x"),
        "resend",
        t,
    )
    .await;

    let main = Query::new(tracking::Range::Weekly);
    let main_summary = tracking::summary(&pool, &main).await.unwrap();
    assert_eq!(main_summary.opens, 1);
    assert_eq!(main_summary.clicks, 0);
    assert_eq!(main_summary.unique_opens, 1);
    assert_eq!(
        tracking::contacts(&pool, &main, 1, 20).await.unwrap().total,
        1
    );

    let history = Query::new(tracking::Range::Weekly).with_source(Source::Resend);
    let history_summary = tracking::summary(&pool, &history).await.unwrap();
    assert_eq!(history_summary.opens, 1);
    assert_eq!(history_summary.clicks, 1);
    assert_eq!(history_summary.unique_opens, 1);
    assert_eq!(history_summary.unique_clicks, 1);
    let contacts = tracking::contacts(&pool, &history, 1, 20).await.unwrap();
    assert_eq!(contacts.total, 2);
    let links = tracking::links(&pool, &history, 1, 20).await.unwrap();
    assert_eq!(links.total, 1);
    assert_eq!(links.items[0].link, "https://example.com/x");
    assert_eq!(links.items[0].clicks, 1);
}

#[tokio::test]
async fn date_range_filters_by_inclusive_days() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();
    let day = 1_767_225_600i64; // 2026-01-01T00:00:00Z
    let next = day + 86_400;
    for (id, at) in [
        ("start", day),
        ("end", next - 1),
        ("next-day", next),
        ("day-before", day - 1),
    ] {
        tracking::record_message_time(&pool, "a@example.com", MessageTime::Sent, at - 60)
            .await
            .unwrap();
        record_event(
            &pool,
            id,
            "email.clicked",
            "a@example.com",
            Some("https://example.com/a"),
            "webhook",
            at,
        )
        .await;
    }

    let query =
        Query::new(tracking::Range::Daily).with_dates(Some("2026-01-01"), Some("2026-01-01"));
    let summary = tracking::summary(&pool, &query).await.unwrap();
    assert_eq!(summary.clicks, 2);

    let query =
        Query::new(tracking::Range::Daily).with_dates(Some("2026-01-02"), Some("2026-01-02"));
    let summary = tracking::summary(&pool, &query).await.unwrap();
    assert_eq!(summary.clicks, 1);
}

#[tokio::test]
async fn aggregates_opens_clicks_and_links() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();

    store(&pool, "e1", "email.opened", "a@example.com", None).await;
    store(&pool, "e2", "email.opened", "a@example.com", None).await;
    store(
        &pool,
        "e3",
        "email.clicked",
        "a@example.com",
        Some("https://example.com/a"),
    )
    .await;
    store(&pool, "e4", "email.opened", "b@example.com", None).await;
    store(&pool, "e5", "email.clicked", "b@example.com", None).await;
    // Duplicate delivery of the same event must be ignored.
    store(&pool, "e1", "email.opened", "a@example.com", None).await;

    let summary = tracking::summary(&pool, &main_query()).await.unwrap();
    assert_eq!(summary.opens, 3);
    assert_eq!(summary.clicks, 2);
    assert_eq!(summary.unique_opens, 2);
    assert_eq!(summary.unique_clicks, 2);

    let page = tracking::contacts(&pool, &main_query(), 1, 20)
        .await
        .unwrap();
    assert_eq!(page.total, 2);

    let a = page
        .items
        .iter()
        .find(|contact| contact.email == "a@example.com")
        .unwrap();
    assert_eq!(a.opens, 2);
    assert_eq!(a.clicks, 1);
    assert_eq!(a.links, vec!["https://example.com/a".to_string()]);

    let b = page
        .items
        .iter()
        .find(|contact| contact.email == "b@example.com")
        .unwrap();
    assert_eq!(b.opens, 1);
    assert_eq!(b.clicks, 1);
    assert!(b.links.is_empty(), "click without a link shows as no link");

    pool.close().await;
}

#[tokio::test]
async fn bounces_and_complaints_are_tracked_and_exported() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();
    let now = resend_relay::now();

    record_event(
        &pool,
        "b1",
        "email.bounced",
        "a@example.com",
        None,
        "webhook",
        now,
    )
    .await;
    record_event(
        &pool,
        "c1",
        "email.complained",
        "a@example.com",
        None,
        "webhook",
        now,
    )
    .await;

    let summary = tracking::summary(&pool, &main_query()).await.unwrap();
    assert_eq!(summary.bounces, 1);
    assert_eq!(summary.complaints, 1);

    let contacts = tracking::contacts(&pool, &main_query(), 1, 20)
        .await
        .unwrap();
    let a = contacts
        .items
        .iter()
        .find(|contact| contact.email == "a@example.com")
        .unwrap();
    assert_eq!(a.bounced, 1);
    assert_eq!(a.complained, 1);

    let csv = tracking::export_csv(&pool, &main_query()).await.unwrap();
    let mut lines = csv.lines();
    assert_eq!(
        lines.next().unwrap(),
        "email,opens,clicks,bounced,complained,last_event,clicked_links"
    );
    let row = lines.next().unwrap();
    assert!(row.starts_with("a@example.com,0,0,1,1,"));
}

#[tokio::test]
async fn link_tracking_aggregates_and_exports() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();

    store(
        &pool,
        "c1",
        "email.clicked",
        "a@example.com",
        Some("https://example.com/one"),
    )
    .await;
    store(
        &pool,
        "c2",
        "email.clicked",
        "a@example.com",
        Some("https://example.com/one"),
    )
    .await;
    store(
        &pool,
        "c3",
        "email.clicked",
        "b@example.com",
        Some("https://example.com/one"),
    )
    .await;
    store(
        &pool,
        "c4",
        "email.clicked",
        "a@example.com",
        Some("https://example.com/two"),
    )
    .await;

    let page = tracking::links(&pool, &main_query(), 1, 20).await.unwrap();
    assert_eq!(page.total, 2);
    let one = page
        .items
        .iter()
        .find(|row| row.link == "https://example.com/one")
        .unwrap();
    assert_eq!(one.clicks, 3);
    assert_eq!(one.unique_clicks, 2);
    let two = page
        .items
        .iter()
        .find(|row| row.link == "https://example.com/two")
        .unwrap();
    assert_eq!(two.clicks, 1);
    assert_eq!(two.unique_clicks, 1);

    let csv = tracking::export_links_csv(&pool, &main_query())
        .await
        .unwrap();
    let mut lines = csv.lines();
    assert_eq!(
        lines.next().unwrap(),
        "link,clicks,unique_clicks,last_click"
    );
    assert!(lines.any(|line| line.starts_with("https://example.com/one,3,2,")));

    let contacts_csv = tracking::export_csv(&pool, &main_query()).await.unwrap();
    assert!(contacts_csv
        .starts_with("email,opens,clicks,bounced,complained,last_event,clicked_links\n"));
}

#[tokio::test]
async fn contact_list_is_paginated() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();

    for index in 0..25 {
        store(
            &pool,
            &format!("p{index}"),
            "email.opened",
            &format!("user{index}@example.com"),
            None,
        )
        .await;
    }

    let first = tracking::contacts(&pool, &main_query(), 1, 20)
        .await
        .unwrap();
    assert_eq!(first.total, 25);
    assert_eq!(first.items.len(), 20);

    let second = tracking::contacts(&pool, &main_query(), 2, 20)
        .await
        .unwrap();
    assert_eq!(second.items.len(), 5);

    pool.close().await;
}

#[tokio::test]
async fn backfills_historical_recipients_from_resend() {
    use resend_relay::{config::ResendConfig, resend::client::ResendClient};
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/broadcasts/b1/recipients"))
        .and(query_param("type", "opened"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "list",
            "has_more": false,
            "data": [{ "id": "o1", "email": "a@example.com", "count": 3 }]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/broadcasts/b1/recipients"))
        .and(query_param("type", "clicked"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "list",
            "has_more": false,
            "data": [
                {
                    "id": "c1",
                    "email": "a@example.com",
                    "count": 2,
                    "clicked_links": [{ "url": "https://example.com/x", "clicks": 2 }]
                },
                { "id": "c2", "email": "b@example.com", "count": 1, "clicked_links": [] }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/broadcasts/b1/recipients"))
        .and(query_param("type", "bounced"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "list",
            "has_more": false,
            "data": [{ "id": "b1", "email": "a@example.com", "bounce_type": "permanent" }]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/broadcasts/b1/recipients"))
        .and(query_param("type", "complained"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "list",
            "has_more": false,
            "data": [{ "id": "m1", "email": "b@example.com" }]
        })))
        .mount(&server)
        .await;

    let client = ResendClient::new(
        &ResendConfig {
            base_url: server.uri(),
            min_interval_ms: 0,
            inject_unsubscribe: true,
            webhook_secret: String::new(),
        },
        &reqwest::Client::new(),
        "re_test_key".to_string(),
        "segment-1".to_string(),
    );

    let occurred_at = resend_relay::now();
    let stored = tracking::sync_broadcast(&pool, &client, "b1", occurred_at)
        .await
        .unwrap();
    assert_eq!(stored, 5);

    // Re-running must not double count.
    tracking::sync_broadcast(&pool, &client, "b1", occurred_at)
        .await
        .unwrap();

    // Resend history never leaks into main tracking.
    let main = tracking::summary(&pool, &Query::new(tracking::Range::Daily))
        .await
        .unwrap();
    assert_eq!(main.opens, 0);
    assert_eq!(main.clicks, 0);
    assert_eq!(main.bounces, 0);
    assert_eq!(main.complaints, 0);

    let history = Query::new(tracking::Range::Daily).with_source(Source::Resend);
    let summary = tracking::summary(&pool, &history).await.unwrap();
    assert_eq!(summary.opens, 3);
    assert_eq!(summary.clicks, 3);
    assert_eq!(summary.bounces, 1);
    assert_eq!(summary.complaints, 1);
    assert_eq!(summary.unique_opens, 1);
    assert_eq!(summary.unique_clicks, 2);

    let contacts = tracking::contacts(&pool, &history, 1, 20).await.unwrap();
    let a = contacts
        .items
        .iter()
        .find(|contact| contact.email == "a@example.com")
        .unwrap();
    assert_eq!(a.links, vec!["https://example.com/x".to_string()]);
    assert_eq!(a.bounced, 1);
    let b = contacts
        .items
        .iter()
        .find(|contact| contact.email == "b@example.com")
        .unwrap();
    assert!(b.links.is_empty());
    assert_eq!(b.complained, 1);

    pool.close().await;
}
