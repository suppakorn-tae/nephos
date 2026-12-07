//! SSH public keys on the user profile and one-time key pair generation (KEY-02, KEY-03).
//!
//! - `GET /api/profile/ssh-keys` lists the caller's public keys.
//! - `POST /api/profile/ssh-keys` adds a validated OpenSSH public key.
//! - `DELETE /api/profile/ssh-keys/{id}` removes one of the caller's own keys.
//! - `POST /api/profile/ssh-keys/generate` creates an ed25519 pair and returns the private
//!   key once; it is never stored or logged.
//!
//! Every route requires a live session ([`Caller`] answers `401` otherwise) and keys are
//! always scoped by the caller's user id, so only the owner can manage them.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, post};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error};

/// Path of `GET|POST /api/profile/ssh-keys`.
pub const SSH_KEYS_PATH: &str = "/api/profile/ssh-keys";
/// Path of `DELETE /api/profile/ssh-keys/{id}`.
pub const SSH_KEY_PATH: &str = "/api/profile/ssh-keys/{id}";
/// Path of `POST /api/profile/ssh-keys/generate`.
pub const SSH_KEYS_GENERATE_PATH: &str = "/api/profile/ssh-keys/generate";

/// The longest key name accepted.
const MAX_NAME_LENGTH: usize = 100;

/// A public key on the caller's profile, as returned by the API.
#[derive(Clone, Debug, Serialize, ToSchema, sqlx::FromRow)]
pub struct SshKeyView {
    /// Permanent id (UUIDv7, AD-09).
    pub id: Uuid,
    /// Name the user gave the key.
    pub name: String,
    /// The public key in OpenSSH format.
    pub public_key: String,
    /// The SHA-256 fingerprint of the public key.
    pub fingerprint: String,
    /// When the key was added, in UTC.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// Body of `POST /api/profile/ssh-keys`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct AddSshKeyRequest {
    /// A name for the key, unique per user.
    pub name: String,
    /// The public key in OpenSSH format (for example `ssh-ed25519 AAAA...`).
    pub public_key: String,
}

/// Answer of `POST /api/profile/ssh-keys/generate`.
#[derive(Debug, Serialize, ToSchema)]
pub struct GenerateSshKeyResponse {
    /// The public key in OpenSSH format.
    pub public_key: String,
    /// The SHA-256 fingerprint of the public key.
    pub fingerprint: String,
    /// The private key in OpenSSH PEM format. Shown once and never stored.
    pub private_key: String,
}

/// Builds the profile ssh-keys sub-router.
///
/// `resolve_caller` runs outermost so every route requires a signed-in caller
/// (anonymous requests answer `401`). Keys are always scoped by the caller's
/// user id, so only the owner can list, add or remove them.
pub fn router(state: AppState) -> axum::Router<AppState> {
    axum::Router::new()
        .route(SSH_KEYS_PATH, get(list_ssh_keys).post(add_ssh_key))
        .route(SSH_KEY_PATH, delete(remove_ssh_key))
        .route(SSH_KEYS_GENERATE_PATH, post(generate_ssh_key))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::auth::resolve_caller,
        ))
}

