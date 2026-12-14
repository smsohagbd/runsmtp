use std::{net::SocketAddr, sync::Arc};

use anyhow::{Context, Result};
use argon2::{Argon2, PasswordHash, PasswordVerifier};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter},
    net::{TcpListener, TcpStream},
};
use tracing::{debug, info, warn};

use crate::{queue, settings, AppState};

const MAX_LINE: usize = 4096;
const MAX_MESSAGE: usize = 25 * 1024 * 1024;
const MAX_AUTH_FAILURES: u32 = 5;

#[derive(Debug, Clone)]
pub struct ParsedMessage {
    pub from: String,
    pub subject: String,
    pub html: String,
    pub text: String,
    pub headers: Value,
    pub content_hash: String,
}

#[derive(Default)]
struct Session {
    authed: bool,
    from: Option<String>,
    rcpts: Vec<String>,
    auth_failures: u32,
}

enum DataRead {
    Message(String),
    TooLarge,
    Closed,
}

pub async fn serve(state: Arc<AppState>) -> Result<()> {
    let addr = state.cfg.smtp.bind;
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding smtp on {addr}"))?;
    info!(%addr, "smtp server listening");
    match settings::smtp_credentials(&state.pool).await {
        Ok((_, hash)) if hash.is_empty() => {
            warn!("SMTP login is not configured; set username/password in the admin dashboard")
        }
        Err(error) => warn!(error = %error, "could not read SMTP credentials"),
        _ => {}
    }

    loop {
        let (socket, peer) = listener.accept().await?;
        let state = state.clone();
        tokio::spawn(async move {
            if let Err(e) = handle(state, socket, peer).await {
                debug!(%peer, error = %e, "smtp session closed");
            }
        });
    }
}

async fn is_queue_full(pool: &sqlx::SqlitePool, max_size: i64) -> Result<bool> {
    if max_size <= 0 {
        return Ok(false);
    }
    Ok(queue::pending_count(pool).await? >= max_size)
}

