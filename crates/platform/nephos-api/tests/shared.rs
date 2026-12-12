//! Shared test harness for OIDC group-login tests.
//!
//! Provides a signed mock-IdP (discovery + JWKS + authorize + token endpoints)
//! and an `Api` harness over `nephos_api::router`. Both `oidc_group_login.rs`
//! and `oidc_group_login_2.rs` `mod shared;` this file so they can share the
//! mock IdP and API client without duplicating code.
//!
//! This module is `#[allow(dead_code)]` because it is compiled both as a
//! standalone test crate (with no tests of its own) and inline via `mod shared;`
//! in the two test files, so its items are only "used" from the including crates.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::response::{Json, Redirect};
use axum::routing::{get, post};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Duration as ChronoDuration;
use nephos_api::AppState;
use nephos_store::identity_providers;
use nephos_store::{Database, TestDatabase};
use openidconnect::core::CoreRsaPrivateSigningKey;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;

/// Test master key (32 zero bytes, base64). Test-only, never a real secret.
pub(crate) const MASTER_KEY_JSON: &str = r#"{"version":1,"active_key_id":"k1","keys":{"k1":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}}"#;

/// RFC 7520 test RSA private key (https://tools.ietf.org/html/rfc7520#section-3.4).
/// Test-only, never a real secret.
pub(crate) const TEST_RSA_PRIV_KEY: &str = "-----BEGIN RSA PRIVATE KEY-----\n\
MIIEowIBAAKCAQEAn4EPtAOCc9AlkeQHPzHStgAbgs7bTZLwUBZdR8/KuKPEHLd4\n\
rHVTeT+O+XV2jRojdNhxJWTDvNd7nqQ0VEiZQHz/AJmSCpMaJMRBSFKrKb2wqVwG\n\
U/NsYOYL+QtiWN2lbzcEe6XC0dApr5ydQLrHqkHHig3RBordaZ6Aj+oBHqFEHYpP\n\
e7Tpe+OfVfHd1E6cS6M1FZcD1NNLYD5lFHpPI9bTwJlsde3uhGqC0ZCuEHg8lhzw\n\
OHrtIQbS0FVbb9k3+tVTU4fg/3L/vniUFAKwuCLqKnS2BYwdq/mzSnbLY7h/qixo\n\
R7jig3//kRhuaxwUkRz5iaiQkqgc5gHdrNP5zwIDAQABAoIBAG1lAvQfhBUSKPJK\n\
Rn4dGbshj7zDSr2FjbQf4pIh/ZNtHk/jtavyO/HomZKV8V0NFExLNi7DUUvvLiW7\n\
0PgNYq5MDEjJCtSd10xoHa4QpLvYEZXWO7DQPwCmRofkOutf+NqyDS0QnvFvp2d+\n\
Lov6jn5C5yvUFgw6qWiLAPmzMFlkgxbtjFAWMJB0zBMy2BqjntOJ6KnqtYRMQUxw\n\
TgXZDF4rhYVKtQVOpfg6hIlsaoPNrF7dofizJ099OOgDmCaEYqM++bUlEHxgrIVk\n\
wZz+bg43dfJCocr9O5YX0iXaz3TOT5cpdtYbBX+C/5hwrqBWru4HbD3xz8cY1TnD\n\
qQa0M8ECgYEA3Slxg/DwTXJcb6095RoXygQCAZ5RnAvZlno1yhHtnUex/fp7AZ/9\n\
nRaO7HX/+SFfGQeutao2TDjDAWU4Vupk8rw9JR0AzZ0N2fvuIAmr/WCsmGpeNqQn\n\
ev1T7IyEsnh8UMt+n5CafhkikzhEsrmndH6LxOrvRJlsPp6Zv8bUq0kCgYEAuKE2\n\
dh+cTf6ERF4k4e/jy78GfPYUIaUyoSSJuBzp3Cubk3OCqs6grT8bR/cu0Dm1MZwW\n\
mtdqDyI95HrUeq3MP15vMMON8lHTeZu2lmKvwqW7anV5UzhM1iZ7z4yMkuUwFWoB\n\
vyY898EXvRD+hdqRxHlSqAZ192zB3pVFJ0s7pFcCgYAHw9W9eS8muPYv4ZhDu/fL\n\
2vorDmD1JqFcHCxZTOnX1NWWAj5hXzmrU0hvWvFC0P4ixddHf5Nqd6+5E9G3k4E5\n\
2IwZCnylu3bqCWNh8pT8T3Gf5FQsfPT5530T2BcsoPhUaeCnP499D+rb2mTnFYeg\n\
mnTT1B/Ue8KGLFFfn16GKQKBgAiw5gxnbocpXPaO6/OKxFFZ+6c0OjxfN2PogWce\n\
TU/k6ZzmShdaRKwDFXisxRJeNQ5Rx6qgS0jNFtbDhW8E8WFmQ5urCOqIOYk28EBi\n\
At4JySm4v+5P7yYBh8B8YD2l9j57z/s8hJAxEbn/q8uHP2ddQqvQKgtsni+pHSk9\n\
XGBfAoGBANz4qr10DdM8DHhPrAb2YItvPVz/VwkBd1Vqj8zCpyIEKe/07oKOvjWQ\n\
SgkLDH9x2hBgY01SbP43CvPk0V72invu2TGkI/FXwXWJLLG7tDSgw4YyfhrYrHmg\n\
1Vre3XB9HH8MYBVB6UIexaAq4xSeoemRKTBesZro7OKjKT8/GmiO\n\
-----END RSA PRIVATE KEY-----";

