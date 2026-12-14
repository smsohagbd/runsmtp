use resend_relay::{
    config::{Config, VerifierConfig},
    db,
    settings::{self, SmtpPatch, VerifierPatch},
};
use tempfile::tempdir;

fn key() -> [u8; 32] {
    [9u8; 32]
}

fn base_config() -> Config {
    let mut cfg = Config::default();
    cfg.smtp.username = "mailwizz".to_string();
    cfg.verifier = VerifierConfig {
        url: "http://stalwart:8080".to_string(),
        username: Some("verifier".to_string()),
        password: "seed-pass".to_string(),
        ..VerifierConfig::default()
    };
    cfg
}

#[tokio::test]
async fn verifier_settings_seed_update_and_encrypt() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();
    let cfg = base_config();

    settings::seed(&pool, &cfg, &key()).await.unwrap();

    let runtime = settings::verifier_runtime(&pool, &key(), &cfg.verifier)
        .await
        .unwrap();
    assert!(runtime.enabled);
    assert_eq!(runtime.cfg.url, "http://stalwart:8080");
    assert_eq!(runtime.cfg.username.as_deref(), Some("verifier"));
    assert_eq!(runtime.cfg.password, "seed-pass");

    let patch = VerifierPatch {
        enabled: Some(false),
        url: Some("http://new:8080".to_string()),
        username: Some("api".to_string()),
        password: Some("new-pass".to_string()),
        concurrency: Some(3),
        ..VerifierPatch::default()
    };
    settings::update_verifier(&pool, &key(), &patch)
        .await
        .unwrap();

    let runtime = settings::verifier_runtime(&pool, &key(), &cfg.verifier)
        .await
        .unwrap();
    assert!(!runtime.enabled);
    assert_eq!(runtime.cfg.url, "http://new:8080");
    assert_eq!(runtime.cfg.username.as_deref(), Some("api"));
    assert_eq!(runtime.cfg.password, "new-pass");
    assert_eq!(runtime.cfg.concurrency, 3);

    let displayed = settings::verifier_settings(&pool).await.unwrap();
    assert!(!displayed.enabled);
    assert!(displayed.password_set);

    let stored: String =
        sqlx::query_scalar("SELECT value FROM settings WHERE key = 'verifier.password_enc'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        !stored.contains("new-pass"),
        "password must not be stored in plaintext"
    );
    assert!(stored.starts_with("v1:"));

    pool.close().await;
}

#[tokio::test]
async fn disabled_verifier_still_exposes_its_config() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();
    let cfg = base_config();

    settings::seed(&pool, &cfg, &key()).await.unwrap();
    settings::update_verifier(
        &pool,
        &key(),
        &VerifierPatch {
            enabled: Some(false),
            ..VerifierPatch::default()
        },
    )
    .await
    .unwrap();

    let runtime = settings::verifier_runtime(&pool, &key(), &cfg.verifier)
        .await
        .unwrap();
    assert!(!runtime.enabled);
    assert_eq!(runtime.cfg.url, "http://stalwart:8080");

    pool.close().await;
}

#[tokio::test]
async fn smtp_login_is_set_from_settings_and_hashed() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();
    let cfg = base_config();

    settings::seed(&pool, &cfg, &key()).await.unwrap();

    let (username, hash) = settings::smtp_credentials(&pool).await.unwrap();
    assert_eq!(username, "mailwizz");
    assert!(hash.is_empty(), "no SMTP password is seeded by default");

    settings::update_smtp(
        &pool,
        &SmtpPatch {
            username: Some("mailer".to_string()),
            password: Some("secret123".to_string()),
        },
    )
    .await
    .unwrap();

    let (username, hash) = settings::smtp_credentials(&pool).await.unwrap();
    assert_eq!(username, "mailer");
    assert!(hash.starts_with("$argon2"), "password must be hashed");
    assert!(!hash.contains("secret123"));

    let displayed = settings::smtp_settings(&pool).await.unwrap();
    assert_eq!(displayed.username, "mailer");
    assert!(displayed.password_set);

    pool.close().await;
}

#[tokio::test]
async fn batch_size_is_seeded_and_validated() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();
    let mut cfg = base_config();
    cfg.batch.size = 20;

    settings::seed(&pool, &cfg, &key()).await.unwrap();
    assert_eq!(
        settings::batch_settings(&pool, cfg.batch.size)
            .await
            .unwrap()
            .size,
        20
    );

    settings::update_batch_size(&pool, 35).await.unwrap();
    assert_eq!(settings::batch_settings(&pool, 20).await.unwrap().size, 35);

    assert!(settings::update_batch_size(&pool, 0).await.is_err());
    assert!(settings::update_batch_size(&pool, 51).await.is_err());

    pool.close().await;
}

#[tokio::test]
async fn resend_unsubscribe_setting_is_off_by_default_and_can_be_toggled() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();
    let cfg = base_config();

    settings::seed(&pool, &cfg, &key()).await.unwrap();
    assert!(
        !settings::resend_unsubscribe_settings(&pool)
            .await
            .unwrap()
            .enabled
    );

    settings::update_resend_unsubscribe(&pool, &settings::ResendUnsubscribePatch { enabled: true })
        .await
        .unwrap();
    assert!(
        settings::resend_unsubscribe_settings(&pool)
            .await
            .unwrap()
            .enabled
    );

    settings::update_resend_unsubscribe(
        &pool,
        &settings::ResendUnsubscribePatch { enabled: false },
    )
    .await
    .unwrap();
    assert!(
        !settings::resend_unsubscribe_settings(&pool)
            .await
            .unwrap()
            .enabled
    );
    pool.close().await;
}
