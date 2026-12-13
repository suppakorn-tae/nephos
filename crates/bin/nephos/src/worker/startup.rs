//! Starts standalone and embedded worker loops and joins them on shutdown.

use std::{sync::Arc, time::Duration};

use anyhow::Context;
use sqlx::PgPool;
use tokio::sync::broadcast;
use tracing::{info, warn};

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
pub(crate) fn start_embedded(
    config: &nephos_api::Config,
    pool: &PgPool,
    shutdown: &broadcast::Sender<()>,
) -> Option<tokio::task::JoinHandle<anyhow::Result<()>>> {
    if config.role != nephos_api::Role::All
        || nephos_prov_image::import::configured_origin().is_none()
    {
        return None;
    }
    let mut receiver = shutdown.subscribe();
    let key_file = config.master_key_file.clone();
    let pool = pool.clone();
    let workers = config.workers;
    Some(tokio::spawn(async move {
        let engine = initialize(&mut receiver, || async {
            let secrets = nephos_store::secrets::SecretStore::from_file(&key_file)
                .context("load master keys for the embedded worker")?;
            build_engine(pool.clone(), &secrets).await
        })
        .await;
        if let Some(engine) = engine {
            run_with_shutdown(engine, workers, async move {
                let _ = receiver.recv().await;
            })
            .await?;
        }
        Ok(())
    }))
}

async fn initialize<T, F: Future<Output = anyhow::Result<T>>>(
    shutdown: &mut broadcast::Receiver<()>,
    mut build: impl FnMut() -> F,
) -> Option<T> {
    loop {
        let result = tokio::select! {
            biased;
            _ = shutdown.recv() => return None,
            result = build() => result,
        };
        match result {
            Ok(engine) => return Some(engine),
            Err(error) => {
                warn!(error = %format_args!("{error:#}"), "embedded worker initialization failed; retrying")
            }
        }
        tokio::select! {
            _ = shutdown.recv() => return None,
            () = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
    }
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

#[cfg(test)]
mod tests {
    use tokio::sync::Notify;

    use super::*;

    #[tokio::test]
    async fn embedded_init_retries_after_the_connection_is_configured() {
        let (_shutdown, mut receiver) = broadcast::channel(1);
        let mut attempts = 0;
        let ready = tokio::time::timeout(
            Duration::from_secs(8),
            initialize(&mut receiver, || {
                attempts += 1;
                std::future::ready(if attempts == 1 {
                    Err(anyhow::anyhow!(
                        "Proxmox connection has not been configured"
                    ))
                } else {
                    Ok(())
                })
            }),
        )
        .await
        .unwrap();
        assert_eq!(ready, Some(()));
        assert_eq!(attempts, 2);
    }

    #[tokio::test]
    async fn embedded_init_stops_on_shutdown_without_a_connection() {
        let (shutdown, mut receiver) = broadcast::channel(1);
        let attempted = Notify::new();
        let initialization = initialize(&mut receiver, || async {
            attempted.notify_one();
            Err::<(), _>(anyhow::anyhow!(
                "Proxmox connection has not been configured"
            ))
        });
        tokio::pin!(initialization);
        tokio::select! {
            result = &mut initialization => panic!("initialization settled early: {result:?}"),
            () = attempted.notified() => {}
        }
        shutdown.send(()).unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), initialization)
                .await
                .unwrap(),
            None
        );
    }
}
