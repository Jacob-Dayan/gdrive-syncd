#!/usr/bin/env fish

# System-wide installer for gdrive-syncd (Linux, Fish shell).

set -l prog (basename (status filename))
set -l script_dir (cd (dirname (status filename)); and pwd -P)
set -l repo_root (cd "$script_dir/../.."; and pwd -P)

function __gdrive_usage --no-scope-shadowing
    echo "Usage: $prog [OPTIONS]"
    echo ""
    echo "Build and install gdrive-syncd system-wide on Linux."
    echo "When run as a regular user, builds as the current user first and elevates via"
    echo "sudo/doas only for the installation step."
    echo ""
    echo "Options:"
    echo "  --prefix <PATH>       Installation prefix (default: /usr/local)"
    echo "  --bin-dir <PATH>      Override binary directory (default: <prefix>/bin)"
    echo "  --systemd-dir <PATH>  Override systemd user unit dir (default: <prefix>/lib/systemd/user)"
    echo "  --skip-build          Skip 'cargo build --release' and install existing target/release/gdrive-syncd"
    echo "  --no-systemd          Skip installing the system-wide systemd --user unit"
    echo "  -h, --help            Show this help message and exit"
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
        __gdrive_die "root privileges required to install into system directories (install sudo/doas or run as root)"
    end
end

argparse 'h/help' 'prefix=' 'bin-dir=' 'systemd-dir=' 'skip-build' 'no-systemd' -- $argv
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

set -l binary_src "$repo_root/target/release/gdrive-syncd"
set -l unit_src "$repo_root/contrib/systemd/gdrive-syncd.service"

if not set -q _flag_skip_build
    if test (id -u) -eq 0; and set -q SUDO_USER; and test -n "$SUDO_USER"; and test "$SUDO_USER" != root
        set -l sudo_home (getent passwd "$SUDO_USER" 2>/dev/null | cut -d: -f6)
        set -l build_path (string join ':' -- $PATH)
        if test -n "$sudo_home"
            set build_path "$sudo_home/.cargo/bin:$build_path"
        end
        if not env PATH="$build_path" command -q cargo
            __gdrive_die "cargo not found for $SUDO_USER; run './scripts/install/$prog' without sudo or build first and pass --skip-build"
        end
        echo "Building gdrive-syncd release binary as $SUDO_USER..."
        pushd "$repo_root" >/dev/null; or __gdrive_die "failed to enter $repo_root"
        sudo -u "$SUDO_USER" env PATH="$build_path" cargo build --release
        set -l build_status $status
        popd >/dev/null
        test $build_status -eq 0; or exit $build_status
    else
        if not command -q cargo
            if test (id -u) -eq 0
                __gdrive_die "cargo not found in root PATH; run './scripts/install/$prog' as a regular user (it will sudo only for install) or pass --skip-build"
            end
            __gdrive_die "required command not found: cargo"
        end
        echo "Building gdrive-syncd release binary..."
        pushd "$repo_root" >/dev/null; or __gdrive_die "failed to enter $repo_root"
        cargo build --release
        set -l build_status $status
        popd >/dev/null
        test $build_status -eq 0; or exit $build_status
    end
end

test -f "$binary_src"; or __gdrive_die "release binary not found at $binary_src (run without --skip-build)"
command -q install; or __gdrive_die "required command not found: install"

echo "Installing binary to $bin_dir/gdrive-syncd..."
__gdrive_run_privileged install -Dm755 "$binary_src" "$bin_dir/gdrive-syncd"; or exit $status

if not set -q _flag_no_systemd
    test -f "$unit_src"; or __gdrive_die "systemd unit template not found at $unit_src"

    set -l exec_line "ExecStart=$bin_dir/gdrive-syncd daemon --journald"
    set -l tmp_unit (mktemp); or __gdrive_die "failed to create temporary file"
    while read -l line
        if string match -q 'ExecStart=*' -- "$line"
            echo "$exec_line"
        else
            echo "$line"
        end
    end < "$unit_src" > "$tmp_unit"

    echo "Installing system-wide systemd --user unit to $systemd_dir/gdrive-syncd.service..."
    __gdrive_run_privileged install -Dm644 "$tmp_unit" "$systemd_dir/gdrive-syncd.service"
    set -l inst_status $status
    rm -f "$tmp_unit"
    test $inst_status -eq 0; or exit $inst_status
end

echo ""
echo "Installed gdrive-syncd system-wide."

if not contains -- "$bin_dir" $PATH
    echo ""
    echo "Note: $bin_dir is not currently in PATH."
end

echo ""
echo "Each user can now set up their account by running:"
echo "  gdrive-syncd init"
echo "  gdrive-syncd auth"
if not set -q _flag_no_systemd
    echo "  systemctl --user daemon-reload && systemctl --user enable --now gdrive-syncd.service"
end
