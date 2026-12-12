//! Virtual Machine metrics: CPU, memory, disk and network series read live
//! from Proxmox's own RRD statistics (MON-01, MON-02, MON-07).
//!
//! `GET /api/projects/{id}/vm/{vm}/metrics` answers a signed-in member of the
//! project with the series for one timeframe; nothing is stored in Nephos —
//! every read goes through [`VmMetricsSource`] to Proxmox and back. A
//! non-member — or a Virtual Machine the project does not have — receives
//! `404` before Proxmox is asked, so a VM's existence is not revealed
//! (ACC-01). A Proxmox failure is answered with a sanitized `502`; its raw
//! text is logged, never returned.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router, middleware};
use pve_client::{RrdConsolidation, RrdPoint, RrdTimeframe};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error, ErrorView, project_member};

/// Path of `GET /api/projects/{id}/vm/{vm}/metrics`.
pub const VM_METRICS_PATH: &str = "/api/projects/{id}/vm/{vm}/metrics";

/// The RRD read this route needs (ARC-01): implemented by `pve_client::
/// PveClient`, which asks for the series through its guards (ISO-01/02);
/// tests install a fake with [`AppState::with_vm_metrics`].
#[async_trait::async_trait]
pub trait VmMetricsSource: Send + Sync {
    /// The RRD samples of one VM for one timeframe; `None` values are the
    /// samples Proxmox reports nothing for.
    async fn vm_rrddata(
        &self,
        vmid: u32,
        timeframe: RrdTimeframe,
        cf: Option<RrdConsolidation>,
    ) -> pve_client::Result<Vec<RrdPoint>>;
}

#[async_trait::async_trait]
impl VmMetricsSource for pve_client::PveClient {
    async fn vm_rrddata(
        &self,
        vmid: u32,
        timeframe: RrdTimeframe,
        cf: Option<RrdConsolidation>,
    ) -> pve_client::Result<Vec<RrdPoint>> {
        pve_client::PveClient::vm_rrddata(self, vmid, timeframe, cf).await
    }
}

/// The query of the metrics route; invalid values are refused with `400`.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct MetricsQuery {
    /// The time frame: `hour` (the default), `day`, `week`, `month` or `year`.
    timeframe: Option<String>,
    /// The consolidation function: `average` or `max`.
    cf: Option<String>,
}

/// One RRD sample: a timestamp and the values Proxmox reported for it. Every
/// metric is its own field, so the charts of #765 can read each series
/// straight; a field is `null` when Proxmox had no value for the sample.
#[derive(Debug, Serialize, ToSchema)]
pub struct MetricPointView {
    /// The sample time, Unix seconds (UTC).
    pub time: i64,
    /// CPU in use, 0.0 to 1.0.
    pub cpu: Option<f64>,
    /// Memory in use, bytes.
    pub mem: Option<f64>,
    /// Memory assigned, bytes.
    pub maxmem: Option<f64>,
    /// Disk in use, bytes.
    pub disk: Option<f64>,
    /// Disk assigned, bytes.
    pub maxdisk: Option<f64>,
    /// Network in, bytes/s over the bucket.
    pub netin: Option<f64>,
    /// Network out, bytes/s over the bucket.
    pub netout: Option<f64>,
    /// Disk read, bytes/s over the bucket.
    pub diskread: Option<f64>,
    /// Disk write, bytes/s over the bucket.
    pub diskwrite: Option<f64>,
    /// Guest uptime, seconds.
    pub uptime: Option<f64>,
}

impl From<RrdPoint> for MetricPointView {
    fn from(point: RrdPoint) -> Self {
        Self {
            time: point.time,
            cpu: point.cpu,
            mem: point.mem,
            maxmem: point.maxmem,
            disk: point.disk,
            maxdisk: point.maxdisk,
            netin: point.netin,
            netout: point.netout,
            diskread: point.diskread,
            diskwrite: point.diskwrite,
            uptime: point.uptime,
        }
    }
}

/// The series of one Virtual Machine over one timeframe.
#[derive(Debug, Serialize, ToSchema)]
pub struct VmMetricsView {
    /// The Virtual Machine's id.
    pub vm: Uuid,
    /// The Proxmox VMID the series belongs to.
    pub vmid: u32,
    /// The timeframe the series covers: hour, day, week, month or year.
    pub timeframe: String,
    /// The consolidation function asked for, when one was.
    pub cf: Option<String>,
    /// The samples, in the order Proxmox returned them (oldest first).
    pub points: Vec<MetricPointView>,
}

