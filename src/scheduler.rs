use std::{sync::Arc, time::Duration};

use anyhow::Result;
use futures::StreamExt;
use sqlx::SqlitePool;
use tracing::{debug, info, warn};

use crate::{
    queue::{self, BatchSpec, QueueItem},
    resend::{
        accounts::{self, Account},
        client::{inject_resend_unsubscribe, BroadcastRequest, ResendClient},
    },
    settings,
    verifier::{Verdict, Verifier},
    AppState,
};

pub async fn run(state: Arc<AppState>) {
    let interval = Duration::from_secs(state.cfg.batch.interval_secs.max(1));
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        ticker.tick().await;
        if let Err(error) = tick(&state).await {
            tracing::error!(error = %error, "scheduler tick failed");
        }
    }
}

pub async fn tick(state: &Arc<AppState>) -> Result<()> {
    let _guard = state.tick_lock.lock().await;
    tick_inner(state).await
}

async fn tick_inner(state: &Arc<AppState>) -> Result<()> {
    poll_broadcasts(state).await?;
    cleanup_sent_batches(state).await?;
    dispatch(state).await?;
    Ok(())
}

pub async fn recover(pool: &SqlitePool) -> Result<()> {
    let now = crate::now();
    let mut tx = pool.begin().await?;

    let creating: Vec<(i64,)> = sqlx::query_as("SELECT id FROM batches WHERE status = 'creating'")
        .fetch_all(&mut *tx)
        .await?;

    for (batch_id,) in &creating {
        sqlx::query(
            "UPDATE queue
             SET status = 'pending', batch_id = NULL, resend_contact_id = NULL, updated_at = ?
             WHERE batch_id = ? AND status IN ('verifying', 'contact_added')",
        )
        .bind(now)
        .bind(batch_id)
        .execute(&mut *tx)
        .await?;
    }

    let interrupted = sqlx::query(
        "UPDATE batches
         SET status = 'failed', error = 'interrupted by restart', updated_at = ?
         WHERE status = 'creating'",
    )
    .bind(now)
    .execute(&mut *tx)
    .await?;

    let verifying = sqlx::query(
        "UPDATE queue SET status = 'pending', batch_id = NULL, updated_at = ?
         WHERE status = 'verifying'",
    )
    .bind(now)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    if interrupted.rows_affected() > 0 || verifying.rows_affected() > 0 {
        warn!(
            batches = interrupted.rows_affected(),
            items = verifying.rows_affected(),
            "recovered interrupted batch state after restart"
        );
    }

    Ok(())
}

async fn poll_broadcasts(state: &Arc<AppState>) -> Result<()> {
    let rows = sqlx::query_as::<_, (i64, i64, String)>(
        "SELECT id, account_id, broadcast_id
         FROM batches
         WHERE status = 'sending' AND broadcast_id IS NOT NULL",
    )
    .fetch_all(&state.pool)
    .await?;

    for (batch_id, account_id, broadcast_id) in rows {
        let Some(account) = accounts::get(&state.pool, account_id).await? else {
            warn!(batch_id, account_id, "batch references a missing account");
            continue;
        };
        let client = match build_client(state, &account) {
            Ok(client) => client,
            Err(error) => {
                warn!(batch_id, error = %error, "cannot decrypt account api key");
                continue;
            }
        };

        match client.broadcast_status(&broadcast_id).await {
            Ok(status) if status == "sent" => {
                finalize_batch(&state.pool, batch_id).await?;
                info!(batch_id, %broadcast_id, "broadcast sent");
            }
            Ok(status) if status == "failed" || status == "canceled" => {
                fail_batch(&state.pool, batch_id, &format!("broadcast {status}")).await?;
                warn!(batch_id, %broadcast_id, %status, "broadcast failed");
            }
            Ok(status) => {
                debug!(batch_id, %broadcast_id, %status, "broadcast still in progress");
            }
            Err(error) => {
                if error.needs_cooldown() {
                    accounts::set_cooldown(&state.pool, account_id, 600, "poll broadcast").await?;
                }
                warn!(batch_id, error = %error, "broadcast status poll failed");
            }
        }
    }

    Ok(())
}

