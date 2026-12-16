//! Administrator-only API for the Updates wizard: versions, release check, and update runs.

mod views;

use axum::extract::{Path, State, rejection::JsonRejection};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router, middleware};
use nephos_engine::{release_check, update_run};
use nephos_store::audit::{self, ActorKind, NewAuditEntry, Outcome};
use nephos_store::updates::{UpdateRun, get_run, latest_verified_release};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error, ErrorView};
use views::UpdatesError;
pub use views::{
    AgentVersionView, CheckView, ReleaseView, StartRunRequest, UpdateRunView, UpdatesOverview,
};

/// Path of `GET /api/admin/updates`.
pub const UPDATES_PATH: &str = "/api/admin/updates";
/// Path of `POST /api/admin/updates/check`.
pub const CHECK_PATH: &str = "/api/admin/updates/check";
/// Path of `POST /api/admin/updates/runs`.
pub const RUNS_PATH: &str = "/api/admin/updates/runs";
/// Path of `GET /api/admin/updates/runs/active`.
pub const ACTIVE_RUN_PATH: &str = "/api/admin/updates/runs/active";
/// Path of `GET /api/admin/updates/runs/{id}`.
pub const RUN_PATH: &str = "/api/admin/updates/runs/{id}";
/// Path of `POST /api/admin/updates/runs/{id}/retry`.
pub const RETRY_PATH: &str = "/api/admin/updates/runs/{id}/retry";
/// Path of `POST /api/admin/updates/runs/{id}/skip`.
pub const SKIP_PATH: &str = "/api/admin/updates/runs/{id}/skip";
/// Path of `POST /api/admin/updates/runs/{id}/stop`.
pub const STOP_PATH: &str = "/api/admin/updates/runs/{id}/stop";

/// The version of the running panel: the same build version `update_run::Config`
/// reads (`CARGO_PKG_VERSION`; every crate shares the workspace version).
const PANEL_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Registers the updates routes with session resolution.
pub(crate) fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(UPDATES_PATH, get(overview))
        .route(CHECK_PATH, post(check))
        .route(RUNS_PATH, post(start_run))
        .route(ACTIVE_RUN_PATH, get(active_run))
        .route(RUN_PATH, get(get_run_view))
        .route(RETRY_PATH, post(retry_run))
        .route(SKIP_PATH, post(skip_run))
        .route(STOP_PATH, post(stop_run))
        .layer(middleware::from_fn_with_state(
            state,
            crate::auth::resolve_caller,
        ))
}

type Result<T> = std::result::Result<T, UpdatesError>;

/// The one unfinished run, if any. More than one (not expected) shows the oldest.
async fn unfinished_run(pool: &PgPool) -> Result<Option<UpdateRun>> {
    Ok(sqlx::query_as(
        "SELECT * FROM update_runs WHERE finished_at IS NULL ORDER BY started_at, id LIMIT 1",
    )
    .fetch_optional(pool)
    .await?)
}

/// Writes the audit row of a change. The change already happened, so a failure
/// is logged and does not turn the answer into an error.
async fn audit_change(pool: &PgPool, caller: &Caller, action: &str, run: Option<&UpdateRun>) {
    let entry = NewAuditEntry {
        actor_kind: ActorKind::User,
        actor_id: Some(caller.id()),
        actor_name: caller.user.username.clone(),
        project_id: None,
        action: action.to_owned(),
        target_kind: run.map(|_| "update_run".to_owned()),
        target_id: run.map(|run| run.id),
        operation_id: None,
        outcome: Outcome::Ok,
        source_ip: None,
        detail: run.map(|run| json!({"target_version": run.target_version, "state": run.state})),
    };
    if let Err(error) = audit::record(pool, &entry).await {
        tracing::error!(%error, action, "could not write the update audit entry");
    }
}

