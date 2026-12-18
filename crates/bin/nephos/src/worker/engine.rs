//! Engine wiring shared by the standalone and embedded workers.

use nephos_engine::gate::ClusterGate;
use nephos_engine::operations::Registry;
use nephos_engine::queue::Queue;
use nephos_engine::reconcile::{ReconcileOutcome, Reconciler};
use nephos_prov_addon::agent_install::InstallWorker;
use sqlx::PgPool;

/// The engine the worker role runs: queue, reconciler (with the cluster
/// gate), registry.
pub(crate) struct Engine {
    queue: Queue,
    reconciler: Reconciler,
}
impl Engine {
    pub(crate) fn new(
        pool: PgPool,
        registry: Registry,
        gate: ClusterGate,
        image_import: Option<nephos_prov_image::import::ImportWorker>,
        install_worker: Option<InstallWorker>,
        backup_archives: Option<std::sync::Arc<dyn nephos_engine::backup_reclaim::BackupArchives>>,
    ) -> Self {
        let queue = Queue::new(&pool);
        let reconciler = Reconciler::new(pool, queue.clone(), registry)
            .with_gate(gate)
            .with_image_import(image_import)
            .with_install_worker(install_worker)
            .with_backup_archives(backup_archives);
        Self { queue, reconciler }
    }

    /// Runs one due reconcile job.
    pub(crate) async fn run_once(&self) -> anyhow::Result<Option<ReconcileOutcome>> {
        self.reconciler.run_once().await.map_err(|error| {
            // One flat message: the worker logs the cause, not only this context.
            anyhow::anyhow!(
                "run one reconcile job: {}",
                nephos_prov_image::import::error_chain(&error)
            )
        })
    }

    /// The job queue.
    pub(crate) fn queue(&self) -> &Queue {
        &self.queue
    }

    /// The provider registry (for introspection/logging).
    pub(crate) fn registry(&self) -> &Registry {
        self.reconciler.registry()
    }
}
