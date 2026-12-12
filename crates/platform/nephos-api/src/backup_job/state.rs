//! The `AppState` hooks behind the pool backup job routes (STO-06).

use std::sync::Arc;

use crate::AppState;

use super::{BackupJobError, BackupJobSource};

impl AppState {
    /// Overrides the pool backup job source (tests install a fake).
    #[must_use]
    pub fn with_backup_job_source(mut self, source: Arc<dyn BackupJobSource>) -> Self {
        self.backup_job = Some(source);
        self
    }

    /// The pool backup job source: the installed one, or the Proxmox client
    /// the configured connection builds (the guest route's pattern).
    /// `BackupJobError::Unavailable` when neither exists.
    pub(crate) async fn backup_job_source(
        &self,
    ) -> Result<Arc<dyn BackupJobSource>, BackupJobError> {
        if let Some(source) = &self.backup_job {
            return Ok(source.clone());
        }
        let secrets = self.secrets().ok_or(BackupJobError::Unavailable)?;
        let client = nephos_prov_vm::connect_pve(self.db().pool(), secrets)
            .await
            .map_err(|_| BackupJobError::Unavailable)?;
        Ok(Arc::new(client))
    }
}
