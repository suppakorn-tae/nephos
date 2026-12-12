//! The `AppState` hooks behind the backup routes (STO-07, STO-08).

use std::sync::Arc;

use nephos_prov_vm::VmBackups;

use crate::AppState;

use super::BackupError;

impl AppState {
    /// Overrides the backup operations source (tests install a fake).
    #[must_use]
    pub fn with_vm_backups(mut self, source: Arc<dyn VmBackups>) -> Self {
        self.vm_backups = Some(source);
        self
    }

    /// The backup source: the installed one, or the provider the configured
    /// connection builds (the snapshot route's pattern).
    /// `BackupError::Unavailable` when neither exists.
    pub(crate) async fn vm_backups_source(&self) -> Result<Arc<dyn VmBackups>, BackupError> {
        if let Some(source) = &self.vm_backups {
            return Ok(source.clone());
        }
        let secrets = self.secrets().ok_or(BackupError::Unavailable)?;
        let service = nephos_prov_vm::PveBackups::connect(self.db().pool(), secrets)
            .await
            .map_err(|_| BackupError::Unavailable)?;
        Ok(Arc::new(service))
    }
}
