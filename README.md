# runsmtp

Rust relay: **MailWizz → SMTP intake → SQLite queue → Stalwart verification → Resend Broadcasts**.

Resend Broadcasts only send to contacts in a segment, and each account has a contact
limit, so the relay keeps a small segment alive: it verifies addresses, adds a batch
(default 20), creates a broadcast, waits for it to be sent, then cleans the segment.

## Features
- SMTP server on `1035` with AUTH PLAIN/LOGIN (credentials managed in the dashboard)
- Unlimited durable queue (SQLite/WAL, single-writer so no `database is locked`)
- Stalwart verification with a dashboard on/off toggle and test button
- Multiple Resend accounts with round-robin rotation, cooldowns and encrypted API keys
- Contacts are kept after sending (removed from the segment) and pruned in the background: every 2 min the oldest are deleted once an account has more than 500
- Per-batch broadcast names (`Resend Relay - batch N - <subject>`)
- Admin dashboard + login (`smsohag`) in a sidebar layout: Overview, Queue, Log, Tracking, Accounts, Settings
- Tracking page from Resend webhooks: daily/weekly/monthly opens & clicks, per-contact links (or "no link")
- Historical opens/clicks backfilled from the Resend recipients API on startup (plus a manual sync button)
- Send test email from the panel; log shows each batch's contact count
- One-command VPS deploy with systemd (`deploy.sh`), data survives updates

## Quick start (local)
```bash
cargo run
```
Open <http://127.0.0.1:8080> and sign in. First run auto-creates `relay.key`; SMTP login,
verifier settings and Resend accounts are all configured from the dashboard.

See [setup.md](setup.md) for the full step-by-step (Banglish) guide.

## Deploy to a VPS (Ubuntu/Debian/RHEL)
```bash
sudo bash deploy.sh
```
The script installs Rust/build deps if needed, builds the release binary, installs it to
`/opt/resend-relay`, writes a systemd unit, and enables + starts the service.
Run it again to update: the existing `relay.db`, `relay.key` and `config.toml` are kept.

```bash
systemctl status resend-relay
journalctl -u resend-relay -f
```

Open ports `1035` (SMTP) and `8080` (dashboard) in your firewall / provider security group.

## Tests
```bash
cargo fmt
cargo clippy --all-targets -- -D warnings
cargo test
```