async fn cleanup_sent_batches(state: &Arc<AppState>) -> Result<()> {
    let rows =
        sqlx::query_as::<_, (i64, i64)>("SELECT id, account_id FROM batches WHERE status = 'sent'")
            .fetch_all(&state.pool)
            .await?;

    for (batch_id, account_id) in rows {
        let Some(account) = accounts::get(&state.pool, account_id).await? else {
            continue;
        };
        let client = match build_client(state, &account) {
            Ok(client) => client,
            Err(_) => continue,
        };

        let contacts = sqlx::query_as::<_, (Option<String>,)>(
            "SELECT resend_contact_id FROM queue WHERE batch_id = ? AND status = 'sent'",
        )
        .bind(batch_id)
        .fetch_all(&state.pool)
        .await?;

        let now = crate::now();
        let mut cleaned = true;
        for (contact_id,) in contacts {
            let Some(contact_id) = contact_id else {
                continue;
            };
            if let Err(error) = client.remove_from_segment(&contact_id).await {
                if error.needs_cooldown() {
                    accounts::set_cooldown(&state.pool, account_id, 600, "cleanup contacts")
                        .await?;
                    cleaned = false;
                    break;
                }
                warn!(batch_id, %contact_id, error = %error, "removing contact from segment failed");
                cleaned = false;
                continue;
            }
            sqlx::query(
                "UPDATE contacts SET removed_at = ?
                 WHERE account_id = ? AND contact_id = ? AND deleted_at IS NULL",
            )
            .bind(now)
            .bind(account_id)
            .bind(&contact_id)
            .execute(&state.pool)
            .await?;
        }

        if cleaned {
            sqlx::query("UPDATE batches SET status = 'cleaned', updated_at = ? WHERE id = ?")
                .bind(crate::now())
                .bind(batch_id)
                .execute(&state.pool)
                .await?;
            debug!(
                batch_id,
                "batch contacts removed from segment (kept for retention)"
            );
        }
    }

    Ok(())
}

