#!/usr/bin/env bash
# Sign and publish a Linux (aarch64 or x86_64) sms-gateway binary as a GitHub Release asset
# compatible with the Ed25519 auto-update verifier in src/update.rs.
set -euo pipefail

REPO="top-modem/sms-gateway"
EXECUTABLE=""
VERSION=""
ARCH_SLUG="aarch64"
VALIDATE_ONLY=0
ATTACH_EXISTING=0

usage() {
  cat <<'EOF'
Usage: scripts/publish_linux_update.sh --executable PATH --version X.Y.Z [options]

  --executable PATH   Path to compiled Linux sms-gateway binary
  --version X.Y.Z     Semver version matching portable-vX.Y.Z
  --arch aarch64|x86_64  Target architecture (default: aarch64)
  --attach-existing   Upload assets to an existing portable-vX.Y.Z release instead of creating one
  --validate-only     Verify signing key & generate/verify signature without publishing
  -h, --help          Show this help

Environment:
  SMS_GATEWAY_UPDATE_SIGNING_KEY  Path to Ed25519 PEM private key (default: ~/.sms-gateway/signing/update-signing-key.pem)
  SMS_GATEWAY_UPDATE_PUBLIC_KEY   64-char hex Ed25519 public key (falls back to assets/update-public-key.hex)
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --executable) EXECUTABLE="$2"; shift 2 ;;
    --version) VERSION="$2"; shift 2 ;;
    --arch) ARCH_SLUG="$2"; shift 2 ;;
    --attach-existing) ATTACH_EXISTING=1; shift ;;
    --validate-only) VALIDATE_ONLY=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"

if [[ -z "$EXECUTABLE" || ! -f "$EXECUTABLE" ]]; then
  echo "Executable not found: ${EXECUTABLE}" >&2
  exit 1
fi
if [[ ! "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "Invalid version (expected X.Y.Z): ${VERSION}" >&2
  exit 1
fi

case "$ARCH_SLUG" in
  aarch64|arm64)
    ASSET_NAME="sms-gateway-aarch64-unknown-linux-gnu"
    MANIFEST_NAME="sms-gateway-linux-aarch64-update.json"
    SIGNATURE_NAME="sms-gateway-linux-aarch64-update.sig"
    ;;
  x86_64|amd64)
    ASSET_NAME="sms-gateway-x86_64-unknown-linux-gnu"
    MANIFEST_NAME="sms-gateway-linux-x86_64-update.json"
    SIGNATURE_NAME="sms-gateway-linux-x86_64-update.sig"
    ;;
  *)
    echo "Unsupported --arch: ${ARCH_SLUG} (expected aarch64 or x86_64)" >&2
    exit 1
    ;;
esac

KEY_PATH="${SMS_GATEWAY_UPDATE_SIGNING_KEY:-${HOME}/.sms-gateway/signing/update-signing-key.pem}"
if [[ ! -f "$KEY_PATH" ]]; then
  echo "Signing key not found: ${KEY_PATH} (set SMS_GATEWAY_UPDATE_SIGNING_KEY)" >&2
  exit 1
fi

PUB_KEY="${SMS_GATEWAY_UPDATE_PUBLIC_KEY:-}"
if [[ -z "$PUB_KEY" && -f "${ROOT}/assets/update-public-key.hex" ]]; then
  PUB_KEY="$(tr -d '\r\n ' < "${ROOT}/assets/update-public-key.hex")"
fi
if [[ ! "$PUB_KEY" =~ ^[0-9a-fA-F]{64}$ ]]; then
  echo "Update public key is missing or invalid (expected 64 hex chars)." >&2
  exit 1
fi

SIZE="$(stat -c%s "$EXECUTABLE")"
MAX_BYTES=$((256 * 1024 * 1024))
if (( SIZE <= 0 || SIZE > MAX_BYTES )); then
  echo "Executable size (${SIZE}) is outside allowed bounds." >&2
  exit 1
fi

WORKDIR="$(mktemp -d)"
trap 'rm -rf "$WORKDIR"' EXIT

PUBLIC_DER="${WORKDIR}/public.der"
openssl pkey -in "$KEY_PATH" -pubout -outform DER -out "$PUBLIC_DER"

DER_HEX="$(od -An -tx1 -v "$PUBLIC_DER" | tr -d ' \n')"
if [[ "${#DER_HEX}" -ne 88 || "${DER_HEX:0:24}" != "302a300506032b6570032100" ]]; then
  echo "Signing key is not an Ed25519 key." >&2
  exit 1
fi
ACTUAL_PUB="${DER_HEX:24:64}"
if [[ "${ACTUAL_PUB,,}" != "${PUB_KEY,,}" ]]; then
  echo "Signing key does not match embedded SMS_GATEWAY_UPDATE_PUBLIC_KEY." >&2
  exit 1
fi

SHA256="$(sha256sum "$EXECUTABLE" | awk '{print tolower($1)}')"
MANIFEST_PATH="${WORKDIR}/${MANIFEST_NAME}"
SIGNATURE_PATH="${WORKDIR}/${SIGNATURE_NAME}"
ASSET_COPY="${WORKDIR}/${ASSET_NAME}"

printf '{"version":"%s","asset":"%s","size":%s,"sha256":"%s"}' \
  "$VERSION" "$ASSET_NAME" "$SIZE" "$SHA256" > "$MANIFEST_PATH"

openssl pkeyutl -sign -rawin -inkey "$KEY_PATH" -in "$MANIFEST_PATH" -out "$SIGNATURE_PATH"
SIG_SIZE="$(stat -c%s "$SIGNATURE_PATH")"
if [[ "$SIG_SIZE" -ne 64 ]]; then
  echo "Expected 64-byte Ed25519 signature, got ${SIG_SIZE}." >&2
  exit 1
fi

openssl pkeyutl -verify -rawin -pubin -keyform DER -inkey "$PUBLIC_DER" \
  -in "$MANIFEST_PATH" -sigfile "$SIGNATURE_PATH" >/dev/null

if [[ $VALIDATE_ONLY -eq 1 ]]; then
  echo "Update signing validation succeeded (${MANIFEST_NAME}, ${SIZE} bytes, sha256=${SHA256}); nothing published."
  exit 0
fi

if ! command -v gh >/dev/null 2>&1; then
  echo "GitHub CLI (gh) is required to publish releases." >&2
  exit 1
fi

cp "$EXECUTABLE" "$ASSET_COPY"
TAG="portable-v${VERSION}"

if [[ $ATTACH_EXISTING -eq 1 ]]; then
  gh release upload "$TAG" "$ASSET_COPY" "$MANIFEST_PATH" "$SIGNATURE_PATH" \
    --repo "$REPO" --clobber
  echo "Attached signed Linux (${ARCH_SLUG}) update assets to existing release ${TAG} on ${REPO}."
else
  gh release create "$TAG" "$ASSET_COPY" "$MANIFEST_PATH" "$SIGNATURE_PATH" \
    --repo "$REPO" \
    --title "Portable ${VERSION}" \
    --notes "Signed portable release ${VERSION} (${ASSET_NAME})."
  echo "Published signed Linux (${ARCH_SLUG}) update ${TAG} to ${REPO}."
fi
