use resend_relay::{auth, db};
use tempfile::tempdir;

#[tokio::test]
async fn fixed_admin_login_works_and_is_idempotent() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();

    auth::ensure_default_admin(&pool).await.unwrap();
    auth::ensure_default_admin(&pool).await.unwrap();

    assert_eq!(auth::user_count(&pool).await.unwrap(), 1);

    let user_id = auth::authenticate(&pool, auth::DEFAULT_ADMIN_USERNAME, "SOhag999@#")
        .await
        .unwrap();
    assert!(
        user_id.is_some(),
        "fixed admin credentials must authenticate"
    );

    let wrong = auth::authenticate(&pool, auth::DEFAULT_ADMIN_USERNAME, "wrong-password")
        .await
        .unwrap();
    assert!(wrong.is_none());

    pool.close().await;
}
