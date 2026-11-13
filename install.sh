#!/usr/bin/env bash
#
# Download and install the latest Linux x86_64 Pulse release.

set -euo pipefail

DOWNLOAD_URL="https://github.com/DEMON-dev911/Pulse-CLI/releases/latest/download/pulse-linux-x86_64.tar.gz"
INSTALL_DIR="${HOME}/.local/bin"
INSTALL_PATH="${INSTALL_DIR}/pulse"

die() { printf 'Error: %s\n' "$*" >&2; exit 1; }

[ "$(uname -s)" = "Linux" ] || die "this release supports Linux only"
[ "$(uname -m)" = "x86_64" ] || die "this release supports x86_64 only"
command -v curl >/dev/null 2>&1 || die "curl is required to download Pulse"
command -v tar >/dev/null 2>&1 || die "tar is required to unpack Pulse"
command -v install >/dev/null 2>&1 || die "install is required to install Pulse"

TMP_DIR="$(mktemp -d)" || die "could not create a temporary directory"
trap 'rm -rf -- "$TMP_DIR"' EXIT

printf 'Downloading Pulse from the latest GitHub release...\n'
curl --fail --location --silent --show-error --retry 3 \
  "$DOWNLOAD_URL" --output "$TMP_DIR/pulse-linux-x86_64.tar.gz" ||
  die "download failed: $DOWNLOAD_URL"

tar -xzf "$TMP_DIR/pulse-linux-x86_64.tar.gz" -C "$TMP_DIR" pulse ||
  die "could not extract pulse from the release archive"
[ -f "$TMP_DIR/pulse" ] || die "release archive did not contain pulse"

mkdir -p "$INSTALL_DIR" || die "cannot create $INSTALL_DIR"
install -m 755 "$TMP_DIR/pulse" "$INSTALL_PATH" ||
  die "could not install Pulse to $INSTALL_PATH"
printf 'Installed Pulse to %s\n' "$INSTALL_PATH"

case ":${PATH:-}:" in
  *":$INSTALL_DIR:"*) ;;
  *)
    printf 'Notice: %s is not in your PATH. Add it with:\n  export PATH="$HOME/.local/bin:$PATH"\n' \
      "$INSTALL_DIR"
    ;;
esac
