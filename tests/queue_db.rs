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
async fn batch_picks_fifo_items_up_to_the_limit() {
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
    assert_eq!(batch.items[0].content_hash, "hash-a");
    assert_eq!(batch.items[1].content_hash, "hash-a");

    let stats = queue::stats(&pool).await.unwrap();
    assert_eq!(stats.pending, 4);
    assert_eq!(stats.total, 4);

    pool.close().await;
}

#[tokio::test]
async fn batch_size_is_not_reduced_by_recipient_specific_content_hashes() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();

    for (hash, email) in [
        ("hash-a", "a@example.com"),
        ("hash-b", "b@example.com"),
        ("hash-c", "c@example.com"),
    ] {
        queue::enqueue(&pool, &parsed(hash, hash), &[email.to_string()], 100)
            .await
            .unwrap();
    }

    let batch = queue::next_batch(&pool, 20).await.unwrap().unwrap();
    assert_eq!(batch.items.len(), 3);
    assert_eq!(batch.items[0].email, "a@example.com");
    assert_eq!(batch.items[2].email, "c@example.com");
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

#[tokio::test]
async fn queue_cleanup_deletes_pending_and_inactive_items_but_keeps_active_batches() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();

    queue::enqueue(
        &pool,
        &parsed("hash-a", "A"),
        &["pending@example.com".to_string()],
        100,
    )
    .await
    .unwrap();
    queue::enqueue(
        &pool,
        &parsed("hash-b", "B"),
        &["active@example.com".to_string()],
        100,
    )
    .await
    .unwrap();

    let (active_message, active_item): (i64, i64) =
        sqlx::query_as("SELECT message_id, id FROM queue WHERE email = 'active@example.com'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let batch = sqlx::query(
        "INSERT INTO batches (content_hash, account_id, status, created_at, updated_at)
         VALUES ('hash-b', 1, 'sending', 1, 1)",
    )
    .execute(&pool)
    .await
    .unwrap()
    .last_insert_rowid();
    sqlx::query("UPDATE queue SET batch_id = ? WHERE message_id = ?")
        .bind(batch)
        .bind(active_message)
        .execute(&pool)
        .await
        .unwrap();

    assert_eq!(queue::clear_pending(&pool).await.unwrap(), 1);
    assert_eq!(queue::stats(&pool).await.unwrap().total, 1);
    assert_eq!(queue::delete_all_inactive(&pool).await.unwrap(), 0);
    assert!(queue::delete_item(&pool, active_item).await.is_err());

    pool.close().await;
}

#[tokio::test]
async fn inactive_batch_log_can_be_deleted() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();
    let batch = sqlx::query(
        "INSERT INTO batches (content_hash, account_id, status, created_at, updated_at)
         VALUES ('hash-a', 1, 'failed', 1, 1)",
    )
    .execute(&pool)
    .await
    .unwrap()
    .last_insert_rowid();

    assert!(queue::delete_batch(&pool, batch).await.unwrap());
    assert!(queue::clear_inactive_batches(&pool).await.unwrap() == 0);
    pool.close().await;
}
