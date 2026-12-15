# `gdrive-syncd`

A lightweight, fault-tolerant, bidirectional Google Drive sync daemon for Linux written in Rust.

## Features

- **Bidirectional Sync:** Real-time Local -> Cloud sync via Linux `inotify` (`notify-debouncer-mini`) and periodic Cloud -> Local polling via Google Drive `changes.list` (`pageToken`).
- **Loop Prevention:** Combines an RAII `in_flight` path guard (cooldown exceeding the debounce window) with streaming 64 KiB MD5 verification so Cloud -> Local writes never bounce back as uploads.
- **Atomic Downloads & Integrity Checks:** Streams downloads to same-filesystem temp files (`.gdrive-syncd-tmp-*`), verifies MD5 checksums, preserves `remote_mtime`, and atomically renames into place.
- **Resumable Uploads:** Automatically switches to Drive's resumable upload protocol above `resumable_upload_threshold_bytes` (default 5 MiB).
- **Deterministic Conflict Resolution:** Preserves both versions by renaming divergent local files to `<stem>.conflict-<YYYYMMDD-HHMMSS>.<ext>` before pulling the remote version, and never discards uncommitted local edits when a file is remotely trashed.
- **WAL SQLite State Store:** Asynchronous `rusqlite` wrapper executing all database and hashing I/O in `tokio::task::spawn_blocking` so Tokio workers never block.
- **Pure-Rust TLS & OAuth2:** Uses `rustls` (`google-drive3` + `yup-oauth2` `InstalledFlowAuthenticator` with `HTTPRedirect`) and secures cached tokens with `0600` permissions.
- **Edge-Case Handling:** Supports `.gdriveignore` glob rules + built-in editor swap/temp exclusions, deterministic duplicate remote filename disambiguation, Google Workspace native document `skip` / `export` modes, and exponential backoff on `429`/`5xx`/network errors.

---

## Installation

### Build Prerequisites

- **Rust toolchain:** `rustc >= 1.91` and `cargo`
- **Build-time C compiler:** `gcc` or `clang` (`cc`) to compile bundled SQLite and `ring`

The resulting release binary is self-contained (pure-Rust `rustls` TLS and bundled SQLite) and has **zero** runtime shared-library dependencies on OpenSSL or system `libsqlite3`.

### Build from Source

```bash
cargo build --release
install -Dm755 target/release/gdrive-syncd ~/.local/bin/gdrive-syncd
```

Ensure `~/.local/bin` is on your `PATH`.

---

## Quick Start & CLI Usage

`gdrive-syncd` ships with an embedded Google Drive Desktop OAuth2 client so you can initialize and authenticate immediately without setting up a Google Cloud project:

### 1. Initialize Configuration

```bash
gdrive-syncd init
```

Optional flags:
- `--sync-dir <PATH>`: custom local sync folder (default `~/GoogleDrive`)
- `--data-dir <PATH>`: custom directory for `state.db` and `token_cache.json` (default `~/.local/share/gdrive-syncd`)
- `--force`: overwrite an existing `config.toml`

### 2. Authenticate with Google Drive

```bash
gdrive-syncd auth
```

This prints the Google OAuth2 consent URL, listens on a local `HTTPRedirect` callback port, caches the refresh token at `~/.local/share/gdrive-syncd/token_cache.json` with `0600` permissions, and verifies access via `about.get`.

> **Unverified App Consent Prompt:** Because the built-in client requests the sensitive Google Drive scope (`https://www.googleapis.com/auth/drive`), external users authenticating against the default client may see Google's one-time *"Google hasn't verified this app"* screen due to Google's 100-user unverified sensitive-scope cap. Click **Advanced -> Go to gdrive-syncd** to proceed (or bring your own OAuth client below).

> **Headless / SSH Machines:** If the machine has no local browser, `gdrive-syncd auth` prints the bound callback port along with an SSH tunnel command (`ssh -L <port>:127.0.0.1:<port> <user>@<host>`). Run that tunnel from your local workstation and open the printed URL in your local browser.

### 3. Run the Daemon or One-Shot Commands

```bash
# Run continuously in foreground
gdrive-syncd daemon

# Inspect sync statistics (or machine-readable JSON)
gdrive-syncd status
gdrive-syncd status --json

# Trigger a manual 3-way reconciliation
gdrive-syncd resync

# Reset saved Drive change pageToken and perform a full resync
gdrive-syncd resync --full
```

Global flags:
- `--config <PATH>`: use a custom `config.toml`
- `--credentials <PATH>`: override the OAuth2 client with a custom `credentials.json` file
- `--log-level <LEVEL>`: `trace`, `debug`, `info` (default), `warn`, `error`
- `--journald`: emit logs directly to systemd journald (auto-enabled when `JOURNAL_STREAM` is set)

---

## Optional: Bring Your Own OAuth Client (Custom Quota)

If you hit the 100-user unverified cap on the default client or want dedicated API quota, you can supply your own Google Cloud Console Desktop App credentials.

### Credential Resolution Precedence