async fn dispatch(state: &Arc<AppState>) -> Result<()> {
    let batch_size = settings::batch_settings(&state.pool, state.cfg.batch.size)
        .await?
        .size;
    let Some(spec) = queue::next_batch(&state.pool, batch_size).await? else {
        return Ok(());
    };

    let Some(account) = accounts::next_available(&state.pool).await? else {
        debug!("no available resend account, batch waits for an account to finish");
        return Ok(());
    };

    let verifier_runtime =
        settings::verifier_runtime(&state.pool, &state.enc_key, &state.cfg.verifier).await?;
    if verifier_runtime.enabled && verifier_runtime.cfg.url.trim().is_empty() {
        warn!("verifier is enabled but its URL is empty; configure it in the dashboard");
        return Ok(());
    }

    let client = build_client(state, &account)?;

    if let Err(error) = client.clear_segment().await {
        warn!(account_id = account.id, error = %error, "segment pre-clean failed");
        if error.needs_cooldown() {
            accounts::set_cooldown(&state.pool, account.id, 600, "segment pre-clean").await?;
            return Ok(());
        }
    }

    let batch_id = create_batch(state, &account, &spec).await?;
    let content = load_content(&state.pool, spec.items[0].message_id).await?;

    let verifier = if verifier_runtime.enabled {
        Some(Verifier::new(&verifier_runtime.cfg)?)
    } else {
        debug!("verifier disabled, accepting every recipient in this batch");
        None
    };
    let concurrency = verifier_runtime.cfg.concurrency.max(1);
    match &verifier {
        Some(_) => info!(
            batch_id,
            items = spec.items.len(),
            base = %verifier_runtime.cfg.url,
            concurrency,
            "verifying recipients with Stalwart"
        ),
        None => warn!(
            batch_id,
            items = spec.items.len(),
            "verifier disabled; contacts will be added without verification"
        ),
    }
    let checks: Vec<(QueueItem, Verdict, String)> = match &verifier {
        Some(verifier) => {
            futures::stream::iter(spec.items.iter().cloned())
                .map(|item| {
                    let verifier = verifier.clone();
                    async move {
                        let (verdict, detail) = verifier.check_detailed(&item.email).await;
                        (item, verdict, detail)
                    }
                })
                .buffer_unordered(concurrency)
                .collect()
                .await
        }
        None => spec
            .items
            .iter()
            .cloned()
            .map(|item| (item, Verdict::Valid, "verification disabled".to_string()))
            .collect(),
    };

    let now = crate::now();
    let mut added = 0i64;
    let mut paused = false;

    for (item, verdict, detail) in checks {
        match verdict {
            Verdict::Invalid => {
                let error = format!("verifier: invalid ({detail})");
                info!(email = %item.email, %detail, "verifier rejected recipient");
                sqlx::query(
                    "UPDATE queue SET status = 'invalid', error = ?, updated_at = ?
                     WHERE id = ?",
                )
                .bind(&error)
                .bind(now)
                .bind(item.id)
                .execute(&state.pool)
                .await?;
            }
            Verdict::Retry => {
                let attempts = item.attempts + 1;
                let status = if attempts >= verifier_runtime.cfg.max_attempts {
                    "failed"
                } else {
                    "pending"
                };
                let error = format!("verifier: retry ({detail})");
                warn!(
                    email = %item.email,
                    %detail,
                    attempts,
                    status,
                    "verifier could not decide; not adding contact"
                );
                sqlx::query(
                    "UPDATE queue
                     SET status = ?, attempts = ?, batch_id = NULL,
                         error = ?, updated_at = ?
                     WHERE id = ?",
                )
                .bind(status)
                .bind(attempts)
                .bind(&error)
                .bind(now)
                .bind(item.id)
                .execute(&state.pool)
                .await?;
            }
            Verdict::Valid => {
                info!(email = %item.email, %detail, "verifier accepted recipient");
                if paused {
                    release_item(&state.pool, item.id, "account cooling down", now).await?;
                    continue;
                }

                let contact = match client.create_contact(&item.email).await {
                    Ok(contact_id) => client.add_to_segment(&contact_id).await.map(|_| contact_id),
                    Err(error) => Err(error),
                };

                match contact {
                    Ok(contact_id) => {
                        sqlx::query(
                            "UPDATE queue
                             SET status = 'contact_added', resend_contact_id = ?, error = NULL,
                                 updated_at = ?
                             WHERE id = ?",
                        )
                        .bind(&contact_id)
                        .bind(now)
                        .bind(item.id)
                        .execute(&state.pool)
                        .await?;
                        sqlx::query(
                            "INSERT INTO contacts (account_id, contact_id, email, segment_id, created_at)
                             VALUES (?, ?, ?, ?, ?)
                             ON CONFLICT(account_id, contact_id) DO UPDATE SET removed_at = NULL",
                        )
                        .bind(account.id)
                        .bind(&contact_id)
                        .bind(&item.email)
                        .bind(&account.segment_id)
                        .bind(now)
                        .execute(&state.pool)
                        .await?;
                        added += 1;
                    }
                    Err(error) => {
                        if error.needs_cooldown() {
                            accounts::set_cooldown(&state.pool, account.id, 600, "create contact")
                                .await?;
                            paused = true;
                        }
                        warn!(email = %item.email, error = %error, "adding contact to resend failed");
                        release_item(&state.pool, item.id, &error.to_string(), now).await?;
                    }
                }
            }
        }
    }

    if added == 0 {
        fail_batch(&state.pool, batch_id, "no valid recipients").await?;
        warn!(batch_id, "batch had no valid recipients");
        return Ok(());
    }

    if added < 5 {
        warn!(
            batch_id,
            added, "small batch: content may be personalized per recipient"
        );
    }

    let unsubscribe_enabled = settings::resend_unsubscribe_settings(&state.pool)
        .await?
        .enabled;
    let (html, text) = crate::rewrite::prepare_content(&content.html, &content.text);
    let (html, text) = if unsubscribe_enabled {
        inject_resend_unsubscribe(&html, &text)
    } else {
        (html, text)
    };
    let html = if html.trim().is_empty() {
        format!("<pre>{}</pre>", escape_html(&text))
    } else {
        html
    };

    let idempotency = format!("relay-batch-{batch_id}");
    let Some(from_address) = accounts::next_from_address(&state.pool, account.id).await? else {
        fail_batch(&state.pool, batch_id, "account has no From addresses").await?;
        anyhow::bail!("account {} has no From addresses", account.id);
    };
    let broadcast_name = format_broadcast_name(batch_id, &content.subject);
    match client
        .create_broadcast(BroadcastRequest {
            name: &broadcast_name,
            from: &from_address,
            subject: &content.subject,
            html: &html,
            text: &text,
            reply_to: content.reply_to.as_deref().or(account.reply_to.as_deref()),
            idempotency: &idempotency,
        })
        .await
    {
        Ok(broadcast_id) => {
            let mut tx = state.pool.begin().await?;
            sqlx::query(
                "UPDATE batches SET broadcast_id = ?, status = 'sending', updated_at = ? WHERE id = ?",
            )
            .bind(&broadcast_id)
            .bind(now)
            .bind(batch_id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE queue
                 SET status = 'broadcast_created', broadcast_id = ?, updated_at = ?
                 WHERE batch_id = ? AND status = 'contact_added'",
            )
            .bind(&broadcast_id)
            .bind(now)
            .bind(batch_id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;

            accounts::mark_used(&state.pool, account.id).await?;
            info!(
                batch_id,
                %broadcast_id,
                account_id = account.id,
                recipients = added,
                "broadcast created"
            );
        }
        Err(error) => {
            if error.needs_cooldown() {
                accounts::set_cooldown(&state.pool, account.id, 600, "create broadcast").await?;
            }
            fail_batch(&state.pool, batch_id, &error.to_string()).await?;
            sqlx::query(
                "UPDATE queue SET status = 'failed', error = ?, updated_at = ?
                 WHERE batch_id = ? AND status = 'contact_added'",
            )
            .bind(error.to_string())
            .bind(now)
            .bind(batch_id)
            .execute(&state.pool)
            .await?;
            warn!(batch_id, error = %error, "broadcast creation failed");
        }
    }

    Ok(())
}

struct Content {
    subject: String,
    html: String,
    text: String,
    reply_to: Option<String>,
}

async fn load_content(pool: &SqlitePool, message_id: i64) -> Result<Content> {
    let row = sqlx::query_as::<_, (String, Option<String>, Option<String>, String)>(
        "SELECT subject, html, text, headers FROM messages WHERE id = ?",
    )
    .bind(message_id)
    .fetch_one(pool)
    .await?;

    let headers: serde_json::Value = serde_json::from_str(&row.3).unwrap_or_default();
    let reply_to = headers
        .get("Reply-To")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    Ok(Content {
        subject: row.0,
        html: row.1.unwrap_or_default(),
        text: row.2.unwrap_or_default(),
        reply_to,
    })
}

fn build_client(state: &Arc<AppState>, account: &Account) -> Result<ResendClient> {
    let api_key = accounts::api_key(account, &state.enc_key)?;
    Ok(ResendClient::new(
        &state.cfg.resend,
        &state.http,
        api_key,
        account.segment_id.clone(),
    ))
}

async fn create_batch(state: &Arc<AppState>, account: &Account, spec: &BatchSpec) -> Result<i64> {
    let now = crate::now();
    let mut tx = state.pool.begin().await?;

    let result = sqlx::query(
        "INSERT INTO batches (content_hash, account_id, status, created_at, updated_at)
         VALUES (?, ?, 'creating', ?, ?)",
    )
    .bind(&spec.content_hash)
    .bind(account.id)
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    let batch_id = result.last_insert_rowid();

    for item in &spec.items {
        sqlx::query(
            "UPDATE queue
             SET status = 'verifying', batch_id = ?, resend_account_id = ?, updated_at = ?
             WHERE id = ?",
        )
        .bind(batch_id)
        .bind(account.id)
        .bind(now)
        .bind(item.id)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    debug!(
        batch_id,
        account_id = account.id,
        size = spec.items.len(),
        "batch claimed"
    );
    Ok(batch_id)
}

async fn release_item(pool: &SqlitePool, item_id: i64, error: &str, now: i64) -> Result<()> {
    sqlx::query(
        "UPDATE queue SET status = 'pending', batch_id = NULL, error = ?, updated_at = ?
         WHERE id = ?",
    )
    .bind(error)
    .bind(now)
    .bind(item_id)
    .execute(pool)
    .await?;
    Ok(())
}

async fn finalize_batch(pool: &SqlitePool, batch_id: i64) -> Result<()> {
    let now = crate::now();
    let mut tx = pool.begin().await?;
    sqlx::query(
        "UPDATE queue SET status = 'sent', updated_at = ?
         WHERE batch_id = ? AND status = 'broadcast_created'",
    )
    .bind(now)
    .bind(batch_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE batches SET status = 'sent', updated_at = ? WHERE id = ?")
        .bind(now)
        .bind(batch_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

async fn fail_batch(pool: &SqlitePool, batch_id: i64, reason: &str) -> Result<()> {
    sqlx::query("UPDATE batches SET status = 'failed', error = ?, updated_at = ? WHERE id = ?")
        .bind(reason)
        .bind(crate::now())
        .bind(batch_id)
        .execute(pool)
        .await?;
    Ok(())
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

const MAX_BROADCAST_NAME_LEN: usize = 70;

fn format_broadcast_name(batch_id: i64, subject: &str) -> String {
    let prefix = format!("Resend Relay - batch {batch_id} - ");
    let prefix_len = prefix.chars().count();
    if prefix_len >= MAX_BROADCAST_NAME_LEN {
        return truncate(&prefix, MAX_BROADCAST_NAME_LEN);
    }
    let subject = subject.trim();
    if subject.is_empty() {
        return prefix.trim_end_matches(" - ").to_string();
    }
    format!(
        "{prefix}{}",
        truncate(subject, MAX_BROADCAST_NAME_LEN - prefix_len)
    )
}

fn truncate(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        return value.to_string();
    }
    if max <= 3 {
        return value.chars().take(max).collect();
    }
    let mut out: String = value.chars().take(max - 3).collect();
    out.push_str("...");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broadcast_name_respects_resend_70_char_limit() {
        let subject = "8 Things Men Find Unattractive (But Won't Tell You)";
        let name = format_broadcast_name(42, subject);
        assert_eq!(name.chars().count(), MAX_BROADCAST_NAME_LEN);
        assert!(name.starts_with("Resend Relay - batch 42 - "));
        assert!(name.ends_with("..."));
    }

    #[test]
    fn broadcast_name_keeps_short_and_exact_subjects() {
        assert_eq!(
            format_broadcast_name(7, "Hello"),
            "Resend Relay - batch 7 - Hello"
        );

        let prefix = "Resend Relay - batch 7 - ";
        let exact_subject = "a".repeat(MAX_BROADCAST_NAME_LEN - prefix.chars().count());
        let exact_name = format_broadcast_name(7, &exact_subject);
        assert_eq!(exact_name.chars().count(), MAX_BROADCAST_NAME_LEN);
        assert!(!exact_name.ends_with("..."));

        let over_subject = "a".repeat(MAX_BROADCAST_NAME_LEN - prefix.chars().count() + 1);
        let over_name = format_broadcast_name(7, &over_subject);
        assert_eq!(over_name.chars().count(), MAX_BROADCAST_NAME_LEN);
        assert!(over_name.ends_with("..."));
    }

    #[test]
    fn broadcast_name_handles_empty_and_unicode_subjects() {
        assert_eq!(format_broadcast_name(5, "   "), "Resend Relay - batch 5");

        let unicode = "é".repeat(100);
        let name = format_broadcast_name(5, &unicode);
        assert_eq!(name.chars().count(), MAX_BROADCAST_NAME_LEN);
        assert!(name.ends_with("..."));
    }
}