/// The public JWK matching `TEST_RSA_PRIV_KEY`.
pub(crate) const TEST_RSA_PUB_KEY: &str = "{\
\"kty\":\"RSA\",\"kid\":\"test-key\",\"use\":\"sig\",\"alg\":\"RS256\",\
\"n\":\"n4EPtAOCc9AlkeQHPzHStgAbgs7bTZLwUBZdR8_KuKPEHLd4rHVTeT\
-O-XV2jRojdNhxJWTDvNd7nqQ0VEiZQHz_AJmSCpMaJMRBSFKrKb2wqV\
wGU_NsYOYL-QtiWN2lbzcEe6XC0dApr5ydQLrHqkHHig3RBordaZ6Aj-\
oBHqFEHYpPe7Tpe-OfVfHd1E6cS6M1FZcD1NNLYD5lFHpPI9bTwJlsde\
3uhGqC0ZCuEHg8lhzwOHrtIQbS0FVbb9k3-tVTU4fg_3L_vniUFAKwuC\
LqKnS2BYwdq_mzSnbLY7h_qixoR7jig3__kRhuaxwUkRz5iaiQkqgc5g\
HdrNP5zw\",\"e\":\"AQAB\"}";

pub(crate) const PROVIDER_NAME: &str = "group-provider";
pub(crate) const CLIENT_ID: &str = "nephos";
pub(crate) const GROUPS_CLAIM: &str = "groups";

/// How the mock token endpoint should sign the ID token.
#[derive(Clone, Copy, PartialEq, std::fmt::Debug)]
pub(crate) enum Mode {
    Ok,
    BadSignature,
    BadIssuer,
    BadAudience,
    Expired,
    BadNonce,
}

/// code -> (state_value, nonce, subject, groups, mode).
pub(crate) type CodeStore =
    Arc<Mutex<HashMap<String, (String, String, String, Vec<String>, Mode)>>>;

/// A test response.
pub(crate) struct TestResponse {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) text: String,
}

impl TestResponse {
    pub(crate) fn json(&self) -> Value {
        serde_json::from_str(&self.text).expect("a JSON body")
    }
}

/// Harness for the API under test.
pub(crate) struct Api {
    pub(crate) state: AppState,
    pub(crate) pool: PgPool,
    _database: TestDatabase,
    /// `http://127.0.0.1:<mock-port>` — the mock IdP's issuer.
    pub(crate) mock_url: String,
}

