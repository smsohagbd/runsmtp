---
name: resend-relay
description: Use when working on this Rust SMTP-to-Resend-Broadcast relay (SMTP intake, queue, Stalwart verification, Resend account rotation, scheduler). Read this instead of scanning the whole repo.
---
# resend-relay skill

## Read order (stop when you have enough)
1. This file. 2. `REQUIREMENTS.md` only for the section you touch. 3. Only the module file named below.

## Module map
| Task | File |
|---|---|
| App state, shared clock | src/lib.rs |
| Config + env overrides | src/config.rs, config.example.toml |
| SMTP auth/DATA/parse | src/smtp/ |
| Queue/status transitions | src/queue.rs, migrations/ |
| Stalwart check | src/verifier.rs |
| Resend HTTP calls | src/resend/client.rs |
| Account rotation/cooldown | src/resend/accounts.rs |
| 60s batch cycle | src/scheduler.rs |
| Admin API + dashboard shell | src/admin.rs, src/dashboard.html |
| Resend webhook + tracking stats | src/tracking.rs |
| Provider tracking strip/rewrite | src/rewrite.rs |
| Admin login/sessions | src/auth.rs |
| DB settings (verifier toggle) | src/settings.rs |
| Secret encryption | src/crypto.rs |
| Mock-based tests | tests/ |
| One-email live demo | src/demo.rs, tests/cycle_e2e.rs |

## Invariants
- Batch <=50 (default 20, editable in the dashboard under "Batch"), FIFO pending items, one Resend account per tick, round-robin; skip cooldown accounts and accounts with an active batch so another free account can dispatch. Queue is unlimited (`queue.max_size = 0`).
- SQLite runs one connection (WAL + 30s busy timeout + synchronous NORMAL) so writers queue in-process and `database is locked` cannot happen. Dashboard edits that omit `api_key` keep the saved (encrypted) key.
- All scheduler runs go through `tick`, which holds `AppState.tick_lock`, so dashboard-triggered ticks and the 60s loop never overlap.
- Item status: pending -> verifying -> (invalid | contact_added) -> broadcast_created -> sent | failed.
- Batch status: creating -> sending -> sent -> cleaned, or failed.
- After a broadcast is sent, contacts are only removed from its segment (kept in the account) and the batch becomes `cleaned`. Retention then deletes the oldest already-removed contacts when live count > `retention.max_contacts`, every `retention.interval_secs` (default 120s / 500). Contacts still in an active segment are never pruned.
- Resend client throttles to 10 req/s per key (`resend.min_interval_ms = 100`). Persist batch_id before any API call; broadcasts use `Idempotency-Key: relay-batch-<id>` and contacts `contact-<email>`.
- `/webhooks/resend` is public: if `resend.webhook_secret` is set, Svix signatures are verified (required for MailWizz forwarding). `email.sent`/`email.delivered` store `tracking_message_times` (first time wins); `email.opened`/`email.clicked` link `tracking_event_messages` (event id -> Resend email_id) and store `tracking_events` with `source = 'webhook'` (deduped by svix-id + type + email); `email.bounced`/`email.complained` also store as webhook events. `dashboard_tracking_events` is the main-tracking view: source webhook and open/click `occurred_at / 60 > COALESCE(delivered_at, sent_at) / 60` (later UTC minute) — same-minute/before-delivery events are stored raw but hidden; bounced/complained pass through. Events with no sent/delivered time are hidden until that webhook arrives.
- Historical opens/clicks/bounces/complaints are backfilled from Resend's `GET /broadcasts/:id/recipients?type=opened|clicked|bounced|complained` (per-recipient counts + clicked_links) via `tracking::sync_recent`/`sync_all` — auto on startup (last 90 days, 200 batches) and the "Fetch from Resend" button. Events use stable ids (`resend:<broadcast>:...`), `source = 'resend'`, and upsert `count`; they appear only in the separate "Fetch from Resend" view, never in main tracking.
- Dashboard Tracking has Main tracking, Link tracking (clicks grouped by URL) and Fetch from Resend tabs; all support UTC from/to date range and CSV export (`type=links` for link CSV). Main/link read `dashboard_tracking_events`; Fetch reads `source='resend'`. Summary cards show opens/clicks/bounces/complaints; contacts and CSV include bounced/complained columns.
- `deploy.sh` first run asks for the HTTPS hostname (saved in `/opt/resend-relay/domain`), installs Caddy and writes an HTTP-only `:9443` reverse-proxy Caddyfile (`auto_https off`; Cloudflare terminates TLS); existing matching config is skipped on later deploys. First-install admin bind is `127.0.0.1:9090`.
- Before creating a broadcast, `rewrite::prepare_content` strips Acelle/provider open pixels (`/p/{token}/open`, hidden `transparent.gif`) and unwraps `/p/{base64}/click/{token}` URLs to their real destinations in HTML and text, so Resend's own open/click tracking is used; unsubscribe and asset links are kept.
- MailWizz forwarding (Settings, default off, requires webhook secret): only verified main events are forwarded; match original queue message by broadcast + email (unique message per recipient), extract campaign/subscriber/url hash from MailWizz `track-opening`/`track-url` URLs in stored HTML, call MailWizz API `GET {api_url}/campaigns/{c}/track-opening/{s}` or `.../track-url/{s}/{hash}` with `X-Api-Key`; webhook ids deduped in `mailwizz_forwarded`; failure returns 503 so Resend retries.
- A new batch for an account only starts when that account has no creating/sending/sent batch; segment is cleared first.
- Invalid = definitive verifier answer only; network errors retry up to `verifier.max_attempts`, then failed.
- Verifier can be turned off in the dashboard; off means every recipient is accepted as valid. Its url/user/password/paths live in the `settings` table, seeded from config and re-read every tick.
- Admin login is DB-backed and fixed by the code (`auth::ensure_default_admin` re-applies it each startup), with session cookie `relay_session`; `admin.token` is an optional machine-token fallback. Credentials are in `setup.md`.
- SMTP username/password are DB settings too (password stored as an argon2 hash, changed from the dashboard, checked per AUTH so no restart). Empty hash = all AUTH rejected.
- Resend unsubscribe injection is a DB-backed dashboard toggle, default off; on injects `{{{RESEND_UNSUBSCRIBE_URL}}}` into broadcast content.
- Encryption key: explicit `security.encryption_key`, else auto-generated into `security.key_file` (`relay.key`, gitignored) on first run — no CLI step needed.
- Each account has own api_key + segment_id and can rotate among its configured verified From addresses for each broadcast. Never log secrets.
- SMTP replies 250 only after DB commit.

