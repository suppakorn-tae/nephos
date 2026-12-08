//! The server binary: wires everything.
//!
//! - `nephos serve` (the default command) starts the process for
//!   `NEPHOS_ROLE=all|api|worker` (AD-01), reading the environment described
//!   in `docs/architecture.md` §Configuration;
//! - `nephos openapi` prints the OpenAPI 3.1 document as JSON and exits
//!   without reading any configuration or touching a database.

use anyhow::Context;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use nephos_api::resources::{KindSpecs, SubnetSpecStore, VmSpecStore, VpcSpecStore};
use nephos_api::{AppState, Config, Role};
use nephos_store::Database;
use tokio::net::TcpListener;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

/// Nephos: an on-premise cloud on Proxmox VE.
#[derive(Debug, Parser)]
#[command(name = "nephos", version, about, long_about = None)]
struct Cli {
    /// What to run; without a command, `serve`.
    #[command(subcommand)]
    command: Option<Command>,
}

/// The commands `nephos` understands.
#[derive(Debug, Subcommand)]
enum Command {
    /// Start the server (the default command).
    ///
    /// `NEPHOS_ROLE` selects what runs: `all` (the API now, the engine later),
    /// `api`, or `worker`. Every role needs `NEPHOS_DATABASE_URL`.
    Serve,
    /// Print the OpenAPI 3.1 document as JSON and exit.
    ///
    /// Reads no configuration and needs no database.
    Openapi,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match Cli::parse().command.unwrap_or(Command::Serve) {
        Command::Serve => serve().await,
        Command::Openapi => {
            let document = nephos_api::openapi()
                .to_pretty_json()
                .context("serialize the OpenAPI document")?;
            // stdout carries only the document; the command's output is a file.
            println!("{document}");
            Ok(())
        }
    }
}

/// Starts the process for the configured role and runs until SIGINT or
/// SIGTERM, then shuts down gracefully and exits 0.
async fn serve() -> anyhow::Result<()> {
    init_tracing()?;
    let config = Config::from_env()?;

    info!(
        version = env!("CARGO_PKG_VERSION"),
        role = config.role.as_str(),
        workers = config.workers,
        "starting nephos"
    );

    let db = Database::connect(&config.database_url)
        .await
        .context("connect to PostgreSQL; check NEPHOS_DATABASE_URL")?;

    match config.role {
        Role::All | Role::Api => {
            // AUTH-01: on the very first start there is nobody who can sign
            // in, so an administrator is created from NEPHOS_BOOTSTRAP_ADMIN
            // and its password is printed here, once. Does nothing once an
            // admin exists.
            if let Some(bootstrap) =
                nephos_api::auth::bootstrap_admin(db.pool(), config.bootstrap_admin.as_deref())
                    .await
                    .context("create the first administrator from NEPHOS_BOOTSTRAP_ADMIN")?
            {
                println!(
                    "NEPHOS_BOOTSTRAP_ADMIN: created the first administrator {:?}.",
                    bootstrap.username
                );
                println!("One-time password: {}", bootstrap.password.expose());
                println!(
                    "This password is not stored and will not be shown again; \
                     unset NEPHOS_BOOTSTRAP_ADMIN now."
                );
            }

            let listener = TcpListener::bind(config.listen)
                .await
                .with_context(|| format!("bind {} (from NEPHOS_LISTEN)", config.listen))?;
            info!(
                listen = %config.listen,
                role = config.role.as_str(),
                "HTTP API listening"
            );
            // Generic create and PATCH need one spec store per kind
            // (#21, #177, #188).
            let kind_specs = KindSpecs::new()
                .with(Arc::new(VmSpecStore::new(db.pool().clone())))
                .with(Arc::new(VpcSpecStore::new(db.pool().clone())))
                .with(Arc::new(SubnetSpecStore::new(db.pool().clone())));
            let state = AppState::new(db).with_kind_specs(kind_specs);
            axum::serve(listener, nephos_api::router(state))
                .with_graceful_shutdown(shutdown_signal())
                .await
                .context("serve the HTTP API")?;
            info!("HTTP API drained; exiting");
        }
        Role::Worker => {
            // Honest about the current state: there is no engine to run yet,
            // so the worker only proves configuration and start-up work.
            info!(
                role = "worker",
                "the engine is not wired up yet, so there is no work to do; \
                 waiting for SIGINT/SIGTERM"
            );
            shutdown_signal().await;
            info!("worker shutting down");
        }
    }

    Ok(())
}

/// Installs the JSON logger on stdout: UTC timestamps (AD-11) and an
/// `RUST_LOG` filter, defaulting to `info`.
fn init_tracing() -> anyhow::Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    if let Err(error) = tracing_subscriber::fmt()
        .json()
        .with_env_filter(filter)
        .with_writer(std::io::stdout)
        .try_init()
    {
        anyhow::bail!("initialize the JSON logger: {error}");
    }
    Ok(())
}

/// Resolves when the process is asked to stop: SIGINT (Ctrl+C) or, on Unix,
/// SIGTERM (the signal `systemctl stop` sends).
async fn shutdown_signal() {
    let interrupt = async {
        if tokio::signal::ctrl_c().await.is_err() {
            warn!("could not listen for SIGINT");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => {
                warn!(%error, "could not listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = interrupt => {}
        () = terminate => {}
    }
}
