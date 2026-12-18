//! Read-only drift detection for Nephos-managed Proxmox VMs and SDN zones.
//! Findings are recorded in the audit log.
//!
//! ISO-01: the detector only ever reads the Nephos-managed set
//! ([`ProxmoxSource::list_vms`], backed by [`PveClient::list_vms`]), which
//! returns pool members that carry the Nephos tag and an in-range VMID.
//! Non-Nephos guests are never read and never flagged.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use nephos_store::audit::{ActorKind, NewAuditEntry, Outcome, record};
use pve_client::{VmSummary, Zone, ZoneSpec};
use serde_json::json;
use sqlx::PgPool;
use tracing::warn;
use uuid::Uuid;

/// Time between drift detection passes.
pub const DRIFT_INTERVAL: Duration = Duration::from_secs(900);

/// One end of the comparison: a Nephos-managed VM as known to Proxmox.
///
/// Sourced from [`PveClient::list_vms`], which is ISO-01 filtered.
pub type ProxmoxVm = VmSummary;

/// What kind of drift was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriftKind {
    /// The database knows the VM, but Proxmox does not (deleted out of band).
    Missing,
    /// Proxmox has a Nephos-managed VM the database lost track of.
    Extra,
    /// The object exists in both but some config differs.
    Changed,
}

impl DriftKind {
    pub fn as_str(self) -> &'static str {
        match self {
            DriftKind::Missing => "missing",
            DriftKind::Extra => "extra",
            DriftKind::Changed => "changed",
        }
    }
}

/// Drift repair: one repair rule per drift kind (`recreate`, `re-apply`,
/// report-only). [`repair_once`] applies each rule once per finding and lets
/// report-only kinds never write.
mod repair;
pub use repair::{RepairRule, repair_once};
mod zones;

