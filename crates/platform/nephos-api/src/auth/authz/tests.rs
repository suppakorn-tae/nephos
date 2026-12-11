//! Tests for project role authorization and project creation policy.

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
use sqlx::PgPool;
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
        credential: crate::auth::Credential::Session {
            token_hash: vec![42; 32],
        },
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
        credential: crate::auth::Credential::Session { token_hash: vec![] },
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
            deleting: false,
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

    let missing = project_member(db.pool(), &caller, Uuid::now_v7())
        .await
        .expect("the handler resolves missing projects for admins");
    assert!(missing.require_owner().is_ok());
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

async fn guarded_request(state: &AppState, method: Method, caller: Option<Caller>) -> StatusCode {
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

/// Seeds an OIDC identity provider, links `user` to it and grants `role` on
/// `project`, without any manual `project_members` row.
async fn add_oidc_grant(pool: &PgPool, user: Uuid, project: Uuid, role: &str) {
    let provider = format!("provider-{}", Uuid::now_v7());
    sqlx::query(
        "with secret as (
             insert into secrets (purpose, key_id, nonce, ciphertext)
             values ('oidc', 'test', repeat('a', 24)::bytea, ''::bytea) returning id
         ), prov as (
             insert into identity_providers (name, issuer_url, client_id, client_secret_id, enabled)
             select $2, 'https://oidc.example.com', 'test-client', id, true from secret returning id
         ), ident as (
             insert into user_identities (user_id, provider_id, subject)
             select $1, id, 'subject-test' from prov returning id
         )
         insert into oidc_project_grants (identity_id, project_id, role)
         select id, $3, $4::project_role from ident",
    )
    .bind(user)
    .bind(&provider)
    .bind(project)
    .bind(role)
    .execute(pool)
    .await
    .expect("seed oidc grant");
}

#[tokio::test]
async fn oidc_grant_resolves_as_effective_membership() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let owner = make_user(&db, "owner", false).await;
    let mapped = make_user(&db, "mapped", false).await;
    let project = make_project(&db, "demo").await;
    make_member(&db, project, owner.id, ProjectRole::Owner).await;
    make_member(&db, project, mapped.id, ProjectRole::Viewer).await;
    add_oidc_grant(db.pool(), mapped.id, project, "owner").await;

    // Manual viewer + OIDC owner: the stronger role wins.
    let m = project_member(db.pool(), &caller_for(&mapped), project)
        .await
        .expect("mapped member");
    assert_eq!(m.role, ProjectRole::Owner);
    assert!(m.require_owner().is_ok());

    // With the manual row gone, the OIDC grant alone still resolves.
    sqlx::query("delete from project_members where project_id = $1 and user_id = $2")
        .bind(project)
        .bind(mapped.id)
        .execute(db.pool())
        .await
        .expect("delete manual row");
    let m = project_member(db.pool(), &caller_for(&mapped), project)
        .await
        .expect("oidc-only member");
    assert_eq!(m.role, ProjectRole::Owner);
    assert!(m.require_write().is_ok());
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
