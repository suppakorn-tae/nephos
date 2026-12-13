//! `GET /api/admin/drift` — the read-only admin drift report (ARC-04): the
//! drift findings (`drift.detected`) and repairs (`drift.repaired`) that the
//! engine's drift detector and repair rules recorded in the audit log.
//!
//! The route resolves the caller ([`crate::auth::resolve_caller`]) and
//! requires an administrator ([`crate::auth::Caller::require_admin`]). It
//! only reads the audit log: reporting never creates, changes or repairs
//! drift — executing repairs is the engine's job, not this route's.

use axum::Json;
use axum::Router;
use axum::extract::{Query, State};
use axum::middleware;
use axum::routing::get;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error, ErrorView};
use nephos_store::audit::{self, AuditEntry};

/// `GET /api/admin/drift` — the drift report.
pub const DRIFT_PATH: &str = "/api/admin/drift";

/// The audit action a finding is recorded under (issue #770).
const FINDING_ACTION: &str = "drift.detected";
/// The audit action a repair is recorded under (issue #771).
const REPAIR_ACTION: &str = "drift.repaired";

/// How many rows per list the report returns when the caller does not say.
const DEFAULT_LIMIT: i64 = 100;
/// Hard cap on the `limit` query parameter: the report stays bounded.
const MAX_LIMIT: i64 = 500;

/// The query parameters of `GET /api/admin/drift`.
#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct DriftQuery {
    /// How many findings and how many repairs to return, newest first.
    #[param(default = 100, minimum = 1, maximum = 500)]
    limit: Option<i64>,
}

/// One drift finding, as the audit log recorded it (`drift.detected`).
///
/// Only the fields the detector writes are exposed; anything else in the
/// detail JSON (and the audit row's actor, source IP and operation id)
/// never leaves the API.
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct DriftFindingView {
    /// The audit row's id (grows with insertion order; the sort key).
    pub id: i64,
    /// When the detector recorded the finding (UTC, AD-11).
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
    /// What drifted: `missing`, `extra` or `changed`.
    pub kind: String,
    /// The Virtual Machine's Proxmox id, when known.
    pub vmid: Option<i64>,
    /// The name Nephos knows the Virtual Machine by.
    pub name: Option<String>,
    /// The name Proxmox reports, for `changed` findings.
    pub proxmox_name: Option<String>,
    /// The Proxmox SDN zone ID, for zone findings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zone_id: Option<String>,
    /// Proxmox configuration keys that differ for an SDN zone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub differing_fields: Option<Vec<String>>,
    /// The Proxmox node, for `extra` findings.
    pub node: Option<String>,
    /// The project the finding belongs to, when known.
    pub project_id: Option<Uuid>,
}

/// One drift repair, as the audit log recorded it (`drift.repaired`).
///
/// Sanitized like [`DriftFindingView`]: only the fields the repair rules
/// write are exposed.
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct DriftRepairView {
    /// The audit row's id (grows with insertion order; the sort key).
    pub id: i64,
    /// When the engine recorded the repair (UTC, AD-11).
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
    /// What drifted: `missing`, `extra` or `changed`.
    pub kind: String,
    /// The repair rule the engine applied: `recreate`, `re-apply` or
    /// `report-only`.
    pub repair: String,
    /// The Virtual Machine's Proxmox id, when known.
    pub vmid: Option<i64>,
    /// The name Nephos knows the Virtual Machine by.
    pub name: Option<String>,
    /// The name Proxmox reported at repair time.
    pub proxmox_name: Option<String>,
    /// The project the repair belongs to, when known.
    pub project_id: Option<Uuid>,
}

/// The admin drift report: findings and repairs, each newest first and
/// bounded by the request's limit.
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct DriftReport {
    /// The drift findings, newest first.
    pub findings: Vec<DriftFindingView>,
    /// The repairs applied to findings, newest first.
    pub repairs: Vec<DriftRepairView>,
}

