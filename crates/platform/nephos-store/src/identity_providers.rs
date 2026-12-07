//! OpenID Connect providers and the user identities they link (AUTH-02, AUTH-03,
//! AUTH-07, NFR-02).
//!
//! Providers live in `identity_providers`. The client secret is never stored
//! here: `client_secret_id` references a row of the encrypted [`secrets`]
//! table, so the secret is held by the [`SecretStore`](crate::secrets::SecretStore)
//! and the API layer only ever passes an id.
//!
//! A user identity lives in `user_identities`, keyed by `(provider_id,
//! subject)` — an issuer plus an OIDC `sub` — and never by e-mail (AUTH-07).

use crate::secrets::{self, SecretId};
use sqlx::AssertSqlSafe;
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

/// A configured OpenID Connect provider.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct Provider {
    /// Permanent id (UUIDv7, AD-09).
    pub id: Uuid,
    /// Unique, human-facing name.
    pub name: String,
    /// The OpenID Connect issuer URL (the discovery document's host).
    pub issuer_url: String,
    /// The OAuth 2.0 client id.
    pub client_id: String,
    /// Id of the `secrets` row holding the client secret (NFR-02).
    pub client_secret_id: Uuid,
    /// Scopes to request, e.g. `openid profile email`.
    pub scopes: String,
    /// Optional claim read for the user's groups (ACC-03).
    pub groups_claim: Option<String>,
    /// Whether `sign-in` may create a user on first login (AUTH-03).
    pub auto_create_users: bool,
    /// Whether sign-ins through this provider are allowed (AUTH-04).
    pub enabled: bool,
    /// When the provider was created, in UTC.
    pub created_at: OffsetDateTime,
}

/// The fields an administrator sets when creating or editing a provider.
#[derive(Clone, Debug)]
pub struct NewProvider {
    /// Unique, human-facing name.
    pub name: String,
    /// The OpenID Connect issuer URL (the discovery document's host).
    pub issuer_url: String,
    /// The OAuth 2.0 client id.
    pub client_id: String,
    /// Id of the `secrets` row holding the client secret (NFR-02).
    pub client_secret_id: SecretId,
    /// Scopes to request, e.g. `openid profile email`.
    pub scopes: String,
    /// Optional claim read for the user's groups (ACC-03).
    pub groups_claim: Option<String>,
    /// Whether `sign-in` may create a user on first login (AUTH-03).
    pub auto_create_users: bool,
    /// Whether sign-ins through this provider are allowed (AUTH-04).
    pub enabled: bool,
}

/// A linked login: one user, one provider, one OIDC `sub`.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct UserIdentity {
    /// Permanent id (UUIDv7, AD-09).
    pub id: Uuid,
    /// Who the identity belongs to.
    pub user_id: Uuid,
    /// The provider the login came through.
    pub provider_id: Uuid,
    /// The OIDC `sub` for this provider.
    pub subject: String,
    /// When the link was created, in UTC.
    pub linked_at: OffsetDateTime,
    /// Last successful sign-in through this provider, in UTC.
    pub last_login_at: Option<OffsetDateTime>,
}

/// Why an identity-provider operation did not happen.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The database refused the query.
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
    /// No provider has this id.
    #[error("no provider has id {0}")]
    NotFound(Uuid),
    /// A provider with this name already exists.
    #[error("the provider {0:?} already exists")]
    NameTaken(String),
    /// A provider with this issuer URL already exists.
    #[error("a provider for issuer {0:?} already exists")]
    IssuerTaken(String),
    /// The secrets store rejected the reference.
    #[error("secrets: {0}")]
    Secrets(#[from] secrets::Error),
    /// The provider is still linked to user identities and cannot be deleted.
    #[error("the provider {0:?} is still in use by linked accounts")]
    ProviderInUse(String),
    /// The identity link already exists (same user/provider or same provider/subject).
    #[error("the identity link already exists")]
    IdentityExists,
}

/// `Result` with the identity-provider error attached.
pub type Result<T> = std::result::Result<T, Error>;

/// The columns every SELECT query in this module selects, under the `p` alias.
fn provider_fields() -> String {
    "p.id, p.name, p.issuer_url, p.client_id, p.client_secret_id, \
     p.scopes, p.groups_claim, p.auto_create_users, p.enabled, p.created_at"
        .to_owned()
}

