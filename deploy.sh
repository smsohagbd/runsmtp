#!/usr/bin/env bash
# One-command install/update for Linux VPS (Ubuntu/Debian/RHEL/Alma/Rocky).
# Usage: sudo bash deploy.sh
# Re-running updates the binary and restarts the service; relay.db, relay.key and
# config.toml in /opt/resend-relay are never deleted or overwritten.

set -euo pipefail

APP="resend-relay"
SERVICE="resend-relay"
INSTALL_DIR="/opt/resend-relay"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

if [[ ${EUID} -ne 0 ]]; then
  echo "Please run as root: sudo bash deploy.sh" >&2
  exit 1
fi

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
  echo "==> First install: creating config.toml (dashboard bound to 0.0.0.0:8080)"
  install -m 0644 "$SCRIPT_DIR/config.example.toml" "$INSTALL_DIR/config.toml"
  sed -i 's/^bind = "127.0.0.1:8080"/bind = "0.0.0.0:8080"/' "$INSTALL_DIR/config.toml"
else
  echo "==> Existing config.toml kept"
fi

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

sleep 1
systemctl --no-pager --lines=0 status "$SERVICE" || true

echo
echo "Done. Dashboard: http://<server-ip>:8080"
echo "SMTP: <server-ip>:1025"
echo "Login: smsohag (see setup.md)"
echo "Open ports 1025 and 8080 in your firewall / provider security group."
echo "Data (relay.db, relay.key, config.toml) lives in ${INSTALL_DIR} and survives updates."
echo "Logs: journalctl -u ${SERVICE} -f"
