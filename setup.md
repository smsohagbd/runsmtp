# Setup — Resend Relay

Kono CLI secret banate hobe na. Shudhu run koro, tarpor browser theke sob setup.

## 1. Prerequisites
- Rust toolchain (`rustc`, `cargo`) install thakte hobe.
- Windows e MSVC/GNU linker thakte hobe (`rustup default stable-msvc` ba `stable-gnu` + gcc).
- MailWizz ak jaygay theke SMTP connect korte parbe (same machine ba LAN).

## 2. Run
Project folder e:

```powershell
cargo run
```

`config.toml` na thakleo cholbe (default: SMTP `0.0.0.0:1035`, admin `127.0.0.1:9090`, DB `relay.db`).
Prothom run e `relay.key` nijei create hoy (secrets encrypt korar jonno, gitignored).

## 3. Admin login (fixed)
Browser e kholo:

```
http://127.0.0.1:9090
```

| Field | Value |
|---|---|
| Username | `smsohag` |
| Password | `SOhag999@#` |

Ei account code e fixed — prottek startup e abar set hoy, tai login always kaj korbe.
(Poralekha: code e hardcoded credential, tai public server e expose korio na.)

## 4. Dashboard theke setup
Login korar por nicher card gulо fill koro:

1. **SMTP intake**
   - `MailWizz username` (e.g. `mailwizz`)
   - `MailWizz password` (nijer moto, min 6 char)
   - Save → sathe sathe apply (restart lagbe na). Password argon2 hash hoye DB te thake.

2. **Batch**
   - `Recipients per broadcast` — 1 theke 50 er moddhe, e.g. 20
   - Save → porer cycle theke ei limit apply (config file edit lage na)

3. **Stalwart verifier**
   - `Stalwart base URL`: e.g. `http://stalwart:8080` (path nei; relay nijei `/api/live/delivery/{email}` call kore)
   - Username / Password: Stalwart admin account, jeta `LiveDeliveryTest` permission pay
   - `Verify addresses with Stalwart` checkbox = on/off
   - Save → `Check login` (`/api/token/delivery`) diye credential+permission verify koro, `Test verifier` e ekta email diye verdict dekho (`valid` / `invalid` / `retry`)
   - Off korle kono verification hobe na, sob recipient valid dhora hobe.  
   - Logic: SSE stream e `rcptToSuccess` = valid, `rcptToError` = invalid; TLS/DANE error gulo ignore, verdict na pele retry.
   - **Note**: verification tokhon e hoy jokhon ekta batch dispatch hoy. Toggle korar age already dispatch hoye jawa batch ar broadcast e eta apply hoy na. Prottek recipient er verdict ekhon log e dekhabe (`verifier accepted/rejected ...`), ar Queue table er `error` column e invalid/retry reason thakbe.

4. **Resend accounts**
   - Name, full-access API key (`re_...`), Segment ID, From address, optional Reply-to
   - Add → table theke `test` button e key + segment validate koro
   - `edit` korle API key khali rakhle purono key tai thake

5. **Send test email**
   - Recipient address likhe `Send` chapao
   - Eta apnar configured Resend account + segment diye **asol email** pathay (same path jasob MailWizz mail jay)
   - Result e queue/broadcast status dekhabe. Broadcast fully sent hole Queue table e `sent`/`cleaned` dekhbe.

6. **Tracking (open/click)**
   - Resend Dashboard → **Domains** → domain → Configuration e open/click tracking on korun ar tracking subdomain verify korun (ager message e detail).
   - Resend Dashboard → **Webhooks** → endpoint add: `https://<relay-public-url>/webhooks/resend`, events select `email.opened` ar `email.clicked`.
   - Signing secret ta `config.toml` er `[resend] webhook_secret = "whsec_..."` e din (ba `RESEND_WEBHOOK_SECRET` env).
   - Dashboard → **Tracking** page e Daily/Weekly/Monthly stats ar kon kon contact open/click koreche dekhbe. Click na thakle links column e **no link**.
   - **Purono (webhook setup er age) sent broadcast gular data**: app startup e Resend API theke auto-backfill kore; Tracking page er **Sync from Resend** button diye manually o sync korte parbe. Backfilled event gular date = broadcast sent time.
   - Webhook URL publicly reachable hote hobe; HTTPS er jonno reverse proxy (Caddy/Nginx) use koro.

## 5. MailWizz delivery server
- Host: ei machine er IP (same machine hole `127.0.0.1`)
- Port: `1035`
- Username / Password: dashboard er SMTP intake e ja set korle
- Encryption: none (TLS nei)
- Test connection → `250` asha uchit

## 6. Queue dekha / control
Dashboard e alada **Queue** ar **Log** section, duitatei page per 20 items:
- **Queue**: queue stats (pending / invalid / contact_added / broadcast_created / sent / failed) + per-item list (email, status, batch, broadcast, attempts, error)
- **Log**: protita broadcast batch + **Contacts** column (oi batch e koyta recipient chilo), status, broadcast id, error
- Prev / Next diye page change; `Retry failed items` failed item gulo abar queue te dey
- Broadcast sent hole contact **delete hoy na** — shudhu segment theke remove hoy. Prottek 2 min e check kore account e `500+` live contact hole oldest gulo delete kore (`[retention]` config: `interval_secs`, `max_contacts`). Active segment er contact kokhono delete hoy na.

## 7. Useful commands
```powershell
cargo run -- demo                 # offline one-email circle (mock Resend/Stalwart, no real send)
cargo test                        # 30 tests
cargo test --test cycle_e2e -- --nocapture
cargo fmt; cargo clippy --all-targets -- -D warnings
```

## 8. Files / data
- `relay.db` — queue (unlimited), accounts, settings, admin login (SQLite)
- `relay.key` — encryption key (auto-generated, gitignored)
- `config.toml` — optional bootstrap. `batch.size = 20`, `queue.max_size = 0` (unlimited).
- Restart korleo login, SMTP login, verifier settings, accounts sob thake.
- Account `edit` korle API key field khali rakhle purono key tai thake (replace korte chaile notun key dao).

## 9. Stalwart verification detail
Relay Stalwart er Email Delivery test API use kore:

```
GET {base}/api/live/delivery/{email}?timeout=10
Authorization: Basic <username:password>
Accept: text/event-stream
```

- `rcptToSuccess` stage → address valid
- `rcptToError` stage → address invalid (reason soho)
- `completed` ar kono `rcptToSuccess` nei → retry
- TLSa/DANE/MTA-STS error stage gulo path noise, mailbox verdict na
- Login/permission test: `GET {base}/api/token/delivery` → `Check login` button

## 10. VPS deploy (one command)
Ubuntu / Debian / RHEL / Alma / Rocky te:

```bash
sudo bash deploy.sh
```

Script ta:
- Rust + build dependency install kore (na thakle)
- release binary build kore `/opt/resend-relay/resend-relay` e install kore
- first run e `config.toml` banay (dashboard `0.0.0.0:9090`)
- `resend-relay.service` systemd unit likhe enable + start kore

Update korte chaile abar `sudo bash deploy.sh` — binary rebuild + restart hobe, kintu
`/opt/resend-relay/relay.db`, `relay.key`, `config.toml` **delete/overwrite hobe na**.
DB na thakle app nijei notun banay; thakle purono data thake.

```bash
systemctl status resend-relay
journalctl -u resend-relay -f
```

Firewall / provider security group e port `1035` (SMTP) ar `9090` (dashboard) open koro.
Dashboard login: `smsohag` / `SOhag999@#`.
