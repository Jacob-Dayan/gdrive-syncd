#!/usr/bin/env sh
set -eu

# Per-user installer for gdrive-syncd (Linux, POSIX sh).

PROG=$(basename -- "$0")
SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
REPO_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/../.." && pwd -P)

DEFAULT_BIN_DIR="${XDG_BIN_HOME:-$HOME/.local/bin}"
DEFAULT_SYSTEMD_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"

BIN_DIR="$DEFAULT_BIN_DIR"
SYSTEMD_DIR="$DEFAULT_SYSTEMD_DIR"
SKIP_BUILD=0
NO_SYSTEMD=0
ENABLE_SERVICE=0

usage() {
    cat <<EOF
Usage: $PROG [OPTIONS]

Build and install gdrive-syncd for the current user.

Options:
  --bin-dir <PATH>      Target directory for binary (default: $DEFAULT_BIN_DIR)
  --systemd-dir <PATH>  Target directory for user unit (default: $DEFAULT_SYSTEMD_DIR)
  --skip-build          Skip 'cargo build --release' and install existing target/release/gdrive-syncd
  --no-systemd          Skip installing the systemd --user service unit
  --enable              Run 'systemctl --user enable --now gdrive-syncd.service' after install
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

expand_tilde() {
    case "$1" in
        "~") printf '%s\n' "$HOME" ;;
        "~/"*) printf '%s/%s\n' "$HOME" "${1#\~/}" ;;
        *) printf '%s\n' "$1" ;;
    esac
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
        --skip-build)
            SKIP_BUILD=1
            shift
            ;;
        --no-systemd)
            NO_SYSTEMD=1
            shift
            ;;
        --enable)
            ENABLE_SERVICE=1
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

BIN_DIR=$(expand_tilde "$BIN_DIR")
SYSTEMD_DIR=$(expand_tilde "$SYSTEMD_DIR")
BINARY_SRC="$REPO_ROOT/target/release/gdrive-syncd"
UNIT_SRC="$REPO_ROOT/contrib/systemd/gdrive-syncd.service"

if [ "$SKIP_BUILD" -eq 0 ]; then
    require_cmd cargo
    printf 'Building gdrive-syncd release binary...\n'
    (cd -- "$REPO_ROOT" && cargo build --release)
fi

[ -f "$BINARY_SRC" ] || die "release binary not found at $BINARY_SRC (run without --skip-build)"
require_cmd install

printf 'Installing binary to %s/gdrive-syncd...\n' "$BIN_DIR"
install -Dm755 "$BINARY_SRC" "$BIN_DIR/gdrive-syncd"

if [ "$NO_SYSTEMD" -eq 0 ]; then
    [ -f "$UNIT_SRC" ] || die "systemd unit template not found at $UNIT_SRC"

    if [ "$BIN_DIR" = "$HOME/.local/bin" ]; then
        EXEC_LINE='ExecStart=%h/.local/bin/gdrive-syncd daemon --journald'
    else
        EXEC_LINE="ExecStart=$BIN_DIR/gdrive-syncd daemon --journald"
    fi

    TMP_UNIT=$(mktemp)
    trap 'rm -f "$TMP_UNIT"' EXIT INT TERM
    EXEC_LINE="$EXEC_LINE" awk '{
        if ($0 ~ /^ExecStart=/) print ENVIRON["EXEC_LINE"];
        else print;
    }' "$UNIT_SRC" > "$TMP_UNIT"

    printf 'Installing systemd --user unit to %s/gdrive-syncd.service...\n' "$SYSTEMD_DIR"
    install -Dm644 "$TMP_UNIT" "$SYSTEMD_DIR/gdrive-syncd.service"
    rm -f "$TMP_UNIT"
    trap - EXIT INT TERM

    if command -v systemctl >/dev/null 2>&1; then
        if systemctl --user daemon-reload >/dev/null 2>&1; then
            if [ "$ENABLE_SERVICE" -eq 1 ]; then
                systemctl --user enable --now gdrive-syncd.service
            fi
        elif [ "$ENABLE_SERVICE" -eq 1 ]; then
            die "systemctl --user daemon-reload failed; is your user systemd session running?"
        else
            printf 'Note: skipped systemctl --user daemon-reload (user session not active).\n'
        fi
    fi
fi

printf '\nInstalled gdrive-syncd successfully.\n'

case ":${PATH:-}:" in
    *:"$BIN_DIR":*) ;;
    *)
        printf '\nWarning: %s is not in your PATH.\n' "$BIN_DIR"
        printf 'Add it to your shell profile (~/.bashrc or ~/.profile):\n'
        printf '  export PATH="%s:$PATH"\n' "$BIN_DIR"
        ;;
esac

CONFIG_FILE="${XDG_CONFIG_HOME:-$HOME/.config}/gdrive-syncd/config.toml"
printf '\nNext step:\n'
if [ ! -f "$CONFIG_FILE" ]; then
    printf '  %s/gdrive-syncd init\n' "$BIN_DIR"
elif [ "$NO_SYSTEMD" -eq 0 ] && [ "$ENABLE_SERVICE" -eq 0 ]; then
    printf '  systemctl --user enable --now gdrive-syncd.service\n'
else
    printf '  %s/gdrive-syncd status\n' "$BIN_DIR"
fi
