#!/usr/bin/env bash
# One-command install/update for Linux VPS (Ubuntu/Debian/RHEL/Alma/Rocky).
# Usage: sudo bash deploy.sh [relay.example.com]
# First run asks for the HTTPS hostname and configures Caddy automatically.
# Re-running updates the binary and restarts the service; relay.db, relay.key,
# config.toml and domain in /opt/resend-relay are never deleted or overwritten.

set -euo pipefail

APP="resend-relay"
SERVICE="resend-relay"
INSTALL_DIR="/opt/resend-relay"
DOMAIN_FILE="${INSTALL_DIR}/domain"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

if [[ ${EUID} -ne 0 ]]; then
  echo "Please run as root: sudo bash deploy.sh" >&2
  exit 1
fi

RELAY_HOSTNAME="${1:-${RELAY_HOSTNAME:-}}"
if [[ -z "$RELAY_HOSTNAME" && -f "$DOMAIN_FILE" ]]; then
  RELAY_HOSTNAME="$(tr -d '[:space:]' <"$DOMAIN_FILE")"
fi
if [[ -z "$RELAY_HOSTNAME" && -t 0 ]]; then
  while [[ -z "$RELAY_HOSTNAME" ]]; do
    read -r -p "Enter domain for HTTPS (e.g. relay.example.com): " RELAY_HOSTNAME || true
    RELAY_HOSTNAME="${RELAY_HOSTNAME#http://}"
    RELAY_HOSTNAME="${RELAY_HOSTNAME#https://}"
    RELAY_HOSTNAME="${RELAY_HOSTNAME%%/*}"
    RELAY_HOSTNAME="$(printf '%s' "$RELAY_HOSTNAME" | tr -d '[:space:]')"
    if [[ ! "$RELAY_HOSTNAME" =~ ^[A-Za-z0-9.-]+\.[A-Za-z0-9-]+$ ]]; then
      echo "Invalid hostname. Example: relay.example.com" >&2
      RELAY_HOSTNAME=""
    fi
  done
elif [[ -z "$RELAY_HOSTNAME" ]]; then
  echo "WARNING: no hostname given (set RELAY_HOSTNAME or run interactively); skipping Caddy setup." >&2
fi

install_caddy() {
  if command -v caddy >/dev/null 2>&1; then
    return 0
  fi
  echo "==> Installing Caddy"
  if command -v apt-get >/dev/null 2>&1; then
    apt-get update -y
    DEBIAN_FRONTEND=noninteractive apt-get install -y \
      debian-keyring debian-archive-keyring apt-transport-https curl gnupg
    curl -1sLf 'https://dl.cloudsmith.io/public/caddy/stable/gpg.key' \
      | gpg --dearmor --yes -o /usr/share/keyrings/caddy-stable-archive-keyring.gpg
    curl -1sLf 'https://dl.cloudsmith.io/public/caddy/stable/debian.deb.txt' \
      >/etc/apt/sources.list.d/caddy-stable.list
    apt-get update -y
    DEBIAN_FRONTEND=noninteractive apt-get install -y caddy
  elif command -v dnf >/dev/null 2>&1; then
    dnf install -y 'dnf-command(copr)' || true
    dnf copr enable -y @caddy/caddy
    dnf install -y caddy
  elif command -v yum >/dev/null 2>&1; then
    yum install -y yum-plugin-copr || true
    yum copr enable -y @caddy/caddy
    yum install -y caddy
  else
    echo "Unsupported package manager for automatic Caddy install." >&2
    return 1
  fi
  command -v caddy >/dev/null 2>&1
}

