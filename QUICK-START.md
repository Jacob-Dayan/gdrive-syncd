# `gdrive-syncd` Quick-Start & Power-User Guide

`gdrive-syncd` is a self-contained, bidirectional Google Drive sync daemon for Linux written in Rust. It combines real-time local `inotify` watching with periodic Drive `changes.list` polling, SQLite WAL state tracking, atomic verified downloads, and conflict-safe 3-way reconciliation.

---

## Part 1 - New Users (Up and Running in 3 Minutes)

### 1. Install

- **Prebuilt binary (recommended for quick setup):** Download `gdrive-syncd-linux-x86_64.tar.gz` and `gdrive-syncd-linux-x86_64.tar.gz.sha256` from [GitHub Releases](https://github.com/Jacob-Dayan/gdrive-syncd/releases), verify the checksum, and install it to `~/.local/bin/gdrive-syncd`:
  ```bash
  sha256sum -c gdrive-syncd-linux-x86_64.tar.gz.sha256
  tar -xzf gdrive-syncd-linux-x86_64.tar.gz
  install -Dm755 gdrive-syncd ~/.local/bin/gdrive-syncd
  ```
  Prebuilt release binaries include compile-time OAuth2 credentials for zero-config setup (subject to Google's unverified-app prompt and 100-user cap).

- **Build from source:** You need `rustc >= 1.91`, `cargo`, and a build-time C compiler (`gcc` or `clang` for bundled SQLite and `ring`). Source builds use pure-Rust TLS (`rustls`) and bundled SQLite (`rusqlite`) with zero runtime dependencies on system OpenSSL or `libsqlite3`, and do **not** embed hardcoded OAuth2 credentials (see [Bring Your Own OAuth2 Client](#8-bring-your-own-oauth2-client)).

  The portable POSIX `sh` installer script works from any Linux shell (`sh`, `bash`, `zsh`, `fish`, etc.):

  ```bash
  ./scripts/install/install-user.sh
  ```

  The installer builds `gdrive-syncd` in release mode, installs it to `~/.local/bin/gdrive-syncd` (respecting `XDG_BIN_HOME`), and installs the `systemd --user` service unit (pass `--enable` to enable and start it right away, or `--no-systemd` to skip the unit).

  Or build and install manually:

  ```bash
  cargo build --release
  install -Dm755 target/release/gdrive-syncd ~/.local/bin/gdrive-syncd
  ```

Make sure `~/.local/bin` is in your `PATH` (if not, the installer prints the exact command to add it):

```bash
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.bashrc
```

### 2. Initialize Your Workspace

```bash
gdrive-syncd init
```

This creates:
- `~/.config/gdrive-syncd/config.toml` - configuration file
- `~/GoogleDrive/` - local sync directory (override with `--sync-dir <PATH>`)
- `~/GoogleDrive/.gdriveignore` - starter ignore file (`*.tmp`)
- `~/.local/share/gdrive-syncd/` - private (`0700`) data directory for `state.db` and `token_cache.json` (override with `--data-dir <PATH>`)

### 3. Authenticate with Google Drive

- **Prebuilt GitHub Release binaries** include compile-time Desktop OAuth2 credentials so you can run `gdrive-syncd auth` immediately without creating a Google Cloud project.
- **Source builds** require either your own Desktop App `credentials.json` (via `--credentials <PATH>` or `~/.config/gdrive-syncd/credentials.json`) or `GDRIVE_SYNCD_CLIENT_ID` / `GDRIVE_SYNCD_CLIENT_SECRET` set during `cargo build --release`. See [Bring Your Own OAuth2 Client](#8-bring-your-own-oauth2-client).

```bash
gdrive-syncd auth
```

1. Copy the printed `https://accounts.google.com/o/oauth2/auth?...` URL into your browser.
2. Sign in and grant access to Google Drive.
   > **Note - Unverified App Prompt:** When using a prebuilt release binary's OAuth client, Google may show a one-time *"Google hasn't verified this app"* screen because the Drive scope is sensitive (and unverified apps are capped at 100 users). Click **Advanced -> Go to gdrive-syncd** to proceed, or follow [Bring Your Own OAuth2 Client](#8-bring-your-own-oauth2-client).
3. Your browser redirects back to `http://localhost:<port>` and `gdrive-syncd` prints your account name and email. Your OAuth2 token cache is saved at `~/.local/share/gdrive-syncd/token_cache.json` with `0600` permissions.

### 4. Start Syncing

Run in the foreground first to watch initial sync progress:

```bash
gdrive-syncd daemon
```

- Press **`Ctrl-C` once** (`SIGINT`) or send `SIGTERM` to shut down cleanly once active transfers stop.
- Press **`Ctrl-C` a second time** to force immediate exit (`130`).

### 5. Run Automatically in the Background (`systemd --user`)

If you installed via `scripts/install/install-user.sh`, the user unit is already installed at `~/.config/systemd/user/gdrive-syncd.service`. Enable and start it (and check that `init`/`auth` are complete) with:

```bash
./scripts/systemd/enable-user.sh

# Or directly with systemctl:
systemctl --user enable --now gdrive-syncd.service
```

*(If you built manually instead of using the installer script, copy `contrib/systemd/gdrive-syncd.service` to `~/.config/systemd/user/gdrive-syncd.service` and run `systemctl --user daemon-reload` first.)*

Check service health and live logs:

```bash
systemctl --user status gdrive-syncd.service
journalctl --user -u gdrive-syncd.service -f
```

Optional - keep syncing even when you are logged out (for servers or background workstations):

```bash
sudo loginctl enable-linger "$USER"
```

### 6. Everyday Commands

```bash
# Check synced file counts, conflicts, errors, and last sync timestamp
gdrive-syncd status

# Run an immediate 3-way reconciliation without keeping a daemon running
gdrive-syncd resync

# Forget the saved remote change token and perform a full inventory rescan
gdrive-syncd resync --full
```

---

## Part 2 - Power Users

### 1. Full CLI Reference

```text
gdrive-syncd [GLOBAL OPTIONS] <COMMAND>
```

**Global options** (can be placed before or after the subcommand):

| Flag | Default | Description |
| --- | --- | --- |
| `--config <PATH>` | `~/.config/gdrive-syncd/config.toml` | Custom TOML config path (supports leading `~`) |
| `--credentials <PATH>` | unset | Custom OAuth2 Desktop App `credentials.json` override (supports leading `~`) |
| `--log-level <LEVEL>` | `info` | Filter level: `trace`, `debug`, `info`, `warn`, `error` (`RUST_LOG` env var overrides this when set) |
| `--journald` | auto under `JOURNAL_STREAM` | Force structured `journald` logging |

> **`journald` auto-detection:** When `JOURNAL_STREAM` is set and `stderr` is not a TTY (such as under `systemd`), `gdrive-syncd` automatically switches to `journald` output. Under an interactive terminal it writes human-readable logs to `stderr` unless `--journald` is passed explicitly.

**Subcommands:**

| Command | Flags | Purpose |
| --- | --- | --- |
| `init` | `--sync-dir <PATH>`, `--data-dir <PATH>`, `--force` | Create config, directories (`0700`), and starter `.gdriveignore` |
| `auth` | - | Run interactive loopback OAuth2 flow, cache tokens (`0600`), and verify via `about.get` |
| `daemon` | - | Run initial reconciliation, start `inotify` watcher, and poll Drive `changes.list` |
| `status` | `--json` | Print sync statistics and any `conflict_paths` / `error_paths` |
| `resync` | `--full` | Run one-shot reconciliation (`--full` clears `start_page_token` first) |

---

### 2. System-Wide & Custom Installation

All helper scripts under `scripts/` are portable POSIX `sh` (`.sh`) scripts and work from any Linux shell (`sh`, `bash`, `zsh`, `fish`, etc.).

#### System-Wide Install (Multi-User Hosts)

`install-system.sh` compiles the release binary **as your normal user first** (preserving your `rustup`/`cargo` toolchain and avoiding root-owned files in `target/`), then elevates via `sudo` or `doas` only to install the binary and system-wide `systemd --user` unit:

```bash
# Default: /usr/local/bin/gdrive-syncd + /usr/local/lib/systemd/user/gdrive-syncd.service
./scripts/install/install-system.sh
```

System installer flags:
- `--prefix <PATH>`: change base prefix (default `/usr/local`, e.g. `--prefix /opt/gdrive-syncd`)
- `--bin-dir <PATH>`: override binary directory (default `<prefix>/bin`)
- `--systemd-dir <PATH>`: override system-wide user unit directory (default `<prefix>/lib/systemd/user`)
- `--skip-build`: install an already-built `target/release/gdrive-syncd`
- `--no-systemd`: skip installing `gdrive-syncd.service`

Once installed system-wide, each user on the machine runs `gdrive-syncd init`, `gdrive-syncd auth`, and enables the service via `./scripts/systemd/enable-user.sh` (or `systemctl --user enable --now gdrive-syncd.service`).

To enable the unit **globally for all users on future logins**, run:

```bash
./scripts/systemd/enable-system.sh
# Optional: --linger-user <USER> to start at boot / keep running after logout
```

#### Customizing Per-User Installs & Enable Scripts

- `install-user.sh`: `--bin-dir <PATH>`, `--systemd-dir <PATH>`, `--enable`, `--skip-build`, `--no-systemd` (rewrites `ExecStart=` automatically when `--bin-dir` differs from `~/.local/bin`)
- `enable-user.sh`: `--unit <NAME>`, `--no-start`, `--linger`, `--skip-checks`
- `enable-system.sh`: `--unit <NAME>`, `--linger-user <USER>` (runs `systemctl --global enable`)

#### Uninstalling & Cleaning Config/Data

All uninstall and clean scripts support `--dry-run` and **never** delete your synced folder (e.g., `~/GoogleDrive`):

```bash
# Uninstall binary + systemd unit (preserves config, state DB, token cache, and synced files)
./scripts/uninstall/uninstall-user.sh
./scripts/uninstall/uninstall-system.sh      # optional: --disable-linger-user <USER>

# Remove config (~/.config/gdrive-syncd) and/or data (~/.local/share/gdrive-syncd)
./scripts/clean/clean-user.sh                # optional: --config-only, --data-only, --yes
./scripts/clean/clean-system.sh --user <USER>  # or --all-users
```

---

### 3. Complete `config.toml` Reference & Tuning

All path fields expand leading `~` automatically (`~` or `~/...`), and XDG environment variables (`XDG_CONFIG_HOME`, `XDG_DATA_HOME`) are honored for defaults.

```toml
# Local directory synchronized with Google Drive
sync_dir = "~/GoogleDrive"

# Google Drive folder ID to treat as root ("root" = entire My Drive)
remote_root_id = "root"

# Optional override path to a Google Cloud Desktop OAuth2 client JSON
# credentials_path = "~/.config/gdrive-syncd/credentials.json"

# Persisted OAuth2 refresh/access token cache (created 0600)
token_cache_path = "~/.local/share/gdrive-syncd/token_cache.json"

# SQLite WAL state database path
db_path = "~/.local/share/gdrive-syncd/state.db"

# inotify event coalescing window (must be > 0)
debounce_ms = 500

# Echo suppression window after Cloud -> Local writes
# INVARIANT: must be strictly greater than debounce_ms
in_flight_cooldown_ms = 2000

# Remote changes.list polling interval in seconds (must be >= 1)
poll_interval_secs = 15

# true = move local deletions to Drive Trash; false = delete permanently
trash_on_delete = true

# Files larger than this threshold (bytes) use resumable uploads (default 5 MiB)
resumable_upload_threshold_bytes = 5242880

# How Google Workspace native docs are handled: "skip" (default) or "export"
workspace_docs_mode = "skip"

# Retry policy for HTTP 429, 5xx, and transient network errors
max_retries = 5
initial_backoff_ms = 500
max_backoff_secs = 60

# Extra .gitignore-style exclusions evaluated alongside <sync_dir>/.gdriveignore
extra_ignore_patterns = []
```

#### Tuning Recipes

- **Low-latency active editing (fast local -> remote & quick remote polling):**
  ```toml
  debounce_ms = 250
  in_flight_cooldown_ms = 1200
  poll_interval_secs = 5
  ```
- **Low battery / low bandwidth / quiet server mode:**
  ```toml
  debounce_ms = 1500
  in_flight_cooldown_ms = 3000
  poll_interval_secs = 60
  ```
- **Unstable connections / large media archives:**
  ```toml
  resumable_upload_threshold_bytes = 2097152 # 2 MiB
  max_retries = 8
  initial_backoff_ms = 1000
  max_backoff_secs = 120
  ```
- **Strict validation invariants:** `debounce_ms > 0`, `in_flight_cooldown_ms > debounce_ms`, `poll_interval_secs >= 1`, `initial_backoff_ms > 0`, `max_backoff_secs > 0`, and non-empty `sync_dir` / `remote_root_id`.

> **Deletion Warning:** Setting `trash_on_delete = false` permanently deletes remote files when deleted locally instead of moving them to Drive Trash. Keep `true` unless you explicitly want irreversible deletes.

---

### 4. Syncing Only a Specific Google Drive Subfolder

To sync a single Drive folder instead of all of My Drive:

1. Open the folder in Google Drive in your browser and copy the folder ID from the URL:
   `https://drive.google.com/drive/folders/<FOLDER_ID>`
2. Set `remote_root_id` in `~/.config/gdrive-syncd/config.toml`:
   ```toml
   remote_root_id = "<FOLDER_ID>"
   ```
3. Run `gdrive-syncd resync --full` (or start `gdrive-syncd daemon` on a fresh DB).

Inventory discovery uses a **root-scoped batched BFS** downward from `remote_root_id`, so items outside that folder (including unrelated Shared-with-me clutter) are never pulled or scanned.

---

### 5. Multiple Accounts & Isolated Profiles

Each profile only needs its own `--config`, `--sync-dir`, and `--data-dir` (or separate `XDG_CONFIG_HOME` / `XDG_DATA_HOME` directories):

```bash
# Profile 1: Personal (defaults)
gdrive-syncd init
gdrive-syncd auth

# Profile 2: Work account
gdrive-syncd --config ~/.config/gdrive-syncd/work.toml init \
  --sync-dir ~/GoogleDrive-Work \
  --data-dir ~/.local/share/gdrive-syncd-work

gdrive-syncd --config ~/.config/gdrive-syncd/work.toml auth
gdrive-syncd --config ~/.config/gdrive-syncd/work.toml status
```

To run multiple profiles under `systemd --user`, create a template unit `~/.config/systemd/user/gdrive-syncd@.service`:

```ini
[Unit]
Description=gdrive-syncd profile %i
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=%h/.local/bin/gdrive-syncd --config %h/.config/gdrive-syncd/%i.toml daemon --journald
Restart=on-failure
RestartSec=10
StandardOutput=journal
StandardError=journal
Environment=RUST_LOG=info
NoNewPrivileges=yes

[Install]
WantedBy=default.target
```

Then enable per profile:

```bash
systemctl --user daemon-reload
systemctl --user enable --now gdrive-syncd@work.service
journalctl --user -u gdrive-syncd@work.service -f
```

For completely sandboxed environments (e.g., testing or CI), `gdrive-syncd` also respects standard XDG environment variables:

```bash
XDG_CONFIG_HOME=/path/to/cfg XDG_DATA_HOME=/path/to/data gdrive-syncd init --sync-dir /path/to/sync
```

---

### 6. Headless / SSH Server Setup

`gdrive-syncd auth` binds a local loopback HTTP listener (`http://localhost:<port>`) and does not require a browser or X11/Wayland session on the remote host:

1. On the remote server, run:
   ```bash
   gdrive-syncd auth
   ```
2. `gdrive-syncd` prints both the authorization URL and a ready-to-run SSH port-forward command:
   ```text
   If running on a headless/SSH machine, forward the callback port from your local machine:
     ssh -L <PORT>:127.0.0.1:<PORT> <user>@<host>
   ```
3. On your local workstation, open a second terminal and run that `ssh -L ...` command.
4. Open the printed `https://accounts.google.com/o/oauth2/auth?...` URL in your local browser and approve access. Google redirects to `http://localhost:<PORT>`, which tunnels directly to `gdrive-syncd auth` on the server.
5. Enable user linger on the server so `systemd --user` persists after SSH disconnect:
   ```bash
   sudo loginctl enable-linger "$USER"
   ```

---

### 7. Ignore Rules (`.gdriveignore` & `extra_ignore_patterns`)

`gdrive-syncd` evaluates ignore rules from two places:
- `<sync_dir>/.gdriveignore` (reloaded dynamically when modified)
- `extra_ignore_patterns` in `config.toml`

Both use standard `.gitignore` glob semantics, including directory patterns (`dir/`) and negations (`!keep.tmp`).

**Built-in exclusions always applied (no config needed):**
- Atomic staging files: `.gdrive-syncd-tmp-*`
- The ignore file itself: `.gdriveignore`
- Editor swap/backup/probe files: `*.swp`, `*.swo`, `*.swn`, `*~`, `.#*`, `#*#`, `4913`
- OS metadata files: `.DS_Store`, `Thumbs.db`

**Example power-user `<sync_dir>/.gdriveignore`:**

```gitignore
# Build artifacts & package caches (also saves inotify watches)
node_modules/
target/
.venv/
__pycache__/
*.pyc
*.o

# Version control & large disk images
.git/
*.iso
*.qcow2

# Temporary files, with an explicit exception
*.tmp
!important.tmp
```

> **Tip:** `gdrive-syncd` walks `sync_dir` using `IgnoreMatcher`, so ignoring heavy trees like `node_modules/` or `target/` both prevents unwanted uploads and reduces local directory scan overhead. (Note: `notify` still installs recursive kernel watches across `sync_dir`, so raise `fs.inotify.max_user_watches` if your tree has very many subdirectories.)

---

### 8. Bring Your Own OAuth2 Client

Source builds require your own OAuth2 Desktop App credentials (unless you download a prebuilt GitHub Release binary or bake them in at compile time). You can also supply your own credentials to get dedicated Google Drive API quota or bypass the 100-user unverified-app cap on prebuilt release binaries.

#### Credential Resolution Precedence

`gdrive-syncd` checks credential sources in this exact order:
1. `--credentials <PATH>` CLI flag or `credentials_path` in `config.toml` *(errors if missing or invalid)*
2. `~/.config/gdrive-syncd/credentials.json` *(used automatically if present; errors if malformed)*
3. Compile-time environment variables `GDRIVE_SYNCD_CLIENT_ID` and `GDRIVE_SYNCD_CLIENT_SECRET` *(baked into official GitHub Release binaries, or when both are set during `cargo build`)*

If none of these sources provide credentials, `gdrive-syncd auth` fails with an actionable configuration error.

#### Creating Your Own `credentials.json`

1. In the [Google Cloud Console](https://console.cloud.google.com/), create a project and enable the **Google Drive API**.
2. Configure **Google Auth Platform -> Branding / OAuth consent screen** (External) and add scope:
   `https://www.googleapis.com/auth/drive`
3. **Critical - Switch Publishing Status to `In Production`:**
   > Apps left in **Testing** issue refresh tokens that **expire every 7 days**. Go to **Audience** (or **OAuth consent screen -> Publishing status**) and click **Publish App** so your personal refresh token stays long-lived.
4. Create **Credentials -> OAuth client ID -> Desktop app**, download the JSON, and lock down permissions:
   ```bash
   install -Dm600 ~/Downloads/client_secret_*.json ~/.config/gdrive-syncd/credentials.json
   ```
5. Re-authenticate so `token_cache.json` is minted under your own client:
   ```bash
   rm -f ~/.local/share/gdrive-syncd/token_cache.json
   gdrive-syncd auth
   ```

#### Baking Custom Credentials into Your Own Binary

```bash
GDRIVE_SYNCD_CLIENT_ID="your-id.apps.googleusercontent.com" \
GDRIVE_SYNCD_CLIENT_SECRET="your-secret" \
cargo build --release
```

---

### 9. Google Workspace Native Documents (`workspace_docs_mode`)

By default (`workspace_docs_mode = "skip"`), Google Docs/Sheets/Slides/Drawings/Forms/Shortcuts are skipped cleanly without crashing or creating broken placeholders.

To keep local read-only copies of supported Workspace documents, set:

```toml
workspace_docs_mode = "export"
```

| Google Workspace MIME Type | Local Export Format |
| --- | --- |
| Google Docs (`application/vnd.google-apps.document`) | `.docx` |
| Google Sheets (`application/vnd.google-apps.spreadsheet`) | `.xlsx` |
| Google Slides (`application/vnd.google-apps.presentation`) | `.pptx` |
| Google Drawings (`application/vnd.google-apps.drawing`) | `.png` |
| Other native types (Forms, Shortcuts, Sites, etc.) | Skipped |

> **Important:** Exported Workspace files are **read-only snapshots** (`files.export` produces Office/PNG bytes whose content cannot be losslessly round-tripped back into native Google Docs format).

---

### 10. Conflicts, Duplicate Filenames & Data Safety

- **3-Way Conflict Preservation:** If both the local file and remote file changed independently since the last synced MD5 (`local_md5 != stored_md5 && remote_md5 != stored_md5 && local_md5 != remote_md5`), `gdrive-syncd` renames your local file to:
  ```text
  <stem>.conflict-<YYYYMMDD-HHMMSS>.<ext>
  ```
  (with `-1`, `-2`, ... appended if needed) before downloading the remote version, preserving both copies.
- **Remote Trash Protection:** If a file is trashed or deleted remotely while you have uncommitted local modifications (`local_md5 != stored_md5`), `gdrive-syncd` preserves your local changes instead of deleting them.
- **Duplicate Remote Names:** Google Drive allows multiple files with the same name in one folder. `gdrive-syncd` resolves duplicate paths deterministically so files do not overwrite each other locally.
- **Atomic Integrity:** Every download streams through a buffered (`256 KiB`) same-filesystem temp file (`.gdrive-syncd-tmp-*`), verifies its streamed MD5 against remote metadata (when available), preserves `remote_mtime`, and persists atomically under `InFlightGuard` so downloads never echo back as uploads.

---

### 11. Automation, Logging & Diagnostics

**Machine-readable status (`status --json`)** prints a JSON object with `total_files`, `total_dirs`, `synced`, `pending_upload`, `pending_download`, `conflicts`, `errors`, `start_page_token`, `root_folder_id`, `last_sync_at`, `conflict_paths`, and `error_paths`:

```bash
# Quick health check for scripts or status bars
gdrive-syncd status --json | jq '{synced, pending_up: .pending_upload, pending_down: .pending_download, conflicts, errors, last_sync_at}'

# Fail a monitoring check if any conflicts or errors exist
gdrive-syncd status --json | jq -e '.conflicts == 0 and .errors == 0' >/dev/null
```

**Granular debug logging:**

```bash
# Debug everything in gdrive-syncd while keeping noisy dependency crates at warn
RUST_LOG=warn,gdrive_syncd=debug gdrive-syncd daemon

# Or use the built-in CLI flag
gdrive-syncd --log-level debug daemon
```

**Inspecting systemd logs:**

```bash
journalctl --user -u gdrive-syncd.service -n 100 --no-pager
journalctl --user -u gdrive-syncd.service -p warning --since today
```

---

### 12. Troubleshooting Cheatsheet

| Symptom | Cause | Fix |
| --- | --- | --- |
| `not initialized: config file not found` | Command run before `init` | Run `gdrive-syncd init` (include `--config <PATH>` if using a custom config) |
| `ENOSPC` / watcher startup error | Linux `inotify` watch limit exhausted | Ignore large build/cache trees in `.gdriveignore` or increase kernel limit:<br>`echo "fs.inotify.max_user_watches=524288" \| sudo tee /etc/sysctl.d/99-gdrive-syncd.conf && sudo sysctl --system` |
| Auth expires every 7 days (custom client) | OAuth app left in **Testing** mode | Switch Google Auth Platform publishing status to **In Production**, then delete `token_cache.json` and re-run `gdrive-syncd auth` |
| Switching Google accounts | `token_cache.json` and `state.db` belong to the previous account | Stop daemon, remove `token_cache.json` and `state.db`, then run `gdrive-syncd auth` and `gdrive-syncd resync --full` |
| Local/remote drift after offline bulk edits | Interrupted run or missed remote page token | Run `gdrive-syncd resync` (or `gdrive-syncd resync --full` for a clean remote traversal) |
| Build fails compiling `ring` or `libsqlite3-sys` | Missing C compiler | Install `gcc` or `clang` (`build-essential` on Debian/Ubuntu, `base-devel` on Arch, `@development-tools` on Fedora) |