impl Api {
    pub(crate) async fn start(mock_url: String) -> Option<Self> {
        std::fs::write("/tmp/nephos-580-master.key", MASTER_KEY_JSON).ok()?;
        let test = TestDatabase::new().await.ok()?;
        let db = Database::connect(test.url()).await.ok()?;
        let store = nephos_store::secrets::SecretStore::from_json(MASTER_KEY_JSON.as_bytes())
            .expect("test key file");
        let state = AppState::new(db)
            .with_public_url_for_test("http://localhost:9999".to_owned())
            .with_secrets_for_test(Some(store));
        let pool = state.db().pool().clone();
        Some(Self {
            state,
            pool,
            _database: test,
            mock_url,
        })
    }

    pub(crate) async fn create_provider(&self, enabled: bool, auto_create: bool) -> Uuid {
        let store = nephos_store::secrets::SecretStore::from_json(MASTER_KEY_JSON.as_bytes())
            .expect("test key file");
        let secret_id = store
            .put(&self.pool, "oidc", b"client-secret")
            .await
            .expect("put secret");
        identity_providers::create_provider(
            &self.pool,
            &identity_providers::NewProvider {
                name: PROVIDER_NAME.to_owned(),
                issuer_url: self.mock_url.clone(),
                client_id: CLIENT_ID.to_owned(),
                client_secret_id: nephos_store::secrets::SecretId::from_uuid(secret_id.as_uuid()),
                scopes: "openid profile email".to_owned(),
                groups_claim: Some(GROUPS_CLAIM.to_owned()),
                auto_create_users: auto_create,
                enabled,
            },
        )
        .await
        .expect("create provider")
        .id
    }

    pub(crate) async fn authorize_redirect(&self) -> String {
        let request = Request::builder()
            .method(Method::GET)
            .uri(format!("/api/auth/oidc/{PROVIDER_NAME}/authorize"))
            .body(Body::empty())
            .expect("request");
        let response = self.send(request).await;
        assert_eq!(response.status, StatusCode::SEE_OTHER, "{}", response.text);
        response
            .headers
            .get(header::LOCATION)
            .expect("location")
            .to_str()
            .expect("location")
            .to_owned()
    }

    pub(crate) async fn callback(&self, code: &str, state: &str) -> TestResponse {
        let request = Request::builder()
            .method(Method::GET)
            .uri(format!("/api/auth/oidc/callback?code={code}&state={state}"))
            .body(Body::empty())
            .expect("request");
        self.send(request).await
    }

    pub(crate) fn session_token(response: &TestResponse) -> Option<String> {
        let cookie = response.headers.get(header::SET_COOKIE)?.to_str().ok()?;
        let pair = cookie.split(';').next()?;
        let (_, value) = pair.split_once('=')?;
        Some(value.to_owned())
    }

    pub(crate) async fn get_project(&self, id: Uuid, cookie: Option<&str>) -> TestResponse {
        let mut builder = Request::builder()
            .method(Method::GET)
            .uri(format!("/api/projects/{id}"));
        if let Some(cookie) = cookie {
            builder = builder.header(header::COOKIE, format!("__Host-nephos={cookie}"));
        }
        self.send(builder.body(Body::empty()).expect("request"))
            .await
    }

    pub(crate) async fn create_api_token(&self, cookie: &str) -> String {
        let request = Request::builder()
            .method(Method::POST)
            .uri("/api/profile/tokens")
            .header(header::COOKIE, format!("__Host-nephos={cookie}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(&json!({"name": "t", "expires_in_days": 7})).expect("json"),
            ))
            .expect("request");
        let response = self.send(request).await;
        assert_eq!(response.status, StatusCode::CREATED, "{}", response.text);
        response.json()["token"].as_str().expect("token").to_owned()
    }

    pub(crate) async fn get_project_bearer(&self, id: Uuid, token: &str) -> TestResponse {
        let mut request = Request::builder()
            .method(Method::GET)
            .uri(format!("/api/projects/{id}"));
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        self.send(request.body(Body::empty()).expect("request"))
            .await
    }

