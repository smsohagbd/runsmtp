//! Stalwart recipient verification via the Email Delivery test API.
//!
//! `GET {base}/api/live/delivery/{email}?timeout={secs}` returns an SSE stream
//! of probes. `rcptToSuccess` means the remote MX accepted RCPT TO;
//! `rcptToError` means the mailbox was rejected; `completed` ends the stream.
//! TLS/DANE/MTA-STS errors are stage noise and not mailbox verdicts.

use std::time::Duration;

use anyhow::{Context, Result};
use futures::StreamExt;
use serde_json::Value;
use tracing::{debug, warn};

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
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(cfg.timeout_secs.max(1) + 5))
            .user_agent("resend-relay/0.1")
            .build()
            .context("building verifier http client")?;
        Ok(Self {
            cfg: cfg.clone(),
            http,
        })
    }

    pub async fn check(&self, email: &str) -> Verdict {
        self.check_detailed(email).await.0
    }

    pub async fn check_detailed(&self, email: &str) -> (Verdict, String) {
        let base = self.cfg.url.trim().trim_end_matches('/');
        if base.is_empty() || !(base.starts_with("http://") || base.starts_with("https://")) {
            warn!(%email, "verifier URL is empty or not http(s), skipping check");
            return (
                Verdict::Retry,
                "verifier URL is empty or not http(s)".to_string(),
            );
        }

        let url = format!(
            "{base}/api/live/delivery/{}?timeout={}",
            encode_path(email),
            self.cfg.timeout_secs.max(1)
        );
        let request = self.authorize(
            self.http
                .get(&url)
                .header("Accept", "text/event-stream")
                .header("Cache-Control", "no-cache"),
        );

        let response = match request.send().await {
            Ok(response) => response,
            Err(error) => {
                warn!(%email, error = %error, "stalwart delivery test could not connect");
                return (Verdict::Retry, format!("connect error: {error}"));
            }
        };

        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            let snippet: String = body.chars().take(180).collect();
            let hint = match status.as_u16() {
                401 => "wrong username or password".to_string(),
                403 => "account lacks LiveDeliveryTest permission".to_string(),
                404 => "this Stalwart build has no /api/live/delivery endpoint".to_string(),
                _ => snippet,
            };
            warn!(%email, %status, detail = %hint, "stalwart delivery test rejected the probe");
            return (Verdict::Retry, format!("HTTP {status}: {hint}"));
        }

        let mut buffer = String::new();
        let mut rcpt_error: Option<String> = None;
        let mut last_hint = String::new();
        let mut stream = response.bytes_stream();

        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(bytes) => buffer.push_str(&String::from_utf8_lossy(&bytes)),
                Err(error) => {
                    warn!(%email, error = %error, "stalwart delivery stream failed");
                    return finish(rcpt_error, &last_hint);
                }
            }

            for stage in take_stages(&mut buffer) {
                match classify_stage(&stage) {
                    Stage::Acceptable => return (Verdict::Valid, "rcptToSuccess".to_string()),
                    Stage::InvalidMailbox(reason) => rcpt_error = Some(reason),
                    Stage::Done => return finish(rcpt_error, &last_hint),
                    Stage::Continue => {
                        if let Some(hint) = stage_error_hint(&stage) {
                            last_hint = hint;
                        }
                    }
                }
            }
        }

        finish(rcpt_error, &last_hint)
    }

    /// Confirms the Stalwart admin credentials and `LiveDeliveryTest` permission.
    pub async fn check_credentials(&self) -> Result<(), String> {
        let base = self.cfg.url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err("Stalwart base URL is empty".into());
        }
        if !(base.starts_with("http://") || base.starts_with("https://")) {
            return Err("base URL must start with http:// or https://".into());
        }

        let url = format!("{base}/api/token/delivery");
        let response = self
            .authorize(self.http.get(&url))
            .send()
            .await
            .map_err(|error| format!("could not reach {base}: {error}"))?;
        let status = response.status();
        let body = response.text().await.unwrap_or_default();

        match status.as_u16() {
            200 => Ok(()),
            401 => Err("wrong username or password".into()),
            403 => Err("logged in, but this account lacks LiveDeliveryTest permission".into()),
            404 => Err("this Stalwart build has no /api/token/delivery endpoint".into()),
            other => Err(format!(
                "HTTP {other} {}",
                body.chars().take(180).collect::<String>()
            )),
        }
    }

    fn authorize(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self.cfg.username.as_deref().map(str::trim) {
            Some(username) if !username.is_empty() => {
                request.basic_auth(username, Some(&self.cfg.password))
            }
            _ => request,
        }
    }
}

