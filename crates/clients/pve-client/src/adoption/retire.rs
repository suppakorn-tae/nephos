//! Guarded power and deletion requests for a confirmed adoption source.

use std::collections::BTreeMap;

use reqwest::Method;
use serde_json::Value;

use super::{
    AdoptionCloneRequest, AdoptionCopyIdentity, AdoptionSourceIdentity, CandidateConfig,
    SOURCE_VMIDS, refuse_copy, smbios_uuid, source_identity,
};
use crate::client::{GuestKind, upid_from};
use crate::guard::valid_name;
use crate::types::{Pool, Vm};
use crate::{Error, PveClient, Result, Upid};

/// Identities recorded for a confirmed adoption. The caller establishes confirmation.
#[derive(Debug, Clone)]
pub struct ConfirmedAdoptionSource {
    pub source_vmid: u32,
    pub source_identity: AdoptionSourceIdentity,
    pub copy_vmid: u32,
    pub copy_identity: AdoptionCopyIdentity,
}

pub(super) fn retirement_node(pool: &Pool, vmid: u32) -> Result<&str> {
    let mut members = pool.members.iter().filter(|m| m.vmid == Some(vmid));
    let member = members.next().filter(|m| m.kind == "qemu");
    if members.next().is_none()
        && let Some(node) = member
            .and_then(|m| m.node.as_deref())
            .filter(|n| valid_name(n))
    {
        return Ok(node);
    }
    Err(refuse_copy(vmid, "guest is not a unique QEMU pool member"))
}

pub(super) enum AdoptionPower {
    Running,
    Stopped,
}

impl PveClient {
    pub(super) async fn checked_rollback_copy(
        &self,
        req: &AdoptionCloneRequest,
        upid: &Upid,
        identity: &AdoptionCopyIdentity,
    ) -> Result<Vm> {
        let (vm, current) = self.read_copy_configuration(req, upid).await?;
        let marker = format!("nephos-adoption:{}", req.adoption_id);
        if &current != identity
            || vm.config.get("description").and_then(Value::as_str) != Some(&marker)
        {
            return Err(refuse_copy(vm.vmid, "copy marker or identifiers changed"));
        }
        Ok(vm)
    }

    async fn checked_retirement_source(
        &self,
        req: &ConfirmedAdoptionSource,
    ) -> Result<(String, AdoptionPower)> {
        let refuse = |why| refuse_copy(req.source_vmid, why);
        if req.source_vmid == req.copy_vmid
            || !SOURCE_VMIDS.contains(&req.source_vmid)
            || !SOURCE_VMIDS.contains(&req.copy_vmid)
        {
            return Err(refuse("invalid source or copy VMID"));
        }
        self.guard().check_vmid(req.copy_vmid)?;
        let pool = self.pool().await?;
        let source_node = retirement_node(&pool, req.source_vmid)?;
        let copy_node = retirement_node(&pool, req.copy_vmid)?;
        let copy: BTreeMap<String, Value> = self
            .get(
                &[
                    "nodes",
                    copy_node,
                    "qemu",
                    &req.copy_vmid.to_string(),
                    "config",
                ],
                &[("current", "1".into())],
            )
            .await?;
        let text = |key: &str| copy.get(key).and_then(Value::as_str).unwrap_or("");
        if smbios_uuid(text("smbios1")) != Some(req.copy_identity.smbios_uuid)
            || uuid::Uuid::parse_str(text("vmgenid"))
                .ok()
                .filter(|id| !id.is_nil())
                != Some(req.copy_identity.vmgenid)
            || !self.guard().has_tag(text("tags"))
            || copy.contains_key("lock")
        {
            return Err(refuse("copy identity or ownership cannot be verified"));
        }

        let power = self.adoption_power(source_node, req.source_vmid).await?;
        let source: CandidateConfig = self
            .get(
                &[
                    "nodes",
                    source_node,
                    "qemu",
                    &req.source_vmid.to_string(),
                    "config",
                ],
                &[("current", "1".into())],
            )
            .await?;
        if source.devices.contains_key("lock")
            || self.guard().has_tag(source.tags.as_deref().unwrap_or(""))
            || source_identity(source.smbios1.as_deref(), source.digest.as_deref()).as_ref()
                != Some(&req.source_identity)
        {
            return Err(refuse("source is locked, tagged, or its identity changed"));
        }
        Ok((source_node.to_owned(), power))
    }

    /// Request a graceful shutdown of the verified source. Checkpoint the returned task.
    /// If it times out and the source is still running, use [`Self::stop_adoption_source`].
    pub async fn shutdown_adoption_source(
        &self,
        req: &ConfirmedAdoptionSource,
        timeout_secs: u32,
    ) -> Result<Option<Upid>> {
        self.power_adoption_source(req, "shutdown", &[("timeout", timeout_secs.to_string())])
            .await
    }

    /// Force a power off after a graceful shutdown attempt. A stopped source is a no-op.
    /// Checkpoint and wait on the returned task before attempting deletion.
    pub async fn stop_adoption_source(
        &self,
        req: &ConfirmedAdoptionSource,
    ) -> Result<Option<Upid>> {
        self.power_adoption_source(req, "stop", &[]).await
    }

    async fn power_adoption_source(
        &self,
        req: &ConfirmedAdoptionSource,
        action: &str,
        form: &[(&str, String)],
    ) -> Result<Option<Upid>> {
        let (node, power) = self.checked_retirement_source(req).await?;
        if matches!(power, AdoptionPower::Stopped) {
            return Ok(None);
        }
        let data = self
            .send(
                Method::POST,
                &[
                    "nodes",
                    &node,
                    "qemu",
                    &req.source_vmid.to_string(),
                    "status",
                    action,
                ],
                &[],
                form,
            )
            .await?;
        Ok(Some(upid_from(&data)?))
    }

    pub(super) async fn adoption_power(&self, node: &str, vmid: u32) -> Result<AdoptionPower> {
        let status = self.guest_status(GuestKind::Vm, node, vmid).await?;
        if let Some(lock) = status.lock {
            return Err(Error::Locked { vmid, lock });
        }
        match (status.status.as_str(), status.qmpstatus.as_deref()) {
            ("stopped", None | Some("stopped")) => Ok(AdoptionPower::Stopped),
            ("running", _) => Ok(AdoptionPower::Running),
            _ => Err(refuse_copy(vmid, "guest power state is ambiguous")),
        }
    }

    /// Delete a verified, stopped source. Checkpoint the task and wait for its
    /// completion. An absent pool member alone does not prove deletion.
    pub async fn delete_adoption_source(
        &self,
        req: &ConfirmedAdoptionSource,
    ) -> Result<Option<Upid>> {
        let (node, power) = self.checked_retirement_source(req).await?;
        if !matches!(power, AdoptionPower::Stopped) {
            return Err(refuse_copy(req.source_vmid, "source is not stopped"));
        }
        self.purge_adoption_guest(&node, req.source_vmid)
            .await
            .map(Some)
    }

    // Callers must verify the exact guest and its stopped state before purging.
    pub(super) async fn purge_adoption_guest(&self, node: &str, vmid: u32) -> Result<Upid> {
        let data = self
            .send(
                Method::DELETE,
                &["nodes", node, "qemu", &vmid.to_string()],
                // Proxmox filters unreferenced image volumes by the target VMID.
                &[
                    ("purge", "1".into()),
                    ("destroy-unreferenced-disks", "1".into()),
                ],
                &[],
            )
            .await?;
        upid_from(&data)
    }
}
