//! Cloudflare token and zone requests against a loopback HTTP fixture.

use axum::extract::Query;
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::get;
use axum::{Json, Router};
use cf_client::{CfClient, Error};
use serde_json::{Value, json};
use std::collections::HashMap;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

const TOKEN: &str = "fixture-only-token";
const VERIFY_PATH: &str = "/client/v4/user/tokens/verify";
const ZONES_PATH: &str = "/client/v4/zones";

struct Fixture {
    client: CfClient,
    task: JoinHandle<()>,
}

impl Fixture {
    async fn start(app: Router) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/client/v4", listener.local_addr().unwrap());
        let client = CfClient::with_base_url(&base, TOKEN).unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { client, task }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn token_response(status: &str) -> Json<Value> {
    Json(json!({"success": true, "errors": [], "result": {"status": status}}))
}

#[tokio::test]
async fn verify_token_accepts_active() {
    let fixture = Fixture::start(
        Router::new().route(VERIFY_PATH, get(|| async { token_response("active") })),
    )
    .await;
    fixture.client.verify_token().await.unwrap();
}

#[tokio::test]
async fn verify_token_rejects_inactive() {
    let fixture = Fixture::start(
        Router::new().route(VERIFY_PATH, get(|| async { token_response("expired") })),
    )
    .await;
    assert!(matches!(
        fixture.client.verify_token().await,
        Err(Error::Config(message)) if message == "API token is not active"
    ));
}

#[tokio::test]
async fn api_error_carries_code_and_message() {
    let fixture = Fixture::start(Router::new().route(
        VERIFY_PATH,
        get(|| async {
            Json(json!({
                "success": false,
                "errors": [
                    {"code": 1000, "message": format!("invalid token {TOKEN}")},
                    {"code": 1001, "message": "second error"}
                ],
                "result": null
            }))
        }),
    ))
    .await;
    let error = fixture.client.verify_token().await.unwrap_err();
    assert!(!error.to_string().contains(TOKEN));
    assert!(!format!("{error:?}").contains(TOKEN));
    assert!(matches!(
        error,
        Error::Api { status: 200, code: 1000, message } if message == "invalid token <redacted>"
    ));
}

#[tokio::test]
async fn list_zones_follows_pages() {
    let fixture = Fixture::start(Router::new().route(
        ZONES_PATH,
        get(|Query(query): Query<HashMap<String, String>>| async move {
            assert_eq!(query.get("account.id").unwrap(), "account+fixture");
            assert_eq!(query.get("per_page").unwrap(), "50");
            let page = query.get("page").unwrap().parse::<u32>().unwrap();
            assert!((1..=2).contains(&page));

            Json(json!({
                "success": true,
                "errors": [],
                "result": [{
                    "id": format!("zone-{page}"),
                    "name": format!("zone-{page}.example.com"),
                    "status": if page == 1 { "active" } else { "pending" },
                }],
                "result_info": {"total_pages": 2}
            }))
        }),
    ))
    .await;
    let zones = fixture.client.list_zones("account+fixture").await.unwrap();
    assert_eq!(zones.len(), 2);
    assert_eq!(zones[0].id, "zone-1");
    assert_eq!(zones[0].name, "zone-1.example.com");
    assert_eq!(zones[0].status, "active");
    assert_eq!(zones[1].id, "zone-2");
    assert_eq!(zones[1].name, "zone-2.example.com");
    assert_eq!(zones[1].status, "pending");
}

#[tokio::test]
async fn sends_bearer_token() {
    let fixture = Fixture::start(
        Router::new()
            .route(
                VERIFY_PATH,
                get(|headers: HeaderMap| async move {
                    assert_eq!(headers[header::AUTHORIZATION], format!("Bearer {TOKEN}"));
                    token_response("active")
                }),
            )
            .route(
                ZONES_PATH,
                get(|headers: HeaderMap| async move {
                    assert_eq!(headers[header::AUTHORIZATION], format!("Bearer {TOKEN}"));
                    Json(json!({"success": true, "result": []}))
                }),
            ),
    )
    .await;
    fixture.client.verify_token().await.unwrap();
    assert!(
        fixture
            .client
            .list_zones("account-fixture")
            .await
            .unwrap()
            .is_empty()
    );
}

#[test]
fn debug_redacts_token() {
    let client = CfClient::new(TOKEN).unwrap();
    let debug = format!("{client:?}");
    assert!(debug.contains("token: \"<redacted>\""));
    assert!(!debug.contains(TOKEN));
}

#[tokio::test]
async fn non_json_http_failure_keeps_status() {
    let fixture = Fixture::start(Router::new().route(
        VERIFY_PATH,
        get(|| async { (StatusCode::BAD_GATEWAY, TOKEN) }),
    ))
    .await;
    let error = fixture.client.verify_token().await.unwrap_err();
    assert!(!error.to_string().contains(TOKEN));
    assert!(matches!(
        error,
        Error::Api {
            status: 502,
            code: 0,
            ..
        }
    ));
}
