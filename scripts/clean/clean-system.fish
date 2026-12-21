#!/usr/bin/env fish

# System-wide (multi-user) config/data cleaner for gdrive-syncd (Linux, Fish shell).
# Never deletes any user's synced folder (e.g. ~/GoogleDrive).

set -l prog (basename (status filename))

function __gdrive_usage --no-scope-shadowing
    echo "Usage: $prog (--user <USER> | --all-users) [OPTIONS]"
    echo ""
    echo "Remove per-user gdrive-syncd configuration (~/.config/gdrive-syncd) and/or state"
    echo "data (~/.local/share/gdrive-syncd) for specified or all regular users on this"
    echo "machine. Synced folders (e.g. ~/GoogleDrive) are NEVER deleted."
    echo ""
    echo "Options:"
    echo "  --user <USER>     Target a single user's config/data directories"
    echo "  --all-users       Target all regular human users (UID 1000..65533)"
    echo "  --config-only     Remove only config directories"
    echo "  --data-only       Remove only data directories (state.db, token_cache.json)"
    echo "  --dry-run         Show what would be removed without deleting anything"
    echo "  -y, --yes         Skip interactive confirmation prompt"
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

argparse 'h/help' 'user=' 'all-users' 'config-only' 'data-only' 'dry-run' 'y/yes' -- $argv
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

if set -q _flag_user; and set -q _flag_all_users
    __gdrive_die "specify either --user <USER> or --all-users, not both"
end

if not set -q _flag_user; and not set -q _flag_all_users
    __gdrive_die "specify --user <USER> or --all-users (run with --help for usage)"
end

command -q getent; or __gdrive_die "required command not found: getent"

set -l homes
if set -q _flag_user
    set -l entry (getent passwd "$_flag_user" 2>/dev/null; or true)
    test -n "$entry"; or __gdrive_die "user not found: $_flag_user"
    set -a homes (echo "$entry" | cut -d: -f6)
else
    for h in (getent passwd | awk -F: '$3 >= 1000 && $3 < 65534 { print $6 }' | sort -u)
        set -a homes "$h"
    end
end

set -l targets
for home_dir in $homes
    set -l home_clean (string trim -r -c '/' -- "$home_dir")
    if test -z "$home_clean"; or not test -d "$home_clean"
        continue
    end
    if not set -q _flag_data_only
        set -l cfg "$home_clean/.config/gdrive-syncd"
        if test -e "$cfg"; and test "$cfg" != "/"; and test "$cfg" != "$home_clean"
            set -a targets "$cfg"
        end
    end
    if not set -q _flag_config_only
        set -l data "$home_clean/.local/share/gdrive-syncd"
        if test -e "$data"; and test "$data" != "/"; and test "$data" != "$home_clean"
            set -a targets "$data"
        end
    end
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
echo "Synced folders (e.g. ~/GoogleDrive) will NOT be touched."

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
    __gdrive_run_privileged rm -rf -- "$t"; or exit $status
    echo "Removed $t"
end

echo ""
echo "Cleaned gdrive-syncd config/data successfully."
