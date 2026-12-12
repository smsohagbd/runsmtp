use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::{
    config::{Config, VerifierConfig},
    crypto,
};

const KEY_SMTP_USERNAME: &str = "smtp.username";
const KEY_SMTP_PASSWORD_HASH: &str = "smtp.password_hash";
const KEY_BATCH_SIZE: &str = "batch.size";

const KEY_ENABLED: &str = "verifier.enabled";
const KEY_URL: &str = "verifier.url";
const KEY_METHOD: &str = "verifier.method";
const KEY_USERNAME: &str = "verifier.username";
const KEY_PASSWORD_ENC: &str = "verifier.password_enc";
const KEY_VALID_PATH: &str = "verifier.valid_path";
const KEY_INVALID_PATH: &str = "verifier.invalid_path";
const KEY_TIMEOUT: &str = "verifier.timeout_secs";
const KEY_CONCURRENCY: &str = "verifier.concurrency";
const KEY_MAX_ATTEMPTS: &str = "verifier.max_attempts";

#[derive(Debug, Clone, Serialize)]
pub struct VerifierSettings {
    pub enabled: bool,
    pub url: String,
    pub method: String,
    pub username: String,
    pub valid_path: String,
    pub invalid_path: String,
    pub timeout_secs: u64,
    pub concurrency: usize,
    pub max_attempts: i64,
    pub password_set: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct VerifierPatch {
    pub enabled: Option<bool>,
    pub url: Option<String>,
    pub method: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub valid_path: Option<String>,
    pub invalid_path: Option<String>,
    pub timeout_secs: Option<u64>,
    pub concurrency: Option<usize>,
    pub max_attempts: Option<i64>,
}

pub struct VerifierRuntime {
    pub enabled: bool,
    pub cfg: VerifierConfig,
}

#[derive(Debug, Clone, Serialize)]
pub struct SmtpSettings {
    pub username: String,
    pub password_set: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct SmtpPatch {
    pub username: Option<String>,
    pub password: Option<String>,
}

pub async fn seed(pool: &SqlitePool, cfg: &Config, enc_key: &[u8; 32]) -> Result<()> {
    let verifier = &cfg.verifier;
    let defaults = [
        (KEY_ENABLED, "true".to_string()),
        (KEY_URL, verifier.url.clone()),
        (KEY_METHOD, verifier.method.clone()),
        (KEY_USERNAME, verifier.username.clone().unwrap_or_default()),
        (KEY_VALID_PATH, verifier.valid_path.clone()),
        (
            KEY_INVALID_PATH,
            verifier.invalid_path.clone().unwrap_or_default(),
        ),
        (KEY_TIMEOUT, verifier.timeout_secs.to_string()),
        (KEY_CONCURRENCY, verifier.concurrency.to_string()),
        (KEY_MAX_ATTEMPTS, verifier.max_attempts.to_string()),
        (KEY_SMTP_USERNAME, cfg.smtp.username.clone()),
        (KEY_BATCH_SIZE, cfg.batch.size.to_string()),
    ];

    for (key, value) in defaults {
        sqlx::query("INSERT OR IGNORE INTO settings (key, value) VALUES (?, ?)")
            .bind(key)
            .bind(value)
            .execute(pool)
            .await?;
    }

    if !cfg.smtp.password_hash.is_empty() {
        seed_secret(pool, KEY_SMTP_PASSWORD_HASH, &cfg.smtp.password_hash).await?;
    }

    if !verifier.password.is_empty() {
        let encrypted = crypto::encrypt(enc_key, &verifier.password)?;
        seed_secret(pool, KEY_PASSWORD_ENC, &encrypted).await?;
    }

    Ok(())
}

async fn seed_secret(pool: &SqlitePool, key: &str, value: &str) -> Result<()> {
    let existing: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await?;
    if existing.is_none() {
        sqlx::query("INSERT OR IGNORE INTO settings (key, value) VALUES (?, ?)")
            .bind(key)
            .bind(value)
            .execute(pool)
            .await?;
    }
    Ok(())
}

pub async fn smtp_credentials(pool: &SqlitePool) -> Result<(String, String)> {
    let map = load(pool).await?;
    let username = map.get(KEY_SMTP_USERNAME).cloned().unwrap_or_default();
    let password_hash = map.get(KEY_SMTP_PASSWORD_HASH).cloned().unwrap_or_default();
    Ok((username, password_hash))
}

pub async fn smtp_settings(pool: &SqlitePool) -> Result<SmtpSettings> {
    let map = load(pool).await?;
    Ok(SmtpSettings {
        username: map.get(KEY_SMTP_USERNAME).cloned().unwrap_or_default(),
        password_set: map
            .get(KEY_SMTP_PASSWORD_HASH)
            .map(|value| !value.is_empty())
            .unwrap_or(false),
    })
}

pub async fn update_smtp(pool: &SqlitePool, patch: &SmtpPatch) -> Result<()> {
    if let Some(username) = &patch.username {
        let username = username.trim();
        if username.is_empty() {
            bail!("smtp username must not be empty");
        }
        set(pool, KEY_SMTP_USERNAME, username).await?;
    }
    if let Some(password) = &patch.password {
        if !password.is_empty() {
            if password.len() < 6 {
                bail!("smtp password must be at least 6 characters");
            }
            let password = password.clone();
            let hash = tokio::task::spawn_blocking(move || crate::auth::hash_password(&password))
                .await??;
            set(pool, KEY_SMTP_PASSWORD_HASH, &hash).await?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct BatchSettings {
    pub size: i64,
}

pub async fn batch_settings(pool: &SqlitePool, fallback: i64) -> Result<BatchSettings> {
    let map = load(pool).await?;
    let size = map
        .get(KEY_BATCH_SIZE)
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(fallback)
        .clamp(1, 50);
    Ok(BatchSettings { size })
}

pub async fn update_batch_size(pool: &SqlitePool, size: i64) -> Result<()> {
    if !(1..=50).contains(&size) {
        bail!("batch size must be between 1 and 50");
    }
    set(pool, KEY_BATCH_SIZE, &size.to_string()).await
}

pub async fn verifier_settings(pool: &SqlitePool) -> Result<VerifierSettings> {
    let map = load(pool).await?;
    Ok(VerifierSettings {
        enabled: map.get(KEY_ENABLED).map(|v| v == "true").unwrap_or(true),
        url: map.get(KEY_URL).cloned().unwrap_or_default(),
        method: map
            .get(KEY_METHOD)
            .cloned()
            .unwrap_or_else(|| "POST".to_string()),
        username: map.get(KEY_USERNAME).cloned().unwrap_or_default(),
        valid_path: map
            .get(KEY_VALID_PATH)
            .cloned()
            .unwrap_or_else(|| "valid".to_string()),
        invalid_path: map.get(KEY_INVALID_PATH).cloned().unwrap_or_default(),
        timeout_secs: map
            .get(KEY_TIMEOUT)
            .and_then(|v| v.parse().ok())
            .unwrap_or(10),
        concurrency: map
            .get(KEY_CONCURRENCY)
            .and_then(|v| v.parse().ok())
            .unwrap_or(10),
        max_attempts: map
            .get(KEY_MAX_ATTEMPTS)
            .and_then(|v| v.parse().ok())
            .unwrap_or(5),
        password_set: map
            .get(KEY_PASSWORD_ENC)
            .map(|v| !v.is_empty())
            .unwrap_or(false),
    })
}

pub async fn verifier_runtime(
    pool: &SqlitePool,
    enc_key: &[u8; 32],
    fallback: &VerifierConfig,
) -> Result<VerifierRuntime> {
    let map = load(pool).await?;

    let password = match map.get(KEY_PASSWORD_ENC).filter(|value| !value.is_empty()) {
        Some(encrypted) => crypto::decrypt(enc_key, encrypted)?,
        None => fallback.password.clone(),
    };

    let cfg = VerifierConfig {
        url: map
            .get(KEY_URL)
            .cloned()
            .unwrap_or_else(|| fallback.url.clone()),
        method: map
            .get(KEY_METHOD)
            .cloned()
            .unwrap_or_else(|| fallback.method.clone()),
        username: map
            .get(KEY_USERNAME)
            .cloned()
            .filter(|value| !value.is_empty())
            .or_else(|| fallback.username.clone()),
        password,
        timeout_secs: map
            .get(KEY_TIMEOUT)
            .and_then(|v| v.parse().ok())
            .unwrap_or(fallback.timeout_secs),
        concurrency: map
            .get(KEY_CONCURRENCY)
            .and_then(|v| v.parse().ok())
            .unwrap_or(fallback.concurrency),
        max_attempts: map
            .get(KEY_MAX_ATTEMPTS)
            .and_then(|v| v.parse().ok())
            .unwrap_or(fallback.max_attempts),
        valid_path: map
            .get(KEY_VALID_PATH)
            .cloned()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| fallback.valid_path.clone()),
        invalid_path: map
            .get(KEY_INVALID_PATH)
            .cloned()
            .filter(|value| !value.is_empty())
            .or_else(|| fallback.invalid_path.clone()),
        valid_status: fallback.valid_status,
        invalid_status: fallback.invalid_status,
    };

    Ok(VerifierRuntime {
        enabled: map.get(KEY_ENABLED).map(|v| v == "true").unwrap_or(true),
        cfg,
    })
}

pub async fn update_verifier(
    pool: &SqlitePool,
    enc_key: &[u8; 32],
    patch: &VerifierPatch,
) -> Result<()> {
    if let Some(enabled) = patch.enabled {
        set(pool, KEY_ENABLED, if enabled { "true" } else { "false" }).await?;
    }
    if let Some(url) = &patch.url {
        set(pool, KEY_URL, url.trim()).await?;
    }
    if let Some(method) = &patch.method {
        let method = method.trim().to_ascii_uppercase();
        if method != "GET" && method != "POST" {
            bail!("method must be GET or POST");
        }
        set(pool, KEY_METHOD, &method).await?;
    }
    if let Some(username) = &patch.username {
        set(pool, KEY_USERNAME, username.trim()).await?;
    }
    if let Some(password) = &patch.password {
        let value = if password.is_empty() {
            String::new()
        } else {
            crypto::encrypt(enc_key, password)?
        };
        set(pool, KEY_PASSWORD_ENC, &value).await?;
    }
    if let Some(valid_path) = &patch.valid_path {
        set(pool, KEY_VALID_PATH, valid_path.trim()).await?;
    }
    if let Some(invalid_path) = &patch.invalid_path {
        set(pool, KEY_INVALID_PATH, invalid_path.trim()).await?;
    }
    if let Some(timeout_secs) = patch.timeout_secs {
        if timeout_secs == 0 {
            bail!("timeout_secs must be at least 1");
        }
        set(pool, KEY_TIMEOUT, &timeout_secs.to_string()).await?;
    }
    if let Some(concurrency) = patch.concurrency {
        if concurrency == 0 {
            bail!("concurrency must be at least 1");
        }
        set(pool, KEY_CONCURRENCY, &concurrency.to_string()).await?;
    }
    if let Some(max_attempts) = patch.max_attempts {
        if max_attempts < 1 {
            bail!("max_attempts must be at least 1");
        }
        set(pool, KEY_MAX_ATTEMPTS, &max_attempts.to_string()).await?;
    }
    Ok(())
}

async fn load(pool: &SqlitePool) -> Result<std::collections::HashMap<String, String>> {
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT key, value FROM settings")
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().collect())
}

async fn set(pool: &SqlitePool, key: &str, value: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO settings (key, value) VALUES (?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(key)
    .bind(value)
    .execute(pool)
    .await?;
    Ok(())
}
