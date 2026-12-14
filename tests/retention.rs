use std::sync::Arc;

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use resend_relay::{
    config::Config,
    db,
    resend::accounts::{self, NewAccount},
    retention, AppState,
};
use serde_json::json;
use tempfile::tempdir;
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn prunes_only_old_removed_contacts_above_the_limit() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();

    let server = MockServer::start().await;
    Mock::given(method("DELETE"))
        .and(path_regex(r"^/contacts/c[12]$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;

    let enc_key = [7u8; 32];
    let mut cfg = Config::default();
    cfg.resend.base_url = server.uri();
    cfg.resend.min_interval_ms = 0;
    cfg.retention.max_contacts = 2;
    cfg.security.encryption_key = B64.encode(enc_key);

    accounts::create(
        &pool,
        &enc_key,
        &NewAccount {
            name: "test".to_string(),
            api_key: "re_test_key".to_string(),
            segment_id: "segment-1".to_string(),
            from_address: "Sender <send@example.com>".to_string(),
            from_addresses: None,
            reply_to: None,
            enabled: Some(true),
        },
    )
    .await
    .unwrap();

    let now = resend_relay::now();
    for (index, contact_id) in ["c1", "c2", "c3"].iter().enumerate() {
        sqlx::query(
            "INSERT INTO contacts (account_id, contact_id, email, segment_id, created_at, removed_at)
             VALUES (1, ?, ?, 'segment-1', ?, ?)",
        )
        .bind(contact_id)
        .bind(format!("old{index}@example.com"))
        .bind(now + index as i64)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
    }
    // Still in the active segment: must never be pruned.
    sqlx::query(
        "INSERT INTO contacts (account_id, contact_id, email, segment_id, created_at)
         VALUES (1, 'c4', 'active@example.com', 'segment-1', ?)",
    )
    .bind(now + 10)
    .execute(&pool)
    .await
    .unwrap();

    let state = Arc::new(AppState {
        pool,
        cfg: Arc::new(cfg),
        http: reqwest::Client::new(),
        enc_key,
        tick_lock: tokio::sync::Mutex::new(()),
    });

    retention::prune_all(&state).await.unwrap();

    let requests = server.received_requests().await.unwrap();
    let deleted: Vec<String> = requests
        .iter()
        .filter(|request| request.method.as_str() == "DELETE")
        .map(|request| request.url.path().to_string())
        .collect();
    assert_eq!(
        deleted,
        vec!["/contacts/c1".to_string(), "/contacts/c2".to_string()],
        "only the two oldest removed contacts should be deleted"
    );

    let c1_deleted: Option<i64> =
        sqlx::query_scalar("SELECT deleted_at FROM contacts WHERE contact_id = 'c1'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    let c3_deleted: Option<i64> =
        sqlx::query_scalar("SELECT deleted_at FROM contacts WHERE contact_id = 'c3'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    let c4_deleted: Option<i64> =
        sqlx::query_scalar("SELECT deleted_at FROM contacts WHERE contact_id = 'c4'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert!(c1_deleted.is_some());
    assert!(c3_deleted.is_none());
    assert!(
        c4_deleted.is_none(),
        "active segment contact must be untouched"
    );

    state.pool.close().await;
}
