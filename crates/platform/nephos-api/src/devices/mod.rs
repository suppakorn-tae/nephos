//! Device access per project (DEV-02, DEV-03, #789): the admin registers
//! Proxmox-mapped devices and grants each one to at most one project; a
//! project lists the devices it may use for its Virtual Machines.
//!
//! - `GET /api/admin/devices` lists every device with its holder project
//!   and attached Virtual Machine;
//! - `POST /api/admin/devices` registers one Proxmox-mapped device;
//! - `PUT /api/admin/devices/{device_id}/access` grants the device to one
//!   project and `DELETE /api/admin/devices/{device_id}/access/{project_id}`
//!   revokes that grant. A device has one holder at a time: a second grant
//!   is refused `409` and writes nothing. Grant and revoke are idempotent,
//!   and every route checks the caller before any mutation.
//! - `GET /api/projects/{id}/devices` lists the devices the project may use
//!   (DEV-03); non-members receive `404` (ACC-01).
//!
//! The device record carries the Proxmox resource mapping id (#788) and the
//! host that carries it, so #790 (attach to a stopped VM) and #791 (Create
//! VM device pick) build on these types unchanged.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, put};
use axum::{Json, Router, middleware};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use nephos_store::devices::{self, DeviceError, DeviceKind};

use crate::AppState;
use crate::auth::{Caller, Error as AuthError, ErrorView, project_member};

/// Path of `GET /api/admin/devices` and `POST /api/admin/devices`.
pub const ADMIN_DEVICES_PATH: &str = "/api/admin/devices";
/// Path of `PUT /api/admin/devices/{device_id}/access`.
pub const DEVICE_ACCESS_PATH: &str = "/api/admin/devices/{device_id}/access";
/// Path of `DELETE /api/admin/devices/{device_id}/access/{project_id}`.
pub const DEVICE_ACCESS_BY_PROJECT_PATH: &str =
    "/api/admin/devices/{device_id}/access/{project_id}";
/// Path of `GET /api/projects/{id}/devices`.
pub const PROJECT_DEVICES_PATH: &str = "/api/projects/{id}/devices";

/// One device as the API returns it: the Proxmox-mapped record, the project
/// that holds it (at most one, DEV-02) and the Virtual Machine it is
/// attached to, if any. A device with no `vm_id` is free to pick (DEV-03).
#[derive(Debug, Serialize, ToSchema)]
pub struct DeviceView {
    /// The device id.
    pub id: Uuid,
    /// The host that carries the device; a device pins its VM to this host.
    pub host_id: Uuid,
    /// The Proxmox resource mapping id, e.g. `pci_0000:06:00.0` or `usb0`.
    pub pve_mapping: String,
    /// The kind of hardware: `gpu`, `pci` or `usb`.
    pub kind: DeviceKind,
    /// The display name.
    pub name: String,
    /// The project that holds the device, or null when no project holds it.
    pub holder_project_id: Option<Uuid>,
    /// The holder project's name, or null when no project holds it.
    pub holder_project_name: Option<String>,
    /// The Virtual Machine the device is attached to, or null when free.
    pub vm_id: Option<Uuid>,
    /// The attached VM's display name, or null when the device is free.
    pub vm_name: Option<String>,
}

impl From<devices::DeviceWithAccess> for DeviceView {
    fn from(
        devices::DeviceWithAccess {
            id,
            host_id,
            pve_mapping,
            kind,
            name,
            holder_project_id,
            holder_project_name,
            vm_id,
            vm_name,
        }: devices::DeviceWithAccess,
    ) -> Self {
        Self {
            id,
            host_id,
            pve_mapping,
            kind,
            name,
            holder_project_id,
            holder_project_name,
            vm_id,
            vm_name,
        }
    }
}

/// The body of `POST /api/admin/devices`: one Proxmox-mapped device to
/// register.
#[derive(Debug, Deserialize, ToSchema)]
pub struct NewDeviceRequest {
    /// The host whose Proxmox node carries the mapping.
    pub host_id: Uuid,
    /// The Proxmox resource mapping id, e.g. `pci_0000:06:00.0` or `usb0`.
    pub pve_mapping: String,
    /// The kind of hardware: `gpu`, `pci` or `usb`.
    pub kind: DeviceKind,
    /// The display name.
    pub name: String,
}

