#!/usr/bin/env bash
#
# Remove Pulse installed at ~/.local/bin/pulse.

set -euo pipefail

DRY_RUN=0

while [ "$#" -gt 0 ]; do
  case "$1" in
    --dry-run) DRY_RUN=1 ;;
    -h|--help)
      printf 'Usage: %s [--dry-run]\n' "$0"
      exit 0
      ;;
    *) printf 'unknown option: %s\n' "$1" >&2; exit 1 ;;
  esac
  shift
done

INSTALL_PATH="${HOME}/.local/bin/pulse"

if [ ! -e "$INSTALL_PATH" ] && [ ! -L "$INSTALL_PATH" ]; then
  printf 'Pulse is not installed at %s\n' "$INSTALL_PATH"
  exit 0
fi

if [ "$DRY_RUN" -eq 1 ]; then
  printf 'Would remove %s\n' "$INSTALL_PATH"
else
  rm -f -- "$INSTALL_PATH"
  printf 'Removed %s\n' "$INSTALL_PATH"
fi
