# Cloudflare Tunnel setup (recommended) — Resend Relay

Ei guide e Cloudflare Tunnel diye `relay.example.com` ke server er Caddy HTTP `:9443` sathe jukto korbo.
Tunnel use korle:
- server e SSL certificate laga na (Cloudflare public HTTPS dey)
- inbound port `80`/`443`/`9443` khulte hoy na
- server e onno service chalte thakleo conflict kore na
- Cloudflare zone er SSL/TLS mode change korte hoy na

Caddy already HTTP `:9443` e cholche (`deploy.sh` auto set kore, Caddyfile: `auto_https off` + `http://:9443`).
`cloudflared` shudhu outbound connection kore Cloudflare er sathe.

---

## 0. Prerequisite check

Server e:
```bash
curl http://127.0.0.1:9443/health
```
`{"status":"ok"}` asha uchit. Na asle age `deploy.sh` run koro ar `sudo systemctl status caddy` check koro.

Domain ta Cloudflare e already add kora thakte hobe.

---

## 1. cloudflared install koro

### Ubuntu / Debian
```bash
sudo mkdir -p --mode=0755 /usr/share/keyrings
curl -fsSL https://pkg.cloudflare.com/cloudflare-main.gpg | sudo tee /usr/share/keyrings/cloudflare-main.gpg >/dev/null
echo "deb [signed-by=/usr/share/keyrings/cloudflare-main.gpg] https://pkg.cloudflare.com/cloudflared any main" | sudo tee /etc/apt/sources.list.d/cloudflared.list
sudo apt-get update
sudo apt-get install -y cloudflared
```

### RHEL / Alma / Rocky / Fedora
```bash
sudo tee /etc/yum.repos.d/cloudflared.repo <<'EOF'
[cloudflared]
name=cloudflared
baseurl=https://pkg.cloudflare.com/cloudflared/rpm
enabled=1
gpgcheck=1
gpgkey=https://pkg.cloudflare.com/cloudflare-main.gpg
EOF
sudo dnf install -y cloudflared
```

Check:
```bash
cloudflared --version
```

---

## 2. Tunnel create koro (Cloudflare Dashboard)

1. Cloudflare Dashboard e login koro.
2. **Zero Trust** (ba **Networking**) → **Tunnels** e jao.
3. **Create a tunnel** → Connector: **Cloudflared** → Next.
4. Tunnel name dao, e.g. `resend-relay` → **Save tunnel**.
5. Dashboard je install command dekhabe (token soho), oita copy koro:
   ```bash
   sudo cloudflared service install <TOKEN>
   ```
   Server e run koro. Eta `cloudflared` systemd service install + start kore, tunnel connect kore.
6. Dashboard e tunnel status **Healthy** hobe.

Check server e:
```bash
sudo systemctl status cloudflared
journalctl -u cloudflared -f
```

**Note:** `<TOKEN>` ta secret—kothao share korio na, git e commit korio na. Token file e save kore rakhte chaile permission `600` rakho.

---

## 3. Public hostname route add koro

1. Tunnel page → **Routes** tab → **Add route** → **Published application**.
2. Subdomain: `relay` (apnar ichha moto), Domain: `example.com` (apnar Cloudflare domain).
3. Service URL: `http://127.0.0.1:9443`
4. **Add route** chapo.

Cloudflare nijei DNS record create kore debe: `relay.example.com` → `CNAME` → `<tunnel-id>.cfargotunnel.com` (Proxied).

**Important:**
- Oi subdomain er purono `A` record (server IP e point) thakle **delete** koro, nahole CNAME conflict korbe.
- Multi-level subdomain (e.g. `a.b.example.com`) hole Cloudflare Advanced Certificate lage; single level `relay.example.com` use koro.

Ei route er public URL: `https://relay.example.com`
Resend webhook URL: `https://relay.example.com/webhooks/resend`

---

## 4. Firewall

- Inbound `9443`, `80`, `443` khola **lagbe na** (Caddy locally 9443 e, tunnel locally connect kore).
- Server theke outbound port `7844` (QUIC/HTTP2) reachable thaka lagbe. Restrictive firewall hole outbound `7844` allow koro.
- SMTP port `1035` (MailWizz/Acelle theke) open rakho as before.
- `9090` public e open rakho na.

---

## 5. Test

Server theke:
```bash
curl http://127.0.0.1:9443/health
curl https://relay.example.com/health
```
Duita tei `{"status":"ok"}` asha uchit.

Browser e `https://relay.example.com` khulle relay dashboard login page asha uchit.

---

## 6. Resend webhook

Resend Dashboard → Webhooks → endpoint:
```
https://relay.example.com/webhooks/resend
```
Events: `email.sent`, `email.delivered`, `email.opened`, `email.clicked`, `email.bounced`, `email.complained`.

Tunnel er karon `webhook_secret`/config change lagbe na.

---

## 7. Troubleshooting

| Problem | Check |
|---|---|
| `502 Bad Gateway` / Cloudflare `1033` | Tunnel down: `sudo systemctl status cloudflared`; Caddy: `curl http://127.0.0.1:9443/health` |
| Tunnel status `Inactive/Down` | Server theke outbound `7844` allow koro; `journalctl -u cloudflared -f` dekho |
| Route add korte DNS conflict | Purono `A` record delete koro oi subdomain er |
| `cloudflared` service restart dorkar | `sudo systemctl restart cloudflared` |
| Webhook 404/502 | Service URL exactly `http://127.0.0.1:9443` ache kina check koro |

Update:
```bash
sudo apt-get update && sudo apt-get install -y cloudflared
sudo systemctl restart cloudflared
```

Remove korte chaile:
```bash
sudo cloudflared service uninstall
```
Ar Cloudflare Dashboard theke tunnel/route delete koro.

---

## 8. Security note

- Dashboard e Cloudflare **Access** enable korle `/webhooks/resend` o block hote pare. Access use korle Resend webhook path er jonno bypass policy banao; na korle Access enable koro na.
- Admin login already ache; webhook signature (`resend.webhook_secret`) verify hoy.
- Token ar `relay.key`/`config.toml` git e commit korio na.