/// Why the metrics route refused a request. Every variant answers with a
/// message a client can act on; Proxmox's own text is logged, never returned.
#[derive(Debug, thiserror::Error)]
pub enum MetricsError {
    /// The caller check failed (no session, not a member, ...).
    #[error(transparent)]
    Auth(#[from] Error),
    /// A database read failed. The detail is logged, never returned.
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
    /// The request's timeframe or consolidation function is not accepted.
    #[error("{0}")]
    BadRequest(String),
    /// The Virtual Machine is gone from Proxmox or was never in this
    /// project's pool: the same `404` as a VM the project does not have.
    #[error("no such Virtual Machine in a project you belong to")]
    Gone,
    /// Proxmox could not be reached or answered unexpectedly.
    #[error("the metrics could not be read from Proxmox; try again in a moment")]
    Proxmox,
    /// No Proxmox connection is configured for this install.
    #[error("the metrics are not set up")]
    Unavailable,
}

impl IntoResponse for MetricsError {
    fn into_response(self) -> Response {
        match self {
            Self::Auth(error) => error.into_response(),
            Self::Sql(error) => {
                // The only place the detail is used: the log.
                tracing::error!(detail = %error, "vm metrics lookup failed");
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
            Self::BadRequest(message) => {
                (StatusCode::BAD_REQUEST, Json(ErrorView { error: message })).into_response()
            }
            Self::Gone => (
                StatusCode::NOT_FOUND,
                Json(ErrorView {
                    error: "no such Virtual Machine in a project you belong to".to_owned(),
                }),
            )
                .into_response(),
            Self::Proxmox => (
                StatusCode::BAD_GATEWAY,
                Json(ErrorView {
                    error: "the metrics could not be read from Proxmox; try again in a moment"
                        .to_owned(),
                }),
            )
                .into_response(),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorView {
                    error: "the metrics are not set up".to_owned(),
                }),
            )
                .into_response(),
        }
    }
}

/// Maps a Proxmox failure onto the API: a VM the guard refused or that
/// Proxmox no longer knows is gone (`404`, like an unknown VM); anything
/// else is a `502` whose detail stays in the log.
fn classify(error: pve_client::Error) -> MetricsError {
    if matches!(error, pve_client::Error::Guard(_)) || error.is_not_found() {
        MetricsError::Gone
    } else {
        MetricsError::Proxmox
    }
}

fn parse_timeframe(value: Option<&str>) -> Result<RrdTimeframe, MetricsError> {
    let timeframe = match value.unwrap_or("hour") {
        "hour" => RrdTimeframe::Hour,
        "day" => RrdTimeframe::Day,
        "week" => RrdTimeframe::Week,
        "month" => RrdTimeframe::Month,
        "year" => RrdTimeframe::Year,
        other => {
            return Err(MetricsError::BadRequest(format!(
                "unknown timeframe {other:?}; use hour, day, week, month or year"
            )));
        }
    };
    Ok(timeframe)
}

fn parse_consolidation(value: Option<&str>) -> Result<Option<RrdConsolidation>, MetricsError> {
    match value {
        None => Ok(None),
        Some("average") => Ok(Some(RrdConsolidation::Average)),
        Some("max") => Ok(Some(RrdConsolidation::Max)),
        Some(other) => Err(MetricsError::BadRequest(format!(
            "unknown consolidation function {other:?}; use average or max"
        ))),
    }
}

/// The metrics sub-router, with caller resolution ahead of the handler.
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(VM_METRICS_PATH, get(get_vm_metrics))
        .layer(middleware::from_fn_with_state(
            state,
            crate::auth::resolve_caller,
        ))
}

/// `GET /api/projects/{id}/vm/{vm}/metrics` the CPU, memory, disk and network
/// series of one Virtual Machine for one timeframe, read live from Proxmox.
#[utoipa::path(
    get,
    path = "/api/projects/{id}/vm/{vm}/metrics",
    tag = "resources",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("vm" = Uuid, Path, description = "The Virtual Machine's id"),
        MetricsQuery,
    ),
    responses(
        (status = 200, description = "The metric series", body = VmMetricsView),
        (status = 400, description = "Unknown timeframe or consolidation function", body = ErrorView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 404, description = "Not a member, or no such Virtual Machine in the project", body = ErrorView),
        (status = 502, description = "Proxmox could not be reached or answered unexpectedly", body = ErrorView),
        (status = 503, description = "The metrics are not set up", body = ErrorView),
    )
)]
pub async fn get_vm_metrics(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, vm)): Path<(Uuid, Uuid)>,
    Query(query): Query<MetricsQuery>,
) -> Result<Json<VmMetricsView>, MetricsError> {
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
    .ok_or(MetricsError::Gone)?;
    let vmid = u32::try_from(vmid).map_err(|_| MetricsError::Gone)?;
    let timeframe = parse_timeframe(query.timeframe.as_deref())?;
    let cf = parse_consolidation(query.cf.as_deref())?;
    let source = state.vm_metrics_source().await?;
    let points = match source.vm_rrddata(vmid, timeframe, cf).await {
        Ok(points) => points,
        Err(error) => {
            tracing::warn!(vmid, error = %error, "could not read the VM's metrics");
            return Err(classify(error));
        }
    };
    Ok(Json(VmMetricsView {
        vm,
        vmid,
        timeframe: timeframe.as_str().to_owned(),
        cf: cf.map(|cf| {
            match cf {
                RrdConsolidation::Average => "average",
                RrdConsolidation::Max => "max",
            }
            .to_owned()
        }),
        points: points.into_iter().map(MetricPointView::from).collect(),
    }))
}

#[cfg(test)]
#[path = "vm_metrics_tests.rs"]
mod vm_metrics_tests;
