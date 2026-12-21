#!/usr/bin/env sh
set -eu

# Per-user uninstaller for gdrive-syncd (Linux, POSIX sh).

PROG=$(basename -- "$0")
DEFAULT_BIN_DIR="${XDG_BIN_HOME:-$HOME/.local/bin}"
DEFAULT_SYSTEMD_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
DEFAULT_UNIT="gdrive-syncd.service"

BIN_DIR="$DEFAULT_BIN_DIR"
SYSTEMD_DIR="$DEFAULT_SYSTEMD_DIR"
UNIT="$DEFAULT_UNIT"
NO_SYSTEMD=0
DRY_RUN=0

usage() {
    cat <<EOF
Usage: $PROG [OPTIONS]

Uninstall gdrive-syncd for the current user (stops/disables the user systemd
unit, removes the unit file, and removes the binary). Config, state DB, token
cache, and synced files are preserved.

Options:
  --bin-dir <PATH>      Directory containing binary (default: $DEFAULT_BIN_DIR)
  --systemd-dir <PATH>  Directory containing user unit (default: $DEFAULT_SYSTEMD_DIR)
  --unit <NAME>         systemd user unit name (default: $DEFAULT_UNIT)
  --no-systemd          Skip disabling/removing the systemd --user unit
  --dry-run             Show actions without making changes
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

run_action() {
    if [ "$DRY_RUN" -eq 1 ]; then
        printf '[dry-run]'
        for arg in "$@"; do
            printf ' %s' "$arg"
        done
        printf '\n'
    else
        "$@"
    fi
}

while [ $# -gt 0 ]; do
    case "$1" in
        --bin-dir)
            [ $# -ge 2 ] || die "--bin-dir requires a path argument"
            BIN_DIR="$2"
            shift 2
            ;;
        --bin-dir=*)
            BIN_DIR="${1#*=}"
            shift
            ;;
        --systemd-dir)
            [ $# -ge 2 ] || die "--systemd-dir requires a path argument"
            SYSTEMD_DIR="$2"
            shift 2
            ;;
        --systemd-dir=*)
            SYSTEMD_DIR="${1#*=}"
            shift
            ;;
        --unit)
            [ $# -ge 2 ] || die "--unit requires a unit name"
            UNIT="$2"
            shift 2
            ;;
        --unit=*)
            UNIT="${1#*=}"
            shift
            ;;
        --no-systemd)
            NO_SYSTEMD=1
            shift
            ;;
        --dry-run)
            DRY_RUN=1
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
[ -n "$UNIT" ] || die "--unit must not be empty"

BIN_DIR=$(expand_tilde "$BIN_DIR")
SYSTEMD_DIR=$(expand_tilde "$SYSTEMD_DIR")
BINARY_PATH="$BIN_DIR/gdrive-syncd"
UNIT_PATH="$SYSTEMD_DIR/$UNIT"
REMOVED=0

if [ "$NO_SYSTEMD" -eq 0 ]; then
    if command -v systemctl >/dev/null 2>&1; then
        if [ "$DRY_RUN" -eq 1 ]; then
            run_action systemctl --user disable --now "$UNIT"
        elif systemctl --user disable --now "$UNIT" >/dev/null 2>&1; then
            printf 'Disabled and stopped %s.\n' "$UNIT"
        else
            printf 'Note: %s was not active/enabled (or user systemd session is inactive).\n' "$UNIT"
        fi
    fi

    if [ -f "$UNIT_PATH" ] || [ -L "$UNIT_PATH" ]; then
        printf 'Removing %s...\n' "$UNIT_PATH"
        run_action rm -f "$UNIT_PATH"
        REMOVED=1
    else
        printf 'Unit file not found (skipped): %s\n' "$UNIT_PATH"
    fi

    if command -v systemctl >/dev/null 2>&1; then
        if [ "$DRY_RUN" -eq 1 ]; then
            run_action systemctl --user daemon-reload
        else
            systemctl --user daemon-reload >/dev/null 2>&1 || true
        fi
    fi
fi

if [ -f "$BINARY_PATH" ] || [ -L "$BINARY_PATH" ]; then
    printf 'Removing %s...\n' "$BINARY_PATH"
    run_action rm -f "$BINARY_PATH"
    REMOVED=1
else
    printf 'Binary not found (skipped): %s\n' "$BINARY_PATH"
fi

if [ "$DRY_RUN" -eq 1 ]; then
    printf '\nDry run complete; no changes were made.\n'
elif [ "$REMOVED" -eq 1 ]; then
    printf '\nUninstalled gdrive-syncd for the current user.\n'
else
    printf '\nNothing to remove.\n'
fi

printf '\nConfig, state database, token cache, and synced files were preserved.\n'
printf 'To remove config/data (without deleting synced files), run:\n'
printf '  ./scripts/clean/clean-user.sh\n'
