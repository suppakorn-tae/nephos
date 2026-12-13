//! Starts standalone and embedded worker loops and joins them on shutdown.

use std::sync::Arc;

use anyhow::Context;
use sqlx::PgPool;
use tokio::sync::broadcast;
use tracing::info;

use crate::{build_engine, shutdown_signal};

use super::{Engine, run_worker_tasks, worker_task};

/// Runs `workers` reconcile loops as tasks sharing `engine`, joins them on
/// SIGINT/SIGTERM, and returns `Ok(())` once every loop has finished its
/// current job.
pub async fn run_worker(engine: Engine, workers: usize) -> anyhow::Result<()> {
    run_with_shutdown(engine, workers, async {
        shutdown_signal().await;
    })
    .await
}

/// Starts the worker alongside the API when URL imports are enabled in `all` mode.
pub(crate) async fn start_embedded(
    config: &nephos_api::Config,
    pool: &PgPool,
    shutdown: &broadcast::Sender<()>,
) -> anyhow::Result<Option<tokio::task::JoinHandle<anyhow::Result<()>>>> {
    if config.role != nephos_api::Role::All
        || nephos_prov_image::import::configured_origin().is_none()
    {
        return Ok(None);
    }
    let mut receiver = shutdown.subscribe();
    let secrets = nephos_store::secrets::SecretStore::from_file(&config.master_key_file)
        .context("load master keys for the embedded worker")?;
    let engine = build_engine(pool.clone(), &secrets).await?;
    Ok(Some(tokio::spawn(run_with_shutdown(
        engine,
        config.workers,
        async move {
            let _ = receiver.recv().await;
        },
    ))))
}

async fn run_with_shutdown(
    engine: Engine,
    workers: usize,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let engine = Arc::new(engine);
    let pool = engine.queue().pool().clone();
    let channel = engine.queue().channel().to_owned();

    run_worker_tasks(
        workers,
        |signal_tx| {
            tokio::spawn(async move {
                shutdown.await;
                info!("shutdown signalled; joining workers");
                let _ = signal_tx.send(());
            });
        },
        |mut shutdown_rx| {
            let engine = Arc::clone(&engine);
            let pool = pool.clone();
            let channel = channel.clone();
            async move { worker_task(engine, pool, channel, &mut shutdown_rx).await }
        },
    )
    .await?;
    info!(worker_count = workers, "workers joined; exiting");
    Ok(())
}