setup_caddy() {
  if [[ -z "$RELAY_HOSTNAME" ]]; then
    return 0
  fi
  printf '%s\n' "$RELAY_HOSTNAME" >"$DOMAIN_FILE"
  chown "$APP":"$APP" "$DOMAIN_FILE" 2>/dev/null || true
  if command -v caddy >/dev/null 2>&1 \
    && [[ -f /etc/caddy/Caddyfile ]] \
    && grep -q "auto_https off" /etc/caddy/Caddyfile \
    && grep -q "http://:9443" /etc/caddy/Caddyfile \
    && grep -q "reverse_proxy 127.0.0.1:9090" /etc/caddy/Caddyfile \
    && systemctl is-active --quiet caddy; then
    echo "==> Caddy already configured for HTTP :9443 behind Cloudflare (skipped)"
    return 0
  fi
  echo "==> Configuring Caddy for HTTP :9443 (TLS handled by Cloudflare)"
  if ! install_caddy; then
    echo "WARNING: Caddy install failed. Install Caddy manually and proxy HTTP :9443 -> 127.0.0.1:9090." >&2
    return 0
  fi
  mkdir -p /etc/caddy
  if [[ -f /etc/caddy/Caddyfile ]]; then
    cp /etc/caddy/Caddyfile "/etc/caddy/Caddyfile.bak.$(date +%s)"
  fi
  cat >/etc/caddy/Caddyfile <<'EOF'
# resend-relay (managed by deploy.sh)
{
    auto_https off
}

http://:9443 {
    reverse_proxy 127.0.0.1:9090
}
EOF
  systemctl enable caddy >/dev/null 2>&1 || true
  systemctl reload-or-restart caddy || systemctl start caddy
  sleep 1
  if systemctl is-active --quiet caddy; then
    echo "Caddy is active on HTTP :9443. Public webhook URL: https://${RELAY_HOSTNAME}/webhooks/resend"
  else
    echo "WARNING: Caddy is not active. Check: journalctl -u caddy -n 50" >&2
  fi
}

echo "==> Installing build dependencies"
if command -v apt-get >/dev/null 2>&1; then
  apt-get update -y
  DEBIAN_FRONTEND=noninteractive apt-get install -y \
    build-essential pkg-config curl ca-certificates
elif command -v dnf >/dev/null 2>&1; then
  dnf install -y gcc gcc-c++ make pkgconf-pkg-config curl ca-certificates
elif command -v yum >/dev/null 2>&1; then
  yum install -y gcc gcc-c++ make pkgconfig curl ca-certificates
else
  echo "Unsupported distro: install a C toolchain and curl manually." >&2
  exit 1
fi

export PATH="/root/.cargo/bin:${HOME}/.cargo/bin:${PATH}"
if ! command -v cargo >/dev/null 2>&1; then
  echo "==> Installing Rust (rustup)"
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
  export PATH="/root/.cargo/bin:${HOME}/.cargo/bin:${PATH}"
fi

echo "==> Building release binary"
cd "$SCRIPT_DIR"
cargo build --release --locked

echo "==> Installing to ${INSTALL_DIR}"
install -d -m 0755 "$INSTALL_DIR"
install -m 0755 "$SCRIPT_DIR/target/release/${APP}" "$INSTALL_DIR/${APP}"

if [[ ! -f "$INSTALL_DIR/config.toml" ]]; then
  echo "==> First install: creating config.toml (dashboard bound to 127.0.0.1:9090, exposed via Caddy)"
  install -m 0644 "$SCRIPT_DIR/config.example.toml" "$INSTALL_DIR/config.toml"
else
  echo "==> Existing config.toml kept"
fi

# Older installs were created with SMTP on 1025. The default is 1035 now, so
# migrate that exact value while leaving any custom port untouched.
if grep -q '^bind = "0.0.0.0:1025"' "$INSTALL_DIR/config.toml"; then
  sed -i 's/^bind = "0.0.0.0:1025"/bind = "0.0.0.0:1035"/' "$INSTALL_DIR/config.toml"
  echo "==> Migrated SMTP bind 1025 -> 1035 in config.toml"
fi

# The dashboard default changed from port 8080 to 9090. Migrate only the
# known old default bindings; leave custom admin bindings untouched.
if grep -q '^bind = "127.0.0.1:8080"' "$INSTALL_DIR/config.toml"; then
  sed -i 's/^bind = "127.0.0.1:8080"/bind = "127.0.0.1:9090"/' "$INSTALL_DIR/config.toml"
  echo "==> Migrated dashboard bind 127.0.0.1:8080 -> 127.0.0.1:9090 in config.toml"
