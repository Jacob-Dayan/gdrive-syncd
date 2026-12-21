#!/usr/bin/env sh
set -eu

# Per-user config/data cleaner for gdrive-syncd (Linux, POSIX sh).
# Never deletes your synced folder (e.g. ~/GoogleDrive).

PROG=$(basename -- "$0")
DEFAULT_CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/gdrive-syncd"
DEFAULT_DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/gdrive-syncd"

CONFIG_DIR="$DEFAULT_CONFIG_DIR"
DATA_DIR="$DEFAULT_DATA_DIR"
CONFIG_ONLY=0
DATA_ONLY=0
FORCE=0
DRY_RUN=0
ASSUME_YES=0

usage() {
    cat <<EOF
Usage: $PROG [OPTIONS]

Remove gdrive-syncd configuration and/or state data for the current user.
Your local synced folder (e.g. ~/GoogleDrive) is NEVER deleted.

Options:
  --config-dir <PATH>   Config directory to remove (default: $DEFAULT_CONFIG_DIR)
  --data-dir <PATH>     Data directory to remove (default: $DEFAULT_DATA_DIR)
  --config-only         Remove only config directory
  --data-only           Remove only data directory (state.db, token_cache.json)
  --force               Proceed even if gdrive-syncd.service appears active
  --dry-run             Show what would be removed without deleting anything
  -y, --yes             Skip interactive confirmation prompt
  -h, --help            Show this help message and exit
EOF
}

die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

expand_tilde() {
    case "$1" in
        "~") printf '%s\n' "$HOME" ;;
        "~/"*) printf '%s/%s\n' "$HOME" "${1#\~/}" ;;
        *) printf '%s\n' "$1" ;;
    esac
}

assert_safe_target() {
    target="${1%/}"
    home_clean="${HOME%/}"
    if [ -z "$target" ] || [ "$target" = "/" ] || [ "$target" = "$home_clean" ]; then
        die "refusing to remove unsafe target path: '$1'"
    fi
}

while [ $# -gt 0 ]; do
    case "$1" in
        --config-dir)
            [ $# -ge 2 ] || die "--config-dir requires a path argument"
            CONFIG_DIR="$2"
            shift 2
            ;;
        --config-dir=*)
            CONFIG_DIR="${1#*=}"
            shift
            ;;
        --data-dir)
            [ $# -ge 2 ] || die "--data-dir requires a path argument"
            DATA_DIR="$2"
            shift 2
            ;;
        --data-dir=*)
            DATA_DIR="${1#*=}"
            shift
            ;;
        --config-only)
            CONFIG_ONLY=1
            shift
            ;;
        --data-only)
            DATA_ONLY=1
            shift
            ;;
        --force)
            FORCE=1
            shift
            ;;
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        -y|--yes)
            ASSUME_YES=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            die "unknown option: $1 (run with --help for usage)"
            ;;
    esac
done

[ "$(uname -s)" = "Linux" ] || die "gdrive-syncd is supported on Linux only (detected: $(uname -s))"
if [ "$CONFIG_ONLY" -eq 1 ] && [ "$DATA_ONLY" -eq 1 ]; then
    die "--config-only and --data-only cannot be used together"
fi

CONFIG_DIR=$(expand_tilde "$CONFIG_DIR")
DATA_DIR=$(expand_tilde "$DATA_DIR")

if [ "$FORCE" -eq 0 ] && [ "$DRY_RUN" -eq 0 ] && command -v systemctl >/dev/null 2>&1; then
    if systemctl --user is-active --quiet gdrive-syncd.service >/dev/null 2>&1; then
        die "gdrive-syncd.service is currently active (stop it first with 'systemctl --user stop gdrive-syncd.service', or pass --force)"
    fi
fi

TARGETS_FILE=$(mktemp)
trap 'rm -f "$TARGETS_FILE"' EXIT INT TERM

if [ "$DATA_ONLY" -eq 0 ] && [ -e "$CONFIG_DIR" ]; then
    assert_safe_target "$CONFIG_DIR"
    printf '%s\n' "$CONFIG_DIR" >> "$TARGETS_FILE"
fi
if [ "$CONFIG_ONLY" -eq 0 ] && [ -e "$DATA_DIR" ]; then
    assert_safe_target "$DATA_DIR"
    printf '%s\n' "$DATA_DIR" >> "$TARGETS_FILE"
fi

if [ ! -s "$TARGETS_FILE" ]; then
    printf 'Nothing to clean (no matching gdrive-syncd config/data directories found).\n'
    exit 0
fi

printf 'The following gdrive-syncd directories will be permanently removed:\n'
while IFS= read -r target; do
    printf '  %s\n' "$target"
done < "$TARGETS_FILE"
printf '\nYour synced folder (e.g. ~/GoogleDrive) will NOT be touched.\n'

if [ "$DRY_RUN" -eq 1 ]; then
    printf '\nDry run complete; no files were deleted.\n'
    exit 0
fi

if [ "$ASSUME_YES" -eq 0 ]; then
    if [ ! -t 0 ]; then
        die "non-interactive stdin detected; re-run with --yes to confirm deletion"
    fi
    printf '\nProceed? [y/N] '
    IFS= read -r answer || answer=""
    case "$answer" in
        y|Y|yes|YES) ;;
        *)
            printf 'Aborted.\n'
            exit 0
            ;;
    esac
fi

while IFS= read -r target; do
    rm -rf -- "$target"
    printf 'Removed %s\n' "$target"
done < "$TARGETS_FILE"

printf '\nCleaned gdrive-syncd config/data successfully.\n'
