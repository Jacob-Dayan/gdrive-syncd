#!/usr/bin/env sh
set -eu

# System-wide uninstaller for gdrive-syncd (Linux, POSIX sh).

PROG=$(basename -- "$0")
PREFIX="/usr/local"
BIN_DIR=""
SYSTEMD_DIR=""
UNIT="gdrive-syncd.service"
NO_SYSTEMD=0
DISABLE_LINGER_USER=""
DRY_RUN=0

usage() {
    cat <<EOF
Usage: $PROG [OPTIONS]

Uninstall gdrive-syncd system-wide on Linux (disables the global user unit,
removes the system-wide unit file, and removes the binary). Per-user config,
state databases, token caches, and synced files are preserved.

Options:
  --prefix <PATH>              Installation prefix (default: /usr/local)
  --bin-dir <PATH>             Override binary directory (default: <prefix>/bin)
  --systemd-dir <PATH>         Override systemd user unit dir (default: <prefix>/lib/systemd/user)
  --unit <NAME>                systemd user unit name (default: gdrive-syncd.service)
  --no-systemd                 Skip disabling/removing the systemd unit
  --disable-linger-user <USER> Also run 'loginctl disable-linger USER'
  --dry-run                    Show actions without making changes
  -h, --help                   Show this help message and exit
EOF
}

die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

run_privileged() {
    if [ "$DRY_RUN" -eq 1 ]; then
        printf '[dry-run]'
        for arg in "$@"; do
            printf ' %s' "$arg"
        done
        printf '\n'
        return 0
    fi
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

while [ $# -gt 0 ]; do
    case "$1" in
        --prefix)
            [ $# -ge 2 ] || die "--prefix requires a path argument"
            PREFIX="$2"
            shift 2
            ;;
        --prefix=*)
            PREFIX="${1#*=}"
            shift
            ;;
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
        --disable-linger-user)
            [ $# -ge 2 ] || die "--disable-linger-user requires a username"
            DISABLE_LINGER_USER="$2"
            shift 2
            ;;
        --disable-linger-user=*)
            DISABLE_LINGER_USER="${1#*=}"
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

PREFIX="${PREFIX%/}"
[ -n "$PREFIX" ] || PREFIX="/"
[ -n "$BIN_DIR" ] || BIN_DIR="$PREFIX/bin"
[ -n "$SYSTEMD_DIR" ] || SYSTEMD_DIR="$PREFIX/lib/systemd/user"

BINARY_PATH="$BIN_DIR/gdrive-syncd"
UNIT_PATH="$SYSTEMD_DIR/$UNIT"
REMOVED=0

if [ "$NO_SYSTEMD" -eq 0 ]; then
    if command -v systemctl >/dev/null 2>&1; then
        global_state=$(systemctl --global is-enabled "$UNIT" 2>/dev/null || true)
        if [ "$global_state" = "enabled" ] || [ "$global_state" = "enabled-runtime" ]; then
            printf 'Disabling %s globally...\n' "$UNIT"
            run_privileged systemctl --global disable "$UNIT" || true
        else
            printf 'Note: %s is not globally enabled (state: %s).\n' "$UNIT" "${global_state:-none}"
        fi
    fi

    if [ -f "$UNIT_PATH" ] || [ -L "$UNIT_PATH" ]; then
        printf 'Removing %s...\n' "$UNIT_PATH"
        run_privileged rm -f "$UNIT_PATH"
        REMOVED=1
    else
        printf 'Unit file not found (skipped): %s\n' "$UNIT_PATH"
    fi
fi

if [ -n "$DISABLE_LINGER_USER" ]; then
    command -v loginctl >/dev/null 2>&1 || die "required command not found: loginctl"
    id "$DISABLE_LINGER_USER" >/dev/null 2>&1 || die "user not found: $DISABLE_LINGER_USER"
    printf 'Disabling lingering for user %s...\n' "$DISABLE_LINGER_USER"
    run_privileged loginctl disable-linger "$DISABLE_LINGER_USER"
fi

if [ -f "$BINARY_PATH" ] || [ -L "$BINARY_PATH" ]; then
    printf 'Removing %s...\n' "$BINARY_PATH"
    run_privileged rm -f "$BINARY_PATH"
    REMOVED=1
else
    printf 'Binary not found (skipped): %s\n' "$BINARY_PATH"
fi

if [ "$DRY_RUN" -eq 1 ]; then
    printf '\nDry run complete; no changes were made.\n'
elif [ "$REMOVED" -eq 1 ]; then
    printf '\nUninstalled gdrive-syncd system-wide.\n'
else
    printf '\nNothing to remove.\n'
fi

printf '\nPer-user configs, state databases, token caches, and synced files were preserved.\n'
printf 'To remove user config/data (without deleting synced files), run:\n'
printf '  ./scripts/clean/clean-user.sh      (for current user)\n'
printf '  ./scripts/clean/clean-system.sh    (for specified/all users)\n'
