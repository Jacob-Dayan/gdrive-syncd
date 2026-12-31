//! Entrypoint for the `gdrive-syncd` binary.

use std::io::IsTerminal;

use anyhow::Result;
use clap::Parser;
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use gdrive_syncd::cli::{Cli, execute_command};

#[allow(deprecated)]
fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn should_use_journald(
    force_journald: bool,
    has_journal_stream: bool,
    stderr_is_terminal: bool,
) -> bool {
    force_journald || (has_journal_stream && !stderr_is_terminal)
}

fn init_tracing(log_level: &str, force_journald: bool) {
    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(log_level));

    let use_journald = should_use_journald(
        force_journald,
        std::env::var_os("JOURNAL_STREAM").is_some(),
        std::io::stderr().is_terminal(),
    );
    if use_journald {
        match tracing_journald::layer() {
            Ok(journald_layer) => {
                tracing_subscriber::registry()
                    .with(env_filter)
                    .with(journald_layer)
                    .init();
                return;
            }
            Err(err) => {
                eprintln!("warning: journald unavailable ({err}), falling back to stderr logger");
            }
        }
    }

    tracing_subscriber::registry()
        .with(env_filter)
        .with(tracing_subscriber::fmt::layer().with_target(false))
        .init();
}

fn spawn_shutdown_handler(cancel: CancellationToken) {
    tokio::spawn(async move {
        let ctrl_c = tokio::signal::ctrl_c();
        let mut sigterm = match signal(SignalKind::terminate()) {
            Ok(s) => Some(s),
            Err(err) => {
                tracing::warn!(error = %err, "failed to register SIGTERM handler");
                None
            }
        };

        tokio::select! {
            _ = ctrl_c => {
                tracing::info!("received SIGINT; shutting down (press Ctrl-C again to force exit)");
            }
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                tracing::info!("received SIGTERM; shutting down");
            }
        }
        cancel.cancel();

        if tokio::signal::ctrl_c().await.is_ok() {
            tracing::warn!("received second SIGINT; forcing exit");
            std::process::exit(130);
        }
    });
}

#[tokio::main]
async fn main() -> Result<()> {
    install_crypto_provider();
    let cli = Cli::parse();
    init_tracing(&cli.log_level, cli.journald);

    let cancel = CancellationToken::new();
    spawn_shutdown_handler(cancel.clone());

    match execute_command(cli, cancel).await {
        Ok(()) => Ok(()),
        Err(gdrive_syncd::error::SyncError::Cancelled) => {
            tracing::info!("operation cancelled");
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::should_use_journald;

    #[test]
    fn journald_selection_respects_tty_and_explicit_flag() {
        assert!(should_use_journald(true, false, true));
        assert!(!should_use_journald(false, true, true));
        assert!(should_use_journald(false, true, false));
        assert!(!should_use_journald(false, false, false));
    }
}