/// The columns returned by INSERT/UPDATE ... RETURNING: bare names, no `p`
/// alias (there is no `AS p` on those statements).
fn provider_return_fields() -> String {
    "id, name, issuer_url, client_id, client_secret_id, \
     scopes, groups_claim, auto_create_users, enabled, created_at"
        .to_owned()
}

/// The columns every identity query selects, under the `i` alias.
fn identity_fields() -> String {
    "i.id, i.user_id, i.provider_id, i.subject, i.linked_at, i.last_login_at".to_owned()
}

/// The columns returned by INSERT ... RETURNING: bare names, no `i` alias
/// (there is no `AS i` on the INSERT statement).
fn identity_return_fields() -> String {
    "id, user_id, provider_id, subject, linked_at, last_login_at".to_owned()
}

/// One provider by id, or `None`.
///
/// The SQL is static (only column names) — audited as safe.
pub async fn get_provider(pool: &PgPool, id: Uuid) -> Result<Option<Provider>> {
    let sql = AssertSqlSafe(format!(
        "select {} from identity_providers p where p.id = $1",
        provider_fields()
    ));
    let provider = sqlx::query_as::<_, Provider>(sql)
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(provider)
}

/// One provider by id; a missing row is [`Error::NotFound`].
pub async fn get_provider_or_not_found(pool: &PgPool, id: Uuid) -> Result<Provider> {
    match get_provider(pool, id).await? {
        Some(provider) => Ok(provider),
        None => Err(Error::NotFound(id)),
    }
}

/// One provider by exact name, or `None`.
pub async fn get_provider_by_name(pool: &PgPool, name: &str) -> Result<Option<Provider>> {
    let sql = AssertSqlSafe(format!(
        "select {} from identity_providers p where p.name = $1",
        provider_fields()
    ));
    let provider = sqlx::query_as::<_, Provider>(sql)
        .bind(name)
        .fetch_optional(pool)
        .await?;
    Ok(provider)
}

/// Every provider, ordered by name.
pub async fn list_providers(pool: &PgPool) -> Result<Vec<Provider>> {
    let sql = AssertSqlSafe(format!(
        "select {} from identity_providers p order by p.name",
        provider_fields()
    ));
    let providers = sqlx::query_as::<_, Provider>(sql).fetch_all(pool).await?;
    Ok(providers)
}

/// Creates a provider. `client_secret_id` must already name a row of the
/// `secrets` table.
pub async fn create_provider(pool: &PgPool, new: &NewProvider) -> Result<Provider> {
    let sql = AssertSqlSafe(format!(
        "insert into identity_providers \
         (name, issuer_url, client_id, client_secret_id, scopes, groups_claim, \
          auto_create_users, enabled) \
         values ($1, $2, $3, $4, $5, $6, $7, $8) \
         returning {}",
        provider_return_fields()
    ));
    let provider = sqlx::query_as::<_, Provider>(sql)
        .bind(&new.name)
        .bind(&new.issuer_url)
        .bind(&new.client_id)
        .bind(new.client_secret_id.as_uuid())
        .bind(&new.scopes)
        .bind(&new.groups_claim)
        .bind(new.auto_create_users)
        .bind(new.enabled)
        .fetch_one(pool)
        .await
        .map_err(|error| match error {
            sqlx::Error::Database(error)
                if error.constraint() == Some("identity_providers_name_key") =>
            {
                Error::NameTaken(new.name.clone())
            }
            sqlx::Error::Database(error)
                if error.constraint() == Some("identity_providers_issuer_url_key") =>
            {
                Error::IssuerTaken(new.issuer_url.clone())
            }
            error => Error::Sql(error),
        })?;
    Ok(provider)
}

/// Replaces a provider's editable fields.
#[derive(Clone, Debug)]
pub struct ProviderChange {
    /// New name.
    pub name: String,
    /// New issuer URL.
    pub issuer_url: String,
    /// New client id.
    pub client_id: String,
    /// New secret row id.
    pub client_secret_id: SecretId,
    /// New scopes.
    pub scopes: String,
    /// New groups claim.
    pub groups_claim: Option<String>,
    /// New auto-create-users flag.
    pub auto_create_users: bool,
    /// New enabled flag.
    pub enabled: bool,
}

