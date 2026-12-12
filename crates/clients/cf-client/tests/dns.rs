//! Cloudflare DNS record requests against a loopback HTTP fixture.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use cf_client::{CfClient, DnsRecord};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

const ZONE_ID: &str = "zone-fixture";
const RECORD_ID: &str = "record-fixture";
const OWNER: &str = "nephos-route:route-fixture";
const TUNNEL_ID: &str = "tunnel-fixture";
const HOSTNAME: &str = "app.example.com";
const TARGET: &str = "tunnel-fixture.cfargotunnel.com";
const RECORDS_PATH: &str = "/client/v4/zones/zone-fixture/dns_records";
const RECORD_PATH: &str = "/client/v4/zones/zone-fixture/dns_records/record-fixture";

struct Fixture {
    client: CfClient,
    task: JoinHandle<()>,
}

impl Fixture {
    async fn start(app: Router) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/client/v4", listener.local_addr().unwrap());
        let client = CfClient::with_base_url(&base, "fixture-only-api-token").unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { client, task }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn success(result: Value) -> Json<Value> {
    Json(json!({"success": true, "result": result}))
}

fn record_json() -> Value {
    json!({"id": RECORD_ID, "name": HOSTNAME, "content": TARGET, "proxied": true})
}

fn expected_record() -> DnsRecord {
    DnsRecord {
        id: RECORD_ID.into(),
        name: HOSTNAME.into(),
        content: TARGET.into(),
        proxied: true,
        comment: None,
    }
}

#[tokio::test]
async fn create_points_at_cfargotunnel_and_is_proxied() {
    let fixture = Fixture::start(Router::new().route(
        RECORDS_PATH,
        post(|Json(body): Json<Value>| async move {
            assert_eq!(
                body,
                json!({
                    "type": "CNAME", "name": HOSTNAME, "content": TARGET,
                    "proxied": true, "comment": OWNER
                })
            );
            let mut record = record_json();
            record["comment"] = json!(OWNER);
            success(record)
        }),
    ))
    .await;
    let record = fixture
        .client
        .create_tunnel_cname_with_comment(ZONE_ID, HOSTNAME, TUNNEL_ID, OWNER)
        .await
        .unwrap();
    assert_eq!(
        record,
        DnsRecord {
            comment: Some(OWNER.into()),
            ..expected_record()
        }
    );
}

#[tokio::test]
async fn find_returns_existing_record() {
    let fixture = Fixture::start(Router::new().route(
        RECORDS_PATH,
        get(|Query(query): Query<HashMap<String, String>>| async move {
            assert_eq!(
                query,
                HashMap::from([
                    ("type".into(), "CNAME".into()),
                    ("name".into(), HOSTNAME.into())
                ])
            );
            success(json!([record_json()]))
        }),
    ))
    .await;
    let record = fixture.client.find_cname(ZONE_ID, HOSTNAME).await.unwrap();
    assert_eq!(record, Some(expected_record()));
}

#[tokio::test]
async fn delete_is_ok_when_gone() {
    let requests = Arc::new(AtomicUsize::new(0));
    let fixture = Fixture::start(
        Router::new()
            .route(
                RECORD_PATH,
                delete(|State(requests): State<Arc<AtomicUsize>>| async move {
                    if requests.fetch_add(1, Ordering::Relaxed) == 0 {
                        (StatusCode::OK, success(json!({"id": RECORD_ID})))
                    } else {
                        (StatusCode::NOT_FOUND, Json(json!({"success": false})))
                    }
                }),
            )
            .with_state(requests.clone()),
    )
    .await;
    fixture
        .client
        .delete_dns_record(ZONE_ID, RECORD_ID)
        .await
        .unwrap();
    fixture
        .client
        .delete_dns_record(ZONE_ID, RECORD_ID)
        .await
        .unwrap();
    assert_eq!(requests.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn list_cnames_visits_all_pages_and_requires_pagination() {
    let fixture = Fixture::start(Router::new().route(RECORDS_PATH, get(|Query(query): Query<HashMap<String, String>>| async move {
        assert_eq!(query.get("type").map(String::as_str), Some("CNAME"));
        let page = query.get("page").unwrap();
        Json(json!({"success": true, "result": [record_json()], "result_info": {"total_pages": 2, "page": page}}))
    }))).await;
    assert_eq!(fixture.client.list_cnames(ZONE_ID).await.unwrap().len(), 2);
    let fixture =
        Fixture::start(Router::new().route(RECORDS_PATH, get(|| async { success(json!([])) })))
            .await;
    assert!(fixture.client.list_cnames(ZONE_ID).await.is_err());
}