fn finish(rcpt_error: Option<String>, last_hint: &str) -> (Verdict, String) {
    match rcpt_error {
        Some(reason) => {
            debug!(reason, "stalwart delivery test marked the mailbox invalid");
            (Verdict::Invalid, reason)
        }
        None => {
            let detail = if last_hint.is_empty() {
                "stream ended without an RCPT TO verdict".to_string()
            } else {
                format!("no RCPT TO verdict ({last_hint})")
            };
            debug!(detail, "stalwart delivery test retry");
            (Verdict::Retry, detail)
        }
    }
}

enum Stage {
    Acceptable,
    InvalidMailbox(String),
    Done,
    Continue,
}

fn classify_stage(stage: &Value) -> Stage {
    let kind = stage.get("type").and_then(Value::as_str).unwrap_or("");
    let reason = stage
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or(kind)
        .to_string();
    match kind {
        "rcptToSuccess" => Stage::Acceptable,
        "rcptToError" => Stage::InvalidMailbox(reason),
        "completed" => Stage::Done,
        _ => Stage::Continue,
    }
}

fn stage_error_hint(stage: &Value) -> Option<String> {
    let kind = stage.get("type").and_then(Value::as_str)?;
    if !(kind.ends_with("Error") || kind.ends_with("Failed")) {
        return None;
    }
    let reason = stage.get("reason").and_then(Value::as_str).unwrap_or(kind);
    Some(format!("{kind}: {reason}"))
}

fn take_stages(buffer: &mut String) -> Vec<Value> {
    if buffer.contains('\r') {
        *buffer = buffer.replace("\r\n", "\n").replace('\r', "\n");
    }

    let mut stages = Vec::new();
    while let Some(split) = buffer.find("\n\n") {
        let frame = buffer[..split].to_string();
        buffer.replace_range(..split + 2, "");
        for line in frame.lines() {
            let Some(data) = line.trim().strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data.is_empty() || data == "{}" {
                continue;
            }
            match serde_json::from_str::<Value>(data) {
                Ok(Value::Array(items)) => stages.extend(items),
                Ok(Value::Object(map)) => stages.push(Value::Object(map)),
                _ => {}
            }
        }
    }
    stages
}

fn encode_path(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 8);
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rcpt_success_is_acceptable() {
        assert!(matches!(
            classify_stage(&json!({ "type": "rcptToSuccess" })),
            Stage::Acceptable
        ));
    }

    #[test]
    fn rcpt_error_is_invalid_mailbox() {
        match classify_stage(&json!({ "type": "rcptToError", "reason": "550 user unknown" })) {
            Stage::InvalidMailbox(reason) => assert_eq!(reason, "550 user unknown"),
            _ => panic!("expected invalid mailbox"),
        }
    }

    #[test]
    fn tls_and_dane_errors_are_not_verdicts() {
        assert!(matches!(
            classify_stage(&json!({ "type": "tlsaLookupError", "reason": "bogus" })),
            Stage::Continue
        ));
        assert!(matches!(
            classify_stage(&json!({ "type": "daneVerifyError", "reason": "no match" })),
            Stage::Continue
        ));
    }

    #[test]
    fn sse_frames_are_unwrapped() {
        let mut buffer = "event: event\ndata: [{\"type\":\"rcptToStart\"}]\n\n\
event: event\ndata: [{\"type\":\"rcptToSuccess\",\"elapsed\":9}]\n\n"
            .to_string();
        let stages = take_stages(&mut buffer);
        assert_eq!(stages[0]["type"], "rcptToStart");
        assert!(matches!(classify_stage(&stages[1]), Stage::Acceptable));
    }

    #[test]
    fn email_path_is_encoded() {
        assert_eq!(
            encode_path("user+tag@example.com"),
            "user%2Btag%40example.com"
        );
    }
}
