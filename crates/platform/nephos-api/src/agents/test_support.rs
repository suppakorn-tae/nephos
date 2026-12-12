//! Test support for the agent routes: a running router over a fresh database.
//!
//! Each server starts its own database and returns `None` when no test
//! PostgreSQL is reachable (the harness prints why).

use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::{Next, from_fn};
use axum::response::Response;
use nephos_store::{Database, TestDatabase};
use serde_json::{Value, json};
use tower::ServiceExt as _;
use uuid::Uuid;

use super::{AgentCa, CaError, ClientCertFingerprint, IssuedCertificate};
use crate::AppState;

/// The session cookie name, copied from `auth::session` so tests can set it.
const COOKIE: &str = "__Host-nephos";

struct FakeCa;

#[async_trait]
impl AgentCa for FakeCa {
    async fn sign(&self, _csr: &str, hostname: &str) -> Result<IssuedCertificate, CaError> {
        Ok(IssuedCertificate {
            certificate_pem: format!("CERT-FOR-{hostname}"),
            ca_certificate_pem: "CA".into(),
            fingerprint: format!("fp-{hostname}"),
        })
    }
}

/// Stands in for the TLS layer: a request with `x-test-fingerprint` has a
/// "verified" certificate.
async fn fake_tls(mut request: Request, next: Next) -> Response {
    if let Some(fp) = request.headers().get("x-test-fingerprint") {
        let fp = ClientCertFingerprint(fp.to_str().unwrap_or_default().to_owned());
        request.extensions_mut().insert(fp);
    }
    next.run(request).await
}

pub(super) struct Server {
    pub(super) app: axum::Router,
    pub(super) pool: sqlx::PgPool,
    _db: TestDatabase,
}

impl Server {
    pub(super) async fn start(with_ca: bool) -> Option<Self> {
        Self::start_with_tailscale(with_ca, None).await
    }

    pub(super) async fn start_with_tailscale(
        with_ca: bool,
        api_base: Option<String>,
    ) -> Option<Self> {
        let db = TestDatabase::new().await.ok()?;
        let database = Database::connect(db.url()).await.ok()?;
        let pool = database.pool().clone();
        let mut state = AppState::new(database).with_secrets_for_test(Some(test_secrets()));
        if let Some(base) = api_base {
            state.tailscale_api_base = Some(base);
        }
        state.public_url = Some("https://cloud.example.com".into());
        state.agent_url = "https://cloud.example.com:8443".to_string();
        if with_ca {
            state = state.with_agent_ca(Arc::new(FakeCa));
        }
        let app = crate::router(state).layer(from_fn(fake_tls));
        Some(Self { app, pool, _db: db })
    }

    /// Runs a request and returns the status, the response headers and the
    /// decoded JSON body (`null` when the body is not JSON).
    pub(super) async fn response(
        &self,
        method: Method,
        path: &str,
        fingerprint: Option<&str>,
        cookie: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(fp) = fingerprint {
            builder = builder.header("x-test-fingerprint", fp);
        }
        if let Some(cookie) = cookie {
            builder = builder.header(header::COOKIE, format!("{COOKIE}={cookie}"));
        }
        let body = match body {
            Some(value) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(serde_json::to_vec(&value).unwrap())
            }
            None => Body::empty(),
        };
        let response = self
            .app
            .clone()
            .oneshot(builder.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            headers,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    pub(super) async fn call(
        &self,
        method: Method,
        path: &str,
        fingerprint: Option<&str>,
        cookie: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let (status, _, body) = self.response(method, path, fingerprint, cookie, body).await;
        (status, body)
    }

    /// Inserts a host directly into the database and returns its id.
    pub(super) async fn add_host(&self, name: &str) -> Uuid {
        sqlx::query_scalar(
            "insert into hosts (name, pve_node, cpu_threads, memory_mib, config_version) \
             values ($1, $1, 8, 32768, 4) returning id",
        )
        .bind(name)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }
}

/// The enrolment request body for `POST /api/agent/v1/enrol`.
pub(super) fn enrol_body(token: &str, host: &str) -> Value {
    json!({
        "protocol_version": {"major": 1, "minor": 0},
        "token": token,
        "hostname": host,
        "pve_node": host,
        "agent_version": "0.0.0",
        "certificate_signing_request_pem": "CSR"
    })
}

/// Extracts the session cookie value from a `Set-Cookie` header.
pub(super) fn session_cookie(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::SET_COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .next()?
        .strip_prefix("__Host-nephos=")
        .map(str::to_owned)
}

/// Fixed test-only encryption key.
pub(super) fn test_secrets() -> nephos_store::secrets::SecretStore {
    nephos_store::secrets::SecretStore::from_json(br#"{"version":1,"active_key_id":"test","keys":{"test":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}}"#).unwrap()
}
