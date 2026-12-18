//! The server binary: wires everything.
//!
//! - `nephos serve` (the default command) starts the process for
//!   `NEPHOS_ROLE=all|api|worker` (AD-01), reading the environment described
//!   in `docs/architecture.md` §Configuration;
//! - `nephos openapi` prints the OpenAPI 3.1 document as JSON and exits
//!   without reading any configuration or touching a database.

use std::sync::Arc;

use anyhow::Context;
use clap::{Parser, Subcommand};
use ipnet::Ipv4Net;
use nephos_api::agents::RcgenCa;
use nephos_api::agents::load_or_create;
use nephos_api::agents::mtls::serve_agent_tls;
use nephos_api::console::PveConsole;
use nephos_api::resources::{IpSpecStore, KindSpecs, SubnetSpecStore, VmSpecStore, VpcSpecStore};
use nephos_api::{AppState, Config, Role};
use nephos_engine::alerts::{ALERT_INTERVAL, MetricsSource, run_alert_checks};
use nephos_engine::drift::{DRIFT_INTERVAL, ProxmoxSource, run_drift_detector};
use nephos_engine::gate::{ClusterGate, POLL_INTERVAL, QuorumSource};
use nephos_engine::maintenance::{VMID_REAP_INTERVAL, run_vmid_reaper};
use nephos_engine::operations::Registry;
use nephos_engine::operations::adapter::TypedProvider;
use nephos_engine::sdn_applier::SdnApplier;
use nephos_prov_addon::agent_install::InstallWorker;
use nephos_prov_gateway::{GatewayCtx, GatewayProvider};
use nephos_prov_subnet::{Ctx as SubnetCtx, SubnetProvider};
use nephos_prov_vm::VmCtx;
use nephos_prov_vpc::{SdnClient, VpcCtx, VpcProvider};
use nephos_store::Database;
use nephos_store::secrets::SecretStore;
use sqlx::PgPool;
use tokio::net::TcpListener;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

