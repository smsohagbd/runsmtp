use std::sync::Arc;

use anyhow::Result;
use axum::{
    extract::{Path, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, patch, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tracing::{info, warn};

use crate::{
    auth, queue,
    resend::{
        accounts::{self, AccountPatch, NewAccount},
        client::ResendClient,
    },
    scheduler, settings,
    settings::VerifierPatch,
    smtp::{self, ParsedMessage},
    verifier::{Verdict, Verifier},
    AppState,
};

pub async fn serve(state: Arc<AppState>) -> Result<()> {
    let addr = state.cfg.admin.bind;
    let app = router(state);
    let listener = TcpListener::bind(addr).await?;
    info!(%addr, "admin ui listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

fn router(state: Arc<AppState>) -> Router {
    let protected = Router::new()
        .route("/accounts", get(list_accounts).post(create_account))
        .route(
            "/accounts/{id}",
            patch(update_account).delete(delete_account),
        )
        .route("/accounts/{id}/test", post(test_account))
        .route("/queue/stats", get(queue_stats))
        .route("/queue/items", get(queue_items))
        .route("/batches", get(list_batches))
        .route("/queue/retry-failed", post(retry_failed))
        .route("/settings/verifier", get(get_verifier).put(save_verifier))
        .route("/settings/smtp", get(get_smtp).put(save_smtp))
        .route("/settings/batch", get(get_batch).put(save_batch))
        .route("/verifier/test", post(test_verifier))
        .route("/test/send", post(send_test))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_auth));

    Router::new()
        .route("/health", get(health))
        .route("/auth/status", get(auth_status))
        .route("/login", get(login_page).post(login_submit))
        .route("/setup", post(setup_submit))
        .route("/logout", post(logout))
        .route("/", get(dashboard_page))
        .merge(protected)
        .with_state(state)
}

async fn shutdown_signal() {
    if let Err(error) = tokio::signal::ctrl_c().await {
        warn!(error = %error, "failed to listen for ctrl_c");
    }
    info!("shutdown signal received");
}

async fn current_username(state: &Arc<AppState>, headers: &HeaderMap) -> Option<String> {
    let cookie = headers.get(header::COOKIE)?.to_str().ok()?;
    let token = auth::token_from_cookie_header(cookie)?;
    auth::session_username(&state.pool, &token)
        .await
        .ok()
        .flatten()
}

async fn require_auth(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    let token = request
        .headers()
        .get("x-admin-token")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
        .or_else(|| {
            request
                .headers()
                .get(header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("Bearer "))
                .map(str::to_string)
        });

    if !state.cfg.admin.token.is_empty() && token.as_deref() == Some(state.cfg.admin.token.as_str())
    {
        return next.run(request).await;
    }

    if current_username(&state, request.headers()).await.is_some() {
        return next.run(request).await;
    }

    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "unauthorized" })),
    )
        .into_response()
}

fn with_cookie(mut response: Response, cookie: String) -> Response {
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    response
}

struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn internal(error: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: error.to_string(),
        }
    }

    fn bad_request(error: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: error.to_string(),
        }
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            message: message.into(),
        }
    }

    fn unauthorized(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            message: message.into(),
        }
    }

    fn conflict(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            message: message.into(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

async fn health() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

async fn auth_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let setup_required = auth::user_count(&state.pool)
        .await
        .map_err(ApiError::internal)?
        == 0;
    let username = current_username(&state, &headers).await;
    Ok(Json(json!({
        "setup_required": setup_required,
        "authenticated": username.is_some(),
        "username": username,
    })))
}

async fn dashboard_page(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if current_username(&state, &headers).await.is_some() {
        Html(DASHBOARD).into_response()
    } else {
        Redirect::to("/login").into_response()
    }
}

async fn login_page(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if current_username(&state, &headers).await.is_some() {
        Redirect::to("/").into_response()
    } else {
        Html(LOGIN).into_response()
    }
}

#[derive(Deserialize)]
struct Credentials {
    username: String,
    password: String,
}

async fn login_submit(
    State(state): State<Arc<AppState>>,
    Json(credentials): Json<Credentials>,
) -> Result<Response, ApiError> {
    let Some(user_id) =
        auth::authenticate(&state.pool, &credentials.username, &credentials.password)
            .await
            .map_err(ApiError::internal)?
    else {
        return Err(ApiError::unauthorized("invalid username or password"));
    };

    let token = auth::create_session(&state.pool, user_id)
        .await
        .map_err(ApiError::internal)?;

    Ok(with_cookie(
        Json(json!({ "ok": true })).into_response(),
        auth::session_cookie(&token),
    ))
}

async fn setup_submit(
    State(state): State<Arc<AppState>>,
    Json(credentials): Json<Credentials>,
) -> Result<Response, ApiError> {
    let count = auth::user_count(&state.pool)
        .await
        .map_err(ApiError::internal)?;
    if count > 0 {
        return Err(ApiError::conflict("admin account already exists"));
    }

    let user_id = auth::create_user(&state.pool, &credentials.username, &credentials.password)
        .await
        .map_err(ApiError::bad_request)?;
    let token = auth::create_session(&state.pool, user_id)
        .await
        .map_err(ApiError::internal)?;

    Ok(with_cookie(
        Json(json!({ "ok": true })).into_response(),
        auth::session_cookie(&token),
    ))
}

async fn logout(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(token) = headers
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(auth::token_from_cookie_header)
    {
        let _ = auth::delete_session(&state.pool, &token).await;
    }
    with_cookie(
        Json(json!({ "ok": true })).into_response(),
        auth::clear_cookie(),
    )
}

async fn queue_stats(State(state): State<Arc<AppState>>) -> Result<Json<Value>, ApiError> {
    let stats = queue::stats(&state.pool)
        .await
        .map_err(ApiError::internal)?;
    let value = serde_json::to_value(stats).map_err(ApiError::internal)?;
    Ok(Json(value))
}

async fn list_accounts(State(state): State<Arc<AppState>>) -> Result<Json<Value>, ApiError> {
    let list = accounts::list(&state.pool)
        .await
        .map_err(ApiError::internal)?;
    let value = serde_json::to_value(list).map_err(ApiError::internal)?;
    Ok(Json(value))
}

async fn create_account(
    State(state): State<Arc<AppState>>,
    Json(new): Json<NewAccount>,
) -> Result<Json<Value>, ApiError> {
    let id = accounts::create(&state.pool, &state.enc_key, &new)
        .await
        .map_err(ApiError::bad_request)?;
    Ok(Json(json!({ "id": id })))
}

async fn update_account(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(patch): Json<AccountPatch>,
) -> Result<Json<Value>, ApiError> {
    let updated = accounts::update(&state.pool, &state.enc_key, id, &patch)
        .await
        .map_err(ApiError::bad_request)?;
    if !updated {
        return Err(ApiError::not_found("account not found"));
    }
    Ok(Json(json!({ "ok": true })))
}

async fn delete_account(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let deleted = accounts::delete(&state.pool, id)
        .await
        .map_err(ApiError::internal)?;
    if !deleted {
        return Err(ApiError::not_found("account not found"));
    }
    Ok(Json(json!({ "ok": true })))
}

async fn test_account(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let Some(account) = accounts::get(&state.pool, id)
        .await
        .map_err(ApiError::internal)?
    else {
        return Err(ApiError::not_found("account not found"));
    };

    let api_key = accounts::api_key(&account, &state.enc_key).map_err(ApiError::internal)?;
    let client = ResendClient::new(
        &state.cfg.resend,
        &state.http,
        api_key,
        account.segment_id.clone(),
    );

    match client.check_segment().await {
        Ok(()) => Ok(Json(json!({ "ok": true }))),
        Err(error) => Ok(Json(json!({ "ok": false, "error": error.to_string() }))),
    }
}

#[derive(Deserialize)]
struct PageQuery {
    page: Option<i64>,
    per_page: Option<i64>,
}

fn page_params(query: &PageQuery) -> (i64, i64, i64) {
    let page = query.page.unwrap_or(1).max(1);
    let per_page = query.per_page.unwrap_or(20).clamp(1, 100);
    (page, per_page, (page - 1) * per_page)
}

async fn queue_items(
    State(state): State<Arc<AppState>>,
    Query(query): Query<PageQuery>,
) -> Result<Json<Value>, ApiError> {
    let (page, per_page, offset) = page_params(&query);

    let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM queue")
        .fetch_one(&state.pool)
        .await
        .map_err(ApiError::internal)?;

    let rows = sqlx::query_as::<
        _,
        (
            i64,
            String,
            String,
            Option<i64>,
            Option<String>,
            Option<String>,
            i64,
            i64,
        ),
    >(
        "SELECT id, email, status, batch_id, broadcast_id, error, attempts, created_at
         FROM queue ORDER BY id DESC LIMIT ? OFFSET ?",
    )
    .bind(per_page)
    .bind(offset)
    .fetch_all(&state.pool)
    .await
    .map_err(ApiError::internal)?;

    let items: Vec<Value> = rows
        .into_iter()
        .map(
            |(id, email, status, batch_id, broadcast_id, error, attempts, created_at)| {
                json!({
                    "id": id,
                    "email": email,
                    "status": status,
                    "batch_id": batch_id,
                    "broadcast_id": broadcast_id,
                    "error": error,
                    "attempts": attempts,
                    "created_at": created_at,
                })
            },
        )
        .collect();

    Ok(Json(json!({
        "items": items,
        "total": total,
        "page": page,
        "per_page": per_page,
    })))
}

async fn list_batches(
    State(state): State<Arc<AppState>>,
    Query(query): Query<PageQuery>,
) -> Result<Json<Value>, ApiError> {
    let (page, per_page, offset) = page_params(&query);

    let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM batches")
        .fetch_one(&state.pool)
        .await
        .map_err(ApiError::internal)?;

    let rows = sqlx::query_as::<
        _,
        (
            i64,
            i64,
            String,
            String,
            Option<String>,
            Option<String>,
            i64,
        ),
    >(
        "SELECT id, account_id, status, content_hash, broadcast_id, error, created_at
         FROM batches ORDER BY id DESC LIMIT ? OFFSET ?",
    )
    .bind(per_page)
    .bind(offset)
    .fetch_all(&state.pool)
    .await
    .map_err(ApiError::internal)?;

    let batches: Vec<Value> = rows
        .into_iter()
        .map(
            |(id, account_id, status, content_hash, broadcast_id, error, created_at)| {
                json!({
                    "id": id,
                    "account_id": account_id,
                    "status": status,
                    "content_hash": content_hash,
                    "broadcast_id": broadcast_id,
                    "error": error,
                    "created_at": created_at,
                })
            },
        )
        .collect();

    Ok(Json(json!({
        "items": batches,
        "total": total,
        "page": page,
        "per_page": per_page,
    })))
}

async fn retry_failed(State(state): State<Arc<AppState>>) -> Result<Json<Value>, ApiError> {
    let count = queue::retry_failed(&state.pool)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(json!({ "retried": count })))
}

