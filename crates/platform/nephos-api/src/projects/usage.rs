//! Read-only project quota usage for members and administrators (MON-04).

use axum::Json;
use axum::extract::{Path, State};
use uuid::Uuid;

use crate::AppState;
use crate::admin_overview::{PROJECT_USAGE_SQL, ProjectUsageView};
use crate::auth::{Caller, Error, project_member};

pub(super) const PROJECT_USAGE_PATH: &str = "/api/projects/{id}/usage";

/// Returns the active project's allocated resources and configured limits.
#[utoipa::path(
    get,
    path = "/api/projects/{id}/usage",
    tag = "projects",
    params(("id" = Uuid, Path, description = "The project's id")),
    responses(
        (status = 200, description = "Project usage and quota", body = ProjectUsageView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 404, description = "Project is unavailable or the caller is not a member", body = crate::auth::ErrorView),
    )
)]
pub(crate) async fn get_project_usage(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<Json<ProjectUsageView>, Error> {
    let pool = state.db().pool();
    project_member(pool, &caller, id).await?;
    let usage = sqlx::query_as(PROJECT_USAGE_SQL)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or(Error::NotFound)?;
    Ok(Json(usage))
}
