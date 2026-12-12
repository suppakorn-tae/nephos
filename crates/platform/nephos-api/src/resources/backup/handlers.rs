//! The backup handlers: back up now, list (stored + found, merged), restore
//! as new (STO-07, STO-08). The guard runs first — a non-member or an
//! unknown Virtual Machine is a `404` before Proxmox is asked (ACC-01); a
//! failed action records nothing, so a retry is clean.

use std::collections::HashSet;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, ErrorView, project_member};

use super::errors::{BackupError, provider_error};
use super::store::{self, BackupRow};
use super::{BackUpNowRequest, BackupView, ListBackupsQuery, RestoreBackupRequest, RestoreView};

/// The storage name rule (the pve-client's): 1-64 characters, letters,
/// digits, `_`, `.`, `+` or `-`.
fn valid_storage(storage: &str) -> bool {
    !storage.is_empty()
        && storage.len() <= 64
        && storage
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '+' | '-'))
}

/// The vzdump modes Proxmox accepts.
fn valid_mode(mode: &str) -> bool {
    matches!(mode, "snapshot" | "suspend" | "stop")
}

/// The storage and the file of a backup volume id like
/// `nas-backup:backup/vzdump-qemu-10001-2024_01_01-010000.vma.zst`: the
/// restore's `file` is everything after the storage, the path Proxmox knows
/// the backup by within it.
fn split_backup_volid(volid: &str) -> Option<(&str, &str)> {
    let (storage, file) = volid.split_once(':')?;
    (valid_storage(storage) && !file.is_empty()).then_some((storage, file))
}

/// The VMID a backup volume id names (`vzdump-qemu-10001-...`), so a restore
/// can check the backup belongs to the Virtual Machine in the path.
fn backup_vmid(volid: &str) -> Option<u32> {
    let file = volid.split_once(':')?.1.rsplit('/').next()?;
    let rest = file
        .strip_prefix("vzdump-qemu-")
        .or_else(|| file.strip_prefix("vzdump-lxc-"))?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    (!digits.is_empty())
        .then_some(digits)
        .and_then(|d| d.parse().ok())
}

/// Merges the stored rows with the files Proxmox lists: a file both sources
/// hold is one record (the stored one), newest first.
fn merge_views(
    vm: Uuid,
    stored: Vec<BackupRow>,
    found: Vec<pve_client::BackupEntry>,
) -> Vec<BackupView> {
    let mut views: Vec<BackupView> = stored.into_iter().map(BackupRow::into_view).collect();
    let mut known: HashSet<String> = HashSet::new();
    for view in &views {
        known.insert(view.volid.clone());
    }
    for entry in found {
        if known.insert(entry.volid.clone()) {
            views.push(BackupView {
                id: None,
                vm,
                vmid: entry.vmid,
                volid: entry.volid,
                size_bytes: entry.size.and_then(|size| i64::try_from(size).ok()),
                started_at: None,
                finished_at: None,
                stored: false,
            });
        }
    }
    // Newest first; the volume id breaks ties, so the order is stable.
    views.sort_by(|a, b| {
        b.started_at
            .cmp(&a.started_at)
            .then_with(|| a.volid.cmp(&b.volid))
    });
    views
}

/// The stored rows of a Virtual Machine plus the files Proxmox holds on
/// `storage`, merged into one list without duplicates.
async fn list_backups(
    state: &AppState,
    pool: &PgPool,
    vm: Uuid,
    vmid: u32,
    storage: &str,
) -> Result<Vec<BackupView>, BackupError> {
    let stored = store::stored_backups(pool, vm).await?;
    let source = state.vm_backups_source().await?;
    let found = source
        .list_backups(vmid, storage)
        .await
        .map_err(provider_error)?;
    Ok(merge_views(vm, stored, found))
}

