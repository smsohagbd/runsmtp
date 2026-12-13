use std::{net::SocketAddr, path::Path};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::crypto;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub smtp: SmtpConfig,
    pub queue: QueueConfig,
    pub batch: BatchConfig,
    pub db: DbConfig,
    pub admin: AdminConfig,
    pub verifier: VerifierConfig,
    pub resend: ResendConfig,
    pub retention: RetentionConfig,
    pub security: SecurityConfig,
    pub log: LogConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SmtpConfig {
    pub bind: SocketAddr,
    pub username: String,
    pub password_hash: String,
}

impl Default for SmtpConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([0, 0, 0, 0], 1035)),
            username: "mailwizz".to_string(),
            password_hash: String::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct QueueConfig {
    pub max_size: i64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct BatchConfig {
    pub size: i64,
    pub interval_secs: u64,
}

impl Default for BatchConfig {
    fn default() -> Self {
        Self {
            size: 20,
            interval_secs: 60,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct DbConfig {
    pub path: String,
}

impl Default for DbConfig {
    fn default() -> Self {
        Self {
            path: "relay.db".to_string(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct AdminConfig {
    pub bind: SocketAddr,
    pub token: String,
}

impl Default for AdminConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([127, 0, 0, 1], 8080)),
            token: String::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct VerifierConfig {
    pub url: String,
    pub method: String,
    pub username: Option<String>,
    pub password: String,
    pub timeout_secs: u64,
    pub concurrency: usize,
    pub max_attempts: i64,
    pub valid_path: String,
    pub invalid_path: Option<String>,
    pub valid_status: Option<u16>,
    pub invalid_status: Option<u16>,
}

impl Default for VerifierConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            method: "POST".to_string(),
            username: None,
            password: String::new(),
            timeout_secs: 10,
            concurrency: 10,
            max_attempts: 5,
            valid_path: "valid".to_string(),
            invalid_path: None,
            valid_status: None,
            invalid_status: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ResendConfig {
    pub base_url: String,
    pub min_interval_ms: u64,
    pub inject_unsubscribe: bool,
    pub webhook_secret: String,
}

impl Default for ResendConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.resend.com".to_string(),
            min_interval_ms: 100,
            inject_unsubscribe: true,
            webhook_secret: String::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct RetentionConfig {
    pub interval_secs: u64,
    pub max_contacts: i64,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            interval_secs: 120,
            max_contacts: 500,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SecurityConfig {
    pub encryption_key: String,
    pub key_file: String,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            encryption_key: String::new(),
            key_file: "relay.key".to_string(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LogConfig {
    pub level: String,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: "info".to_string(),
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let mut cfg = if path.exists() {
            let raw = std::fs::read_to_string(path)
                .with_context(|| format!("reading {}", path.display()))?;
            toml::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?
        } else {
            eprintln!(
                "warning: {} not found, using defaults + environment overrides",
                path.display()
            );
            Config::default()
        };
        cfg.apply_env();
        cfg.validate()?;
        Ok(cfg)
    }

    fn apply_env(&mut self) {
        if let Ok(v) = std::env::var("SMTP_BIND") {
            if let Ok(a) = v.parse() {
                self.smtp.bind = a;
            }
        }
        if let Ok(v) = std::env::var("SMTP_USERNAME") {
            self.smtp.username = v;
        }
        if let Ok(v) = std::env::var("SMTP_PASSWORD_HASH") {
            self.smtp.password_hash = v;
        }
        if let Ok(v) = std::env::var("QUEUE_MAX_SIZE") {
            if let Ok(n) = v.parse() {
                self.queue.max_size = n;
            }
        }
        if let Ok(v) = std::env::var("BATCH_SIZE") {
            if let Ok(n) = v.parse() {
                self.batch.size = n;
            }
        }
        if let Ok(v) = std::env::var("BATCH_INTERVAL_SECS") {
            if let Ok(n) = v.parse() {
                self.batch.interval_secs = n;
            }
        }
        if let Ok(v) = std::env::var("DB_PATH") {
            self.db.path = v;
        }
        if let Ok(v) = std::env::var("ADMIN_BIND") {
            if let Ok(a) = v.parse() {
                self.admin.bind = a;
            }
        }
        if let Ok(v) = std::env::var("ADMIN_TOKEN") {
            self.admin.token = v;
        }
        if let Ok(v) = std::env::var("VERIFIER_URL") {
            self.verifier.url = v;
        }
        if let Ok(v) = std::env::var("VERIFIER_METHOD") {
            self.verifier.method = v;
        }
        if let Ok(v) = std::env::var("VERIFIER_USERNAME") {
            self.verifier.username = Some(v);
        }
        if let Ok(v) = std::env::var("VERIFIER_PASSWORD") {
            self.verifier.password = v;
        }
        if let Ok(v) = std::env::var("VERIFIER_VALID_PATH") {
            self.verifier.valid_path = v;
        }
        if let Ok(v) = std::env::var("VERIFIER_INVALID_PATH") {
            self.verifier.invalid_path = Some(v);
        }
        if let Ok(v) = std::env::var("RESEND_BASE_URL") {
            self.resend.base_url = v;
        }
        if let Ok(v) = std::env::var("RESEND_MIN_INTERVAL_MS") {
            if let Ok(n) = v.parse() {
                self.resend.min_interval_ms = n;
            }
        }
        if let Ok(v) = std::env::var("RESEND_WEBHOOK_SECRET") {
            self.resend.webhook_secret = v;
        }
        if let Ok(v) = std::env::var("RETENTION_INTERVAL_SECS") {
            if let Ok(n) = v.parse() {
                self.retention.interval_secs = n;
            }
        }
        if let Ok(v) = std::env::var("RETENTION_MAX_CONTACTS") {
            if let Ok(n) = v.parse() {
                self.retention.max_contacts = n;
            }
        }
        if let Ok(v) = std::env::var("ENCRYPTION_KEY") {
            self.security.encryption_key = v;
        }
        if let Ok(v) = std::env::var("ENCRYPTION_KEY_FILE") {
            self.security.key_file = v;
        }
        if let Ok(v) = std::env::var("LOG_LEVEL") {
            self.log.level = v;
        }
    }

    fn validate(&self) -> Result<()> {
        if self.smtp.username.trim().is_empty() {
            bail!("smtp.username must not be empty");
        }
        if self.batch.size < 1 || self.batch.size > 50 {
            bail!("batch.size must be between 1 and 50");
        }
        if self.retention.max_contacts < 1 {
            bail!("retention.max_contacts must be at least 1");
        }
        if self.retention.interval_secs < 10 {
            bail!("retention.interval_secs must be at least 10");
        }
        if self.queue.max_size < 0 {
            bail!("queue.max_size must be 0 (unlimited) or positive");
        }
        if self.db.path.trim().is_empty() {
            bail!("db.path must not be empty");
        }
        if !self.security.encryption_key.trim().is_empty() {
            crypto::parse_key(&self.security.encryption_key)?;
        }
        Ok(())
    }

    pub fn encryption_key(&self) -> Result<[u8; 32]> {
        crypto::parse_key(&self.security.encryption_key)
    }

    pub fn load_key(&self) -> Result<[u8; 32]> {
        crypto::load_or_create_key(
            &self.security.encryption_key,
            std::path::Path::new(&self.security.key_file),
        )
    }
}