fi
if grep -q '^bind = "0.0.0.0:8080"' "$INSTALL_DIR/config.toml"; then
  sed -i 's/^bind = "0.0.0.0:8080"/bind = "0.0.0.0:9090"/' "$INSTALL_DIR/config.toml"
  echo "==> Migrated dashboard bind 0.0.0.0:8080 -> 0.0.0.0:9090 in config.toml"
fi

# Disable the relay-generated unsubscribe footer on existing installations;
# MailWizz already supplies its own unsubscribe link.
if grep -q '^inject_unsubscribe = true$' "$INSTALL_DIR/config.toml"; then
  sed -i 's/^inject_unsubscribe = true$/inject_unsubscribe = false/' "$INSTALL_DIR/config.toml"
  echo "==> Disabled automatic unsubscribe footer in config.toml"
fi

SMTP_BIND="$(grep -m1 '^bind = ' "$INSTALL_DIR/config.toml" | cut -d'"' -f2)"

# relay.db and relay.key are created by the app on first start and are kept.
if ! id -u "$APP" >/dev/null 2>&1; then
  useradd --system --home "$INSTALL_DIR" --shell /usr/sbin/nologin "$APP"
fi
chown -R "$APP":"$APP" "$INSTALL_DIR"

echo "==> Writing systemd unit /etc/systemd/system/${SERVICE}.service"
cat >"/etc/systemd/system/${SERVICE}.service" <<EOF
[Unit]
Description=Resend Relay (MailWizz -> Stalwart -> Resend Broadcast)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=${APP}
Group=${APP}
WorkingDirectory=${INSTALL_DIR}
ExecStart=${INSTALL_DIR}/${APP} --config ${INSTALL_DIR}/config.toml
Restart=always
RestartSec=3
Environment=RUST_LOG=info
NoNewPrivileges=true
PrivateTmp=true
ProtectSystem=full
ReadWritePaths=${INSTALL_DIR}

[Install]
WantedBy=multi-user.target
EOF

systemctl daemon-reload
systemctl enable "$SERVICE" >/dev/null
systemctl restart "$SERVICE"

sleep 2
if ! systemctl is-active --quiet "$SERVICE"; then
  echo "Service failed to start. Recent logs:" >&2
  journalctl -u "$SERVICE" --no-pager --lines=30 >&2 || true
  exit 1
fi

PORT="${SMTP_BIND##*:}"
SMTP_OK=1
if command -v ss >/dev/null 2>&1; then
  ss -ltn | grep -q ":${PORT} " || SMTP_OK=0
else
  (exec 3<>"/dev/tcp/127.0.0.1/${PORT}") 2>/dev/null || SMTP_OK=0
fi
if [[ "$SMTP_OK" -ne 1 ]]; then
  echo "SMTP did not start on port ${PORT}. Recent logs:" >&2
  journalctl -u "$SERVICE" --no-pager --lines=30 >&2 || true
  exit 1
fi

systemctl --no-pager --lines=0 status "$SERVICE" || true

setup_caddy

echo
if [[ -n "$RELAY_HOSTNAME" ]]; then
  echo "Done. Dashboard: https://${RELAY_HOSTNAME}"
  echo "Webhook URL: https://${RELAY_HOSTNAME}/webhooks/resend"
  echo "Caddy origin: HTTP :9443 (no TLS on server); Cloudflare handles public SSL."
  echo "Cloudflare: point ${RELAY_HOSTNAME} to this server and route origin to port 9443 (Origin Rule or Tunnel)."
else
  echo "Done. Dashboard: http://<server-ip>:9090"
fi
echo "SMTP bind: ${SMTP_BIND}"
echo "Login: smsohag (see setup.md)"
echo "Open port 1035 (SMTP) and 9443 (Caddy HTTP origin, allow Cloudflare) in your firewall / provider security group."
echo "Data (relay.db, relay.key, config.toml, domain) lives in ${INSTALL_DIR} and survives updates."
echo "Logs: journalctl -u ${SERVICE} -f"
