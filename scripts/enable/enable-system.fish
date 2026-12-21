#!/usr/bin/env fish

# System-wide (machine) systemd user-unit enabler for gdrive-syncd (Linux, Fish shell).

set -l prog (basename (status filename))
set -l default_unit "gdrive-syncd.service"

function __gdrive_usage --no-scope-shadowing
    echo "Usage: $prog [OPTIONS]"
    echo ""
    echo "Enable gdrive-syncd globally for all users on this machine via"
    echo "'systemctl --global enable' so it starts automatically on user login."
    echo ""
    echo "Options:"
    echo "  --unit <NAME>          systemd user unit name (default: $default_unit)"
    echo "  --linger-user <USER>   Also enable lingering for USER (runs at boot and after logout)"
    echo "  -h, --help             Show this help message and exit"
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

function __gdrive_unit_exists_systemwide
    set -l unit_name "$argv[1]"
    for dir in \
        /etc/systemd/user \
        /usr/local/share/systemd/user \
        /usr/share/systemd/user \
        /usr/local/lib/systemd/user \
        /usr/lib/systemd/user
        if test -f "$dir/$unit_name"
            return 0
        end
    end
    return 1
end

argparse 'h/help' 'unit=' 'linger-user=' -- $argv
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

if not __gdrive_unit_exists_systemwide "$unit"
    __gdrive_die "unit '$unit' not found in system-wide user unit directories (run './scripts/install/install-system.fish' first)"
end

echo "Enabling $unit globally for all users on login..."
__gdrive_run_privileged systemctl --global enable "$unit"; or exit $status

if set -q _flag_linger_user
    command -q loginctl; or __gdrive_die "required command not found: loginctl"
    id "$_flag_linger_user" >/dev/null 2>&1; or __gdrive_die "user not found: $_flag_linger_user"
    echo "Enabling lingering for user $_flag_linger_user..."
    __gdrive_run_privileged loginctl enable-linger "$_flag_linger_user"; or exit $status
end

set -l enabled_state (systemctl --global is-enabled "$unit" 2>/dev/null; or echo "unknown")

echo ""
echo "Enabled $unit globally."
echo "  is-enabled (--global): $enabled_state"
echo ""
echo "Note: global enablement applies on each user's next login."
echo "Each user should ensure they have run:"
echo "  gdrive-syncd init && gdrive-syncd auth"
echo "And in an already-active session, start it right away with:"
echo "  systemctl --user daemon-reload && systemctl --user start $unit"
