use std::sync::Arc;

use anyhow::Result;
use axum::{
    body::Bytes,
    extract::{Path, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{delete, get, patch, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tracing::{debug, info, warn};

use crate::{
    auth, queue,
    resend::{
        accounts::{self, AccountPatch, NewAccount},
        client::ResendClient,
    },
    scheduler, settings,
    settings::VerifierPatch,
    smtp::{self, ParsedMessage},
    tracking,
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
        .route("/queue/items/delete", post(delete_queue_items))
        .route("/queue/items/{id}", delete(delete_queue_item))
        .route("/queue/clear-pending", post(clear_pending))
        .route("/queue/delete-all", post(delete_all_queue))
        .route("/batches", get(list_batches))
        .route("/batches/delete", post(delete_batches))
        .route("/batches/{id}", delete(delete_batch_log))
        .route("/batches/clear", post(clear_batch_log))
        .route("/queue/retry-failed", post(retry_failed))
        .route("/settings/verifier", get(get_verifier).put(save_verifier))
        .route("/settings/smtp", get(get_smtp).put(save_smtp))
        .route("/settings/mailwizz", get(get_mailwizz).put(save_mailwizz))
        .route("/settings/batch", get(get_batch).put(save_batch))
        .route(
            "/settings/resend-unsubscribe",
            get(get_resend_unsubscribe).put(save_resend_unsubscribe),
        )
        .route("/verifier/test", post(test_verifier))
        .route("/test/send", post(send_test))
        .route("/tracking/summary", get(tracking_summary))
        .route("/tracking/contacts", get(tracking_contacts))
        .route("/tracking/links", get(tracking_links))
        .route("/tracking/export.csv", get(tracking_export))
        .route("/tracking/sync", post(sync_tracking))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_auth));

    Router::new()
        .route("/health", get(health))
        .route("/auth/status", get(auth_status))
        .route("/login", get(login_page).post(login_submit))
        .route("/setup", post(setup_submit))
        .route("/logout", post(logout))
        .route("/webhooks/resend", post(resend_webhook))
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
struct DatePageQuery {
    range: Option<String>,
    date: Option<String>,
    page: Option<i64>,
    per_page: Option<i64>,
}

#[derive(Deserialize)]
struct IdsBody {
    ids: Vec<i64>,
}

fn page_params(page_value: Option<i64>, per_page_value: Option<i64>) -> (i64, i64, i64) {
    let page = page_value.unwrap_or(1).max(1);
    let per_page = per_page_value.unwrap_or(20).clamp(1, 100);
    (page, per_page, (page - 1) * per_page)
}

async fn queue_items(
    State(state): State<Arc<AppState>>,
    Query(query): Query<DatePageQuery>,
) -> Result<Json<Value>, ApiError> {
    let (page, per_page, offset) = page_params(query.page, query.per_page);

    let range = tracking::Range::parse(query.range.as_deref().unwrap_or("monthly"));
    let (start, end) = tracking::period_bounds(range, query.date.as_deref());
    let total: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM queue WHERE created_at >= ? AND created_at < ?")
            .bind(start)
            .bind(end)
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
         FROM queue WHERE created_at >= ? AND created_at < ? ORDER BY id DESC LIMIT ? OFFSET ?",
    )
    .bind(start)
    .bind(end)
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

async fn delete_queue_items(
    State(state): State<Arc<AppState>>,
    Json(body): Json<IdsBody>,
) -> Result<Json<Value>, ApiError> {
    if body.ids.is_empty() || body.ids.len() > 500 {
        return Err(ApiError::bad_request(
            "select between 1 and 500 queue items",
        ));
    }
    let deleted = queue::delete_items(&state.pool, &body.ids)
        .await
        .map_err(ApiError::bad_request)?;
    Ok(Json(json!({ "deleted": deleted })))
}

async fn delete_queue_item(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let deleted = queue::delete_item(&state.pool, id)
        .await
        .map_err(ApiError::bad_request)?;
    if !deleted {
        return Err(ApiError::not_found("queue item not found"));
    }
    Ok(Json(json!({ "ok": true })))
}

async fn clear_pending(State(state): State<Arc<AppState>>) -> Result<Json<Value>, ApiError> {
    let deleted = queue::clear_pending(&state.pool)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(json!({ "deleted": deleted })))
}

async fn delete_all_queue(State(state): State<Arc<AppState>>) -> Result<Json<Value>, ApiError> {
    let deleted = queue::delete_all_inactive(&state.pool)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(json!({ "deleted": deleted })))
}

