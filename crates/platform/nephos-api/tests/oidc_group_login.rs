//! Signed mock-IdP tests for OIDC group-claim reconciliation at sign-in.
//!
//! Tests drive `GET /api/auth/oidc/callback` and the normal project API entry
//! points. Shared mock-IdP and API harness live in `shared.rs`.

mod shared;
use shared::*;

use axum::http::StatusCode;
use nephos_store::users::NewUser;
use uuid::Uuid;

#[tokio::test]
async fn linked_login_applies_groups_and_lets_user_into_project() {
    let Some(mock) = MockIdp::start().await else {
        return;
    };
    let Some(api) = Api::start(mock.issuer.clone()).await else {
        return;
    };

    let provider_id = api.create_provider(true, true).await;
    let creator = seed_user(&api.pool).await;
    let project: Uuid = sqlx::query_scalar(
        "insert into projects (name, created_by) values ('alpha', $1) returning id",
    )
    .bind(creator)
    .fetch_one(&api.pool)
    .await
    .expect("project");
    sqlx::query("insert into oidc_group_mappings (provider_id, group_name, project_id, role) values ($1,'Admins',$2,'owner'::project_role)")
        .bind(provider_id).bind(project).execute(&api.pool).await.expect("mapping");

    let response = oidc_sign_in(&api, &mock, "sub-user", &["Admins"], Mode::Ok).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER, "{}", response.text);
    let cookie = Api::session_token(&response).expect("cookie");
    assert_eq!(
        api.get_project(project, Some(&cookie)).await.status,
        StatusCode::OK
    );

    let identity_id: Uuid =
        sqlx::query_scalar("select id from user_identities where subject = 'sub-user'")
            .fetch_one(&api.pool)
            .await
            .expect("identity");
    let grants: Vec<(Uuid, String)> = sqlx::query_as("select project_id, role::text from oidc_project_grants where identity_id = $1 order by project_id")
        .bind(identity_id).fetch_all(&api.pool).await.expect("grants");
    assert_eq!(grants, vec![(project, "owner".to_owned())]);
}

#[tokio::test]
async fn first_login_creates_user_and_applies_groups() {
    let Some(mock) = MockIdp::start().await else {
        return;
    };
    let Some(api) = Api::start(mock.issuer.clone()).await else {
        return;
    };

    let provider_id = api.create_provider(true, true).await;
    let creator = seed_user(&api.pool).await;
    let project: Uuid = sqlx::query_scalar(
        "insert into projects (name, created_by) values ('beta', $1) returning id",
    )
    .bind(creator)
    .fetch_one(&api.pool)
    .await
    .expect("project");
    sqlx::query("insert into oidc_group_mappings (provider_id, group_name, project_id, role) values ($1,'Devs',$2,'member'::project_role)")
        .bind(provider_id).bind(project).execute(&api.pool).await.expect("mapping");

    let response = oidc_sign_in(&api, &mock, "sub-new", &["Devs"], Mode::Ok).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER, "{}", response.text);
    let cookie = Api::session_token(&response).expect("cookie");

    let user_id: Uuid =
        sqlx::query_scalar("select user_id from user_identities where subject = 'sub-new'")
            .fetch_one(&api.pool)
            .await
            .expect("identity");
    let user = nephos_store::users::get(&api.pool, user_id)
        .await
        .expect("user");
    assert!(!user.has_password, "JIT user has no password");
    assert!(user.username.len() <= 32, "username within 32 bytes");

    assert_eq!(
        api.get_project(project, Some(&cookie)).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn jit_disabled_refuses_unknown_user_without_session_or_grants() {
    let Some(mock) = MockIdp::start().await else {
        return;
    };
    let Some(api) = Api::start(mock.issuer.clone()).await else {
        return;
    };

    api.create_provider(true, false).await;

    let response = oidc_sign_in(&api, &mock, "sub-unknown", &["Admins"], Mode::Ok).await;
    assert_eq!(response.status, StatusCode::FORBIDDEN, "{}", response.text);
    assert!(Api::session_token(&response).is_none(), "no cookie");

    let identity: Option<Uuid> =
        sqlx::query_scalar("select id from user_identities where subject = 'sub-unknown'")
            .fetch_optional(&api.pool)
            .await
            .expect("query");
    assert!(identity.is_none(), "no identity created");
    let grants: i64 = sqlx::query_scalar("select count(*) from oidc_project_grants")
        .fetch_one(&api.pool)
        .await
        .expect("count");
    assert_eq!(grants, 0, "no grants");
}

#[tokio::test]
async fn username_is_truncated_and_unique_within_32_bytes() {
    let Some(mock) = MockIdp::start().await else {
        return;
    };
    let Some(api) = Api::start(mock.issuer.clone()).await else {
        return;
    };

    api.create_provider(true, true).await;
    let long1 = "a".repeat(40);
    let long2 = "a".repeat(40) + "x";
    assert_eq!(
        oidc_sign_in(&api, &mock, &long1, &[], Mode::Ok)
            .await
            .status,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        oidc_sign_in(&api, &mock, &long2, &[], Mode::Ok)
            .await
            .status,
        StatusCode::SEE_OTHER
    );

    let users: Vec<String> =
        sqlx::query_scalar("select username from users where username like 'a%' order by username")
            .fetch_all(&api.pool)
            .await
            .expect("users");
    assert_eq!(users.len(), 2, "two distinct users: {users:?}");
    for name in &users {
        assert!(name.len() <= 32, "username {name} within 32 bytes");
        assert_ne!(name.as_bytes().first(), Some(&b'-'), "starts with letter");
    }
}

#[tokio::test]
async fn accounts_sharing_email_or_username_hint_are_not_linked() {
    let Some(mock) = MockIdp::start().await else {
        return;
    };
    let Some(api) = Api::start(mock.issuer.clone()).await else {
        return;
    };

    api.create_provider(true, true).await;
    let local = nephos_store::users::create(
        &api.pool,
        None,
        &NewUser {
            username: "bob".to_owned(),
            first_name: "B".to_owned(),
            last_name: "L".to_owned(),
            email: Some("bob@example.com".to_owned()),
            is_admin: false,
            password_hash: None,
            must_change: false,
        },
    )
    .await
    .expect("local user")
    .id;

    let response = oidc_sign_in(&api, &mock, "sub-bob", &[], Mode::Ok).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER, "{}", response.text);
    let identity_user: Uuid =
        sqlx::query_scalar("select user_id from user_identities where subject = 'sub-bob'")
            .fetch_one(&api.pool)
            .await
            .expect("identity");
    assert_ne!(identity_user, local, "not linked by email");
}
