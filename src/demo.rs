use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicI64, Ordering},
        Arc,
    },
};

use anyhow::{bail, Context, Result};
use argon2::{
    password_hash::{rand_core::OsRng, PasswordHasher, SaltString},
    Argon2,
};
use axum::{
    extract::{Path, State as AxumState},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

use crate::{
    config::Config,
    db, queue,
    resend::accounts::{self, NewAccount},
    scheduler, settings, smtp, AppState,
};

#[derive(Debug, Clone, Serialize)]
pub struct CycleReport {
    pub stages: Vec<String>,
    pub completed: bool,
    pub sent: i64,
    pub failed: i64,
    pub invalid: i64,
}

struct MockState {
    contacts: AtomicI64,
    broadcasts: AtomicI64,
}

pub async fn run() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new("info"))
        .try_init();

    let report = run_cycle().await?;
    for stage in &report.stages {
        println!("{stage}");
    }
    Ok(())
}

pub async fn run_cycle() -> Result<CycleReport> {
    let mock = Arc::new(MockState {
        contacts: AtomicI64::new(0),
        broadcasts: AtomicI64::new(0),
    });

    let (verifier_addr, verifier_task) = spawn_mock(verifier_router(mock.clone())).await?;
    let (resend_addr, resend_task) = spawn_mock(resend_router(mock.clone())).await?;
    let smtp_addr = free_port().await?;

    let db_path = demo_db_path();
    let pool = db::connect(&db_path).await?;
    scheduler::recover(&pool).await?;

    let enc_key = [7u8; 32];
    let mut cfg = Config::default();
    cfg.smtp.bind = smtp_addr;
    cfg.smtp.username = "mailwizz".to_string();
    cfg.smtp.password_hash = hash_password("demo-pass")?;
    cfg.queue.max_size = 100;
    cfg.batch.size = 50;
    cfg.batch.interval_secs = 1;
    cfg.db.path = db_path.display().to_string();
    cfg.admin.token = "demo".to_string();
    cfg.verifier.url = format!("http://{verifier_addr}");
    cfg.verifier.concurrency = 5;
    cfg.resend.base_url = format!("http://{resend_addr}");
    cfg.resend.min_interval_ms = 0;
    cfg.security.encryption_key = B64.encode(enc_key);

    settings::seed(&pool, &cfg, &enc_key).await?;

    accounts::create(
        &pool,
        &enc_key,
        &NewAccount {
            name: "demo".to_string(),
            api_key: "re_demo_key".to_string(),
            segment_id: "segment-1".to_string(),
            from_address: "Demo Sender <demo@example.com>".to_string(),
            from_addresses: None,
            reply_to: None,
            enabled: Some(true),
        },
    )
    .await?;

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

    let mut stages = Vec::new();
    stages.push(format!(
        "smtp {smtp_addr} · mock verifier {verifier_addr} · mock resend {resend_addr}"
    ));

    let reply = send_test_mail(smtp_addr, "mailwizz", "demo-pass", "recipient@example.com").await?;
    stages.push(format!("smtp reply: {reply}"));

    let queued = queue::stats(&state.pool).await?;
    stages.push(format!("queued: pending={}", queued.pending));
    if queued.pending != 1 {
        cleanup(&state, smtp_task, verifier_task, resend_task, db_path).await;
        bail!("expected exactly one queued item, got {}", queued.pending);
    }

    scheduler::tick(&state).await?;
    let (status, broadcast) = latest_batch(&state).await?;
    let after_dispatch = queue::stats(&state.pool).await?;
    stages.push(format!(
        "after verify + broadcast: batch={status} broadcast={} contact_added={} broadcast_created={}",
        broadcast.unwrap_or_else(|| "-".to_string()),
        after_dispatch.contact_added,
        after_dispatch.broadcast_created
    ));

    scheduler::tick(&state).await?;
    let (status, broadcast) = latest_batch(&state).await?;
    stages.push(format!(
        "after broadcast poll: batch={status} broadcast={}",
        broadcast.unwrap_or_else(|| "-".to_string())
    ));

    let stats = queue::stats(&state.pool).await?;
    stages.push(format!(
        "final: sent={} invalid={} failed={} pending={} total={}",
        stats.sent, stats.invalid, stats.failed, stats.pending, stats.total
    ));

    let completed =
        stats.sent == 1 && stats.invalid == 0 && stats.failed == 0 && status == "cleaned";
    stages.push(
        if completed {
            "CIRCLE COMPLETE (queued -> verified -> contact -> broadcast -> sent -> cleaned)"
        } else {
            "CYCLE FAILED"
        }
        .to_string(),
    );

    cleanup(&state, smtp_task, verifier_task, resend_task, db_path).await;

    let report = CycleReport {
        stages,
        completed,
        sent: stats.sent,
        failed: stats.failed,
        invalid: stats.invalid,
    };

    if !completed {
        bail!("cycle did not complete cleanly: {report:?}");
    }

    Ok(report)
}

async fn cleanup(
    state: &Arc<AppState>,
    smtp_task: JoinHandle<()>,
    verifier_task: JoinHandle<()>,
    resend_task: JoinHandle<()>,
    db_path: PathBuf,
) {
    smtp_task.abort();
    verifier_task.abort();
    resend_task.abort();
    state.pool.close().await;

    let mut path = db_path;
    std::fs::remove_file(&path).ok();
    path.set_extension("db-wal");
    std::fs::remove_file(&path).ok();
    path.set_extension("db-shm");
    std::fs::remove_file(&path).ok();
}

async fn latest_batch(state: &Arc<AppState>) -> Result<(String, Option<String>)> {
    let row = sqlx::query_as::<_, (String, Option<String>)>(
        "SELECT status, broadcast_id FROM batches ORDER BY id DESC LIMIT 1",
    )
    .fetch_optional(&state.pool)
    .await?;

    Ok(row.unwrap_or_else(|| ("missing".to_string(), None)))
}

