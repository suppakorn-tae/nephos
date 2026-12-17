//! Administrator-only API to list quarantined gateway VMIDs and clear one after proof (#995).
//!
//! A clear hands the VMID back to the allocator, so the server proves absence
//! itself and there is no force option: any Proxmox error, unreachable node,
//! found guest or active task answers `409` and changes nothing.

mod proof;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router, middleware};
use nephos_store::audit::{self, ActorKind, NewAuditEntry, Outcome};
use pve_client::VmidAbsence;
use serde::Serialize;
use serde_json::json;
use sqlx::PgPool;
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error, ErrorView};
pub use proof::VmidAbsenceProof;

/// Path of `GET /api/admin/quarantined-vmids`.
pub const LIST_PATH: &str = "/api/admin/quarantined-vmids";
/// Path of `POST /api/admin/quarantined-vmids/{vmid}/clear`.
pub const CLEAR_PATH: &str = "/api/admin/quarantined-vmids/{vmid}/clear";

const AUDIT_ACTION: &str = "gateway.vmid.quarantine_clear";

/// A gateway VMID held back because its fate could not be proven.
#[derive(Debug, Serialize, sqlx::FromRow, ToSchema)]
pub struct QuarantinedVmidView {
    /// The held VMID.
    pub vmid: i32,
    /// The gateway that last held it.
    pub gateway_id: Uuid,
    /// Why it was quarantined.
    pub reason: String,
    /// When it was quarantined (UTC).
    #[serde(with = "time::serde::rfc3339")]
    pub quarantined_at: OffsetDateTime,
}

/// What can stop a clear.
pub enum ClearError {
    /// Authorization, lookup or database failure.
    Api(Error),
    /// The server could not prove the VMID is free, or it is still referenced.
    Refused(String),
}

impl From<Error> for ClearError {
    fn from(error: Error) -> Self {
        Self::Api(error)
    }
}

impl From<sqlx::Error> for ClearError {
    fn from(error: sqlx::Error) -> Self {
        Self::Api(error.into())
    }
}

impl IntoResponse for ClearError {
    fn into_response(self) -> Response {
        match self {
            Self::Api(error) => error.into_response(),
            Self::Refused(reason) => (
                StatusCode::CONFLICT,
                Json(ErrorView {
                    error: format!("the VMID was not cleared: {reason}"),
                }),
            )
                .into_response(),
        }
    }
}

/// `GET /api/admin/quarantined-vmids` — gateway VMIDs held in quarantine, oldest first.
#[utoipa::path(
    get,
    path = "/api/admin/quarantined-vmids",
    tag = "admin",
    responses(
        (status = 200, description = "Quarantined gateway VMIDs", body = Vec<QuarantinedVmidView>),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Only administrators may read quarantined VMIDs", body = ErrorView),
    )
)]
pub async fn list_quarantined_vmids(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<Vec<QuarantinedVmidView>>, Error> {
    caller.require_admin()?;
    Ok(Json(
        sqlx::query_as(
            "SELECT vmid, gateway_id, reason, quarantined_at FROM quarantined_vmids \
             ORDER BY quarantined_at, vmid",
        )
        .fetch_all(state.db().pool())
        .await?,
    ))
}

/// `POST /api/admin/quarantined-vmids/{vmid}/clear` — release one quarantined VMID after proof.
///
/// The server reads Proxmox itself: the cluster must be quorate with every
/// node answering, no node may list the VMID as a QEMU or LXC guest, and no
/// node may report an active task for it. Only then are the quarantine row and
/// the VMID reservation deleted, in one transaction with the audit entry.
#[utoipa::path(
    post,
    path = "/api/admin/quarantined-vmids/{vmid}/clear",
    tag = "admin",
    params(("vmid" = u32, Path, description = "A quarantined gateway VMID")),
    responses(
        (status = 204, description = "Absence was proven; the quarantine and the reservation are gone"),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Only administrators may clear a quarantine", body = ErrorView),
        (status = 404, description = "The VMID is not quarantined", body = ErrorView),
        (status = 409, description = "Absence could not be proven; nothing changed. The error names the reason", body = ErrorView),
    )
)]
pub async fn clear_quarantined_vmid(
    State(state): State<AppState>,
    caller: Caller,
    Path(vmid): Path<u32>,
) -> Result<StatusCode, ClearError> {
    caller.require_admin()?;
    let pool = state.db().pool();
    let key = i32::try_from(vmid).map_err(|_| Error::NotFound)?;
    let mut tx = pool.begin().await?;
    // The row lock also serializes concurrent clears of the same VMID.
    let row: QuarantinedVmidView = sqlx::query_as(
        "SELECT vmid, gateway_id, reason, quarantined_at FROM quarantined_vmids \
         WHERE vmid = $1 FOR UPDATE",
    )
    .bind(key)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::NotFound)?;
    if let Err(reason) = prove_absent(&state, vmid).await {
        drop(tx);
        record_refusal(pool, &caller, &row, &reason).await;
        return Err(ClearError::Refused(reason));
    }
    sqlx::query("DELETE FROM quarantined_vmids WHERE vmid = $1")
        .bind(key)
        .execute(&mut *tx)
        .await?;
    match nephos_ipam::release_vmid_in(&mut tx, key).await {
        Ok(_) => {}
        Err(error) if is_foreign_key_violation(&error) => {
            drop(tx);
            let reason = "another record still references the VMID".to_owned();
            record_refusal(pool, &caller, &row, &reason).await;
            return Err(ClearError::Refused(reason));
        }
        Err(error) => return Err(Error::Internal(error.to_string()).into()),
    }
    audit::record(
        &mut *tx,
        &audit_entry(&caller, &row, AUDIT_ACTION, Outcome::Ok, None),
    )
    .await
    .map_err(|error| Error::Internal(error.to_string()))?;
    tx.commit().await?;
    tracing::warn!(vmid, gateway_id = %row.gateway_id, "cleared quarantined gateway VMID");
    Ok(StatusCode::NO_CONTENT)
}