/// The body of `PUT /api/admin/devices/{device_id}/access`: the project
/// that gets the device.
#[derive(Debug, Deserialize, ToSchema)]
pub struct GrantAccessRequest {
    /// The project that will hold the device.
    pub project_id: Uuid,
}

/// Why a device route refused. The database detail is logged, never
/// returned; every answer says what to do about it (UX-03).
#[derive(Debug, thiserror::Error)]
pub enum DeviceRouteError {
    /// The caller check failed (no session, not an administrator, ...).
    #[error(transparent)]
    Auth(#[from] AuthError),
    /// The store refused the operation: an unknown device, project or host,
    /// a project being deleted, a mapping already registered, or a second
    /// holder (DEV-02). The messages are already sanitized.
    #[error(transparent)]
    Store(#[from] DeviceError),
    /// A required field is empty.
    #[error("the {0} must not be empty")]
    EmptyField(&'static str),
}

impl IntoResponse for DeviceRouteError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::Auth(error) => return error.into_response(),
            Self::Store(error) => match error {
                DeviceError::Sql(sql) => {
                    // The only place the detail is used: the log.
                    tracing::error!(detail = %sql, "device access database operation failed");
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "an internal error stopped the request; the server log has \
                         the detail"
                            .to_owned(),
                    )
                }
                DeviceError::HostNotFound
                | DeviceError::DeviceNotFound
                | DeviceError::ProjectNotFound => (StatusCode::NOT_FOUND, error.to_string()),
                DeviceError::ProjectDeleting
                | DeviceError::MappingRegistered
                | DeviceError::SecondHolder => (StatusCode::CONFLICT, error.to_string()),
            },
            Self::EmptyField(field) => (
                StatusCode::BAD_REQUEST,
                format!("the {field} must not be empty"),
            ),
        };
        (status, Json(ErrorView { error: message })).into_response()
    }
}

/// Builds the device sub-router, with caller resolution ahead of the
/// handler so every route sees the signed-in caller (or answers `401`).
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(ADMIN_DEVICES_PATH, get(list_devices).post(register_device))
        .route(DEVICE_ACCESS_PATH, put(grant_device_access))
        .route(DEVICE_ACCESS_BY_PROJECT_PATH, delete(revoke_device_access))
        .route(PROJECT_DEVICES_PATH, get(project_devices))
        .layer(middleware::from_fn_with_state(
            state,
            crate::auth::resolve_caller,
        ))
}

/// `GET /api/admin/devices` — every registered device with its holder
/// project and attached Virtual Machine. Administrator-only; the check runs
/// before anything else.
#[utoipa::path(
    get,
    path = "/api/admin/devices",
    tag = "admin",
    responses(
        (status = 200, description = "The devices, with their holder and attached VM", body = Vec<DeviceView>),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Only administrators may list devices", body = ErrorView),
    )
)]
pub async fn list_devices(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<Vec<DeviceView>>, DeviceRouteError> {
    caller.require_admin()?;
    let devices = devices::list(state.db().pool()).await?;
    Ok(Json(devices.into_iter().map(DeviceView::from).collect()))
}

/// `POST /api/admin/devices` — register one Proxmox-mapped device.
/// Idempotent: the same mapping with the same values returns the stored
/// device; a known mapping with different values is refused `409` and never
/// overwrites the stored device.
#[utoipa::path(
    post,
    path = "/api/admin/devices",
    tag = "admin",
    request_body = NewDeviceRequest,
    responses(
        (status = 200, description = "The registered device", body = DeviceView),
        (status = 400, description = "The mapping or the name is empty", body = ErrorView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Only administrators may register devices", body = ErrorView),
        (status = 404, description = "No host with this id", body = ErrorView),
        (status = 409, description = "A device is already registered for this mapping", body = ErrorView),
    )
)]
pub async fn register_device(
    State(state): State<AppState>,
    caller: Caller,
    Json(request): Json<NewDeviceRequest>,
) -> Result<Json<DeviceView>, DeviceRouteError> {
    caller.require_admin()?;
    // Both checks run before any write: an unusable request changes nothing.
    let pve_mapping = request.pve_mapping.trim();
    if pve_mapping.is_empty() {
        return Err(DeviceRouteError::EmptyField("pve_mapping"));
    }
    let name = request.name.trim();
    if name.is_empty() {
        return Err(DeviceRouteError::EmptyField("name"));
    }
    let device = devices::register(
        state.db().pool(),
        &devices::NewDevice {
            host_id: request.host_id,
            pve_mapping: pve_mapping.to_owned(),
            kind: request.kind,
            name: name.to_owned(),
        },
    )
    .await?;
    let view = devices::view(state.db().pool(), device.id)
        .await?
        .map(DeviceView::from)
        .ok_or(DeviceRouteError::Store(DeviceError::DeviceNotFound))?;
    Ok(Json(view))
}

