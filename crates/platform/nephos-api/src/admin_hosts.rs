//! Admin API for updating a host's placement limits and maintenance state.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{patch, put};
use axum::{Extension, Json, Router, middleware};
use nephos_store::hosts;
use serde::Deserialize;
use tokio::sync::Mutex;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error, ErrorView};

pub(crate) mod exit_priority;

pub(crate) use exit_priority::request_exit_sync;
pub use exit_priority::{EXIT_PRIORITY_PATH, SetExitPriorityRequest};

/// Path of `PATCH /api/admin/hosts/{id}`.
pub const HOST_PATH: &str = "/api/admin/hosts/{id}";

pub(crate) fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(HOST_PATH, patch(update_host))
        .route(
            EXIT_PRIORITY_PATH,
            put(exit_priority::set_exit_priority).delete(exit_priority::clear_exit_priority),
        )
        // A capacity edit uses a pool connection for the transaction and a
        // second for the placement read. Queue edits before they take either.
        .layer(Extension(Arc::new(Mutex::new(()))))
        .layer(middleware::from_fn_with_state(
            state,
            crate::auth::resolve_caller,
        ))
}

/// Host settings to change. Omitted or null fields keep their current value.
#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateHostRequest {
    /// The CPU overcommit ratio, from 1.0 through 10.0.
    #[schema(minimum = 1.0, maximum = 10.0)]
    pub cpu_overcommit_ratio: Option<f64>,
    /// The number of hardware threads available to Nephos.
    #[schema(minimum = 1)]
    pub cpu_thread_limit: Option<i32>,
    /// The memory in MiB available to Nephos.
    #[schema(minimum = 0)]
    pub memory_limit_mib: Option<i32>,
    /// Whether to stop accepting new placements on this host.
    pub maintenance: Option<bool>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum UpdateHostError {
    #[error(transparent)]
    Auth(#[from] Error),
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
    #[error(transparent)]
    Store(#[from] nephos_store::Error),
    #[error("no host has this id")]
    NotFound,
    #[error("{0}")]
    Invalid(String),
}

impl IntoResponse for UpdateHostError {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Auth(error) => return error.into_response(),
            Self::Sql(error) => return Error::from(error).into_response(),
            Self::Store(error) => return Error::Internal(error.to_string()).into_response(),
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::Invalid(_) => StatusCode::BAD_REQUEST,
        };
        (
            status,
            Json(ErrorView {
                error: self.to_string(),
            }),
        )
            .into_response()
    }
}

#[derive(sqlx::FromRow)]
struct HostSettings {
    cpu_threads: i16,
    cpu_thread_limit: i32,
    cpu_overcommit_ratio: f64,
    memory_mib: i64,
}

impl UpdateHostRequest {
    fn validate(
        &self,
        host: HostSettings,
        used_vcpu: i64,
        used_memory_mib: i64,
    ) -> Result<(), UpdateHostError> {
        let hardware_threads = host.cpu_threads;
        let threads = self.cpu_thread_limit.unwrap_or(host.cpu_thread_limit);
        if self.cpu_thread_limit.is_some() && !(1..=i32::from(hardware_threads)).contains(&threads)
        {
            return Err(UpdateHostError::Invalid(format!(
                "thread limit must be between 1 and {hardware_threads}"
            )));
        }

        let used = used_vcpu as f64;
        let ratio = self
            .cpu_overcommit_ratio
            .unwrap_or(host.cpu_overcommit_ratio);
        // The store persists the ratio as numeric(4,2). Check both the request
        // and that stored precision, so rounding cannot leave too little capacity.
        let ratio_hundredths = (ratio * 100.0).round();
        if self.cpu_overcommit_ratio.is_some() {
            let required = used / f64::from(threads);
            if !(1.0..=10.0).contains(&ratio) || ratio.min(ratio_hundredths / 100.0) < required {
                let minimum = (used * 100.0 / f64::from(threads)).ceil() / 100.0;
                return Err(UpdateHostError::Invalid(format!(
                    "ratio too low: {used_vcpu} vCPU are already given out; minimum is {minimum:.2}×"
                )));
            }
        }
        if self.cpu_thread_limit.is_some() {
            let minimum = (used * 100.0 / ratio_hundredths).ceil();
            if f64::from(threads) < minimum {
                return Err(UpdateHostError::Invalid(format!(
                    "thread limit too low: {used_vcpu} vCPU are already given out; minimum is {minimum:.0} threads"
                )));
            }
        }

        if let Some(limit) = self.memory_limit_mib.map(i64::from) {
            let memory_mib = host.memory_mib;
            if !(0..=memory_mib).contains(&limit) {
                return Err(UpdateHostError::Invalid(format!(
                    "memory limit must be between 0 and {memory_mib} MiB"
                )));
            }
            if limit < used_memory_mib {
                return Err(UpdateHostError::Invalid(format!(
                    "memory limit too low: {used_memory_mib} MiB are already given out"
                )));
            }
        }
        Ok(())
    }
}

