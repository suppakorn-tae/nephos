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
mod tests {
    use super::{
        AppState, Caller, Error, PROJECTS_CREATION_KEY, ProjectMember, ProjectRole,
        guard_project_creation, project_member, projects_creation_open,
    };
    use axum::Router;
    use axum::body::Body;
    use axum::extract::Request;
    use axum::http::{Method, StatusCode};
    use axum::middleware::from_fn_with_state;
    use axum::response::{IntoResponse, Response};
    use nephos_store::users::{NewUser, ThemeMode, User, create};
    use nephos_store::{Database, TestDatabase};
    use time::OffsetDateTime;
    use tower::ServiceExt;
    use uuid::Uuid;

    const HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHRzb21lc2FsdA$9pXZ0m9K2q3r3H0hH1n2cQ3v0kZ1n3o5Q7s9u1w3y5A8";

    async fn fresh() -> Option<(TestDatabase, Database)> {
        let test = TestDatabase::new().await.ok()?;
        let db = Database::connect(test.url()).await.ok()?;
        Some((test, db))
    }

    async fn make_user(db: &Database, username: &str, is_admin: bool) -> User {
        create(
            db.pool(),
            None,
            &NewUser {
                username: username.to_owned(),
                first_name: "First".to_owned(),
                last_name: "Last".to_owned(),
                email: None,
                is_admin,
                password_hash: Some(HASH.to_owned()),
                must_change: false,
            },
        )
        .await
        .expect("create user")
    }

