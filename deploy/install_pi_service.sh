#!/usr/bin/env bash
# Install and enable the sms-gateway systemd service on Raspberry Pi OS / Debian.
set -euo pipefail

if [[ ${EUID} -ne 0 ]]; then
  echo "Run as root: sudo bash deploy/install_pi_service.sh [install_dir]" >&2
  exit 1
fi

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
INSTALL_DIR="${1:-/home/pool/sms-gateway}"
SERVICE_USER="${SUDO_USER:-pool}"

if ! id "$SERVICE_USER" >/dev/null 2>&1; then
  echo "Service user '${SERVICE_USER}' does not exist." >&2
  exit 1
fi

echo "== Ensuring ${SERVICE_USER} is in dialout group =="
usermod -aG dialout "$SERVICE_USER"

echo "== Preparing ${INSTALL_DIR} =="
install -d -m 0755 -o "$SERVICE_USER" -g "$SERVICE_USER" "$INSTALL_DIR" "${INSTALL_DIR}/data" "${INSTALL_DIR}/logs"

if [[ -f "${SCRIPT_DIR}/../sms-gateway" ]]; then
  install -m 0755 -o "$SERVICE_USER" -g "$SERVICE_USER" "${SCRIPT_DIR}/../sms-gateway" "${INSTALL_DIR}/sms-gateway"
elif [[ -f "${SCRIPT_DIR}/../target/fast-release/sms-gateway" ]]; then
  install -m 0755 -o "$SERVICE_USER" -g "$SERVICE_USER" "${SCRIPT_DIR}/../target/fast-release/sms-gateway" "${INSTALL_DIR}/sms-gateway"
elif [[ -f "${SCRIPT_DIR}/../target/release/sms-gateway" ]]; then
  install -m 0755 -o "$SERVICE_USER" -g "$SERVICE_USER" "${SCRIPT_DIR}/../target/release/sms-gateway" "${INSTALL_DIR}/sms-gateway"
fi

if [[ ! -f "${INSTALL_DIR}/config.toml" && -f "${SCRIPT_DIR}/../config.toml.example" ]]; then
  install -m 0644 -o "$SERVICE_USER" -g "$SERVICE_USER" "${SCRIPT_DIR}/../config.toml.example" "${INSTALL_DIR}/config.toml"
  echo "Created ${INSTALL_DIR}/config.toml from config.toml.example — edit before starting."
fi

echo "== Installing /etc/systemd/system/sms-gateway.service =="
sed \
  -e "s|^User=.*|User=${SERVICE_USER}|" \
  -e "s|^Group=.*|Group=${SERVICE_USER}|" \
  -e "s|/home/pool/sms-gateway|${INSTALL_DIR}|g" \
  "${SCRIPT_DIR}/sms-gateway.service" > /etc/systemd/system/sms-gateway.service
chmod 0644 /etc/systemd/system/sms-gateway.service

if systemctl list-unit-files pcscd.service >/dev/null 2>&1; then
  echo "== Enabling pcscd.service (for eSIM lpac) =="
  systemctl enable --now pcscd.service || true
fi

systemctl daemon-reload
systemctl enable sms-gateway.service

echo ""
echo "Installed sms-gateway.service for user '${SERVICE_USER}' at ${INSTALL_DIR}."
echo "Next steps:"
echo "  1. Edit ${INSTALL_DIR}/config.toml (e.g. set linux_at_switch_uart = \"/dev/ttyAMA0\" on Pi 5 modem pools)"
echo "  2. Start the service: sudo systemctl start sms-gateway"
echo "  3. Watch logs:        journalctl -u sms-gateway -f"