/// `GET /api/projects/{id}/vm/{vm}/backups?storage=…` the backups of one
/// Virtual Machine: the stored rows plus the files Proxmox holds on the
/// storage, merged without duplicates, newest first.
#[utoipa::path(
    get,
    path = "/api/projects/{id}/vm/{vm}/backups",
    tag = "resources",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("vm" = Uuid, Path, description = "The Virtual Machine's id"),
        ListBackupsQuery,
    ),
    responses(
        (status = 200, description = "The backups, newest first", body = Vec<BackupView>),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 404, description = "Not a member, or no such Virtual Machine in the project", body = ErrorView),
        (status = 422, description = "The storage query is missing or invalid", body = ErrorView),
        (status = 502, description = "Proxmox refused or failed the list", body = ErrorView),
        (status = 503, description = "Proxmox could not be reached, or backups are not set up", body = ErrorView),
    )
)]
pub async fn list_vm_backups(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, vm)): Path<(Uuid, Uuid)>,
    Query(query): Query<ListBackupsQuery>,
) -> Result<Json<Vec<BackupView>>, BackupError> {
    let pool = state.db().pool();
    // A non-member receives the same 404 as an unknown project (ACC-01).
    project_member(pool, &caller, project).await?;
    let vmid = store::vm_vmid(pool, project, vm).await?;
    let storage = query
        .storage
        .as_deref()
        .map(str::trim)
        .filter(|storage| !storage.is_empty())
        .ok_or(BackupError::Invalid {
            reason: "the storage is required",
            hint: "pass ?storage=<name>, the backup storage to scan",
        })?;
    if !valid_storage(storage) {
        return Err(BackupError::Invalid {
            reason: "the storage name is not valid",
            hint: "it is 1-64 characters: letters, digits, - . + or _",
        });
    }
    Ok(Json(list_backups(&state, pool, vm, vmid, storage).await?))
}

/// `POST /api/projects/{id}/vm/{vm}/backups` back one Virtual Machine up
/// now: exactly one Proxmox `vzdump` task, answered `201` once Proxmox
/// finished, with one `backups` row recorded for the file it created. A
/// failed action records nothing, so a retry is clean.
#[utoipa::path(
    post,
    path = "/api/projects/{id}/vm/{vm}/backups",
    tag = "resources",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("vm" = Uuid, Path, description = "The Virtual Machine's id"),
    ),
    request_body = BackUpNowRequest,
    responses(
        (status = 201, description = "The backup; Proxmox finished it and Nephos stored the row", body = BackupView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Viewers cannot back up", body = ErrorView),
        (status = 404, description = "Not a member, or no such Virtual Machine in the project", body = ErrorView),
        (status = 409, description = "The Virtual Machine is busy", body = ErrorView),
        (status = 422, description = "The storage or the mode is invalid", body = ErrorView),
        (status = 502, description = "Proxmox refused or failed the backup", body = ErrorView),
        (status = 503, description = "Proxmox could not be reached, or backups are not set up", body = ErrorView),
        (status = 504, description = "The backup task is still running on Proxmox", body = ErrorView),
    )
)]
pub async fn back_up_vm(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, vm)): Path<(Uuid, Uuid)>,
    Json(body): Json<BackUpNowRequest>,
) -> Result<(StatusCode, Json<BackupView>), BackupError> {
    let pool = state.db().pool();
    let member = project_member(pool, &caller, project).await?;
    member.require_write()?;
    let storage = body.storage.trim();
    if !valid_storage(storage) {
        return Err(BackupError::Invalid {
            reason: "the storage name is not valid",
            hint: "it is 1-64 characters: letters, digits, - . + or _",
        });
    }
    if let Some(mode) = body.mode.as_deref()
        && !valid_mode(mode)
    {
        return Err(BackupError::Invalid {
            reason: "the backup mode is not valid",
            hint: "it is snapshot, suspend or stop",
        });
    }
    let vmid = store::vm_vmid(pool, project, vm).await?;
    let source = state.vm_backups_source().await?;
    let spec = nephos_prov_vm::BackupNowSpec {
        storage: storage.to_owned(),
        mode: body.mode,
    };
    // The task runs once and is waited for; a failure records no row.
    let started_at = OffsetDateTime::now_utc();
    let entry = source
        .back_up_now(vmid, &spec)
        .await
        .map_err(provider_error)?;
    let finished_at = OffsetDateTime::now_utc();
    let row =
        store::insert_backup_row(pool, vm, project, vmid, &entry, started_at, finished_at).await?;
    Ok((StatusCode::CREATED, Json(row.into_view())))
}

