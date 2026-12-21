#!/usr/bin/env fish

# Per-user config/data cleaner for gdrive-syncd (Linux, Fish shell).
# Never deletes your synced folder (e.g. ~/GoogleDrive).

set -l prog (basename (status filename))

set -l config_home "$HOME/.config"
if set -q XDG_CONFIG_HOME; and test -n "$XDG_CONFIG_HOME"
    set config_home "$XDG_CONFIG_HOME"
end
set -l data_home "$HOME/.local/share"
if set -q XDG_DATA_HOME; and test -n "$XDG_DATA_HOME"
    set data_home "$XDG_DATA_HOME"
end

set -l default_config_dir "$config_home/gdrive-syncd"
set -l default_data_dir "$data_home/gdrive-syncd"

function __gdrive_usage --no-scope-shadowing
    echo "Usage: $prog [OPTIONS]"
    echo ""
    echo "Remove gdrive-syncd configuration and/or state data for the current user."
    echo "Your local synced folder (e.g. ~/GoogleDrive) is NEVER deleted."
    echo ""
    echo "Options:"
    echo "  --config-dir <PATH>   Config directory to remove (default: $default_config_dir)"
    echo "  --data-dir <PATH>     Data directory to remove (default: $default_data_dir)"
    echo "  --config-only         Remove only config directory"
    echo "  --data-only           Remove only data directory (state.db, token_cache.json)"
    echo "  --force               Proceed even if gdrive-syncd.service appears active"
    echo "  --dry-run             Show what would be removed without deleting anything"
    echo "  -y, --yes             Skip interactive confirmation prompt"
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

function __gdrive_assert_safe_target
    set -l target (string trim -r -c '/' -- "$argv[1]")
    set -l home_clean (string trim -r -c '/' -- "$HOME")
    if test -z "$target"; or test "$target" = "/"; or test "$target" = "$home_clean"
        __gdrive_die "refusing to remove unsafe target path: '$argv[1]'"
    end
end

argparse 'h/help' 'config-dir=' 'data-dir=' 'config-only' 'data-only' 'force' 'dry-run' 'y/yes' -- $argv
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

if set -q _flag_config_only; and set -q _flag_data_only
    __gdrive_die "--config-only and --data-only cannot be used together"
end

set -l config_dir "$default_config_dir"
if set -q _flag_config_dir
    set config_dir (__gdrive_expand_tilde "$_flag_config_dir")
end

set -l data_dir "$default_data_dir"
if set -q _flag_data_dir
    set data_dir (__gdrive_expand_tilde "$_flag_data_dir")
end

if not set -q _flag_force; and not set -q _flag_dry_run; and command -q systemctl
    if systemctl --user is-active --quiet gdrive-syncd.service >/dev/null 2>&1
        __gdrive_die "gdrive-syncd.service is currently active (stop it first with 'systemctl --user stop gdrive-syncd.service', or pass --force)"
    end
end

set -l targets
if not set -q _flag_data_only; and test -e "$config_dir"
    __gdrive_assert_safe_target "$config_dir"
    set -a targets "$config_dir"
end
if not set -q _flag_config_only; and test -e "$data_dir"
    __gdrive_assert_safe_target "$data_dir"
    set -a targets "$data_dir"
end

if test (count $targets) -eq 0
    echo "Nothing to clean (no matching gdrive-syncd config/data directories found)."
    exit 0
end

echo "The following gdrive-syncd directories will be permanently removed:"
for t in $targets
    echo "  $t"
end
echo ""
echo "Your synced folder (e.g. ~/GoogleDrive) will NOT be touched."

if set -q _flag_dry_run
    echo ""
    echo "Dry run complete; no files were deleted."
    exit 0
end

if not set -q _flag_yes
    if not isatty stdin
        __gdrive_die "non-interactive stdin detected; re-run with --yes to confirm deletion"
    end
    echo ""
    read -P "Proceed? [y/N] " answer
    switch "$answer"
        case y Y yes YES
        case '*'
            echo "Aborted."
            exit 0
    end
end

for t in $targets
    rm -rf -- "$t"; or exit $status
    echo "Removed $t"
end

echo ""
echo "Cleaned gdrive-syncd config/data successfully."