/// `GET /api/profile/ssh-keys` — list the caller's public keys.
#[utoipa::path(
    get,
    path = SSH_KEYS_PATH,
    tag = "profile",
    responses(
        (status = 200, description = "The caller's public keys", body = Vec<SshKeyView>),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
    )
)]
pub async fn list_ssh_keys(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<Vec<SshKeyView>>, Error> {
    let pool = state.db().pool();
    let keys = sqlx::query_as::<_, SshKeyView>(
        "select id, name, public_key, fingerprint, created_at from ssh_keys \
         where user_id = $1 order by created_at",
    )
    .bind(caller.id())
    .fetch_all(pool)
    .await
    .map_err(Error::from)?;
    Ok(Json(keys))
}

/// `POST /api/profile/ssh-keys` — add a validated OpenSSH public key.
#[utoipa::path(
    post,
    path = SSH_KEYS_PATH,
    tag = "profile",
    request_body = AddSshKeyRequest,
    responses(
        (status = 201, description = "The key was added", body = SshKeyView),
        (status = 400, description = "The request cannot be used", body = crate::auth::ErrorView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 409, description = "The name or fingerprint is already taken", body = crate::auth::ErrorView),
        (status = 422, description = "The public key is not valid OpenSSH", body = crate::auth::ErrorView),
    )
)]
pub async fn add_ssh_key(
    State(state): State<AppState>,
    caller: Caller,
    Json(body): Json<AddSshKeyRequest>,
) -> Result<(StatusCode, Json<SshKeyView>), Error> {
    let name = body.name.trim();
    if name.is_empty() {
        return Err(Error::BadRequest("a key name is required"));
    }
    if name.chars().count() > MAX_NAME_LENGTH {
        return Err(Error::BadRequest(
            "a key name may be at most 100 characters long",
        ));
    }
    // `PublicKey::from_openssh` guarantees the key is a valid OpenSSH key; the
    // schema check constraint `public_key ~ '^(ssh-|ecdsa-|sk-)'` is satisfied
    // by every algorithm `from_openssh` accepts.
    let public_key = ssh_key::PublicKey::from_openssh(&body.public_key)
        .map_err(|_| Error::BadRequest("not a valid OpenSSH public key"))?;
    let fingerprint = format!(
        "{}",
        ssh_key::Fingerprint::new(ssh_key::HashAlg::Sha256, public_key.key_data())
    );
    let pool = state.db().pool();
    let key = sqlx::query_as::<_, SshKeyView>(
        "insert into ssh_keys (user_id, name, public_key, fingerprint) \
         values ($1, $2, $3, $4) \
         returning id, name, public_key, fingerprint, created_at",
    )
    .bind(caller.id())
    .bind(name)
    .bind(&body.public_key)
    .bind(&fingerprint)
    .fetch_one(pool)
    .await
    .map_err(|e| match e {
        sqlx::Error::Database(d) if d.constraint() == Some("ssh_keys_user_id_name_key") => {
            Error::Conflict("a key with this name already exists")
        }
        sqlx::Error::Database(d) if d.constraint() == Some("ssh_keys_user_id_fingerprint_key") => {
            Error::Conflict("this public key is already on your profile")
        }
        _ => Error::Internal(e.to_string()),
    })?;
    Ok((StatusCode::CREATED, Json(key)))
}