async fn list_batches(
    State(state): State<Arc<AppState>>,
    Query(query): Query<DatePageQuery>,
) -> Result<Json<Value>, ApiError> {
    let (page, per_page, offset) = page_params(query.page, query.per_page);

    let range = tracking::Range::parse(query.range.as_deref().unwrap_or("monthly"));
    let (start, end) = tracking::period_bounds(range, query.date.as_deref());
    let total: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM batches WHERE created_at >= ? AND created_at < ?")
            .bind(start)
            .bind(end)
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
            i64,
            Option<String>,
        ),
    >(
        "SELECT b.id, b.account_id, b.status, b.content_hash, b.broadcast_id, b.error, b.created_at,
                (SELECT COUNT(*) FROM queue q WHERE q.batch_id = b.id) AS recipients,
                (SELECT GROUP_CONCAT(q.email, ', ') FROM queue q WHERE q.batch_id = b.id) AS contacts
         FROM batches b WHERE b.created_at >= ? AND b.created_at < ? ORDER BY b.id DESC LIMIT ? OFFSET ?",
    )
    .bind(start)
    .bind(end)
    .bind(per_page)
    .bind(offset)
    .fetch_all(&state.pool)
    .await
    .map_err(ApiError::internal)?;

    let batches: Vec<Value> = rows
        .into_iter()
        .map(
            |(
                id,
                account_id,
                status,
                content_hash,
                broadcast_id,
                error,
                created_at,
                recipients,
                contacts,
            )| {
                json!({
                    "id": id,
                    "account_id": account_id,
                    "status": status,
                    "content_hash": content_hash,
                    "broadcast_id": broadcast_id,
                    "error": error,
                    "created_at": created_at,
                    "recipients": recipients,
                    "contacts": contacts.unwrap_or_default(),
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

async fn delete_batches(
    State(state): State<Arc<AppState>>,
    Json(body): Json<IdsBody>,
) -> Result<Json<Value>, ApiError> {
    if body.ids.is_empty() || body.ids.len() > 500 {
        return Err(ApiError::bad_request("select between 1 and 500 batches"));
    }
    let deleted = queue::delete_batches(&state.pool, &body.ids)
        .await
        .map_err(ApiError::bad_request)?;
    Ok(Json(json!({ "deleted": deleted })))
}

async fn retry_failed(State(state): State<Arc<AppState>>) -> Result<Json<Value>, ApiError> {
    let count = queue::retry_failed(&state.pool)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(json!({ "retried": count })))
}

async fn delete_batch_log(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let deleted = queue::delete_batch(&state.pool, id)
        .await
        .map_err(ApiError::bad_request)?;
    if !deleted {
        return Err(ApiError::not_found("batch log not found"));
    }
    Ok(Json(json!({ "ok": true })))
}

async fn clear_batch_log(State(state): State<Arc<AppState>>) -> Result<Json<Value>, ApiError> {
    let deleted = queue::clear_inactive_batches(&state.pool)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(json!({ "deleted": deleted })))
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

async fn get_mailwizz(State(s): State<Arc<AppState>>) -> Result<Json<Value>, ApiError> {
    crate::mailwizz::view(&s)
        .await
        .map(Json)
        .map_err(ApiError::internal)
}
async fn save_mailwizz(
    State(s): State<Arc<AppState>>,
    Json(p): Json<crate::mailwizz::Patch>,
) -> Result<Json<Value>, ApiError> {
    crate::mailwizz::save(&s, p)
        .await
        .map_err(ApiError::bad_request)?;
    get_mailwizz(State(s)).await
}

async fn get_resend_unsubscribe(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Value>, ApiError> {
    let value = settings::resend_unsubscribe_settings(&state.pool)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(json!({ "enabled": value.enabled })))
}

async fn save_resend_unsubscribe(
    State(state): State<Arc<AppState>>,
    Json(patch): Json<settings::ResendUnsubscribePatch>,
) -> Result<Json<Value>, ApiError> {
    settings::update_resend_unsubscribe(&state.pool, &patch)
        .await
        .map_err(ApiError::bad_request)?;
    get_resend_unsubscribe(State(state)).await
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

    if body.email.trim().is_empty() {
        return Ok(Json(match verifier.check_credentials().await {
            Ok(()) => json!({
                "enabled": true,
                "mode": "login",
                "ok": true,
                "message": "login ok — LiveDeliveryTest permission is present",
            }),
            Err(message) => json!({
                "enabled": true,
                "mode": "login",
                "ok": false,
                "message": message,
            }),
        }));
    }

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

#[derive(Deserialize)]
struct TrackingQuery {
    range: Option<String>,
    date: Option<String>,
    from: Option<String>,
    to: Option<String>,
    source: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    page: Option<i64>,
    per_page: Option<i64>,
}

impl TrackingQuery {
    fn filter(&self) -> tracking::Query {
        tracking::Query {
            source: tracking::Source::parse(self.source.as_deref().unwrap_or("main")),
            range: tracking::Range::parse(self.range.as_deref().unwrap_or("daily")),
            date: self.date.clone(),
            from: self.from.clone(),
            to: self.to.clone(),
        }
    }
}

async fn tracking_summary(
    State(state): State<Arc<AppState>>,
    Query(query): Query<TrackingQuery>,
) -> Result<Json<Value>, ApiError> {
    let summary = tracking::summary(&state.pool, &query.filter())
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(
        serde_json::to_value(summary).map_err(ApiError::internal)?,
    ))
}

async fn tracking_contacts(
    State(state): State<Arc<AppState>>,
    Query(query): Query<TrackingQuery>,
) -> Result<Json<Value>, ApiError> {
    let (page, per_page, _) = page_params(query.page, query.per_page);
    let contacts = tracking::contacts(&state.pool, &query.filter(), page, per_page)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(
        serde_json::to_value(contacts).map_err(ApiError::internal)?,
    ))
}

async fn tracking_links(
    State(state): State<Arc<AppState>>,
    Query(query): Query<TrackingQuery>,
) -> Result<Json<Value>, ApiError> {
    let (page, per_page, _) = page_params(query.page, query.per_page);
    let links = tracking::links(&state.pool, &query.filter(), page, per_page)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(
        serde_json::to_value(links).map_err(ApiError::internal)?,
    ))
}

async fn tracking_export(
    State(state): State<Arc<AppState>>,
    Query(query): Query<TrackingQuery>,
) -> Result<Response, ApiError> {
    let filter = query.filter();
    let links = query.kind.as_deref() == Some("links");
    let csv = if links {
        tracking::export_links_csv(&state.pool, &filter)
            .await
            .map_err(ApiError::internal)?
    } else {
        tracking::export_csv(&state.pool, &filter)
            .await
            .map_err(ApiError::internal)?
    };
    let period = match (
        query.from.as_deref().filter(|v| !v.is_empty()),
        query.to.as_deref().filter(|v| !v.is_empty()),
    ) {
        (Some(from), Some(to)) => format!("{from}-to-{to}"),
        _ => query
            .date
            .clone()
            .unwrap_or_else(|| filter.range.as_str().to_string()),
    };
    let prefix = if links { "links" } else { "tracking" };
    let filename = format!("{prefix}-{period}.csv");
    let mut response = csv.into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
            .map_err(ApiError::internal)?,
    );
    Ok(response)
}

