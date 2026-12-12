//! Guest agent info for a Virtual Machine (MON-03): filesystems with usage,
//! IP addresses and the OS, read live from the QEMU guest agent through
//! Proxmox. `GET /api/projects/{id}/vm/{vm}/guest` answers a signed-in
//! member of the project; a guest agent that is not running is a clear
//! answer (`agent: "not-running"`, empty data), not an error. A non-member —
//! or a VM the project does not have — receives `404` before Proxmox is
//! asked (ACC-01); a Proxmox failure is a sanitized `502`, its absence `503`.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router, middleware};
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error, ErrorView, project_member};

/// Path of `GET /api/projects/{id}/vm/{vm}/guest`.
pub const VM_GUEST_PATH: &str = "/api/projects/{id}/vm/{vm}/guest";

/// The guest agent reads this route needs (ARC-01): implemented by
/// `pve_client::PveClient` (guards ISO-01/02); tests install a fake.
#[async_trait::async_trait]
pub trait VmGuestSource: Send + Sync {
    /// Whether the agent answers; an error means it did not answer.
    async fn agent_ping(&self, vmid: u32) -> pve_client::Result<()>;
    /// The guest's mounted filesystems with their usage.
    async fn agent_filesystems(
        &self,
        vmid: u32,
    ) -> pve_client::Result<Vec<pve_client::AgentFilesystem>>;
    /// The guest's network interfaces and their addresses.
    async fn agent_interfaces(
        &self,
        vmid: u32,
    ) -> pve_client::Result<Vec<pve_client::AgentInterface>>;
    /// The guest's operating system, as the agent reports it.
    async fn agent_os_info(&self, vmid: u32) -> pve_client::Result<pve_client::AgentOsInfo>;
}

#[async_trait::async_trait]
impl VmGuestSource for pve_client::PveClient {
    async fn agent_ping(&self, vmid: u32) -> pve_client::Result<()> {
        pve_client::PveClient::agent_ping(self, vmid).await
    }
    async fn agent_filesystems(
        &self,
        vmid: u32,
    ) -> pve_client::Result<Vec<pve_client::AgentFilesystem>> {
        pve_client::PveClient::agent_filesystems(self, vmid).await
    }
    async fn agent_interfaces(
        &self,
        vmid: u32,
    ) -> pve_client::Result<Vec<pve_client::AgentInterface>> {
        pve_client::PveClient::agent_interfaces(self, vmid).await
    }
    async fn agent_os_info(&self, vmid: u32) -> pve_client::Result<pve_client::AgentOsInfo> {
        pve_client::PveClient::agent_os_info(self, vmid).await
    }
}

/// Whether the guest agent answers. `not-running` is a clear state, not an
/// error: the Virtual Machine itself is fine, the guest has no agent running.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum GuestAgentState {
    /// The agent answered; the data below was read from the running guest.
    Running,
    /// The agent did not answer; the data below is empty.
    NotRunning,
}

/// One mounted filesystem in the guest, with its usage.
#[derive(Debug, Serialize, ToSchema)]
pub struct GuestFilesystemView {
    /// Device name, e.g. `/dev/sda1`.
    pub name: String,
    /// Where it is mounted, e.g. `/`.
    pub mountpoint: String,
    /// Filesystem type, e.g. `ext4`.
    pub fs_type: String,
    /// Total size, bytes.
    pub total_bytes: Option<u64>,
    /// Used size, bytes.
    pub used_bytes: Option<u64>,
}

impl From<pve_client::AgentFilesystem> for GuestFilesystemView {
    fn from(fs: pve_client::AgentFilesystem) -> Self {
        Self {
            name: fs.name,
            mountpoint: fs.mountpoint,
            fs_type: fs.fs_type,
            total_bytes: fs.total_bytes,
            used_bytes: fs.used_bytes,
        }
    }
}

/// One address on a guest interface.
#[derive(Debug, Serialize, ToSchema)]
pub struct GuestIpAddressView {
    /// The address.
    pub address: String,
    /// `ipv4` or `ipv6`.
    pub kind: String,
    /// Prefix length.
    pub prefix: Option<u16>,
}

impl From<pve_client::AgentIpAddress> for GuestIpAddressView {
    fn from(addr: pve_client::AgentIpAddress) -> Self {
        Self {
            address: addr.address,
            kind: addr.kind,
            prefix: addr.prefix,
        }
    }
}

