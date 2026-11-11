#!/usr/bin/env bash
#
# Pulse — uninstaller
#
# Removes the `pulse` binary from the install directories and cleans up the
# rc-file snippet written by install.sh. Optionally purges user configuration.
#
# Usage:
#   ./uninstall.sh                 # remove the binary + PATH snippet
#   ./uninstall.sh --purge         # also delete ~/.config/pulse (keys + history)
#   ./uninstall.sh --keep-config   # keep config even if --purge is implied
#   ./uninstall.sh --dry-run       # show what would happen, change nothing
#
set -euo pipefail

# ---------------------------------------------------------------------------
# Output helpers
# ---------------------------------------------------------------------------
if [ -t 1 ] && [ -z "${NO_COLOR:-}" ]; then
  C_RESET=$'\033[0m'; C_BOLD=$'\033[1m'; C_DIM=$'\033[2m'
  C_RED=$'\033[1;31m'; C_GREEN=$'\033[1;32m'; C_YELLOW=$'\033[1;33m'; C_CYAN=$'\033[1;36m'
else
  C_RESET=''; C_BOLD=''; C_DIM=''; C_RED=''; C_GREEN=''; C_YELLOW=''; C_CYAN=''
fi

info() { printf '%s▸%s %s\n' "$C_CYAN"   "$C_RESET" "$*"; }
ok()   { printf '%s✓%s %s\n' "$C_GREEN"  "$C_RESET" "$*"; }
warn() { printf '%s!%s %s\n' "$C_YELLOW" "$C_RESET" "$*" >&2; }
step() { printf '\n%s%s%s\n' "$C_BOLD" "$*" "$C_RESET"; }

BIN_NAME="pulse"

PURGE=0
DRY_RUN=0

while [ $# -gt 0 ]; do
  case "$1" in
    --purge)       PURGE=1 ;;
    --keep-config) PURGE=0 ;;
    --dry-run)     DRY_RUN=1 ;;
    -h|--help)     sed -n '2,16p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) printf 'unknown option: %s\n' "$1" >&2; exit 1 ;;
  esac
  shift
done

run() {
  if [ "$DRY_RUN" -eq 1 ]; then
    printf '  %s[dry-run]%s %s\n' "$C_DIM" "$C_RESET" "$*"
  else
    "$@"
  fi
}

# ---------------------------------------------------------------------------
# 1. Locate and remove every `pulse` binary we can find
# ---------------------------------------------------------------------------
step "1/3  Removing the binary"

CANDIDATES="
$HOME/.local/bin/$BIN_NAME
/usr/local/bin/$BIN_NAME
$HOME/.cargo/bin/$BIN_NAME
"

FOUND=0
while IFS= read -r candidate; do
  [ -n "$candidate" ] || continue
  [ -e "$candidate" ] || continue
  FOUND=1
  info "found $candidate"
  if [ -w "$candidate" ] || [ -w "$(dirname -- "$candidate")" ]; then
    run rm -f -- "$candidate"
    ok "removed $candidate"
  elif command -v sudo >/dev/null 2>&1; then
    warn "$candidate needs elevated privileges"
    run sudo rm -f -- "$candidate"
    ok "removed $candidate (via sudo)"
  else
    warn "cannot remove $candidate — remove it manually"
  fi
done <<EOF
$CANDIDATES
EOF

[ "$FOUND" -eq 1 ] || warn "no installed pulse binary was found in the standard locations"

# ---------------------------------------------------------------------------
# 2. Clean the PATH snippet from shell rc files
# ---------------------------------------------------------------------------
step "2/3  Cleaning shell rc files"

RC_FILES="
${ZDOTDIR:-$HOME}/.zshrc
$HOME/.bashrc
$HOME/.bash_profile
$HOME/.profile
${XDG_CONFIG_HOME:-$HOME/.config}/fish/config.fish
"

MARKER="# >>> pulse installer >>>"
END_MARKER="# <<< pulse installer <<<"

while IFS= read -r rc; do
  [ -n "$rc" ] || continue
  [ -f "$rc" ] || continue
  grep -qF "$MARKER" "$rc" 2>/dev/null || continue

  info "patching $rc"
  if [ "$DRY_RUN" -eq 1 ]; then
    printf '  %s[dry-run]%s would strip the pulse PATH block from %s\n' "$C_DIM" "$C_RESET" "$rc"
  else
    # Delete the block between (and including) the two markers, plus one
    # leading blank line. A temp file keeps the original safe on error.
    tmp="$(mktemp)"
    awk -v start="$MARKER" -v end="$END_MARKER" '
      index($0, start) { skip = 1; next }
      index($0, end)   { skip = 0; next }
      skip != 1        { print }
    ' "$rc" > "$tmp" && mv -- "$tmp" "$rc"
    ok "cleaned $rc"
  fi
done <<EOF
$RC_FILES
EOF

# ---------------------------------------------------------------------------
# 3. Optionally purge user configuration
# ---------------------------------------------------------------------------
step "3/3  Configuration"

CFG_DIRS="
$HOME/.config/pulse
$HOME/.pulse
"

if [ "$PURGE" -eq 1 ]; then
  while IFS= read -r dir; do
    [ -n "$dir" ] || continue
    [ -d "$dir" ] || continue
    warn "purging $dir (API keys, history, rules)"
    run rm -rf -- "$dir"
    ok "removed $dir"
  done <<EOF
$CFG_DIRS
EOF
else
  for dir in $CFG_DIRS; do
    [ -d "$dir" ] && info "kept $dir  (re-run with --purge to delete it)"
  done
fi

# ---------------------------------------------------------------------------
# Done
# ---------------------------------------------------------------------------
step "Done"
if [ "$DRY_RUN" -eq 1 ]; then
  printf '  %sNothing was changed (dry run).%s\n\n' "$C_DIM" "$C_RESET"
else
  printf '  Open a new terminal (or re-source your rc file) to finish cleanup.\n\n'
fi