    async fn make_project(db: &Database, name: &str) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query("INSERT INTO projects (id, name) VALUES ($1, $2)")
            .bind(id)
            .bind(name)
            .execute(db.pool())
            .await
            .expect("project");
        id
    }

    async fn make_member(db: &Database, project_id: Uuid, user_id: Uuid, role: ProjectRole) {
        sqlx::query(
            "INSERT INTO project_members (project_id, user_id, role) VALUES ($1, $2, $3::project_role)",
        )
        .bind(project_id)
        .bind(user_id)
        .bind(role.as_str())
        .execute(db.pool())
        .await
        .expect("member");
    }

    fn caller_for(user: &User) -> Caller {
        Caller {
            user: user.clone(),
            session_token_hash: vec![42; 32],
        }
    }

    fn dummy_caller() -> Caller {
        Caller {
            user: User {
                id: Uuid::now_v7(),
                username: "tae".to_owned(),
                first_name: "Tae".to_owned(),
                last_name: "User".to_owned(),
                email: None,
                is_admin: false,
                timezone: None,
                theme: ThemeMode::System,
                disabled: false,
                last_login_at: None,
                created_at: OffsetDateTime::now_utc(),
                has_password: false,
                must_change: false,
            },
            session_token_hash: vec![],
        }
    }

    /// Table-driven: every role x action.
    #[test]
    fn every_role_action_table() {
        #[derive(Debug)]
        enum Action {
            Read,
            Write,
            OwnerOnly,
        }
        // (role, action, whether the action is allowed)
        let cases = [
            (ProjectRole::Owner, Action::Read, true),
            (ProjectRole::Member, Action::Read, true),
            (ProjectRole::Viewer, Action::Read, true),
            (ProjectRole::Owner, Action::Write, true),
            (ProjectRole::Member, Action::Write, true),
            (ProjectRole::Viewer, Action::Write, false),
            (ProjectRole::Owner, Action::OwnerOnly, true),
            (ProjectRole::Member, Action::OwnerOnly, false),
            (ProjectRole::Viewer, Action::OwnerOnly, false),
        ];
        for (role, action, ok) in cases {
            let member = ProjectMember {
                caller: dummy_caller(),
                role,
                project_id: Uuid::now_v7(),
            };
            let result = match action {
                Action::Read => Ok(()), // reading is never refused by role alone
                Action::Write => member.require_write(),
                Action::OwnerOnly => member.require_owner(),
            };
            assert_eq!(result.is_ok(), ok, "{role:?} {action:?}");
            assert_eq!(
                member.role.may_write(),
                matches!(role, ProjectRole::Owner | ProjectRole::Member),
                "{role:?} may_write"
            );
        }
    }

    #[test]
    fn role_order_and_display() {
        assert!(ProjectRole::Owner.may_write());
        assert!(ProjectRole::Member.may_write());
        assert!(!ProjectRole::Viewer.may_write());
        assert!(ProjectRole::Owner > ProjectRole::Member);
        assert!(ProjectRole::Member > ProjectRole::Viewer);
        assert_eq!("viewer", ProjectRole::Viewer.as_str());
        assert_eq!("member", ProjectRole::Member.as_str());
        assert_eq!("owner", ProjectRole::Owner.as_str());
        assert_eq!("viewer", ProjectRole::Viewer.to_string());
        assert_eq!("owner", ProjectRole::Owner.to_string());
    }

    #[test]
    fn role_parses_from_the_database_enum() {
        assert_eq!(
            "viewer".parse::<ProjectRole>().unwrap(),
            ProjectRole::Viewer
        );
        assert_eq!(
            "member".parse::<ProjectRole>().unwrap(),
            ProjectRole::Member
        );
        assert_eq!("owner".parse::<ProjectRole>().unwrap(), ProjectRole::Owner);
        assert!("nobody".parse::<ProjectRole>().is_err());
    }

    #[tokio::test]
    async fn admin_reaches_every_project_as_owner() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let admin = make_user(&db, "admin", true).await;
        let project = make_project(&db, "demo").await;
        let caller = caller_for(&admin);
        let member = project_member(db.pool(), &caller, project)
            .await
            .expect("admin reaches project");
        assert_eq!(member.role, ProjectRole::Owner);
        assert!(member.require_write().is_ok());
        assert!(member.require_owner().is_ok());
    }

    #[tokio::test]
    async fn member_and_viewer_see_their_project() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let owner = make_user(&db, "owner", false).await;
        let viewer = make_user(&db, "viewer", false).await;
        let project = make_project(&db, "demo").await;
        make_member(&db, project, owner.id, ProjectRole::Owner).await;
        make_member(&db, project, viewer.id, ProjectRole::Viewer).await;

        let m = project_member(db.pool(), &caller_for(&owner), project)
            .await
            .expect("owner");
        assert_eq!(m.role, ProjectRole::Owner);
        assert!(m.require_write().is_ok());
        assert!(m.require_owner().is_ok());

        let v = project_member(db.pool(), &caller_for(&viewer), project)
            .await
            .expect("viewer");
        assert_eq!(v.role, ProjectRole::Viewer);
        assert!(!v.require_write().is_ok());
        assert!(!v.require_owner().is_ok());
        assert_eq!(
            v.require_write().unwrap_err().to_string(),
            "only an administrator can do this"
        );
    }

    #[tokio::test]
    async fn non_member_receives_404_and_project_stays_hidden() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let nobody = make_user(&db, "nobody", false).await;
        let project = make_project(&db, "demo").await;
        let error = project_member(db.pool(), &caller_for(&nobody), project)
            .await
            .expect_err("non member");
        assert!(matches!(error, Error::NotFound));
        assert_eq!(error.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn membership_is_per_project() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let user = make_user(&db, "tae", false).await;
        let mine = make_project(&db, "mine").await;
        let other = make_project(&db, "other").await;
        make_member(&db, mine, user.id, ProjectRole::Member).await;

        assert!(
            project_member(db.pool(), &caller_for(&user), mine)
                .await
                .is_ok()
        );
        assert!(
            project_member(db.pool(), &caller_for(&user), other)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn creation_modes() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        // Missing row: open by default.
        assert!(
            projects_creation_open(db.pool())
                .await
                .expect("read setting")
        );

        sqlx::query("INSERT INTO settings (key, value) VALUES ($1, $2)")
            .bind(PROJECTS_CREATION_KEY)
            .bind(serde_json::json!({ "mode": "admins_only" }))
            .execute(db.pool())
            .await
            .expect("setting");
        assert!(
            !projects_creation_open(db.pool())
                .await
                .expect("read setting")
        );

        sqlx::query("UPDATE settings SET value = $1 WHERE key = $2")
            .bind(serde_json::json!({ "mode": "any" }))
            .bind(PROJECTS_CREATION_KEY)
            .execute(db.pool())
            .await
            .expect("setting");
        assert!(
            projects_creation_open(db.pool())
                .await
                .expect("read setting")
        );

        // Anything else: open again.
        sqlx::query("UPDATE settings SET value = $1 WHERE key = $2")
            .bind(serde_json::json!({ "mode": "everyone" }))
            .bind(PROJECTS_CREATION_KEY)
            .execute(db.pool())
            .await
            .expect("setting");
        assert!(
            projects_creation_open(db.pool())
                .await
                .expect("read setting")
        );
    }

    async fn ok_handler() -> Response {
        Body::empty().into_response()
    }

    fn guarded_app(state: AppState) -> Router<()> {
        Router::new()
            .route("/project", axum::routing::any(ok_handler))
            .layer(from_fn_with_state(state, guard_project_creation))
    }

    async fn guarded_request(
        state: &AppState,
        method: Method,
        caller: Option<Caller>,
    ) -> StatusCode {
        let app = guarded_app(state.clone());
        let req = request(method, caller);
        app.oneshot(req).await.expect("response").status()
    }

    fn request(method: Method, caller: Option<Caller>) -> Request<Body> {
        let mut req = Request::builder()
            .uri("/project")
            .method(method)
            .body(Body::empty())
            .expect("request");
        if let Some(caller) = caller {
            req.extensions_mut().insert(caller);
        }
        req
    }

    #[tokio::test]
    async fn guard_lets_reads_and_open_writes_through() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let user = make_user(&db, "tae", false).await;
        let caller = caller_for(&user);
        let state = AppState::new(db);

        // GET passes through regardless of the setting.
        let status = guarded_request(&state, Method::GET, None).await;
        assert_eq!(status, StatusCode::OK);

        // Creation is open: POST from a signed-in caller passes through.
        let status = guarded_request(&state, Method::POST, Some(caller.clone())).await;
        assert_eq!(status, StatusCode::OK);

        // Even an unauthenticated caller is not the guard's concern: pass
        // through, the route's `Caller` extractor answers 401.
        let status = guarded_request(&state, Method::POST, None).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn guard_restricted_creation_blocks_non_admins() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let user = make_user(&db, "tae", false).await;
        let admin = make_user(&db, "admin", true).await;
        sqlx::query("INSERT INTO settings (key, value) VALUES ($1, $2)")
            .bind(PROJECTS_CREATION_KEY)
            .bind(serde_json::json!({ "mode": "admins_only" }))
            .execute(db.pool())
            .await
            .expect("setting");
        let state = AppState::new(db);

        // GET still passes through.
        let status = guarded_request(&state, Method::GET, None).await;
        assert_eq!(status, StatusCode::OK);

        // A non-admin mutating caller gets 403.
        let status = guarded_request(&state, Method::POST, Some(caller_for(&user))).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // An admin mutating caller passes through.
        let status = guarded_request(&state, Method::POST, Some(caller_for(&admin))).await;
        assert_eq!(status, StatusCode::OK);

        // Every mutating method is guarded.
        for method in [Method::PUT, Method::PATCH, Method::DELETE] {
            let status = guarded_request(&state, method.clone(), Some(caller_for(&user))).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method}");
        }
    }
}
