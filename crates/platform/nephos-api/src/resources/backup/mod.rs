//! Backup actions of a Virtual Machine (STO-07, STO-08, UC-13): back it up
//! now, list its backups, and restore a backup as a new Virtual Machine.
//!
//! The `backups` table is Nephos's record of a backup file; the provider
//! crate (`nephos-prov-vm`) runs the guarded pve-client calls. The list
//! merges both sources: a stored row whose file Proxmox also lists is one
//! record, not two.
//!
//! * `GET /api/projects/{id}/vm/{vm}/backups?storage=…` lists the backups:
//!   the stored rows of this Virtual Machine plus the files Proxmox holds on
//!   the storage, merged without duplicates, newest first.
//! * `POST /api/projects/{id}/vm/{vm}/backups` backs the Virtual Machine up
//!   now: one Proxmox `vzdump` task, answered `201` once Proxmox finished,
//!   with one `backups` row recorded for the file it created.
//! * `POST /api/projects/{id}/vm/{vm}/backups/restore` restores one backup
//!   as a **new** Virtual Machine at a fresh VMID (pve-client refuses a VMID
//!   that is already a Nephos Virtual Machine); the original is untouched.
//! * `GET /api/projects/{id}/backups/uncovered-volumes` warns (STO-08) about
//!   the project's block volumes that no backup covers: `vzdump` backs the
//!   Virtual Machines' disks, so a volume is covered only while a Virtual
//!   Machine is attached to it. This one is project-scoped and read-only —
//!   it never asks Proxmox.
//!
//! A non-member — or a Virtual Machine the project does not have — receives
//! `404` before Proxmox is asked (ACC-01); a Proxmox failure is a sanitized
//! `502`, its absence `503`.

use axum::Router;
use axum::middleware;
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::AppState;

mod errors;
mod handlers;
mod state;
mod store;
mod uncovered;

pub use errors::BackupError;
pub use handlers::{back_up_vm, list_vm_backups, restore_vm_backup};
pub use uncovered::list_uncovered_volumes;
// The utoipa path docs live next to the handlers; the OpenApi derive in
// `crate::openapi` reaches them through this module's re-exports.
#[allow(unused_imports)]
pub use handlers::{__path_back_up_vm, __path_list_vm_backups, __path_restore_vm_backup};
#[allow(unused_imports)]
pub use uncovered::__path_list_uncovered_volumes;

/// Path of `GET|POST /api/projects/{id}/vm/{vm}/backups`.
pub const BACKUP_LIST_PATH: &str = "/api/projects/{id}/vm/{vm}/backups";
/// Path of `POST /api/projects/{id}/vm/{vm}/backups/restore`.
pub const BACKUP_RESTORE_PATH: &str = "/api/projects/{id}/vm/{vm}/backups/restore";
/// Path of `GET /api/projects/{id}/backups/uncovered-volumes`.
pub const BACKUP_UNCOVERED_VOLUMES_PATH: &str = "/api/projects/{id}/backups/uncovered-volumes";

/// One backup of a Virtual Machine, as the API returns it: a stored `backups`
/// row, a file found in Proxmox, or both merged into this one record.
#[derive(Debug, Serialize, ToSchema)]
pub struct BackupView {
    /// Nephos's row id; `null` for a backup found only in Proxmox.
    pub id: Option<Uuid>,
    /// The Virtual Machine's id.
    pub vm: Uuid,
    /// The VMID at backup time.
    pub vmid: u32,
    /// The backup's volume id (`storage:file`); the restore action's
    /// identifier.
    pub volid: String,
    /// The size in bytes, when known.
    pub size_bytes: Option<i64>,
    /// When the backup started (UTC), for a stored backup.
    pub started_at: Option<OffsetDateTime>,
    /// When the backup finished (UTC), when known.
    pub finished_at: Option<OffsetDateTime>,
    /// True when Nephos stores this backup (a `backups` row).
    pub stored: bool,
}

/// One block volume no backup covers (STO-08): a volume of the project that
/// is not attached to a Virtual Machine, so no `vzdump` of a Virtual Machine
/// includes it.
#[derive(Debug, Serialize, ToSchema)]
pub struct UncoveredVolumeView {
    /// The volume's id.
    pub id: Uuid,
    /// The volume's name in the project.
    pub name: String,
    /// The volume's size in GiB.
    pub size_gib: i32,
}

/// The body of the back up now route: the storage to write to and an
/// optional backup mode.
#[derive(Debug, Deserialize, ToSchema)]
pub struct BackUpNowRequest {
    /// The backup storage to write to, e.g. `nas-backup`.
    pub storage: String,
    /// The backup mode: `snapshot`, `suspend` or `stop`; unset leaves the
    /// Proxmox default.
    #[serde(default)]
    pub mode: Option<String>,
}

/// The query of the list route: the storage to scan in Proxmox.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ListBackupsQuery {
    /// The backup storage to scan in Proxmox, e.g. `nas-backup`.
    pub storage: Option<String>,
}

/// The body of the restore route: the backup to restore as a new Virtual
/// Machine.
#[derive(Debug, Deserialize, ToSchema)]
pub struct RestoreBackupRequest {
    /// The backup's volume id (`storage:file`), as the list returns it.
    pub volid: String,
}

/// What a restore did: one new Virtual Machine at a fresh VMID.
#[derive(Debug, Serialize, ToSchema)]
pub struct RestoreView {
    /// The source Virtual Machine's id.
    pub vm: Uuid,
    /// The backup that was restored.
    pub volid: String,
    /// The fresh VMID the new Virtual Machine was restored at.
    pub new_vmid: u32,
    /// What happened, in user words.
    pub message: String,
}

/// The backup sub-router, with caller resolution ahead of the handlers.
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(BACKUP_LIST_PATH, get(list_vm_backups).post(back_up_vm))
        .route(BACKUP_RESTORE_PATH, post(restore_vm_backup))
        .route(BACKUP_UNCOVERED_VOLUMES_PATH, get(list_uncovered_volumes))
        .layer(middleware::from_fn_with_state(
            state,
            crate::auth::resolve_caller,
        ))
}

#[cfg(test)]
#[path = "../backup_tests.rs"]
mod backup_tests;
