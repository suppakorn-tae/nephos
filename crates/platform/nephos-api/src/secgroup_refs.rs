//! The live security-group reference scan behind the resource delete route.
//!
//! A deletion is recorded only when nothing live references the group: an
//! operator-created rule on any managed Virtual Machine has no desired
//! association and no removal checkpoint, so recording the deletion anyway
//! would leave the group worker waiting on a reference that VM
//! reconciliation never removes. The scan is the delete route's Proxmox read
//! (ARC-01): implemented by `pve_client::PveClient`, which asks through its
//! guards (ISO-01/02); tests install a fake with
//! [`AppState::with_secgroup_refs`].

use std::sync::Arc;

use nephos_prov_vm::connect_pve;

use crate::AppState;

/// The live-reference read the delete route needs.
#[async_trait::async_trait]
pub trait SecGroupRefs: Send + Sync {
    /// The subset of `vmids` whose live firewall currently references
    /// `group` (a security group name). VMs outside the configured pool are
    /// skipped, matching the security group provider's own scan.
    async fn live_references(&self, vmids: &[u32], group: &str) -> pve_client::Result<Vec<u32>>;
}

#[async_trait::async_trait]
impl SecGroupRefs for pve_client::PveClient {
    async fn live_references(&self, vmids: &[u32], group: &str) -> pve_client::Result<Vec<u32>> {
        let mut referencing = Vec::new();
        for &vmid in vmids {
            let rules = match self.vm_firewall_rules(vmid).await {
                Ok(rules) => rules,
                Err(pve_client::Error::Guard(pve_client::GuardViolation::NotInPool { .. })) => {
                    continue;
                }
                Err(error) => return Err(error),
            };
            if rules.iter().any(|rule| {
                rule.fields.get("type").is_some_and(|kind| kind == "group")
                    && rule.fields.get("action").map(String::as_str) == Some(group)
            }) {
                referencing.push(vmid);
            }
        }
        Ok(referencing)
    }
}

impl AppState {
    /// Overrides the live reference scanner (tests install a fake).
    #[must_use]
    pub fn with_secgroup_refs(mut self, source: Arc<dyn SecGroupRefs>) -> Self {
        self.secgroup_refs = Some(source);
        self
    }

    /// The live reference scanner: the installed one, or the Proxmox client
    /// the stored connection builds. `None` when no Proxmox connection is
    /// configured or the client cannot be built; the delete route then refuses
    /// with the documented 409 instead of recording a deletion it cannot
    /// verify.
    pub(crate) async fn secgroup_refs_source(&self) -> Option<Arc<dyn SecGroupRefs>> {
        if let Some(scanner) = &self.secgroup_refs {
            return Some(scanner.clone());
        }
        let secrets = self.secrets()?;
        let client = connect_pve(self.db().pool(), secrets).await.ok()?;
        Some(Arc::new(client))
    }
}
