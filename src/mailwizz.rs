use crate::{crypto, AppState};
use anyhow::{ensure, Result};
use reqwest::Url;
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
pub(crate) struct Patch {
    enabled: bool,
    url: String,
    #[serde(default)]
    api_key: String,
}

pub(crate) async fn view(s: &AppState) -> Result<Value> {
    let (enabled, url, key_set): (bool, String, bool) =
        sqlx::query_as("SELECT enabled,url,key_enc != '' FROM mailwizz_config")
            .fetch_one(&s.pool)
            .await?;
    Ok(json!({"enabled":enabled,"url":url,"key_set":key_set}))
}

pub(crate) async fn save(s: &AppState, p: Patch) -> Result<()> {
    let url = p.url.trim().trim_end_matches('/');
    if !url.is_empty() {
        let u = Url::parse(url)?;
        ensure!(
            u.scheme() == "https"
                && u.host().is_some()
                && u.username().is_empty()
                && u.password().is_none()
                && u.query().is_none()
                && u.fragment().is_none(),
            "Enter an HTTPS API base URL without credentials or query parameters"
        );
    }
    let mut tx = s.pool.begin().await?;
    let (old, mut key): (String, String) =
        sqlx::query_as("SELECT url,key_enc FROM mailwizz_config")
            .fetch_one(&mut *tx)
            .await?;
    if old != url {
        key.clear();
    }
    if !p.api_key.trim().is_empty() {
        key = crypto::encrypt(&s.enc_key, p.api_key.trim())?;
    }
    ensure!(
        !p.enabled
            || (!url.is_empty()
                && !key.is_empty()
                && !s.cfg.resend.webhook_secret.trim().is_empty()),
        "Set the API URL, API key and Resend webhook secret before enabling forwarding"
    );
    sqlx::query("UPDATE mailwizz_config SET enabled=?,url=?,key_enc=?")
        .bind(p.enabled)
        .bind(url)
        .bind(key)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

// Only extract identifiers; never send credentials to a URL from an email or webhook.
fn route(raw: &str) -> Option<(&str, &str, Option<&str>)> {
    let path = raw
        .split(['?', '#'])
        .next()?
        .split_once("://")?
        .1
        .split_once('/')?
        .1;
    let tail = path
        .strip_prefix("campaigns/")
        .or_else(|| path.rsplit_once("/campaigns/").map(|(_, tail)| tail))?;
    let parts: Vec<_> = tail.trim_end_matches('/').split('/').collect();
    let valid = |id: &str| {
        !id.is_empty()
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    };
    match parts.as_slice() {
        [c, "track-opening", s] if valid(c) && valid(s) => Some((c, s, None)),
        [c, "track-url", s, h] if valid(c) && valid(s) && valid(h) => Some((c, s, Some(h))),
        _ => None,
    }
}

fn endpoint(html: &str, clicked: Option<&str>) -> Option<String> {
    let mut routes = html
        .split(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '<' | '>'))
        .filter_map(route);
    let (campaign, subscriber, first) = routes.next()?;
    let wanted = match clicked {
        Some(link) => {
            let (c, _, hash) = route(link)?;
            if c != campaign {
                return None;
            }
            Some(hash?)
        }
        None => None,
    };
    let mut found = first == wanted;
    for (c, s, h) in routes {
        if (c, s) != (campaign, subscriber) {
            return None;
        }
        found |= h == wanted;
    }
    match wanted {
        None => Some(format!("campaigns/{campaign}/track-opening/{subscriber}")),
        Some(h) if found => Some(format!("campaigns/{campaign}/track-url/{subscriber}/{h}")),
        _ => None,
    }
}

pub(crate) async fn forward(
    s: &AppState,
    id: &str,
    broadcast: &str,
    email: &str,
    click: Option<&str>,
) -> Result<()> {
    let Some((base, key)) = sqlx::query_as::<_, (String, String)>(
        "SELECT url,key_enc FROM mailwizz_config WHERE enabled=1",
    )
    .fetch_optional(&s.pool)
    .await?
    else {
        return Ok(());
    };
    let rows:Vec<String>=sqlx::query_scalar("SELECT coalesce(m.html,'') FROM queue q JOIN messages m ON m.id=q.message_id JOIN batches b ON b.id=q.batch_id WHERE b.broadcast_id=? AND q.email=? AND NOT EXISTS (SELECT 1 FROM queue other WHERE other.message_id=q.message_id AND other.id!=q.id) LIMIT 2").bind(broadcast).bind(email.trim().to_ascii_lowercase()).fetch_all(&s.pool).await?;
    let [html] = rows.as_slice() else {
        return Ok(());
    };
    let Some(path) = endpoint(html, click) else {
        return Ok(());
    };
    let key = crypto::decrypt(&s.enc_key, &key)?;
    let now = crate::now();
    let claimed=sqlx::query("INSERT INTO mailwizz_forwarded(event_id,claimed_at) VALUES(?,?) ON CONFLICT(event_id) DO UPDATE SET claimed_at=excluded.claimed_at WHERE done=0 AND claimed_at < ?").bind(id).bind(now).bind(now-60).execute(&s.pool).await?.rows_affected();
    if claimed == 0 {
        let done: bool = sqlx::query_scalar("SELECT done FROM mailwizz_forwarded WHERE event_id=?")
            .bind(id)
            .fetch_one(&s.pool)
            .await?;
        ensure!(done, "forward in progress");
        return Ok(());
    }
    let result = deliver(&base, &path, &key).await;
    if result.is_ok() {
        sqlx::query("UPDATE mailwizz_forwarded SET done=1 WHERE event_id=?")
            .bind(id)
            .execute(&s.pool)
            .await?;
    } else {
        sqlx::query("DELETE FROM mailwizz_forwarded WHERE event_id=? AND done=0")
            .bind(id)
            .execute(&s.pool)
            .await?;
    }
    result
}

async fn deliver(base: &str, path: &str, key: &str) -> Result<()> {
    let response: Value = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(8))
        .build()?
        .get(format!("{base}/{path}"))
        .header("X-Api-Key", key)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(
        response["status"] == "success",
        "MailWizz rejected tracking"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{
        matchers::{header, method, path},
        Mock, MockServer, ResponseTemplate,
    };
    #[tokio::test]
    async fn click_for_shared_body_uses_actual_recipient() {
        let body = r#"<img src="https://mw/campaigns/c/track-opening/b"><a href="https://mw/campaigns/c/track-url/b/hash">"#;
        assert_eq!(
            endpoint(body, None).as_deref(),
            Some("campaigns/c/track-opening/b")
        );
        assert!(endpoint(body, Some("https://mw/campaigns/c/track-url/a/unknown")).is_none());
        let target = endpoint(body, Some("https://mw/campaigns/c/track-url/a/hash")).unwrap();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/campaigns/c/track-url/b/hash"))
            .and(header("X-Api-Key", "test"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status":"success"})))
            .expect(1)
            .mount(&server)
            .await;
        deliver(&server.uri(), &target, "test").await.unwrap();
    }
}