async fn handle(state: Arc<AppState>, socket: TcpStream, peer: SocketAddr) -> Result<()> {
    let _ = socket.set_nodelay(true);
    let (read_half, write_half) = socket.into_split();
    let mut reader = BufReader::new(read_half);
    let mut writer = BufWriter::new(write_half);

    reply(&mut writer, "220 resend-relay ESMTP ready").await?;
    let mut session = Session::default();

    loop {
        let Some(line) = read_line(&mut reader).await? else {
            break;
        };

        let split = line.find(' ').unwrap_or(line.len());
        let cmd = line[..split].to_ascii_uppercase();
        let arg = line[split..].trim_start();

        match cmd.as_str() {
            "EHLO" => {
                session.from = None;
                session.rcpts.clear();
                for line in [
                    "250-resend-relay",
                    "250-AUTH PLAIN LOGIN",
                    "250-SIZE 26214400",
                    "250-8BITMIME",
                    "250-PIPELINING",
                    "250 HELP",
                ] {
                    reply(&mut writer, line).await?;
                }
            }
            "HELO" => {
                session.from = None;
                session.rcpts.clear();
                reply(&mut writer, "250 resend-relay").await?;
            }
            "AUTH" => {
                if !handle_auth(&state, &mut session, arg, &mut reader, &mut writer).await? {
                    break;
                }
            }
            "MAIL" => {
                if !require_auth(&session, &mut writer).await? {
                    continue;
                }
                if session.from.is_some() {
                    reply(&mut writer, "503 5.5.1 Nested MAIL command").await?;
                    continue;
                }
                if is_queue_full(&state.pool, state.cfg.queue.max_size).await? {
                    reply(&mut writer, "452 4.3.1 Queue is full, try again later").await?;
                    continue;
                }
                let Some(from) = parse_path(arg) else {
                    reply(&mut writer, "501 5.5.4 Invalid MAIL FROM syntax").await?;
                    continue;
                };
                session.from = Some(from);
                session.rcpts.clear();
                reply(&mut writer, "250 2.1.0 Ok").await?;
            }
            "RCPT" => {
                if !require_auth(&session, &mut writer).await? {
                    continue;
                }
                if session.from.is_none() {
                    reply(&mut writer, "503 5.5.1 Need MAIL before RCPT").await?;
                    continue;
                }
                match parse_path(arg) {
                    Some(rcpt) if rcpt.contains('@') => {
                        session.rcpts.push(rcpt);
                        reply(&mut writer, "250 2.1.5 Ok").await?;
                    }
                    _ => {
                        reply(&mut writer, "501 5.5.4 Invalid RCPT TO syntax").await?;
                    }
                }
            }
            "DATA" => {
                if !require_auth(&session, &mut writer).await? {
                    continue;
                }
                let Some(from) = session.from.clone() else {
                    reply(&mut writer, "503 5.5.1 Need MAIL before DATA").await?;
                    continue;
                };
                if session.rcpts.is_empty() {
                    reply(&mut writer, "503 5.5.1 Need RCPT before DATA").await?;
                    continue;
                }
                if is_queue_full(&state.pool, state.cfg.queue.max_size).await? {
                    reply(&mut writer, "452 4.3.1 Queue is full, try again later").await?;
                    continue;
                }

                reply(&mut writer, "354 End data with <CR><LF>.<CR><LF>").await?;

                match read_data(&mut reader).await? {
                    DataRead::Closed => break,
                    DataRead::TooLarge => {
                        reply(&mut writer, "552 5.3.4 Message exceeds size limit").await?;
                        break;
                    }
                    DataRead::Message(raw) => {
                        let mut parsed = parse_message(&raw);
                        if parsed.from.is_empty() {
                            parsed.from = from.clone();
                        }
                        if parsed.html.trim().is_empty() && parsed.text.trim().is_empty() {
                            warn!(peer = %peer, "rejecting message without text or html body");
                            reply(&mut writer, "550 5.6.0 Message has no text or html body")
                                .await?;
                            session.from = None;
                            session.rcpts.clear();
                            continue;
                        }

                        match queue::enqueue(
                            &state.pool,
                            &parsed,
                            &session.rcpts,
                            state.cfg.queue.max_size,
                        )
                        .await?
                        {
                            Some(message_id) => {
                                info!(
                                    message_id,
                                    recipients = session.rcpts.len(),
                                    hash = %parsed.content_hash,
                                    "message queued"
                                );
                                reply(
                                    &mut writer,
                                    &format!("250 2.0.0 Ok: queued as {message_id}"),
                                )
                                .await?;
                            }
                            None => {
                                reply(&mut writer, "452 4.3.1 Queue is full, try again later")
                                    .await?;
                            }
                        }
                        session.from = None;
                        session.rcpts.clear();
                    }
                }
            }
            "RSET" => {
                session.from = None;
                session.rcpts.clear();
                reply(&mut writer, "250 2.0.0 Ok").await?;
            }
            "NOOP" => reply(&mut writer, "250 2.0.0 Ok").await?,
            "VRFY" => reply(&mut writer, "252 2.5.2 Cannot verify user").await?,
            "QUIT" => {
                reply(&mut writer, "221 2.0.0 Bye").await?;
                break;
            }
            "" => reply(&mut writer, "500 5.5.2 Empty command").await?,
            _ => reply(&mut writer, "500 5.5.1 Command unrecognized").await?,
        }
    }

    Ok(())
}

