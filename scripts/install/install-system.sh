#!/usr/bin/env sh
set -eu

# System-wide installer for gdrive-syncd (Linux, POSIX sh).

PROG=$(basename -- "$0")
SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
REPO_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/../.." && pwd -P)

PREFIX="/usr/local"
BIN_DIR=""
SYSTEMD_DIR=""
SKIP_BUILD=0
NO_SYSTEMD=0

usage() {
    cat <<EOF
Usage: $PROG [OPTIONS]

Build and install gdrive-syncd system-wide on Linux.
When run as a regular user, builds as the current user first and elevates via
sudo/doas only for the installation step.

Options:
  --prefix <PATH>       Installation prefix (default: /usr/local)
  --bin-dir <PATH>      Override binary directory (default: <prefix>/bin)
  --systemd-dir <PATH>  Override systemd user unit dir (default: <prefix>/lib/systemd/user)
  --skip-build          Skip 'cargo build --release' and install existing target/release/gdrive-syncd
  --no-systemd          Skip installing the system-wide systemd --user unit
  -h, --help            Show this help message and exit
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
        die "root privileges required to install into system directories (install sudo/doas or run as root)"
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
        --skip-build)
            SKIP_BUILD=1
            shift
            ;;
        --no-systemd)
            NO_SYSTEMD=1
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

PREFIX="${PREFIX%/}"
[ -n "$PREFIX" ] || PREFIX="/"
[ -n "$BIN_DIR" ] || BIN_DIR="$PREFIX/bin"
[ -n "$SYSTEMD_DIR" ] || SYSTEMD_DIR="$PREFIX/lib/systemd/user"

BINARY_SRC="$REPO_ROOT/target/release/gdrive-syncd"
UNIT_SRC="$REPO_ROOT/contrib/systemd/gdrive-syncd.service"

if [ "$SKIP_BUILD" -eq 0 ]; then
    if [ "$(id -u)" -eq 0 ] && [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != "root" ]; then
        SUDO_HOME=$(getent passwd "$SUDO_USER" 2>/dev/null | cut -d: -f6 || true)
        BUILD_PATH="${SUDO_HOME:+$SUDO_HOME/.cargo/bin:}$PATH"
        if ! PATH="$BUILD_PATH" command -v cargo >/dev/null 2>&1; then
            die "cargo not found for $SUDO_USER; run './scripts/install/$PROG' without sudo or build first and pass --skip-build"
        fi
        printf 'Building gdrive-syncd release binary as %s...\n' "$SUDO_USER"
        (cd -- "$REPO_ROOT" && sudo -u "$SUDO_USER" env PATH="$BUILD_PATH" cargo build --release)
    else
        if ! command -v cargo >/dev/null 2>&1; then
            if [ "$(id -u)" -eq 0 ]; then
                die "cargo not found in root PATH; run './scripts/install/$PROG' as a regular user (it will sudo only for install) or pass --skip-build"
            fi
            die "required command not found: cargo"
        fi
        printf 'Building gdrive-syncd release binary...\n'
        (cd -- "$REPO_ROOT" && cargo build --release)
    fi
fi

[ -f "$BINARY_SRC" ] || die "release binary not found at $BINARY_SRC (run without --skip-build)"
require_cmd install

printf 'Installing binary to %s/gdrive-syncd...\n' "$BIN_DIR"
run_privileged install -Dm755 "$BINARY_SRC" "$BIN_DIR/gdrive-syncd"

if [ "$NO_SYSTEMD" -eq 0 ]; then
    [ -f "$UNIT_SRC" ] || die "systemd unit template not found at $UNIT_SRC"

    EXEC_LINE="ExecStart=$BIN_DIR/gdrive-syncd daemon --journald"
    TMP_UNIT=$(mktemp)
    trap 'rm -f "$TMP_UNIT"' EXIT INT TERM
    EXEC_LINE="$EXEC_LINE" awk '{
        if ($0 ~ /^ExecStart=/) print ENVIRON["EXEC_LINE"];
        else print;
    }' "$UNIT_SRC" > "$TMP_UNIT"

    printf 'Installing system-wide systemd --user unit to %s/gdrive-syncd.service...\n' "$SYSTEMD_DIR"
    run_privileged install -Dm644 "$TMP_UNIT" "$SYSTEMD_DIR/gdrive-syncd.service"
    rm -f "$TMP_UNIT"
    trap - EXIT INT TERM
fi

printf '\nInstalled gdrive-syncd system-wide.\n'

case ":${PATH:-}:" in
    *:"$BIN_DIR":*) ;;
    *)
        printf '\nNote: %s is not currently in PATH.\n' "$BIN_DIR"
        ;;
esac

printf '\nEach user can now set up their account by running:\n'
printf '  gdrive-syncd init\n'
printf '  gdrive-syncd auth\n'
if [ "$NO_SYSTEMD" -eq 0 ]; then
    printf '  systemctl --user daemon-reload && systemctl --user enable --now gdrive-syncd.service\n'
fi
