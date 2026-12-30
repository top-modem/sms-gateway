#!/usr/bin/env bash
# Build sms-gateway natively on Linux ARM64 (Raspberry Pi 5) or Linux x86_64.
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
FRONTEND="${ROOT}/frontend"
PROFILE="fast-release"
NO_TAR=0
PUBLISH=0
DRY_RUN=0
SKIP_FRONTEND=0
REQUIRE_DB_KEY=0

usage() {
  cat <<'EOF'
Usage: scripts/build_linux_arm64.sh [options]

  --full            Use full Cargo release profile (LTO) instead of fast-release
  --no-tar          Skip creating the release .tar.gz archive
  --skip-frontend   Reuse existing frontend/dist without rebuilding it
  --publish         Sign and publish the binary via scripts/publish_linux_update.sh
  --require-db-key  Fail if SMS_GATEWAY_DB_KEY is not configured
  --dry-run         Print resolved build settings and exit
  -h, --help        Show this help
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --full) PROFILE="release"; shift ;;
    --no-tar) NO_TAR=1; shift ;;
    --skip-frontend) SKIP_FRONTEND=1; shift ;;
    --publish) PUBLISH=1; shift ;;
    --require-db-key) REQUIRE_DB_KEY=1; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

ARCH="$(uname -m)"
case "$ARCH" in
  aarch64|arm64) TARGET_TRIPLE="aarch64-unknown-linux-gnu"; ARCH_SLUG="aarch64" ;;
  x86_64|amd64)  TARGET_TRIPLE="x86_64-unknown-linux-gnu";  ARCH_SLUG="x86_64" ;;
  *) echo "Unsupported Linux architecture: $ARCH" >&2; exit 1 ;;
esac

if [[ -z "${SMS_GATEWAY_UPDATE_PUBLIC_KEY:-}" && -f "${ROOT}/assets/update-public-key.hex" ]]; then
  SMS_GATEWAY_UPDATE_PUBLIC_KEY="$(tr -d '\r\n ' < "${ROOT}/assets/update-public-key.hex")"
  export SMS_GATEWAY_UPDATE_PUBLIC_KEY
fi

if [[ -z "${SMS_GATEWAY_DB_KEY:-}" && -f "${HOME}/.sms-gateway/signing/db-key.txt" ]]; then
  SMS_GATEWAY_DB_KEY="$(tr -d '\r\n' < "${HOME}/.sms-gateway/signing/db-key.txt")"
  export SMS_GATEWAY_DB_KEY
fi

if [[ -z "${SMS_GATEWAY_DB_KEY:-}" ]]; then
  if [[ $REQUIRE_DB_KEY -eq 1 ]]; then
    echo "Missing SMS_GATEWAY_DB_KEY (put it in ${HOME}/.sms-gateway/signing/db-key.txt or export it)." >&2
    exit 1
  fi
  echo "WARNING: SMS_GATEWAY_DB_KEY is not set; building with unencrypted SQLite database."
fi

if [[ -z "${SMS_GATEWAY_UPDATE_VERSION:-}" ]]; then
  BASE_VER="$(sed -nE 's/^version[[:space:]]*=[[:space:]]*"([0-9]+\.[0-9]+)\.[0-9]+".*/\1/p' "${ROOT}/Cargo.toml" | head -n1)"
  if [[ -z "$BASE_VER" ]]; then
    echo "Failed to read package version from Cargo.toml" >&2
    exit 1
  fi
  NOW_MS="$(date +%s%3N)"
  export SMS_GATEWAY_UPDATE_VERSION="${BASE_VER}.${NOW_MS}"
fi

STAGE_DIR="${ROOT}/release/sms-gateway-linux-${ARCH_SLUG}"
TAR_PATH="${ROOT}/release/sms-gateway-linux-${ARCH_SLUG}.tar.gz"
BIN_PATH="${ROOT}/target/${PROFILE}/sms-gateway"
JOBS="${CARGO_BUILD_JOBS:-$(nproc)}"

