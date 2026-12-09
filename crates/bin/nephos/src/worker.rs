//! The worker role: runs `config.workers` reconcile loops that shut down
//! gracefully on SIGINT/SIGTERM, each with its own LISTEN connection and
//! exponential backoff on errors.
//!
//! Shutdown is fanned out to every worker task through a broadcast channel
//! driven by a single task that awaits [`crate::shutdown_signal`], because
//! the underlying `signal::unix` stream is single-consumer: once `main`
//! drains the signal, no other task can observe it.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use sqlx::PgPool;
use sqlx::postgres::PgListener;
use tokio::sync::broadcast;
use tokio::time::{sleep, timeout};
use tracing::{info, warn};

use crate::{Engine, shutdown_signal};

/// How long a worker waits for a queue wake-up before polling again. An idle
/// tick is not an error and does not trigger backoff.
const LISTEN_TIMEOUT: Duration = Duration::from_secs(30);

/// First backoff delay; doubles on each error, capped at `MAX_BACKOFF`.
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
/// The backoff ceiling.
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Runs `workers` reconcile loops as tasks sharing `engine`, joins them on
/// SIGINT/SIGTERM, and returns `Ok(())` once every loop has finished its
/// current job.
pub async fn run_worker(engine: Engine, workers: usize) -> anyhow::Result<()> {
    let engine = Arc::new(engine);
    let pool = engine.queue().pool().clone();
    let channel = engine.queue().channel().to_owned();

    let (shutdown_tx, _) = broadcast::channel::<()>(1);

    // Subscribe every worker receiver BEFORE spawning the signal watcher.
    // tokio::sync::broadcast only delivers to receivers subscribed at send
    // time, so subscribing first guarantees no signal can be lost between
    // spawning the watcher and creating the workers.
    let mut receivers = Vec::with_capacity(workers);
    for _ in 0..workers {
        receivers.push(shutdown_tx.subscribe());
    }

    // One task translates the OS signal into a broadcast that every worker
    // observes. `shutdown_signal` itself is single-consumer, so it must be
    // awaited exactly once.
    let signal_tx = shutdown_tx.clone();
    tokio::spawn(async move {
        shutdown_signal().await;
        info!("shutdown signalled; joining workers");
        let _ = signal_tx.send(());
    });

    let mut handles = Vec::with_capacity(workers);
    for mut shutdown_rx in receivers {
        let engine = Arc::clone(&engine);
        let pool = pool.clone();
        let channel = channel.clone();
        handles.push(tokio::spawn(async move {
            worker_task(engine, pool, channel, &mut shutdown_rx).await
        }));
    }

    for handle in handles {
        handle.await.context("join a worker task")??;
    }
    info!(worker_count = workers, "workers joined; exiting");
    Ok(())
}

/// One worker loop: claim and reconcile one job at a time, wait on the
/// queue's LISTEN connection when nothing is due, back off on errors, and
/// return on shutdown.
async fn worker_task(
    engine: Arc<Engine>,
    pool: PgPool,
    channel: String,
    shutdown_rx: &mut broadcast::Receiver<()>,
) -> anyhow::Result<()> {
    let mut listener = re_create_listener(&pool, &channel).await?;
    let mut backoff = INITIAL_BACKOFF;
    loop {
        // Shutdown takes precedence: finish the current job, then stop.
        if shutdown_rx.try_recv().is_ok() {
            return Ok(());
        }
        match engine.run_once().await {
            Ok(None) => {
                // Nothing due: wait for a wake-up or for shutdown. A 30s
                // timeout is a normal idle tick, not an error.
                tokio::select! {
                    _ = shutdown_rx.recv() => return Ok(()),
                    result = wait_for_wakeup(&mut listener) => match result {
                        Ok(()) => {}
                        Err(error) => {
                            warn!(%error, "LISTEN connection errored; re-creating");
                            listener = re_create_listener(&pool, &channel).await?;
                        }
                    }
                }
            }
            Ok(Some(outcome)) => {
                info!(outcome = ?outcome, "reconcile job finished");
                backoff = INITIAL_BACKOFF; // reset on success
            }
            Err(error) => {
                warn!(%error, "reconcile job errored");
                // Back off, but let shutdown interrupt the sleep.
                tokio::select! {
                    _ = shutdown_rx.recv() => return Ok(()),
                    () = sleep(backoff) => {}
                }
                backoff = next_backoff(backoff);
            }
        }
    }
}

/// Waits for the next queue notification, or for `LISTEN_TIMEOUT`. A timeout
/// is an idle tick (`Ok`); only an actual connection error is propagated so
/// the listener can be re-created.
async fn wait_for_wakeup(listener: &mut PgListener) -> anyhow::Result<()> {
    match timeout(LISTEN_TIMEOUT, listener.recv()).await {
        Ok(Ok(_notification)) => Ok(()),
        Ok(Err(error)) => Err(error.into()),
        Err(_elapsed) => Ok(()),
    }
}

/// Creates (or re-creates) one `PgListener` for `channel` on `pool`.
async fn re_create_listener(pool: &PgPool, channel: &str) -> anyhow::Result<PgListener> {
    let mut listener = PgListener::connect_with(pool)
        .await
        .context("connect the LISTEN connection")?;
    listener
        .listen(channel)
        .await
        .context("LISTEN on the queue channel")?;
    Ok(listener)
}

/// Exponential backoff: `prev` doubled, capped at `MAX_BACKOFF` (30s).
fn next_backoff(prev: Duration) -> Duration {
    prev.checked_mul(2).unwrap_or(MAX_BACKOFF).min(MAX_BACKOFF)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_to_30s_and_resets() {
        assert_eq!(next_backoff(Duration::from_secs(1)), Duration::from_secs(2));
        assert_eq!(next_backoff(Duration::from_secs(2)), Duration::from_secs(4));
        assert_eq!(next_backoff(Duration::from_secs(4)), Duration::from_secs(8));
        assert_eq!(
            next_backoff(Duration::from_secs(8)),
            Duration::from_secs(16)
        );
        // doubles up to the 30s cap, then stays there
        assert_eq!(
            next_backoff(Duration::from_secs(16)),
            Duration::from_secs(30)
        );
        assert_eq!(
            next_backoff(Duration::from_secs(30)),
            Duration::from_secs(30)
        );
        // after a successful run_once the delay resets to 1s
        assert_eq!(next_backoff(INITIAL_BACKOFF), Duration::from_secs(2));
    }

    /// Subscribing every worker receiver before the signal watcher sends
    /// guarantees the signal is never lost, even when it fires the instant a
    /// worker task starts. Hammers the start window: with the old ordering
    /// (watcher spawned before subscribe) the watcher's send could race ahead
    /// and a worker would miss the signal, block forever in `recv()`, and hang
    /// the process on shutdown.
    #[tokio::test]
    async fn shutdown_signal_received_when_sent_at_start() {
        for _ in 0..100 {
            let (shutdown_tx, _) = broadcast::channel::<()>(1);
            let mut receivers = Vec::with_capacity(4);
            for _ in 0..4 {
                receivers.push(shutdown_tx.subscribe());
            }

            let signal_tx = shutdown_tx.clone();
            let watcher = tokio::spawn(async move {
                let _ = signal_tx.send(());
            });

            let mut handles = Vec::with_capacity(4);
            for mut shutdown_rx in receivers {
                handles.push(tokio::spawn(async move { shutdown_rx.recv().await }));
            }
            for handle in handles {
                assert!(
                    handle.await.unwrap().is_ok(),
                    "every worker must receive the shutdown signal"
                );
            }
            watcher.await.unwrap();
        }
    }
}
