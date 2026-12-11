//! Drift repair: one repair rule per drift kind (ARC-04).
//!
//! `repair_once` silently re-detects drift (no `drift.detected` rows -- that
//! is the detector's job) and applies the per-kind rule to each finding that
//! has no `drift.repaired` audit row yet, so every rule acts once per drift
//! (ARC-03):
//!
//! - `missing` -> **recreate**: the database still wants the VM. Creating an
//!   object that is gone from Proxmox destroys nothing, so the kind marks
//!   creation safe. Recorded as `drift.repaired` (repair `recreate`).
//! - `changed` -> **re-apply**: the database is the source of truth (ARC-02),
//!   so converging Proxmox back to the desired spec destroys nothing; the
//!   kind marks re-apply safe. Recorded as `drift.repaired` (repair `re-apply`).
//! - `extra` -> **report-only**: deleting an object the database does not know
//!   is destructive, and the `extra` kind does not mark deletion safe, so
//!   nothing is written -- no audit row, no Proxmox call.
//!
//! The `ProxmoxSource` is read-only by design (ISO-01): repair records the
//! repair decision in the audit log. Executing recreate/re-apply against
//! Proxmox itself needs a write-capable source and stays out of this issue;
//! wiring `repair_once` into the periodic worker loop is a follow-up.

use std::collections::HashMap;
use std::collections::HashSet;

use nephos_store::audit::{ActorKind, NewAuditEntry, Outcome, record};
use pve_client::VmSummary;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::{DriftKind, Error, ProxmoxSource, Result};

/// What the repair of one drift kind does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairRule {
    /// Re-create the Proxmox object from the database spec (additive: the
    /// object is gone from Proxmox, so nothing is destroyed).
    Recreate,
    /// Re-apply the database's desired spec to the Proxmox object (ARC-02:
    /// the database is the source of truth; convergence destroys nothing).
    Reapply,
    /// Record the drift and stop: never write to the database or Proxmox.
    /// The default for destructive repairs (delete, stop, migrate ...).
    ReportOnly,
}

impl RepairRule {
    /// The rule for each drift kind, per ARC-04.
    ///
    /// `extra` defaults to report-only: deleting an object Proxmox holds but
    /// the database does not know about is destructive, and the `extra` kind
    /// does not mark deletion safe.
    pub fn for_kind(kind: DriftKind) -> Self {
        match kind {
            DriftKind::Missing => RepairRule::Recreate,
            DriftKind::Changed => RepairRule::Reapply,
            DriftKind::Extra => RepairRule::ReportOnly,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            RepairRule::Recreate => "recreate",
            RepairRule::Reapply => "re-apply",
            RepairRule::ReportOnly => "report-only",
        }
    }
}

/// One drifted object found by the silent comparison (no audit rows yet).
#[derive(Debug, Clone)]
struct Finding {
    kind: DriftKind,
    /// The database resource the drift belongs to, if any.
    target_id: Option<Uuid>,
    project_id: Option<Uuid>,
    vmid: i32,
    name: String,
    /// Proxmox's current name (`changed` only).
    proxmox_name: Option<String>,
}

/// A VM as known to the database.
#[derive(Debug, sqlx::FromRow)]
struct DbVm {
    id: Uuid,
    project_id: Uuid,
    name: String,
    vmid: i32,
}

/// One drift repair pass.
///
/// Returns the number of repairs applied this pass (one per previously
/// unresolved finding whose kind is not report-only). Safe to run twice:
/// the second pass finds its own repairs already recorded and acts once.
pub async fn repair_once(pool: &PgPool, source: &dyn ProxmoxSource) -> Result<u64> {
    let proxmox = source.list_vms().await?;
    let db_vms = list_db_vms(pool).await?;

    let by_vmid: HashMap<u32, &VmSummary> = proxmox.iter().map(|v| (v.vmid, v)).collect();
    let db_vmids: HashSet<i32> = db_vms.iter().map(|v| v.vmid).collect();

    let mut findings: Vec<Finding> = Vec::new();
    for vm in &db_vms {
        match by_vmid.get(&(vm.vmid as u32)) {
            None => findings.push(Finding {
                kind: DriftKind::Missing,
                target_id: Some(vm.id),
                project_id: Some(vm.project_id),
                vmid: vm.vmid,
                name: vm.name.clone(),
                proxmox_name: None,
            }),
            Some(summary) if summary.name.as_deref() != Some(vm.name.as_str()) => {
                findings.push(Finding {
                    kind: DriftKind::Changed,
                    target_id: Some(vm.id),
                    project_id: Some(vm.project_id),
                    vmid: vm.vmid,
                    name: vm.name.clone(),
                    proxmox_name: summary.name.clone(),
                })
            }
            _ => {}
        }
    }
    for summary in &proxmox {
        if !db_vmids.contains(&(summary.vmid as i32)) {
            findings.push(Finding {
                kind: DriftKind::Extra,
                target_id: None,
                project_id: None,
                vmid: summary.vmid as i32,
                name: summary.name.clone().unwrap_or_default(),
                proxmox_name: None,
            })
        }
    }

    let mut repaired = 0u64;
    for finding in findings {
        if already_repaired(pool, finding.kind, finding.vmid).await? {
            continue; // this rule already acted on this drift
        }
        match RepairRule::for_kind(finding.kind) {
            RepairRule::Recreate | RepairRule::Reapply => {
                record_repair(pool, &finding).await?;
                repaired += 1;
            }
            RepairRule::ReportOnly => {
                // Intentionally nothing: report-only kinds never write.
            }
        }
    }
    Ok(repaired)
}

/// Whether this drift (`drift_kind` + `vmid`) was already repaired.
async fn already_repaired(pool: &PgPool, kind: DriftKind, vmid: i32) -> Result<bool> {
    let repaired: bool = sqlx::query_scalar(
        "select exists (
             select 1 from audit_log
             where action = 'drift.repaired'
               and detail->>'drift_kind' = $1
               and detail->>'vmid' = $2
         )",
    )
    .bind(kind.as_str())
    .bind(vmid.to_string())
    .fetch_one(pool)
    .await
    .map_err(Error::Database)?;
    Ok(repaired)
}

/// Records one applied repair as an audit row (`drift.repaired`, system actor).
async fn record_repair(pool: &PgPool, finding: &Finding) -> Result<()> {
    let rule = RepairRule::for_kind(finding.kind);
    record(
        pool,
        &NewAuditEntry {
            actor_kind: ActorKind::System,
            actor_id: None,
            actor_name: "nephos-engine".into(),
            project_id: finding.project_id,
            action: "drift.repaired".into(),
            target_kind: Some("virtual_machine".into()),
            target_id: finding.target_id,
            operation_id: None,
            outcome: Outcome::Ok,
            source_ip: None,
            detail: Some(json!({
                "drift_kind": finding.kind.as_str(),
                "repair": rule.as_str(),
                "vmid": finding.vmid,
                "name": finding.name,
                "proxmox_name": finding.proxmox_name,
            })),
        },
    )
    .await
    .map_err(Error::Store)?;
    Ok(())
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
