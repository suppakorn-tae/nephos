//! The Proxmox read that proves a quarantined VMID is absent, and how the state finds it.
//!
//! The proof is `pve_client::PveClient::prove_vmid_absent`, which goes through
//! the client's guards (ISO-01/02) and reuses the cluster-wide occupancy check
//! the gateway provider relies on. Tests install a fake with
//! [`AppState::with_vmid_absence_proof`].

use std::sync::Arc;

use nephos_prov_vm::connect_pve;
use pve_client::VmidAbsence;

use crate::AppState;

/// The one Proxmox read the clear route needs.
#[async_trait::async_trait]
pub trait VmidAbsenceProof: Send + Sync {
    /// `Ok(VmidAbsence::Proven)` only for a complete, fresh proof. Anything
    /// else, including every error, must keep the quarantine.
    async fn prove_absent(&self, vmid: u32) -> pve_client::Result<VmidAbsence>;
}

#[async_trait::async_trait]
impl VmidAbsenceProof for pve_client::PveClient {
    async fn prove_absent(&self, vmid: u32) -> pve_client::Result<VmidAbsence> {
        self.prove_vmid_absent(vmid).await
    }
}

impl AppState {
    /// Overrides the absence proof (tests install a fake).
    #[must_use]
    pub fn with_vmid_absence_proof(mut self, source: Arc<dyn VmidAbsenceProof>) -> Self {
        self.vmid_absence = Some(source);
        self
    }

    /// The installed proof, or the Proxmox client the stored connection
    /// builds. `None` when no connection is configured or the client cannot
    /// be built: the clear route then refuses, because it cannot prove absence.
    pub(crate) async fn vmid_absence_source(&self) -> Option<Arc<dyn VmidAbsenceProof>> {
        if let Some(proof) = &self.vmid_absence {
            return Some(proof.clone());
        }
        let client = connect_pve(self.db().pool(), self.secrets()?).await.ok()?;
        Some(Arc::new(client))
    }
}
