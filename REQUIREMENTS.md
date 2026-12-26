# Resend Relay — Requirements (v1)

## 1. Goal
A Rust service that accepts email from MailWizz over SMTP, queues recipients, verifies each address via Stalwart, then sends them through Resend **Broadcasts** (not normal send) in batches of max 50 per minute, rotating across multiple Resend API keys.

Why: Resend broadcasts only go to contacts in a segment, and the account has a contact limit of 1000. So the app keeps the segment small (<=50 at a time), sends, then cleans it.

## 2. Flow
```
MailWizz --SMTP:1035 (AUTH)--> [SMTP server] -> [Queue (SQLite)]
every 60s: [Scheduler] -> pick next Resend account (round-robin)
  1. Cleanup: remove previous batch contacts from that account's segment (only if previous broadcast finished)
  2. Take first <=50 pending queue items (same content group)
  3. Verify each address via Stalwart HTTP endpoint (Basic Auth)
  4. valid -> create Resend contact + add to segment ; invalid -> mark `invalid`
  5. Create broadcast (segment_id, from, subject, html) with send=true
  6. Save broadcast_id, mark items `sent_pending`
  7. Next tick: poll broadcast status; when sent -> items `sent`, then cleanup contacts
```

## 3. Components
### 3.1 SMTP server (port 1035)
- Listen 0.0.0.0:1035, AUTH PLAIN/LOGIN, one username/password from config (hashed password).
- On DATA: parse MIME (From, Subject, text/html body, headers like List-Unsubscribe, Message-ID), read recipients from RCPT TO.
- Store message once (`messages`), one row per recipient (`queue`). Reply `250` only after DB commit.
- Reject with 4xx if queue is full (max configurable), 5xx for bad auth/invalid syntax.
- MailWizz sends one message per recipient, so many messages with identical content: dedupe by `content_hash` = hash(from+subject+html+text).

### 3.2 Queue (SQLite via sqlx; persistent across restarts)
`queue`: id, message_id, email, content_hash, status(pending|verifying|invalid|contact_added|broadcast_created|sent|failed), attempts, resend_account_id, resend_contact_id, broadcast_id, error, created_at, updated_at.
FIFO by id. Batch = first <=50 pending items (the broadcast uses the first item's subject/body for all contacts; batch size remains the controlling limit).

### 3.3 Verifier (Stalwart)
- Base URL, username, password (HTTP Basic Auth), timeout, concurrency (e.g. 10).
- Call Stalwart's delivery test: `GET {base}/api/live/delivery/{email}?timeout=N` (SSE). `rcptToSuccess` => valid, `rcptToError` => `invalid` (no retry). Stream ends without a verdict or network/5xx => retry later (max attempts), do not mark invalid.
- Credential/permission check: `GET {base}/api/token/delivery` (200 ok, 401 bad login, 403 missing LiveDeliveryTest permission).

### 3.4 Resend accounts (multiple, via config + admin API/UI)
Fields: name, api_key (encrypted/at rest not logged), segment_id, multiple verified from_addresses, per-account from_address_index, reply_to, enabled, last_used_at, cooldown_until, fail_count. Each broadcast rotates to the next From address for that account; existing accounts retain their current From address as the initial list entry.
- Add/edit/disable/delete without restart.
- **Rotation**: each minute pick next enabled account (round-robin by last_used_at, skip cooldown and accounts with an active batch). If only 1 enabled -> wait for its active batch to finish. On 429/401/quota error -> cooldown that account; use another available account on a later tick.
- Each account has its OWN segment_id (segments belong to the account that owns the API key). Key must be a full-access key (sending-only keys fail on contacts/segments with 401 restricted_api_key).

### 3.5 Resend client (reqwest)
Base `https://api.resend.com`, `Authorization: Bearer <key>`.
- Create contact: `POST /contacts` (email, unsubscribed=false)
- Add to segment: `POST /contacts/:id/segments/:segment_id` (or create with segments)
- Remove from segment: `DELETE /contacts/:id/segments/:segment_id`
- Delete contact: `DELETE /contacts/:id` (use this if the 1000 contact limit counts total contacts — removing from segment alone does NOT free contact quota)
- Create broadcast: `POST /broadcasts` {segment_id, from, subject, html, text, send:true}
- Get broadcast: `GET /broadcasts/:id` for status
- Handle 429 with backoff (default 2 req/s per key per docs of some sources; account limit often 10 req/s) -> client-side rate limiter per key. Verify current limits in official docs.
Treat exact endpoint shapes as "verify against https://resend.com/docs/api-reference" before implementing.

## 4. Critical rules (do not break)
1. NEVER delete/clean contacts while the broadcast is still sending. Cleanup only after broadcast status is sent (otherwise recipients may be dropped).
2. Max 50 contacts per account at once; segment should be empty before adding a new batch.
3. Idempotency: if app crashes after creating contacts/broadcast, restart must resume from queue status, never create duplicate broadcast for same batch (store batch_id before API call).
4. Never log API keys, passwords, or full email bodies.
5. A broadcast must include unsubscribe handling per Resend rules (use `{{{RESEND_UNSUBSCRIBE_URL}}}` or keep MailWizz link in body).
6. MailWizz personalization is already rendered per recipient; if content differs per recipient, each distinct content needs its own broadcast (many small batches). Warn in logs if batches are consistently <5.

## 5. Config (config.toml + env override)
smtp.bind, smtp.username, smtp.password_hash, queue.max_size, batch.size=50, batch.interval_secs=60, verifier.{url,username,password,timeout,concurrency}, db.path, admin.{bind,token}, log.level.

## 6. Admin API (axum, token auth)
GET/POST/PATCH/DELETE /accounts ; GET /queue/stats ; GET /batches ; POST /queue/retry-failed ; GET /health ; GET /metrics (optional).

## 7. Suggested crates
tokio, axum, sqlx(sqlite), reqwest(rustls), serde, mail-parser, an SMTP server crate (e.g. mailin-embedded or samotop) or custom tokio parser, tracing, config, argon2, thiserror/anyhow, governor (rate limit), wiremock (tests).

## 8. Layout
```
src/main.rs  config.rs  db.rs  smtp/  queue.rs  verifier.rs  resend/{client.rs,accounts.rs}  scheduler.rs  admin.rs
migrations/  tests/  AGENTS.md  .agents/skills/resend-relay/SKILL.md
```

## 9. Acceptance
- MailWizz delivery server test passes with auth on 1035.
- 120 queued recipients => 3 ticks, 50/50/20, accounts rotate A,B,A...
- Invalid addresses never reach Resend.
- Restart mid-batch causes no duplicates and no lost items.
- Mock-based tests for Resend + Stalwart.
Tracking: main view counts only webhook opens/clicks in a UTC minute strictly after the delivery minute (fallback sent time); same-minute/pre-delivery events are hidden. Bounces/complaints come from webhooks and Resend API history (separate "Fetch from Resend" view, which also imports opens/clicks/bounces/complaints). Link tracking groups verified clicks by URL. Both support date range + CSV export. MailWizz tracking forwarding: dashboard-configurable, default off; forwards only verified signed-webhook open/click events using recipient-specific MailWizz API tracking paths from retained SMTP messages. deploy.sh first run asks for HTTPS hostname and auto-configures Caddy as HTTP :9443 behind Cloudflare (no server TLS; saved hostname/Caddyfile reused on later deploys). Before broadcast creation, Acelle/provider tracking pixels are removed and click URLs are decoded to real destinations so Resend tracking is used.
