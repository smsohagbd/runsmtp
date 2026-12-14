use resend_relay::{
    db,
    resend::accounts::{self, NewAccount},
};
use tempfile::tempdir;

async fn add_account(pool: &sqlx::SqlitePool, id: usize) -> i64 {
    accounts::create(
        pool,
        &[7u8; 32],
        &NewAccount {
            name: format!("account-{id}"),
            api_key: format!("re_test_key_{id}"),
            segment_id: format!("segment-{id}"),
            from_address: format!("sender-{id}@example.com"),
            reply_to: None,
            enabled: Some(true),
        },
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn selects_next_free_account_when_oldest_account_has_open_batch() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();
    let first_id = add_account(&pool, 1).await;
    let second_id = add_account(&pool, 2).await;

    sqlx::query(
        "INSERT INTO batches (content_hash, account_id, status, created_at, updated_at)
         VALUES ('hash-1', ?, 'sending', 1, 1)",
    )
    .bind(first_id)
    .execute(&pool)
    .await
    .unwrap();

    let selected = accounts::next_available(&pool).await.unwrap().unwrap();
    assert_eq!(selected.id, second_id);

    sqlx::query(
        "INSERT INTO batches (content_hash, account_id, status, created_at, updated_at)
         VALUES ('hash-2', ?, 'sent', 1, 1)",
    )
    .bind(second_id)
    .execute(&pool)
    .await
    .unwrap();

    assert!(accounts::next_available(&pool).await.unwrap().is_none());
    pool.close().await;
}
