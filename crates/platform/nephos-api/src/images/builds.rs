//! Shared image builds readable by signed-in callers.

use axum::{Json, extract::State};
use serde::Serialize;
use sqlx::FromRow;
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error};

/// Path of `GET /api/images/builds`.
pub const BUILDS_PATH: &str = "/api/images/builds";

/// A tested image build as the API returns it.
#[derive(Debug, Serialize, ToSchema)]
pub struct BuildView {
    /// Permanent id (UUIDv7, AD-09).
    pub id: Uuid,
    /// The release the build belongs to.
    pub release_id: Uuid,
    /// The build serial.
    pub serial: String,
    /// Why the build was pulled.
    pub reason: String,
    /// The test result.
    pub test_result: String,
    /// When the build was pulled, in UTC.
    #[serde(with = "time::serde::rfc3339")]
    pub pulled_at: OffsetDateTime,
    /// What will not work in a VM made from this build (IMG-09): empty for a
    /// full build, a list of plain-words notes for a basic one. Show them
    /// before the user creates the VM.
    pub limitations: Vec<String>,
}

/// What a basic build (boots, console only) cannot do (IMG-09).
fn limitations_for(test_result: &str) -> Vec<String> {
    if test_result != "basic" {
        return Vec::new();
    }
    [
        "Cloud-init was not confirmed to work: the login user, SSH keys and password may not be set.",
        "The guest agent was not confirmed to work: the IP address, graceful shutdown and password changes may not work.",
        "Use the serial or graphical console to log in.",
    ]
    .map(str::to_owned)
    .to_vec()
}

#[derive(FromRow)]
struct BuildRow {
    id: Uuid,
    release_id: Uuid,
    serial: String,
    reason: String,
    test_result: String,
    pulled_at: OffsetDateTime,
}

/// `GET /api/images/builds` — tested image builds (signed-in callers).
#[utoipa::path(
    get,
    path = "/api/images/builds",
    tag = "images",
    responses(
        (status = 200, description = "The image builds", body = Vec<BuildView>),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
    )
)]
pub async fn list_builds(
    State(state): State<AppState>,
    _caller: Caller,
) -> Result<Json<Vec<BuildView>>, Error> {
    let pool = state.db().pool();
    let rows: Vec<BuildRow> = sqlx::query_as(
        "select b.id, b.release_id, case when b.catalog_copy is null then b.serial else r.id::text end as serial, \
                b.reason::text, b.test_result::text, b.pulled_at \
         from image_builds b join image_releases r on b.release_id = r.id \
         where b.removed_at is null and r.project_id is null \
           and (b.catalog_copy is null or (r.offered and b.test_result in ('full', 'basic'))) \
         order by pulled_at desc",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| Error::Internal(e.to_string()))?;
    Ok(Json(
        rows.into_iter()
            .map(|r| BuildView {
                id: r.id,
                release_id: r.release_id,
                serial: r.serial.clone(),
                reason: r.reason.clone(),
                limitations: limitations_for(&r.test_result),
                test_result: r.test_result.clone(),
                pulled_at: r.pulled_at,
            })
            .collect(),
    ))
}

#[cfg(test)]
mod limitation_tests {
    use super::limitations_for;

    #[test]
    fn only_basic_builds_carry_limitations() {
        assert!(limitations_for("full").is_empty());
        assert!(limitations_for("failed").is_empty());
        assert!(!limitations_for("basic").is_empty());
    }
}
