#!/usr/bin/env bash
# One-command installer for Encore (Hyprland + Omarchy session save & restore).
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/cgranier/encore/main/install.sh | bash
#   curl -fsSL https://raw.githubusercontent.com/cgranier/encore/main/install.sh | bash -s -- --no-power-hooks
set -euo pipefail

REPO="cgranier/encore"
SETUP_ARGS=()
for arg in "$@"; do
  case "$arg" in
    --no-power-hooks) SETUP_ARGS+=("--no-power-hooks") ;;
    -h|--help)
      echo "Usage: install.sh [--no-power-hooks]"
      echo "Downloads, verifies (SHA256), installs the latest Encore Arch package, and runs encore-setup."
      exit 0
      ;;
    *)
      echo "encore install: unknown option: $arg" >&2
      exit 2
      ;;
  esac
done

need_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    echo "encore install: required command not found: $1" >&2
    exit 1
  fi
}

need_cmd curl
need_cmd pacman
need_cmd sha256sum

ARCH="$(uname -m)"
if [[ "$ARCH" != "x86_64" ]]; then
  echo "encore install: prebuilt packages are published for x86_64 (detected: $ARCH)." >&2
  echo "Build from source instead:" >&2
  echo "  git clone https://github.com/${REPO}.git && cd encore/pkgbuild && makepkg -fi && encore-setup" >&2
  exit 1
fi

echo "==> Checking latest Encore release on GitHub (${REPO})..."
API_JSON="$(curl -fsSL -H 'Accept: application/vnd.github+json' -H 'User-Agent: encore-installer' \
  "https://api.github.com/repos/${REPO}/releases/latest")"

TAG="$(printf '%s' "$API_JSON" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n1)"
PKG_URL="$(printf '%s' "$API_JSON" | grep -oE '"browser_download_url"[[:space:]]*:[[:space:]]*"[^"]*x86_64\.pkg\.tar\.zst"' | sed 's/.*"\(https:[^"]*\)".*/\1/' | head -n1)"
SUM_URL="$(printf '%s' "$API_JSON" | grep -oE '"browser_download_url"[[:space:]]*:[[:space:]]*"[^"]*SHA256SUMS"' | sed 's/.*"\(https:[^"]*\)".*/\1/' | head -n1)"

if [[ -z "$TAG" || -z "$PKG_URL" ]]; then
  echo "encore install: could not find a release package asset for ${ARCH}." >&2
  exit 1
fi

TMP_DIR="$(mktemp -d -t encore-install.XXXXXX)"
trap 'rm -rf "$TMP_DIR"' EXIT

PKG_FILE="$(basename "$PKG_URL")"
echo "==> Downloading ${PKG_FILE} (${TAG})..."
curl -fL --progress-bar "$PKG_URL" -o "${TMP_DIR}/${PKG_FILE}"

if [[ -n "$SUM_URL" ]]; then
  echo "==> Verifying SHA256 checksum..."
  curl -fsSL "$SUM_URL" -o "${TMP_DIR}/SHA256SUMS"
  (cd "$TMP_DIR" && sha256sum -c SHA256SUMS)
else
  echo "==> Warning: SHA256SUMS not attached to ${TAG}; skipping checksum check."
fi

echo "==> Installing ${PKG_FILE} via pacman..."
if [[ $EUID -eq 0 ]]; then
  pacman -U --noconfirm "${TMP_DIR}/${PKG_FILE}"
elif command -v sudo >/dev/null 2>&1; then
  sudo pacman -U --noconfirm "${TMP_DIR}/${PKG_FILE}"
elif command -v pkexec >/dev/null 2>&1; then
  if command -v omarchy-shell >/dev/null 2>&1; then
    omarchy-shell -q omarchy.polkit expect "Install Encore ${TAG}" >/dev/null 2>&1 || true
  fi
  pkexec pacman -U --noconfirm "${TMP_DIR}/${PKG_FILE}"
else
  echo "encore install: need root, sudo, or pkexec to install ${PKG_FILE}" >&2
  exit 1
fi

if [[ $EUID -eq 0 ]]; then
  echo "==> Installed package as root. Run 'encore-setup' as your desktop user to finish setup."
else
  echo "==> Configuring Encore for your desktop..."
  encore-setup "${SETUP_ARGS[@]}"
fi
