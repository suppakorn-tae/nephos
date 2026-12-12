//! Signed mock-IdP tests for OIDC group-claim reconciliation at sign-in (part 2).
//!
//! Continuation of `oidc_group_login.rs`; shared mock-IdP and API harness live
//! in `shared.rs`. Split only to respect the 800-line test-file limit.

mod shared;
use shared::*;

use axum::http::StatusCode;
use uuid::Uuid;

#[tokio::test]
async fn rejects_bad_signature_issuer_audience_expiry_nonce() {
    let Some(mock) = MockIdp::start().await else {
        return;
    };
    let Some(api) = Api::start(mock.issuer.clone()).await else {
        return;
    };

    api.create_provider(true, true).await;

    for (subject, mode) in [
        ("sub-sig", Mode::BadSignature),
        ("sub-iss", Mode::BadIssuer),
        ("sub-aud", Mode::BadAudience),
        ("sub-exp", Mode::Expired),
        ("sub-nonce", Mode::BadNonce),
    ] {
        let response = oidc_sign_in(&api, &mock, subject, &[], mode).await;
        assert!(
            response.status != StatusCode::SEE_OTHER && response.status != StatusCode::OK,
            "{mode:?} for {subject} should be rejected, got {}: {}",
            response.status,
            response.text
        );
        assert!(
            Api::session_token(&response).is_none(),
            "{mode:?} must issue no cookie"
        );
    }

    // No session or grant writes from any rejected attempt.
    let grants: i64 = sqlx::query_scalar("select count(*) from oidc_project_grants")
        .fetch_one(&api.pool)
        .await
        .expect("count");
    assert_eq!(grants, 0, "no grants from rejected attempts");
    let sessions: i64 = sqlx::query_scalar("select count(*) from sessions")
        .fetch_one(&api.pool)
        .await
        .expect("count");
    assert_eq!(sessions, 0, "no sessions from rejected attempts");
}

#[tokio::test]
async fn provider_config_changed_in_flight_is_rejected() {
    let Some(mock) = MockIdp::start().await else {
        return;
    };
    let Some(api) = Api::start(mock.issuer.clone()).await else {
        return;
    };

    let provider_id = api.create_provider(true, true).await;
    let creator = seed_user(&api.pool).await;
    let project: Uuid = sqlx::query_scalar(
        "insert into projects (name, created_by) values ('gamma', $1) returning id",
    )
    .bind(creator)
    .fetch_one(&api.pool)
    .await
    .expect("project");
    sqlx::query("insert into oidc_group_mappings (provider_id, group_name, project_id, role) values ($1,'Admins',$2,'owner'::project_role)")
        .bind(provider_id).bind(project).execute(&api.pool).await.expect("mapping");

    let response = oidc_sign_in(&api, &mock, "sub-config", &["Admins"], Mode::Ok).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER, "{}", response.text);
    let cookie = Api::session_token(&response).expect("cookie");
    assert_eq!(
        api.get_project(project, Some(&cookie)).await.status,
        StatusCode::OK
    );

    // Change the provider's client_id in flight. Discovery still succeeds
    // (same issuer), but the ID token's audience no longer matches, so
    // verification fails and no grant or session is written. (The grant
    // reset trigger also fires on client_id change, removing prior grants.)
    sqlx::query("update identity_providers set client_id = 'wrong-client' where id = $1")
        .bind(provider_id)
        .execute(&api.pool)
        .await
        .expect("change client_id");

    let response = oidc_sign_in(&api, &mock, "sub-config", &["Admins"], Mode::Ok).await;
    assert!(
        response.status != StatusCode::SEE_OTHER && response.status != StatusCode::OK,
        "changed client_id must reject sign-in, got {}: {}",
        response.status,
        response.text
    );
    assert!(Api::session_token(&response).is_none(), "no cookie");

    // No new grant or session was written by the rejected sign-in (only the
    // first sign-in's session remains).
    let sessions: i64 = sqlx::query_scalar("select count(*) from sessions")
        .fetch_one(&api.pool)
        .await
        .expect("count");
    assert_eq!(sessions, 1, "only the first sign-in's session remains");
}