mod tls;
mod worker;
use worker::Engine;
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
    /// Start the server (default), using `NEPHOS_ROLE=all|api|worker`.
    /// Every role needs `NEPHOS_DATABASE_URL`.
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
    // Before any task builds a TLS config (the release check does).
    tls::install_crypto_provider();
    let config = Config::from_env()?;
    worker::testboot_deadlines()?; // every role fails closed on a bad value (#1010)
    info!(
        version = env!("CARGO_PKG_VERSION"),
        role = config.role.as_str(),
        workers = config.workers,
        "starting nephos"
    );
    let db = Database::connect(&config.database_url)
        .await
        .context("connect to PostgreSQL; check NEPHOS_DATABASE_URL")?;
    nephos_prov_addon::seed_builtins(db.pool()).await?;
    if matches!(config.role, Role::All | Role::Worker) {
        tokio::spawn(run_vmid_reaper(db.pool().clone(), VMID_REAP_INTERVAL));
        tokio::spawn(nephos_prov_addon::versions::run(db.pool().clone()));
        tokio::spawn(nephos_engine::release_check::run(db.pool().clone()));
        tokio::spawn(nephos_engine::update_run::run(
            db.pool().clone(),
            config.database_url.clone(),
        ));
    }
    match config.role {
        Role::All | Role::Api => {
            // AUTH-01: bootstrap the first administrator from NEPHOS_BOOTSTRAP_ADMIN.
            // Print its password once. An existing administrator skips bootstrap.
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
            let kind_specs = worker::route_specs(
                KindSpecs::new()
                    .with(Arc::new(IpSpecStore))
                    .with(Arc::new(VmSpecStore::new(db.pool().clone())))
                    .with(Arc::new(VpcSpecStore::new(db.pool().clone())))
                    .with(Arc::new(SubnetSpecStore::new(db.pool().clone())))
                    .with(Arc::new(nephos_api::resources::TsnodeSpecStore)),
            );
            let state = AppState::new(db).with_kind_specs(kind_specs);
            let mut agent_ca: Option<Arc<RcgenCa>> = None;
            // Console (VM-07, VM-09) uses the guarded stored Proxmox connection (ARC-01).
            // Without a master key or connection, it answers 503. Restart to pick
            // up a connection added later.
            let state = match SecretStore::from_env() {
                Ok(secrets) => {
                    let state = match nephos_prov_vm::connect_pve(state.db().pool(), &secrets).await
                    {
                        Ok(client) => worker::enable_pve_specs(state)
                            .with_console(Arc::new(PveConsole::new(client))),
                        Err(nephos_prov_vm::Error::NoProxmoxConnection) => {
                            info!("no Proxmox connection yet; the console is off");
                            state
                        }
                        Err(error) => {
                            warn!(
                                %error,
                                "could not reach Proxmox for the console; it stays off"
                            );
                            state
                        }
                    };
                    match load_or_create(state.db().pool(), &secrets).await {
                        Ok(ca) => {
                            agent_ca = Some(Arc::new(ca));
                            state.with_agent_ca(agent_ca.as_ref().unwrap().clone())
                        }
                        Err(error) => {
                            warn!(
                                %error,
                                "could not load or create the panel CA; enrolment answers 503"
                            );
                            state
                        }
                    }
                }
                Err(error) => {
                    warn!(
                        %error,
                        "no master key file (NEPHOS_MASTER_KEY_FILE); enrolment answers 503"
                    );
                    state
                }
            };
            // Shared shutdown signal for the HTTP API and the agent mTLS listener.
            // Both receivers subscribe before the watcher spawns (#329 class:
            // a broadcast only reaches receivers already subscribed at send).
            let (shutdown_tx, _) = tokio::sync::broadcast::channel::<()>(16);
            let mut agent_rx = shutdown_tx.subscribe();
            let mut main_rx = shutdown_tx.subscribe();
            let signal_tx = shutdown_tx.clone();
            tokio::spawn(async move {
                let interrupt = async {
                    if tokio::signal::ctrl_c().await.is_err() {
                        warn!("could not listen for SIGINT");
                    }
                };
                #[cfg(unix)]
                let terminate = async {
                    use tokio::signal::unix::{SignalKind, signal};
                    if let Ok(mut s) = signal(SignalKind::terminate()) {
                        s.recv().await;
                    } else {
                        warn!("could not listen for SIGTERM");
                        std::future::pending::<()>().await;
                    }
                };
                #[cfg(not(unix))]
                let terminate = std::future::pending::<()>();
                tokio::select! { () = interrupt => {} () = terminate => {} }
                let _ = signal_tx.send(());
            });
            let embedded = worker::start_embedded(&config, state.db().pool(), &shutdown_tx);
            // Agent mTLS listener: when a CA is installed, bind NEPHOS_AGENT_LISTEN
            // and serve the agent routes over mutual TLS. Without a CA, the agent
            // listener stays off.
            if let Some(ca) = agent_ca.as_ref() {
                let agent_listen = config.agent.listen;
                let agent_app = nephos_api::agents::router(state.clone()).with_state(state.clone());
                let agent_host = config.agent.host().unwrap_or("localhost").to_owned();
                let ca = ca.clone();
                tokio::spawn(async move {
                    match TcpListener::bind(agent_listen).await {
                        Ok(listener) => {
                            info!(listen = %agent_listen, "agent mTLS listener");
                            if let Err(e) =
                                serve_agent_tls(listener, agent_app, ca, &agent_host, async move {
                                    let _ = agent_rx.recv().await;
                                })
                                .await
                            {
                                warn!(%e, "agent mTLS listener failed");
                            }
                        }
                        Err(error) => warn!(%error, "could not bind agent listener {agent_listen}"),
                    }
                });
            } else {
                info!("agent listener is off (no panel CA installed)");
            }

            axum::serve(listener, nephos_api::router(state))
                .with_graceful_shutdown(async move {
                    let _ = main_rx.recv().await;
                })
                .await
                .context("serve the HTTP API")?;
            if let Some(worker) = embedded {
                worker.await.context("join embedded worker")??;
            }
            info!("HTTP API drained; exiting");
        }
        Role::Worker => {
            let secrets = SecretStore::from_file(&config.master_key_file).with_context(|| {
                format!(
                    "load the master keys from {}",
                    config.master_key_file.display()
                )
            })?;
            let engine = build_engine(db.pool().clone(), &secrets).await?;
            info!(
                role = "worker",
                providers = engine.registry().len(),
                "engine running"
            );
            worker::run_worker(engine, config.workers).await?;
        }
    }
    Ok(())
}
/// Builds the provider registry and starts the cluster-gate poll task (NFR-06).
/// The guarded Proxmox client comes from the `proxmox_connections` row and
/// the secrets store (DB-09); ARC-01 keeps Proxmox traffic inside
/// `pve-client`.
async fn build_engine(pool: PgPool, secrets: &SecretStore) -> anyhow::Result<Engine> {
    let testboot = worker::testboot_deadlines()?;
    let vm_ctx = VmCtx::connect(&pool, secrets)
        .await
        .context("build the guarded Proxmox client (proxmox_connections)")?;
    let pve = vm_ctx.pve.clone();
    let install_pve = pve.clone();
    // Deletes the archives of a deleted project's backups, through the guarded client.
    let backup_archives: Arc<dyn nephos_engine::backup_reclaim::BackupArchives> =
        Arc::new(nephos_prov_vm::PveBackups::from_client(pve.clone()));
    let sdn: Box<dyn SdnClient> = Box::new(pve.clone());
    // NEPHOS_EVPN_CONTROLLER names the cluster's EVPN controller; a bad value stops start-up.
    let evpn_controller = nephos_prov_vpc::evpn_controller_from_env()?;
    let gate = ClusterGate::new();
    gate.set_quorate(false);
    gate.poll_once(&pve).await;
    let registry = {
        let mut r = Registry::new();
        r.register(Box::new(TypedProvider::new(
            VpcProvider,
            VpcCtx {
                sdn,
                pool: Some(pool.clone()),
                secrets: Some(secrets.clone()),
                evpn_controller: evpn_controller.clone(),
            },
        )));
        r.register(Box::new(TypedProvider::new(
            SubnetProvider,
            SubnetCtx::new(pool.clone(), pve.clone(), default_vpc_range()),
        )));
        r.register(Box::new(TypedProvider::new(
            GatewayProvider,
            GatewayCtx {
                pool: pool.clone(),
                pve: Arc::new(pve.clone()),
            },
        )));
        worker::register_route(&mut r, &pool, secrets);
        worker::register_compute(&mut r, vm_ctx.clone(), secrets);
        worker::register_secgroup(&mut r, &vm_ctx, gate.clone());
        r
    };
    let quorum_source: Arc<dyn QuorumSource> = Arc::new(pve.clone());
    let gate_poller = gate.clone();
    tokio::spawn(async move {
        gate_poller.run(quorum_source, POLL_INTERVAL).await;
    });
    let drift_source = Arc::new(pve.clone()) as Arc<dyn ProxmoxSource>;
    worker::start_security_pull(&vm_ctx, gate.clone());
    worker::start_backup_schedules(vm_ctx, gate.clone());
    let alert_source = Arc::new(pve.clone()) as Arc<dyn MetricsSource>;
    tokio::spawn(run_alert_checks(pool.clone(), alert_source, ALERT_INTERVAL));
    // The one batched SDN applier (AD-05): applies staged SDN edits once for
    // everything requested and records how far it got.
    tokio::spawn(SdnApplier::new(pool.clone(), Arc::new(pve.clone())).run());
    tokio::spawn(run_drift_detector(
        pool.clone(),
        drift_source,
        nephos_prov_vpc::drift_zone_spec(evpn_controller),
        DRIFT_INTERVAL,
    ));
    let install_worker = Some(InstallWorker::new(pool.clone(), install_pve));
    Ok(Engine::new(
        pool,
        registry,
        gate,
        nephos_prov_image::import::ImportWorker::configured(pve)
            .map(|worker| worker.with_deadlines(testboot)),
        install_worker,
        Some(backup_archives),
    ))
}
/// The default VPC /16 subnets are allocated from (NET-02).
fn default_vpc_range() -> Ipv4Net {
    "172.16.0.0/16"
        .parse()
        .expect("default VPC range is a valid /16")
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
/// SIGTERM (the signal `systemctl stop` sends). Used by the worker role; the
/// API server's serve() runs its own watcher feeding a broadcast channel.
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