/// `GET /api/admin/updates` — running versions, the newest release and the active run.
#[utoipa::path(
    get,
    path = "/api/admin/updates",
    tag = "admin",
    responses(
        (status = 200, description = "Panel and agent versions, the newest verified release and the active run", body = UpdatesOverview),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Only administrators may read updates", body = ErrorView),
    )
)]
pub(crate) async fn overview(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<UpdatesOverview>> {
    caller.require_admin()?;
    let pool = state.db().pool();
    let agents = sqlx::query_as::<_, AgentVersionView>(
        "SELECT id AS host_id, name, agent_version, agent_seen_at FROM hosts ORDER BY name, id",
    )
    .fetch_all(pool)
    .await?;
    Ok(Json(UpdatesOverview {
        panel_version: PANEL_VERSION.to_owned(),
        agents,
        latest_release: latest_verified_release(pool).await?.map(Into::into),
        active_run: unfinished_run(pool).await?.map(Into::into),
    }))
}

/// `POST /api/admin/updates/check` — look for a new release now.
#[utoipa::path(
    post,
    path = "/api/admin/updates/check",
    tag = "admin",
    responses(
        (status = 200, description = "The newest verified release, or null when there is none", body = CheckView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Only administrators may check for updates", body = ErrorView),
        (status = 502, description = "The release feed could not be read or verified", body = ErrorView),
    )
)]
pub(crate) async fn check(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<CheckView>> {
    caller.require_admin()?;
    let pool = state.db().pool();
    let release = release_check::check_now(pool)
        .await
        .map_err(|_| UpdatesError::Feed)?;
    audit_change(pool, &caller, "update.check", None).await;
    Ok(Json(CheckView {
        latest_release: release.map(Into::into),
    }))
}

/// `POST /api/admin/updates/runs` — start an update run for a verified release.
#[utoipa::path(
    post,
    path = "/api/admin/updates/runs",
    tag = "admin",
    request_body = StartRunRequest,
    responses(
        (status = 201, description = "The run was started. Its state is `failed` when a pre-flight step failed; `steps.error` says why", body = UpdateRunView),
        (status = 400, description = "The body is not a JSON object with target_version", body = ErrorView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Only administrators may start updates", body = ErrorView),
        (status = 409, description = "Another run is in progress", body = ErrorView),
        (status = 422, description = "The release is unknown or not verified", body = ErrorView),
    )
)]
pub(crate) async fn start_run(
    State(state): State<AppState>,
    caller: Caller,
    request: std::result::Result<Json<StartRunRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<UpdateRunView>)> {
    caller.require_admin()?;
    let Json(request) =
        request.map_err(|_| Error::BadRequest("send a JSON object with a target_version"))?;
    let pool = state.db().pool();
    let database_url = std::env::var("NEPHOS_DATABASE_URL").unwrap_or_default();
    let config = update_run::Config::from_env(database_url)?;
    let run = update_run::start(pool, &config, &request.target_version, caller.id()).await?;
    audit_change(pool, &caller, "update.start", Some(&run)).await;
    Ok((StatusCode::CREATED, Json(run.into())))
}

