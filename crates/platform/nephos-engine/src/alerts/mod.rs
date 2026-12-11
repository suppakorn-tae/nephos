//! Alert checks: a periodic job raising and resolving alerts (MON-05).
//!
//! Four rules, each mapped to an `alerts.alert_type` allowed by the store's
//! check constraint:
//!   1. VM unexpectedly stopped          -> `vm_stopped`
//!   2. Filesystem over 90%              -> `fs_full`
//!   3. CPU over 95% for 15 minutes      -> `cpu_high`  (sustained condition)
//!   4. Volume disk missing              -> `storage_full` (closest fit: it is
//!      the storage-related alert type; the constraint has no "disk missing"
//!      type, see the PR body for the mapping rationale)
//!
//! Every rule raises at most one open alert per resource and type because the
//! store's [`alert_store::create`] is deduplicated by `resource_id +
//! alert_type` while open, and every rule resolves its alert when the
//! condition clears ([`alert_store::resolve`], idempotent).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use nephos_store::alerts as alert_store;
use pve_client::{
    AgentFilesystem, RrdConsolidation, RrdPoint, RrdTimeframe, VmSummary, VolumeOwner,
};
use sqlx::PgPool;
use time::OffsetDateTime;
use tracing::warn;
use uuid::Uuid;

/// Time between alert check passes.
pub const ALERT_INTERVAL: Duration = Duration::from_secs(60);

/// Filesystem usage above this fraction triggers `fs_full`.
const FS_FULL_FRACTION: f64 = 0.90;

/// CPU usage above this fraction triggers `cpu_high`.
const CPU_HIGH_FRACTION: f64 = 0.95;
/// How long CPU must stay above the fraction (seconds): a sustained condition.
const CPU_HIGH_WINDOW_SECS: i64 = 15 * 60;
/// RRD time frame used for the CPU check: covers the 15-minute window.
const CPU_RRD_TIMEFRAME: RrdTimeframe = RrdTimeframe::Hour;

