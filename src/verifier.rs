use std::time::Duration;

use anyhow::{Context, Result};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde_json::Value;
use tracing::warn;

use crate::config::VerifierConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Valid,
    Invalid,
    Retry,
}

#[derive(Clone)]
pub struct Verifier {
    cfg: VerifierConfig,
    http: reqwest::Client,
}

impl Verifier {
    pub fn new(cfg: &VerifierConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(cfg.timeout_secs.max(1)))
            .user_agent("resend-relay/0.1")
            .build()
            .context("building verifier http client")?;
        Ok(Self {
            cfg: cfg.clone(),
            http,
        })
    }

    pub async fn check(&self, email: &str) -> Verdict {
        let encoded = utf8_percent_encode(email, NON_ALPHANUMERIC).to_string();
        let url = self.cfg.url.replace("{email}", &encoded);

        let mut request = if self.cfg.method.eq_ignore_ascii_case("GET") {
            self.http.get(&url)
        } else {
            self.http
                .post(&url)
                .json(&serde_json::json!({ "email": email }))
        };

        if let Some(username) = self.cfg.username.as_deref().filter(|u| !u.is_empty()) {
            request = request.basic_auth(username, Some(&self.cfg.password));
        }

        let response = match request.send().await {
            Ok(response) => response,
            Err(error) => {
                warn!(%email, error = %error, "verifier request failed, will retry");
                return Verdict::Retry;
            }
        };

        let status = response.status();
        if self.cfg.valid_status == Some(status.as_u16()) {
            return Verdict::Valid;
        }
        if self.cfg.invalid_status == Some(status.as_u16()) {
            return Verdict::Invalid;
        }
        if status.is_server_error() || status.as_u16() == 429 {
            warn!(%email, %status, "verifier returned retryable status");
            return Verdict::Retry;
        }
        if !status.is_success() {
            warn!(%email, %status, "verifier returned unexpected status, will retry");
            return Verdict::Retry;
        }

        let body: Value = match response.json().await {
            Ok(body) => body,
            Err(error) => {
                warn!(%email, error = %error, "verifier returned non-json body, will retry");
                return Verdict::Retry;
            }
        };

        if let Some(value) = lookup(&body, &self.cfg.valid_path) {
            match classify(value) {
                Some(Verdict::Valid) => return Verdict::Valid,
                Some(Verdict::Invalid) => return Verdict::Invalid,
                _ => {}
            }
        }

        if let Some(path) = self.cfg.invalid_path.as_deref() {
            if let Some(value) = lookup(&body, path) {
                if matches!(classify(value), Some(Verdict::Valid)) {
                    return Verdict::Invalid;
                }
            }
        }

        warn!(%email, "verifier response did not match the configured mapping, will retry");
        Verdict::Retry
    }
}

fn lookup<'a>(body: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = body;
    for segment in path.split('.').filter(|s| !s.is_empty()) {
        current = match current {
            Value::Object(map) => map.get(segment)?,
            Value::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

fn classify(value: &Value) -> Option<Verdict> {
    match value {
        Value::Bool(true) => Some(Verdict::Valid),
        Value::Bool(false) => Some(Verdict::Invalid),
        Value::Number(number) => Some(if number.as_i64().unwrap_or(0) != 0 {
            Verdict::Valid
        } else {
            Verdict::Invalid
        }),
        Value::String(text) => match text.to_ascii_lowercase().as_str() {
            "valid" | "deliverable" | "exists" | "true" | "ok" | "yes" => Some(Verdict::Valid),
            "invalid" | "undeliverable" | "not_found" | "false" | "no" => Some(Verdict::Invalid),
            _ => None,
        },
        _ => None,
    }
}
