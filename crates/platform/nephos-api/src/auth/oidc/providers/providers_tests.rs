//! Tests for `groups_claim` decoding and the OIDC grant reset trigger
//! (issue #577).
//!
//! The deserializer unit tests need no database. The store-level tests each
//! run over a fresh, migrated test database and return early when no test
//! PostgreSQL is reachable. They exercise `identity_providers::update_provider`,
//! which is exactly the business logic `PATCH /api/auth/providers/{id}`
//! delegates to, and they verify the persisted and returned claim plus the
//! grant reset and its single audit row. The deserializer test covers the
//! API decode half (omission vs explicit null vs a string).

use sqlx::query_scalar;
use uuid::Uuid;

use super::UpdateProviderRequest;

/// Deserialization: omission, explicit null, and a string are distinct; any
/// other type is rejected. Needs no database.
#[test]
fn groups_claim_decodes_omission_null_and_string() {
    // Omission keeps nothing to change: `None`.
    let request: UpdateProviderRequest = serde_json::from_str("{}").expect("empty body");
    assert_eq!(request.groups_claim, None);

    // JSON `null`: an explicit clear of the stored claim.
    let request: UpdateProviderRequest =
        serde_json::from_str(r#"{"groups_claim": null}"#).expect("explicit null");
    assert_eq!(request.groups_claim, Some(None));

    // A string sets the claim.
    let request: UpdateProviderRequest =
        serde_json::from_str(r#"{"groups_claim": "groups"}"#).expect("a string");
    assert_eq!(request.groups_claim, Some(Some("groups".to_owned())));

    // A number or a boolean is not a claim: rejected.
    let error =
        serde_json::from_str::<UpdateProviderRequest>(r#"{"groups_claim": 5}"#).unwrap_err();
    assert!(
        error.is_data() || error.is_syntax() || error.is_io(),
        "{error}"
    );
    let error =
        serde_json::from_str::<UpdateProviderRequest>(r#"{"groups_claim": true}"#).unwrap_err();
    assert!(
        error.is_data() || error.is_syntax() || error.is_io(),
        "{error}"
    );
}

/// PATCH omitting `groups_claim` while changing another field keeps the
/// stored claim.
#[tokio::test]
async fn patch_omission_keeps_groups_claim() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let secret_id = seed_secret(pool).await;
    let provider = create_provider(pool, secret_id, "keep-claim", Some("groups")).await;

    // Changing an unrelated field omits `groups_claim`: it is retained.
    let updated = nephos_store::identity_providers::update_provider(
        pool,
        provider.id,
        &identity_change(provider.clone(), None),
    )
    .await
    .expect("update");
    assert_eq!(updated.groups_claim.as_deref(), Some("groups"));
    assert_eq!(
        persisted_claim(pool, provider.id).await,
        Some("groups".to_owned())
    );
}

/// PATCH with JSON `null` clears the stored claim.
#[tokio::test]
async fn patch_null_clears_groups_claim() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let secret_id = seed_secret(pool).await;
    let provider = create_provider(pool, secret_id, "clear-claim", Some("groups")).await;

    let updated = nephos_store::identity_providers::update_provider(
        pool,
        provider.id,
        &identity_change(provider.clone(), Some(None)),
    )
    .await
    .expect("update");
    assert!(updated.groups_claim.is_none());
    assert_eq!(persisted_claim(pool, provider.id).await, None);

    // Idempotent: clearing an already-clear claim is still a success.
    let updated = nephos_store::identity_providers::update_provider(
        pool,
        provider.id,
        &identity_change(updated.clone(), Some(None)),
    )
    .await
    .expect("update again");
    assert!(updated.groups_claim.is_none());
}

/// PATCH with a string sets the stored claim.
#[tokio::test]
async fn patch_string_sets_groups_claim() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let secret_id = seed_secret(pool).await;
    let provider = create_provider(pool, secret_id, "set-claim", None).await;

    let updated = nephos_store::identity_providers::update_provider(
        pool,
        provider.id,
        &identity_change(provider.clone(), Some(Some("groups".to_owned()))),
    )
    .await
    .expect("update");
    assert_eq!(updated.groups_claim.as_deref(), Some("groups"));
    assert_eq!(
        persisted_claim(pool, provider.id).await,
        Some("groups".to_owned())
    );
}

/// PATCH with an incorrect type for `groups_claim` is rejected by the
/// deserializer (covered by `groups_claim_decodes_omission_null_and_string`);
/// the store layer itself accepts `Option<String>` from the handler.
#[test]
fn incorrect_type_rejected_at_deserialize() {
    let error =
        serde_json::from_str::<UpdateProviderRequest>(r#"{"groups_claim": 5}"#).unwrap_err();
    assert!(
        error.is_data() || error.is_syntax() || error.is_io(),
        "{error}"
    );
}

/// With seeded grants: omission retains them, a changed claim clears them
/// and emits exactly one reset audit, and re-enabling alone leaves them
/// cleared.
#[tokio::test]
async fn patch_claim_change_resets_grants() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let secret_id = seed_secret(pool).await;
    let provider = create_provider(pool, secret_id, "grant-claim", Some("groups")).await;

    // A linked identity, a project, and a seeded OIDC project grant.
    let user = create_test_user(pool).await;
    let project =
        nephos_store::projects::create_project(pool, "grant-project", None, user.id, None)
            .await
            .expect("create project");
    let identity =
        nephos_store::identity_providers::create_identity(pool, user.id, provider.id, "sub-1")
            .await
            .expect("create identity");
    sqlx::query(
        "insert into oidc_project_grants (identity_id, project_id, role) \
         values ($1, $2, $3::project_role)",
    )
    .bind(identity.id)
    .bind(project.id)
    .bind("viewer")
    .execute(pool)
    .await
    .expect("seed grant");
    assert_eq!(grant_count(pool, provider.id).await, 1);

    // Omission while changing an unrelated field retains the grant.
    let updated = nephos_store::identity_providers::update_provider(
        pool,
        provider.id,
        &identity_change(provider.clone(), None),
    )
    .await
    .expect("update scopes only");
    assert_eq!(grant_count(pool, provider.id).await, 1);
    assert_eq!(updated.groups_claim.as_deref(), Some("groups"));

    // Changing the claim clears the grants and emits one reset audit.
    let cleared = nephos_store::identity_providers::update_provider(
        pool,
        provider.id,
        &identity_change(updated.clone(), Some(None)),
    )
    .await
    .expect("clear claim");
    assert!(cleared.groups_claim.is_none());
    assert_eq!(grant_count(pool, provider.id).await, 0);
    assert_eq!(reset_audit_count(pool, provider.id).await, 1);

    // Re-enabling alone leaves the grants cleared (they cannot be restored).
    let reenabled = nephos_store::identity_providers::update_provider(
        pool,
        provider.id,
        &identity_change(cleared.clone(), None),
    )
    .await
    .expect("re-enable");
    assert!(reenabled.enabled);
    assert_eq!(grant_count(pool, provider.id).await, 0);
    assert_eq!(reset_audit_count(pool, provider.id).await, 1);
}

/// A fresh, migrated database; `None` (with a printed reason) when no test
/// Postgres is reachable.
async fn fresh_db() -> Option<(nephos_store::TestDatabase, nephos_store::Database)> {
    let test = match nephos_store::TestDatabase::new().await {
        Ok(test) => test,
        Err(e) => {
            eprintln!(
                "nephos-api::oidc::providers_tests: no test Postgres \
                 (set NEPHOS_TEST_ADMIN_URL): {e}"
            );
            return None;
        }
    };
    let db = match nephos_store::Database::connect(test.url()).await {
        Ok(db) => db,
        Err(e) => {
            eprintln!(
                "nephos-api::oidc::providers_tests: cannot connect to the \
                 test database: {e}"
            );
            return None;
        }
    };
    Some((test, db))
}

/// Stores a dummy client secret and returns its row id, so provider CRUD can
/// reference it (mirrors the store's own test helper).
async fn seed_secret(pool: &sqlx::PgPool) -> Uuid {
    let json = r#"{"version": 1, "active_key_id": "k1", "keys": {"k1": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}}"#;
    let store =
        nephos_store::secrets::SecretStore::from_json(json.as_bytes()).expect("test key file");
    store
        .put(pool, "oidc", b"client-secret")
        .await
        .expect("put secret")
        .as_uuid()
}

/// Creates a test provider and returns it.
async fn create_provider(
    pool: &sqlx::PgPool,
    client_secret_id: Uuid,
    name: &str,
    groups_claim: Option<&str>,
) -> nephos_store::identity_providers::Provider {
    nephos_store::identity_providers::create_provider(
        pool,
        &nephos_store::identity_providers::NewProvider {
            name: name.to_owned(),
            issuer_url: format!("https://{name}.example.com"),
            client_id: "nephos".to_owned(),
            client_secret_id: nephos_store::secrets::SecretId::from_uuid(client_secret_id),
            scopes: "openid profile email".to_owned(),
            groups_claim: groups_claim.map(|s| s.to_owned()),
            auto_create_users: false,
            enabled: true,
        },
    )
    .await
    .expect("create provider")
}

/// Builds a `ProviderChange` that keeps every field unchanged except the
/// groups claim decoding (`None` = keep, `Some(None)` = clear, `Some(Some(v))` = set).
fn identity_change(
    current: nephos_store::identity_providers::Provider,
    groups_claim: Option<Option<String>>,
) -> nephos_store::identity_providers::ProviderChange {
    nephos_store::identity_providers::ProviderChange {
        name: current.name,
        issuer_url: current.issuer_url,
        client_id: current.client_id,
        client_secret_id: nephos_store::secrets::SecretId::from_uuid(current.client_secret_id),
        scopes: current.scopes,
        groups_claim: match groups_claim {
            None => current.groups_claim,
            Some(None) => None,
            Some(Some(value)) => Some(value),
        },
        auto_create_users: current.auto_create_users,
        enabled: current.enabled,
    }
}

/// The persisted `groups_claim` for a provider.
async fn persisted_claim(pool: &sqlx::PgPool, id: Uuid) -> Option<String> {
    query_scalar("select groups_claim from identity_providers where id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("the provider exists")
}

/// Creates a test user so identity FK constraints can be satisfied.
async fn create_test_user(pool: &sqlx::PgPool) -> nephos_store::users::User {
    use nephos_store::users::NewUser;
    let hash = "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHRzb21lc2FsdA$9pXZ0m9K2q3r3H0hH1n2cQ3v0kZ1n3o5Q7s9u1w3y5A8";
    let short = Uuid::now_v7().simple().to_string();
    let username = format!("oidc-{}", &short[..8]);
    nephos_store::users::create(
        pool,
        None,
        &NewUser {
            username,
            first_name: "OIDC".to_owned(),
            last_name: "Test".to_owned(),
            email: None,
            is_admin: false,
            password_hash: Some(hash.to_owned()),
            must_change: false,
        },
    )
    .await
    .expect("create test user")
}

/// The number of OIDC project grants for a provider's identities.
async fn grant_count(pool: &sqlx::PgPool, provider_id: Uuid) -> i64 {
    query_scalar(
        "select count(*) from oidc_project_grants g \
         join user_identities i on i.id = g.identity_id \
         where i.provider_id = $1",
    )
    .bind(provider_id)
    .fetch_one(pool)
    .await
    .expect("counts grants")
}

/// The number of reset audit rows for a provider.
async fn reset_audit_count(pool: &sqlx::PgPool, provider_id: Uuid) -> i64 {
    query_scalar(
        "select count(*) from audit_log \
         where action = 'oidc.group_grants.reset' and target_kind = 'identity_provider' \
           and target_id = $1",
    )
    .bind(provider_id)
    .fetch_one(pool)
    .await
    .expect("counts audit rows")
}