    pub(crate) async fn set_disabled(&self, user_id: Uuid, disabled: bool) {
        use nephos_store::users::UserChange;
        let user = nephos_store::users::get(&self.pool, user_id)
            .await
            .expect("user");
        let change = UserChange {
            first_name: user.first_name,
            last_name: user.last_name,
            email: user.email,
            is_admin: user.is_admin,
            disabled,
        };
        nephos_store::users::update(&self.pool, user_id, &change)
            .await
            .expect("update");
    }

    async fn send(&self, request: Request<Body>) -> TestResponse {
        let response = self
            .app()
            .clone()
            .oneshot(request)
            .await
            .expect("router answers");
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

    fn app(&self) -> axum::Router {
        nephos_api::router(self.state.clone())
    }
}

/// Creates a test user and returns its id, so project FKs resolve.
pub(crate) async fn seed_user(pool: &PgPool) -> Uuid {
    use nephos_store::users::NewUser;
    static SEED_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEED_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let user = nephos_store::users::create(
        pool,
        None,
        &NewUser {
            username: format!("seed-{n}"),
            first_name: "Seed".to_owned(),
            last_name: "User".to_owned(),
            email: None,
            is_admin: false,
            password_hash: None,
            must_change: false,
        },
    )
    .await
    .expect("seed user");
    user.id
}

fn query_param(url: &str, key: &str) -> String {
    let (_, qs) = url.split_once('?').expect("query");
    for pair in qs.split('&') {
        let (k, v) = pair.split_once('=').expect("kv");
        if k == key {
            return v.to_owned();
        }
    }
    panic!("missing param {key} in {url}");
}

/// Deserializes either a single query value (`group=Admins`) or repeated ones
/// (`group=Admins&group=Devs`) into a `Vec<String>`.
pub(crate) fn one_or_many<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct OneOrMany;
    impl<'de> serde::de::Visitor<'de> for OneOrMany {
        type Value = Vec<String>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a string or a sequence of strings")
        }
        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(vec![v.to_owned()])
        }
        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut v = Vec::with_capacity(seq.size_hint().unwrap_or(0));
            while let Some(elem) = seq.next_element()? {
                v.push(elem);
            }
            Ok(v)
        }
    }
    deserializer.deserialize_any(OneOrMany)
}

#[derive(Deserialize)]
pub(crate) struct AuthParams {
    pub(crate) state: String,
    pub(crate) nonce: String,
    pub(crate) redirect_uri: String,
    pub(crate) subject: String,
    #[serde(default, deserialize_with = "one_or_many")]
    pub(crate) group: Vec<String>,
    #[serde(default)]
    pub(crate) mode: String,
}

pub(crate) struct MockIdpState {
    pub(crate) issuer: String,
    pub(crate) codes: CodeStore,
    pub(crate) signing_key: CoreRsaPrivateSigningKey,
    pub(crate) jwk_json: serde_json::Value,
}

/// Mock IdP: an axum app bound to a real port (so the API can reach it over
/// HTTP for discovery + token exchange), plus an in-process handle so tests
/// can simulate the browser following the authorization redirect.
pub(crate) struct MockIdp {
    pub(crate) app: Router,
    pub(crate) issuer: String,
}