## Verifier API (confirmed)
Stalwart's Email Delivery test is the real API (ported from the `smtp-relay` reference project):
`GET {base}/api/live/delivery/{urlencoded_email}?timeout=N` with HTTP Basic auth and `Accept: text/event-stream`.
SSE stages: `rcptToSuccess` = valid, `rcptToError` = invalid (reason), `completed` without a verdict = retry; TLSa/DANE/MTA-STS stages are noise, not verdicts. Credential test: `GET {base}/api/token/delivery` (200 ok, 401 bad login, 403 missing LiveDeliveryTest, 404 wrong build). Dashboard fields: base URL, username, password, timeout, concurrency, max attempts, enabled.

## Settings
`cargo run` alone is enough: SQLite owns admin users/sessions, SMTP login, batch size, verifier settings and accounts; config.toml is optional bootstrap (env overrides all keys). Open `/` on admin.bind, create the admin account on first visit, then set the MailWizz SMTP username/password, Stalwart verifier and Resend accounts from the dashboard. `resend-relay hash-password`/`gen-key` exist only for advanced/import use.

## Commands
`cargo fmt && cargo clippy --all-targets -- -D warnings && cargo test` before finishing. Use wiremock for Resend/Stalwart; never call real APIs in tests.
`cargo run -- demo` sends one email through the real SMTP server into mock Stalwart + mock Resend and prints every stage until the batch is `cleaned`. `cargo test --test cycle_e2e -- --nocapture` runs the same circle as a test. The dashboard's "Send test email" instead queues one real item and runs a tick, so it hits the configured Resend account.

## When unsure
Check official Resend docs for endpoint/limits; ask the user for the Stalwart verify endpoint format rather than guessing.

## Update rule
After changing architecture, status names, config keys or endpoints, update this file and REQUIREMENTS.md (keep under 80 lines).
