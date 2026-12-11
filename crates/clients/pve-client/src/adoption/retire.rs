//! Fail-closed checks for retirement of an adoption source.

use serde_json::Value;
use std::collections::BTreeMap;

use super::{AdoptionCopyIdentity, AdoptionSourceIdentity, refuse_copy, smbios_uuid};
use crate::client::GuestKind;
use crate::{PveClient, Result, Upid};

/// Identities recorded for a confirmed adoption; confirmation is established by the caller.
#[derive(Debug, Clone)]
pub struct ConfirmedAdoptionSource {
    pub source_vmid: u32,
    pub source_identity: AdoptionSourceIdentity,
    pub copy_vmid: u32,
    pub copy_identity: AdoptionCopyIdentity,
}

impl PveClient {
    async fn checked_retirement_source(&self, req: &ConfirmedAdoptionSource) -> Result<String> {
        let refuse = |why| refuse_copy(req.source_vmid, why);
        if req.source_vmid == req.copy_vmid {
            return Err(refuse("source and copy are the same guest"));
        }
        self.guard().check_vmid(req.copy_vmid)?;
        let node = self
            .pool_member_node(GuestKind::Vm, req.copy_vmid)
            .await?
            .ok_or_else(|| refuse("copy is not in the pool"))?;
        let config: BTreeMap<String, Value> = self
            .get(
                &["nodes", &node, "qemu", &req.copy_vmid.to_string(), "config"],
                &[("current", "1".into())],
            )
            .await?;
        let text = |key: &str| config.get(key).and_then(Value::as_str).unwrap_or("");
        if smbios_uuid(text("smbios1")) != Some(req.copy_identity.smbios_uuid)
            || uuid::Uuid::parse_str(text("vmgenid"))
                .ok()
                .filter(|id| !id.is_nil())
                != Some(req.copy_identity.vmgenid)
            || !self.guard().has_tag(text("tags"))
            || config.contains_key("lock")
        {
            return Err(refuse("copy identity or ownership cannot be verified"));
        }
        let source = self
            .get_adoption_candidate(req.source_vmid)
            .await?
            .ok_or_else(|| refuse("source is missing, tagged, or outside the pool"))?;
        if source.identity.as_ref() != Some(&req.source_identity) {
            return Err(refuse("source identity or configuration changed"));
        }
        Ok(source.status)
    }

    /// Check a confirmed source; an already stopped source needs no task.
    /// Starting a stop is disabled until a verified fence can prevent replacement races.
    pub async fn stop_adoption_source(
        &self,
        req: &ConfirmedAdoptionSource,
    ) -> Result<Option<Upid>> {
        if self.checked_retirement_source(req).await? == "stopped" {
            return Ok(None);
        }
        Err(refuse_copy(
            req.source_vmid,
            "source retirement is not fenced",
        ))
    }

    /// Deletion remains disabled until a verified fence can prevent replacement races.
    pub async fn delete_adoption_source(
        &self,
        req: &ConfirmedAdoptionSource,
    ) -> Result<Option<Upid>> {
        let status = self.checked_retirement_source(req).await?;
        if status != "stopped" {
            return Err(refuse_copy(req.source_vmid, "source is not stopped"));
        }
        Err(refuse_copy(
            req.source_vmid,
            "source retirement is not fenced",
        ))
    }
}
