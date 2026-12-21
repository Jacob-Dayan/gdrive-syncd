#!/usr/bin/env fish

# Per-user uninstaller for gdrive-syncd (Linux, Fish shell).

set -l prog (basename (status filename))

set -l default_bin_dir "$HOME/.local/bin"
if set -q XDG_BIN_HOME; and test -n "$XDG_BIN_HOME"
    set default_bin_dir "$XDG_BIN_HOME"
end

set -l config_home "$HOME/.config"
if set -q XDG_CONFIG_HOME; and test -n "$XDG_CONFIG_HOME"
    set config_home "$XDG_CONFIG_HOME"
end
set -l default_systemd_dir "$config_home/systemd/user"
set -l default_unit "gdrive-syncd.service"

function __gdrive_usage --no-scope-shadowing
    echo "Usage: $prog [OPTIONS]"
    echo ""
    echo "Uninstall gdrive-syncd for the current user (stops/disables the user systemd"
    echo "unit, removes the unit file, and removes the binary). Config, state DB, token"
    echo "cache, and synced files are preserved."
    echo ""
    echo "Options:"
    echo "  --bin-dir <PATH>      Directory containing binary (default: $default_bin_dir)"
    echo "  --systemd-dir <PATH>  Directory containing user unit (default: $default_systemd_dir)"
    echo "  --unit <NAME>         systemd user unit name (default: $default_unit)"
    echo "  --no-systemd          Skip disabling/removing the systemd --user unit"
    echo "  --dry-run             Show actions without making changes"
    echo "  -h, --help            Show this help message and exit"
end

function __gdrive_die
    echo "error: $argv" >&2
    exit 1
end

function __gdrive_expand_tilde
    set -l p "$argv[1]"
    if test "$p" = "~"
        echo "$HOME"
    else if string match -q "~/*" -- "$p"
        set -l rest (string sub -s 3 -- "$p")
        echo "$HOME/$rest"
    else
        echo "$p"
    end
end

function __gdrive_run_action --no-scope-shadowing
    if set -q _flag_dry_run
        echo "[dry-run] $argv"
    else
        $argv
    end
end

argparse 'h/help' 'bin-dir=' 'systemd-dir=' 'unit=' 'no-systemd' 'dry-run' -- $argv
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

set -l bin_dir "$default_bin_dir"
if set -q _flag_bin_dir
    set bin_dir (__gdrive_expand_tilde "$_flag_bin_dir")
end

set -l systemd_dir "$default_systemd_dir"
if set -q _flag_systemd_dir
    set systemd_dir (__gdrive_expand_tilde "$_flag_systemd_dir")
end

set -l unit "$default_unit"
if set -q _flag_unit
    set unit "$_flag_unit"
end
test -n "$unit"; or __gdrive_die "--unit must not be empty"

set -l binary_path "$bin_dir/gdrive-syncd"
set -l unit_path "$systemd_dir/$unit"
set -l removed 0

if not set -q _flag_no_systemd
    if command -q systemctl
        if set -q _flag_dry_run
            __gdrive_run_action systemctl --user disable --now "$unit"
        else if systemctl --user disable --now "$unit" >/dev/null 2>&1
            echo "Disabled and stopped $unit."
        else
            echo "Note: $unit was not active/enabled (or user systemd session is inactive)."
        end
    end

    if test -f "$unit_path"; or test -L "$unit_path"
        echo "Removing $unit_path..."
        __gdrive_run_action rm -f "$unit_path"; or exit $status
        set removed 1
    else
        echo "Unit file not found (skipped): $unit_path"
    end

    if command -q systemctl
        if set -q _flag_dry_run
            __gdrive_run_action systemctl --user daemon-reload
        else
            systemctl --user daemon-reload >/dev/null 2>&1; or true
        end
    end
end

if test -f "$binary_path"; or test -L "$binary_path"
    echo "Removing $binary_path..."
    __gdrive_run_action rm -f "$binary_path"; or exit $status
    set removed 1
else
    echo "Binary not found (skipped): $binary_path"
end

echo ""
if set -q _flag_dry_run
    echo "Dry run complete; no changes were made."
else if test $removed -eq 1
    echo "Uninstalled gdrive-syncd for the current user."
else
    echo "Nothing to remove."
end

echo ""
echo "Config, state database, token cache, and synced files were preserved."
echo "To remove config/data (without deleting synced files), run:"
echo "  ./scripts/clean/clean-user.fish"
