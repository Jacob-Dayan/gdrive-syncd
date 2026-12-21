#!/usr/bin/env sh
set -eu

# System-wide (machine) systemd user-unit enabler for gdrive-syncd (Linux, POSIX sh).

PROG=$(basename -- "$0")
DEFAULT_UNIT="gdrive-syncd.service"
UNIT="$DEFAULT_UNIT"
LINGER_USER=""

usage() {
    cat <<EOF
Usage: $PROG [OPTIONS]

Enable gdrive-syncd globally for all users on this machine via
'systemctl --global enable' so it starts automatically on user login.

Options:
  --unit <NAME>          systemd user unit name (default: $DEFAULT_UNIT)
  --linger-user <USER>   Also enable lingering for USER (runs at boot and after logout)
  -h, --help             Show this help message and exit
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

unit_exists_systemwide() {
    for dir in \
        /etc/systemd/user \
        /usr/local/share/systemd/user \
        /usr/share/systemd/user \
        /usr/local/lib/systemd/user \
        /usr/lib/systemd/user
    do
        if [ -f "$dir/$1" ]; then
            return 0
        fi
    done
    return 1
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
        --linger-user)
            [ $# -ge 2 ] || die "--linger-user requires a username"
            LINGER_USER="$2"
            shift 2
            ;;
        --linger-user=*)
            LINGER_USER="${1#*=}"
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

if ! unit_exists_systemwide "$UNIT"; then
    die "unit '$UNIT' not found in system-wide user unit directories (run './scripts/install/install-system.sh' first)"
fi

printf 'Enabling %s globally for all users on login...\n' "$UNIT"
run_privileged systemctl --global enable "$UNIT"

if [ -n "$LINGER_USER" ]; then
    require_cmd loginctl
    id "$LINGER_USER" >/dev/null 2>&1 || die "user not found: $LINGER_USER"
    printf 'Enabling lingering for user %s...\n' "$LINGER_USER"
    run_privileged loginctl enable-linger "$LINGER_USER"
fi

printf '\nEnabled %s globally.\n' "$UNIT"
printf '  is-enabled (--global): %s\n' "$(systemctl --global is-enabled "$UNIT" 2>/dev/null || printf 'unknown')"
printf '\nNote: global enablement applies on each user'\''s next login.\n'
printf 'Each user should ensure they have run:\n'
printf '  gdrive-syncd init && gdrive-syncd auth\n'
printf 'And in an already-active session, start it right away with:\n'
printf '  systemctl --user daemon-reload && systemctl --user start %s\n' "$UNIT"
