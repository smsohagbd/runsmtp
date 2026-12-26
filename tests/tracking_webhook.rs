use std::{net::SocketAddr, sync::Arc, time::Duration};

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use hmac::{Hmac, Mac};
use resend_relay::{
    admin,
    config::Config,
    crypto, db,
    tracking::{self, Query},
    AppState,
};
use serde_json::{json, Value};
use sha2::Sha256;
use tempfile::tempdir;
use tokio::net::TcpListener;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

type HmacSha256 = Hmac<Sha256>;

const SECRET: &str = "whsec_dGVzdC1zZWNyZXQ=";
const SECRET_KEY: &str = "dGVzdC1zZWNyZXQ=";
const MW_OPEN: &str = "https://mailwizz.example.com/index.php/campaigns/camp1/track-opening/sub1";
const MW_CLICK: &str =
    "https://mailwizz.example.com/index.php/campaigns/camp1/track-url/sub1/hash1";

fn sign(id: &str, timestamp: &str, body: &[u8]) -> String {
    let key = B64.decode(SECRET_KEY).unwrap();
    let mut mac = HmacSha256::new_from_slice(&key).unwrap();
    mac.update(format!("{id}.{timestamp}.").as_bytes());
    mac.update(body);
    format!("v1,{}", B64.encode(mac.finalize().into_bytes()))
}

async fn free_addr() -> SocketAddr {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    listener.local_addr().unwrap()
}