/// `PATCH /api/auth/providers/{id}` — updates every editable field.
pub async fn update_provider(pool: &PgPool, id: Uuid, change: &ProviderChange) -> Result<Provider> {
    let sql = AssertSqlSafe(format!(
        "update identity_providers \
         set name = $2, issuer_url = $3, client_id = $4, client_secret_id = $5, \
             scopes = $6, groups_claim = $7, auto_create_users = $8, enabled = $9 \
         where id = $1 \
         returning {}",
        provider_return_fields()
    ));
    let provider = sqlx::query_as::<_, Provider>(sql)
        .bind(id)
        .bind(&change.name)
        .bind(&change.issuer_url)
        .bind(&change.client_id)
        .bind(change.client_secret_id.as_uuid())
        .bind(&change.scopes)
        .bind(&change.groups_claim)
        .bind(change.auto_create_users)
        .bind(change.enabled)
        .fetch_optional(pool)
        .await
        .map_err(|error| match error {
            sqlx::Error::Database(error)
                if error.constraint() == Some("identity_providers_name_key") =>
            {
                Error::NameTaken(change.name.clone())
            }
            sqlx::Error::Database(error)
                if error.constraint() == Some("identity_providers_issuer_url_key") =>
            {
                Error::IssuerTaken(change.issuer_url.clone())
            }
            error => Error::Sql(error),
        })?;
    match provider {
        Some(provider) => Ok(provider),
        None => Err(Error::NotFound(id)),
    }
}

/// Deletes a provider. Idempotent: an absent provider is a success.
///
/// A provider still referenced by an identity fails with [`Error::ProviderInUse`]
/// (the FK is `on delete restrict`), so an admin must remove linked logins first.
pub async fn delete_provider(pool: &PgPool, id: Uuid) -> Result<()> {
    // Look up the name so the conflict error names the provider.
    let name = get_provider(pool, id)
        .await?
        .map(|p| p.name)
        .unwrap_or_else(|| id.to_string());
    sqlx::query("delete from identity_providers where id = $1")
        .bind(id)
        .execute(pool)
        .await
        .map_err(|error| {
            let is_fk_violation = matches!(&error, sqlx::Error::Database(db_error)
                if db_error.message().contains("foreign key"));
            if is_fk_violation {
                Error::ProviderInUse(name)
            } else {
                Error::Sql(error)
            }
        })?;
    Ok(())
}

/// Finds a user identity by `(provider_id, subject)`, or `None`.
///
/// Returns the user the OIDC `sub` belongs to, so sign-in can resume a
/// linked account without ever looking at e-mail (AUTH-07).
pub async fn find_identity_by_provider_subject(
    pool: &PgPool,
    provider_id: Uuid,
    subject: &str,
) -> Result<Option<UserIdentity>> {
    let sql = AssertSqlSafe(format!(
        "select {} from user_identities i \
         where i.provider_id = $1 and i.subject = $2",
        identity_fields()
    ));
    let identity = sqlx::query_as::<_, UserIdentity>(sql)
        .bind(provider_id)
        .bind(subject)
        .fetch_optional(pool)
        .await?;
    Ok(identity)
}

/// Creates the link between `user_id` and `provider_id`/`subject` and returns
/// the new identity row.
pub async fn create_identity(
    pool: &PgPool,
    user_id: Uuid,
    provider_id: Uuid,
    subject: &str,
) -> Result<UserIdentity> {
    let sql = AssertSqlSafe(format!(
        "insert into user_identities (user_id, provider_id, subject) \
         values ($1, $2, $3) \
         returning {}",
        identity_return_fields()
    ));
    let identity = sqlx::query_as::<_, UserIdentity>(sql)
        .bind(user_id)
        .bind(provider_id)
        .bind(subject)
        .fetch_one(pool)
        .await
        .map_err(|error| match error {
            sqlx::Error::Database(db_error) if db_error.code().as_deref() == Some("23505") => {
                Error::IdentityExists
            }
            error => Error::Sql(error),
        })?;
    Ok(identity)
}

