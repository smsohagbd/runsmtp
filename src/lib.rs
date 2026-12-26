pub mod admin;
pub mod auth;
pub mod config;
pub mod crypto;
pub mod db;
pub mod demo;
mod mailwizz;
pub mod queue;
pub mod resend;
pub mod retention;
pub mod rewrite;
pub mod scheduler;
pub mod settings;
pub mod smtp;
pub mod tracking;
pub mod verifier;

use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use sqlx::SqlitePool;

use crate::config::Config;

pub struct AppState {
    pub pool: SqlitePool,
    pub cfg: Arc<Config>,
    pub http: reqwest::Client,
    pub enc_key: [u8; 32],
    pub tick_lock: tokio::sync::Mutex<()>,
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
