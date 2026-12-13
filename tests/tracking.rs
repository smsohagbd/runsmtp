use resend_relay::{db, tracking};
use tempfile::tempdir;

async fn store(
    pool: &sqlx::SqlitePool,
    event_id: &str,
    event_type: &str,
    email: &str,
    link: Option<&str>,
) {
    tracking::record(
        pool,
        &tracking::Event {
            event_id,
            event_type,
            email,
            broadcast_id: Some("broadcast-1"),
            link,
            subject: Some("hello"),
            occurred_at: resend_relay::now(),
            count: 1,
        },
    )
    .await
    .unwrap();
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

    let summary = tracking::summary(&pool, tracking::Range::Daily)
        .await
        .unwrap();
    assert_eq!(summary.opens, 3);
    assert_eq!(summary.clicks, 2);
    assert_eq!(summary.unique_opens, 2);
    assert_eq!(summary.unique_clicks, 2);

    let page = tracking::contacts(&pool, tracking::Range::Daily, 1, 20)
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

    let first = tracking::contacts(&pool, tracking::Range::Daily, 1, 20)
        .await
        .unwrap();
    assert_eq!(first.total, 25);
    assert_eq!(first.items.len(), 20);

    let second = tracking::contacts(&pool, tracking::Range::Daily, 2, 20)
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
    assert_eq!(stored, 3);

    // Re-running must not double count.
    tracking::sync_broadcast(&pool, &client, "b1", occurred_at)
        .await
        .unwrap();

    let summary = tracking::summary(&pool, tracking::Range::Daily)
        .await
        .unwrap();
    assert_eq!(summary.opens, 3);
    assert_eq!(summary.clicks, 3);
    assert_eq!(summary.unique_opens, 1);
    assert_eq!(summary.unique_clicks, 2);

    let contacts = tracking::contacts(&pool, tracking::Range::Daily, 1, 20)
        .await
        .unwrap();
    let a = contacts
        .items
        .iter()
        .find(|contact| contact.email == "a@example.com")
        .unwrap();
    assert_eq!(a.links, vec!["https://example.com/x".to_string()]);
    let b = contacts
        .items
        .iter()
        .find(|contact| contact.email == "b@example.com")
        .unwrap();
    assert!(b.links.is_empty());

    pool.close().await;
}
