# Setup — Resend Relay

Kono CLI secret banate hobe na. Shudhu run koro, tarpor browser theke sob setup.

## 1. Prerequisites
- Rust toolchain (`rustc`, `cargo`) install thakte hobe.
- Windows e MSVC/GNU linker thakte hobe (`rustup default stable-msvc` ba `stable-gnu` + gcc).
- MailWizz ak jaygay theke SMTP connect korte parbe (same machine ba LAN).
- Webhook er jonno akta public domain + HTTPS (VPS hole section 6 dekho).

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
Login korar por nicher card gulo fill koro:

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

## 5. Resend domain + open/click tracking (A to Z)

Resend tracking **default off**. Duita condition ek shathe true hole tabe tracking kaj kore:
(1) domain e `open_tracking`/`click_tracking` on, ar (2) tracking subdomain DNS verify kora.
Eta na korle Resend open/click event pathay na, tai webhook e kono real data ashe na.

1. Resend Dashboard → **Domains** → **Add Domain** → apnar sending domain (e.g. `mail.example.com`).
2. Resend ja DNS record dey (SPF, DKIM, optional DMARC) segulo DNS provider (Cloudflare/GoDaddy/Namecheap) e add koro, tarpor **Verify** chapao. Status `verified` hote hobe.
3. Oi domain er **Configuration** tab → **Enable tracking metrics** → **Configure**:
   - Open tracking = ON
   - Click tracking = ON
   - Tracking subdomain name dao (e.g. `links` → `links.mail.example.com`)
   - **+Add domain** chapo
4. Resend je **Tracking** CNAME record dekhabe (e.g. `links.mail.example.com` → `links1.resend-dns.com`) seta DNS e add koro. CAA record thakle Resend je CAA record dey setao add koro.
5. **I've added the records** → verify koro. Tracking subdomain verified na hole open/click tracking active hobe na.
6. Test: ekta test email pathiye Resend Dashboard → **Emails** → oi email e open/click event asha check koro.
   - Click tracking on thakle email er link gulo `links.mail.example.com` diye rewrite hobe — eta normal.
   - Plain-text only email e open tracking hoy na; HTML body thakte hobe.

**Note:** Apple Mail Privacy Protection, Gmail image proxy, corporate scanners etc. delivery er same minute e bot open/click generate kore.
Tai relay **Main tracking** e sudhu delivery time er **porer UTC minute** e asha open/click count kore (delivery time == open/click minute hole bad).

## 6. HTTPS domain (Cloudflare) + Resend webhook (A to Z)

Resend webhook sudhu public **HTTPS** URL e pathay. Local `http://ip:9090` e webhook ashe na.
Amra **Cloudflare** diye public HTTPS/SSL handle kori; server e Caddy shudhu **HTTP :9443** e reverse proxy kore.
Tai server e Let's Encrypt/SSL certificate laga na, port 80/443 o laga na.

**Recommended setup: Cloudflare Tunnel** — step-by-step guide: [`CLOUDFLARE_TUNNEL.md`](CLOUDFLARE_TUNNEL.md).
Tunnel use korle inbound `9443` khulte o hoy na, zone SSL mode change korte o hoy na.

### 6.1 Domain point koro (Cloudflare)
1. Cloudflare DNS e `A` record: `relay.example.com` → `<VPS public IP>`, Proxy status **Proxied (orange cloud)**.
2. Cloudflare public HTTPS (`https://relay.example.com`) nijei provider kore.
3. Origin e connection er jonno:
   - **Origin Rule** (Recommended): hostname `relay.example.com` → Destination Port `9443`; Cloudflare SSL/TLS mode **Flexible** (origin HTTP) rakho.
   - Ba **Cloudflare Tunnel (cloudflared)**: public hostname → `http://127.0.0.1:9443` (tahole firewall e 9443 khulbei na).
4. VPS firewall/security group e port `9443` open koro (Cloudflare theke asha traffic er jonno) ar `1035` (SMTP) open rakho.
   Caddy HTTPS na koray `80`/`443` khola lage na (server e onno service chalte pare).