#[tokio::test]
async fn disabled_user_is_rejected_without_session() {
    let Some(mock) = MockIdp::start().await else {
        return;
    };
    let Some(api) = Api::start(mock.issuer.clone()).await else {
        return;
    };

    let provider_id = api.create_provider(true, true).await;
    let creator = seed_user(&api.pool).await;
    let project: Uuid = sqlx::query_scalar(
        "insert into projects (name, created_by) values ('delta', $1) returning id",
    )
    .bind(creator)
    .fetch_one(&api.pool)
    .await
    .expect("project");
    sqlx::query("insert into oidc_group_mappings (provider_id, group_name, project_id, role) values ($1,'Admins',$2,'owner'::project_role)")
        .bind(provider_id).bind(project).execute(&api.pool).await.expect("mapping");

    let response = oidc_sign_in(&api, &mock, "sub-disabled", &["Admins"], Mode::Ok).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER, "{}", response.text);
    let cookie = Api::session_token(&response).expect("cookie");
    let user_id: Uuid =
        sqlx::query_scalar("select user_id from user_identities where subject = 'sub-disabled'")
            .fetch_one(&api.pool)
            .await
            .expect("identity");
    api.set_disabled(user_id, true).await;

    let response = oidc_sign_in(&api, &mock, "sub-disabled", &["Admins"], Mode::Ok).await;
    assert_eq!(response.status, StatusCode::FORBIDDEN, "{}", response.text);
    assert!(
        Api::session_token(&response).is_none(),
        "no cookie for disabled user"
    );
    // Old session no longer lets them in: the disabled user's sessions are
    // deleted, so the session cookie resolves to nothing and the request is
    // unauthenticated (401).
    assert_eq!(
        api.get_project(project, Some(&cookie)).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn empty_claims_remove_only_this_identitys_grants() {
    let Some(mock) = MockIdp::start().await else {
        return;
    };
    let Some(api) = Api::start(mock.issuer.clone()).await else {
        return;
    };

    let provider_id = api.create_provider(true, true).await;
    let creator = seed_user(&api.pool).await;
    let project: Uuid = sqlx::query_scalar(
        "insert into projects (name, created_by) values ('eps', $1) returning id",
    )
    .bind(creator)
    .fetch_one(&api.pool)
    .await
    .expect("project");
    sqlx::query("insert into oidc_group_mappings (provider_id, group_name, project_id, role) values ($1,'Admins',$2,'owner'::project_role)")
        .bind(provider_id).bind(project).execute(&api.pool).await.expect("mapping");

    oidc_sign_in(&api, &mock, "sub-empty", &["Admins"], Mode::Ok).await;
    let identity_id: Uuid =
        sqlx::query_scalar("select id from user_identities where subject = 'sub-empty'")
            .fetch_one(&api.pool)
            .await
            .expect("identity");
    let before: i64 =
        sqlx::query_scalar("select count(*) from oidc_project_grants where identity_id = $1")
            .bind(identity_id)
            .fetch_one(&api.pool)
            .await
            .expect("count");
    assert_eq!(before, 1, "grant exists before");

    // Re-login with empty claims -> grant removed for this identity only.
    oidc_sign_in(&api, &mock, "sub-empty", &[], Mode::Ok).await;
    let after: i64 =
        sqlx::query_scalar("select count(*) from oidc_project_grants where identity_id = $1")
            .bind(identity_id)
            .fetch_one(&api.pool)
            .await
            .expect("count");
    assert_eq!(after, 0, "this identity's grants removed");
}

#[tokio::test]
async fn group_claims_are_case_sensitive_and_deduplicated() {
    let Some(mock) = MockIdp::start().await else {
        return;
    };
    let Some(api) = Api::start(mock.issuer.clone()).await else {
        return;
    };

    let provider_id = api.create_provider(true, true).await;
    let creator = seed_user(&api.pool).await;
    let project: Uuid = sqlx::query_scalar(
        "insert into projects (name, created_by) values ('zeta', $1) returning id",
    )
    .bind(creator)
    .fetch_one(&api.pool)
    .await
    .expect("project");
    sqlx::query("insert into oidc_group_mappings (provider_id, group_name, project_id, role) values ($1,'Admins',$2,'owner'::project_role),($1,'admins',$2,'viewer'::project_role)")
        .bind(provider_id).bind(project).execute(&api.pool).await.expect("mapping");

    // Exact-case match only: "Admins" grants owner, "admins" is a different group.
    let response = oidc_sign_in(&api, &mock, "sub-case", &["Admins", "Admins"], Mode::Ok).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER, "{}", response.text);
    let grants: Vec<(Uuid, String)> = sqlx::query_as("select project_id, role::text from oidc_project_grants where identity_id = (select id from user_identities where subject = 'sub-case') order by project_id")
        .fetch_all(&api.pool).await.expect("grants");
    assert_eq!(grants, vec![(project, "owner".to_owned())]);
}

#[tokio::test]
async fn cookie_and_pat_lose_access_after_revocation() {
    let Some(mock) = MockIdp::start().await else {
        return;
    };
    let Some(api) = Api::start(mock.issuer.clone()).await else {
        return;
    };

    let provider_id = api.create_provider(true, true).await;
    let creator = seed_user(&api.pool).await;
    let project: Uuid = sqlx::query_scalar(
        "insert into projects (name, created_by) values ('pat', $1) returning id",
    )
    .bind(creator)
    .fetch_one(&api.pool)
    .await
    .expect("project");
    sqlx::query("insert into oidc_group_mappings (provider_id, group_name, project_id, role) values ($1,'Admins',$2,'owner'::project_role)")
        .bind(provider_id).bind(project).execute(&api.pool).await.expect("mapping");

    let response = oidc_sign_in(&api, &mock, "sub-pat", &["Admins"], Mode::Ok).await;
    let cookie = Api::session_token(&response).expect("cookie");
    assert_eq!(
        api.get_project(project, Some(&cookie)).await.status,
        StatusCode::OK
    );
    let token = api.create_api_token(&cookie).await;
    assert_eq!(
        api.get_project_bearer(project, &token).await.status,
        StatusCode::OK
    );

    // Revoke by re-signing in with empty claims.
    oidc_sign_in(&api, &mock, "sub-pat", &[], Mode::Ok).await;

    // Project existence is hidden from non-members per ACC-01 (404), and the
    // bearer token is not a member so it is also 404.
    assert_eq!(
        api.get_project(project, Some(&cookie)).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        api.get_project_bearer(project, &token).await.status,
        StatusCode::NOT_FOUND
    );
}
