use anyhow::Result;
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use hmac::{Hmac, Mac};
use serde::Serialize;
use sha2::Sha256;
use sqlx::SqlitePool;

use crate::resend::{accounts, client::ResendClient};

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Range {
    Daily,
    Weekly,
    Monthly,
}

impl Range {
    pub fn parse(value: &str) -> Self {
        match value {
            "weekly" => Range::Weekly,
            "monthly" => Range::Monthly,
            _ => Range::Daily,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Range::Daily => "daily",
            Range::Weekly => "weekly",
            Range::Monthly => "monthly",
        }
    }

    pub fn start(self) -> i64 {
        let now = crate::now();
        match self {
            Range::Daily => now - now % 86_400,
            Range::Weekly => now - 7 * 86_400,
            Range::Monthly => now - 30 * 86_400,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Main,
    Resend,
}

impl Source {
    pub fn parse(value: &str) -> Self {
        match value {
            "resend" => Source::Resend,
            _ => Source::Main,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Source::Main => "main",
            Source::Resend => "resend",
        }
    }
}

/// Main tracking reads the verified view (webhook events whose timestamp is
/// strictly after delivery/sent time). Resend history reads the imported
/// aggregate counts, which have no per-event timestamps.
#[derive(Debug, Clone)]
pub struct Query {
    pub source: Source,
    pub range: Range,
    pub date: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
}

impl Query {
    pub fn new(range: Range) -> Self {
        Self {
            source: Source::Main,
            range,
            date: None,
            from: None,
            to: None,
        }
    }

    pub fn with_source(mut self, source: Source) -> Self {
        self.source = source;
        self
    }

    pub fn with_dates(mut self, from: Option<&str>, to: Option<&str>) -> Self {
        self.from = from.map(str::to_string);
        self.to = to.map(str::to_string);
        self
    }

    pub fn bounds(&self) -> (i64, i64) {
        let from = self.from.as_deref().filter(|value| !value.is_empty());
        let to = self.to.as_deref().filter(|value| !value.is_empty());
        if from.is_some() || to.is_some() {
            let mut start = from
                .and_then(day_bounds)
                .map(|(start, _)| start)
                .unwrap_or(0);
            let mut end = to
                .and_then(day_bounds)
                .map(|(_, end)| end)
                .unwrap_or_else(|| crate::now() + 1);
            if end < start {
                std::mem::swap(&mut start, &mut end);
            }
            return (start, end);
        }
        period_bounds(self.range, self.date.as_deref())
    }
}

fn table_for(source: Source) -> &'static str {
    match source {
        Source::Main => "dashboard_tracking_events",
        Source::Resend => "tracking_events",
    }
}

fn extra_for(source: Source) -> &'static str {
    match source {
        Source::Main => "",
        Source::Resend => " AND source = 'resend'",
    }
}

pub fn period_bounds(range: Range, date: Option<&str>) -> (i64, i64) {
    if let Some((start, end)) = date.and_then(day_bounds) {
        return (start, end);
    }
    (range.start(), crate::now() + 1)
}

fn day_bounds(value: &str) -> Option<(i64, i64)> {
    let parts: Vec<_> = value.split('-').collect();
    if parts.len() != 3 {
        return None;
    }
    let (Ok(year), Ok(month), Ok(day)) = (
        parts[0].parse::<i64>(),
        parts[1].parse::<i64>(),
        parts[2].parse::<i64>(),
    ) else {
        return None;
    };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let start = days_from_civil(year, month, day) * 86_400;
    Some((start, start + 86_400))
}

#[derive(Debug, Clone, Serialize)]
pub struct DayStat {
    pub date: String,
    pub opens: i64,
    pub clicks: i64,
}

type SummaryTotals = (
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);
type ContactExportRow = (String, i64, i64, i64, i64, i64, Option<String>);

