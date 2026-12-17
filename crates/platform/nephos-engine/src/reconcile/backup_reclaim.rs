//! Dispatch the reclaim of a deleted project's backup archive through the engine's job lease.

use std::sync::Arc;

use crate::backup_reclaim::{self, ArchiveError, BackupArchives, ReclaimError};

use super::*;

impl Reconciler {
    /// Installs the provider that deletes backup archives in Proxmox.
    #[must_use]
    pub fn with_backup_archives(mut self, archives: Option<Arc<dyn BackupArchives>>) -> Self {
        self.backup_archives = archives;
        self
    }

    pub(super) async fn run_backup_reclaim(
        &self,
        job: &Job,
        worker: &WorkerId,
    ) -> Result<ReconcileOutcome> {
        let Some(backup) = backup_reclaim::backup_id(&job.dedupe_key) else {
            self.queue.complete(job.id, worker).await?;
            return Ok(ReconcileOutcome::Current);
        };
        // Without Proxmox access the archive cannot be deleted: keep the job so
        // the project's teardown keeps waiting (fail closed).
        let Some(archives) = self.backup_archives.clone().filter(|_| !self.read_only()) else {
            let run_after = self.put_back(job.id, worker, RECHECK_AFTER).await?;
            return Ok(ReconcileOutcome::Waiting { run_after });
        };
        let result = self
            .with_heartbeat(job, worker, async {
                backup_reclaim::reclaim(&self.pool, archives.as_ref(), backup)
                    .await
                    .map(|_| ())
                    .map_err(Error::from)
            })
            .await;
        match result {
            Ok(()) => {
                self.queue.complete(job.id, worker).await?;
                Ok(ReconcileOutcome::Current)
            }
            Err(error @ Error::LeaseLost(_)) => Err(error),
            Err(Error::BackupReclaim(ReclaimError::Archive(ArchiveError::ReadOnly))) => {
                let run_after = self.put_back(job.id, worker, RECHECK_AFTER).await?;
                Ok(ReconcileOutcome::Waiting { run_after })
            }
            Err(error) => {
                tracing::warn!(backup_id = %backup, job_id = %job.id, %error, "project backup archive delete failed");
                self.put_back(job.id, worker, StdDuration::from_secs(60))
                    .await?;
                Err(error)
            }
        }
    }
}
