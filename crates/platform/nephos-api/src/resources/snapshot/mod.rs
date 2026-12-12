//! Snapshots of a Virtual Machine and its attached volumes (STO-05, UC-13).
//!
//! One Proxmox QEMU snapshot covers the Virtual Machine and its attached
//! volumes together, so the API takes, lists, deletes and rolls back
//! snapshots of a Virtual Machine over the `snapshots` table: the row is
//! Nephos's record, the provider crate (`nephos-prov-vm`) runs the guarded
//! pve-client calls.
//!
//! * `GET|POST /api/projects/{id}/vm/{vm}/snapshots` list and take. A take
//!   answers `201` once Proxmox finished; the name follows the Proxmox rule
//!   (a letter first, then letters, digits, `-` or `_`, 2-40 characters) and
//!   `vmstate: true` includes the Virtual Machine's memory state (RAM).
//! * `DELETE /api/projects/{id}/vm/{vm}/snapshots/{snapshot}` removes one;
//!   a snapshot already gone in Proxmox is a clean success.
//! * `POST /api/projects/{id}/vm/{vm}/snapshots/{snapshot}/rollback` is the
//!   roll back action: a running Virtual Machine is stopped first and the
//!   answer says so (`stopped_first`).
//!
//! A non-member — or a Virtual Machine the project does not have — receives
//! `404` before Proxmox is asked (ACC-01); a Proxmox failure is a sanitized
//! `502`, its absence `503`.

use axum::Router;
use axum::middleware;
use axum::routing::{delete, get, post};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;

mod errors;
mod handlers;
mod restore;
pub use restore::{__path_restore_vm_snapshot, RestoreSnapshotRequest, restore_vm_snapshot};

pub use errors::SnapshotError;
pub use handlers::{
    create_vm_snapshot, delete_vm_snapshot, list_vm_snapshots, rollback_vm_snapshot,
};
// The utoipa path docs live next to the handlers; the OpenApi derive in
// `crate::openapi` reaches them through this module's re-exports.
#[allow(unused_imports)]
pub use handlers::{
    __path_create_vm_snapshot, __path_delete_vm_snapshot, __path_list_vm_snapshots,
    __path_rollback_vm_snapshot,
};

/// Path of `GET|POST /api/projects/{id}/vm/{vm}/snapshots`.
pub const SNAPSHOT_LIST_PATH: &str = "/api/projects/{id}/vm/{vm}/snapshots";
/// Path of `DELETE /api/projects/{id}/vm/{vm}/snapshots/{snapshot}`.
pub const SNAPSHOT_PATH: &str = "/api/projects/{id}/vm/{vm}/snapshots/{snapshot}";
/// Path of `POST /api/projects/{id}/vm/{vm}/snapshots/{snapshot}/rollback`.
pub const SNAPSHOT_ROLLBACK_PATH: &str = "/api/projects/{id}/vm/{vm}/snapshots/{snapshot}/rollback";

/// One snapshot of a Virtual Machine, as the API returns it.
#[derive(Debug, Serialize, ToSchema)]
pub struct SnapshotView {
    /// The snapshot's id.
    pub id: Uuid,
    /// The Virtual Machine's id.
    pub vm: Uuid,
    /// The snapshot name in Proxmox.
    pub name: String,
    /// The description, if any.
    pub description: Option<String>,
    /// Who took the snapshot, if still known.
    pub created_by: Option<Uuid>,
    /// When the snapshot was taken (UTC).
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// The body of the take route: the snapshot name, whether to include the
/// Virtual Machine's memory state (RAM) and an optional description.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateSnapshotRequest {
    /// The snapshot name: 2-40 characters, a letter first, then letters,
    /// digits, `-` or `_`.
    pub name: String,
    /// Include the memory state (RAM); `false` or unset takes a disk-only
    /// snapshot. Only meaningful while the Virtual Machine runs.
    #[serde(default)]
    pub vmstate: Option<bool>,
    /// A human-readable description.
    #[serde(default)]
    pub description: Option<String>,
}

/// What a roll back did. `stopped_first` is `true` when the Virtual Machine
/// was running and had to be stopped before the roll back; `message` says so.
#[derive(Debug, Serialize, ToSchema)]
pub struct RollbackView {
    /// The Virtual Machine's id.
    pub vm: Uuid,
    /// The snapshot's id.
    pub snapshot: Uuid,
    /// Whether the Virtual Machine was running and had to be stopped first.
    pub stopped_first: bool,
    /// What happened, in user words; it says so when the VM was stopped.
    pub message: String,
}

/// The snapshot sub-router, with caller resolution ahead of the handlers.
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(
            SNAPSHOT_LIST_PATH,
            get(list_vm_snapshots).post(create_vm_snapshot),
        )
        .route(SNAPSHOT_PATH, delete(delete_vm_snapshot))
        .route(SNAPSHOT_ROLLBACK_PATH, post(rollback_vm_snapshot))
        .route(
            "/api/projects/{id}/vm/{vm}/snapshots/{snapshot}/restore",
            post(restore_vm_snapshot),
        )
        .layer(middleware::from_fn_with_state(
            state,
            crate::auth::resolve_caller,
        ))
}

#[cfg(test)]
#[path = "../snapshot_tests.rs"]
mod snapshot_tests;