async fn wait_ready(client: &reqwest::Client, addr: SocketAddr) {
    for _ in 0..100 {
        if let Ok(response) = client.get(format!("http://{addr}/health")).send().await {
            if response.status().is_success() {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("admin server did not become ready");
}

async fn post_event(
    client: &reqwest::Client,
    addr: SocketAddr,
    id: &str,
    body: &[u8],
) -> reqwest::StatusCode {
    let timestamp = resend_relay::now().to_string();
    let signature = sign(id, &timestamp, body);
    client
        .post(format!("http://{addr}/webhooks/resend"))
        .header("svix-id", id)
        .header("svix-timestamp", &timestamp)
        .header("svix-signature", signature)
        .header("content-type", "application/json")
        .body(body.to_vec())
        .send()
        .await
        .unwrap()
        .status()
}

fn payload(kind: &str, at: &str, extra: Value) -> Vec<u8> {
    let mut data = json!({
        "broadcast_id": "bc1",
        "email_id": "em1",
        "to": ["user@example.com"],
        "subject": "hello"
    });
    if let Some(object) = data.as_object_mut() {
        if let Some(extra) = extra.as_object() {
            for (key, value) in extra {
                object.insert(key.clone(), value.clone());
            }
        }
    }
    json!({ "type": kind, "created_at": at, "data": data })
        .to_string()
        .into_bytes()
}

#[tokio::test]
async fn webhook_filters_bot_events_and_forwards_only_real_ones_to_mailwizz() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();
    let key = [7u8; 32];
    let now = resend_relay::now();

    let html = format!(
        r#"<html><body><a href="{MW_CLICK}">Read</a><img src="{MW_OPEN}" width="1" height="1"></body></html>"#
    );
    let message_id = sqlx::query(
        "INSERT INTO messages (content_hash, from_addr, subject, html, text, headers, created_at)
         VALUES ('h', 'sender@example.com', 'hello', ?, '', '{}', ?)",
    )
    .bind(&html)
    .bind(now)
    .execute(&pool)
    .await
    .unwrap()
    .last_insert_rowid();
    let batch_id = sqlx::query(
        "INSERT INTO batches (content_hash, account_id, status, broadcast_id, created_at, updated_at)
         VALUES ('h', 1, 'sent', 'bc1', ?, ?)",
    )
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .unwrap()
    .last_insert_rowid();
    sqlx::query(
        "INSERT INTO queue (message_id, email, content_hash, status, broadcast_id, batch_id, created_at, updated_at)
         VALUES (?, 'user@example.com', 'h', 'sent', 'bc1', ?, ?, ?)",
    )
    .bind(message_id)
    .bind(batch_id)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .unwrap();

    let mailwizz = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/campaigns/camp1/track-opening/sub1"))
        .and(header("X-Api-Key", "mw-key"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"status":"success","data":{}})),
        )
        .mount(&mailwizz)
        .await;
    Mock::given(method("GET"))
        .and(path("/campaigns/camp1/track-url/sub1/hash1"))
        .and(header("X-Api-Key", "mw-key"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"status":"success","data":{}})),
        )
        .mount(&mailwizz)
        .await;
    let encrypted = crypto::encrypt(&key, "mw-key").unwrap();
    sqlx::query("UPDATE mailwizz_config SET enabled = 1, url = ?, key_enc = ? WHERE id = 1")
        .bind(mailwizz.uri())
        .bind(encrypted)
        .execute(&pool)
        .await
        .unwrap();

    let addr = free_addr().await;
    let mut cfg = Config::default();
    cfg.admin.bind = addr;
    cfg.resend.webhook_secret = SECRET.to_string();
    let state = Arc::new(AppState {
        pool: pool.clone(),
        cfg: Arc::new(cfg),
        http: reqwest::Client::new(),
        enc_key: key,
        tick_lock: tokio::sync::Mutex::new(()),
    });
    tokio::spawn(async move {
        let _ = admin::serve(state).await;
    });
    let client = reqwest::Client::new();
    wait_ready(&client, addr).await;

    let delivered_at = "2026-01-01T00:00:00Z";
    let real_open_at = "2026-01-01T00:01:00Z";
    let real_click_at = "2026-01-01T00:02:00Z";

    assert!(post_event(
        &client,
        addr,
        "msg_sent",
        &payload("email.sent", delivered_at, json!({}))
    )
    .await
    .is_success());
    assert!(post_event(
        &client,
        addr,
        "msg_delivered",
        &payload("email.delivered", delivered_at, json!({}))
    )
    .await
    .is_success());

    // Same second as delivery: bot open/click, stored raw but excluded from main tracking.
    assert!(post_event(
        &client,
        addr,
        "msg_open_bot",
        &payload("email.opened", delivered_at, json!({}))
    )
    .await
    .is_success());
    assert!(post_event(
        &client,
        addr,
        "msg_click_bot",
        &payload(
            "email.clicked",
            delivered_at,
            json!({"click": {"link": MW_CLICK, "timestamp": delivered_at}})
        )
    )
    .await
    .is_success());

    // Same minute as delivery but later second: still bot/prefetch, excluded.
    let same_minute_at = "2026-01-01T00:00:30Z";
    assert!(post_event(
        &client,
        addr,
        "msg_open_same_minute",
        &payload("email.opened", same_minute_at, json!({}))
    )
    .await
    .is_success());
    assert!(post_event(
        &client,
        addr,
        "msg_click_same_minute",
        &payload(
            "email.clicked",
            same_minute_at,
            json!({"click": {"link": MW_CLICK, "timestamp": same_minute_at}})
        )
    )
    .await
    .is_success());

    // After delivery: real open/click.
    assert!(post_event(
        &client,
        addr,
        "msg_open_real",
        &payload("email.opened", real_open_at, json!({}))
    )
    .await
    .is_success());
    assert!(post_event(
        &client,
        addr,
        "msg_click_real",
        &payload(
            "email.clicked",
            real_click_at,
            json!({"click": {"link": MW_CLICK, "timestamp": real_click_at}})
        )
    )
    .await
    .is_success());

    let bounce_at = "2026-01-01T00:03:00Z";
    let complaint_at = "2026-01-01T00:04:00Z";
    assert!(post_event(
        &client,
        addr,
        "msg_bounced",
        &payload(
            "email.bounced",
            bounce_at,
            json!({"bounce": {"type": "Permanent", "subType": "General", "message": "550"}})
        )
    )
    .await
    .is_success());
    assert!(post_event(
        &client,
        addr,
        "msg_complained",
        &payload("email.complained", complaint_at, json!({}))
    )
    .await
    .is_success());

    let query =
        Query::new(tracking::Range::Daily).with_dates(Some("2026-01-01"), Some("2026-01-01"));
    let summary = tracking::summary(&pool, &query).await.unwrap();
    assert_eq!(summary.opens, 1);
    assert_eq!(summary.clicks, 1);
    assert_eq!(summary.bounces, 1);
    assert_eq!(summary.complaints, 1);

    let contacts = tracking::contacts(&pool, &query, 1, 20).await.unwrap();
    let row = contacts
        .items
        .iter()
        .find(|contact| contact.email == "user@example.com")
        .unwrap();
    assert_eq!(row.bounced, 1);
    assert_eq!(row.complained, 1);

    let requests = mailwizz.received_requests().await.unwrap();
    let paths: Vec<String> = requests
        .iter()
        .map(|request| request.url.path().to_string())
        .collect();
    assert_eq!(
        paths,
        vec![
            "/campaigns/camp1/track-opening/sub1".to_string(),
            "/campaigns/camp1/track-url/sub1/hash1".to_string()
        ]
    );

    // Unsigned/invalid webhook is rejected.
    let rejected = client
        .post(format!("http://{addr}/webhooks/resend"))
        .header("content-type", "application/json")
        .body(payload("email.opened", real_open_at, json!({})))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), reqwest::StatusCode::UNAUTHORIZED);

    pool.close().await;
}
