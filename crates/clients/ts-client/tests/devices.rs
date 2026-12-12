//! Exercise Tailscale device calls against a local HTTP fixture.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::{Json, Router};
use serde_json::{Value, json};
use ts_client::{Error, TsClient};

type Reply = (StatusCode, Value);

#[derive(Debug)]
struct Request {
    method: Method,
    uri: Uri,
    bearer: String,
    body: Bytes,
}

struct Script {
    token_requests: usize,
    device_requests: Vec<Request>,
    replies: VecDeque<Reply>,
}

struct Fake {
    client: TsClient,
    script: Arc<Mutex<Script>>,
}

impl Fake {
    async fn start(tailnet: &str, replies: Vec<Reply>) -> Self {
        let script = Arc::new(Mutex::new(Script {
            token_requests: 0,
            device_requests: Vec::new(),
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
    let mut script = script.lock().unwrap();
    if method == Method::POST && uri.path() == "/api/v2/oauth/token" {
        script.token_requests += 1;
        return (
            StatusCode::OK,
            Json(json!({
                "access_token": format!("fixture-token-{}", script.token_requests),
                "expires_in": 3600,
            })),
        );
    }

    script.device_requests.push(Request {
        method,
        uri,
        bearer: headers[header::AUTHORIZATION].to_str().unwrap().to_owned(),
        body,
    });
    let (status, value) = script.replies.pop_front().unwrap();
    (status, Json(value))
}

fn devices() -> Reply {
    (
        StatusCode::OK,
        json!({ "devices": [
            {"nodeId": "n-unrelated", "hostname": "example-other", "addresses": []},
            {
                "id": "1234",
                "nodeId": "n-fixture",
                "hostname": "example",
                "addresses": ["100.64.0.5"],
                "tags": ["tag:nephos"],
            },
        ] }),
    )
}

#[tokio::test]
async fn find_by_hostname() {
    let fake = Fake::start("example/tail net", vec![devices()]).await;
    let found = fake
        .client
        .find_device_by_hostname("example")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.id, "n-fixture");
    assert_eq!(found.hostname, "example");
    assert_eq!(found.addresses, ["100.64.0.5"]);
    assert_eq!(found.tags, ["tag:nephos"]);

    let script = fake.script.lock().unwrap();
    let [request] = script.device_requests.as_slice() else {
        panic!("expected one list request")
    };
    assert_eq!(request.method, Method::GET);
    assert_eq!(
        request.uri.path(),
        "/api/v2/tailnet/example%2Ftail%20net/devices"
    );
    assert_eq!(request.uri.query(), Some("fields=all"));
    assert_eq!(request.bearer, "Bearer fixture-token-1");
}

#[tokio::test]
async fn find_returns_none() {
    let fake = Fake::start("-", vec![devices()]).await;
    assert!(
        fake.client
            .find_device_by_hostname("exam")
            .await
            .unwrap()
            .is_none()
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
        fake.client.delete_device("n/a?#").await.unwrap();
    }
    let script = fake.script.lock().unwrap();
    assert_eq!(script.token_requests, 1);
    assert_eq!(script.device_requests.len(), 2);
    assert!(script.device_requests.iter().all(|request| {
        request.method == Method::DELETE && request.uri.path() == "/api/v2/device/n%2Fa%3F%23"
    }));
}

#[tokio::test]
async fn set_routes_sends_exact_list() {
    let fake = Fake::start("-", vec![(StatusCode::OK, Value::Null); 2]).await;
    let routes = ["10.10.40.0/24".to_owned(), "10.10.41.0/24".to_owned()];
    fake.client.set_routes("n-fixture", &routes).await.unwrap();
    fake.client.set_routes("n-fixture", &[]).await.unwrap();

    let script = fake.script.lock().unwrap();
    assert_eq!(script.device_requests.len(), 2);
    for (request, expected) in script
        .device_requests
        .iter()
        .zip([json!({"routes": routes}), json!({"routes": []})])
    {
        assert_eq!(request.method, Method::POST);
        assert_eq!(request.uri.path(), "/api/v2/device/n-fixture/routes");
        assert_eq!(
            serde_json::from_slice::<Value>(&request.body).unwrap(),
            expected
        );
    }
}

#[tokio::test]
async fn a_401_retries_with_new_token_and_errors_hide_the_response() {
    let fake = Fake::start(
        "-",
        vec![
            (StatusCode::UNAUTHORIZED, Value::Null),
            (
                StatusCode::FORBIDDEN,
                json!({"message": "test-secret fixture-token-2"}),
            ),
        ],
    )
    .await;
    let error = fake.client.set_routes("n-fixture", &[]).await.unwrap_err();
    assert!(matches!(&error, Error::Api { status: 403, .. }));
    assert!(!format!("{error} {error:?}").contains("test-secret"));
    assert!(!format!("{error} {error:?}").contains("fixture-token-2"));

    let script = fake.script.lock().unwrap();
    assert_eq!(script.token_requests, 2);
    let [first, second] = script.device_requests.as_slice() else {
        panic!("expected one retry")
    };
    assert_eq!(first.bearer, "Bearer fixture-token-1");
    assert_eq!(second.bearer, "Bearer fixture-token-2");
    assert_eq!(first.body, second.body);
}

#[tokio::test]
async fn ambiguous_device_path_segments_are_rejected_without_a_request() {
    let fake = Fake::start("-", vec![]).await;
    for invalid in ["", ".", ".."] {
        assert!(matches!(
            fake.client.delete_device(invalid).await,
            Err(Error::Config(_))
        ));
        assert!(matches!(
            fake.client.set_routes(invalid, &[]).await,
            Err(Error::Config(_))
        ));
    }
    assert_eq!(fake.script.lock().unwrap().token_requests, 0);
}
