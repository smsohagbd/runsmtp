use anyhow::Result;
use serde::Serialize;
use sqlx::{FromRow, SqlitePool};

use crate::smtp::ParsedMessage;

#[derive(Debug, Clone, FromRow)]
pub struct QueueItem {
    pub id: i64,
    pub message_id: i64,
    pub email: String,
    pub content_hash: String,
    pub attempts: i64,
}

#[derive(Debug, Clone)]
pub struct BatchSpec {
    pub content_hash: String,
    pub items: Vec<QueueItem>,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct QueueStats {
    pub pending: i64,
    pub verifying: i64,
    pub invalid: i64,
    pub contact_added: i64,
    pub broadcast_created: i64,
    pub sent: i64,
    pub failed: i64,
    pub total: i64,
}

pub async fn pending_count(pool: &SqlitePool) -> Result<i64> {
    let count =
        sqlx::query_scalar("SELECT COUNT(*) FROM queue WHERE status IN ('pending', 'verifying')")
            .fetch_one(pool)
            .await?;
    Ok(count)
}

pub async fn enqueue(
    pool: &SqlitePool,
    message: &ParsedMessage,
    recipients: &[String],
    max_size: i64,
) -> Result<Option<i64>> {
    let mut tx = pool.begin().await?;

    let pending: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM queue WHERE status IN ('pending', 'verifying')")
            .fetch_one(&mut *tx)
            .await?;
    if max_size > 0 && pending >= max_size {
        return Ok(None);
    }

    let now = crate::now();
    let headers = serde_json::to_string(&message.headers)?;

    let result = sqlx::query(
        "INSERT INTO messages (content_hash, from_addr, subject, html, text, headers, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&message.content_hash)
    .bind(&message.from)
    .bind(&message.subject)
    .bind(&message.html)
    .bind(&message.text)
    .bind(headers)
    .bind(now)
    .execute(&mut *tx)
    .await?;

    let message_id = result.last_insert_rowid();

    for recipient in recipients {
        let email = recipient.trim().to_ascii_lowercase();
        if email.is_empty() {
            continue;
        }
        sqlx::query(
            "INSERT OR IGNORE INTO queue (message_id, email, content_hash, status, created_at, updated_at)
             VALUES (?, ?, ?, 'pending', ?, ?)",
        )
        .bind(message_id)
        .bind(&email)
        .bind(&message.content_hash)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(Some(message_id))
}

pub async fn next_batch(pool: &SqlitePool, size: i64) -> Result<Option<BatchSpec>> {
    let content_hash: Option<String> = sqlx::query_scalar(
        "SELECT content_hash FROM queue WHERE status = 'pending' ORDER BY id LIMIT 1",
    )
    .fetch_optional(pool)
    .await?;

    let Some(content_hash) = content_hash else {
        return Ok(None);
    };

    let items = sqlx::query_as::<_, QueueItem>(
        "SELECT id, message_id, email, content_hash, attempts
         FROM queue
         WHERE status = 'pending' AND content_hash = ?
         ORDER BY id
         LIMIT ?",
    )
    .bind(&content_hash)
    .bind(size)
    .fetch_all(pool)
    .await?;

    if items.is_empty() {
        return Ok(None);
    }

    Ok(Some(BatchSpec {
        content_hash,
        items,
    }))
}

pub async fn stats(pool: &SqlitePool) -> Result<QueueStats> {
    let mut stats = QueueStats {
        pending: 0,
        verifying: 0,
        invalid: 0,
        contact_added: 0,
        broadcast_created: 0,
        sent: 0,
        failed: 0,
        total: 0,
    };

    let rows: Vec<(String, i64)> =
        sqlx::query_as("SELECT status, COUNT(*) FROM queue GROUP BY status")
            .fetch_all(pool)
            .await?;

    for (status, count) in rows {
        match status.as_str() {
            "pending" => stats.pending = count,
            "verifying" => stats.verifying = count,
            "invalid" => stats.invalid = count,
            "contact_added" => stats.contact_added = count,
            "broadcast_created" => stats.broadcast_created = count,
            "sent" => stats.sent = count,
            "failed" => stats.failed = count,
            _ => {}
        }
        stats.total += count;
    }

    Ok(stats)
}

pub async fn retry_failed(pool: &SqlitePool) -> Result<u64> {
    let now = crate::now();
    let result = sqlx::query(
        "UPDATE queue
         SET status = 'pending', attempts = 0, batch_id = NULL, broadcast_id = NULL,
             resend_account_id = NULL, resend_contact_id = NULL, error = NULL, updated_at = ?
         WHERE status = 'failed'",
    )
    .bind(now)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}
