use resend_relay::{db, queue, smtp::ParsedMessage};
use serde_json::json;
use tempfile::tempdir;

fn parsed(hash: &str, subject: &str) -> ParsedMessage {
    ParsedMessage {
        from: "sender@example.com".to_string(),
        subject: subject.to_string(),
        html: "<p>Hello</p>".to_string(),
        text: "Hello".to_string(),
        headers: json!({}),
        content_hash: hash.to_string(),
    }
}

#[tokio::test]
async fn batch_picks_one_content_hash_up_to_the_limit() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();

    queue::enqueue(
        &pool,
        &parsed("hash-a", "A"),
        &[
            "a1@example.com".to_string(),
            "a2@example.com".to_string(),
            "a3@example.com".to_string(),
        ],
        100,
    )
    .await
    .unwrap();
    queue::enqueue(
        &pool,
        &parsed("hash-b", "B"),
        &["b1@example.com".to_string()],
        100,
    )
    .await
    .unwrap();

    let batch = queue::next_batch(&pool, 2).await.unwrap().unwrap();
    assert_eq!(batch.content_hash, "hash-a");
    assert_eq!(batch.items.len(), 2);
    assert!(batch.items.iter().all(|item| item.content_hash == "hash-a"));

    let stats = queue::stats(&pool).await.unwrap();
    assert_eq!(stats.pending, 4);
    assert_eq!(stats.total, 4);

    pool.close().await;
}

#[tokio::test]
async fn rejects_when_queue_is_full_and_ignores_duplicates() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();

    queue::enqueue(
        &pool,
        &parsed("hash-a", "A"),
        &["a1@example.com".to_string(), "a1@example.com".to_string()],
        2,
    )
    .await
    .unwrap();

    let stats = queue::stats(&pool).await.unwrap();
    assert_eq!(stats.pending, 1, "duplicate recipient must be ignored");

    let full = queue::enqueue(
        &pool,
        &parsed("hash-a", "A"),
        &["a2@example.com".to_string()],
        1,
    )
    .await
    .unwrap();
    assert!(full.is_none(), "queue at max size must reject");

    let unlimited = queue::enqueue(
        &pool,
        &parsed("hash-a", "A"),
        &["a2@example.com".to_string()],
        0,
    )
    .await
    .unwrap();
    assert!(unlimited.is_some(), "0 means unlimited");

    pool.close().await;
}
