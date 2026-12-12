use std::{sync::Arc, time::Duration};

use anyhow::Result;
use tracing::{info, warn};

use crate::{
    resend::{accounts, client::ResendClient},
    AppState,
};

pub async fn run(state: Arc<AppState>) {
    let interval = Duration::from_secs(state.cfg.retention.interval_secs.max(10));
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        ticker.tick().await;
        if let Err(error) = prune_all(&state).await {
            warn!(error = %error, "contact retention failed");
        }
    }
}

/// Deletes the oldest contacts of each account once its live contact count is
/// above `retention.max_contacts`. Only contacts already removed from their
/// segment are eligible, so contacts of a broadcast that is still sending are
/// never touched.
pub async fn prune_all(state: &Arc<AppState>) -> Result<()> {
    let max_contacts = state.cfg.retention.max_contacts.max(1);

    for account in accounts::list(&state.pool).await? {
        let total: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM contacts WHERE account_id = ? AND deleted_at IS NULL",
        )
        .bind(account.id)
        .fetch_one(&state.pool)
        .await?;

        if total <= max_contacts {
            continue;
        }

        let excess = total - max_contacts;
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT id, contact_id FROM contacts
             WHERE account_id = ? AND deleted_at IS NULL AND removed_at IS NOT NULL
             ORDER BY id ASC LIMIT ?",
        )
        .bind(account.id)
        .bind(excess)
        .fetch_all(&state.pool)
        .await?;

        if rows.is_empty() {
            continue;
        }

        let api_key = accounts::api_key(&account, &state.enc_key)?;
        let client = ResendClient::new(
            &state.cfg.resend,
            &state.http,
            api_key,
            account.segment_id.clone(),
        );

        let mut deleted = 0i64;
        for (row_id, contact_id) in rows {
            match client.delete_contact(&contact_id).await {
                Ok(()) => {
                    sqlx::query("UPDATE contacts SET deleted_at = ? WHERE id = ?")
                        .bind(crate::now())
                        .bind(row_id)
                        .execute(&state.pool)
                        .await?;
                    deleted += 1;
                }
                Err(error) => {
                    if error.needs_cooldown() {
                        accounts::set_cooldown(&state.pool, account.id, 600, "prune contacts")
                            .await?;
                    }
                    warn!(
                        account_id = account.id,
                        %contact_id,
                        error = %error,
                        "contact prune stopped early"
                    );
                    break;
                }
            }
        }

        if deleted > 0 {
            info!(
                account_id = account.id,
                deleted,
                remaining = total - deleted,
                "pruned old contacts"
            );
        }
    }

    Ok(())
}
