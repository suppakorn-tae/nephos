//! The notification feed (MON-05): the caller's unread count, the open
//! alerts of the caller's projects, and marking an alert read.
//!
//! Every query is scoped to the projects the caller belongs to through the
//! store's project-scoped list ([`nephos_store::alerts::list_for_user`],
//! which reads through `project_effective_members` and skips deleting
//! projects). Marking an alert read first proves the alert is one of those
//! projects' alerts, because the store's `mark_read` does not check project
//! membership itself. Resolved alerts leave the feed: the engine resolves an
//! alert when its condition clears.

use axum::Json;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::middleware;
use axum::routing::{get, post};
use serde::Serialize;
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error, ErrorView};
use nephos_store::alerts::{self, Alert};

/// Path of the notification feed: `GET /api/notifications`.
pub const NOTIFICATIONS_PATH: &str = "/api/notifications";
/// Path of the unread count: `GET /api/notifications/unread-count`.
pub const NOTIFICATIONS_UNREAD_PATH: &str = "/api/notifications/unread-count";
/// Path template of mark read: `POST /api/notifications/{alert_id}/read`.
pub const NOTIFICATION_READ_PATH: &str = "/api/notifications/{alert_id}/read";

/// One notification: an open alert of one of the caller's projects, with the
/// caller's read state.
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct NotificationView {
    /// The alert's permanent UUIDv7 id (AD-09).
    pub id: Uuid,
    /// The project the alert belongs to.
    pub project_id: Uuid,
    /// The resource that raised the alert, when it has one.
    pub resource_id: Option<Uuid>,
    /// What happened: `vm_stopped`, `fs_full`, `cpu_high`, `cluster_readonly`
    /// or `storage_full`.
    pub alert_type: String,
    /// The human-readable message the engine recorded.
    pub message: String,
    /// When the alert was raised (UTC, AD-11).
    #[serde(with = "time::serde::rfc3339")]
    pub raised_at: OffsetDateTime,
    /// When the caller read the alert; `null` while unread.
    #[serde(with = "time::serde::rfc3339::option")]
    pub read_at: Option<OffsetDateTime>,
}

impl From<&Alert> for NotificationView {
    fn from(alert: &Alert) -> Self {
        Self {
            id: alert.id,
            project_id: alert.project_id,
            resource_id: alert.resource_id,
            alert_type: alert.alert_type.clone(),
            message: alert.message.clone(),
            raised_at: alert.raised_at,
            read_at: alert.read_at,
        }
    }
}

/// The unread count of the caller's notification feed.
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct UnreadCountView {
    /// Open alerts the caller has not read yet.
    pub unread: i64,
}

/// The caller's open (unresolved) alerts, newest first, scoped to the
/// projects the caller belongs to (ACC-04).
async fn open_alerts(state: &AppState, caller: &Caller) -> Result<Vec<Alert>, Error> {
    let alerts = alerts::list_for_user(state.db().pool(), caller.id())
        .await
        .map_err(|error| Error::Internal(error.to_string()))?;
    Ok(alerts
        .into_iter()
        .filter(|alert| alert.resolved_at.is_none())
        .collect())
}

/// `GET /api/notifications` — the open alerts of the caller's projects.
#[utoipa::path(
    get,
    path = NOTIFICATIONS_PATH,
    tag = "notifications",
    responses(
        (status = 200, description = "The open alerts of the caller's projects, newest first", body = Vec<NotificationView>),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 500, description = "A database failure", body = ErrorView),
    )
)]
pub(crate) async fn list_notifications(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<Vec<NotificationView>>, Error> {
    let alerts = open_alerts(&state, &caller).await?;
    Ok(Json(alerts.iter().map(NotificationView::from).collect()))
}

/// `GET /api/notifications/unread-count` — how many open alerts the caller
/// has not read.
#[utoipa::path(
    get,
    path = NOTIFICATIONS_UNREAD_PATH,
    tag = "notifications",
    responses(
        (status = 200, description = "The number of open, unread alerts of the caller's projects", body = UnreadCountView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 500, description = "A database failure", body = ErrorView),
    )
)]
pub(crate) async fn get_unread_count(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<UnreadCountView>, Error> {
    let alerts = open_alerts(&state, &caller).await?;
    let unread = alerts
        .iter()
        .filter(|alert| alert.read_at.is_none())
        .count() as i64;
    Ok(Json(UnreadCountView { unread }))
}

/// `POST /api/notifications/{alert_id}/read` — mark one alert read for the
/// caller. Idempotent: marking an already-read alert changes nothing.
#[utoipa::path(
    post,
    path = NOTIFICATION_READ_PATH,
    tag = "notifications",
    responses(
        (status = 204, description = "The alert is marked read for the caller"),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 404, description = "No such alert, or it is not in one of the caller's projects", body = ErrorView),
        (status = 500, description = "A database failure", body = ErrorView),
    )
)]
pub(crate) async fn mark_read(
    State(state): State<AppState>,
    caller: Caller,
    Path(alert_id): Path<Uuid>,
) -> Result<StatusCode, Error> {
    let pool = state.db().pool();
    // ACC-04: the store's `mark_read` writes the per-user read row without
    // checking project membership, so the alert must first be proven to
    // belong to one of the caller's projects through the project-scoped
    // list. An alert outside the caller's projects answers 404 and no read
    // row is written.
    let mine = alerts::list_for_user(pool, caller.id())
        .await
        .map_err(|error| Error::Internal(error.to_string()))?;
    if !mine.iter().any(|alert| alert.id == alert_id) {
        return Err(Error::NotFound);
    }
    alerts::mark_read(pool, alert_id, caller.id())
        .await
        .map_err(|error| Error::Internal(error.to_string()))?;
    Ok(StatusCode::NO_CONTENT)
}

/// Builds the notifications router.
///
/// `resolve_caller` runs outermost so every route sees the signed-in caller
/// (or answers `401`). The feed is always scoped by the caller's user id.
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(NOTIFICATIONS_PATH, get(list_notifications))
        .route(NOTIFICATIONS_UNREAD_PATH, get(get_unread_count))
        .route(NOTIFICATION_READ_PATH, post(mark_read))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::auth::resolve_caller,
        ))
        .with_state(state)
}

#[cfg(test)]
#[path = "notifications_tests.rs"]
mod notifications_tests;
