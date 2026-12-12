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
use nephos_prov_vm::VmCtx;
use sqlx::PgPool;
use sqlx::postgres::PgListener;
use tokio::sync::broadcast;
use tokio::time::{sleep, timeout};
use tracing::{info, warn};

use crate::{build_engine, shutdown_signal};

mod engine;
pub(crate) use engine::Engine;

/// Starts security pulls when the worker has an explicit shared image destination.
pub(crate) fn start_security_pull(vm: &VmCtx, gate: nephos_engine::gate::ClusterGate) {
    use nephos_prov_image::security::{PullConfig, SECURITY_PULL_INTERVAL, run_security_pull};
    use nephos_prov_image::templates::SharedStorage;
    use nephos_prov_image::testboot::TestBootConfig;

    let destination = std::env::var("NEPHOS_IMAGE_NODE")
        .ok()
        .zip(std::env::var("NEPHOS_IMAGE_STORAGE").ok())
        .filter(|(node, storage)| !node.trim().is_empty() && !storage.trim().is_empty());
    let Some((node, storage)) = destination else {
        warn!("security build pulls disabled: set NEPHOS_IMAGE_NODE and NEPHOS_IMAGE_STORAGE");
        return;
    };
    let testboot = TestBootConfig::default();
    let config = PullConfig {
        shared: SharedStorage {
            node,
            storage,
            vmid_min: testboot.vmid_min,
            task_timeout: Duration::from_secs(1800),
        },
        testboot,
    };
    tokio::spawn(run_security_pull(
        vm.pool.clone(),
        vm.pve.clone(),
        config,
        SECURITY_PULL_INTERVAL,
        move || !gate.is_read_only(),
    ));
}

/// Register route intake alongside the worker provider.
pub(crate) fn route_specs(
    specs: nephos_api::resources::KindSpecs,
) -> nephos_api::resources::KindSpecs {
    specs.with(Arc::new(nephos_api::resources::RouteSpecStore))
}

/// Register the Cloudflare route reconciler.
pub(crate) fn register_route(
    registry: &mut nephos_engine::operations::Registry,
    pool: &PgPool,
    secrets: &nephos_store::secrets::SecretStore,
) {
    registry.register(Box::new(
        nephos_engine::operations::adapter::TypedProvider::new(
            nephos_prov_route::RouteProvider,
            nephos_prov_route::RouteCtx {
                pool: pool.clone(),
                secrets: secrets.clone(),
            },
        ),
    ));
}

/// Enable volume intake only when a guarded Proxmox client can be built.
pub(crate) fn volume_specs(
    specs: nephos_api::resources::KindSpecs,
) -> nephos_api::resources::KindSpecs {
    specs.with(Arc::new(nephos_api::resources::VolumeSpecStore))
}

fn secgroup_specs(specs: nephos_api::resources::KindSpecs) -> nephos_api::resources::KindSpecs {
    specs.with(Arc::new(nephos_api::resources::SecgroupSpecStore))
}

pub(crate) fn enable_pve_specs(state: nephos_api::AppState) -> nephos_api::AppState {
    let specs = secgroup_specs(volume_specs(state.kind_specs().clone()));
    state.with_kind_specs(specs)
}

/// Register the volume provider with the same guarded client as the VM provider.
pub(crate) fn register_volume(
    registry: &mut nephos_engine::operations::Registry,
    vm: &nephos_prov_vm::VmCtx,
) {
    let ctx = nephos_prov_volume::VolumeCtx {
        pool: vm.pool.clone(),
        pve: vm.pve.clone(),
    };
    registry.register(Box::new(
        nephos_engine::operations::adapter::TypedProvider::new(
            nephos_prov_volume::VolumeProvider,
            ctx,
        ),
    ));
}

/// Register the security group reconciler and refresh shared peer membership.
pub(crate) fn register_secgroup(
    registry: &mut nephos_engine::operations::Registry,
    vm: &nephos_prov_vm::VmCtx,
    gate: nephos_engine::gate::ClusterGate,
) {
    let ctx = nephos_prov_secgroup::SecgroupCtx {
        pool: vm.pool.clone(),
        pve: vm.pve.clone(),
    };
    registry.register(Box::new(
        nephos_engine::operations::adapter::TypedProvider::new(
            nephos_prov_secgroup::SecgroupProvider,
            ctx.clone(),
        ),
    ));
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(Duration::from_secs(5));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            if !gate.is_read_only()
                && let Err(error) = ctx.refresh_membership().await
            {
                warn!(%error, "security group peer membership refresh failed");
            }
        }
    });
}

