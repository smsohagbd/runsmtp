use std::{net::SocketAddr, sync::Arc};

use argon2::{
    password_hash::{rand_core::OsRng, PasswordHasher, SaltString},
    Argon2,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use resend_relay::{
    config::Config,
    db, queue,
    resend::accounts::{self, NewAccount},
    scheduler, smtp, AppState,
};
use serde_json::json;
use tempfile::tempdir;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter},
    net::{TcpListener, TcpStream},
};
use wiremock::{
    matchers::{method, path, path_regex},
    Mock, MockServer, ResponseTemplate,
};

async fn free_port() -> SocketAddr {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    addr
}

fn password_hash(password: &str) -> String {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .unwrap()
        .to_string()
}

async fn read_response<R: AsyncBufRead + Unpin>(reader: &mut R) -> String {
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line).await.unwrap();
        assert!(read > 0, "smtp connection closed unexpectedly");
        let line = line.trim_end().to_string();
        if line.len() >= 4 && line.as_bytes()[3] == b' ' {
            return line;
        }
    }
}

async fn command<W: AsyncWrite + Unpin>(writer: &mut W, line: &str) {
    writer.write_all(line.as_bytes()).await.unwrap();
    writer.write_all(b"\r\n").await.unwrap();
    writer.flush().await.unwrap();
}