/// One string field of a detail JSON object.
fn detail_str(detail: &Option<Value>, key: &str) -> Option<String> {
    detail
        .as_ref()
        .and_then(|detail| detail.get(key))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// One integer field of a detail JSON object.
fn detail_i64(detail: &Option<Value>, key: &str) -> Option<i64> {
    detail
        .as_ref()
        .and_then(|detail| detail.get(key))
        .and_then(Value::as_i64)
}

/// The drift kind of a row. A row without a usable `drift_kind` still shows
/// up (as `unknown`) rather than vanishing from an audit report.
fn detail_kind(detail: &Option<Value>) -> String {
    detail_str(detail, "drift_kind").unwrap_or_else(|| "unknown".to_owned())
}

/// Projects one `drift.detected` audit row into its report view.
fn finding_of(entry: &AuditEntry) -> DriftFindingView {
    let zone_id = (entry.target_kind.as_deref() == Some("sdn_zone"))
        .then(|| detail_str(&entry.detail, "zone_id"))
        .flatten();
    let differing_fields = zone_id
        .as_ref()
        .and_then(|_| entry.detail.as_ref()?.get("differing_fields"))
        .and_then(|fields| serde_json::from_value(fields.clone()).ok());
    DriftFindingView {
        id: entry.id,
        at: entry.at,
        kind: detail_kind(&entry.detail),
        vmid: detail_i64(&entry.detail, "vmid"),
        name: detail_str(&entry.detail, "name"),
        proxmox_name: detail_str(&entry.detail, "proxmox_name"),
        zone_id,
        differing_fields,
        node: detail_str(&entry.detail, "node"),
        project_id: entry.project_id,
    }
}

/// Projects one `drift.repaired` audit row into its report view.
fn repair_of(entry: &AuditEntry) -> DriftRepairView {
    DriftRepairView {
        id: entry.id,
        at: entry.at,
        kind: detail_kind(&entry.detail),
        repair: detail_str(&entry.detail, "repair").unwrap_or_else(|| "unknown".to_owned()),
        vmid: detail_i64(&entry.detail, "vmid"),
        name: detail_str(&entry.detail, "name"),
        proxmox_name: detail_str(&entry.detail, "proxmox_name"),
        project_id: entry.project_id,
    }
}

/// `GET /api/admin/drift` — the findings and repairs from the audit log.
#[utoipa::path(
    get,
    path = DRIFT_PATH,
    tag = "admin",
    params(DriftQuery),
    responses(
        (status = 200, description = "The drift findings and repairs, newest first", body = DriftReport),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Not an administrator", body = ErrorView),
        (status = 500, description = "A database failure", body = ErrorView)
    )
)]
pub(crate) async fn list_drift_report(
    State(state): State<AppState>,
    caller: Caller,
    Query(query): Query<DriftQuery>,
) -> Result<Json<DriftReport>, Error> {
    caller.require_admin()?;
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let pool = state.db().pool();

    let findings: Vec<AuditEntry> = audit::for_actions(pool, &[FINDING_ACTION.to_owned()], limit)
        .await
        .map_err(|error| Error::Internal(error.to_string()))?;
    let repairs: Vec<AuditEntry> = audit::for_actions(pool, &[REPAIR_ACTION.to_owned()], limit)
        .await
        .map_err(|error| Error::Internal(error.to_string()))?;

    Ok(Json(DriftReport {
        findings: findings.iter().map(finding_of).collect(),
        repairs: repairs.iter().map(repair_of).collect(),
    }))
}

/// Builds the drift sub-router.
///
/// `resolve_caller` runs outermost so the route sees the signed-in caller
/// (or answers `401`); the handler then requires an administrator.
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(DRIFT_PATH, get(list_drift_report))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::auth::resolve_caller,
        ))
        .with_state(state)
}

#[cfg(test)]
#[path = "drift_tests.rs"]
mod drift_tests;