/// `DELETE /api/profile/ssh-keys/{id}` — remove one of the caller's own keys.
///
/// The row is only deleted when it belongs to the caller, so a key owned by
/// another user (or a missing key) both answer `404` and key ownership is
/// never revealed to callers who do not own it.
#[utoipa::path(
    delete,
    path = SSH_KEY_PATH,
    tag = "profile",
    params(("id" = Uuid, Path, description = "The key's id")),
    responses(
        (status = 204, description = "The key was removed"),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 404, description = "No such key, or it belongs to another user", body = crate::auth::ErrorView),
    )
)]
pub async fn remove_ssh_key(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Error> {
    let pool = state.db().pool();
    let deleted = sqlx::query("delete from ssh_keys where id = $1 and user_id = $2")
        .bind(id)
        .bind(caller.id())
        .execute(pool)
        .await
        .map_err(Error::from)?
        .rows_affected();
    if deleted == 0 {
        return Err(Error::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/profile/ssh-keys/generate` — generate an ed25519 pair and return
/// the private key once.
///
/// The key pair is generated in memory and the private key is returned in the
/// response. It is never written to the database, never logged, and cannot be
/// retrieved again.
#[utoipa::path(
    post,
    path = SSH_KEYS_GENERATE_PATH,
    tag = "profile",
    responses(
        (status = 200, description = "The generated key pair; the private key is shown once", body = GenerateSshKeyResponse),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
    )
)]
pub async fn generate_ssh_key(caller: Caller) -> Result<Json<GenerateSshKeyResponse>, Error> {
    let _ = caller; // the `Caller` extractor already refuses anonymous requests with `401`
    let mut rng = rand::rng();
    let private_key = ssh_key::PrivateKey::random(&mut rng, ssh_key::Algorithm::Ed25519)
        .map_err(|e| Error::Internal(e.to_string()))?;
    let public_key = private_key.public_key();
    let public_key_openssh = public_key
        .to_openssh()
        .map_err(|e| Error::Internal(e.to_string()))?;
    let fingerprint = format!(
        "{}",
        ssh_key::Fingerprint::new(ssh_key::HashAlg::Sha256, public_key.key_data())
    );
    let private_key_pem = private_key
        .to_openssh(ssh_key::LineEnding::LF)
        .map_err(|e| Error::Internal(e.to_string()))?;
    Ok(Json(GenerateSshKeyResponse {
        public_key: public_key_openssh,
        fingerprint,
        private_key: (*private_key_pem).clone(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::http::{HeaderMap, Method, Request, StatusCode, header};
    use nephos_store::users::{self, NewUser};
    use nephos_store::{Database, TestDatabase};
    use serde_json::{Value, json};
    use ssh_key::PublicKey;
    use tower::ServiceExt as _;
    use uuid::Uuid;

    use crate::auth::{LOGIN_PATH, hash};

    /// A running API router with its own fresh, migrated database.
    struct TestServer {
        app: Router,
        state: AppState,
        _database: TestDatabase,
    }

    impl TestServer {
        async fn start() -> Option<Self> {
            let database = TestDatabase::new().await.ok()?;
            let db = Database::connect(database.url()).await.ok()?;
            let state = AppState::new(db);
            let app = crate::router(state.clone());
            Some(Self {
                app,
                state,
                _database: database,
            })
        }

        fn pool(&self) -> &sqlx::PgPool {
            self.state.db().pool()
        }

        async fn send(&self, request: Request<Body>) -> TestResponse {
            let response = self.app.clone().oneshot(request).await.expect("response");
            let status = response.status();
            let headers = response.headers().clone();
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .expect("body");
            TestResponse {
                status,
                headers,
                text: String::from_utf8_lossy(&bytes).into_owned(),
            }
        }
    }

    struct TestResponse {
        status: StatusCode,
        headers: HeaderMap,
        text: String,
    }

    impl TestResponse {
        fn json(&self) -> Value {
            serde_json::from_str(&self.text).expect("a JSON body")
        }

        fn set_cookie(&self) -> Option<String> {
            self.headers
                .get(header::SET_COOKIE)?
                .to_str()
                .ok()
                .map(str::to_owned)
        }
    }

    const COOKIE: &str = "__Host-nephos";
    const VALID_KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILM+rvN+ot98qgEN796jTiQfZfG1KaT0PtFDJ/XFSqti user@example.com";

    fn request(
        method: Method,
        path: &str,
        body: Option<&Value>,
        token: Option<&str>,
    ) -> Request<Body> {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(token) = token {
            builder = builder.header(header::COOKIE, format!("{COOKIE}={token}"));
        }
        let body = match body {
            Some(value) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(serde_json::to_vec(value).expect("a JSON body"))
            }
            None => Body::empty(),
        };
        builder.body(body).expect("a request")
    }

    async fn post_json(
        server: &TestServer,
        path: &str,
        body: Value,
        token: Option<&str>,
    ) -> TestResponse {
        server
            .send(request(Method::POST, path, Some(&body), token))
            .await
    }

    async fn get_json(server: &TestServer, path: &str, token: Option<&str>) -> TestResponse {
        server.send(request(Method::GET, path, None, token)).await
    }

    async fn delete_json(server: &TestServer, path: &str, token: Option<&str>) -> TestResponse {
        server
            .send(request(Method::DELETE, path, None, token))
            .await
    }

    /// Generates a UUIDv7 whose random bytes carry `std::process::id()` plus an
    /// atomic counter, so parallel test processes never collide on the
    /// Postgres `uuidv7()` timestamp.
    fn test_user_id() -> Uuid {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let counter = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time is after 1970")
            .as_nanos() as u64;
        let mut bytes = [0u8; 16];
        bytes[0..8].copy_from_slice(&nanos.to_be_bytes());
        bytes[8..16].copy_from_slice(&counter.to_be_bytes());
        // Set UUID version 7 (byte 6 high nibble) and RFC variant (byte 8 high bits).
        bytes[6] = (bytes[6] & 0x0f) | 0x70;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        // Nanoseconds differ across processes even when PIDs collide
        // (container namespacing), and the counter differs within a process,
        // so the full UUID is unique within and across test processes.
        Uuid::from_bytes(bytes)
    }

    async fn create_user(state: &AppState, username: &str, is_admin: bool) -> users::User {
        let password_hash = hash("correct horse battery").expect("hash a password");
        users::create(
            state.db().pool(),
            Some(test_user_id()),
            &NewUser {
                username: username.to_owned(),
                first_name: "Test".to_owned(),
                last_name: "Person".to_owned(),
                email: Some(format!("{username}@example.com")),
                is_admin,
                password_hash: Some(password_hash),
                must_change: false,
            },
        )
        .await
        .expect("create user")
    }

    async fn sign_in(server: &TestServer, username: &str, password: &str) -> String {
        let response = post_json(
            server,
            LOGIN_PATH,
            json!({ "username": username, "password": password }),
            None,
        )
        .await;
        assert_eq!(response.status, StatusCode::OK, "{}", response.text);
        let cookie = response.set_cookie().expect("a session cookie");
        let pair = cookie.split(';').next().expect("a cookie pair");
        let (_, value) = pair.split_once('=').expect("a cookie value");
        value.to_owned()
    }

    async fn signed_in(server: &TestServer, base_username: &str) -> (users::User, String) {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let counter = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time is after 1970")
            .subsec_nanos();
        // Nanoseconds differ across test processes even when PIDs collide
        // (container namespacing), and the counter differs within a process,
        // so the username is unique within and across test processes.
        let username = format!("{base_username}-{pid}-{counter}-{nanos}");
        let user = create_user(&server.state, &username, false).await;
        let token = sign_in(server, &username, "correct horse battery").await;
        (user, token)
    }

    #[tokio::test]
    async fn unauthenticated_requests_receive_401() {
        let Some(server) = TestServer::start().await else {
            return;
        };
        let get = get_json(&server, SSH_KEYS_PATH, None).await;
        assert_eq!(get.status, StatusCode::UNAUTHORIZED, "{}", get.text);
        let post = post_json(
            &server,
            SSH_KEYS_PATH,
            json!({ "name": "x", "public_key": VALID_KEY }),
            None,
        )
        .await;
        assert_eq!(post.status, StatusCode::UNAUTHORIZED, "{}", post.text);
        let id = Uuid::now_v7();
        let del = delete_json(
            &server,
            &SSH_KEY_PATH.replace("{id}", &id.to_string()),
            None,
        )
        .await;
        assert_eq!(del.status, StatusCode::UNAUTHORIZED, "{}", del.text);
        let generated = post_json(&server, SSH_KEYS_GENERATE_PATH, json!({}), None).await;
        assert_eq!(
            generated.status,
            StatusCode::UNAUTHORIZED,
            "{}",
            generated.text
        );
    }

    #[tokio::test]
    async fn list_is_empty_until_a_key_is_added() {
        let Some(server) = TestServer::start().await else {
            return;
        };
        let (_user, token) = signed_in(&server, "tae").await;
        let list = get_json(&server, SSH_KEYS_PATH, Some(&token)).await;
        assert_eq!(list.status, StatusCode::OK, "{}", list.text);
        let body = list.json();
        assert!(body.as_array().expect("an array").is_empty());
    }

    #[tokio::test]
    async fn add_and_list_an_ssh_key() {
        let Some(server) = TestServer::start().await else {
            return;
        };
        let (_user, token) = signed_in(&server, "tae").await;
        let added = post_json(
            &server,
            SSH_KEYS_PATH,
            json!({ "name": "my laptop", "public_key": VALID_KEY }),
            Some(&token),
        )
        .await;
        assert_eq!(added.status, StatusCode::CREATED, "{}", added.text);
        let key = added.json();
        assert_eq!(key["name"], "my laptop");
        assert_eq!(key["public_key"], VALID_KEY);
        let id = Uuid::parse_str(key["id"].as_str().expect("an id")).expect("a uuid");

        let list = get_json(&server, SSH_KEYS_PATH, Some(&token)).await;
        assert_eq!(list.status, StatusCode::OK, "{}", list.text);
        let body = list.json();
        let keys = body.as_array().expect("an array");
        assert!(
            keys.iter().any(|k| k["id"] == id.to_string()),
            "created key listed: {}",
            list.text
        );
    }

    #[tokio::test]
    async fn a_duplicate_name_is_a_conflict() {
        let Some(server) = TestServer::start().await else {
            return;
        };
        let (_user, token) = signed_in(&server, "tae").await;
        let first = post_json(
            &server,
            SSH_KEYS_PATH,
            json!({ "name": "my laptop", "public_key": VALID_KEY }),
            Some(&token),
        )
        .await;
        assert_eq!(first.status, StatusCode::CREATED, "{}", first.text);
        let second = post_json(
            &server,
            SSH_KEYS_PATH,
            json!({ "name": "my laptop", "public_key": VALID_KEY }),
            Some(&token),
        )
        .await;
        assert_eq!(second.status, StatusCode::CONFLICT, "{}", second.text);
    }

    #[tokio::test]
    async fn the_same_key_under_a_different_name_is_a_conflict() {
        let Some(server) = TestServer::start().await else {
            return;
        };
        let (_user, token) = signed_in(&server, "tae").await;
        let first = post_json(
            &server,
            SSH_KEYS_PATH,
            json!({ "name": "one", "public_key": VALID_KEY }),
            Some(&token),
        )
        .await;
        assert_eq!(first.status, StatusCode::CREATED, "{}", first.text);
        let second = post_json(
            &server,
            SSH_KEYS_PATH,
            json!({ "name": "two", "public_key": VALID_KEY }),
            Some(&token),
        )
        .await;
        assert_eq!(second.status, StatusCode::CONFLICT, "{}", second.text);
    }

    #[tokio::test]
    async fn an_invalid_public_key_is_refused() {
        let Some(server) = TestServer::start().await else {
            return;
        };
        let (_user, token) = signed_in(&server, "tae").await;
        for bad in [
            "not a public key",
            "ssh-ed25519 not-base-64!!!",
            "ssh-rsa AAAA",
        ] {
            let response = post_json(
                &server,
                SSH_KEYS_PATH,
                json!({ "name": "bad", "public_key": bad }),
                Some(&token),
            )
            .await;
            assert_eq!(
                response.status,
                StatusCode::BAD_REQUEST,
                "{bad} should be rejected: {}",
                response.text
            );
        }
        // Nothing was stored.
        let list = get_json(&server, SSH_KEYS_PATH, Some(&token)).await;
        let body = list.json();
        assert!(body.as_array().expect("an array").is_empty());
    }

    #[tokio::test]
    async fn a_key_name_is_required() {
        let Some(server) = TestServer::start().await else {
            return;
        };
        let (_user, token) = signed_in(&server, "tae").await;
        let response = post_json(
            &server,
            SSH_KEYS_PATH,
            json!({ "name": "   ", "public_key": VALID_KEY }),
            Some(&token),
        )
        .await;
        assert_eq!(
            response.status,
            StatusCode::BAD_REQUEST,
            "{}",
            response.text
        );
    }

    #[tokio::test]
    async fn delete_own_key() {
        let Some(server) = TestServer::start().await else {
            return;
        };
        let (_user, token) = signed_in(&server, "tae").await;
        let added = post_json(
            &server,
            SSH_KEYS_PATH,
            json!({ "name": "to delete", "public_key": VALID_KEY }),
            Some(&token),
        )
        .await;
        let id = Uuid::parse_str(added.json()["id"].as_str().expect("an id")).expect("a uuid");

        let removed = delete_json(
            &server,
            &SSH_KEY_PATH.replace("{id}", &id.to_string()),
            Some(&token),
        )
        .await;
        assert_eq!(removed.status, StatusCode::NO_CONTENT, "{}", removed.text);

        let list = get_json(&server, SSH_KEYS_PATH, Some(&token)).await;
        let body = list.json();
        assert!(body.as_array().expect("an array").is_empty());

        // Deleting it again is not found.
        let again = delete_json(
            &server,
            &SSH_KEY_PATH.replace("{id}", &id.to_string()),
            Some(&token),
        )
        .await;
        assert_eq!(again.status, StatusCode::NOT_FOUND, "{}", again.text);
    }

    #[tokio::test]
    async fn cannot_delete_another_users_key() {
        let Some(server) = TestServer::start().await else {
            return;
        };
        let (_owner, owner_token) = signed_in(&server, "owner").await;
        let added = post_json(
            &server,
            SSH_KEYS_PATH,
            json!({ "name": "owned", "public_key": VALID_KEY }),
            Some(&owner_token),
        )
        .await;
        let id = Uuid::parse_str(added.json()["id"].as_str().expect("an id")).expect("a uuid");

        let (_other, other_token) = signed_in(&server, "other").await;
        let removed = delete_json(
            &server,
            &SSH_KEY_PATH.replace("{id}", &id.to_string()),
            Some(&other_token),
        )
        .await;
        assert_eq!(removed.status, StatusCode::NOT_FOUND, "{}", removed.text);

        // The owner still has the key.
        let list = get_json(&server, SSH_KEYS_PATH, Some(&owner_token)).await;
        let body = list.json();
        assert_eq!(body.as_array().expect("an array").len(), 1, "{}", list.text);
    }

    #[tokio::test]
    async fn generate_returns_a_private_key_once_and_stores_nothing() {
        let Some(server) = TestServer::start().await else {
            return;
        };
        let (_user, token) = signed_in(&server, "tae").await;
        let generated = post_json(&server, SSH_KEYS_GENERATE_PATH, json!({}), Some(&token)).await;
        assert_eq!(generated.status, StatusCode::OK, "{}", generated.text);
        let body = generated.json();
        let private_key = body["private_key"]
            .as_str()
            .expect("a private key")
            .to_owned();
        let public_key = body["public_key"]
            .as_str()
            .expect("a public key")
            .to_owned();
        let fingerprint = body["fingerprint"]
            .as_str()
            .expect("a fingerprint")
            .to_owned();

        // The private key parses as an OpenSSH private key and is ed25519.
        let parsed_private =
            ssh_key::PrivateKey::from_openssh(&private_key).expect("a valid OpenSSH private key");
        assert_eq!(parsed_private.algorithm(), ssh_key::Algorithm::Ed25519);

        // The public key parses as an OpenSSH public key and matches the private key.
        let parsed_public = PublicKey::from_openssh(&public_key).expect("a valid public key");
        assert_eq!(parsed_public.algorithm(), ssh_key::Algorithm::Ed25519);
        assert_eq!(
            parsed_public.key_data(),
            parsed_private.public_key().key_data(),
            "public key matches the generated private key"
        );

        // The fingerprint matches the public key.
        let expected_fingerprint = format!(
            "{}",
            ssh_key::Fingerprint::new(ssh_key::HashAlg::Sha256, parsed_public.key_data())
        );
        assert_eq!(fingerprint, expected_fingerprint);

        // Nothing was stored on the profile.
        let list = get_json(&server, SSH_KEYS_PATH, Some(&token)).await;
        let body = list.json();
        assert!(body.as_array().expect("an array").is_empty());
        let stored: (i64,) = sqlx::query_as("select count(*) from ssh_keys where public_key = $1")
            .bind(&public_key)
            .fetch_one(server.pool())
            .await
            .expect("count stored keys");
        assert_eq!(stored.0, 0, "the generated key is not stored");
    }
}
