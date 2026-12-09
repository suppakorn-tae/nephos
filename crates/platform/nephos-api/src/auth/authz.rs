//! Authorisation by project role (ACC-01, ACC-02, ACC-05, PRJ-06).
//!
//! This is the seam the auth middleware (`resolve_caller`) hands off to: once
//! a request has a [`Caller`], these helpers decide what that caller may do
//! in a project.
//!
//! - [`ProjectRole`] — Owner, Member or Viewer, matching the `project_role`
//!   enum in the database. [`ProjectRole::may_write`] is false for Viewer,
//!   so a Viewer is read-only.
//! - [`ProjectMember`] — the caller and their role in one project, with
//!   [`ProjectMember::require_write`] and [`ProjectMember::require_owner`].
//! - [`project_member`] — resolves the caller's role in a project. A caller
//!   who is not a member receives `404`: a project's existence must not leak
//!   to non-members (ACC-01). An administrator reaches every project as
//!   owner (ACC-02).
//! - [`projects_creation_open`] — the ACC-05 setting: any signed-in user may
//!   create projects, or administrators only.
//! - [`guard_project_creation`] — middleware refusing mutating requests when
//!   creation is admin-only and the caller is not an administrator.
//!
//! # Status codes
//!
//! - `401` — no live session (handled by the [`Caller`] extractor, see
//!   [`crate::auth::Caller`]).
//! - `404` — not a member of the project (existence hidden, ACC-01).
//! - `403` — member but read-only (Viewer), not an owner where one is
//!   required, or not an administrator where one is required.

use axum::extract::{Request, State};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use sqlx::PgPool;
use uuid::Uuid;

use super::{Caller, Error};
use crate::AppState;

/// The fixed set of project roles, matching the `project_role` enum
/// (ACC-01). Order is least to most privileged.
#[derive(
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Debug,
    Default,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum ProjectRole {
    #[default]
    Viewer,
    Member,
    Owner,
}

impl ProjectRole {
    /// The value stored in `project_members.role`.
    pub const fn as_str(self) -> &'static str {
        match self {
            ProjectRole::Viewer => "viewer",
            ProjectRole::Member => "member",
            ProjectRole::Owner => "owner",
        }
    }

    /// Whether this role may create, change or delete resources in the
    /// project. Viewer is read-only.
    pub const fn may_write(self) -> bool {
        matches!(self, ProjectRole::Owner | ProjectRole::Member)
    }
}

impl std::str::FromStr for ProjectRole {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "viewer" => Ok(ProjectRole::Viewer),
            "member" => Ok(ProjectRole::Member),
            "owner" => Ok(ProjectRole::Owner),
            other => Err(Error::Internal(format!("unknown project role {other:?}"))),
        }
    }
}

impl std::fmt::Display for ProjectRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The signed-in caller and their role in one project.
#[derive(Clone, Debug)]
pub struct ProjectMember {
    /// Who is calling.
    pub caller: Caller,
    /// Their role in `project_id`.
    pub role: ProjectRole,
    /// The project in question.
    pub project_id: Uuid,
}

impl ProjectMember {
    /// Whether this member may change the project (Owner or Member).
    pub fn may_write(self) -> bool {
        self.role.may_write()
    }

    /// Refuses the request unless the member may write (`403` for Viewer).
    pub fn require_write(&self) -> Result<(), Error> {
        if self.role.may_write() {
            Ok(())
        } else {
            Err(Error::Forbidden)
        }
    }

    /// Refuses the request unless the member is an Owner (`403` otherwise).
    pub fn require_owner(&self) -> Result<(), Error> {
        if self.role == ProjectRole::Owner {
            Ok(())
        } else {
            Err(Error::Forbidden)
        }
    }
}

/// The caller's role in `project_id`, or `404` when they are not a member.
///
/// An administrator reaches every project as owner (ACC-02); a non-member —
/// including a signed-in user with no membership — receives `404`, so the
/// project's existence is not revealed (ACC-01).
pub async fn project_member(
    pool: &PgPool,
    caller: &Caller,
    project_id: Uuid,
) -> Result<ProjectMember, Error> {
    if caller.is_admin() {
        return Ok(ProjectMember {
            caller: caller.clone(),
            role: ProjectRole::Owner,
            project_id,
        });
    }
    let role: Option<(String,)> = sqlx::query_as(
        "select m.role::text from project_members m \
         where m.project_id = $1 and m.user_id = $2",
    )
    .bind(project_id)
    .bind(caller.id())
    .fetch_optional(pool)
    .await?;
    let role = role
        .map(|(r,)| r.as_str().parse::<ProjectRole>())
        .transpose()?
        .ok_or(Error::NotFound)?;
    Ok(ProjectMember {
        caller: caller.clone(),
        role,
        project_id,
    })
}

/// The ACC-05 setting key: who may create projects.
const PROJECTS_CREATION_KEY: &str = "projects.creation";

/// Whether any signed-in user may create a project (ACC-05).
///
/// Reads the `projects.creation` setting. A missing row means open: any
/// signed-in user may create. The row value is JSON like `{"mode": "any"}`
/// or `{"mode": "admins_only"}`; any other value (including a missing or
/// non-string `mode`) is treated as open.
pub async fn projects_creation_open(pool: &PgPool) -> Result<bool, Error> {
    let mode: Option<Option<String>> =
        sqlx::query_scalar("select value->>'mode' from settings where key = $1")
            .bind(PROJECTS_CREATION_KEY)
            .fetch_optional(pool)
            .await?;
    Ok(mode != Some(Some("admins_only".to_owned())))
}

/// Middleware that refuses mutating requests (`POST`, `PUT`, `PATCH`,
/// `DELETE`) when project creation is restricted to admins and the caller is
/// not one, for routes that create a project. Wire it in front of the create
/// route when issue #18 (projects API) lands; it is registered here so the
/// decision lives next to the setting.
///
/// A request without a caller passes through: the [`Caller`] extractor on
/// the route itself answers `401` to an unauthenticated caller.
pub async fn guard_project_creation(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    if !matches!(
        request.method(),
        &Method::POST | &Method::PUT | &Method::PATCH | &Method::DELETE
    ) {
        return next.run(request).await;
    }
    let Some(caller) = request.extensions().get::<Caller>().cloned() else {
        return next.run(request).await;
    };
    match projects_creation_open(state.db().pool()).await {
        Ok(true) => next.run(request).await,
        Ok(false) if caller.is_admin() => next.run(request).await,
        Ok(false) => Error::Forbidden.into_response(),
        Err(_) => Error::Internal("could not read the project creation setting".to_owned())
            .into_response(),
    }
}

#[cfg(test)]
mod tests;