/// Why an alert check did not complete.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Proxmox refused or failed a read-only metrics request.
    #[error("proxmox: {0}")]
    Proxmox(#[from] pve_client::Error),
    /// The database refused a query.
    #[error("database: {0}")]
    Database(#[from] sqlx::Error),
    /// The alert store rejected a create or resolve.
    #[error("alert store: {0}")]
    AlertStore(#[from] nephos_store::alerts::Error),
    /// A volume's stored placement could not be used to address its disk.
    #[error("invalid volume placement: {0}")]
    InvalidPlacement(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Where the alert job reads monitoring data from.
///
/// The real implementation is [`pve_client::PveClient`]; tests use a fake.
/// Every method is read-only and scoped to Nephos-managed objects (ISO-01).
#[async_trait]
pub trait MetricsSource: Send + Sync {
    /// Nephos-managed VMs with their current power status (ISO-01 filtered).
    async fn list_vms(&self) -> Result<Vec<VmSummary>>;
    /// The guest's mounted filesystems and usage (MON-03).
    async fn agent_filesystems(&self, vmid: u32) -> Result<Vec<AgentFilesystem>>;
    /// RRD statistics of a Nephos VM (MON-01).
    async fn vm_rrddata(
        &self,
        vmid: u32,
        timeframe: RrdTimeframe,
        cf: Option<RrdConsolidation>,
    ) -> Result<Vec<RrdPoint>>;
    /// Whether an independently owned volume disk still exists on storage.
    async fn volume_disk_exists(&self, owner: &VolumeOwner) -> Result<bool>;
}

#[async_trait]
impl MetricsSource for pve_client::PveClient {
    async fn list_vms(&self) -> Result<Vec<VmSummary>> {
        self.list_vms().await.map_err(Error::Proxmox)
    }

    async fn agent_filesystems(&self, vmid: u32) -> Result<Vec<AgentFilesystem>> {
        self.agent_filesystems(vmid).await.map_err(Error::Proxmox)
    }

    async fn vm_rrddata(
        &self,
        vmid: u32,
        timeframe: RrdTimeframe,
        cf: Option<RrdConsolidation>,
    ) -> Result<Vec<RrdPoint>> {
        self.vm_rrddata(vmid, timeframe, cf)
            .await
            .map_err(Error::Proxmox)
    }

    async fn volume_disk_exists(&self, owner: &VolumeOwner) -> Result<bool> {
        self.volume_disk_exists(owner).await.map_err(Error::Proxmox)
    }
}

/// One Nephos VM recorded in the database.
#[derive(Debug, sqlx::FromRow)]
struct DbVm {
    id: Uuid,
    project_id: Uuid,
    vmid: i32,
    desired_power: String,
}

/// The Nephos VMs recorded in the database.
async fn list_db_vms(pool: &PgPool) -> Result<Vec<DbVm>> {
    let rows: Vec<DbVm> = sqlx::query_as(
        "select r.id, r.project_id, vm.vmid, vm.desired_power
         from resources r
         join virtual_machines vm on vm.id = r.id
         where r.kind = 'vm' and r.deleting_at is null",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// One volume whose disk has been placed on storage.
#[derive(Debug, sqlx::FromRow)]
struct PlacedVolume {
    id: Uuid,
    project_id: Uuid,
    owner_vmid: i32,
    node: String,
    storage: String,
}

/// Placed volumes: their backing disk should exist on storage.
async fn list_placed_volumes(pool: &PgPool) -> Result<Vec<PlacedVolume>> {
    let rows: Vec<PlacedVolume> = sqlx::query_as(
        "select v.id, r.project_id,
                (r.status->'placement'->>'owner_vmid')::int as owner_vmid,
                (r.status->'placement'->>'node') as node,
                (r.status->'placement'->>'storage') as storage
         from volumes v
         join resources r on r.id = v.id
         where v.storage_id is not null
           and r.deleting_at is null
           and (r.status->'placement'->>'owner_vmid') is not null",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Resolves every open alert for `resource_id` and `alert_type`. Safe to run
/// twice: `alert_store::resolve` only acts while open and there is at most one
/// open alert per resource and type.
async fn resolve_open(pool: &PgPool, resource_id: Uuid, alert_type: &str) -> Result<()> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "select id from alerts where resource_id = $1 and alert_type = $2 and resolved_at is null",
    )
    .bind(resource_id)
    .bind(alert_type)
    .fetch_all(pool)
    .await?;
    for id in ids {
        alert_store::resolve(pool, id).await?;
    }
    Ok(())
}

/// Rule 1: a VM desired to run but not running in Proxmox is unexpectedly
/// stopped. Raising `vm_stopped`; resolving when it runs again.
async fn check_stopped_vms(pool: &PgPool, source: &dyn MetricsSource) -> Result<u64> {
    let vms = list_db_vms(pool).await?;
    let proxmox = source.list_vms().await?;
    let status_by_vmid: HashMap<u32, &VmSummary> = proxmox.iter().map(|v| (v.vmid, v)).collect();
    let mut raised = 0u64;
    for vm in &vms {
        if vm.desired_power != "running" {
            continue;
        }
        let stopped = match status_by_vmid.get(&(vm.vmid as u32)) {
            None => true, // gone from Proxmox while we want it running
            Some(summary) => summary.status.as_deref() != Some("running"),
        };
        if stopped {
            alert_store::create(
                pool,
                vm.project_id,
                vm.id,
                "vm_stopped",
                &format!("VM {} is unexpectedly stopped", vm.vmid),
            )
            .await?;
            raised += 1;
        } else {
            resolve_open(pool, vm.id, "vm_stopped").await?;
        }
    }
    Ok(raised)
}

/// Rule 2: a running VM whose guest filesystem is over 90% used.
/// Raises `fs_full`; resolves when all filesystems are under 90%.
async fn check_full_filesystems(pool: &PgPool, source: &dyn MetricsSource) -> Result<u64> {
    let vms = list_db_vms(pool).await?;
    let proxmox = source.list_vms().await?;
    let status_by_vmid: HashMap<u32, &VmSummary> = proxmox.iter().map(|v| (v.vmid, v)).collect();
    let mut raised = 0u64;
    for vm in &vms {
        let running = status_by_vmid
            .get(&(vm.vmid as u32))
            .map(|s| s.status.as_deref() == Some("running"))
            .unwrap_or(false);
        if !running {
            continue;
        }
        let full = source
            .agent_filesystems(vm.vmid as u32)
            .await?
            .iter()
            .any(fs_over_fraction);
        if full {
            alert_store::create(
                pool,
                vm.project_id,
                vm.id,
                "fs_full",
                &format!("VM {} filesystem over 90%", vm.vmid),
            )
            .await?;
            raised += 1;
        } else {
            resolve_open(pool, vm.id, "fs_full").await?;
        }
    }
    Ok(raised)
}

/// One filesystem over the fraction of its total size in use.
fn fs_over_fraction(fs: &AgentFilesystem) -> bool {
    let Some(total) = fs.total_bytes.filter(|t| *t > 0) else {
        return false;
    };
    let Some(used) = fs.used_bytes else {
        return false;
    };
    used as f64 / total as f64 > FS_FULL_FRACTION
}

/// Rule 3: a running VM whose CPU stayed over 95% for the last 15 minutes.
/// Raises `cpu_high`; resolves when CPU is no longer sustained that high.
async fn check_sustained_cpu(pool: &PgPool, source: &dyn MetricsSource) -> Result<u64> {
    let vms = list_db_vms(pool).await?;
    let proxmox = source.list_vms().await?;
    let status_by_vmid: HashMap<u32, &VmSummary> = proxmox.iter().map(|v| (v.vmid, v)).collect();
    let mut raised = 0u64;
    for vm in &vms {
        let running = status_by_vmid
            .get(&(vm.vmid as u32))
            .map(|s| s.status.as_deref() == Some("running"))
            .unwrap_or(false);
        if !running {
            continue;
        }
        let points = source
            .vm_rrddata(
                vm.vmid as u32,
                CPU_RRD_TIMEFRAME,
                Some(RrdConsolidation::Average),
            )
            .await?;
        let sustained = cpu_sustained_high(&points);
        if sustained {
            alert_store::create(
                pool,
                vm.project_id,
                vm.id,
                "cpu_high",
                &format!("VM {} CPU over 95% for 15 minutes", vm.vmid),
            )
            .await?;
            raised += 1;
        } else {
            resolve_open(pool, vm.id, "cpu_high").await?;
        }
    }
    Ok(raised)
}

/// `true` when every RRD sample in the last 15 minutes is above the CPU
/// fraction and at least one sample exists: a sustained condition.
fn cpu_sustained_high(points: &[RrdPoint]) -> bool {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let window_start = now - CPU_HIGH_WINDOW_SECS;
    let in_window: Vec<&RrdPoint> = points
        .iter()
        .filter(|p| p.time >= window_start && p.time <= now)
        .collect();
    !in_window.is_empty()
        && in_window
            .iter()
            .all(|p| p.cpu.is_some_and(|cpu| cpu > CPU_HIGH_FRACTION))
}

/// Rule 4: a placed volume whose backing disk is missing from storage.
/// Raises `storage_full` (the storage-related alert type); resolves when the
/// disk exists again.
async fn check_missing_volume_disks(pool: &PgPool, source: &dyn MetricsSource) -> Result<u64> {
    let volumes = list_placed_volumes(pool).await?;
    let mut raised = 0u64;
    for volume in &volumes {
        let owner = VolumeOwner::from_verified_reservation(
            u32::try_from(volume.owner_vmid)
                .map_err(|_| Error::InvalidPlacement("owner_vmid out of range".into()))?,
            "volume",
            &volume.node,
            &volume.storage,
        )?;
        let missing = !source.volume_disk_exists(&owner).await?;
        if missing {
            alert_store::create(
                pool,
                volume.project_id,
                volume.id,
                "storage_full",
                &format!("volume {} disk is missing", volume.id),
            )
            .await?;
            raised += 1;
        } else {
            resolve_open(pool, volume.id, "storage_full").await?;
        }
    }
    Ok(raised)
}

/// One alert check pass: evaluate every rule, raising and resolving as needed.
///
/// Returns the number of alerts raised this pass. Safe to run twice: the
/// store deduplicates open alerts and `resolve` is idempotent.
pub async fn check_once(pool: &PgPool, source: &dyn MetricsSource) -> Result<u64> {
    let mut raised = 0u64;
    raised += check_stopped_vms(pool, source).await?;
    raised += check_full_filesystems(pool, source).await?;
    raised += check_sustained_cpu(pool, source).await?;
    raised += check_missing_volume_disks(pool, source).await?;
    Ok(raised)
}

/// Runs [`check_once`] every `interval` until the task is cancelled.
///
/// Infrastructure errors (Proxmox unreachable, store failure) are logged and
/// the loop goes on; a pass never mutates Proxmox and only raises or resolves
/// alerts in the database.
pub async fn run_alert_checks(pool: PgPool, source: Arc<dyn MetricsSource>, interval: Duration) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        match check_once(&pool, &*source).await {
            Ok(n) if n > 0 => tracing::info!(alerts = n, "alert pass raised alerts"),
            Ok(_) => {}
            Err(error) => warn!(%error, "alert checks failed"),
        }
    }
}

#[cfg(test)]
mod tests;