async fn get_verifier(State(state): State<Arc<AppState>>) -> Result<Json<Value>, ApiError> {
    let value = settings::verifier_settings(&state.pool)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(
        serde_json::to_value(value).map_err(ApiError::internal)?,
    ))
}

async fn save_verifier(
    State(state): State<Arc<AppState>>,
    Json(patch): Json<VerifierPatch>,
) -> Result<Json<Value>, ApiError> {
    settings::update_verifier(&state.pool, &state.enc_key, &patch)
        .await
        .map_err(ApiError::bad_request)?;
    let value = settings::verifier_settings(&state.pool)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(
        serde_json::to_value(value).map_err(ApiError::internal)?,
    ))
}

async fn get_smtp(State(state): State<Arc<AppState>>) -> Result<Json<Value>, ApiError> {
    let smtp = settings::smtp_settings(&state.pool)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(json!({
        "bind": state.cfg.smtp.bind.to_string(),
        "username": smtp.username,
        "password_set": smtp.password_set,
    })))
}

async fn save_smtp(
    State(state): State<Arc<AppState>>,
    Json(patch): Json<settings::SmtpPatch>,
) -> Result<Json<Value>, ApiError> {
    settings::update_smtp(&state.pool, &patch)
        .await
        .map_err(ApiError::bad_request)?;
    get_smtp(State(state)).await
}

#[derive(Deserialize)]
struct BatchPatch {
    size: i64,
}

async fn get_batch(State(state): State<Arc<AppState>>) -> Result<Json<Value>, ApiError> {
    let batch = settings::batch_settings(&state.pool, state.cfg.batch.size)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(json!({ "size": batch.size })))
}

async fn save_batch(
    State(state): State<Arc<AppState>>,
    Json(patch): Json<BatchPatch>,
) -> Result<Json<Value>, ApiError> {
    settings::update_batch_size(&state.pool, patch.size)
        .await
        .map_err(ApiError::bad_request)?;
    get_batch(State(state)).await
}

#[derive(Deserialize)]
struct VerifierTestBody {
    email: String,
}

async fn test_verifier(
    State(state): State<Arc<AppState>>,
    Json(body): Json<VerifierTestBody>,
) -> Result<Json<Value>, ApiError> {
    let runtime = settings::verifier_runtime(&state.pool, &state.enc_key, &state.cfg.verifier)
        .await
        .map_err(ApiError::internal)?;

    if !runtime.enabled {
        return Ok(Json(json!({
            "enabled": false,
            "verdict": "skipped",
            "message": "verification is turned off; all recipients are accepted",
        })));
    }
    if runtime.cfg.url.trim().is_empty() {
        return Err(ApiError::bad_request("verifier URL is empty"));
    }

    let verifier = Verifier::new(&runtime.cfg).map_err(ApiError::internal)?;
    let verdict = match verifier.check(&body.email).await {
        Verdict::Valid => "valid",
        Verdict::Invalid => "invalid",
        Verdict::Retry => "retry",
    };
    Ok(Json(json!({ "enabled": true, "verdict": verdict })))
}

#[derive(Deserialize)]
struct SendTestBody {
    email: String,
}