`gdrive-syncd` resolves the OAuth2 client in this order:
1. Explicit `--credentials <PATH>` CLI flag or `credentials_path` in `config.toml` (errors if missing or malformed)
2. `~/.config/gdrive-syncd/credentials.json` if present on disk (errors if malformed)
3. Compile-time `GDRIVE_SYNCD_CLIENT_ID` and `GDRIVE_SYNCD_CLIENT_SECRET` environment variables (if both are set during `cargo build`)
4. Built-in default Desktop App OAuth2 client

### Creating Your Own `credentials.json`

1. Open the [Google Cloud Console](https://console.cloud.google.com/) and create a new project (e.g., `gdrive-syncd-personal`).
2. Navigate to **APIs & Services -> Library**, search for **Google Drive API**, and click **Enable**.
3. Navigate to **Google Auth Platform -> Branding / OAuth consent screen**:
   - Choose **External** user type (unless using Google Workspace internal-only).
   - Fill in the App name (e.g., `gdrive-syncd`), user support email, and developer contact email.
   - Under **Data Access / Scopes**, add `https://www.googleapis.com/auth/drive`.
4. **IMPORTANT — Prevent 7-Day Token Expiration:**
   > **Warning:** Apps left in **Testing** publishing status issue OAuth2 refresh tokens that **expire after 7 days**, forcing weekly re-authentication.
   >
   > Go to **Google Auth Platform -> Audience** (or **OAuth consent screen -> Publishing status**) and click **Publish App** to switch the status from **Testing** to **In Production**. (For personal single-user use, you can click through Google's "Unverified app -> Advanced -> Go to ..." warning once during `gdrive-syncd auth`; your refresh token will remain long-lived.)
5. Navigate to **APIs & Services -> Credentials -> Create Credentials -> OAuth client ID**:
   - Set **Application type** to **Desktop app**.
   - Name it (e.g., `gdrive-syncd-linux`) and click **Create**.
   - Download the client JSON file and save it as `~/.config/gdrive-syncd/credentials.json` (or pass `--credentials <PATH>`), then restrict permissions:
     ```bash
     chmod 600 ~/.config/gdrive-syncd/credentials.json
     ```

---

## Configuration (`~/.config/gdrive-syncd/config.toml`)

| Key | Default | Description |
| --- | --- | --- |
| `sync_dir` | `~/GoogleDrive` | Local directory synced with Drive |
| `remote_root_id` | `"root"` | Drive folder ID (`"root"` for My Drive) |
| `credentials_path` | unset (optional) | Optional override path to Google OAuth2 Desktop App JSON |
| `token_cache_path` | `~/.local/share/gdrive-syncd/token_cache.json` | Persisted OAuth2 token cache |
| `db_path` | `~/.local/share/gdrive-syncd/state.db` | SQLite WAL state database |
| `debounce_ms` | `500` | `inotify` debounce window in ms |
| `in_flight_cooldown_ms` | `2000` | Echo suppression cooldown (must exceed `debounce_ms`) |
| `poll_interval_secs` | `15` | Seconds between `changes.list` polls |
| `trash_on_delete` | `true` | Move deleted files to Drive Trash (`false` deletes permanently) |
| `resumable_upload_threshold_bytes` | `5242880` | Resumable upload threshold (5 MiB) |
| `workspace_docs_mode` | `"skip"` | `"skip"` or `"export"` (read-only `.docx`/`.xlsx`/`.pptx`/`.png`) |
| `max_retries` | `5` | Max retries for `429`, `5xx`, and network errors |
| `initial_backoff_ms` | `500` | Initial exponential backoff in ms |
| `max_backoff_secs` | `60` | Maximum exponential backoff cap in seconds |
| `extra_ignore_patterns` | `[]` | Extra `.gitignore`-style patterns |

### `.gdriveignore` & Built-in Exclusions

Create `<sync_dir>/.gdriveignore` using standard `.gitignore` glob syntax (including `!` negations and `dir/` rules). `gdrive-syncd` also always ignores internal staging files (`.gdrive-syncd-tmp-*`), `.gdriveignore` itself, and common editor swap/temp files (`*.swp`, `*.swo`, `*.swn`, `*~`, `.#*`, `#*#`, `4913`, `.DS_Store`, `Thumbs.db`).

---

## `systemd --user` Setup

Install and enable the user service unit from `contrib/systemd/gdrive-syncd.service`:

```bash
mkdir -p ~/.config/systemd/user
cp contrib/systemd/gdrive-syncd.service ~/.config/systemd/user/gdrive-syncd.service
systemctl --user daemon-reload
systemctl --user enable --now gdrive-syncd.service
```

Check status and live logs:

```bash
systemctl --user status gdrive-syncd.service
journalctl --user -u gdrive-syncd.service -f
```

To keep the user daemon running after logout / across reboots:

```bash
sudo loginctl enable-linger "$USER"
```

### `inotify` Watch Limits

For very large directory trees, Linux's default `fs.inotify.max_user_watches` limit may be exhausted (`ENOSPC`). Exclude heavy dependency/build directories in `.gdriveignore` or raise the kernel watch limit:

```bash
sudo sysctl -w fs.inotify.max_user_watches=524288
```

---

## Running the Offline Test Suite

All unit and integration tests run deterministically offline against `MockDriveBackend` and `tempfile` directories:

```bash
cargo check --all-targets
cargo clippy --all-targets -- -D warnings
cargo test
```
