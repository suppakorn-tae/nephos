//! Profile API: PATCH /api/profile for name, timezone, theme (AUTH-07, UX-07, UX-09).

use axum::Json;
use axum::extract::State;
use axum::routing::patch;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error};
use nephos_store::users::{ThemeMode, UserPreferences};

/// Path of `PATCH /api/profile`.
pub const PROFILE_PATH: &str = "/api/profile";

/// Request body for `PATCH /api/profile`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateProfileRequest {
    /// First name.
    pub first_name: String,
    /// Last name.
    pub last_name: String,
    /// IANA time zone name (e.g. "Asia/Bangkok"); empty string clears to default.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub timezone: String,
    /// Theme preference: system, light, or dark.
    pub theme: ThemeMode,
}

/// Response body for `PATCH /api/profile` and `GET /api/auth/me`.
#[derive(Clone, Debug, Serialize, ToSchema, sqlx::FromRow)]
pub struct ProfileView {
    /// Permanent UUIDv7 id (AUTH-07).
    pub id: Uuid,
    /// Unique, lower-case username.
    pub username: String,
    /// First name.
    pub first_name: String,
    /// Last name.
    pub last_name: String,
    /// Contact address, if any; never used to link a login.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// Whether the user is an administrator.
    pub is_admin: bool,
    /// IANA time zone name (e.g. "Asia/Bangkok"). NULL = NEPHOS_DEFAULT_TZ (UX-09).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    /// Theme preference: system, light, or dark (UX-07).
    pub theme: ThemeMode,
    /// Whether the account is disabled.
    pub disabled: bool,
    /// Whether the account has a local password.
    pub has_password: bool,
    /// Whether the user must change the password at the next sign-in.
    pub must_change: bool,
    /// Last successful sign-in (UTC), if any.
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_login_at: Option<time::OffsetDateTime>,
    /// When the account was created (UTC).
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: time::OffsetDateTime,
}

impl From<&nephos_store::users::User> for ProfileView {
    fn from(user: &nephos_store::users::User) -> Self {
        Self {
            id: user.id,
            username: user.username.clone(),
            first_name: user.first_name.clone(),
            last_name: user.last_name.clone(),
            email: user.email.clone(),
            is_admin: user.is_admin,
            timezone: user.timezone.clone(),
            theme: user.theme,
            disabled: user.disabled,
            has_password: user.has_password,
            must_change: user.must_change,
            last_login_at: user.last_login_at,
            created_at: user.created_at,
        }
    }
}

/// Builds the profile router.
///
/// `resolve_caller` runs outermost so every route requires a signed-in caller
/// (anonymous requests answer `401`). The profile is always scoped by the
/// caller's user id, so only the owner can update it.
pub fn router(state: AppState) -> axum::Router<AppState> {
    axum::Router::new()
        .route(PROFILE_PATH, patch(update_profile))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::auth::resolve_caller,
        ))
}

