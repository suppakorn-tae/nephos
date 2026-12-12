//! Exercise Tailscale auth key calls against a local HTTP fixture.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::{Json, Router};
use serde_json::{Value, json};
use time::{UtcOffset, macros::datetime};
use ts_client::{AuthKey, TsClient};

const KEY: &str = "fixture-auth-key";
type Reply = (StatusCode, Value);

struct Request {
    method: Method,
    uri: Uri,
    bearer: String,
    body: Bytes,
}

struct Script {
    requests: Vec<Request>,
    replies: VecDeque<Reply>,
}

struct Fake {
    client: TsClient,
    script: Arc<Mutex<Script>>,
}

impl Fake {
    async fn start(tailnet: &str, replies: Vec<Reply>) -> Self {
        let script = Arc::new(Mutex::new(Script {
            requests: Vec::new(),
            replies: replies.into(),
        }));
        let app = Router::new().fallback(handler).with_state(script.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/api/v2/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = TsClient::with_base_url(&base, tailnet, "test-client", "test-secret").unwrap();
        Self { client, script }
    }
}

async fn handler(
    State(script): State<Arc<Mutex<Script>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    if method == Method::POST && uri.path() == "/api/v2/oauth/token" {
        return (
            StatusCode::OK,
            Json(json!({"access_token": "fixture-token", "expires_in": 3600})),
        );
    }

    let mut script = script.lock().unwrap();
    script.requests.push(Request {
        method,
        uri,
        bearer: headers[header::AUTHORIZATION].to_str().unwrap().to_owned(),
        body,
    });
    let (status, value) = script.replies.pop_front().unwrap();
    (status, Json(value))
}

#[tokio::test]
async fn key_is_one_time_preauthorized_and_tagged() {
    let fake = Fake::start(
        "example/tail net",
        vec![(
            StatusCode::CREATED,
            json!({"id": "key-fixture", "key": KEY, "expires": "2026-12-10T13:00:00+07:00"}),
        )],
    )
    .await;
    let key = fake.client.create_auth_key("tag:nephos").await.unwrap();
    assert_eq!(key.id, "key-fixture");
    assert_eq!(key.key, KEY);
    assert_eq!(key.expires, datetime!(2026-12-10 06:00 UTC));
    assert_eq!(key.expires.offset(), UtcOffset::UTC);

    let script = fake.script.lock().unwrap();
    let [request] = script.requests.as_slice() else {
        panic!("expected one key creation request")
    };
    assert_eq!(request.method, Method::POST);
    assert_eq!(
        request.uri.path(),
        "/api/v2/tailnet/example%2Ftail%20net/keys"
    );
    assert_eq!(request.bearer, "Bearer fixture-token");
    assert_eq!(
        serde_json::from_slice::<Value>(&request.body).unwrap(),
        json!({
            "capabilities": {"devices": {"create": {
                "reusable": false,
                "ephemeral": false,
                "preauthorized": true,
                "tags": ["tag:nephos"],
            }}},
            "expirySeconds": 3600,
            "description": "nephos",
        })
    );
}

#[tokio::test]
async fn delete_is_ok_when_gone() {
    let fake = Fake::start(
        "-",
        vec![
            (StatusCode::NO_CONTENT, Value::Null),
            (StatusCode::NOT_FOUND, Value::Null),
        ],
    )
    .await;
    for _ in 0..2 {
        fake.client.delete_auth_key("key/a?#").await.unwrap();
    }

    let script = fake.script.lock().unwrap();
    assert_eq!(script.requests.len(), 2);
    for request in &script.requests {
        assert_eq!(request.method, Method::DELETE);
        assert_eq!(request.uri.path(), "/api/v2/tailnet/-/keys/key%2Fa%3F%23");
        assert_eq!(request.bearer, "Bearer fixture-token");
        assert!(request.body.is_empty());
    }
}

#[test]
fn debug_redacts_key() {
    let key = AuthKey {
        id: "key-fixture".into(),
        key: KEY.into(),
        expires: datetime!(2026-12-10 06:00 UTC),
    };
    let debug = format!("{key:?}");
    assert!(debug.contains("key-fixture"));
    assert!(debug.contains("[redacted]"));
    assert!(!debug.contains(KEY));
}

#[tokio::test]
async fn finds_an_exact_description_from_key_metadata() {
    let description = "nephos-tsnode-unique-attempt";
    let fake = Fake::start(
        "-",
        vec![
            (
                StatusCode::OK,
                json!({"keys":[{"id":"gone"},{"id":"other"},{"id":"match"}]}),
            ),
            (StatusCode::NOT_FOUND, Value::Null),
            (StatusCode::OK, json!({"description":"nephos-tsnode-other"})),
            (StatusCode::OK, json!({"description":description})),
        ],
    )
    .await;
    assert_eq!(
        fake.client
            .find_auth_key_by_description(description)
            .await
            .unwrap()
            .as_deref(),
        Some("match")
    );
    let script = fake.script.lock().unwrap();
    assert!(
        script
            .requests
            .iter()
            .all(|request| request.method == Method::GET)
    );
    assert_eq!(
        script
            .requests
            .iter()
            .map(|request| request.uri.path())
            .collect::<Vec<_>>(),
        [
            "/api/v2/tailnet/-/keys",
            "/api/v2/tailnet/-/keys/gone",
            "/api/v2/tailnet/-/keys/other",
            "/api/v2/tailnet/-/keys/match",
        ]
    );
}

#[tokio::test]
async fn named_key_creation_is_never_replayed_after_401() {
    let fake = Fake::start("-", vec![(StatusCode::UNAUTHORIZED, Value::Null)]).await;
    let error = fake
        .client
        .create_auth_key_with_description("tag:nephos", "nephos-tsnode-unique-attempt")
        .await
        .unwrap_err();
    assert!(matches!(error, ts_client::Error::Api { status: 401, .. }));
    assert_eq!(fake.script.lock().unwrap().requests.len(), 1);
}
