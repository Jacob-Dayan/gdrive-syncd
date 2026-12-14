//! `gdrive-syncd`: lightweight, fault-tolerant, bidirectional Google Drive sync daemon for Linux.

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
