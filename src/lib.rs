//! `gdrive-syncd`: lightweight, fault-tolerant, bidirectional Google Drive sync daemon for Linux.
//!
//! ## Architecture Overview
//! - [`config`] & [`ignore_rules`]: XDG-aware configuration, tilde expansion, and `.gdriveignore` matching.
//! - [`auth`] & [`drive_client`]: Pure-Rust `rustls` OAuth2 authentication and async [`drive_client::DriveBackend`] trait.
//! - [`db`]: Asynchronous WAL-mode SQLite state store backed by `spawn_blocking`.
//! - [`watcher`]: Recursive `inotify` debounced watcher and RAII [`watcher::InFlightGuard`] loop suppressor.
//! - [`sync_engine`]: 3-way reconciliation, Local -> Cloud event handling, Cloud -> Local `changes.list` polling, and conflict preservation.
//! - [`cli`]: `clap` subcommand handlers (`init`, `auth`, `daemon`, `status`, `resync`).

#![warn(missing_docs)]

pub mod auth;
pub mod cli;
pub mod config;
pub mod db;
pub mod drive_client;
pub mod error;
pub mod hash;
pub mod ignore_rules;
pub mod sync_engine;
pub mod watcher;