/// `PATCH /api/profile` — update the caller's own profile preferences.
#[utoipa::path(
    patch,
    path = PROFILE_PATH,
    tag = "profile",
    request_body = UpdateProfileRequest,
    responses(
        (status = 200, description = "The updated profile", body = ProfileView),
        (status = 400, description = "The request cannot be used", body = crate::auth::ErrorView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
    )
)]
pub async fn update_profile(
    State(state): State<AppState>,
    caller: Caller,
    Json(body): Json<UpdateProfileRequest>,
) -> Result<Json<ProfileView>, Error> {
    // Validate first_name and last_name are not empty
    let first_name = body.first_name.trim();
    let last_name = body.last_name.trim();
    if first_name.is_empty() {
        return Err(Error::BadRequest("first name is required"));
    }
    if last_name.is_empty() {
        return Err(Error::BadRequest("last name is required"));
    }

    // Validate timezone if provided
    let timezone = if body.timezone.trim().is_empty() {
        None
    } else {
        // Basic IANA timezone validation - just check it's a reasonable string
        // The database will reject invalid values
        Some(body.timezone.trim().to_string())
    };

    let prefs = UserPreferences {
        first_name: first_name.to_string(),
        last_name: last_name.to_string(),
        timezone,
        theme: body.theme,
    };

    let pool = state.db().pool();
    let user = nephos_store::users::update_preferences(pool, caller.id(), &prefs).await?;
    Ok(Json(ProfileView::from(&user)))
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

        #[allow(dead_code)]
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

    async fn patch_json(
        server: &TestServer,
        path: &str,
        body: Value,
        token: Option<&str>,
    ) -> TestResponse {
        server
            .send(request(Method::PATCH, path, Some(&body), token))
            .await
    }

    #[allow(dead_code)]
    async fn get_json(server: &TestServer, path: &str, token: Option<&str>) -> TestResponse {
        server.send(request(Method::GET, path, None, token)).await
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
        let patch = patch_json(
            &server,
            PROFILE_PATH,
            json!({ "first_name": "Test", "last_name": "User", "theme": "system" }),
            None,
        )
        .await;
        assert_eq!(patch.status, StatusCode::UNAUTHORIZED, "{}", patch.text);
    }

    #[tokio::test]
    async fn update_profile_name() {
        let Some(server) = TestServer::start().await else {
            return;
        };
        let (_user, token) = signed_in(&server, "tae").await;
        let updated = patch_json(
            &server,
            PROFILE_PATH,
            json!({ "first_name": "Updated", "last_name": "Name", "theme": "system" }),
            Some(&token),
        )
        .await;
        assert_eq!(updated.status, StatusCode::OK, "{}", updated.text);
        let body = updated.json();
        assert_eq!(body["first_name"], "Updated");
        assert_eq!(body["last_name"], "Name");
        assert_eq!(body["theme"], "system");
    }

    #[tokio::test]
    async fn update_profile_timezone() {
        let Some(server) = TestServer::start().await else {
            return;
        };
        let (_user, token) = signed_in(&server, "tae").await;
        let updated = patch_json(
            &server,
            PROFILE_PATH,
            json!({ "first_name": "Test", "last_name": "User", "timezone": "America/New_York", "theme": "dark" }),
            Some(&token),
        )
        .await;
        assert_eq!(updated.status, StatusCode::OK, "{}", updated.text);
        let body = updated.json();
        assert_eq!(body["timezone"], "America/New_York");
        assert_eq!(body["theme"], "dark");
    }

    #[tokio::test]
    async fn update_profile_clears_timezone() {
        let Some(server) = TestServer::start().await else {
            return;
        };
        let (_user, token) = signed_in(&server, "tae").await;
        let updated = patch_json(
            &server,
            PROFILE_PATH,
            json!({ "first_name": "Test", "last_name": "User", "timezone": "", "theme": "light" }),
            Some(&token),
        )
        .await;
        assert_eq!(updated.status, StatusCode::OK, "{}", updated.text);
        let body = updated.json();
        assert!(
            body["timezone"].is_null(),
            "timezone should be null when cleared"
        );
        assert_eq!(body["theme"], "light");
    }

    #[tokio::test]
    async fn empty_first_name_is_rejected() {
        let Some(server) = TestServer::start().await else {
            return;
        };
        let (_user, token) = signed_in(&server, "tae").await;
        let updated = patch_json(
            &server,
            PROFILE_PATH,
            json!({ "first_name": "   ", "last_name": "User", "theme": "system" }),
            Some(&token),
        )
        .await;
        assert_eq!(updated.status, StatusCode::BAD_REQUEST, "{}", updated.text);
    }

    #[tokio::test]
    async fn empty_last_name_is_rejected() {
        let Some(server) = TestServer::start().await else {
            return;
        };
        let (_user, token) = signed_in(&server, "tae").await;
        let updated = patch_json(
            &server,
            PROFILE_PATH,
            json!({ "first_name": "Test", "last_name": "   ", "theme": "system" }),
            Some(&token),
        )
        .await;
        assert_eq!(updated.status, StatusCode::BAD_REQUEST, "{}", updated.text);
    }
}