/// One network interface of the guest, with its addresses.
#[derive(Debug, Serialize, ToSchema)]
pub struct GuestInterfaceView {
    /// Interface name, e.g. `eth0`.
    pub name: String,
    /// MAC address.
    pub hardware_address: Option<String>,
    /// Addresses on the interface.
    pub ip_addresses: Vec<GuestIpAddressView>,
}

impl From<pve_client::AgentInterface> for GuestInterfaceView {
    fn from(iface: pve_client::AgentInterface) -> Self {
        Self {
            name: iface.name,
            hardware_address: iface.hardware_address,
            ip_addresses: iface
                .ip_addresses
                .into_iter()
                .map(GuestIpAddressView::from)
                .collect(),
        }
    }
}

/// The guest's operating system, as the agent reports it.
#[derive(Debug, Serialize, ToSchema)]
pub struct GuestOsView {
    /// Machine-readable ID, e.g. `ubuntu`.
    pub id: Option<String>,
    /// Name, e.g. `Ubuntu`.
    pub name: Option<String>,
    /// Full name, e.g. `Ubuntu 24.04.1 LTS`.
    pub pretty_name: Option<String>,
    /// Version, e.g. `24.04.1 LTS (Noble Numbat)`.
    pub version: Option<String>,
    /// Kernel release, e.g. `6.8.0-45-generic`.
    pub kernel_release: Option<String>,
    /// Architecture, e.g. `x86_64`.
    pub machine: Option<String>,
}

impl From<pve_client::AgentOsInfo> for GuestOsView {
    fn from(os: pve_client::AgentOsInfo) -> Self {
        Self {
            id: os.id,
            name: os.name,
            pretty_name: os.pretty_name,
            version: os.version,
            kernel_release: os.kernel_release,
            machine: os.machine,
        }
    }
}

/// The guest agent info of one Virtual Machine; `agent` tells whether the
/// data below is live (`running`) or empty (`not-running`).
#[derive(Debug, Serialize, ToSchema)]
pub struct VmGuestView {
    /// The Virtual Machine's id.
    pub vm: Uuid,
    /// The Proxmox VMID the info belongs to.
    pub vmid: u32,
    /// Whether the guest agent answered.
    pub agent: GuestAgentState,
    /// Mounted filesystems with usage; empty when the agent is not running.
    pub filesystems: Vec<GuestFilesystemView>,
    /// Network interfaces with addresses; empty when the agent is not running.
    pub interfaces: Vec<GuestInterfaceView>,
    /// The guest's operating system; null when the agent is not running.
    pub os: Option<GuestOsView>,
}

/// Why the guest info route refused; Proxmox's own text is logged, not returned.
#[derive(Debug, thiserror::Error)]
pub enum GuestError {
    /// The caller check failed (no session, not a member, ...).
    #[error(transparent)]
    Auth(#[from] Error),
    /// A database read failed. The detail is logged, never returned.
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
    /// The VM is gone from Proxmox or was never in this project's pool.
    #[error("no such Virtual Machine in a project you belong to")]
    Gone,
    /// Proxmox could not be reached at all.
    #[error("Proxmox could not be reached; try again in a moment")]
    Unreachable,
    /// Proxmox answered unexpectedly while reading the agent info.
    #[error("the guest agent info could not be read from Proxmox; try again in a moment")]
    Proxmox,
    /// No Proxmox connection is configured for this install.
    #[error("the guest agent info is not set up")]
    Unavailable,
}

impl IntoResponse for GuestError {
    fn into_response(self) -> Response {
        match self {
            Self::Auth(error) => error.into_response(),
            Self::Sql(error) => {
                // The only place the detail is used: the log.
                tracing::error!(detail = %error, "vm guest info lookup failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ErrorView {
                        error: "an internal error stopped the request; the server log has the \
                                detail"
                            .to_owned(),
                    }),
                )
                    .into_response()
            }
            Self::Gone => (
                StatusCode::NOT_FOUND,
                Json(ErrorView {
                    error: "no such Virtual Machine in a project you belong to".to_owned(),
                }),
            )
                .into_response(),
            Self::Unreachable => (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorView {
                    error: "Proxmox could not be reached; try again in a moment".to_owned(),
                }),
            )
                .into_response(),
            Self::Proxmox => (
                StatusCode::BAD_GATEWAY,
                Json(ErrorView {
                    error: "the guest agent info could not be read from Proxmox; try again in a \
                            moment"
                        .to_owned(),
                }),
            )
                .into_response(),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorView {
                    error: "the guest agent info is not set up".to_owned(),
                }),
            )
                .into_response(),
        }
    }
}