async fn send_mail(addr: SocketAddr) -> String {
    let mut stream = None;
    for _ in 0..50 {
        match TcpStream::connect(addr).await {
            Ok(socket) => {
                stream = Some(socket);
                break;
            }
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
        }
    }
    let stream = stream.expect("smtp server did not accept connections");
    let (read_half, write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut writer = BufWriter::new(write_half);

    assert!(read_response(&mut reader).await.starts_with("220"));

    command(&mut writer, "EHLO test.local").await;
    assert!(read_response(&mut reader).await.starts_with("250"));

    let credentials = B64.encode("\0mailwizz\0test-pass");
    command(&mut writer, &format!("AUTH PLAIN {credentials}")).await;
    assert!(read_response(&mut reader).await.starts_with("235"));

    command(&mut writer, "MAIL FROM:<sender@example.com>").await;
    assert!(read_response(&mut reader).await.starts_with("250"));

    command(&mut writer, "RCPT TO:<recipient@example.com>").await;
    assert!(read_response(&mut reader).await.starts_with("250"));

    command(&mut writer, "DATA").await;
    assert!(read_response(&mut reader).await.starts_with("354"));

    command(&mut writer, "From: Sender <sender@example.com>").await;
    command(&mut writer, "To: recipient@example.com").await;
    command(&mut writer, "Subject: End to end test").await;
    command(&mut writer, "Content-Type: text/html; charset=utf-8").await;
    command(&mut writer, "").await;
    command(
        &mut writer,
        r#"<html><body><p>Hello</p><a href="https://app.fgmediallc.com/p/aHR0cHM6Ly93d3cueW91dHViZS5jb20vd2F0Y2g_dj0tNFdoYkV0dGcybw/click/tok">Watch</a><img src="https://app.fgmediallc.com/p/tok/open" width="0" height="0"><img src="https://app.fgmediallc.com/images/transparent.gif" data="X-Client-Message-Id: x" width="0" height="0" style="visibility:hidden"></body></html>"#,
    )
    .await;
    command(&mut writer, ".").await;

    let reply = read_response(&mut reader).await;
    command(&mut writer, "QUIT").await;
    let _ = read_response(&mut reader).await;
    reply
}

#[tokio::test]
async fn one_email_completes_the_resend_circle() {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("relay.db")).await.unwrap();

    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path_regex(r"^/api/live/delivery/.+$"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(
                    "data: [{\"type\":\"rcptToSuccess\"}]\n\ndata: [{\"type\":\"completed\"}]\n\n",
                ),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/contacts"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": "contact-1" })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/contacts/contact-1/segments/segment-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/segments/segment-1/contacts"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [] })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/broadcasts"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": "broadcast-1" })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/broadcasts/broadcast-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "status": "sent" })))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/contacts/contact-1/segments/segment-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/contacts/contact-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;

    let enc_key = [7u8; 32];
    let smtp_addr = free_port().await;

    let mut cfg = Config::default();
    cfg.smtp.bind = smtp_addr;
    cfg.smtp.username = "mailwizz".to_string();
    cfg.smtp.password_hash = password_hash("test-pass");
    cfg.queue.max_size = 100;
    cfg.batch.size = 50;
    cfg.batch.interval_secs = 1;
    cfg.db.path = dir.path().join("relay.db").display().to_string();
    cfg.admin.token = "test".to_string();
    cfg.verifier.url = server.uri();
    cfg.verifier.concurrency = 5;
    cfg.resend.base_url = server.uri();
    cfg.resend.min_interval_ms = 0;
    cfg.security.encryption_key = B64.encode(enc_key);

    resend_relay::settings::seed(&pool, &cfg, &enc_key)
        .await
        .unwrap();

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

    let state = Arc::new(AppState {
        pool,
        cfg: Arc::new(cfg),
        http: reqwest::Client::new(),
        enc_key,
        tick_lock: tokio::sync::Mutex::new(()),
    });

    let smtp_state = state.clone();
    let smtp_task = tokio::spawn(async move {
        let _ = smtp::serve(smtp_state).await;
    });

    let reply = send_mail(smtp_addr).await;
    assert!(reply.starts_with("250"), "unexpected smtp reply: {reply}");

    let queued = queue::stats(&state.pool).await.unwrap();
    assert_eq!(queued.pending, 1);

    scheduler::tick(&state).await.unwrap();
    let stats = queue::stats(&state.pool).await.unwrap();
    assert_eq!(stats.broadcast_created, 1, "broadcast should be pending");
    assert_eq!(stats.contact_added, 0);
    assert_eq!(stats.invalid, 0);

    scheduler::tick(&state).await.unwrap();
    let stats = queue::stats(&state.pool).await.unwrap();
    assert_eq!(stats.sent, 1, "item should be sent");
    assert_eq!(stats.pending, 0);
    assert_eq!(stats.failed, 0);

    let batch_status: String = sqlx::query_scalar("SELECT status FROM batches ORDER BY id DESC")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(batch_status, "cleaned");

    let requests = server.received_requests().await.unwrap();
    let deleted: Vec<String> = requests
        .iter()
        .filter(|request| request.method.as_str() == "DELETE")
        .map(|request| request.url.path().to_string())
        .collect();
    assert!(
        deleted.contains(&"/contacts/contact-1/segments/segment-1".to_string()),
        "contact should be removed from the segment, saw {deleted:?}"
    );
    assert!(
        !deleted.contains(&"/contacts/contact-1".to_string()),
        "contact must be kept after send (retention prunes later), saw {deleted:?}"
    );

    let broadcast = requests
        .iter()
        .find(|request| request.method.as_str() == "POST" && request.url.path() == "/broadcasts")
        .expect("broadcast request should be sent");
    let body: serde_json::Value = serde_json::from_slice(&broadcast.body).unwrap();
    let html = body["html"].as_str().unwrap();
    assert!(
        html.contains("https://www.youtube.com/watch?v=-4WhbEttg2o"),
        "provider click URL should be replaced by the real destination: {html}"
    );
    assert!(
        !html.contains("app.fgmediallc.com/p/") && !html.contains("transparent.gif"),
        "provider tracking URLs/pixels must be stripped: {html}"
    );

    let (removed_at, deleted_at): (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT removed_at, deleted_at FROM contacts WHERE contact_id = 'contact-1'",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert!(
        removed_at.is_some(),
        "contact should be marked as removed from its segment"
    );
    assert!(deleted_at.is_none(), "contact should not be deleted yet");

    smtp_task.abort();
    state.pool.close().await;
}
