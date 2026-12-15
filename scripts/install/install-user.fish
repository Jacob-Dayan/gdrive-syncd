#!/usr/bin/env fish

# Per-user installer for gdrive-syncd (Linux, Fish shell).

set -l prog (basename (status filename))
set -l script_dir (cd (dirname (status filename)); and pwd -P)
set -l repo_root (cd "$script_dir/../.."; and pwd -P)

set -l default_bin_dir "$HOME/.local/bin"
if set -q XDG_BIN_HOME; and test -n "$XDG_BIN_HOME"
    set default_bin_dir "$XDG_BIN_HOME"
end

set -l config_home "$HOME/.config"
if set -q XDG_CONFIG_HOME; and test -n "$XDG_CONFIG_HOME"
    set config_home "$XDG_CONFIG_HOME"
end
set -l default_systemd_dir "$config_home/systemd/user"

function __gdrive_usage --no-scope-shadowing
    echo "Usage: $prog [OPTIONS]"
    echo ""
    echo "Build and install gdrive-syncd for the current user."
    echo ""
    echo "Options:"
    echo "  --bin-dir <PATH>      Target directory for binary (default: $default_bin_dir)"
    echo "  --systemd-dir <PATH>  Target directory for user unit (default: $default_systemd_dir)"
    echo "  --skip-build          Skip 'cargo build --release' and install existing target/release/gdrive-syncd"
    echo "  --no-systemd          Skip installing the systemd --user service unit"
    echo "  --enable              Run 'systemctl --user enable --now gdrive-syncd.service' after install"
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

argparse 'h/help' 'bin-dir=' 'systemd-dir=' 'skip-build' 'no-systemd' 'enable' -- $argv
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

set -l binary_src "$repo_root/target/release/gdrive-syncd"
set -l unit_src "$repo_root/contrib/systemd/gdrive-syncd.service"

if not set -q _flag_skip_build
    command -q cargo; or __gdrive_die "required command not found: cargo"
    echo "Building gdrive-syncd release binary..."
    pushd "$repo_root" >/dev/null; or __gdrive_die "failed to enter $repo_root"
    cargo build --release
    set -l build_status $status
    popd >/dev/null
    test $build_status -eq 0; or exit $build_status
end

test -f "$binary_src"; or __gdrive_die "release binary not found at $binary_src (run without --skip-build)"
command -q install; or __gdrive_die "required command not found: install"

echo "Installing binary to $bin_dir/gdrive-syncd..."
install -Dm755 "$binary_src" "$bin_dir/gdrive-syncd"; or exit $status

if not set -q _flag_no_systemd
    test -f "$unit_src"; or __gdrive_die "systemd unit template not found at $unit_src"

    set -l exec_line "ExecStart=$bin_dir/gdrive-syncd daemon --journald"
    if test "$bin_dir" = "$HOME/.local/bin"
        set exec_line 'ExecStart=%h/.local/bin/gdrive-syncd daemon --journald'
    end

    set -l tmp_unit (mktemp); or __gdrive_die "failed to create temporary file"
    while read -l line
        if string match -q 'ExecStart=*' -- "$line"
            echo "$exec_line"
        else
            echo "$line"
        end
    end < "$unit_src" > "$tmp_unit"

    echo "Installing systemd --user unit to $systemd_dir/gdrive-syncd.service..."
    install -Dm644 "$tmp_unit" "$systemd_dir/gdrive-syncd.service"
    set -l inst_status $status
    rm -f "$tmp_unit"
    test $inst_status -eq 0; or exit $inst_status

    if command -q systemctl
        if systemctl --user daemon-reload >/dev/null 2>&1
            if set -q _flag_enable
                systemctl --user enable --now gdrive-syncd.service; or exit $status
            end
        else if set -q _flag_enable
            __gdrive_die "systemctl --user daemon-reload failed; is your user systemd session running?"
        else
            echo "Note: skipped systemctl --user daemon-reload (user session not active)."
        end
    end
end

echo ""
echo "Installed gdrive-syncd successfully."

if not contains -- "$bin_dir" $PATH
    echo ""
    echo "Warning: $bin_dir is not in your PATH."
    echo "Add it persistently in Fish with:"
    echo "  fish_add_path $bin_dir"
end

set -l config_file "$config_home/gdrive-syncd/config.toml"
echo ""
echo "Next step:"
if not test -f "$config_file"
    echo "  $bin_dir/gdrive-syncd init"
else if not set -q _flag_no_systemd; and not set -q _flag_enable
    echo "  systemctl --user enable --now gdrive-syncd.service"
else
    echo "  $bin_dir/gdrive-syncd status"
end