/// True when the guard refused or Proxmox no longer knows the VM (ACC-01).
fn is_gone(error: &pve_client::Error) -> bool {
    matches!(error, pve_client::Error::Guard(_)) || error.is_not_found()
}

/// Maps a data-read failure (after a successful ping): gone `404`,
/// unreachable Proxmox `503`, anything else a sanitized `502`.
fn guest_data_error(vmid: u32, error: pve_client::Error) -> GuestError {
    tracing::warn!(vmid, error = %error, "could not read the guest agent info");
    if is_gone(&error) {
        GuestError::Gone
    } else if matches!(error, pve_client::Error::Transport(_)) {
        GuestError::Unreachable
    } else {
        GuestError::Proxmox
    }
}

/// The guest info sub-router, with caller resolution ahead of the handler.
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(VM_GUEST_PATH, get(get_vm_guest))
        .layer(middleware::from_fn_with_state(
            state,
            crate::auth::resolve_caller,
        ))
}

/// `GET /api/projects/{id}/vm/{vm}/guest` the guest agent info of one
/// Virtual Machine. A guest agent that is not running answers
/// `agent: "not-running"` with empty data — a clear state, not an error.
#[utoipa::path(
    get,
    path = "/api/projects/{id}/vm/{vm}/guest",
    tag = "resources",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("vm" = Uuid, Path, description = "The Virtual Machine's id"),
    ),
    responses(
        (status = 200, description = "The guest agent info; `agent` is `not-running` when the agent did not answer", body = VmGuestView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 404, description = "Not a member, or no such Virtual Machine in the project", body = ErrorView),
        (status = 502, description = "Proxmox answered unexpectedly", body = ErrorView),
        (status = 503, description = "Proxmox could not be reached, or the info is not set up", body = ErrorView),
    )
)]
pub async fn get_vm_guest(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, vm)): Path<(Uuid, Uuid)>,
) -> Result<Json<VmGuestView>, GuestError> {
    let pool = state.db().pool();
    // A non-member receives the same 404 as an unknown project (ACC-01),
    // before any database read of the Virtual Machine and any Proxmox call.
    project_member(pool, &caller, project).await?;
    // The VM must belong to this project; anything else is the same 404.
    let vmid: i32 = sqlx::query_scalar(
        "select v.vmid from virtual_machines v join resources r on r.id = v.id \
         where v.id = $1 and r.project_id = $2 and r.deleting_at is null",
    )
    .bind(vm)
    .bind(project)
    .fetch_optional(pool)
    .await?
    .ok_or(GuestError::Gone)?;
    let vmid = u32::try_from(vmid).map_err(|_| GuestError::Gone)?;
    let source = state.vm_guest_source().await?;
    // The ping first: it separates "agent not running" (a clear state) from
    // "Proxmox unreachable" (503) and "VM gone" (404).
    let agent = match source.agent_ping(vmid).await {
        Ok(()) => GuestAgentState::Running,
        Err(error) if is_gone(&error) => {
            tracing::warn!(vmid, error = %error, "guest agent lookup refused");
            return Err(GuestError::Gone);
        }
        Err(error) if matches!(error, pve_client::Error::Transport(_)) => {
            tracing::warn!(vmid, error = %error, "Proxmox could not be reached");
            return Err(GuestError::Unreachable);
        }
        Err(error) => {
            // The agent did not answer: a clear state, not an error. The
            // detail stays in the log.
            tracing::debug!(vmid, error = %error, "guest agent is not running");
            return Ok(Json(VmGuestView {
                vm,
                vmid,
                agent: GuestAgentState::NotRunning,
                filesystems: Vec::new(),
                interfaces: Vec::new(),
                os: None,
            }));
        }
    };
    // The agent answered: read the three data sets. A failure here is a
    // Proxmox problem, never "agent not running".
    let filesystems = source
        .agent_filesystems(vmid)
        .await
        .map_err(|error| guest_data_error(vmid, error))?
        .into_iter()
        .map(GuestFilesystemView::from)
        .collect();
    let interfaces = source
        .agent_interfaces(vmid)
        .await
        .map_err(|error| guest_data_error(vmid, error))?
        .into_iter()
        .map(GuestInterfaceView::from)
        .collect();
    let os = source
        .agent_os_info(vmid)
        .await
        .map_err(|error| guest_data_error(vmid, error))?
        .into();
    Ok(Json(VmGuestView {
        vm,
        vmid,
        agent,
        filesystems,
        interfaces,
        os: Some(os),
    }))
}

#[cfg(test)]
#[path = "vm_guest_tests.rs"]
mod vm_guest_tests;
