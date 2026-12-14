//! Entrypoint for the `gdrive-syncd` binary.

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

fn init_tracing(log_level: &str, force_journald: bool) {
    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(log_level));

    let use_journald = force_journald || std::env::var_os("JOURNAL_STREAM").is_some();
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
                tracing::info!("received SIGINT");
            }
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                tracing::info!("received SIGTERM");
            }
        }
        cancel.cancel();
    });
}

#[tokio::main]
async fn main() -> Result<()> {
    install_crypto_provider();
    let cli = Cli::parse();
    init_tracing(&cli.log_level, cli.journald);

    let cancel = CancellationToken::new();
    spawn_shutdown_handler(cancel.clone());

    execute_command(cli, cancel).await?;
    Ok(())
}