/// `PUT /api/admin/devices/{device_id}/access` — grant the device to one
/// project (DEV-03). One holder at a time (DEV-02): a device held by
/// another project is refused `409` and nothing is written. Idempotent:
/// granting a device the project already holds answers the same result.
/// The caller check runs before any mutation.
#[utoipa::path(
    put,
    path = "/api/admin/devices/{device_id}/access",
    tag = "admin",
    params(("device_id" = Uuid, Path, description = "The device to grant")),
    request_body = GrantAccessRequest,
    responses(
        (status = 200, description = "The device and its holder", body = DeviceView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Only administrators may grant devices", body = ErrorView),
        (status = 404, description = "No device or no project with this id", body = ErrorView),
        (status = 409, description = "The device is already granted to another project, or the project is being deleted", body = ErrorView),
    )
)]
pub async fn grant_device_access(
    State(state): State<AppState>,
    caller: Caller,
    Path(device_id): Path<Uuid>,
    Json(request): Json<GrantAccessRequest>,
) -> Result<Json<DeviceView>, DeviceRouteError> {
    caller.require_admin()?;
    // The store refuses a second holder inside one transaction and writes
    // nothing; this call either created the grant or found it already there.
    devices::grant(state.db().pool(), device_id, request.project_id).await?;
    let view = devices::view(state.db().pool(), device_id)
        .await?
        .map(DeviceView::from)
        .ok_or(DeviceRouteError::Store(DeviceError::DeviceNotFound))?;
    Ok(Json(view))
}

/// `DELETE /api/admin/devices/{device_id}/access/{project_id}` — revoke the
/// grant (DEV-03). Idempotent: revoking a grant that is not there still
/// answers `204`. The device's attachment to a Virtual Machine is not
/// touched here (#790's step). The caller check runs before any mutation.
#[utoipa::path(
    delete,
    path = "/api/admin/devices/{device_id}/access/{project_id}",
    tag = "admin",
    params(
        ("device_id" = Uuid, Path, description = "The device to revoke"),
        ("project_id" = Uuid, Path, description = "The project that holds the device"),
    ),
    responses(
        (status = 204, description = "The grant is gone, or was never there"),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Only administrators may revoke device access", body = ErrorView),
    )
)]
pub async fn revoke_device_access(
    State(state): State<AppState>,
    caller: Caller,
    Path((device_id, project_id)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, DeviceRouteError> {
    caller.require_admin()?;
    devices::revoke(state.db().pool(), device_id, project_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/projects/{id}/devices` — the devices the project may use
/// (DEV-03): the Create VM device pick lists these and places the VM on the
/// device's host. A device with no `vm_id` is free to pick. Project members
/// only; a non-member receives `404`, so the project's existence is not
/// revealed (ACC-01).
#[utoipa::path(
    get,
    path = "/api/projects/{id}/devices",
    tag = "projects",
    params(("id" = Uuid, Path, description = "The project")),
    responses(
        (status = 200, description = "The devices the project may use", body = Vec<DeviceView>),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 404, description = "No such project, or the caller is not a member", body = ErrorView),
    )
)]
pub async fn project_devices(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
) -> Result<Json<Vec<DeviceView>>, DeviceRouteError> {
    // Membership (or admin) is checked before the listing; a non-member
    // gets 404 so the project's existence stays private (ACC-01).
    project_member(state.db().pool(), &caller, project_id).await?;
    let devices = devices::for_project(state.db().pool(), project_id).await?;
    Ok(Json(devices.into_iter().map(DeviceView::from).collect()))
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