async fn sync_tracking(State(state): State<Arc<AppState>>) -> Result<Json<Value>, ApiError> {
    let (batches, events) = tracking::sync_all(&state)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(json!({ "batches": batches, "events": events })))
}

async fn resend_webhook(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let secret = state.cfg.resend.webhook_secret.trim();
    if secret.is_empty() {
        warn!("Resend webhook secret is not set; accepting unsigned webhook events");
    } else {
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
        };
        if !tracking::verify_svix(
            secret,
            header("svix-id"),
            header("svix-timestamp"),
            header("svix-signature"),
            &body,
        ) {
            warn!("rejected Resend webhook with an invalid signature");
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "invalid signature" })),
            )
                .into_response();
        }
    }

    let payload: Value = match serde_json::from_slice(&body) {
        Ok(payload) => payload,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "invalid json" })),
            )
                .into_response()
        }
    };

    let event_type = payload["type"].as_str().unwrap_or_default();
    let event_second = payload["created_at"]
        .as_str()
        .and_then(tracking::parse_iso8601);
    let message = payload["data"]["email_id"]
        .as_str()
        .filter(|v| !v.is_empty());
    if event_type == "email.sent" || event_type == "email.delivered" {
        if let (Some(id), Some(at)) = (message, event_second) {
            let kind = if event_type == "email.delivered" {
                tracking::MessageTime::Delivered
            } else {
                tracking::MessageTime::Sent
            };
            if let Err(error) = tracking::record_message_time(&state.pool, id, kind, at).await {
                warn!(error = %error, "storing message time failed");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        }
        return StatusCode::OK.into_response();
    }
    if !matches!(
        event_type,
        "email.opened" | "email.clicked" | "email.bounced" | "email.complained"
    ) {
        return Json(json!({ "ok": true, "ignored": event_type })).into_response();
    }

    let data = &payload["data"];
    let broadcast_id = data["broadcast_id"].as_str();
    let email_id = data["email_id"].as_str().unwrap_or_default();
    let subject = data["subject"].as_str();
    let link = data["click"]["link"].as_str();
    let occurred_at = data["click"]["timestamp"]
        .as_str()
        .and_then(tracking::parse_iso8601)
        .or_else(|| {
            payload["created_at"]
                .as_str()
                .and_then(tracking::parse_iso8601)
        })
        .unwrap_or_else(crate::now);
    let svix_id = headers
        .get("svix-id")
        .and_then(|value| value.to_str().ok())
        .unwrap_or(email_id);

    let recipients = data["to"].as_array().cloned().unwrap_or_default();
    let mut stored = 0;
    for recipient in recipients {
        let Some(email) = recipient.as_str() else {
            continue;
        };
        let event_id = format!("{svix_id}:{event_type}:{email}");
        if let Some(id) = message {
            if let Err(error) = tracking::record_event_message(&state.pool, &event_id, id).await {
                warn!(error = %error, "storing event message link failed");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        }
        if let Err(error) = tracking::record(
            &state.pool,
            &tracking::Event {
                event_id: &event_id,
                event_type,
                email,
                broadcast_id,
                link,
                subject,
                occurred_at,
                count: 1,
                source: "webhook",
            },
        )
        .await
        {
            warn!(error = %error, "storing tracking event failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "storage failed" })),
            )
                .into_response();
        }
        if let Some(bid) = broadcast_id
            .filter(|_| !secret.is_empty() && (event_type == "email.opened" || link.is_some()))
        {
            match tracking::is_main_event(&state.pool, &event_id).await {
                Ok(true) => {
                    if let Err(error) = crate::mailwizz::forward(
                        &state,
                        &event_id,
                        bid,
                        email,
                        if event_type == "email.clicked" {
                            link
                        } else {
                            None
                        },
                    )
                    .await
                    {
                        warn!(
                            error = %error,
                            broadcast_id = %bid,
                            %email,
                            "MailWizz tracking forward failed; requesting webhook retry"
                        );
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                }
                Ok(false) => {
                    debug!(broadcast_id = %bid, %email, event_type, "skipping MailWizz forward for unverified event");
                }
                Err(error) => {
                    warn!(error = %error, "checking verified tracking event failed");
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            }
        }
        stored += 1;
    }

    info!(event_type, stored, "tracking webhook stored");
    Json(json!({ "ok": true, "stored": stored })).into_response()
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

const DASHBOARD: &str = include_str!("dashboard.html");
