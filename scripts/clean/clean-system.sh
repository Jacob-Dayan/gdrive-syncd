#!/usr/bin/env sh
set -eu

# System-wide (multi-user) config/data cleaner for gdrive-syncd (Linux, POSIX sh).
# Never deletes any user's synced folder (e.g. ~/GoogleDrive).

PROG=$(basename -- "$0")
TARGET_USER=""
ALL_USERS=0
CONFIG_ONLY=0
DATA_ONLY=0
DRY_RUN=0
ASSUME_YES=0

usage() {
    cat <<EOF
Usage: $PROG (--user <USER> | --all-users) [OPTIONS]

Remove per-user gdrive-syncd configuration (~/.config/gdrive-syncd) and/or state
data (~/.local/share/gdrive-syncd) for specified or all regular users on this
machine. Synced folders (e.g. ~/GoogleDrive) are NEVER deleted.

Options:
  --user <USER>     Target a single user's config/data directories
  --all-users       Target all regular human users (UID 1000..65533)
  --config-only     Remove only config directories
  --data-only       Remove only data directories (state.db, token_cache.json)
  --dry-run         Show what would be removed without deleting anything
  -y, --yes         Skip interactive confirmation prompt
  -h, --help        Show this help message and exit
EOF
}

die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

require_cmd() {
    command -v "$1" >/dev/null 2>&1 || die "required command not found: $1"
}

run_privileged() {
    if [ "$(id -u)" -eq 0 ]; then
        "$@"
    elif command -v sudo >/dev/null 2>&1; then
        sudo "$@"
    elif command -v doas >/dev/null 2>&1; then
        doas "$@"
    else
        die "root privileges required for '$*' (install sudo/doas or run as root)"
    fi
}

collect_user_targets() {
    home_dir="$1"
    home_clean="${home_dir%/}"
    [ -n "$home_clean" ] && [ -d "$home_clean" ] || return 0

    if [ "$DATA_ONLY" -eq 0 ]; then
        cfg="$home_clean/.config/gdrive-syncd"
        if [ -e "$cfg" ] && [ "$cfg" != "/" ] && [ "$cfg" != "$home_clean" ]; then
            printf '%s\n' "$cfg" >> "$TARGETS_FILE"
        fi
    fi
    if [ "$CONFIG_ONLY" -eq 0 ]; then
        data="$home_clean/.local/share/gdrive-syncd"
        if [ -e "$data" ] && [ "$data" != "/" ] && [ "$data" != "$home_clean" ]; then
            printf '%s\n' "$data" >> "$TARGETS_FILE"
        fi
    fi
}

while [ $# -gt 0 ]; do
    case "$1" in
        --user)
            [ $# -ge 2 ] || die "--user requires a username"
            TARGET_USER="$2"
            shift 2
            ;;
        --user=*)
            TARGET_USER="${1#*=}"
            shift
            ;;
        --all-users)
            ALL_USERS=1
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
if [ -n "$TARGET_USER" ] && [ "$ALL_USERS" -eq 1 ]; then
    die "specify either --user <USER> or --all-users, not both"
fi
if [ -z "$TARGET_USER" ] && [ "$ALL_USERS" -eq 0 ]; then
    die "specify --user <USER> or --all-users (run with --help for usage)"
fi

require_cmd getent

TARGETS_FILE=$(mktemp)
trap 'rm -f "$TARGETS_FILE"' EXIT INT TERM

if [ -n "$TARGET_USER" ]; then
    entry=$(getent passwd "$TARGET_USER" 2>/dev/null || true)
    [ -n "$entry" ] || die "user not found: $TARGET_USER"
    home_dir=$(printf '%s\n' "$entry" | cut -d: -f6)
    collect_user_targets "$home_dir"
else
    getent passwd | awk -F: '$3 >= 1000 && $3 < 65534 { print $6 }' | sort -u | while IFS= read -r home_dir; do
        collect_user_targets "$home_dir"
    done
fi

if [ ! -s "$TARGETS_FILE" ]; then
    printf 'Nothing to clean (no matching gdrive-syncd config/data directories found).\n'
    exit 0
fi

printf 'The following gdrive-syncd directories will be permanently removed:\n'
while IFS= read -r target; do
    printf '  %s\n' "$target"
done < "$TARGETS_FILE"
printf '\nSynced folders (e.g. ~/GoogleDrive) will NOT be touched.\n'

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
    run_privileged rm -rf -- "$target"
    printf 'Removed %s\n' "$target"
done < "$TARGETS_FILE"

printf '\nCleaned gdrive-syncd config/data successfully.\n'
