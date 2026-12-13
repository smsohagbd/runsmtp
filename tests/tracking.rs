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