async fn handle_auth<R, W>(
    state: &Arc<AppState>,
    session: &mut Session,
    arg: &str,
    reader: &mut R,
    writer: &mut W,
) -> Result<bool>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    if session.authed {
        reply(writer, "503 5.5.1 Already authenticated").await?;
        return Ok(true);
    }

    let mut parts = arg.splitn(2, ' ');
    let mechanism = parts.next().unwrap_or("").to_ascii_uppercase();
    let initial = parts.next().map(str::trim).filter(|v| !v.is_empty());

    let credentials = match mechanism.as_str() {
        "PLAIN" => {
            let encoded = match initial {
                Some(value) => value.to_string(),
                None => {
                    reply(writer, "334 ").await?;
                    match read_line(reader).await? {
                        Some(value) => value,
                        None => return Ok(false),
                    }
                }
            };
            decode_plain(&encoded)
        }
        "LOGIN" => {
            let username = match initial {
                Some(value) => decode_b64(value),
                None => {
                    reply(writer, "334 VXNlcm5hbWU6").await?;
                    match read_line(reader).await? {
                        Some(value) => decode_b64(&value),
                        None => return Ok(false),
                    }
                }
            };
            let Some(username) = username else {
                reply(writer, "501 5.5.2 Invalid base64").await?;
                return fail_auth(session, writer).await;
            };
            reply(writer, "334 UGFzc3dvcmQ6").await?;
            let Some(password) = read_line(reader).await?.and_then(|v| decode_b64(&v)) else {
                reply(writer, "501 5.5.2 Invalid base64").await?;
                return fail_auth(session, writer).await;
            };
            Some((username, password))
        }
        _ => {
            reply(writer, "504 5.5.4 Unsupported authentication mechanism").await?;
            return Ok(true);
        }
    };

    let Some((username, password)) = credentials else {
        reply(writer, "501 5.5.2 Invalid authentication data").await?;
        return fail_auth(session, writer).await;
    };

    let (expected_user, hash) = match settings::smtp_credentials(&state.pool).await {
        Ok(credentials) => credentials,
        Err(error) => {
            warn!(error = %error, "reading smtp credentials failed");
            reply(writer, "451 4.3.0 Temporary server error").await?;
            return Ok(true);
        }
    };
    if hash.is_empty() {
        reply(
            writer,
            "535 5.7.8 SMTP login is not configured in the admin dashboard",
        )
        .await?;
        return Ok(true);
    }

    let ok = tokio::task::spawn_blocking(move || {
        verify_password(&hash, &expected_user, &username, &password)
    })
    .await
    .unwrap_or(false);

    if ok {
        session.authed = true;
        session.auth_failures = 0;
        reply(writer, "235 2.7.0 Authentication successful").await?;
        Ok(true)
    } else {
        warn!("smtp authentication failed");
        fail_auth(session, writer).await
    }
}

async fn fail_auth<W: AsyncWrite + Unpin>(session: &mut Session, writer: &mut W) -> Result<bool> {
    session.auth_failures += 1;
    if session.auth_failures >= MAX_AUTH_FAILURES {
        reply(writer, "421 4.7.0 Too many authentication failures").await?;
        return Ok(false);
    }
    reply(writer, "535 5.7.8 Authentication credentials invalid").await?;
    Ok(true)
}

async fn require_auth<W: AsyncWrite + Unpin>(session: &Session, writer: &mut W) -> Result<bool> {
    if session.authed {
        return Ok(true);
    }
    reply(writer, "530 5.7.0 Authentication required").await?;
    Ok(false)
}

fn verify_password(hash: &str, expected_user: &str, username: &str, password: &str) -> bool {
    if username != expected_user {
        return false;
    }
    match PasswordHash::new(hash) {
        Ok(parsed) => Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok(),
        Err(_) => false,
    }
}