/// Records that `identity` just signed in, updating `last_login_at`.
pub async fn touch_identity(pool: &PgPool, identity_id: Uuid) -> Result<()> {
    sqlx::query("update user_identities set last_login_at = now() where id = $1")
        .bind(identity_id)
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Database, TestDatabase};

    const SECRET_PURPOSE: &str = "oidc";

    /// A fresh, migrated database; `None` (with a printed reason) when no test
    /// Postgres is reachable.
    async fn fresh() -> Option<(TestDatabase, Database)> {
        let test = match TestDatabase::new().await {
            Ok(test) => test,
            Err(e) => {
                eprintln!(
                    "nephos-store::identity_providers: no test Postgres \
                     (set NEPHOS_TEST_ADMIN_URL): {e}"
                );
                return None;
            }
        };
        let db = match Database::connect(test.url()).await {
            Ok(db) => db,
            Err(e) => {
                eprintln!(
                    "nephos-store::identity_providers: cannot connect to the \
                     test database: {e}"
                );
                return None;
            }
        };
        Some((test, db))
    }

    /// Stores a dummy client secret and returns its row id, so provider CRUD
    /// can reference it.
    async fn create_secret_id(pool: &sqlx::PgPool) -> Uuid {
        // A store with a key baked in; tests only need a row to reference.
        let json = r#"{"version": 1, "active_key_id": "k1", "keys": {"k1": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}}"#;
        let store = secrets::SecretStore::from_json(json.as_bytes()).expect("test key file");
        store
            .put(pool, SECRET_PURPOSE, b"client-secret")
            .await
            .expect("put secret")
            .as_uuid()
    }

    /// Creates a test user so identity FK constraints can be satisfied.
    async fn create_test_user(pool: &sqlx::PgPool) -> Uuid {
        use crate::users::NewUser;
        let hash = "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHRzb21lc2FsdA$9pXZ0m9K2q3r3H0hH1n2cQ3v0kZ1n3o5Q7s9u1w3y5A8";
        let short = Uuid::now_v7().simple().to_string();
        let username = format!("oidc-{}", &short[..8]);
        let user = crate::users::create(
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
        .expect("create test user");
        user.id
    }

    fn new_provider(name: &str, issuer_url: &str, client_secret_id: SecretId) -> NewProvider {
        NewProvider {
            name: name.to_owned(),
            issuer_url: issuer_url.to_owned(),
            client_id: "client-id".to_owned(),
            client_secret_id,
            scopes: "openid profile email".to_owned(),
            groups_claim: None,
            auto_create_users: false,
            enabled: true,
        }
    }

    #[tokio::test]
    async fn create_read_update_delete_a_provider() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let secret_id = create_secret_id(pool).await;

        let created = create_provider(
            pool,
            &NewProvider {
                name: "kanidm".to_owned(),
                issuer_url: "https://id.example.com".to_owned(),
                client_id: "nephos".to_owned(),
                client_secret_id: SecretId::from_uuid(secret_id),
                scopes: "openid profile email".to_owned(),
                groups_claim: Some("groups".to_owned()),
                auto_create_users: true,
                enabled: true,
            },
        )
        .await
        .expect("create");

        let by_id = get_provider(pool, created.id)
            .await
            .expect("get")
            .expect("a provider");
        assert_eq!(by_id.name, "kanidm");
        assert!(by_id.auto_create_users);
        assert!(by_id.enabled);

        let updated = update_provider(
            pool,
            created.id,
            &ProviderChange {
                name: "kanidm".to_owned(),
                issuer_url: "https://id.example.com".to_owned(),
                client_id: "nephos".to_owned(),
                client_secret_id: SecretId::from_uuid(secret_id),
                scopes: "openid profile email".to_owned(),
                groups_claim: None,
                auto_create_users: false,
                enabled: false,
            },
        )
        .await
        .expect("update");
        assert!(!updated.enabled);
        assert!(updated.groups_claim.is_none());

        // Names and issuer URLs stay unique.
        let dup = create_provider(
            pool,
            &new_provider(
                "kanidm",
                "https://elsewhere.example.com",
                SecretId::from_uuid(secret_id),
            ),
        )
        .await
        .expect_err("duplicate name");
        assert!(matches!(dup, Error::NameTaken(_)), "{dup}");
        let dup_issuer = create_provider(
            pool,
            &new_provider(
                "other",
                "https://id.example.com",
                SecretId::from_uuid(secret_id),
            ),
        )
        .await
        .expect_err("duplicate issuer");
        assert!(matches!(dup_issuer, Error::IssuerTaken(_)), "{dup_issuer}");

        delete_provider(pool, created.id).await.expect("delete");
        assert!(
            get_provider(pool, created.id).await.expect("get").is_none(),
            "gone after delete"
        );
        // Deleting an absent provider is a success (ARC-03 idempotence).
        delete_provider(pool, created.id)
            .await
            .expect("delete again");
    }

    #[tokio::test]
    async fn identities_are_keyed_by_provider_and_subject() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let secret_id = create_secret_id(pool).await;
        let provider = create_provider(
            pool,
            &NewProvider {
                name: "kanidm".to_owned(),
                issuer_url: "https://id.example.com".to_owned(),
                client_id: "nephos".to_owned(),
                client_secret_id: SecretId::from_uuid(secret_id),
                scopes: "openid profile email".to_owned(),
                groups_claim: None,
                auto_create_users: false,
                enabled: true,
            },
        )
        .await
        .expect("create");

        let user_id = create_test_user(pool).await;
        let identity = create_identity(pool, user_id, provider.id, "sub-123")
            .await
            .expect("create identity");
        assert_eq!(identity.subject, "sub-123");
        assert_eq!(identity.user_id, user_id);

        let found = find_identity_by_provider_subject(pool, provider.id, "sub-123")
            .await
            .expect("find")
            .expect("an identity");
        assert_eq!(found.user_id, user_id);
        assert!(
            find_identity_by_provider_subject(pool, provider.id, "nope")
                .await
                .expect("find")
                .is_none()
        );
        // A different provider with the same subject is a different login.
        let other_secret_id = create_secret_id(pool).await;
        let other = create_provider(
            pool,
            &new_provider(
                "other",
                "https://other.example.com",
                SecretId::from_uuid(other_secret_id),
            ),
        )
        .await
        .expect("create other");
        assert!(
            find_identity_by_provider_subject(pool, other.id, "sub-123")
                .await
                .expect("find")
                .is_none(),
            "same sub, different provider is a different identity"
        );
    }

    #[tokio::test]
    async fn delete_provider_refuses_when_identities_exist() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let secret_id = create_secret_id(pool).await;
        let provider = create_provider(
            pool,
            &NewProvider {
                name: "kanidm".to_owned(),
                issuer_url: "https://id.example.com".to_owned(),
                client_id: "nephos".to_owned(),
                client_secret_id: SecretId::from_uuid(secret_id),
                scopes: "openid profile email".to_owned(),
                groups_claim: None,
                auto_create_users: false,
                enabled: true,
            },
        )
        .await
        .expect("create provider");
        let user_id = create_test_user(pool).await;
        create_identity(pool, user_id, provider.id, "sub-123")
            .await
            .expect("create identity");

        // Deleting a provider with linked identities is a 409 conflict.
        let error = delete_provider(pool, provider.id)
            .await
            .expect_err("delete with identity");
        assert!(matches!(error, Error::ProviderInUse(_)), "{error}");

        // After removing the identity, delete succeeds.
        // (There's no remove_identity yet; delete the user's identities via raw SQL.)
        sqlx::query("delete from user_identities where id in (select id from user_identities where provider_id = $1)")
            .bind(provider.id)
            .execute(pool)
            .await
            .expect("remove identities");
        delete_provider(pool, provider.id)
            .await
            .expect("delete after removing identities");
        assert!(
            get_provider(pool, provider.id)
                .await
                .expect("get")
                .is_none(),
            "gone after delete"
        );
    }

    #[tokio::test]
    async fn create_identity_refuses_duplicate_link() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let secret_id = create_secret_id(pool).await;
        let provider = create_provider(
            pool,
            &NewProvider {
                name: "kanidm".to_owned(),
                issuer_url: "https://id.example.com".to_owned(),
                client_id: "nephos".to_owned(),
                client_secret_id: SecretId::from_uuid(secret_id),
                scopes: "openid profile email".to_owned(),
                groups_claim: None,
                auto_create_users: false,
                enabled: true,
            },
        )
        .await
        .expect("create provider");
        let user_id = create_test_user(pool).await;
        create_identity(pool, user_id, provider.id, "sub-123")
            .await
            .expect("create identity");

        // Re-linking the same user to the same provider/subject is a conflict.
        let error = create_identity(pool, user_id, provider.id, "sub-123")
            .await
            .expect_err("duplicate identity");
        assert!(matches!(error, Error::IdentityExists), "{error}");
    }
}