async fn send_test(
    State(state): State<Arc<AppState>>,
    Json(body): Json<SendTestBody>,
) -> Result<Json<Value>, ApiError> {
    let email = body.email.trim().to_ascii_lowercase();
    if !email.contains('@') || email.contains(char::is_whitespace) {
        return Err(ApiError::bad_request("enter a valid recipient email"));
    }

    let Some(account) = accounts::next_enabled(&state.pool)
        .await
        .map_err(ApiError::internal)?
    else {
        return Err(ApiError::bad_request(
            "no enabled Resend account; add one before sending",
        ));
    };

    let runtime = settings::verifier_runtime(&state.pool, &state.enc_key, &state.cfg.verifier)
        .await
        .map_err(ApiError::internal)?;
    if runtime.enabled && runtime.cfg.url.trim().is_empty() {
        return Err(ApiError::bad_request(
            "verifier is enabled but its URL is empty; set it or turn verification off",
        ));
    }

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| format!("{}.{}", duration.as_secs(), duration.subsec_millis()))
        .unwrap_or_else(|_| crate::now().to_string());

    let subject = "Resend Relay test email".to_string();
    let html = format!("<p>This is a test email from Resend Relay.</p><p>Sent at {stamp}.</p>");
    let text = format!("This is a test email from Resend Relay. Sent at {stamp}.");
    let message = ParsedMessage {
        from: account.from_address.clone(),
        subject: subject.clone(),
        html: html.clone(),
        text: text.clone(),
        headers: json!({}),
        content_hash: smtp::hash_content(&account.from_address, &subject, &html, &text),
    };

    let before: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM batches")
        .fetch_one(&state.pool)
        .await
        .map_err(ApiError::internal)?;

    queue::enqueue(
        &state.pool,
        &message,
        std::slice::from_ref(&email),
        state.cfg.queue.max_size,
    )
    .await
    .map_err(ApiError::internal)?
    .ok_or_else(|| ApiError::bad_request("queue is full"))?;

    scheduler::tick(&state).await.map_err(ApiError::internal)?;
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    if let Err(error) = scheduler::tick(&state).await {
        warn!(error = %error, "post-send poll failed");
    }

    let item: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT status, error FROM queue WHERE email = ? AND content_hash = ? LIMIT 1",
    )
    .bind(&email)
    .bind(&message.content_hash)
    .fetch_optional(&state.pool)
    .await
    .map_err(ApiError::internal)?;

    let (status, error) = item.unwrap_or_else(|| ("pending".to_string(), None));

    let batch: Option<(i64, String, Option<String>)> = sqlx::query_as(
        "SELECT id, status, broadcast_id FROM batches WHERE id > ? ORDER BY id LIMIT 1",
    )
    .bind(before)
    .fetch_optional(&state.pool)
    .await
    .map_err(ApiError::internal)?;

    let (batch_id, batch_status, broadcast_id) = match batch {
        Some((id, batch_status, broadcast_id)) => (Some(id), Some(batch_status), broadcast_id),
        None => (None, None, None),
    };

    Ok(Json(json!({
        "status": status,
        "error": error,
        "batch_id": batch_id,
        "batch_status": batch_status,
        "broadcast_id": broadcast_id,
    })))
}

const LOGIN: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Resend Relay - sign in</title>
<style>
  :root { color-scheme: light dark; }
  body { font: 14px/1.5 system-ui, sans-serif; display: grid; place-items: center; min-height: 100vh; margin: 0; }
  .card { width: min(380px, 90vw); border: 1px solid rgba(127,127,127,.35); border-radius: 12px; padding: 24px; }
  h1 { font-size: 18px; margin: 0 0 4px; }
  label { display: block; margin-top: 14px; font-size: 12px; text-transform: uppercase; letter-spacing: .05em; opacity: .65; }
  input { width: 100%; box-sizing: border-box; font: inherit; padding: 8px 10px; margin-top: 4px; border-radius: 8px; border: 1px solid rgba(127,127,127,.5); background: transparent; color: inherit; }
  button { width: 100%; margin-top: 18px; padding: 9px; font: inherit; border-radius: 8px; border: 1px solid #2563eb; background: #2563eb; color: #fff; cursor: pointer; }
  .muted { opacity: .65; margin: 6px 0 0; }
  .err { color: #dc2626; min-height: 18px; margin-top: 10px; }
</style>
</head>
<body>
<div class="card">
  <h1>Resend Relay</h1>
  <p id="hint" class="muted"></p>
  <form id="form">
    <label>Username<input name="username" required autocomplete="username"></label>
    <label>Password<input name="password" type="password" required autocomplete="current-password"></label>
    <button id="submit" type="submit">Sign in</button>
  </form>
  <div id="error" class="err"></div>
</div>
<script>
let setupRequired = false;
async function init() {
  const status = await fetch('/auth/status').then(r => r.json());
  if (status.authenticated) { location = '/'; return; }
  setupRequired = status.setup_required;
  document.getElementById('hint').textContent = setupRequired
    ? 'First run: create the admin account (min 3 char username, min 8 char password).'
    : 'Sign in to manage the relay.';
  document.getElementById('submit').textContent = setupRequired ? 'Create admin account' : 'Sign in';
}
document.getElementById('form').addEventListener('submit', async (event) => {
  event.preventDefault();
  const form = event.target;
  const error = document.getElementById('error');
  error.textContent = '';
  const response = await fetch(setupRequired ? '/setup' : '/login', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ username: form.username.value, password: form.password.value }),
  });
  let data = {};
  try { data = await response.json(); } catch (e) {}
  if (!response.ok) { error.textContent = data.error || ('failed: ' + response.status); return; }
  location = '/';
});
init();
</script>
</body>
</html>
"##;