fn decode_b64(value: &str) -> Option<String> {
    let bytes = B64.decode(value.trim()).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn decode_plain(value: &str) -> Option<(String, String)> {
    let decoded = B64.decode(value.trim()).ok()?;
    let parts: Vec<&[u8]> = decoded.split(|b| *b == 0).collect();
    if parts.len() < 3 {
        return None;
    }
    let username = String::from_utf8_lossy(parts[parts.len() - 2]).into_owned();
    let password = String::from_utf8_lossy(parts[parts.len() - 1]).into_owned();
    Some((username, password))
}

async fn reply<W: AsyncWrite + Unpin>(writer: &mut W, line: &str) -> Result<()> {
    writer.write_all(line.as_bytes()).await?;
    writer.write_all(b"\r\n").await?;
    writer.flush().await?;
    Ok(())
}

async fn read_line<R: AsyncBufRead + Unpin>(reader: &mut R) -> Result<Option<String>> {
    let mut buf = Vec::new();
    let read = reader.read_until(b'\n', &mut buf).await?;
    if read == 0 {
        return Ok(None);
    }
    if buf.len() > MAX_LINE {
        anyhow::bail!("smtp line exceeds {MAX_LINE} bytes");
    }
    while matches!(buf.last(), Some(b'\n') | Some(b'\r')) {
        buf.pop();
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

async fn read_data<R: AsyncBufRead + Unpin>(reader: &mut R) -> Result<DataRead> {
    let mut out = String::new();
    loop {
        let Some(line) = read_line(reader).await? else {
            return Ok(DataRead::Closed);
        };
        if line == "." {
            return Ok(DataRead::Message(out));
        }
        let line = line.strip_prefix('.').unwrap_or(&line);
        if out.len() + line.len() + 2 > MAX_MESSAGE {
            return Ok(DataRead::TooLarge);
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
}

fn parse_path(arg: &str) -> Option<String> {
    let (_, rest) = arg.split_once(':')?;
    let rest = rest.trim();
    let value = if let Some(start) = rest.find('<') {
        let tail = &rest[start + 1..];
        let end = tail.find('>')?;
        tail[..end].trim()
    } else {
        rest.split_whitespace().next()?.trim()
    };
    if value.is_empty() || !value.contains('@') {
        return None;
    }
    Some(value.to_string())
}

pub fn parse_message(raw: &str) -> ParsedMessage {
    let parsed = mail_parser::MessageParser::default().parse(raw.as_bytes());

    let (subject, html, text, from, headers) = match parsed {
        Some(message) => {
            let subject = message.subject().unwrap_or_default().to_string();
            let html = message
                .body_html(0)
                .map(|body| body.into_owned())
                .unwrap_or_default();
            let text = message
                .body_text(0)
                .map(|body| body.into_owned())
                .unwrap_or_default();
            let from_raw = message
                .header("From")
                .and_then(|header| header.as_text())
                .unwrap_or_default()
                .to_string();
            let from = email_from_header(&from_raw).unwrap_or_else(|| from_raw.trim().to_string());

            let mut map = Map::new();
            for name in ["List-Unsubscribe", "List-Unsubscribe-Post", "Message-ID"] {
                if let Some(value) = message.header(name).and_then(|header| header.as_text()) {
                    map.insert(name.to_string(), Value::String(value.to_string()));
                }
            }
            if let Some(reply_to) = raw_header(raw, "Reply-To") {
                map.insert("Reply-To".to_string(), Value::String(reply_to));
            }

            (subject, html, text, from, Value::Object(map))
        }
        None => (
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            Value::Object(Map::new()),
        ),
    };

    let content_hash = hash_content(&from, &subject, &html, &text);

    ParsedMessage {
        from,
        subject,
        html,
        text,
        headers,
        content_hash,
    }
}

fn raw_header(raw: &str, name: &str) -> Option<String> {
    let mut current_name = String::new();
    let mut current_value = String::new();
    for line in raw.lines() {
        if line.trim().is_empty() {
            break;
        }
        if line.starts_with([' ', '\t']) {
            if !current_name.is_empty() {
                current_value.push(' ');
                current_value.push_str(line.trim());
            }
            continue;
        }

        if current_name.eq_ignore_ascii_case(name) {
            return Some(current_value.trim().to_string());
        }
        let (header_name, value) = line.split_once(':')?;
        current_name = header_name.trim().to_string();
        current_value = value.trim().to_string();
    }
    current_name
        .eq_ignore_ascii_case(name)
        .then(|| current_value.trim().to_string())
}

pub fn hash_content(from: &str, subject: &str, html: &str, text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(from.as_bytes());
    hasher.update(b"\0");
    hasher.update(subject.as_bytes());
    hasher.update(b"\0");
    hasher.update(html.as_bytes());
    hasher.update(b"\0");
    hasher.update(text.as_bytes());
    hex::encode(hasher.finalize())
}

fn email_from_header(raw: &str) -> Option<String> {
    if let (Some(start), Some(end)) = (raw.find('<'), raw.rfind('>')) {
        let inner = raw[start + 1..end].trim();
        if inner.contains('@') {
            return Some(inner.to_string());
        }
    }
    raw.split([',', ';', ' ', '\t'])
        .map(|token| token.trim().trim_matches(|c| c == '"' || c == '\''))
        .find(|token| token.contains('@') && !token.contains(':'))
        .map(str::to_string)
}