#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub range: String,
    pub source: String,
    pub start: i64,
    pub opens: i64,
    pub clicks: i64,
    pub bounces: i64,
    pub complaints: i64,
    pub unique_opens: i64,
    pub unique_clicks: i64,
    pub series: Vec<DayStat>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ContactRow {
    pub email: String,
    pub opens: i64,
    pub clicks: i64,
    pub bounced: i64,
    pub complained: i64,
    pub last_event: i64,
    pub links: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ContactPage {
    pub items: Vec<ContactRow>,
    pub total: i64,
    pub page: i64,
    pub per_page: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct LinkRow {
    pub link: String,
    pub clicks: i64,
    pub unique_clicks: i64,
    pub last_click: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct LinkPage {
    pub items: Vec<LinkRow>,
    pub total: i64,
    pub page: i64,
    pub per_page: i64,
}

pub struct Event<'a> {
    pub event_id: &'a str,
    pub event_type: &'a str,
    pub email: &'a str,
    pub broadcast_id: Option<&'a str>,
    pub link: Option<&'a str>,
    pub subject: Option<&'a str>,
    pub occurred_at: i64,
    pub count: i64,
    pub source: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageTime {
    Sent,
    Delivered,
}

/// Remembers the sent/delivered timestamp of a Resend message id. The first
/// known time wins, so webhook retries cannot shift it.
pub async fn record_message_time(
    pool: &SqlitePool,
    email_id: &str,
    kind: MessageTime,
    at: i64,
) -> Result<()> {
    let sql = match kind {
        MessageTime::Sent => {
            "INSERT INTO tracking_message_times (email_id, sent_at) VALUES (?, ?)
             ON CONFLICT(email_id) DO UPDATE SET
               sent_at = COALESCE(tracking_message_times.sent_at, excluded.sent_at)"
        }
        MessageTime::Delivered => {
            "INSERT INTO tracking_message_times (email_id, delivered_at) VALUES (?, ?)
             ON CONFLICT(email_id) DO UPDATE SET
               delivered_at = COALESCE(tracking_message_times.delivered_at, excluded.delivered_at)"
        }
    };
    sqlx::query(sql)
        .bind(email_id)
        .bind(at)
        .execute(pool)
        .await?;
    Ok(())
}

/// Links an open/click event id to the Resend message id it belongs to.
pub async fn record_event_message(pool: &SqlitePool, event_id: &str, email_id: &str) -> Result<()> {
    sqlx::query("INSERT OR IGNORE INTO tracking_event_messages (event_id, email_id) VALUES (?, ?)")
        .bind(event_id)
        .bind(email_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// True when the event is a real (post-delivery) event shown in main tracking.
pub async fn is_main_event(pool: &SqlitePool, event_id: &str) -> Result<bool> {
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM dashboard_tracking_events WHERE event_id = ?")
            .bind(event_id)
            .fetch_one(pool)
            .await?;
    Ok(count > 0)
}

pub async fn record(pool: &SqlitePool, event: &Event<'_>) -> Result<()> {
    sqlx::query(
        "INSERT INTO tracking_events
         (event_id, event_type, email, broadcast_id, link, subject, occurred_at, count, source, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(event_id) DO UPDATE SET
           event_type = excluded.event_type,
           email = excluded.email,
           broadcast_id = excluded.broadcast_id,
           link = excluded.link,
           subject = excluded.subject,
           occurred_at = excluded.occurred_at,
           count = excluded.count,
           source = excluded.source",
    )
    .bind(event.event_id)
    .bind(event.event_type)
    .bind(event.email)
    .bind(event.broadcast_id)
    .bind(event.link)
    .bind(event.subject)
    .bind(event.occurred_at)
    .bind(event.count.max(1))
    .bind(event.source)
    .bind(crate::now())
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn summary(pool: &SqlitePool, query: &Query) -> Result<Summary> {
    let (start, end) = query.bounds();
    let table = table_for(query.source);
    let extra = extra_for(query.source);

    let row: SummaryTotals = sqlx::query_as(&format!(
        "SELECT
               SUM(CASE WHEN event_type = 'email.opened' THEN count ELSE 0 END),
               SUM(CASE WHEN event_type = 'email.clicked' THEN count ELSE 0 END),
               SUM(CASE WHEN event_type = 'email.bounced' THEN count ELSE 0 END),
               SUM(CASE WHEN event_type = 'email.complained' THEN count ELSE 0 END),
               COUNT(DISTINCT CASE WHEN event_type = 'email.opened' THEN email END),
               COUNT(DISTINCT CASE WHEN event_type = 'email.clicked' THEN email END)
              FROM {table} WHERE occurred_at >= ? AND occurred_at < ?{extra}"
    ))
    .bind(start)
    .bind(end)
    .fetch_one(pool)
    .await?;

    let days = sqlx::query_as::<_, (String, i64, i64)>(&format!(
        "SELECT
           strftime('%Y-%m-%d', occurred_at, 'unixepoch') AS day,
           SUM(CASE WHEN event_type = 'email.opened' THEN count ELSE 0 END),
           SUM(CASE WHEN event_type = 'email.clicked' THEN count ELSE 0 END)
          FROM {table} WHERE occurred_at >= ? AND occurred_at < ?{extra}
         GROUP BY day ORDER BY day"
    ))
    .bind(start)
    .bind(end)
    .fetch_all(pool)
    .await?;

    Ok(Summary {
        range: query.range.as_str().to_string(),
        source: query.source.as_str().to_string(),
        start,
        opens: row.0.unwrap_or(0),
        clicks: row.1.unwrap_or(0),
        bounces: row.2.unwrap_or(0),
        complaints: row.3.unwrap_or(0),
        unique_opens: row.4.unwrap_or(0),
        unique_clicks: row.5.unwrap_or(0),
        series: days
            .into_iter()
            .map(|(date, opens, clicks)| DayStat {
                date,
                opens,
                clicks,
            })
            .collect(),
    })
}

pub async fn contacts(
    pool: &SqlitePool,
    query: &Query,
    page: i64,
    per_page: i64,
) -> Result<ContactPage> {
    let (start, end) = query.bounds();
    let table = table_for(query.source);
    let extra = extra_for(query.source);
    let page = page.max(1);
    let per_page = per_page.clamp(1, 100);
    let offset = (page - 1) * per_page;

    let total: i64 = sqlx::query_scalar(&format!(
        "SELECT COUNT(DISTINCT email) FROM {table} WHERE occurred_at >= ? AND occurred_at < ?{extra}"
    ))
    .bind(start)
    .bind(end)
    .fetch_one(pool)
    .await?;

    let rows = sqlx::query_as::<_, ContactExportRow>(&format!(
        "SELECT email,
                SUM(CASE WHEN event_type = 'email.opened' THEN count ELSE 0 END) AS opens,
                SUM(CASE WHEN event_type = 'email.clicked' THEN count ELSE 0 END) AS clicks,
                SUM(CASE WHEN event_type = 'email.bounced' THEN count ELSE 0 END) AS bounced,
                SUM(CASE WHEN event_type = 'email.complained' THEN count ELSE 0 END) AS complained,
                MAX(occurred_at) AS last_event,
                GROUP_CONCAT(DISTINCT CASE WHEN event_type = 'email.clicked' THEN link END) AS links
         FROM {table}
          WHERE occurred_at >= ? AND occurred_at < ?{extra}
         GROUP BY email
         ORDER BY last_event DESC
         LIMIT ? OFFSET ?"
    ))
    .bind(start)
    .bind(end)
    .bind(per_page)
    .bind(offset)
    .fetch_all(pool)
    .await?;

    let items = rows
        .into_iter()
        .map(
            |(email, opens, clicks, bounced, complained, last_event, links)| ContactRow {
                email,
                opens,
                clicks,
                bounced,
                complained,
                last_event,
                links: links
                    .unwrap_or_default()
                    .split(',')
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
                    .collect(),
            },
        )
        .collect();

    Ok(ContactPage {
        items,
        total,
        page,
        per_page,
    })
}

pub async fn links(pool: &SqlitePool, query: &Query, page: i64, per_page: i64) -> Result<LinkPage> {
    let (start, end) = query.bounds();
    let table = table_for(query.source);
    let extra = extra_for(query.source);
    let page = page.max(1);
    let per_page = per_page.clamp(1, 100);
    let offset = (page - 1) * per_page;

    let total: i64 = sqlx::query_scalar(&format!(
        "SELECT COUNT(DISTINCT link) FROM {table}
          WHERE event_type = 'email.clicked' AND link IS NOT NULL AND link != ''
            AND occurred_at >= ? AND occurred_at < ?{extra}"
    ))
    .bind(start)
    .bind(end)
    .fetch_one(pool)
    .await?;

    let rows = sqlx::query_as::<_, (String, i64, i64, i64)>(&format!(
        "SELECT link, SUM(count), COUNT(DISTINCT email), MAX(occurred_at)
         FROM {table}
          WHERE event_type = 'email.clicked' AND link IS NOT NULL AND link != ''
            AND occurred_at >= ? AND occurred_at < ?{extra}
         GROUP BY link
         ORDER BY SUM(count) DESC, link ASC
         LIMIT ? OFFSET ?"
    ))
    .bind(start)
    .bind(end)
    .bind(per_page)
    .bind(offset)
    .fetch_all(pool)
    .await?;

    Ok(LinkPage {
        items: rows
            .into_iter()
            .map(|(link, clicks, unique_clicks, last_click)| LinkRow {
                link,
                clicks,
                unique_clicks,
                last_click,
            })
            .collect(),
        total,
        page,
        per_page,
    })
}

pub async fn export_csv(pool: &SqlitePool, query: &Query) -> Result<String> {
    let (start, end) = query.bounds();
    let table = table_for(query.source);
    let extra = extra_for(query.source);
    let rows = sqlx::query_as::<_, ContactExportRow>(&format!(
        "SELECT email,
                SUM(CASE WHEN event_type = 'email.opened' THEN count ELSE 0 END),
                SUM(CASE WHEN event_type = 'email.clicked' THEN count ELSE 0 END),
                SUM(CASE WHEN event_type = 'email.bounced' THEN count ELSE 0 END),
                SUM(CASE WHEN event_type = 'email.complained' THEN count ELSE 0 END),
                MAX(occurred_at),
                GROUP_CONCAT(DISTINCT CASE WHEN event_type = 'email.clicked' THEN link END)
         FROM {table}
         WHERE occurred_at >= ? AND occurred_at < ?{extra}
         GROUP BY email ORDER BY MAX(occurred_at) DESC"
    ))
    .bind(start)
    .bind(end)
    .fetch_all(pool)
    .await?;

    let mut csv = String::from("email,opens,clicks,bounced,complained,last_event,clicked_links\n");
    for (email, opens, clicks, bounced, complained, last_event, links) in rows {
        let values = [
            email,
            opens.to_string(),
            clicks.to_string(),
            bounced.to_string(),
            complained.to_string(),
            last_event.to_string(),
            links.unwrap_or_default(),
        ];
        csv.push_str(&values.map(|value| csv_field(&value)).join(","));
        csv.push('\n');
    }
    Ok(csv)
}

pub async fn export_links_csv(pool: &SqlitePool, query: &Query) -> Result<String> {
    let (start, end) = query.bounds();
    let table = table_for(query.source);
    let extra = extra_for(query.source);
    let rows = sqlx::query_as::<_, (String, i64, i64, i64)>(&format!(
        "SELECT link, SUM(count), COUNT(DISTINCT email), MAX(occurred_at)
         FROM {table}
          WHERE event_type = 'email.clicked' AND link IS NOT NULL AND link != ''
            AND occurred_at >= ? AND occurred_at < ?{extra}
         GROUP BY link ORDER BY SUM(count) DESC, link ASC"
    ))
    .bind(start)
    .bind(end)
    .fetch_all(pool)
    .await?;

    let mut csv = String::from("link,clicks,unique_clicks,last_click\n");
    for (link, clicks, unique_clicks, last_click) in rows {
        let values = [
            link,
            clicks.to_string(),
            unique_clicks.to_string(),
            last_click.to_string(),
        ];
        csv.push_str(&values.map(|value| csv_field(&value)).join(","));
        csv.push('\n');
    }
    Ok(csv)
}

fn csv_field(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

/// Pulls historical opens/clicks for one broadcast from Resend's recipients
/// endpoint. Safe to re-run: event ids are stable and upserted. These events
/// are stored with source = "resend" and stay out of main tracking.
pub async fn sync_broadcast(
    pool: &SqlitePool,
    client: &ResendClient,
    broadcast_id: &str,
    occurred_at: i64,
) -> Result<i64> {
    let mut stored = 0i64;

    for kind in ["opened", "clicked", "bounced", "complained"] {
        let mut after: Option<String> = None;
        loop {
            let value = client
                .broadcast_recipients(broadcast_id, kind, after.as_deref())
                .await?;
            let Some(rows) = value.get("data").and_then(|v| v.as_array()) else {
                break;
            };
            if rows.is_empty() {
                break;
            }

            for row in rows {
                let email = row
                    .get("email")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                if email.is_empty() {
                    continue;
                }
                let count = row
                    .get("count")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(1)
                    .max(1);

                if kind != "clicked" {
                    let event_type = match kind {
                        "opened" => "email.opened",
                        "bounced" => "email.bounced",
                        _ => "email.complained",
                    };
                    let event_id = format!("resend:{broadcast_id}:{kind}:{email}");
                    record(
                        pool,
                        &Event {
                            event_id: &event_id,
                            event_type,
                            email,
                            broadcast_id: Some(broadcast_id),
                            link: None,
                            subject: None,
                            occurred_at,
                            count,
                            source: "resend",
                        },
                    )
                    .await?;
                    stored += 1;
                    continue;
                }

                let links = row
                    .get("clicked_links")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                if links.is_empty() {
                    let event_id = format!("resend:{broadcast_id}:clicked:{email}");
                    record(
                        pool,
                        &Event {
                            event_id: &event_id,
                            event_type: "email.clicked",
                            email,
                            broadcast_id: Some(broadcast_id),
                            link: None,
                            subject: None,
                            occurred_at,
                            count,
                            source: "resend",
                        },
                    )
                    .await?;
                    stored += 1;
                    continue;
                }
                for link in links {
                    let url = link.get("url").and_then(|v| v.as_str()).unwrap_or_default();
                    let clicks = link
                        .get("clicks")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(1)
                        .max(1);
                    let event_id = format!("resend:{broadcast_id}:clicked:{email}:{url}");
                    record(
                        pool,
                        &Event {
                            event_id: &event_id,
                            event_type: "email.clicked",
                            email,
                            broadcast_id: Some(broadcast_id),
                            link: Some(url),
                            subject: None,
                            occurred_at,
                            count: clicks,
                            source: "resend",
                        },
                    )
                    .await?;
                    stored += 1;
                }
            }

            let has_more = value
                .get("has_more")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let cursor = rows
                .last()
                .and_then(|row| row.get("id"))
                .and_then(|v| v.as_str())
                .map(str::to_string);
            match (has_more, cursor) {
                (true, Some(cursor)) => after = Some(cursor),
                _ => break,
            }
        }
    }

    Ok(stored)
}

/// Backfills tracking for recent sent/cleaned batches that have a broadcast id.
pub async fn sync_recent(state: &crate::AppState, limit: i64) -> Result<(i64, i64)> {
    sync_batches(state, Some(limit)).await
}

pub async fn sync_all(state: &crate::AppState) -> Result<(i64, i64)> {
    sync_batches(state, None).await
}

async fn sync_batches(state: &crate::AppState, limit: Option<i64>) -> Result<(i64, i64)> {
    let since = crate::now() - 90 * 86_400;
    let rows = sqlx::query_as::<_, (i64, String, i64, i64)>(
        "SELECT id, broadcast_id, account_id, updated_at FROM batches
         WHERE broadcast_id IS NOT NULL AND status IN ('sent', 'cleaned') AND (? OR (updated_at >= ?
         AND (tracking_synced_at IS NULL OR tracking_synced_at <= ?)))
         ORDER BY tracking_synced_at ASC, id DESC LIMIT ?",
    )
    .bind(limit.is_none())
    .bind(since)
    .bind(crate::now() - 86_400)
    .bind(limit.unwrap_or(-1))
    .fetch_all(&state.pool)
    .await?;

    let mut batches = 0i64;
    let mut events = 0i64;
    for (id, broadcast_id, account_id, occurred_at) in rows {
        let Some(account) = accounts::get(&state.pool, account_id).await? else {
            continue;
        };
        let api_key = match accounts::api_key(&account, &state.enc_key) {
            Ok(api_key) => api_key,
            Err(error) => {
                tracing::warn!(account_id, error = %error, "skipping broadcast sync");
                continue;
            }
        };
        let client = ResendClient::new(
            &state.cfg.resend,
            &state.http,
            api_key,
            account.segment_id.clone(),
        );
        match sync_broadcast(&state.pool, &client, &broadcast_id, occurred_at).await {
            Ok(stored) => {
                sqlx::query("UPDATE batches SET tracking_synced_at = ? WHERE id = ?")
                    .bind(crate::now())
                    .bind(id)
                    .execute(&state.pool)
                    .await?;
                events += stored;
                batches += 1;
            }
            Err(error) => {
                tracing::warn!(%broadcast_id, error = %error, "broadcast tracking sync failed");
            }
        }
    }

    Ok((batches, events))
}

/// Verifies a Svix webhook signature (Resend uses Svix headers).
pub fn verify_svix(
    secret: &str,
    id: &str,
    timestamp: &str,
    signature_header: &str,
    body: &[u8],
) -> bool {
    let secret = secret.trim();
    let secret = secret.strip_prefix("whsec_").unwrap_or(secret);
    let Ok(key) = B64.decode(secret) else {
        return false;
    };
    let Ok(timestamp_number) = timestamp.parse::<i64>() else {
        return false;
    };
    if (crate::now() - timestamp_number).abs() > 300 {
        return false;
    }

    let mut mac = match HmacSha256::new_from_slice(&key) {
        Ok(mac) => mac,
        Err(_) => return false,
    };
    mac.update(format!("{id}.{timestamp}.").as_bytes());
    mac.update(body);
    let expected = mac.finalize().into_bytes();

    signature_header.split(' ').any(|part| {
        part.strip_prefix("v1,")
            .and_then(|signature| B64.decode(signature).ok())
            .map(|bytes| bytes == expected.as_slice())
            .unwrap_or(false)
    })
}

/// Parses the ISO-8601 timestamps Resend sends (UTC, `...Z`).
pub fn parse_iso8601(value: &str) -> Option<i64> {
    if value.len() < 19 {
        return None;
    }
    let year: i64 = value.get(0..4)?.parse().ok()?;
    let month: i64 = value.get(5..7)?.parse().ok()?;
    let day: i64 = value.get(8..10)?.parse().ok()?;
    let hour: i64 = value.get(11..13)?.parse().ok()?;
    let minute: i64 = value.get(14..16)?.parse().ok()?;
    let second: i64 = value.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let shifted_month = (month + 9) % 12;
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_resend_timestamps() {
        assert_eq!(parse_iso8601("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_iso8601("2026-02-22T23:41:12.126Z"),
            Some(1_771_803_672)
        );
        assert_eq!(parse_iso8601("not-a-date"), None);
    }

    #[test]
    fn checks_svix_signature() {
        let secret = "whsec_dGVzdC1zZWNyZXQ=";
        let id = "msg_1";
        let timestamp = crate::now().to_string();
        let body = br#"{"type":"email.opened"}"#;

        let key = B64.decode("dGVzdC1zZWNyZXQ=").unwrap();
        let mut mac = HmacSha256::new_from_slice(&key).unwrap();
        mac.update(format!("{id}.{timestamp}.").as_bytes());
        mac.update(body);
        let signature = B64.encode(mac.finalize().into_bytes());
        let header = format!("v1,{signature}");

        assert!(verify_svix(secret, id, &timestamp, &header, body));
        assert!(!verify_svix(secret, id, &timestamp, &header, b"tampered"));
    }
}