/// `POST /api/projects/{id}/vm/{vm}/backups/restore` restore one backup as
/// a **new** Virtual Machine: a fresh VMID from the Nephos range is
/// allocated and the restore runs once (pve-client refuses a VMID that is
/// already a Nephos Virtual Machine); the original is untouched.
#[utoipa::path(
    post,
    path = "/api/projects/{id}/vm/{vm}/backups/restore",
    tag = "resources",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("vm" = Uuid, Path, description = "The Virtual Machine's id"),
    ),
    request_body = RestoreBackupRequest,
    responses(
        (status = 201, description = "Restored as a new Virtual Machine at `new_vmid`", body = RestoreView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Viewers cannot restore", body = ErrorView),
        (status = 404, description = "Not a member, or no such Virtual Machine in the project", body = ErrorView),
        (status = 409, description = "The Virtual Machine is busy, or no VMID is free", body = ErrorView),
        (status = 422, description = "The backup volume id is invalid or belongs to another Virtual Machine", body = ErrorView),
        (status = 502, description = "Proxmox refused or failed the restore", body = ErrorView),
        (status = 503, description = "Proxmox could not be reached, or backups are not set up", body = ErrorView),
        (status = 504, description = "The restore task is still running on Proxmox", body = ErrorView),
    )
)]
pub async fn restore_vm_backup(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, vm)): Path<(Uuid, Uuid)>,
    Json(body): Json<RestoreBackupRequest>,
) -> Result<(StatusCode, Json<RestoreView>), BackupError> {
    let pool = state.db().pool();
    let member = project_member(pool, &caller, project).await?;
    member.require_write()?;
    let vmid = store::vm_vmid(pool, project, vm).await?;
    // The backup must be this Virtual Machine's own: the volume id names
    // its VMID, so one project cannot restore another's backup through
    // this route.
    let (storage, file) = split_backup_volid(&body.volid).ok_or(BackupError::Invalid {
        reason: "the backup volume id is not valid",
        hint: "restore a backup the list returns, by its volid",
    })?;
    if backup_vmid(&body.volid) != Some(vmid) {
        return Err(BackupError::Invalid {
            reason: "this backup does not belong to the Virtual Machine",
            hint: "restore one of its own backups",
        });
    }
    // The source resolves before the VMID is allocated, so an install
    // without a Proxmox connection never leaks one.
    let source = state.vm_backups_source().await?;
    // A fresh VMID from the Nephos range (ARC-03); pve-client refuses a
    // VMID that is already a Nephos Virtual Machine, so the restore never
    // overwrites. If the restore fails the number stays in `vmids`: the
    // orphan reaper takes it back once nothing can reference it.
    let new_vmid = store::allocate_restore_vmid(pool).await?;
    let spec = nephos_prov_vm::RestoreBackupSpec {
        storage: storage.to_owned(),
        file: file.to_owned(),
        bwlimit: None,
        format: None,
    };
    // The restore runs exactly once; the original Virtual Machine is not
    // touched.
    source
        .restore_backup(vmid, new_vmid, &spec)
        .await
        .map_err(provider_error)?;
    Ok((
        StatusCode::CREATED,
        Json(RestoreView {
            vm,
            volid: body.volid,
            new_vmid,
            message: "The backup was restored as a new Virtual Machine.".to_owned(),
        }),
    ))
}
