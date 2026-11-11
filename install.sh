#!/usr/bin/env bash
#
# Download and install the latest Pulse release.
#
# Usage:
#   ./install.sh
#   PULSE_VERSION=0.2.0 ./install.sh

set -euo pipefail

REPOSITORY="DEMON-dev911/Pulse-CLI-Source"
BIN_NAME="pulse"
INSTALL_DIR="${HOME}/.local/bin"
VERSION="${PULSE_VERSION:-latest}"

if [ -t 1 ] && [ -z "${NO_COLOR:-}" ]; then
  C_RESET=$'\033[0m'
  C_RED=$'\033[1;31m'
  C_GREEN=$'\033[1;32m'
  C_CYAN=$'\033[1;36m'
else
  C_RESET=''
  C_RED=''
  C_GREEN=''
  C_CYAN=''
fi

info() { printf '%s▸%s %s\n' "$C_CYAN" "$C_RESET" "$*"; }
ok()   { printf '%s✓%s %s\n' "$C_GREEN" "$C_RESET" "$*"; }
die()  { printf '%s✗%s %s\n' "$C_RED" "$C_RESET" "$*" >&2; exit 1; }

if [ "$#" -gt 0 ]; then
  case "$1" in
    --version)
      [ "$#" -eq 2 ] || die "usage: $0 [--version <version>]"
      VERSION="$2"
      ;;
    -h|--help)
      printf 'Usage: %s [--version <version>]\n' "$0"
      exit 0
      ;;
    *) die "unknown option: $1 (try --help)" ;;
  esac
fi

OS="$(uname -s)"
ARCH="$(uname -m)"
case "$OS" in
  Linux)
    [ "$ARCH" = "x86_64" ] || die "Linux release supports x86_64 only (found $ARCH)"
    ARCHIVE="pulse-linux-x86_64.tar.gz"
    ;;
  Darwin)
    case "$ARCH" in
      arm64|aarch64) ARCHIVE="pulse-macos-arm64.tar.gz" ;;
      *) die "macOS release supports Apple Silicon (arm64) only (found $ARCH)" ;;
    esac
    ;;
  *) die "unsupported operating system: $OS" ;;
esac

command -v curl >/dev/null 2>&1 || die "curl is required to download Pulse"
command -v tar >/dev/null 2>&1 || die "tar is required to unpack Pulse"

if [ "$VERSION" = "latest" ]; then
  DOWNLOAD_URL="https://github.com/$REPOSITORY/releases/latest/download/$ARCHIVE"
else
  VERSION="${VERSION#v}"
  DOWNLOAD_URL="https://github.com/$REPOSITORY/releases/download/v$VERSION/$ARCHIVE"
fi

mkdir -p "$INSTALL_DIR" || die "cannot create $INSTALL_DIR"
info "Installing Pulse for $OS/$ARCH to $INSTALL_DIR"

if ! curl --fail --location --silent --show-error --retry 3 "$DOWNLOAD_URL" |
  tar -xz -C "$INSTALL_DIR" "$BIN_NAME"; then
  die "download or extraction failed: $DOWNLOAD_URL"
fi

[ -f "$INSTALL_DIR/$BIN_NAME" ] || die "release archive did not contain $BIN_NAME"
chmod +x "$INSTALL_DIR/$BIN_NAME" || die "could not mark $BIN_NAME executable"
ok "installed $INSTALL_DIR/$BIN_NAME"

case ":${PATH:-}:" in
  *":$INSTALL_DIR:"*)
    ;;
  *)
    printf 'Notice: %s is not in your PATH. Add it with:\n  export PATH="$HOME/.local/bin:$PATH"\n' \
      "$INSTALL_DIR"
    ;;
esac