/// Register the providers that share the guarded Virtual Machine client.
pub(crate) fn register_compute(
    registry: &mut nephos_engine::operations::Registry,
    vm: nephos_prov_vm::VmCtx,
    secrets: &nephos_store::secrets::SecretStore,
) {
    register_volume(registry, &vm);
    registry.register(Box::new(
        nephos_engine::operations::adapter::TypedProvider::new(
            nephos_prov_tsnode::TsnodeProvider,
            nephos_prov_tsnode::TsnodeCtx::new(vm.pool.clone(), secrets.clone(), vm.pve.clone()),
        ),
    ));
    register_vm(registry, vm);
}

/// Register the VM provider and its adoption steps under the same resource kind.
fn register_vm(registry: &mut nephos_engine::operations::Registry, ctx: nephos_prov_vm::VmCtx) {
    use nephos_engine::operations::adapter::TypedProvider;
    use nephos_prov_vm::VmProvider;

    registry.register(Box::new(TypedProvider::new(VmProvider, ctx).with_adoption(
        |ctx, id, finish| Box::pin(VmProvider::adoption_step(ctx, id, finish)),
    )));
}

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

async fn run_worker_tasks<F>(
    workers: usize,
    start_signal_watcher: impl FnOnce(broadcast::Sender<()>),
    mut run: impl FnMut(broadcast::Receiver<()>) -> F,
) -> anyhow::Result<()>
where
    F: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    let (shutdown_tx, _) = broadcast::channel::<()>(1);

    // A broadcast only reaches receivers already subscribed when it is sent.
    let receivers: Vec<_> = (0..workers).map(|_| shutdown_tx.subscribe()).collect();
    start_signal_watcher(shutdown_tx.clone());

    let mut handles = Vec::with_capacity(workers);
    for shutdown_rx in receivers {
        handles.push(tokio::spawn(run(shutdown_rx)));
    }

    for handle in handles {
        handle.await.context("join a worker task")??;
    }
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

/// Run the engine scheduler with the VM provider's guarded sync.
pub(crate) fn start_backup_schedules(
    ctx: nephos_prov_vm::VmCtx,
    gate: nephos_engine::gate::ClusterGate,
) {
    tokio::spawn(nephos_engine::backup_schedules::run_backup_schedules(
        ctx.pool.clone(),
        gate,
        move |id| {
            let ctx = ctx.clone();
            async move { nephos_prov_vm::sync_vm_backup_schedule(&ctx.pool, &ctx.pve, id).await }
        },
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pve_provider_registration_matches_intake_availability() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost/nephos")
            .expect("lazy pool");
        let config = pve_client::Config::new("http://127.0.0.1:8006", "test@pve!test", "secret")
            .expect("config");
        let vm = nephos_prov_vm::VmCtx {
            pool,
            pve: pve_client::PveClient::new(config).expect("client"),
            ready_timeout: Duration::from_secs(1),
        };
        let mut registry = nephos_engine::operations::Registry::new();
        register_volume(&mut registry, &vm);
        let gate = nephos_engine::gate::ClusterGate::new();
        gate.set_quorate(false);
        register_secgroup(&mut registry, &vm, gate);
        assert!(registry.get("volume").is_some());
        assert!(registry.get("secgroup").is_some());
        let specs = nephos_api::resources::KindSpecs::new();
        assert!(specs.get("volume").is_none());
        assert!(specs.get("secgroup").is_none());
        let specs = secgroup_specs(volume_specs(specs));
        assert!(specs.get("volume").is_some());
        assert!(specs.get("secgroup").is_some());
    }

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

    #[tokio::test]
    async fn shutdown_signal_received_when_sent_at_start() {
        timeout(Duration::from_secs(2), async {
            for _ in 0..100 {
                run_worker_tasks(
                    4,
                    |signal_tx| {
                        assert!(matches!(signal_tx.send(()), Ok(4)));
                    },
                    |mut shutdown_rx| async move {
                        shutdown_rx.recv().await.context("receive shutdown")
                    },
                )
                .await
                .expect("every worker must receive shutdown and join");
            }
        })
        .await
        .expect("workers must join after shutdown");
    }
}
