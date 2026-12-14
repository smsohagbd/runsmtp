use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, SqlitePool};

use crate::crypto;

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct Account {
    pub id: i64,
    pub name: String,
    #[serde(skip)]
    pub api_key_enc: String,
    pub segment_id: String,
    pub from_address: String,
    pub from_addresses: String,
    pub from_address_index: i64,
    pub reply_to: Option<String>,
    pub enabled: i64,
    pub last_used_at: Option<i64>,
    pub cooldown_until: Option<i64>,
    pub fail_count: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct NewAccount {
    pub name: String,
    pub api_key: String,
    pub segment_id: String,
    pub from_address: String,
    #[serde(default)]
    pub from_addresses: Option<String>,
    #[serde(default)]
    pub reply_to: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AccountPatch {
    pub name: Option<String>,
    pub api_key: Option<String>,
    pub segment_id: Option<String>,
    pub from_address: Option<String>,
    pub from_addresses: Option<String>,
    pub reply_to: Option<String>,
    pub enabled: Option<bool>,
}

pub async fn create(pool: &SqlitePool, key: &[u8; 32], new: &NewAccount) -> Result<i64> {
    if new.name.trim().is_empty() {
        bail!("account name is required");
    }
    if !new.api_key.starts_with("re_") {
        bail!("api_key must be a full-access Resend key starting with re_");
    }
    if new.segment_id.trim().is_empty() {
        bail!("segment_id is required");
    }
    if new.from_address.trim().is_empty() {
        bail!("from_address is required");
    }
    let from_addresses =
        normalize_from_addresses(new.from_addresses.as_deref().unwrap_or(&new.from_address))?;

    let now = crate::now();
    let encrypted = crypto::encrypt(key, &new.api_key)?;
    let result = sqlx::query(
        "INSERT INTO accounts
         (name, api_key_enc, segment_id, from_address, from_addresses, reply_to, enabled, fail_count, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, 0, ?, ?)",
    )
    .bind(new.name.trim())
    .bind(encrypted)
    .bind(new.segment_id.trim())
    .bind(new.from_address.trim())
    .bind(&from_addresses)
    .bind(new.reply_to.as_deref().map(str::trim))
    .bind(i64::from(new.enabled.unwrap_or(true)))
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .context("inserting account")?;

    Ok(result.last_insert_rowid())
}

pub async fn list(pool: &SqlitePool) -> Result<Vec<Account>> {
    let rows = sqlx::query_as::<_, Account>("SELECT * FROM accounts ORDER BY id")
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn get(pool: &SqlitePool, id: i64) -> Result<Option<Account>> {
    let row = sqlx::query_as::<_, Account>("SELECT * FROM accounts WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

pub async fn update(
    pool: &SqlitePool,
    key: &[u8; 32],
    id: i64,
    patch: &AccountPatch,
) -> Result<bool> {
    let Some(current) = get(pool, id).await? else {
        return Ok(false);
    };

    let name = patch.name.clone().unwrap_or(current.name);
    let segment_id = patch.segment_id.clone().unwrap_or(current.segment_id);
    let from_address = patch.from_address.clone().unwrap_or(current.from_address);
    let from_addresses = match &patch.from_addresses {
        Some(value) => normalize_from_addresses(value)?,
        None if patch.from_address.is_some() => normalize_from_addresses(&from_address)?,
        None => current.from_addresses,
    };
    let reply_to = match &patch.reply_to {
        Some(value) if value.trim().is_empty() => None,
        Some(value) => Some(value.clone()),
        None => current.reply_to,
    };
    let enabled = patch.enabled.map(i64::from).unwrap_or(current.enabled);
    let api_key_enc = match &patch.api_key {
        Some(api_key) if !api_key.trim().is_empty() => crypto::encrypt(key, api_key.trim())?,
        _ => current.api_key_enc,
    };

    sqlx::query(
        "UPDATE accounts
         SET name = ?, api_key_enc = ?, segment_id = ?, from_address = ?, from_addresses = ?, reply_to = ?,
             enabled = ?, updated_at = ?
         WHERE id = ?",
    )
    .bind(name)
    .bind(api_key_enc)
    .bind(segment_id)
    .bind(from_address)
    .bind(from_addresses)
    .bind(reply_to)
    .bind(enabled)
    .bind(crate::now())
    .bind(id)
    .execute(pool)
    .await?;

    Ok(true)
}

pub async fn delete(pool: &SqlitePool, id: i64) -> Result<bool> {
    let result = sqlx::query("DELETE FROM accounts WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn next_enabled(pool: &SqlitePool) -> Result<Option<Account>> {
    let rows = sqlx::query_as::<_, Account>(
        "SELECT * FROM accounts WHERE enabled = 1
         ORDER BY COALESCE(last_used_at, 0) ASC, id ASC",
    )
    .fetch_all(pool)
    .await?;

    let now = crate::now();
    Ok(rows
        .into_iter()
        .find(|account| account.cooldown_until.is_none_or(|until| until <= now)))
}

pub async fn next_available(pool: &SqlitePool) -> Result<Option<Account>> {
    let now = crate::now();
    let account = sqlx::query_as::<_, Account>(
        "SELECT accounts.* FROM accounts
         WHERE enabled = 1
           AND (cooldown_until IS NULL OR cooldown_until <= ?)
           AND NOT EXISTS (
               SELECT 1 FROM batches
               WHERE batches.account_id = accounts.id
                 AND batches.status IN ('creating', 'sending', 'sent')
           )
         ORDER BY COALESCE(last_used_at, 0) ASC, id ASC
         LIMIT 1",
    )
    .bind(now)
    .fetch_optional(pool)
    .await?;
    Ok(account)
}

pub async fn mark_used(pool: &SqlitePool, id: i64) -> Result<()> {
    let now = crate::now();
    sqlx::query(
        "UPDATE accounts SET last_used_at = ?, fail_count = 0, updated_at = ? WHERE id = ?",
    )
    .bind(now)
    .bind(now)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn next_from_address(pool: &SqlitePool, id: i64) -> Result<Option<String>> {
    let mut tx = pool.begin().await?;
    let row: Option<(String, i64)> =
        sqlx::query_as("SELECT from_addresses, from_address_index FROM accounts WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((addresses, index)) = row else {
        return Ok(None);
    };

    let addresses: Vec<&str> = addresses
        .lines()
        .map(str::trim)
        .filter(|address| !address.is_empty())
        .collect();
    if addresses.is_empty() {
        return Ok(None);
    }
    let selected = (index.rem_euclid(addresses.len() as i64)) as usize;
    sqlx::query("UPDATE accounts SET from_address_index = ?, updated_at = ? WHERE id = ?")
        .bind((selected + 1) as i64)
        .bind(crate::now())
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some(addresses[selected].to_string()))
}

fn normalize_from_addresses(value: &str) -> Result<String> {
    let mut addresses = Vec::new();
    for address in value.lines().map(str::trim).filter(|s| !s.is_empty()) {
        if !address.contains('@') {
            bail!("each From address must contain an @ sign");
        }
        if !addresses.contains(&address) {
            addresses.push(address);
        }
    }
    if addresses.is_empty() {
        bail!("at least one From address is required");
    }
    Ok(addresses.join("\n"))
}

pub async fn set_cooldown(pool: &SqlitePool, id: i64, seconds: i64, reason: &str) -> Result<()> {
    let now = crate::now();
    sqlx::query(
        "UPDATE accounts
         SET cooldown_until = ?, fail_count = fail_count + 1, updated_at = ?
         WHERE id = ?",
    )
    .bind(now + seconds.max(1))
    .bind(now)
    .bind(id)
    .execute(pool)
    .await?;
    tracing::warn!(
        account_id = id,
        seconds,
        reason,
        "resend account cooling down"
    );
    Ok(())
}

pub fn api_key(account: &Account, key: &[u8; 32]) -> Result<String> {
    crypto::decrypt(key, &account.api_key_enc)
}
