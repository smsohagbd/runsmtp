use std::time::Duration;

use percent_encoding::{utf8_percent_encode, AsciiSet, CONTROLS};
use serde_json::{json, Value};
use tokio::sync::Mutex;
use tracing::debug;

use crate::config::ResendConfig;

const UNSUBSCRIBE_PLACEHOLDER: &str = "{{{RESEND_UNSUBSCRIBE_URL}}}";

#[derive(Debug, thiserror::Error)]
pub enum ResendError {
    #[error("resend rate limited (429)")]
    RateLimited,
    #[error("resend key rejected: {0}")]
    Unauthorized(String),
    #[error("resend api error {status}: {message}")]
    Api { status: u16, message: String },
    #[error("resend network error: {0}")]
    Network(String),
}

impl ResendError {
    pub fn needs_cooldown(&self) -> bool {
        match self {
            ResendError::RateLimited | ResendError::Unauthorized(_) => true,
            ResendError::Api { status, .. } => {
                matches!(*status, 401 | 403 | 429)
            }
            ResendError::Network(_) => false,
        }
    }
}

pub struct BroadcastRequest<'a> {
    pub name: &'a str,
    pub from: &'a str,
    pub subject: &'a str,
    pub html: &'a str,
    pub text: &'a str,
    pub reply_to: Option<&'a str>,
    pub idempotency: &'a str,
}

pub struct ResendClient {
    http: reqwest::Client,
    base: String,
    api_key: String,
    pub segment_id: String,
    min_interval: Duration,
    last_request: Mutex<tokio::time::Instant>,
}

impl ResendClient {
    pub fn new(
        cfg: &ResendConfig,
        http: &reqwest::Client,
        api_key: String,
        segment_id: String,
    ) -> Self {
        let min_interval = Duration::from_millis(cfg.min_interval_ms);
        Self {
            http: http.clone(),
            base: cfg.base_url.trim_end_matches('/').to_string(),
            api_key,
            segment_id,
            min_interval,
            last_request: Mutex::new(tokio::time::Instant::now() - Duration::from_secs(3600)),
        }
    }

