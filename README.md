# `gdrive-syncd`

A lightweight, fault-tolerant, bidirectional Google Drive sync daemon for Linux written in Rust.

## Features

- **Bidirectional Sync:** Real-time Local -> Cloud syncing via Linux `inotify` and periodic Cloud -> Local polling via Google Drive `changes.list` (`pageToken`), scoped downward from `remote_root_id`.
- **Loop Prevention & Data Integrity:** Combines an `in_flight` cooldown guard (`in_flight_cooldown_ms > debounce_ms`) with streaming 64 KiB MD5 checks and atomic same-filesystem `tempfile` downloads that preserve `remote_mtime`.
- **Resumable Uploads & Retries:** Switches to Drive resumable uploads above `resumable_upload_threshold_bytes` (default 5 MiB) and retries transient `429`, `5xx`, and network errors with exponential backoff.
- **Deterministic Conflict Safety:** Preserves divergent local edits as `<stem>.conflict-<YYYYMMDD-HHMMSS>.<ext>` before pulling remote changes, never discards dirty local edits when a file is remotely trashed, and defaults local deletions to Drive Trash.
- **Self-Contained Binary:** Pure-Rust TLS (`rustls` + `ring`) and bundled SQLite WAL (`rusqlite` `bundled`), with zero runtime dependency on host OpenSSL or `libsqlite3`.
- **Linux & Edge-Case Ready:** Supports `.gdriveignore` rules, built-in temp/swap exclusions, duplicate remote filename disambiguation, Google Workspace `skip`/`export` modes, and auto-detected `systemd` `journald` logging.

---

## Installation

### Prerequisites

- **Rust toolchain:** `rustc >= 1.91` and `cargo`
- **Build-time C compiler:** `gcc` or `clang` (for compiling bundled SQLite and `ring`)

### Installer Scripts (Recommended)

Choose the installer matching your scope and shell (`install-user.*` or `install-system.*` for POSIX `sh`, `fish`, or `pwsh`):

```bash
# Per-user install -> ~/.local/bin/gdrive-syncd + ~/.config/systemd/user/gdrive-syncd.service
./scripts/install/install-user.sh

# System-wide install -> /usr/local/bin/gdrive-syncd + /usr/local/lib/systemd/user/gdrive-syncd.service
# Builds as your user first, then elevates via sudo/doas only for installing files
./scripts/install/install-system.sh
```

Equivalent `.fish` and `.ps1` scripts are available in `scripts/install/`. Run any installer with `--help` (`-Help` for `.ps1`) for custom prefixes, `--skip-build`, `--no-systemd`, or `--enable`.

To remove `gdrive-syncd` or clear config/state data (without deleting synced files), use `scripts/uninstall/uninstall-{user,system}.{sh,fish,ps1}` and `scripts/clean/clean-{user,system}.{sh,fish,ps1}`.

### Manual Build

```bash
cargo build --release
install -Dm755 target/release/gdrive-syncd ~/.local/bin/gdrive-syncd
```

Ensure `~/.local/bin` is on your `PATH`.

---

## Quick Start

`gdrive-syncd` ships with an embedded Desktop OAuth2 client so you can initialize and authenticate immediately without creating a Google Cloud Console project:

```bash
# 1. Create ~/.config/gdrive-syncd/config.toml, ~/GoogleDrive, and starter .gdriveignore
gdrive-syncd init

# 2. Authenticate via browser (or SSH port-forwarding on headless hosts)
gdrive-syncd auth

# 3. Run in the foreground, or enable the systemd --user daemon on login
gdrive-syncd daemon
./scripts/systemd/enable-user.sh        # also .fish / .ps1 (add --linger to run after logout)
# Or enable globally for all users on the machine (after install-system.*):
# ./scripts/systemd/enable-system.sh    # also .fish / .ps1 (add --linger-user <USER>)
```

> **Unverified App Prompt & Custom OAuth Client:** Using the built-in client may show Google's one-time *"Google hasn't verified this app"* screen (`Advanced -> Go to gdrive-syncd`). You can optionally supply your own Desktop App `credentials.json` (`--credentials` or `~/.config/gdrive-syncd/credentials.json`) or compile-time `GDRIVE_SYNCD_CLIENT_ID` / `GDRIVE_SYNCD_CLIENT_SECRET`; custom Google Cloud apps should be published **In Production** to prevent 7-day refresh token expiration. See [QUICK-START.md](QUICK-START.md) for the step-by-step walkthrough.

---

## CLI & Default Paths

| Command / Option | Purpose |
| --- | --- |
| `gdrive-syncd init [--sync-dir PATH] [--data-dir PATH] [--force]` | Create configuration, directories (`0700`), and starter `.gdriveignore` |
| `gdrive-syncd auth` | Run OAuth2 consent flow, cache token (`0600`), and verify account |
| `gdrive-syncd daemon` | Run initial 3-way reconciliation, `inotify` watcher, and `changes.list` poller |
| `gdrive-syncd status [--json]` | Display sync statistics, conflicts, and errors |
| `gdrive-syncd resync [--full]` | Run one-shot reconciliation (`--full` clears `start_page_token`) |
| `--config <PATH>` / `--credentials <PATH>` | Override `config.toml` or OAuth2 `credentials.json` path (global) |
| `--log-level <LEVEL>` / `--journald` | Set log filter (`RUST_LOG` overrides) or force `journald` (auto-enabled when `JOURNAL_STREAM` is set and stderr is not a TTY) |

Default XDG locations:
- **Config:** `~/.config/gdrive-syncd/config.toml`
- **Sync directory:** `~/GoogleDrive`
- **State DB & token cache:** `~/.local/share/gdrive-syncd/state.db` and `token_cache.json`

For the full **New-User & Power-User Guide**—covering all 15 `config.toml` keys and tuning profiles, `remote_root_id` subfolder sync, multi-account `systemd` templates, headless SSH forwarding, `.gdriveignore` rules, Workspace `export` mode, `status --json` automation, and troubleshooting—read **[QUICK-START.md](QUICK-START.md)**.

---

## Development & Verification

All unit and integration tests run offline against `MockDriveBackend` and `tempfile` directories:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps
cargo test --all-targets
```

## License

MIT