5. `9090` public e bondho rakho; sudhu Caddy `127.0.0.1:9090` e proxy korbe.

### 6.2 Caddy install + config (Ubuntu/Debian)
`deploy.sh` first run e hostname ask kore, Caddy install kore, `/etc/caddy/Caddyfile` e HTTP :9443 reverse proxy auto set kore.
Tai normally manual kichu korte hobe na.
Manual setup dorkar hole:
```bash
sudo apt-get update
sudo apt-get install -y debian-keyring debian-archive-keyring apt-transport-https curl
curl -1sLf 'https://dl.cloudsmith.io/public/caddy/stable/gpg.key' | sudo gpg --dearmor -o /usr/share/keyrings/caddy-stable-archive-keyring.gpg
curl -1sLf 'https://dl.cloudsmith.io/public/caddy/stable/debian.deb.txt' | sudo tee /etc/apt/sources.list.d/caddy-stable.list
sudo apt-get update
sudo apt-get install -y caddy
```

`/etc/caddy/Caddyfile`:
```caddyfile
# resend-relay (managed by deploy.sh)
{
    auto_https off
}

http://:9443 {
    reverse_proxy 127.0.0.1:9090
}
```
Reload:
```bash
sudo systemctl reload caddy
sudo systemctl status caddy
```
Check server theke: `curl http://127.0.0.1:9443/health` → `{"status":"ok"}`
Cloudflare hoye public: `curl https://relay.example.com/health` → `{"status":"ok"}`

**Note:** `deploy.sh` first install e config.toml er admin bind `127.0.0.1:9090` rakhe, Caddy `127.0.0.1:9090` e proxy kore.
Purono install e `0.0.0.0:9090` thakleo Caddy kaj korbe; chaile `[admin] bind = "127.0.0.1:9090"` kore restart koro.
Caddy port 9443 use koray server e onno kono service 9443 e na thakle hobe.

### 6.3 Resend webhook add koro
1. Resend Dashboard → **Webhooks** → **Add Endpoint**.
2. Endpoint URL: `https://relay.example.com/webhooks/resend`
3. Events select koro (6 tai must):
   - `email.sent`
   - `email.delivered`
   - `email.opened`
   - `email.clicked`
   - `email.bounced`
   - `email.complained`
   (Chaile `email.delivery_delayed`, `email.failed`, `email.suppressed` o select korte paro; relay segulo ignore kore.)
4. Save → signing secret copy koro (`whsec_...`).
5. `/opt/resend-relay/config.toml` (ba local `config.toml`) e `[resend]` section e:
   ```toml
   [resend]
   webhook_secret = "whsec_..."
   ```
   Ba systemd env: `RESEND_WEBHOOK_SECRET=whsec_...`
6. Restart: `sudo systemctl restart resend-relay` (local hole `cargo run` abar start).
7. Test: Resend Dashboard webhook page e **Send test** / replay, ba ekta real email pathiye open/click koro.
   Log dekho: `journalctl -u resend-relay -f` → `tracking webhook stored` asha uchit.
   Signature bhul hole log e `rejected Resend webhook with an invalid signature` ashe (401).

**Important:** `email.sent` ar `email.delivered` webhook na thakle relay delivery time jante pare na, tai Main tracking kono open/click count korbe na (verification er jonno sent/delivered time lagbe). Resend webhook retry/replay kore purono event pathate paro.

## 7. Tracking page (Main / Link / Fetch from Resend)

Dashboard → **Tracking** e tin ta tab:

- **Main tracking** — real webhook events. Opens/clicks count hoy sudhu jokhon event time delivery time er **porer UTC minute** e hoy (delivery time na thakle sent time).
  Delivery minute == open/click minute hole bot dhore bad; event time delivery er age hole o bad. Contact list e Opens, Clicks, Bounced, Complained column + date range + Export CSV. Summary cards e Opens, Clicks, Bounces, Complaints.