/// Changes a host's capacity settings or whether it accepts new placements.
#[utoipa::path(
    patch,
    path = "/api/admin/hosts/{id}",
    tag = "admin",
    operation_id = "admin_update_host",
    params(("id" = Uuid, Path, description = "The host to update")),
    request_body = UpdateHostRequest,
    responses(
        (status = 204, description = "The host settings were updated"),
        (status = 400, description = "The patch is empty, invalid, or would leave too little capacity", body = ErrorView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Only administrators may update hosts", body = ErrorView),
        (status = 404, description = "No host with this id", body = ErrorView),
    )
)]
pub(crate) async fn update_host(
    State(state): State<AppState>,
    Extension(updates): Extension<Arc<Mutex<()>>>,
    caller: Caller,
    Path(id): Path<Uuid>,
    body: Bytes,
) -> Result<StatusCode, UpdateHostError> {
    caller.require_admin()?;
    if body.is_empty() {
        return Err(Error::BadRequest("nothing to change").into());
    }
    let request: UpdateHostRequest =
        serde_json::from_slice(&body).map_err(|_| Error::BadRequest("invalid host update body"))?;
    let changes_capacity = request.cpu_overcommit_ratio.is_some()
        || request.cpu_thread_limit.is_some()
        || request.memory_limit_mib.is_some();
    if !changes_capacity && request.maintenance.is_none() {
        return Err(Error::BadRequest("nothing to change").into());
    }

    let pool = state.db().pool();
    let _update = updates.lock().await;
    let mut tx = pool.begin().await?;
    let host: HostSettings = sqlx::query_as(
        "select cpu_threads, coalesce(cpu_thread_limit, cpu_threads)::int as cpu_thread_limit, \
                cpu_overcommit_ratio::float8 as cpu_overcommit_ratio, memory_mib \
         from hosts where id = $1 for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(UpdateHostError::NotFound)?;
    if changes_capacity {
        // Placement holds the same host lock until its assignment commits.
        // Sample allocations after taking the lock to see those assignments.
        let overhead_mib = nephos_store::vm_memory_overhead_mib(pool).await?;
        let usage = hosts::candidates(pool, overhead_mib)
            .await?
            .into_iter()
            .find(|host| host.id == id)
            .ok_or(UpdateHostError::NotFound)?;
        request.validate(host, usage.used_vcpu, usage.used_memory_mib)?;
    }

    if let Some(ratio) = request.cpu_overcommit_ratio {
        hosts::set_cpu_overcommit_ratio(&mut *tx, id, ratio).await?;
    }
    if let Some(limit) = request.cpu_thread_limit {
        hosts::set_cpu_thread_limit(&mut *tx, id, Some(limit)).await?;
    }
    if let Some(limit) = request.memory_limit_mib {
        hosts::set_memory_limit_mib(&mut *tx, id, Some(limit)).await?;
    }
    if let Some(maintenance) = request.maintenance {
        hosts::set_maintenance(&mut *tx, id, maintenance).await?;
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
#[path = "admin_hosts_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "admin_hosts_exit_tests.rs"]
mod exit_tests;