impl MockIdp {
    pub(crate) async fn start() -> Option<Self> {
        let codes: CodeStore = Arc::new(Mutex::new(HashMap::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.ok()?;
        let addr = listener.local_addr().expect("addr");
        let issuer = format!("http://{addr}");
        // The mock signs ID tokens with a fixed RFC 7520 test key; discovery
        // publishes the matching public JWK so the callback can verify.
        let signing_key =
            CoreRsaPrivateSigningKey::from_pem(TEST_RSA_PRIV_KEY, None).expect("build signing key");
        let jwk_json: serde_json::Value = serde_json::from_str(TEST_RSA_PUB_KEY).expect("jwk");
        let state = Arc::new(MockIdpState {
            issuer: issuer.clone(),
            codes: codes.clone(),
            signing_key,
            jwk_json,
        });
        let app = Router::new()
            .route("/.well-known/openid-configuration", get(discovery))
            .route("/.well-known/jwks.json", get(jwks))
            .route("/auth", get(auth))
            .route("/token", post(token))
            .with_state(state);
        let app_server = app.clone();
        tokio::spawn(async move {
            axum::serve(listener, app_server.into_make_service())
                .await
                .ok()
        });
        for _ in 0..100 {
            if tokio::net::TcpStream::connect(addr).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Some(Self { app, issuer })
    }

    /// Simulates the browser GET to the mock `/auth` endpoint and returns the
    /// authorization code the callback will exchange.
    pub(crate) async fn auth_code(
        &self,
        state: &str,
        nonce: &str,
        redirect_uri: &str,
        subject: &str,
        groups: &[&str],
        mode: Mode,
    ) -> String {
        // Percent-encode `redirect_uri` so its `?`, `&`, `=` don't break the
        // outer query string (a real browser would encode it too).
        let redirect_uri = redirect_uri
            .replace('%', "%25")
            .replace('?', "%3F")
            .replace('&', "%26")
            .replace('=', "%3D")
            .replace('#', "%23");
        // Dedupe groups so identical entries don't produce duplicate query fields.
        let groups: Vec<&str> = groups
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut url = format!(
            "{}/auth?state={state}&nonce={nonce}&redirect_uri={redirect_uri}&subject={subject}&mode={:?}",
            self.issuer, mode
        );
        for group in groups {
            url.push_str(&format!("&group={group}"));
        }
        let request = Request::builder()
            .method(Method::GET)
            .uri(&url)
            .body(Body::empty())
            .expect("mock auth request");
        let response = self
            .app
            .clone()
            .oneshot(request)
            .await
            .expect("mock answers");
        let status = response.status();
        let headers = response.headers().clone();
        let location = headers
            .get(header::LOCATION)
            .expect("mock location")
            .to_str()
            .expect("loc");
        let code = query_param(location, "code");
        assert_eq!(status, StatusCode::SEE_OTHER, "mock auth");
        code
    }
}

/// `GET /.well-known/openid-configuration`.
pub(crate) async fn discovery(State(state): State<Arc<MockIdpState>>) -> Json<Value> {
    let issuer = &state.issuer;
    Json(json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/auth"),
        "token_endpoint": format!("{issuer}/token"),
        "jwks_uri": format!("{issuer}/.well-known/jwks.json"),
        "response_types_supported": ["code"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": ["RS256"]
    }))
}

/// `GET /.well-known/jwks.json`.
pub(crate) async fn jwks(State(state): State<Arc<MockIdpState>>) -> Json<Value> {
    Json(json!({ "keys": [state.jwk_json] }))
}

/// `GET /auth` — records code -> (nonce, subject, groups, mode), redirects back.
pub(crate) async fn auth(
    State(state): State<Arc<MockIdpState>>,
    Query(params): Query<AuthParams>,
) -> Redirect {
    let state_value = params.state;
    let nonce = params.nonce;
    let redirect_uri = params.redirect_uri;
    let subject = params.subject;
    let groups = params.group;
    let mode = match params.mode.as_str() {
        "BadSignature" => Mode::BadSignature,
        "BadIssuer" => Mode::BadIssuer,
        "BadAudience" => Mode::BadAudience,
        "Expired" => Mode::Expired,
        "BadNonce" => Mode::BadNonce,
        _ => Mode::Ok,
    };
    let code = Uuid::now_v7().simple().to_string();
    state.codes.lock().expect("lock").insert(
        code.clone(),
        (state_value.clone(), nonce, subject, groups, mode),
    );
    Redirect::to(&format!("{redirect_uri}?code={code}&state={state_value}"))
}

/// `POST /token` — exchanges a code for a signed ID token.
pub(crate) async fn token(
    State(state): State<Arc<MockIdpState>>,
    Form(form): Form<HashMap<String, String>>,
) -> Json<Value> {
    let code = form.get("code").expect("code").clone();
    let (_state, nonce, subject, groups, mode) = state
        .codes
        .lock()
        .expect("lock")
        .remove(&code)
        .expect("code");
    let issuer = match mode {
        Mode::BadIssuer => "https://other.example.com".to_owned(),
        _ => state.issuer.clone(),
    };
    let audience = match mode {
        Mode::BadAudience => "other-client".to_owned(),
        _ => CLIENT_ID.to_owned(),
    };
    let exp = match mode {
        Mode::Expired => chrono::Utc::now() - ChronoDuration::hours(1),
        _ => chrono::Utc::now() + ChronoDuration::hours(1),
    };
    let token_nonce = match mode {
        Mode::BadNonce => "wrong-nonce".to_owned(),
        _ => nonce,
    };
    let jwt = sign_id_token(
        &state.signing_key,
        &issuer,
        &audience,
        exp,
        &token_nonce,
        &subject,
        &groups,
    );
    let jwt = match mode {
        Mode::BadSignature => corrupt_jwt(&jwt),
        _ => jwt,
    };
    Json(
        json!({ "access_token": "access-token", "id_token": jwt, "token_type": "Bearer", "expires_in": 3600 }),
    )
}

/// Signs an ID token.
pub(crate) fn sign_id_token(
    signing_key: &CoreRsaPrivateSigningKey,
    issuer: &str,
    audience: &str,
    exp: chrono::DateTime<chrono::Utc>,
    nonce: &str,
    sub: &str,
    groups: &[String],
) -> String {
    use nephos_api::auth::oidc::group_claims::GroupClaims;
    use openidconnect::core::{CoreJweContentEncryptionAlgorithm, CoreJwsSigningAlgorithm};
    use openidconnect::{Audience, IdToken, IdTokenClaims, IssuerUrl, Nonce, SubjectIdentifier};

    let issuer = IssuerUrl::new(issuer.to_owned()).expect("issuer");
    let standard_claims: openidconnect::StandardClaims<openidconnect::core::CoreGenderClaim> =
        openidconnect::StandardClaims::new(SubjectIdentifier::new(sub.to_owned()));
    let mut claims_map = std::collections::BTreeMap::new();
    if !groups.is_empty() {
        claims_map.insert(
            GROUPS_CLAIM.to_owned(),
            serde_json::Value::Array(
                groups
                    .iter()
                    .map(|g| serde_json::Value::String(g.clone()))
                    .collect(),
            ),
        );
    }
    let claims = IdTokenClaims::new(
        issuer,
        vec![Audience::new(audience.to_owned())],
        exp,
        chrono::Utc::now(),
        standard_claims,
        GroupClaims { claims: claims_map },
    )
    .set_nonce(Some(Nonce::new(nonce.to_owned())));

    let id_token: openidconnect::IdToken<
        GroupClaims,
        openidconnect::core::CoreGenderClaim,
        CoreJweContentEncryptionAlgorithm,
        CoreJwsSigningAlgorithm,
    > = IdToken::new(
        claims,
        signing_key,
        CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256,
        None,
        None,
    )
    .expect("sign");
    id_token.to_string()
}

/// Corrupts a JWT's signature so verification fails.
pub(crate) fn corrupt_jwt(jwt: &str) -> String {
    let parts: Vec<&str> = jwt.split('.').collect();
    let mut sig = URL_SAFE_NO_PAD.decode(parts[2]).expect("sig");
    sig[0] ^= 0x01;
    format!("{}.{}.{}", parts[0], parts[1], URL_SAFE_NO_PAD.encode(sig))
}

/// Runs the full authorize + code exchange + callback.
pub(crate) async fn oidc_sign_in(
    api: &Api,
    mock: &MockIdp,
    subject: &str,
    groups: &[&str],
    mode: Mode,
) -> TestResponse {
    let redirect = api.authorize_redirect().await;
    let state = query_param(&redirect, "state");
    let nonce = query_param(&redirect, "nonce");
    let redirect_uri = query_param(&redirect, "redirect_uri");
    let code = mock
        .auth_code(&state, &nonce, &redirect_uri, subject, groups, mode)
        .await;
    api.callback(&code, &state).await
}
