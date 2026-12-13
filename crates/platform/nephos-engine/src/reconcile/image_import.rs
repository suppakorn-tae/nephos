//! Dispatch project image builds through the engine's existing job lease.

use nephos_prov_image::import::{ImportWorker, build_id, mark_failed};

use super::*;

impl Reconciler {
    /// Installs the worker for explicitly enabled URL imports.
    #[must_use]
    pub fn with_image_import(mut self, worker: Option<ImportWorker>) -> Self {
        self.image_import = worker;
        self
    }

    pub(super) async fn run_image_import(
        &self,
        job: &Job,
        worker: &WorkerId,
    ) -> Result<ReconcileOutcome> {
        let Some(build) = build_id(&job.dedupe_key) else {
            self.queue.complete(job.id, worker).await?;
            return Ok(ReconcileOutcome::Current);
        };
        if self.read_only() {
            let run_after = self.put_back(job.id, worker, RECHECK_AFTER).await?;
            return Ok(ReconcileOutcome::Waiting { run_after });
        }
        let result = self
            .with_heartbeat(job, worker, async {
                if let Some(import) = &self.image_import {
                    import.run(&self.pool, build).await?;
                } else if !mark_failed(&mut *self.pool.acquire().await?, build).await? {
                    return Err(nephos_prov_image::import::Error::CleanupPending.into());
                }
                Ok(())
            })
            .await;
        match result {
            Ok(()) => {
                self.queue.complete(job.id, worker).await?;
                Ok(ReconcileOutcome::Current)
            }
            Err(error @ Error::LeaseLost(_)) => Err(error),
            Err(Error::ImageImport(nephos_prov_image::import::Error::ReadOnly)) => {
                let run_after = self.put_back(job.id, worker, RECHECK_AFTER).await?;
                Ok(ReconcileOutcome::Waiting { run_after })
            }
            Err(error) => {
                self.put_back(job.id, worker, StdDuration::from_secs(60))
                    .await?;
                Err(error)
            }
        }
    }
}
