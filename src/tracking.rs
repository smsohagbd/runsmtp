use anyhow::Result;
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use hmac::{Hmac, Mac};
use serde::Serialize;
use sha2::Sha256;
use sqlx::SqlitePool;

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

#[derive(Debug, Clone, Serialize)]
pub struct DayStat {
    pub date: String,
    pub opens: i64,
    pub clicks: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub range: String,
    pub start: i64,
    pub opens: i64,
    pub clicks: i64,
    pub unique_opens: i64,
    pub unique_clicks: i64,
    pub series: Vec<DayStat>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ContactRow {
    pub email: String,
    pub opens: i64,
    pub clicks: i64,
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

pub struct Event<'a> {
    pub event_id: &'a str,
    pub event_type: &'a str,
    pub email: &'a str,
    pub broadcast_id: Option<&'a str>,
    pub link: Option<&'a str>,
    pub subject: Option<&'a str>,
    pub occurred_at: i64,
}

pub async fn record(pool: &SqlitePool, event: &Event<'_>) -> Result<()> {
    sqlx::query(
        "INSERT OR IGNORE INTO tracking_events
         (event_id, event_type, email, broadcast_id, link, subject, occurred_at, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(event.event_id)
    .bind(event.event_type)
    .bind(event.email)
    .bind(event.broadcast_id)
    .bind(event.link)
    .bind(event.subject)
    .bind(event.occurred_at)
    .bind(crate::now())
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn summary(pool: &SqlitePool, range: Range) -> Result<Summary> {
    let start = range.start();

    let row: (Option<i64>, Option<i64>, Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT
           SUM(CASE WHEN event_type = 'email.opened' THEN 1 ELSE 0 END),
           SUM(CASE WHEN event_type = 'email.clicked' THEN 1 ELSE 0 END),
           COUNT(DISTINCT CASE WHEN event_type = 'email.opened' THEN email END),
           COUNT(DISTINCT CASE WHEN event_type = 'email.clicked' THEN email END)
         FROM tracking_events WHERE occurred_at >= ?",
    )
    .bind(start)
    .fetch_one(pool)
    .await?;

    let days = sqlx::query_as::<_, (String, i64, i64)>(
        "SELECT
           strftime('%Y-%m-%d', occurred_at, 'unixepoch') AS day,
           SUM(CASE WHEN event_type = 'email.opened' THEN 1 ELSE 0 END),
           SUM(CASE WHEN event_type = 'email.clicked' THEN 1 ELSE 0 END)
         FROM tracking_events WHERE occurred_at >= ?
         GROUP BY day ORDER BY day",
    )
    .bind(start)
    .fetch_all(pool)
    .await?;

    Ok(Summary {
        range: range.as_str().to_string(),
        start,
        opens: row.0.unwrap_or(0),
        clicks: row.1.unwrap_or(0),
        unique_opens: row.2.unwrap_or(0),
        unique_clicks: row.3.unwrap_or(0),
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
    range: Range,
    page: i64,
    per_page: i64,
) -> Result<ContactPage> {
    let start = range.start();
    let page = page.max(1);
    let per_page = per_page.clamp(1, 100);
    let offset = (page - 1) * per_page;

    let total: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT email) FROM tracking_events WHERE occurred_at >= ?",
    )
    .bind(start)
    .fetch_one(pool)
    .await?;

    let rows = sqlx::query_as::<_, (String, i64, i64, i64, Option<String>)>(
        "SELECT email,
                SUM(CASE WHEN event_type = 'email.opened' THEN 1 ELSE 0 END) AS opens,
                SUM(CASE WHEN event_type = 'email.clicked' THEN 1 ELSE 0 END) AS clicks,
                MAX(occurred_at) AS last_event,
                GROUP_CONCAT(DISTINCT CASE WHEN event_type = 'email.clicked' THEN link END) AS links
         FROM tracking_events
         WHERE occurred_at >= ?
         GROUP BY email
         ORDER BY last_event DESC
         LIMIT ? OFFSET ?",
    )
    .bind(start)
    .bind(per_page)
    .bind(offset)
    .fetch_all(pool)
    .await?;

    let items = rows
        .into_iter()
        .map(|(email, opens, clicks, last_event, links)| ContactRow {
            email,
            opens,
            clicks,
            last_event,
            links: links
                .unwrap_or_default()
                .split(',')
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .collect(),
        })
        .collect();

    Ok(ContactPage {
        items,
        total,
        page,
        per_page,
    })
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
