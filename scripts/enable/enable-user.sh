#!/usr/bin/env sh
set -eu

# Per-user systemd enabler for gdrive-syncd (Linux, POSIX sh).

PROG=$(basename -- "$0")
DEFAULT_UNIT="gdrive-syncd.service"
UNIT="$DEFAULT_UNIT"
NO_START=0
ENABLE_LINGER=0
SKIP_CHECKS=0

usage() {
    cat <<EOF
Usage: $PROG [OPTIONS]

Enable gdrive-syncd for the current user via 'systemctl --user' so it starts
automatically on user login (and immediately unless --no-start is set).

Options:
  --unit <NAME>     systemd user unit name (default: $DEFAULT_UNIT)
  --no-start        Enable for future logins without starting immediately
  --linger          Also enable user lingering (runs at boot and after logout)
  --skip-checks     Skip config.toml / token_cache.json pre-flight checks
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

while [ $# -gt 0 ]; do
    case "$1" in
        --unit)
            [ $# -ge 2 ] || die "--unit requires a unit name"
            UNIT="$2"
            shift 2
            ;;
        --unit=*)
            UNIT="${1#*=}"
            shift
            ;;
        --no-start)
            NO_START=1
            shift
            ;;
        --linger)
            ENABLE_LINGER=1
            shift
            ;;
        --skip-checks)
            SKIP_CHECKS=1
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
require_cmd systemctl

if [ "$SKIP_CHECKS" -eq 0 ] && [ "$UNIT" = "$DEFAULT_UNIT" ]; then
    CONFIG_FILE="${XDG_CONFIG_HOME:-$HOME/.config}/gdrive-syncd/config.toml"
    TOKEN_FILE="${XDG_DATA_HOME:-$HOME/.local/share}/gdrive-syncd/token_cache.json"

    [ -f "$CONFIG_FILE" ] || die "config file not found at $CONFIG_FILE (run 'gdrive-syncd init' first, or pass --skip-checks)"

    if ! grep -Eq '^[[:space:]]*token_cache_path[[:space:]]*=' "$CONFIG_FILE" && [ ! -f "$TOKEN_FILE" ]; then
        die "OAuth token cache not found at $TOKEN_FILE (run 'gdrive-syncd auth' first, or pass --skip-checks)"
    fi
fi

systemctl --user daemon-reload >/dev/null 2>&1 || die "systemctl --user daemon-reload failed; is your user systemd session running?"

if ! systemctl --user cat "$UNIT" >/dev/null 2>&1; then
    die "unit '$UNIT' not found in user systemd search path (run './scripts/install/install-user.sh' or './scripts/install/install-system.sh' first)"
fi

if [ "$NO_START" -eq 1 ]; then
    printf 'Enabling %s for future logins...\n' "$UNIT"
    systemctl --user enable "$UNIT"
else
    printf 'Enabling and starting %s...\n' "$UNIT"
    systemctl --user enable --now "$UNIT"
fi

if [ "$ENABLE_LINGER" -eq 1 ]; then
    require_cmd loginctl
    TARGET_USER="${USER:-$(id -un)}"
    printf 'Enabling lingering for user %s...\n' "$TARGET_USER"
    if ! loginctl enable-linger "$TARGET_USER" >/dev/null 2>&1; then
        run_privileged loginctl enable-linger "$TARGET_USER"
    fi
fi

printf '\nEnabled %s.\n' "$UNIT"
printf '  is-enabled: %s\n' "$(systemctl --user is-enabled "$UNIT" 2>/dev/null || printf 'unknown')"
printf '  is-active:  %s\n' "$(systemctl --user is-active "$UNIT" 2>/dev/null || printf 'inactive')"
if [ "$ENABLE_LINGER" -eq 0 ]; then
    printf '\nTip: to keep syncing when logged out, re-run with --linger (or run: sudo loginctl enable-linger "$USER").\n'
fi
printf '\nView logs with:\n  journalctl --user -u %s -f\n' "$UNIT"
