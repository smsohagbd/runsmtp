use aes_gcm::aead::rand_core::RngCore;
use aes_gcm::aead::OsRng;
use anyhow::{bail, Result};
use argon2::{
    password_hash::{rand_core::OsRng as ArgonOsRng, PasswordHasher, SaltString},
    Argon2, PasswordHash, PasswordVerifier,
};
use sqlx::SqlitePool;

pub const COOKIE_NAME: &str = "relay_session";
pub const SESSION_SECS: i64 = 7 * 24 * 3600;

pub const DEFAULT_ADMIN_USERNAME: &str = "smsohag";
const DEFAULT_ADMIN_PASSWORD: &str = "SOhag999@#";

pub async fn ensure_default_admin(pool: &SqlitePool) -> Result<()> {
    let password = DEFAULT_ADMIN_PASSWORD.to_string();
    let hash = tokio::task::spawn_blocking(move || hash_password(&password)).await??;

    let existing: Option<i64> = sqlx::query_scalar("SELECT id FROM admin_users WHERE username = ?")
        .bind(DEFAULT_ADMIN_USERNAME)
        .fetch_optional(pool)
        .await?;

    match existing {
        Some(id) => {
            sqlx::query("UPDATE admin_users SET password_hash = ? WHERE id = ?")
                .bind(hash)
                .bind(id)
                .execute(pool)
                .await?;
        }
        None => {
            sqlx::query(
                "INSERT INTO admin_users (username, password_hash, created_at) VALUES (?, ?, ?)",
            )
            .bind(DEFAULT_ADMIN_USERNAME)
            .bind(hash)
            .bind(crate::now())
            .execute(pool)
            .await?;
        }
    }

    Ok(())
}

pub async fn user_count(pool: &SqlitePool) -> Result<i64> {
    let count = sqlx::query_scalar("SELECT COUNT(*) FROM admin_users")
        .fetch_one(pool)
        .await?;
    Ok(count)
}

pub async fn create_user(pool: &SqlitePool, username: &str, password: &str) -> Result<i64> {
    let username = username.trim();
    if username.len() < 3 {
        bail!("username must be at least 3 characters");
    }
    if password.len() < 8 {
        bail!("password must be at least 8 characters");
    }

    let password = password.to_string();
    let hash = tokio::task::spawn_blocking(move || hash_password(&password)).await??;

    let result = sqlx::query(
        "INSERT INTO admin_users (username, password_hash, created_at) VALUES (?, ?, ?)",
    )
    .bind(username)
    .bind(hash)
    .bind(crate::now())
    .execute(pool)
    .await
    .map_err(|error| {
        if error.to_string().to_ascii_lowercase().contains("unique") {
            anyhow::anyhow!("username already exists")
        } else {
            error.into()
        }
    })?;

    Ok(result.last_insert_rowid())
}

pub async fn authenticate(
    pool: &SqlitePool,
    username: &str,
    password: &str,
) -> Result<Option<i64>> {
    let row: Option<(i64, String)> =
        sqlx::query_as("SELECT id, password_hash FROM admin_users WHERE username = ?")
            .bind(username.trim())
            .fetch_optional(pool)
            .await?;

    let Some((user_id, hash)) = row else {
        return Ok(None);
    };

    let password = password.to_string();
    let ok = tokio::task::spawn_blocking(move || verify_password(&hash, &password))
        .await
        .unwrap_or(false);

    Ok(ok.then_some(user_id))
}

pub async fn create_session(pool: &SqlitePool, user_id: i64) -> Result<String> {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    let token = hex::encode(bytes);

    let now = crate::now();
    sqlx::query("DELETE FROM sessions WHERE expires_at <= ?")
        .bind(now)
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO sessions (token, user_id, expires_at, created_at) VALUES (?, ?, ?, ?)",
    )
    .bind(&token)
    .bind(user_id)
    .bind(now + SESSION_SECS)
    .bind(now)
    .execute(pool)
    .await?;

    Ok(token)
}

pub async fn session_username(pool: &SqlitePool, token: &str) -> Result<Option<String>> {
    let row: Option<(String, i64)> = sqlx::query_as(
        "SELECT u.username, s.expires_at
         FROM sessions s JOIN admin_users u ON u.id = s.user_id
         WHERE s.token = ?",
    )
    .bind(token)
    .fetch_optional(pool)
    .await?;

    match row {
        Some((username, expires_at)) if expires_at > crate::now() => Ok(Some(username)),
        Some(_) => {
            delete_session(pool, token).await?;
            Ok(None)
        }
        None => Ok(None),
    }
}

pub async fn delete_session(pool: &SqlitePool, token: &str) -> Result<()> {
    sqlx::query("DELETE FROM sessions WHERE token = ?")
        .bind(token)
        .execute(pool)
        .await?;
    Ok(())
}

pub fn session_cookie(token: &str) -> String {
    format!("{COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={SESSION_SECS}")
}

pub fn clear_cookie() -> String {
    format!("{COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0")
}

pub fn token_from_cookie_header(header: &str) -> Option<String> {
    header.split(';').find_map(|part| {
        let (key, value) = part.trim().split_once('=')?;
        (key == COOKIE_NAME && !value.is_empty()).then(|| value.to_string())
    })
}

pub fn hash_password(password: &str) -> Result<String> {
    let salt = SaltString::generate(&mut ArgonOsRng);
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|error| anyhow::anyhow!("hashing password: {error}"))?;
    Ok(hash.to_string())
}

fn verify_password(hash: &str, password: &str) -> bool {
    match PasswordHash::new(hash) {
        Ok(parsed) => Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok(),
        Err(_) => false,
    }
}