- **Link tracking** — kon link e koyta click, koyta unique contact, last click time. Same date range + Export CSV.
- **Fetch from Resend** — purono broadcast er Resend API counts (`GET /broadcasts/:id/recipients?type=opened|clicked|bounced|complained`) import kore.
  Button: **Fetch from Resend**. Eta Resend er aggregate counts, event-wise timestamp nei tai Main tracking theke alada rakha hoy.
  Startup e automatic recent 90 diner backfill hoy; button sob available batch sync kore.

Date filter: `From date` / `To date` (UTC, inclusive) ba Quick range (Today / Last 7 days / Last 30 days / All time).
Export CSV selected tab + selected date range er jonno download hoy.

**Acelle / provider tracking replace (automatic):**
Broadcast bananor age relay incoming HTML + text theke provider tracking bad dey (`src/rewrite.rs`):
- `.../p/{token}/open` open tracking pixel ar hidden `transparent.gif` pixel remove kore
- `.../p/{base64}/click/{token}` click URL er base64 decode kore asol destination URL bosay (HTML attribute + text duitatei)
- Acelle unsubscribe link (`/c/.../unsubscribe/...`) ar normal asset/font link thake
Tarpor Resend er nijer open pixel + click tracking (domain e tracking subdomain verified thakle) apply hoy.
Tai dashboard Link tracking e asol destination link dekhabe, Acelle tracking ar use hobe na.

**Rule summary (Main tracking):**
- `email.sent` / `email.delivered` webhook theke message id er time store hoy.
- `email.opened` / `email.clicked` webhook er time `> delivered_at` (na thakle `> sent_at`) hole verified.
- `email.bounced` / `email.complained` webhook direct Main tracking e Bounces/Complaints hisebe ashe (bot filter lage na).
- Same minute as delivery / before delivery / time na jana event Main tracking e dekhabe na.
- `Fetch from Resend` data kokhono Main tracking e mix hobe na.
- Export CSV columns: `email,opens,clicks,bounced,complained,last_event,clicked_links`.

## 8. MailWizz open/click forwarding (A to Z)

Resend webhook theke real open/click peleo MailWizz campaign stats e update korte relay MailWizz API call kore.
MailWizz API endpoint:
- Open: `GET {API-URL}/campaigns/{campaign_uid}/track-opening/{subscriber_uid}`
- Click: `GET {API-URL}/campaigns/{campaign_uid}/track-url/{subscriber_uid}/{url_hash}`
Header: `X-Api-Key: <MailWizz API key>`

Setup:
1. MailWizz e campaign **Track opens** ar **Track clicks** ON koro, jate outgoing email HTML e MailWizz tracking pixel (`track-opening`) ar link (`track-url`) URL thake.
   Ei URL gulo theke relay campaign_uid + subscriber_uid + url_hash ber kore.
2. MailWizz → customer/account → **API keys** → API key create/collect koro.
3. MailWizz API URL: `https://<mailwizz-domain>/api/index.php` (clean URL na thakle `index.php` part ta must; trailing slash nei).
4. Relay Dashboard → **Settings** → **MailWizz campaign tracking**:
   - `Forward Resend opens and clicks to MailWizz` = ON
   - `MailWizz API base URL` = `https://<mailwizz-domain>/api/index.php`
   - `MailWizz API key` = apnar key
   - Save
5. Enable korar jonno `[resend] webhook_secret` set thaka lagbe (relay sudhu signed live webhook forward kore).
6. Test: campaign pathao → email open/click koro (delivery er pore, alada second e) → MailWizz campaign stats e open/click barbe.
   Relay log e `MailWizz tracking forward failed` asle API URL/key/permission check koro. Forward fail korle webhook 503 dey, Resend retry kore.

**Note:** Forwarding only real (verified) events er jonno hoy — same-minute bot open/click MailWizz e jay na.
Agar HTML e MailWizz tracking URL na thake (tracking off / personalization nei), relay kichu forward korte parbe na.

## 9. MailWizz delivery server
- Host: ei machine er IP (same machine hole `127.0.0.1`)
- Port: `1035`
- Username / Password: dashboard er SMTP intake e ja set korle
- Encryption: none (TLS nei)
- Test connection → `250` asha uchit