/// `GET /api/admin/updates/runs/active` — the unfinished run.
#[utoipa::path(
    get,
    path = "/api/admin/updates/runs/active",
    tag = "admin",
    responses(
        (status = 200, description = "The unfinished run", body = UpdateRunView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Only administrators may read updates", body = ErrorView),
        (status = 404, description = "No run is in progress", body = ErrorView),
    )
)]
pub(crate) async fn active_run(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<UpdateRunView>> {
    caller.require_admin()?;
    let run = unfinished_run(state.db().pool())
        .await?
        .ok_or(UpdatesError::NoActiveRun)?;
    Ok(Json(run.into()))
}

/// `GET /api/admin/updates/runs/{id}` — the progress of one run.
#[utoipa::path(
    get,
    path = "/api/admin/updates/runs/{id}",
    tag = "admin",
    params(("id" = Uuid, Path, description = "The update run")),
    responses(
        (status = 200, description = "The run as stored", body = UpdateRunView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Only administrators may read updates", body = ErrorView),
        (status = 404, description = "No run with this id", body = ErrorView),
    )
)]
pub(crate) async fn get_run_view(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<Json<UpdateRunView>> {
    caller.require_admin()?;
    let run = get_run(state.db().pool(), id)
        .await?
        .ok_or(UpdatesError::NotFound)?;
    Ok(Json(run.into()))
}

/// `POST /api/admin/updates/runs/{id}/retry` — retry the step the run stopped at.
///
/// That is the agents host, the panel hand-off or the gateway that failed to rebuild.
#[utoipa::path(
    post,
    path = "/api/admin/updates/runs/{id}/retry",
    tag = "admin",
    params(("id" = Uuid, Path, description = "The update run")),
    responses(
        (status = 200, description = "The run was resumed", body = UpdateRunView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Only administrators may retry updates", body = ErrorView),
        (status = 404, description = "No run with this id", body = ErrorView),
        (status = 409, description = "The run has no stopped step to retry", body = ErrorView),
    )
)]
pub(crate) async fn retry_run(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<Json<UpdateRunView>> {
    caller.require_admin()?;
    let pool = state.db().pool();
    let run = get_run(pool, id).await?.ok_or(UpdatesError::NotFound)?;
    let run = if run.steps["agents"]["state"] == "stopped" {
        update_run::agents::retry_host(pool, id).await?
    } else if run.steps["panel"]["state"] == "failed" {
        update_run::panel::retry_panel(pool, id).await?
    } else if run.steps["gateways"]["state"] == "stopped" {
        update_run::gateways::retry_gateway(pool, id).await?
    } else {
        return Err(UpdatesError::Conflict(
            "the run has no stopped step to retry",
        ));
    };
    audit_change(pool, &caller, "update.retry", Some(&run)).await;
    Ok(Json(run.into()))
}

/// `POST /api/admin/updates/runs/{id}/skip` — skip the host the agents step stopped at.
///
/// A run at the gateways step, or paused there, skips the gateways not yet rebuilt
/// and finishes.
#[utoipa::path(
    post,
    path = "/api/admin/updates/runs/{id}/skip",
    tag = "admin",
    params(("id" = Uuid, Path, description = "The update run")),
    responses(
        (status = 200, description = "The host was skipped and the run resumed, or the gateways step was skipped and the run finished", body = UpdateRunView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Only administrators may skip hosts or gateways", body = ErrorView),
        (status = 404, description = "No run with this id", body = ErrorView),
        (status = 409, description = "The agents step is not stopped and the run is not at the gateways step", body = ErrorView),
    )
)]
pub(crate) async fn skip_run(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<Json<UpdateRunView>> {
    caller.require_admin()?;
    let pool = state.db().pool();
    let run = get_run(pool, id).await?.ok_or(UpdatesError::NotFound)?;
    let at_gateways = run.state == update_run::STATE_GATEWAYS
        || (run.state == update_run::STATE_STOPPED && run.steps["gateways"]["state"] == "stopped");
    let run = if run.steps["agents"]["state"] == "stopped" {
        update_run::agents::skip_host(pool, id).await?
    } else if at_gateways {
        update_run::gateways::skip_gateways(pool, id).await?
    } else {
        return Err(UpdatesError::Conflict(
            "only a stopped agents step or the gateways step can be skipped",
        ));
    };
    audit_change(pool, &caller, "update.skip", Some(&run)).await;
    Ok(Json(run.into()))
}

/// `POST /api/admin/updates/runs/{id}/stop` — finish an unfinished run.
#[utoipa::path(
    post,
    path = "/api/admin/updates/runs/{id}/stop",
    tag = "admin",
    params(("id" = Uuid, Path, description = "The update run")),
    responses(
        (status = 200, description = "The run is finished and no host is offered the update", body = UpdateRunView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Only administrators may stop updates", body = ErrorView),
        (status = 404, description = "No run with this id", body = ErrorView),
        (status = 409, description = "The run is already finished", body = ErrorView),
    )
)]
pub(crate) async fn stop_run(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<Json<UpdateRunView>> {
    caller.require_admin()?;
    let pool = state.db().pool();
    let run = update_run::stop(pool, id).await?;
    audit_change(pool, &caller, "update.stop", Some(&run)).await;
    Ok(Json(run.into()))
}

#[cfg(test)]
#[path = "admin_updates_tests.rs"]
mod tests;