if [[ $DRY_RUN -eq 1 ]]; then
  echo "[DRY RUN]"
  echo "ROOT=${ROOT}"
  echo "TARGET_TRIPLE=${TARGET_TRIPLE}"
  echo "PROFILE=${PROFILE}"
  echo "CARGO_BUILD_JOBS=${JOBS}"
  echo "SMS_GATEWAY_UPDATE_VERSION=${SMS_GATEWAY_UPDATE_VERSION}"
  echo "HAS_UPDATE_PUBLIC_KEY=$([[ -n "${SMS_GATEWAY_UPDATE_PUBLIC_KEY:-}" ]] && echo yes || echo no)"
  echo "HAS_DB_KEY=$([[ -n "${SMS_GATEWAY_DB_KEY:-}" ]] && echo yes || echo no)"
  echo "STAGE_DIR=${STAGE_DIR}"
  echo "TAR_PATH=${TAR_PATH}"
  exit 0
fi

cd "$ROOT"

if [[ $SKIP_FRONTEND -eq 0 ]]; then
  echo "[1/3] Building frontend..."
  cd "$FRONTEND"
  export NODE_OPTIONS="${NODE_OPTIONS:+${NODE_OPTIONS} }--no-network-family-autoselection --dns-result-order=ipv4first"
  if command -v pnpm >/dev/null 2>&1; then
    pnpm install --frozen-lockfile || pnpm install
    pnpm run build
  elif command -v npm >/dev/null 2>&1; then
    if [[ ! -d node_modules ]]; then
      npm install --no-audit --no-fund --no-package-lock
    fi
    npm run build
  else
    echo "Neither pnpm nor npm found in PATH." >&2
    exit 1
  fi
  cd "$ROOT"
else
  echo "[1/3] Skipping frontend build (--skip-frontend)"
fi

echo "[2/3] Building Rust backend (profile=${PROFILE}, jobs=${JOBS}, version=${SMS_GATEWAY_UPDATE_VERSION})..."
export CARGO_BUILD_JOBS="${JOBS}"
cargo build --profile "${PROFILE}"

if [[ ! -x "$BIN_PATH" ]]; then
  echo "Expected binary not found: ${BIN_PATH}" >&2
  exit 1
fi

echo "[3/3] Staging portable bundle at ${STAGE_DIR}..."
rm -rf "$STAGE_DIR"
mkdir -p "${STAGE_DIR}/deploy"
install -m 0755 "$BIN_PATH" "${STAGE_DIR}/sms-gateway"
cp "${ROOT}/config.toml.example" "${STAGE_DIR}/config.toml.example"
if [[ -f "${ROOT}/deploy/sms-gateway.service" ]]; then
  cp "${ROOT}/deploy/sms-gateway.service" "${STAGE_DIR}/deploy/"
fi
if [[ -f "${ROOT}/deploy/install_pi_service.sh" ]]; then
  install -m 0755 "${ROOT}/deploy/install_pi_service.sh" "${STAGE_DIR}/deploy/"
fi
if [[ -d "${ROOT}/sound" ]]; then
  cp -r "${ROOT}/sound" "${STAGE_DIR}/sound"
fi

if [[ $NO_TAR -eq 0 ]]; then
  tar -czf "$TAR_PATH" -C "${ROOT}/release" "$(basename "$STAGE_DIR")"
  echo "Archive created: ${TAR_PATH}"
fi

echo "Build complete: ${STAGE_DIR}/sms-gateway (update version ${SMS_GATEWAY_UPDATE_VERSION})"

if [[ $PUBLISH -eq 1 ]]; then
  bash "${ROOT}/scripts/publish_linux_update.sh" \
    --executable "${STAGE_DIR}/sms-gateway" \
    --version "${SMS_GATEWAY_UPDATE_VERSION}" \
    --arch "${ARCH_SLUG}"
fi