## 10. Queue dekha / control
Dashboard e alada **Queue** ar **Log** section, duitatei page per 20 items:
- **Queue**: queue stats (pending / invalid / contact_added / broadcast_created / sent / failed) + per-item list (email, status, batch, broadcast, attempts, error)
- **Log**: protita broadcast batch + **Contacts** column (oi batch e koyta recipient chilo), status, broadcast id, error
- Prev / Next diye page change; `Retry failed items` failed item gulo abar queue te dey
- Broadcast sent hole contact **delete hoy na** — shudhu segment theke remove hoy. Prottek 2 min e check kore account e `500+` live contact hole oldest gulo delete kore (`[retention]` config: `interval_secs`, `max_contacts`). Active segment er contact kokhono delete hoy na.

## 11. Useful commands
```powershell
cargo run -- demo                 # offline one-email circle (mock Resend/Stalwart, no real send)
cargo test
cargo test --test cycle_e2e -- --nocapture
cargo fmt; cargo clippy --all-targets -- -D warnings
```

## 12. Files / data
- `relay.db` — queue (unlimited), accounts, settings, admin login (SQLite)
- `relay.key` — encryption key (auto-generated, gitignored)
- `config.toml` — optional bootstrap. `batch.size = 20`, `queue.max_size = 0` (unlimited).
- Restart korleo login, SMTP login, verifier settings, accounts sob thake.
- Account `edit` korle API key field khali rakhle purono key tai thake (replace korte chaile notun key dao).

## 13. Stalwart verification detail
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

## 14. VPS deploy (one command)
Ubuntu / Debian / RHEL / Alma / Rocky te:

```bash
git pull
sudo bash deploy.sh
```
Prothom bar script hostname jiggesh korbe, e.g. `relay.example.com` dao (ba `sudo bash deploy.sh relay.example.com`).
Hostname `/opt/resend-relay/domain` e save thake, tai porer deploy e ar jiggesh korbe na.
Saved hostname ar Caddyfile already thik thakle Caddy setup step ta skip hoy (`Caddy already configured ... (skipped)`),
tai code update korle shudhu relay binary restart hoy—Caddy abar setup hoy na.
Hostname change korte chaile notun hostname pass koro: `sudo bash deploy.sh new.example.com`.

Script ta:
- Rust + build dependency install kore (na thakle)
- release binary build kore `/opt/resend-relay/resend-relay` e install kore
- first run e `config.toml` banay (dashboard `127.0.0.1:9090`, Caddy HTTP :9443 diye expose hoy)
- `resend-relay.service` systemd unit likhe enable + start kore
- hostname diye Caddy install kore, `/etc/caddy/Caddyfile` e `auto_https off` + `http://:9443 { reverse_proxy 127.0.0.1:9090 }` likhe Caddy enable/restart kore
- print kore: dashboard URL + webhook URL `https://<hostname>/webhooks/resend` + origin `HTTP :9443`

Cloudflare e oi hostname point koro (Proxied) ar origin port `9443` e pathao (Origin Rule + SSL mode Flexible, ba Cloudflare Tunnel → `http://127.0.0.1:9443`).
Server e SSL certificate laga na; firewall e port `9443` (Cloudflare theke) ar `1035` (SMTP) open koro. `80`/`443` laga na.
Purono `Caddyfile` thakle backup `Caddyfile.bak.<timestamp>` banay.

Update korte chaile abar `git pull && sudo bash deploy.sh` — binary rebuild + restart hobe, kintu
`/opt/resend-relay/relay.db`, `relay.key`, `config.toml`, `domain` **delete/overwrite hobe na**.
DB na thakle app nijei notun banay; thakle purono data thake.
Hostname change korte chaile: `sudo bash deploy.sh new.example.com` ba `domain` file edit kore redeploy.

```bash
systemctl status resend-relay caddy
journalctl -u resend-relay -f
journalctl -u caddy -f
```

Firewall / provider security group e port `1035` (SMTP) ar `9443` (Caddy HTTP origin, Cloudflare theke) open koro.
`9090` public e na khule Cloudflare + Caddy `https://relay.example.com` use koro.
Dashboard login: `smsohag` / `SOhag999@#`.
