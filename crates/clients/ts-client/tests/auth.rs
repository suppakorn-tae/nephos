//! Exercise Tailscale authentication and connection checks against a local fake.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::{Json, Router};
use serde_json::{Value, json};
use ts_client::{Error, TsClient};

const CLIENT_ID: &str = "fake-client";
const SECRET: &str = "fake &+= secret";
const TOKEN: &str = "fixture-token";

#[derive(Clone)]
struct Request {
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
}

type Reply = (StatusCode, Value);

struct Script {
    requests: Vec<Request>,
    tokens: VecDeque<Reply>,
    devices: VecDeque<Reply>,
}

struct Fake {
    base: String,
    script: Arc<Mutex<Script>>,
}

impl Fake {
    async fn start(tokens: Vec<Reply>, devices: Vec<Reply>) -> Self {
        let script = Arc::new(Mutex::new(Script {
            requests: Vec::new(),
            tokens: tokens.into(),
            devices: devices.into(),
        }));
        let app = Router::new().fallback(handler).with_state(script.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/api/v2/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { base, script }
    }

    fn client(&self, tailnet: &str) -> TsClient {
        TsClient::with_base_url(&self.base, tailnet, CLIENT_ID, SECRET).unwrap()
    }

    fn requests(&self, method: Method) -> Vec<Request> {
        self.script
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|req| req.method == method)
            .cloned()
            .collect()
    }
}

async fn handler(
    State(script): State<Arc<Mutex<Script>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    let mut script = script.lock().unwrap();
    script.requests.push(Request {
        method: method.clone(),
        uri: uri.clone(),
        headers,
        body,
    });
    let answer = match (method, uri.path()) {
        (Method::POST, "/api/v2/oauth/token") => script.tokens.pop_front(),
        (Method::GET, path) if path.starts_with("/api/v2/tailnet/") => script.devices.pop_front(),
        _ => None,
    };
    let (status, value) = answer.unwrap_or((StatusCode::INTERNAL_SERVER_ERROR, Value::Null));
    (status, Json(value))
}

fn token(value: &str, expires_in: i64) -> Reply {
    (
        StatusCode::OK,
        json!({"access_token": value, "expires_in": expires_in, "token_type": "Bearer"}),
    )
}

fn devices() -> Reply {
    (StatusCode::OK, json!({"devices": []}))
}

#[tokio::test]
async fn token_is_fetched_once_and_cached() {
    let fake = Fake::start(vec![token(TOKEN, 3600)], vec![devices(); 3]).await;
    let client = fake.client("-");
    let clone = client.clone();
    let (first, second) = tokio::join!(client.check(), clone.check());
    first.unwrap();
    second.unwrap();
    client.check().await.unwrap();

    let token_requests = fake.requests(Method::POST);
    assert_eq!(token_requests.len(), 1);
    assert_eq!(
        token_requests[0].headers[header::CONTENT_TYPE],
        "application/x-www-form-urlencoded"
    );
    let form: std::collections::HashMap<_, _> =
        url::form_urlencoded::parse(&token_requests[0].body).collect();
    assert_eq!(form.len(), 3);
    assert_eq!(form["client_id"], CLIENT_ID);
    assert_eq!(form["client_secret"], SECRET);
    assert_eq!(form["grant_type"], "client_credentials");
    let requests = fake.requests(Method::GET);
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|req| {
        req.uri.path() == "/api/v2/tailnet/-/devices"
            && req.headers[header::AUTHORIZATION] == format!("Bearer {TOKEN}")
    }));
}

#[tokio::test]
async fn token_refetched_after_401() {
    let rejected = (StatusCode::UNAUTHORIZED, json!({"message": "expired"}));
    let fake = Fake::start(
        vec![token(TOKEN, 3600), token("refreshed-token", 3600)],
        vec![rejected, devices(), devices()],
    )
    .await;
    let client = fake.client("-");
    client.check().await.unwrap();
    client.check().await.unwrap();

    let requests = fake.requests(Method::GET);
    assert_eq!(fake.requests(Method::POST).len(), 2);
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[0].headers[header::AUTHORIZATION],
        format!("Bearer {TOKEN}")
    );
    assert_eq!(
        requests[1].headers[header::AUTHORIZATION],
        "Bearer refreshed-token"
    );
    assert_eq!(
        requests[2].headers[header::AUTHORIZATION],
        "Bearer refreshed-token"
    );
}

#[tokio::test]
async fn check_lists_devices() {
    let fake = Fake::start(vec![token(TOKEN, 3600)], vec![devices()]).await;
    fake.client("a/b %?#é").check().await.unwrap();

    let requests = fake.requests(Method::GET);
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].uri.path(),
        "/api/v2/tailnet/a%2Fb%20%25%3F%23%C3%A9/devices"
    );
    assert_eq!(requests[0].uri.query(), Some("fields=default"));
}

#[tokio::test]
async fn api_error_has_status() {
    let fake = Fake::start(
        vec![token(TOKEN, 3600)],
        vec![(
            StatusCode::FORBIDDEN,
            json!({"message": format!("{SECRET} {TOKEN}")}),
        )],
    )
    .await;
    let error = fake.client("-").check().await.unwrap_err();
    assert!(matches!(&error, Error::Api { status: 403, .. }));
    assert!(!format!("{error:?} {error}").contains(SECRET));
    assert!(!format!("{error:?} {error}").contains(TOKEN));
    assert_eq!(fake.requests(Method::POST).len(), 1);
    assert_eq!(fake.requests(Method::GET).len(), 1);
}

#[tokio::test]
async fn debug_redacts_secret() {
    let fake = Fake::start(vec![token(TOKEN, 3600)], vec![devices()]).await;
    let client = fake.client("-");
    client.check().await.unwrap();
    let debug = format!("{client:#?}");
    for secret in [CLIENT_ID, SECRET, TOKEN] {
        assert!(!debug.contains(secret));
    }
}

#[tokio::test]
async fn token_inside_refresh_window_is_fetched_again() {
    let fake = Fake::start(vec![token(TOKEN, 60); 2], vec![devices(); 2]).await;
    let client = fake.client("-");
    client.check().await.unwrap();
    client.check().await.unwrap();
    assert_eq!(fake.requests(Method::POST).len(), 2);
}

#[tokio::test]
async fn check_retries_only_once() {
    let fake = Fake::start(
        vec![token(TOKEN, 3600), token("refreshed-token", 3600)],
        vec![(StatusCode::UNAUTHORIZED, Value::Null); 2],
    )
    .await;
    let error = fake.client("-").check().await.unwrap_err();
    assert!(matches!(error, Error::Api { status: 401, .. }));
    assert_eq!(fake.requests(Method::POST).len(), 2);
    assert_eq!(fake.requests(Method::GET).len(), 2);
}