fn demo_db_path() -> PathBuf {
    let mut path = std::env::temp_dir();
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    path.push(format!(
        "resend-relay-demo-{}-{nonce}.db",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    path
}

fn hash_password(password: &str) -> Result<String> {
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|error| anyhow::anyhow!("hashing password: {error}"))?;
    Ok(hash.to_string())
}

async fn free_port() -> Result<SocketAddr> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let addr = listener.local_addr()?;
    drop(listener);
    Ok(addr)
}

async fn spawn_mock(app: Router) -> Result<(SocketAddr, JoinHandle<()>)> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let addr = listener.local_addr()?;
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((addr, handle))
}

async fn send_test_mail(
    addr: SocketAddr,
    username: &str,
    password: &str,
    recipient: &str,
) -> Result<String> {
    let stream = TcpStream::connect(addr)
        .await
        .context("connecting to demo smtp")?;
    let (read_half, write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut writer = BufWriter::new(write_half);

    expect(read_response(&mut reader).await?, "220")?;

    command(&mut writer, "EHLO demo.local").await?;
    expect(read_response(&mut reader).await?, "250")?;

    let credentials = B64.encode(format!("\0{username}\0{password}"));
    command(&mut writer, &format!("AUTH PLAIN {credentials}")).await?;
    expect(read_response(&mut reader).await?, "235")?;

    command(&mut writer, "MAIL FROM:<sender@example.com>").await?;
    expect(read_response(&mut reader).await?, "250")?;

    command(&mut writer, &format!("RCPT TO:<{recipient}>")).await?;
    expect(read_response(&mut reader).await?, "250")?;

    command(&mut writer, "DATA").await?;
    expect(read_response(&mut reader).await?, "354")?;

    command(&mut writer, "From: Demo Sender <sender@example.com>").await?;
    command(&mut writer, &format!("To: <{recipient}>")).await?;
    command(&mut writer, "Subject: Resend relay demo").await?;
    command(&mut writer, "Content-Type: text/html; charset=utf-8").await?;
    command(&mut writer, "").await?;
    command(&mut writer, "<html><body><p>Demo email</p></body></html>").await?;
    command(&mut writer, ".").await?;

    let final_reply = read_response(&mut reader).await?;
    expect(final_reply.clone(), "250")?;

    command(&mut writer, "QUIT").await?;
    let _ = read_response(&mut reader).await;
    Ok(final_reply)
}

async fn command<W: AsyncWrite + Unpin>(writer: &mut W, line: &str) -> Result<()> {
    writer.write_all(line.as_bytes()).await?;
    writer.write_all(b"\r\n").await?;
    writer.flush().await?;
    Ok(())
}

async fn read_response<R: AsyncBufRead + Unpin>(reader: &mut R) -> Result<String> {
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            bail!("smtp connection closed");
        }
        let line = line.trim_end().to_string();
        let complete = line.len() >= 4 && line.as_bytes().get(3) == Some(&b' ');
        if complete {
            return Ok(line);
        }
    }
}

fn expect(reply: String, code: &str) -> Result<()> {
    if !reply.starts_with(code) {
        bail!("expected smtp reply {code}, got {reply}");
    }
    Ok(())
}

fn verifier_router(mock: Arc<MockState>) -> Router {
    Router::new()
        .route("/api/live/delivery/{email}", get(verify))
        .with_state(mock)
}

async fn verify(Path(email): Path<String>) -> impl IntoResponse {
    let valid = !email.to_ascii_lowercase().contains("invalid");
    let body = if valid {
        "event: event\ndata: [{\"type\":\"rcptToSuccess\"}]\n\nevent: event\ndata: [{\"type\":\"completed\"}]\n\n"
    } else {
        "event: event\ndata: [{\"type\":\"rcptToError\",\"reason\":\"550 no such user\"}]\n\nevent: event\ndata: [{\"type\":\"completed\"}]\n\n"
    };
    ([("content-type", "text/event-stream")], body)
}

fn resend_router(mock: Arc<MockState>) -> Router {
    Router::new()
        .route("/contacts", post(create_contact))
        .route("/contacts/{id}", get(get_contact).delete(delete_contact))
        .route(
            "/contacts/{id}/segments/{segment}",
            post(add_to_segment).delete(remove_from_segment),
        )
        .route("/segments/{segment}/contacts", get(list_segment))
        .route("/broadcasts", post(create_broadcast))
        .route("/broadcasts/{id}", get(broadcast_status))
        .with_state(mock)
}

async fn create_contact(AxumState(mock): AxumState<Arc<MockState>>) -> Json<Value> {
    let id = mock.contacts.fetch_add(1, Ordering::SeqCst) + 1;
    Json(json!({ "id": format!("contact-{id}") }))
}

async fn get_contact(Path(id): Path<String>) -> Json<Value> {
    Json(json!({ "id": id }))
}

async fn delete_contact() -> Json<Value> {
    Json(json!({ "ok": true }))
}

async fn add_to_segment() -> Json<Value> {
    Json(json!({ "ok": true }))
}

async fn remove_from_segment() -> Json<Value> {
    Json(json!({ "ok": true }))
}

async fn list_segment() -> Json<Value> {
    Json(json!({ "data": [] }))
}

async fn create_broadcast(AxumState(mock): AxumState<Arc<MockState>>) -> Json<Value> {
    let id = mock.broadcasts.fetch_add(1, Ordering::SeqCst) + 1;
    Json(json!({ "id": format!("broadcast-{id}") }))
}

async fn broadcast_status(Path(_id): Path<String>) -> Json<Value> {
    Json(json!({ "status": "sent" }))
}