/// A VM as known to the database.
#[derive(Debug, sqlx::FromRow)]
struct DbVm {
    id: Uuid,
    project_id: Uuid,
    name: String,
    vmid: i32,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("proxmox: {0}")]
    Proxmox(#[from] pve_client::Error),
    #[error("database: {0}")]
    Database(#[from] sqlx::Error),
    #[error("audit: {0}")]
    Store(#[from] nephos_store::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Where the detector reads the Nephos-managed Proxmox objects from.
///
/// The real implementation is [`pve_client::PveClient`]; tests use a fake.
/// Every method is read-only and scoped to Nephos-managed objects (ISO-01).
#[async_trait]
pub trait ProxmoxSource: Send + Sync {
    /// All Nephos-managed VMs in the pool (tagged, in-range VMID).
    /// Non-Nephos guests are never returned.
    async fn list_vms(&self) -> Result<Vec<VmSummary>>;
    /// Applied zones whose IDs match the Nephos SDN ownership rule.
    async fn list_running_zones(&self) -> Result<Vec<Zone>>;
    /// Whether an owned zone would be visible to the current token.
    async fn can_list_zone(&self, id: &str) -> Result<bool>;
}

#[async_trait]
impl ProxmoxSource for pve_client::PveClient {
    async fn list_vms(&self) -> Result<Vec<VmSummary>> {
        self.list_vms().await.map_err(Error::Proxmox)
    }

    async fn list_running_zones(&self) -> Result<Vec<Zone>> {
        self.list_running_zones().await.map_err(Error::Proxmox)
    }

    async fn can_list_zone(&self, id: &str) -> Result<bool> {
        self.can_list_zone(id).await.map_err(Error::Proxmox)
    }
}

/// One drift detection pass: compare the Nephos-managed Proxmox VMs with the
/// database and record one audit finding per drifted object.
///
/// Returns the number of findings recorded. Safe to run twice: each pass
/// appends its own audit rows and never mutates Proxmox or the database.
pub async fn drift_once(pool: &PgPool, source: &dyn ProxmoxSource) -> Result<u64> {
    let proxmox = source.list_vms().await?;
    let db_vms = list_db_vms(pool).await?;

    let by_vmid: std::collections::HashMap<u32, &VmSummary> =
        proxmox.iter().map(|v| (v.vmid, v)).collect();
    let db_vmids: std::collections::HashSet<i32> = db_vms.iter().map(|v| v.vmid).collect();

    let mut findings = 0u64;

    for vm in &db_vms {
        match by_vmid.get(&(vm.vmid as u32)) {
            None => {
                record_finding(
                    pool,
                    "virtual_machine",
                    Some(vm.project_id),
                    Some(vm.id),
                    json!({
                        "drift_kind": "missing",
                        "vmid": vm.vmid,
                        "name": vm.name,
                    }),
                )
                .await?;
                findings += 1;
            }
            Some(summary) => {
                if summary.name.as_deref() != Some(vm.name.as_str()) {
                    record_finding(
                        pool,
                        "virtual_machine",
                        Some(vm.project_id),
                        Some(vm.id),
                        json!({
                            "drift_kind": "changed",
                            "vmid": vm.vmid,
                            "name": vm.name,
                            "proxmox_name": summary.name,
                        }),
                    )
                    .await?;
                    findings += 1;
                }
            }
        }
    }

    for summary in &proxmox {
        if !db_vmids.contains(&(summary.vmid as i32)) {
            record_finding(
                pool,
                "virtual_machine",
                None,
                None,
                json!({
                    "drift_kind": "extra",
                    "vmid": summary.vmid,
                    "name": summary.name,
                    "node": summary.node,
                }),
            )
            .await?;
            findings += 1;
        }
    }

    Ok(findings)
}

/// The Nephos-managed VMs recorded in the database.
async fn list_db_vms(pool: &PgPool) -> Result<Vec<DbVm>> {
    let rows: Vec<DbVm> = sqlx::query_as(
        "select r.id, r.project_id, r.name, vm.vmid
         from resources r
         join virtual_machines vm on vm.id = r.id
         where r.kind = 'vm' and r.deleting_at is null",
    )
    .fetch_all(pool)
    .await
    .map_err(Error::Database)?;
    Ok(rows)
}

/// Records one drift finding as an audit row (`drift.detected`, system actor).
async fn record_finding(
    pool: &PgPool,
    target_kind: &str,
    project_id: Option<Uuid>,
    target_id: Option<Uuid>,
    detail: serde_json::Value,
) -> Result<()> {
    record(
        pool,
        &NewAuditEntry {
            actor_kind: ActorKind::System,
            actor_id: None,
            actor_name: "nephos-engine".into(),
            project_id,
            action: "drift.detected".into(),
            target_kind: Some(target_kind.into()),
            target_id,
            operation_id: None,
            outcome: Outcome::Ok,
            source_ip: None,
            detail: Some(detail),
        },
    )
    .await
    .map_err(Error::Store)?;
    Ok(())
}

/// Checks VM and SDN zone drift every `interval` until the task is cancelled.
///
/// Infrastructure errors (Proxmox unreachable, audit write failure) are
/// logged and the loop goes on; a pass never mutates anything.
pub async fn run_drift_detector<F>(
    pool: PgPool,
    source: Arc<dyn ProxmoxSource>,
    zone_spec: F,
    interval: Duration,
) where
    F: Fn(String, u32) -> ZoneSpec + Send + Sync + 'static,
{
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        for (kind, result) in [
            ("vm", drift_once(&pool, &*source).await),
            ("sdn_zone", zones::detect(&pool, &*source, &zone_spec).await),
        ] {
            match result {
                Ok(n) if n > 0 => {
                    tracing::info!(kind, findings = n, "drift pass recorded findings")
                }
                Ok(_) => {}
                Err(error) => warn!(kind, %error, "drift detection failed"),
            }
        }
    }
}

#[cfg(test)]
mod tests;