/// `Ok` only for a complete proof; otherwise the reason it is not one.
async fn prove_absent(state: &AppState, vmid: u32) -> Result<(), String> {
    let Some(source) = state.vmid_absence_source().await else {
        return Err("no Proxmox connection is available to prove the VMID is free".to_owned());
    };
    match source.prove_absent(vmid).await {
        Ok(VmidAbsence::Proven) => Ok(()),
        Ok(VmidAbsence::GuestFound) => Err(format!("a guest on the cluster holds VMID {vmid}")),
        Ok(VmidAbsence::TaskActive { node }) => {
            Err(format!("a task for VMID {vmid} is active on node `{node}`"))
        }
        Err(error) => {
            tracing::warn!(%error, vmid, "could not prove the quarantined VMID is absent");
            Err(format!(
                "Proxmox could not prove the VMID is free ({error})"
            ))
        }
    }
}

/// A `restrict` key still points at the reservation (SQLSTATE 23001 or 23503).
fn is_foreign_key_violation(error: &nephos_ipam::Error) -> bool {
    matches!(error, nephos_ipam::Error::Sql(sqlx::Error::Database(db))
        if matches!(db.code().as_deref(), Some("23001" | "23503")))
}

fn audit_entry(
    caller: &Caller,
    row: &QuarantinedVmidView,
    action: &str,
    outcome: Outcome,
    refusal: Option<&str>,
) -> NewAuditEntry {
    NewAuditEntry {
        actor_kind: ActorKind::User,
        actor_id: Some(caller.id()),
        actor_name: caller.user.username.clone(),
        project_id: None,
        action: action.to_owned(),
        target_kind: Some("vpc_gateway".to_owned()),
        target_id: Some(row.gateway_id),
        operation_id: None,
        outcome,
        source_ip: None,
        detail: Some(
            json!({"vmid": row.vmid, "quarantine_reason": row.reason, "refusal": refusal}),
        ),
    }
}

/// Records a refused clear. Best effort: the refusal itself already stands.
async fn record_refusal(pool: &PgPool, caller: &Caller, row: &QuarantinedVmidView, reason: &str) {
    let entry = audit_entry(caller, row, AUDIT_ACTION, Outcome::Denied, Some(reason));
    if let Err(error) = audit::record(pool, &entry).await {
        tracing::error!(%error, "could not write the quarantine clear audit entry");
    }
}

/// Registers the quarantined VMID routes with session resolution.
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(LIST_PATH, get(list_quarantined_vmids))
        .route(CLEAR_PATH, post(clear_quarantined_vmid))
        .layer(middleware::from_fn_with_state(
            state,
            crate::auth::resolve_caller,
        ))
}

#[cfg(test)]
mod tests;
