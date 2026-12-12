//! Desired per-VM backup schedule read and reconciled by the engine.

use serde::{Deserialize, Serialize};
use sqlx::{PgPool, types::Json};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{Error, Result};

/// An optional local-time Proxmox schedule. An omitted weekday means daily.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct VmBackupSchedule {
    /// Time of day as HH:MM in the Proxmox nodes' time zone.
    pub time: String,
    /// Weekday (mon, tue, wed, thu, fri, sat or sun), or null for daily.
    pub weekday: Option<String>,
    /// Number of marked backup archives to keep, at least one.
    pub keep: u16,
}

impl VmBackupSchedule {
    /// Validates and renders the restricted Proxmox calendar expression.
    pub fn calendar(&self) -> Option<String> {
        let &[h1, h2, b':', m1, m2] = self.time.as_bytes() else {
            return None;
        };
        let (hour, minute) = ([h1, h2], [m1, m2]);
        if self.keep == 0
            || !hour.iter().chain(&minute).all(u8::is_ascii_digit)
            || hour > *b"23"
            || minute > *b"59"
        {
            return None;
        }
        match self.weekday.as_deref() {
            None => Some(self.time.clone()),
            Some(day @ ("mon" | "tue" | "wed" | "thu" | "fri" | "sat" | "sun")) => {
                Some(format!("{day} {}", self.time))
            }
            Some(_) => None,
        }
    }
}

/// Sync a managed schedule under the same VM row lock used by deletion and
/// spec edits. A retry reads the current desired setting and finds the job by ID.
pub async fn sync_vm_backup_schedule(
    pool: &PgPool,
    pve: &pve_client::PveClient,
    id: Uuid,
) -> Result<()> {
    let mut tx = pool.begin().await?;
    let desired: Option<(i32, Option<Json<VmBackupSchedule>>)> = sqlx::query_as(
        "select v.vmid, v.backup_schedule from virtual_machines v
         join resources r on r.id = v.id
         where v.id = $1 and v.backup_schedule_managed and r.deleting_at is null
           and (v.backup_schedule is null or r.phase in ('ready', 'updating'))
         for update of v skip locked",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((vmid, schedule)) = desired else {
        return Ok(());
    };
    let vmid = u32::try_from(vmid).map_err(|_| Error::BadRowValue {
        column: "vmid",
        value: vmid.to_string(),
    })?;
    if let Some(Json(schedule)) = schedule {
        let calendar = schedule.calendar().ok_or_else(|| Error::BadRowValue {
            column: "backup_schedule",
            value: "invalid calendar or keep count".into(),
        })?;
        pve.sync_vm_backup_schedule(id, vmid, &calendar, usize::from(schedule.keep))
            .await?;
    } else {
        pve.remove_vm_backup_schedule(id, vmid).await?;
        sqlx::query("update virtual_machines set backup_schedule_managed = false where id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}
