#!/usr/bin/env fish

# System-wide uninstaller for gdrive-syncd (Linux, Fish shell).

set -l prog (basename (status filename))

function __gdrive_usage --no-scope-shadowing
    echo "Usage: $prog [OPTIONS]"
    echo ""
    echo "Uninstall gdrive-syncd system-wide on Linux (disables the global user unit,"
    echo "removes the system-wide unit file, and removes the binary). Per-user config,"
    echo "state databases, token caches, and synced files are preserved."
    echo ""
    echo "Options:"
    echo "  --prefix <PATH>              Installation prefix (default: /usr/local)"
    echo "  --bin-dir <PATH>             Override binary directory (default: <prefix>/bin)"
    echo "  --systemd-dir <PATH>         Override systemd user unit dir (default: <prefix>/lib/systemd/user)"
    echo "  --unit <NAME>                systemd user unit name (default: gdrive-syncd.service)"
    echo "  --no-systemd                 Skip disabling/removing the systemd unit"
    echo "  --disable-linger-user <USER> Also run 'loginctl disable-linger USER'"
    echo "  --dry-run                    Show actions without making changes"
    echo "  -h, --help                   Show this help message and exit"
end

function __gdrive_die
    echo "error: $argv" >&2
    exit 1
end

function __gdrive_run_privileged --no-scope-shadowing
    if set -q _flag_dry_run
        echo "[dry-run] $argv"
        return 0
    end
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

argparse 'h/help' 'prefix=' 'bin-dir=' 'systemd-dir=' 'unit=' 'no-systemd' 'disable-linger-user=' 'dry-run' -- $argv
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

set -l prefix "/usr/local"
if set -q _flag_prefix
    set prefix (string trim -r -c '/' -- "$_flag_prefix")
    test -n "$prefix"; or set prefix "/"
end

set -l bin_dir "$prefix/bin"
if set -q _flag_bin_dir
    set bin_dir "$_flag_bin_dir"
end

set -l systemd_dir "$prefix/lib/systemd/user"
if set -q _flag_systemd_dir
    set systemd_dir "$_flag_systemd_dir"
end

set -l unit "gdrive-syncd.service"
if set -q _flag_unit
    set unit "$_flag_unit"
end
test -n "$unit"; or __gdrive_die "--unit must not be empty"

set -l binary_path "$bin_dir/gdrive-syncd"
set -l unit_path "$systemd_dir/$unit"
set -l removed 0

if not set -q _flag_no_systemd
    if command -q systemctl
        set -l global_state (systemctl --global is-enabled "$unit" 2>/dev/null; or true)
        if test "$global_state" = "enabled"; or test "$global_state" = "enabled-runtime"
            echo "Disabling $unit globally..."
            __gdrive_run_privileged systemctl --global disable "$unit"; or true
        else
            if test -z "$global_state"
                set global_state "none"
            end
            echo "Note: $unit is not globally enabled (state: $global_state)."
        end
    end

    if test -f "$unit_path"; or test -L "$unit_path"
        echo "Removing $unit_path..."
        __gdrive_run_privileged rm -f "$unit_path"; or exit $status
        set removed 1
    else
        echo "Unit file not found (skipped): $unit_path"
    end
end

if set -q _flag_disable_linger_user
    command -q loginctl; or __gdrive_die "required command not found: loginctl"
    id "$_flag_disable_linger_user" >/dev/null 2>&1; or __gdrive_die "user not found: $_flag_disable_linger_user"
    echo "Disabling lingering for user $_flag_disable_linger_user..."
    __gdrive_run_privileged loginctl disable-linger "$_flag_disable_linger_user"; or exit $status
end

if test -f "$binary_path"; or test -L "$binary_path"
    echo "Removing $binary_path..."
    __gdrive_run_privileged rm -f "$binary_path"; or exit $status
    set removed 1
else
    echo "Binary not found (skipped): $binary_path"
end

echo ""
if set -q _flag_dry_run
    echo "Dry run complete; no changes were made."
else if test $removed -eq 1
    echo "Uninstalled gdrive-syncd system-wide."
else
    echo "Nothing to remove."
end

echo ""
echo "Per-user configs, state databases, token caches, and synced files were preserved."
echo "To remove user config/data (without deleting synced files), run:"
echo "  ./scripts/clean/clean-user.fish    (for current user)"
echo "  ./scripts/clean/clean-system.fish  (for specified/all users)"
