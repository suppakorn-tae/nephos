//! Health endpoints: liveness (`/healthz`) and readiness (`/readyz`).
//!
//! `/healthz` only says the process is up, so a database or Proxmox outage
//! never fails it. `/readyz` checks the database and reports a read-only
//! cluster (`cluster_read_only`, no 503: reads still work); Proxmox joins
//! the same check later (architecture §Watching Nephos itself,
//! NFR-06).

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use nephos_store::Database;
use serde::Serialize;
use utoipa::ToSchema;

use crate::AppState;

/// Path of the liveness endpoint.
pub const HEALTHZ_PATH: &str = "/healthz";
/// Path of the readiness endpoint.
pub const READYZ_PATH: &str = "/readyz";

/// Body of `GET /readyz`.
#[derive(Debug, Serialize, ToSchema)]
pub struct Ready {
    /// `"ready"` when every dependency is reachable, otherwise `"not ready"`.
    pub status: String,
    /// `"ok"`, or what failed and what to do about it.
    pub database: String,
    /// `true` while Proxmox has no quorum: Nephos still answers reads, but
    /// jobs that change Proxmox wait until quorum is back (NFR-06).
    pub cluster_read_only: bool,
}

/// `GET /healthz` — liveness.
///
/// Answers as long as the process is running. It checks no dependency and
/// takes no state, so it stays available during a database or Proxmox
/// outage.
#[utoipa::path(
    get,
    path = "/healthz",
    tag = "health",
    responses((status = 200, description = "The process is running"))
)]
pub async fn healthz() -> StatusCode {
    StatusCode::OK
}

/// `GET /readyz` — readiness.
///
/// Checks the database with one cheap query. When it cannot, answers
/// `503 Service Unavailable` with a body saying what to fix (UX-03).
#[utoipa::path(
    get,
    path = "/readyz",
    tag = "health",
    responses(
        (status = 200, description = "Every dependency is reachable", body = Ready),
        (status = 503, description = "A dependency is not reachable; the body names it", body = Ready)
    )
)]
pub async fn readyz(State(state): State<AppState>) -> (StatusCode, Json<Ready>) {
    match database_ready(state.db()).await {
        Ok(()) => (
            StatusCode::OK,
            Json(Ready {
                status: "ready".to_owned(),
                database: "ok".to_owned(),
                cluster_read_only: state.cluster_read_only(),
            }),
        ),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(Ready {
                status: "not ready".to_owned(),
                database: format!(
                    "{error}; check that NEPHOS_DATABASE_URL points at a running PostgreSQL server"
                ),
                cluster_read_only: state.cluster_read_only(),
            }),
        ),
    }
}

/// The readiness check: one round-trip to PostgreSQL.
async fn database_ready(db: &Database) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT 1").execute(db.pool()).await.map(|_| ())
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::body::Body;
    use axum::http::Request;
    use axum::routing::get;
    use nephos_store::{Database, TestDatabase};
    use tower::ServiceExt;

    use super::*;

    fn request(path: &str) -> Request<Body> {
        Request::builder()
            .uri(path)
            .body(Body::empty())
            .expect("build request")
    }

    #[tokio::test]
    async fn healthz_is_ok_without_a_database() {
        // No AppState at all: liveness must not need the database.
        let app = Router::new().route(HEALTHZ_PATH, get(healthz));
        let response = app
            .oneshot(request(HEALTHZ_PATH))
            .await
            .expect("send request");
        assert_eq!(response.status(), StatusCode::OK);
    }

    /// Skip cleanly when no test Postgres is reachable, like the store crate;
    /// prints why.
    async fn fresh() -> Option<TestDatabase> {
        match TestDatabase::new().await {
            Ok(test) => Some(test),
            Err(error) => {
                eprintln!("nephos-api: no test Postgres (set NEPHOS_TEST_ADMIN_URL): {error}");
                None
            }
        }
    }

    #[tokio::test]
    async fn readyz_is_ok_against_a_migrated_database() {
        let Some(test) = fresh().await else {
            return;
        };
        let db = Database::connect(test.url())
            .await
            .expect("connect and migrate");
        let app = crate::router(AppState::new(db));

        let response = app
            .oneshot(request(READYZ_PATH))
            .await
            .expect("send request");
        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .expect("read body");
        assert!(
            String::from_utf8_lossy(&body).contains("\"ready\""),
            "body says ready: {}",
            String::from_utf8_lossy(&body)
        );
    }

    #[test]
    fn the_openapi_document_registers_both_health_paths() {
        let document = crate::openapi();
        assert!(document.paths.paths.contains_key(HEALTHZ_PATH));
        assert!(document.paths.paths.contains_key(READYZ_PATH));
    }
}
