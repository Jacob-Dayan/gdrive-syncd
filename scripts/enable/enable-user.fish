#!/usr/bin/env fish

# Per-user systemd enabler for gdrive-syncd (Linux, Fish shell).

set -l prog (basename (status filename))
set -l default_unit "gdrive-syncd.service"

function __gdrive_usage --no-scope-shadowing
    echo "Usage: $prog [OPTIONS]"
    echo ""
    echo "Enable gdrive-syncd for the current user via 'systemctl --user' so it starts"
    echo "automatically on user login (and immediately unless --no-start is set)."
    echo ""
    echo "Options:"
    echo "  --unit <NAME>     systemd user unit name (default: $default_unit)"
    echo "  --no-start        Enable for future logins without starting immediately"
    echo "  --linger          Also enable user lingering (runs at boot and after logout)"
    echo "  --skip-checks     Skip config.toml / token_cache.json pre-flight checks"
    echo "  -h, --help        Show this help message and exit"
end

function __gdrive_die
    echo "error: $argv" >&2
    exit 1
end

function __gdrive_run_privileged
    if test (id -u) -eq 0
        $argv
    else if command -q sudo
        sudo $argv
    else if command -q doas
        doas $argv
    else
        __gdrive_die "root privileges required for '$argv' (install sudo/doas or run as root)"
    end
end

argparse 'h/help' 'unit=' 'no-start' 'linger' 'skip-checks' -- $argv
or exit 2

if set -q _flag_help
    __gdrive_usage
    exit 0
end

if test (count $argv) -gt 0
    __gdrive_die "unexpected positional arguments: $argv"
end

if test (uname -s) != Linux
    __gdrive_die "gdrive-syncd is supported on Linux only (detected: "(uname -s)")"
end

set -l unit "$default_unit"
if set -q _flag_unit
    set unit "$_flag_unit"
end
test -n "$unit"; or __gdrive_die "--unit must not be empty"
command -q systemctl; or __gdrive_die "required command not found: systemctl"

if not set -q _flag_skip_checks; and test "$unit" = "$default_unit"
    set -l config_home "$HOME/.config"
    if set -q XDG_CONFIG_HOME; and test -n "$XDG_CONFIG_HOME"
        set config_home "$XDG_CONFIG_HOME"
    end
    set -l data_home "$HOME/.local/share"
    if set -q XDG_DATA_HOME; and test -n "$XDG_DATA_HOME"
        set data_home "$XDG_DATA_HOME"
    end

    set -l config_file "$config_home/gdrive-syncd/config.toml"
    set -l token_file "$data_home/gdrive-syncd/token_cache.json"

    test -f "$config_file"; or __gdrive_die "config file not found at $config_file (run 'gdrive-syncd init' first, or pass --skip-checks)"

    if not grep -Eq '^[[:space:]]*token_cache_path[[:space:]]*=' "$config_file"; and not test -f "$token_file"
        __gdrive_die "OAuth token cache not found at $token_file (run 'gdrive-syncd auth' first, or pass --skip-checks)"
    end
end

systemctl --user daemon-reload >/dev/null 2>&1
or __gdrive_die "systemctl --user daemon-reload failed; is your user systemd session running?"

if not systemctl --user cat "$unit" >/dev/null 2>&1
    __gdrive_die "unit '$unit' not found in user systemd search path (run './scripts/install/install-user.fish' or './scripts/install/install-system.fish' first)"
end

if set -q _flag_no_start
    echo "Enabling $unit for future logins..."
    systemctl --user enable "$unit"; or exit $status
else
    echo "Enabling and starting $unit..."
    systemctl --user enable --now "$unit"; or exit $status
end

if set -q _flag_linger
    command -q loginctl; or __gdrive_die "required command not found: loginctl"
    set -l target_user (id -un)
    if set -q USER; and test -n "$USER"
        set target_user "$USER"
    end
    echo "Enabling lingering for user $target_user..."
    if not loginctl enable-linger "$target_user" >/dev/null 2>&1
        __gdrive_run_privileged loginctl enable-linger "$target_user"; or exit $status
    end
end

set -l enabled_state (systemctl --user is-enabled "$unit" 2>/dev/null; or echo "unknown")
set -l active_state (systemctl --user is-active "$unit" 2>/dev/null; or echo "inactive")

echo ""
echo "Enabled $unit."
echo "  is-enabled: $enabled_state"
echo "  is-active:  $active_state"
if not set -q _flag_linger
    echo ""
    echo 'Tip: to keep syncing when logged out, re-run with --linger (or run: sudo loginctl enable-linger "$USER").'
end
echo ""
echo "View logs with:"
echo "  journalctl --user -u $unit -f"
