use anyhow::{bail, Result};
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
    let items = sqlx::query_as::<_, QueueItem>(
        "SELECT id, message_id, email, content_hash, attempts
         FROM queue
         WHERE status = 'pending'
         ORDER BY id
         LIMIT ?",
    )
    .bind(size)
    .fetch_all(pool)
    .await?;

    if items.is_empty() {
        return Ok(None);
    }

    Ok(Some(BatchSpec {
        content_hash: items[0].content_hash.clone(),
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

pub async fn delete_item(pool: &SqlitePool, id: i64) -> Result<bool> {
    let mut tx = pool.begin().await?;
    let active: Option<(i64,)> = sqlx::query_as(
        "SELECT b.id FROM queue q JOIN batches b ON b.id = q.batch_id
         WHERE q.id = ? AND b.status IN ('creating', 'sending', 'sent')",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    if active.is_some() {
        bail!("cannot delete a queue item belonging to an active batch");
    }

    let result = sqlx::query("DELETE FROM queue WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    prune_orphan_messages(&mut tx).await?;
    tx.commit().await?;
    Ok(result.rows_affected() > 0)
}

pub async fn delete_items(pool: &SqlitePool, ids: &[i64]) -> Result<u64> {
    let mut deleted = 0;
    for id in ids {
        if delete_item(pool, *id).await? {
            deleted += 1;
        }
    }
    Ok(deleted)
}

pub async fn clear_pending(pool: &SqlitePool) -> Result<u64> {
    let mut tx = pool.begin().await?;
    let result = sqlx::query("DELETE FROM queue WHERE status = 'pending' AND batch_id IS NULL")
        .execute(&mut *tx)
        .await?;
    prune_orphan_messages(&mut tx).await?;
    tx.commit().await?;
    Ok(result.rows_affected())
}

pub async fn delete_all_inactive(pool: &SqlitePool) -> Result<u64> {
    let mut tx = pool.begin().await?;
    let result = sqlx::query(
        "DELETE FROM queue
         WHERE batch_id IS NULL OR NOT EXISTS (
             SELECT 1 FROM batches b
             WHERE b.id = queue.batch_id AND b.status IN ('creating', 'sending', 'sent')
         )",
    )
    .execute(&mut *tx)
    .await?;
    prune_orphan_messages(&mut tx).await?;
    tx.commit().await?;
    Ok(result.rows_affected())
}

pub async fn delete_batch(pool: &SqlitePool, id: i64) -> Result<bool> {
    let mut tx = pool.begin().await?;
    let status: Option<(String,)> = sqlx::query_as("SELECT status FROM batches WHERE id = ?")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some((status,)) = status else {
        return Ok(false);
    };
    if matches!(status.as_str(), "creating" | "sending" | "sent") {
        bail!("cannot delete a batch while it is active or awaiting cleanup");
    }

    sqlx::query("UPDATE queue SET batch_id = NULL WHERE batch_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM batches WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

pub async fn delete_batches(pool: &SqlitePool, ids: &[i64]) -> Result<u64> {
    let mut deleted = 0;
    for id in ids {
        if delete_batch(pool, *id).await? {
            deleted += 1;
        }
    }
    Ok(deleted)
}

pub async fn clear_inactive_batches(pool: &SqlitePool) -> Result<u64> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "UPDATE queue SET batch_id = NULL WHERE batch_id IN (
             SELECT id FROM batches WHERE status NOT IN ('creating', 'sending', 'sent')
         )",
    )
    .execute(&mut *tx)
    .await?;
    let result =
        sqlx::query("DELETE FROM batches WHERE status NOT IN ('creating', 'sending', 'sent')")
            .execute(&mut *tx)
            .await?;
    tx.commit().await?;
    Ok(result.rows_affected())
}

async fn prune_orphan_messages(tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>) -> Result<()> {
    sqlx::query("DELETE FROM messages WHERE NOT EXISTS (SELECT 1 FROM queue WHERE queue.message_id = messages.id)")
        .execute(&mut **tx)
        .await?;
    Ok(())
}