const DASHBOARD: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Resend Relay</title>
<style>
  :root { color-scheme: light dark; --line: rgba(127,127,127,.3); --accent: #2563eb; }
  body { font: 14px/1.45 system-ui, sans-serif; margin: 0 auto; max-width: 1040px; padding: 24px 20px 64px; }
  header { display: flex; justify-content: space-between; align-items: center; margin-bottom: 18px; }
  h1 { font-size: 19px; margin: 0; }
  h2 { font-size: 13px; margin: 0 0 12px; text-transform: uppercase; letter-spacing: .07em; opacity: .6; }
  .card { border: 1px solid var(--line); border-radius: 12px; padding: 16px; margin-bottom: 16px; }
  table { border-collapse: collapse; width: 100%; }
  th, td { text-align: left; padding: 6px 8px; border-bottom: 1px solid var(--line); vertical-align: top; }
  th { font-size: 11px; text-transform: uppercase; letter-spacing: .05em; opacity: .55; font-weight: 600; }
  input, select, button { font: inherit; padding: 6px 9px; border-radius: 7px; border: 1px solid rgba(127,127,127,.5); background: transparent; color: inherit; }
  button { cursor: pointer; }
  button.primary { border-color: var(--accent); color: var(--accent); font-weight: 600; }
  button:disabled { opacity: .5; cursor: default; }
  .grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(170px, 1fr)); gap: 10px; margin-top: 12px; align-items: end; }
  .grid label { display: block; font-size: 11px; text-transform: uppercase; letter-spacing: .04em; opacity: .6; }
  .grid input, .grid select { width: 100%; box-sizing: border-box; margin-top: 3px; }
  .row { display: flex; gap: 8px; align-items: center; flex-wrap: wrap; margin-top: 12px; }
  .muted { opacity: .6; }
  .err { color: #dc2626; }
  .ok { color: #16a34a; }
  .out { white-space: pre-wrap; font-family: ui-monospace, monospace; font-size: 12px; background: rgba(127,127,127,.08); border-radius: 8px; padding: 10px; margin: 12px 0 0; min-height: 18px; }
  .switch { display: flex; align-items: center; gap: 8px; font-size: 13px; }
  .switch input { width: auto; }
  .pill { font-size: 11px; padding: 2px 8px; border-radius: 99px; border: 1px solid var(--line); }
  .pill.on { border-color: #16a34a; color: #16a34a; }
</style>
</head>
<body>
<header>
  <h1>Resend Relay</h1>
  <div class="row" style="margin:0">
    <span id="who" class="muted"></span>
    <button onclick="logout()">Logout</button>
  </div>
</header>
<div id="error" class="err"></div>

<div class="card">
  <h2>Send test email</h2>
  <p class="muted" style="margin:0">Sends one real email through your configured Resend account and segment — same path as MailWizz mail.</p>
  <div class="row">
    <input id="sendTo" type="email" placeholder="recipient@example.com" style="min-width:280px">
    <button id="sendBtn" class="primary" onclick="sendTestEmail()">Send</button>
    <span id="sendMsg" class="muted"></span>
  </div>
</div>

<div class="card">
  <h2>SMTP intake</h2>
  <p id="smtpHint" class="muted" style="margin:0"></p>
  <form id="smtpForm">
    <div class="grid">
      <label>MailWizz username<input name="username" autocomplete="off" required></label>
      <label>MailWizz password<input name="password" type="password" autocomplete="new-password" placeholder="(unchanged)"></label>
      <div><button class="primary" type="submit">Save SMTP login</button></div>
    </div>
    <div class="row"><span id="smtpMsg" class="muted"></span></div>
  </form>
</div>

<div class="card">
  <h2>Batch</h2>
  <p class="muted" style="margin:0">How many recipients one broadcast may contain (1-50). Every cycle sends at most this many emails, then waits for the broadcast to finish before the next batch.</p>
  <form id="batchForm">
    <div class="grid">
      <label>Recipients per broadcast<input name="size" type="number" min="1" max="50" required></label>
      <div><button class="primary" type="submit">Save batch size</button></div>
    </div>
    <div class="row"><span id="batchMsg" class="muted"></span></div>
  </form>
</div>

<div class="card">
  <h2>Stalwart verifier</h2>
  <form id="verifierForm">
    <label class="switch"><input type="checkbox" name="enabled"> Verify addresses with Stalwart before sending</label>
    <div class="grid">
      <label>Endpoint URL (use {email})<input name="url" placeholder="http://stalwart:8080/api/verify/{email}"></label>
      <label>Method<select name="method"><option>POST</option><option>GET</option></select></label>
      <label>Username<input name="username" autocomplete="off"></label>
      <label>Password<input name="password" type="password" autocomplete="new-password" placeholder="(unchanged)"></label>
      <label>Valid JSON path<input name="valid_path" placeholder="valid"></label>
      <label>Invalid flag path<input name="invalid_path" placeholder="not_found"></label>
      <label>Timeout (sec)<input name="timeout_secs" type="number" min="1"></label>
      <label>Concurrency<input name="concurrency" type="number" min="1"></label>
      <label>Max attempts<input name="max_attempts" type="number" min="1"></label>
    </div>
    <div class="row">
      <button class="primary" type="submit">Save verifier</button>
      <span id="verifierMsg" class="muted"></span>
    </div>
  </form>
  <div class="row">
    <input id="testEmail" value="test@example.com" placeholder="test@example.com">
    <button onclick="testVerifier()">Test verifier</button>
    <span id="verifierTest" class="muted"></span>
  </div>
</div>

<div class="card">
  <h2>Resend accounts</h2>
  <table>
    <thead><tr><th>ID</th><th>Name</th><th>From</th><th>Segment</th><th>Enabled</th><th>Cooldown</th><th>Actions</th></tr></thead>
    <tbody id="accounts"></tbody>
  </table>
  <form id="accountForm" class="grid" onsubmit="addAccount(event)">
    <label>Name<input name="name" required></label>
    <label>API key (re_...)<input name="api_key" type="password" autocomplete="off" placeholder="re_... full access key"></label>
    <label>Segment ID<input name="segment_id" required></label>
    <label>From address<input name="from_address" placeholder="Sender &lt;send@domain.com&gt;" required></label>
    <label>Reply-to (optional)<input name="reply_to"></label>
    <div><button class="primary" type="submit">Add account</button></div>
  </form>
</div>

<div class="card">
  <h2>Queue</h2>
  <div id="stats" class="muted">Loading...</div>
  <div class="row">
    <button onclick="retryFailed()">Retry failed items</button>
    <button onclick="refresh()">Refresh</button>
  </div>
  <table style="margin-top:12px">
    <thead><tr><th>ID</th><th>Email</th><th>Status</th><th>Batch</th><th>Broadcast</th><th>Attempts</th><th>Error</th><th>Created</th></tr></thead>
    <tbody id="queueRows"></tbody>
  </table>
  <div class="row">
    <button id="queuePrev" onclick="queuePage(-1)">Prev</button>
    <span id="queuePageInfo" class="muted"></span>
    <button id="queueNext" onclick="queuePage(1)">Next</button>
  </div>
</div>

<div class="card">
  <h2>Log</h2>
  <p class="muted" style="margin:0">Every broadcast batch, newest first.</p>
  <table style="margin-top:12px">
    <thead><tr><th>Batch</th><th>Account</th><th>Status</th><th>Broadcast</th><th>Error</th><th>Created</th></tr></thead>
    <tbody id="batches"></tbody>
  </table>
  <div class="row">
    <button id="logPrev" onclick="logPage(-1)">Prev</button>
    <span id="logPageInfo" class="muted"></span>
    <button id="logNext" onclick="logPage(1)">Next</button>
  </div>
</div>

<script>
const $ = (id) => document.getElementById(id);
let queuePageNo = 1;
let logPageNo = 1;

async function api(path, options = {}) {
  const headers = Object.assign({}, options.headers || {});
  if (options.body) headers['content-type'] = 'application/json';
  const response = await fetch(path, Object.assign({}, options, { headers }));
  if (response.status === 401) { location = '/login'; throw new Error('unauthorized'); }
  const text = await response.text();
  let data = {};
  if (text) { try { data = JSON.parse(text); } catch (e) { data = { error: text }; } }
  if (!response.ok) throw new Error(data.error || (response.status + ' ' + response.statusText));
  return data;
}

function fail(error) { $('error').textContent = String(error && error.message ? error.message : error); }
function clearError() { $('error').textContent = ''; }

function cell(row, text) {
  const td = document.createElement('td');
  td.textContent = text == null ? '' : String(text);
  row.appendChild(td);
  return td;
}

function button(label, onClick) {
  const element = document.createElement('button');
  element.textContent = label;
  element.onclick = onClick;
  return element;
}

async function loadStatus() {
  const status = await api('/auth/status');
  $('who').textContent = status.username ? ('signed in as ' + status.username) : '';
}

async function loadStats() {
  const stats = await api('/queue/stats');
  $('stats').textContent = 'pending ' + stats.pending + ' · verifying ' + stats.verifying +
    ' · invalid ' + stats.invalid + ' · contact_added ' + stats.contact_added +
    ' · broadcast_created ' + stats.broadcast_created + ' · sent ' + stats.sent +
    ' · failed ' + stats.failed + ' · total ' + stats.total;
}

async function loadAccounts() {
  const list = await api('/accounts');
  const body = $('accounts');
  body.replaceChildren();
  for (const account of list) {
    const row = document.createElement('tr');
    cell(row, account.id);
    cell(row, account.name);
    cell(row, account.from_address);
    cell(row, account.segment_id);
    cell(row, account.enabled ? 'yes' : 'no');
    cell(row, account.cooldown_until ? new Date(account.cooldown_until * 1000).toLocaleString() : '-');
    const actions = document.createElement('td');
    actions.style.display = 'flex';
    actions.style.gap = '4px';
    actions.append(
      button('edit', () => startEditAccount(account)),
      button('test', async () => {
        clearError();
        try {
          const result = await api('/accounts/' + account.id + '/test', { method: 'POST' });
          alert(result.ok ? 'Resend key and segment look good.' : ('Resend error: ' + result.error));
        } catch (e) { fail(e); }
      }),
      button(account.enabled ? 'disable' : 'enable', async () => {
        clearError();
        try {
          await api('/accounts/' + account.id, { method: 'PATCH', body: JSON.stringify({ enabled: !account.enabled }) });
          refresh();
        } catch (e) { fail(e); }
      }),
      button('delete', async () => {
        if (!confirm('Delete account ' + account.name + '?')) return;
        clearError();
        try { await api('/accounts/' + account.id, { method: 'DELETE' }); refresh(); } catch (e) { fail(e); }
      }),
    );
    row.appendChild(actions);
    body.appendChild(row);
  }
}

async function loadQueue() {
  const data = await api('/queue/items?page=' + queuePageNo + '&per_page=20');
  const body = $('queueRows');
  body.replaceChildren();
  for (const item of data.items) {
    const row = document.createElement('tr');
    cell(row, item.id);
    cell(row, item.email);
    cell(row, item.status);
    cell(row, item.batch_id == null ? '-' : item.batch_id);
    cell(row, item.broadcast_id || '-');
    cell(row, item.attempts);
    cell(row, item.error || '');
    cell(row, new Date(item.created_at * 1000).toLocaleString());
    body.appendChild(row);
  }
  const pages = Math.max(1, Math.ceil(data.total / data.per_page));
  $('queuePageInfo').textContent = 'Page ' + data.page + ' / ' + pages + ' · ' + data.total + ' items';
  $('queuePrev').disabled = data.page <= 1;
  $('queueNext').disabled = data.page >= pages;
}

function queuePage(delta) {
  queuePageNo = Math.max(1, queuePageNo + delta);
  loadQueue().catch(fail);
}

async function loadBatches() {
  const data = await api('/batches?page=' + logPageNo + '&per_page=20');
  const body = $('batches');
  body.replaceChildren();
  for (const batch of data.items) {
    const row = document.createElement('tr');
    cell(row, batch.id);
    cell(row, batch.account_id);
    cell(row, batch.status);
    cell(row, batch.broadcast_id || '-');
    cell(row, batch.error || '');
    cell(row, new Date(batch.created_at * 1000).toLocaleString());
    body.appendChild(row);
  }
  const pages = Math.max(1, Math.ceil(data.total / data.per_page));
  $('logPageInfo').textContent = 'Page ' + data.page + ' / ' + pages + ' · ' + data.total + ' items';
  $('logPrev').disabled = data.page <= 1;
  $('logNext').disabled = data.page >= pages;
}

function logPage(delta) {
  logPageNo = Math.max(1, logPageNo + delta);
  loadBatches().catch(fail);
}

async function loadVerifier() {
  const value = await api('/settings/verifier');
  const form = $('verifierForm');
  form.elements.enabled.checked = value.enabled;
  for (const key of ['url', 'method', 'username', 'valid_path', 'invalid_path', 'timeout_secs', 'concurrency', 'max_attempts']) {
    form.elements[key].value = value[key] == null ? '' : value[key];
  }
  form.elements.password.value = '';
  form.elements.password.placeholder = value.password_set ? '(unchanged)' : '(not set)';
}

async function loadSmtp() {
  const value = await api('/settings/smtp');
  const form = $('smtpForm');
  form.elements.username.value = value.username || '';
  form.elements.password.value = '';
  form.elements.password.placeholder = value.password_set ? '(unchanged)' : '(not set)';
  $('smtpHint').textContent = 'Listening on ' + value.bind + ' · password ' +
    (value.password_set ? 'set' : 'NOT set - MailWizz cannot log in yet');
}

async function loadBatch() {
  const value = await api('/settings/batch');
  $('batchForm').elements.size.value = value.size;
}

async function refresh() {
  clearError();
  const tasks = [loadStatus(), loadStats(), loadQueue(), loadAccounts(), loadBatches(), loadVerifier(), loadSmtp(), loadBatch()];
  for (const task of tasks) {
    try { await task; } catch (e) { fail(e); }
  }
}

document.getElementById('batchForm').addEventListener('submit', async (event) => {
  event.preventDefault();
  clearError();
  $('batchMsg').textContent = '';
  try {
    const value = await api('/settings/batch', {
      method: 'PUT',
      body: JSON.stringify({ size: Number(event.target.elements.size.value) }),
    });
    event.target.elements.size.value = value.size;
    $('batchMsg').textContent = 'Saved: max ' + value.size + ' recipients per broadcast.';
    $('batchMsg').className = 'ok';
  } catch (e) {
    $('batchMsg').className = 'muted';
    fail(e);
  }
});

document.getElementById('smtpForm').addEventListener('submit', async (event) => {
  event.preventDefault();
  clearError();
  const form = event.target;
  const payload = { username: form.elements.username.value.trim() };
  if (form.elements.password.value) payload.password = form.elements.password.value;
  try {
    await api('/settings/smtp', { method: 'PUT', body: JSON.stringify(payload) });
    $('smtpMsg').textContent = 'Saved.';
    $('smtpMsg').className = 'ok';
    loadSmtp();
  } catch (e) {
    $('smtpMsg').textContent = '';
    fail(e);
  }
});

document.getElementById('verifierForm').addEventListener('submit', async (event) => {
  event.preventDefault();
  clearError();
  const form = event.target;
  const payload = {
    enabled: form.elements.enabled.checked,
    url: form.elements.url.value.trim(),
    method: form.elements.method.value,
    username: form.elements.username.value.trim(),
    valid_path: form.elements.valid_path.value.trim(),
    invalid_path: form.elements.invalid_path.value.trim(),
    timeout_secs: Number(form.elements.timeout_secs.value || 10),
    concurrency: Number(form.elements.concurrency.value || 10),
    max_attempts: Number(form.elements.max_attempts.value || 5),
  };
  if (form.elements.password.value) payload.password = form.elements.password.value;
  try {
    await api('/settings/verifier', { method: 'PUT', body: JSON.stringify(payload) });
    $('verifierMsg').textContent = 'Saved.';
    $('verifierMsg').className = 'ok';
    loadVerifier();
  } catch (e) {
    $('verifierMsg').textContent = '';
    fail(e);
  }
});

async function testVerifier() {
  clearError();
  $('verifierTest').textContent = 'Checking...';
  try {
    const result = await api('/verifier/test', {
      method: 'POST',
      body: JSON.stringify({ email: $('testEmail').value.trim() }),
    });
    $('verifierTest').textContent = 'verdict: ' + result.verdict + (result.message ? (' (' + result.message + ')') : '');
  } catch (e) {
    $('verifierTest').textContent = '';
    fail(e);
  }
}

let editingAccountId = null;

function startEditAccount(account) {
  clearError();
  const form = $('accountForm');
  form.elements.name.value = account.name;
  form.elements.segment_id.value = account.segment_id;
  form.elements.from_address.value = account.from_address;
  form.elements.reply_to.value = account.reply_to || '';
  form.elements.api_key.value = '';
  form.elements.api_key.placeholder = 'leave blank to keep the saved key';
  form.querySelector('button[type=submit]').textContent = 'Update account';
  editingAccountId = account.id;
  form.scrollIntoView({ behavior: 'smooth', block: 'center' });
  form.elements.name.focus();
}

function resetAccountForm() {
  const form = $('accountForm');
  form.reset();
  form.elements.api_key.placeholder = 're_... full access key';
  form.querySelector('button[type=submit]').textContent = 'Add account';
  editingAccountId = null;
}

async function addAccount(event) {
  event.preventDefault();
  clearError();
  const form = event.target;
  const payload = {};
  for (const field of ['name', 'api_key', 'segment_id', 'from_address', 'reply_to']) {
    const value = form.elements[field].value.trim();
    if (value) payload[field] = value;
  }
  if (!editingAccountId && !payload.api_key) {
    fail(new Error('API key is required for a new account'));
    return;
  }
  try {
    if (editingAccountId) {
      await api('/accounts/' + editingAccountId, { method: 'PATCH', body: JSON.stringify(payload) });
      resetAccountForm();
    } else {
      await api('/accounts', { method: 'POST', body: JSON.stringify(payload) });
      form.reset();
    }
    refresh();
  } catch (e) { fail(e); }
}

async function retryFailed() {
  clearError();
  try { await api('/queue/retry-failed', { method: 'POST' }); refresh(); } catch (e) { fail(e); }
}

async function sendTestEmail() {
  clearError();
  const to = $('sendTo').value.trim();
  const buttonElement = $('sendBtn');
  $('sendMsg').className = 'muted';
  if (!to) { $('sendMsg').textContent = 'Enter a recipient email.'; return; }
  buttonElement.disabled = true;
  $('sendMsg').textContent = 'Sending through Resend...';
  try {
    const result = await api('/test/send', { method: 'POST', body: JSON.stringify({ email: to }) });
    let message = 'status: ' + result.status;
    if (result.broadcast_id) message += ' · broadcast ' + result.broadcast_id;
    if (result.error) message += ' · ' + result.error;
    $('sendMsg').textContent = message;
    $('sendMsg').className = (result.status === 'invalid' || result.status === 'failed') ? 'err' : 'ok';
    refresh();
  } catch (e) {
    $('sendMsg').textContent = '';
    fail(e);
  } finally {
    buttonElement.disabled = false;
  }
}

async function logout() {
  try { await api('/logout', { method: 'POST' }); } catch (e) {}
  location = '/login';
}

refresh();
setInterval(() => { if (!document.hidden) refresh(); }, 15000);
</script>
</body>
</html>
"##;