    async fn throttle(&self) {
        if self.min_interval.is_zero() {
            return;
        }
        let mut last = self.last_request.lock().await;
        let elapsed = last.elapsed();
        if elapsed < self.min_interval {
            tokio::time::sleep(self.min_interval - elapsed).await;
        }
        *last = tokio::time::Instant::now();
    }

    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        idempotency: Option<&str>,
    ) -> Result<Value, ResendError> {
        self.throttle().await;
        let url = format!("{}{}", self.base, path);
        let mut request = self.http.request(method, url).bearer_auth(&self.api_key);
        if let Some(key) = idempotency {
            request = request.header("Idempotency-Key", key);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }

        let response = request
            .send()
            .await
            .map_err(|error| ResendError::Network(error.to_string()))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|error| ResendError::Network(error.to_string()))?;

        if status.is_success() {
            if text.trim().is_empty() {
                return Ok(Value::Null);
            }
            return serde_json::from_str(&text).map_err(|error| ResendError::Api {
                status: status.as_u16(),
                message: format!("invalid json: {error}"),
            });
        }

        let message: String = text.chars().take(300).collect();
        debug!(%status, %message, "resend request failed");
        Err(match status.as_u16() {
            429 => ResendError::RateLimited,
            401 | 403 => ResendError::Unauthorized(message),
            status => ResendError::Api { status, message },
        })
    }

    pub async fn create_contact(&self, email: &str) -> Result<String, ResendError> {
        let body = json!({ "email": email, "unsubscribed": false });
        let idempotency = format!("contact-{}", email.to_ascii_lowercase());
        match self
            .send(
                reqwest::Method::POST,
                "/contacts",
                Some(body),
                Some(&idempotency),
            )
            .await
        {
            Ok(value) => value
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| ResendError::Api {
                    status: 200,
                    message: "contact response missing id".to_string(),
                }),
            Err(ResendError::Api { status, .. }) if status == 409 || status == 422 => self
                .contact_id_by_email(email)
                .await?
                .ok_or_else(|| ResendError::Api {
                    status,
                    message: "contact already exists but lookup returned nothing".to_string(),
                }),
            Err(error) => Err(error),
        }
    }

    pub async fn contact_id_by_email(&self, email: &str) -> Result<Option<String>, ResendError> {
        let encoded = encode(email);
        match self
            .send(
                reqwest::Method::GET,
                &format!("/contacts/{encoded}"),
                None,
                None,
            )
            .await
        {
            Ok(value) => Ok(value.get("id").and_then(Value::as_str).map(str::to_string)),
            Err(ResendError::Api { status: 404, .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub async fn add_to_segment(&self, contact_id: &str) -> Result<(), ResendError> {
        let path = format!(
            "/contacts/{}/segments/{}",
            encode(contact_id),
            encode(&self.segment_id)
        );
        match self
            .send(reqwest::Method::POST, &path, Some(json!({})), None)
            .await
        {
            Ok(_) => Ok(()),
            Err(ResendError::Api { status, .. }) if status == 409 || status == 422 => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub async fn remove_from_segment(&self, contact_id: &str) -> Result<(), ResendError> {
        let path = format!(
            "/contacts/{}/segments/{}",
            encode(contact_id),
            encode(&self.segment_id)
        );
        match self.send(reqwest::Method::DELETE, &path, None, None).await {
            Ok(_) => Ok(()),
            Err(ResendError::Api { status: 404, .. }) => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub async fn delete_contact(&self, contact_id: &str) -> Result<(), ResendError> {
        let path = format!("/contacts/{}", encode(contact_id));
        match self.send(reqwest::Method::DELETE, &path, None, None).await {
            Ok(_) => Ok(()),
            Err(ResendError::Api { status: 404, .. }) => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub async fn list_segment_contact_ids(&self) -> Result<Vec<String>, ResendError> {
        let path = format!("/segments/{}/contacts?limit=100", encode(&self.segment_id));
        let value = self.send(reqwest::Method::GET, &path, None, None).await?;
        Ok(value
            .get("data")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default())
    }

    pub async fn check_segment(&self) -> Result<(), ResendError> {
        self.list_segment_contact_ids().await.map(|_| ())
    }

    pub async fn clear_segment(&self) -> Result<(), ResendError> {
        for _ in 0..10 {
            let ids = self.list_segment_contact_ids().await?;
            if ids.is_empty() {
                return Ok(());
            }
            for id in ids {
                self.remove_from_segment(&id).await?;
                self.delete_contact(&id).await?;
            }
        }
        Ok(())
    }

    pub async fn create_broadcast(
        &self,
        request: BroadcastRequest<'_>,
    ) -> Result<String, ResendError> {
        let BroadcastRequest {
            name,
            from,
            subject,
            html,
            text,
            reply_to,
            idempotency,
        } = request;
        let mut body = json!({
            "name": name,
            "segment_id": self.segment_id,
            "from": from,
            "subject": subject,
            "html": html,
            "send": true,
        });
        if !text.trim().is_empty() {
            body["text"] = json!(text);
        }
        if let Some(reply_to) = reply_to.filter(|value| !value.trim().is_empty()) {
            body["reply_to"] = json!(reply_to);
        }

        let value = self
            .send(
                reqwest::Method::POST,
                "/broadcasts",
                Some(body),
                Some(idempotency),
            )
            .await?;

        value
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| ResendError::Api {
                status: 200,
                message: "broadcast response missing id".to_string(),
            })
    }

    pub async fn broadcast_status(&self, broadcast_id: &str) -> Result<String, ResendError> {
        let path = format!("/broadcasts/{}", encode(broadcast_id));
        let value = self.send(reqwest::Method::GET, &path, None, None).await?;
        Ok(value
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string())
    }

    pub async fn broadcast_recipients(
        &self,
        broadcast_id: &str,
        kind: &str,
        after: Option<&str>,
    ) -> Result<Value, ResendError> {
        let mut path = format!(
            "/broadcasts/{}/recipients?type={}&limit=100",
            encode(broadcast_id),
            encode(kind)
        );
        if let Some(after) = after {
            path.push_str("&after=");
            path.push_str(&encode(after));
        }
        self.send(reqwest::Method::GET, &path, None, None).await
    }
}

fn encode(value: &str) -> String {
    const PATH_SEGMENT: &AsciiSet = &CONTROLS
        .add(b' ')
        .add(b'"')
        .add(b'#')
        .add(b'<')
        .add(b'>')
        .add(b'`')
        .add(b'{')
        .add(b'}')
        .add(b'%')
        .add(b'/')
        .add(b'\\')
        .add(b'?');
    utf8_percent_encode(value, PATH_SEGMENT).to_string()
}

pub fn ensure_unsubscribe(html: &str, text: &str) -> (String, String) {
    ensure_unsubscribe_with_url(html, text, None)
}

pub fn inject_resend_unsubscribe(html: &str, text: &str) -> (String, String) {
    if html.contains(UNSUBSCRIBE_PLACEHOLDER) || text.contains(UNSUBSCRIBE_PLACEHOLDER) {
        return (html.to_string(), text.to_string());
    }

    let html = format!(
        "{html}\n<p style=\"font-size:12px;color:#777\">Don&rsquo;t want these emails? <a href=\"{UNSUBSCRIBE_PLACEHOLDER}\">Unsubscribe</a></p>"
    );
    let text = format!("{text}\n\nUnsubscribe: {UNSUBSCRIBE_PLACEHOLDER}");
    (html, text)
}

pub fn ensure_unsubscribe_with_url(
    html: &str,
    text: &str,
    unsubscribe_url: Option<&str>,
) -> (String, String) {
    let has_unsubscribe = html.to_ascii_lowercase().contains("unsubscribe")
        || text.to_ascii_lowercase().contains("unsubscribe")
        || html.contains(UNSUBSCRIBE_PLACEHOLDER)
        || unsubscribe_url.is_some_and(|url| html.contains(url) || text.contains(url));
    if has_unsubscribe {
        return (html.to_string(), text.to_string());
    }

    let unsubscribe_url = unsubscribe_url.unwrap_or(UNSUBSCRIBE_PLACEHOLDER);
    let html_url = escape_html_attribute(unsubscribe_url);
    let html = format!(
        "{html}\n<p style=\"font-size:12px;color:#777\">Don&rsquo;t want these emails? <a href=\"{html_url}\">Unsubscribe</a></p>"
    );
    let text = format!("{text}\n\nUnsubscribe: {unsubscribe_url}");
    (html, text)
}

pub fn unsubscribe_url_from_header(header: &str) -> Option<&str> {
    header.split(',').find_map(|part| {
        let candidate = part.trim().trim_start_matches('<').trim_end_matches('>');
        (candidate.starts_with("https://") || candidate.starts_with("http://")).then_some(candidate)
    })
}

fn escape_html_attribute(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
