//! Cloudflare tunnel requests against a loopback HTTP fixture.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use cf_client::{CfClient, Error, Ingress, Tunnel};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

const ACCOUNT: &str = "account-fixture";
const ID: &str = "tunnel-fixture";
const NAME: &str = "nephos+fixture";
const TUNNELS: &str = "/client/v4/accounts/account-fixture/cfd_tunnel";
const TUNNEL: &str = "/client/v4/accounts/account-fixture/cfd_tunnel/tunnel-fixture";
const TOKEN: &str = "/client/v4/accounts/account-fixture/cfd_tunnel/tunnel-fixture/token";
const CONFIG: &str = "/client/v4/accounts/account-fixture/cfd_tunnel/tunnel-fixture/configurations";
const CONNECTIONS: &str =
    "/client/v4/accounts/account-fixture/cfd_tunnel/tunnel-fixture/connections";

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

#[tokio::test]
async fn create_sends_config_src_cloudflare() {
    let fixture = Fixture::start(Router::new().route(
        TUNNELS,
        post(|Json(body): Json<Value>| async move {
            assert_eq!(body, json!({"name": NAME, "config_src": "cloudflare"}));
            success(json!({"id": ID, "name": NAME}))
        }),
    ))
    .await;
    assert_eq!(
        fixture.client.create_tunnel(ACCOUNT, NAME).await.unwrap(),
        Tunnel {
            id: ID.into(),
            name: NAME.into()
        }
    );
}

#[tokio::test]
async fn find_returns_none_when_empty() {
    let fixture = Fixture::start(Router::new().route(
        TUNNELS,
        get(|Query(query): Query<HashMap<String, String>>| async move {
            assert_eq!(
                query,
                HashMap::from([
                    ("name".into(), NAME.into()),
                    ("is_deleted".into(), "false".into())
                ])
            );
            success(json!([]))
        }),
    ))
    .await;
    assert_eq!(
        fixture.client.find_tunnel(ACCOUNT, NAME).await.unwrap(),
        None
    );
}

#[tokio::test]
async fn find_returns_first_match() {
    let fixture = Fixture::start(Router::new().route(
        TUNNELS,
        get(|| async {
            success(json!([
                {"id": ID, "name": NAME},
                {"id": "second-fixture", "name": NAME}
            ]))
        }),
    ))
    .await;
    assert_eq!(
        fixture.client.find_tunnel(ACCOUNT, NAME).await.unwrap(),
        Some(Tunnel {
            id: ID.into(),
            name: NAME.into()
        })
    );
}

#[tokio::test]
async fn token_is_returned() {
    const CONNECTOR_TOKEN: &str = "fixture-only-connector-token";
    let fixture = Fixture::start(
        Router::new().route(TOKEN, get(|| async { success(json!(CONNECTOR_TOKEN)) })),
    )
    .await;
    assert_eq!(
        fixture.client.tunnel_token(ACCOUNT, ID).await.unwrap(),
        CONNECTOR_TOKEN
    );
}

#[tokio::test]
async fn ingress_ends_with_404_catch_all() {
    let fixture = Fixture::start(Router::new().route(
        CONFIG,
        put(|Json(body): Json<Value>| async move {
            assert_eq!(
                body,
                json!({"config": {"ingress": [
                    {"hostname": "app.example.com", "service": "http://172.16.4.10:8080"},
                    {"hostname": "other.example.com", "service": "http://172.16.4.20:8080"},
                    {"service": "http_status:404"}
                ]}})
            );
            success(json!({"version": 1}))
        }),
    ))
    .await;
    let rules = [
        Ingress {
            hostname: "app.example.com".into(),
            service: "http://172.16.4.10:8080".into(),
        },
        Ingress {
            hostname: "other.example.com".into(),
            service: "http://172.16.4.20:8080".into(),
        },
    ];
    fixture
        .client
        .put_ingress(ACCOUNT, ID, &rules)
        .await
        .unwrap();
}

#[tokio::test]
async fn delete_is_ok_when_already_gone() {
    type Requests = Arc<Mutex<Vec<&'static str>>>;
    let requests = Requests::default();
    let fixture = Fixture::start(
        Router::new()
            .route(
                CONNECTIONS,
                delete(|State(requests): State<Requests>| async move {
                    requests.lock().unwrap().push(CONNECTIONS);
                    (StatusCode::NOT_FOUND, "already gone")
                }),
            )
            .route(
                TUNNEL,
                delete(|State(requests): State<Requests>| async move {
                    requests.lock().unwrap().push(TUNNEL);
                    (StatusCode::NOT_FOUND, Json(json!({"success": false})))
                }),
            )
            .with_state(requests.clone()),
    )
    .await;
    fixture.client.delete_tunnel(ACCOUNT, ID).await.unwrap();
    fixture.client.delete_tunnel(ACCOUNT, ID).await.unwrap();
    assert_eq!(
        *requests.lock().unwrap(),
        [CONNECTIONS, TUNNEL, CONNECTIONS, TUNNEL]
    );
}

#[tokio::test]
async fn delete_propagates_connection_errors_before_deleting_tunnel() {
    let fixture = Fixture::start(
        Router::new()
            .route(CONNECTIONS, delete(|| async { StatusCode::FORBIDDEN }))
            .route(
                TUNNEL,
                delete(async || -> StatusCode {
                    panic!("tunnel deletion must wait for connection cleanup")
                }),
            ),
    )
    .await;
    assert!(matches!(
        fixture.client.delete_tunnel(ACCOUNT, ID).await,
        Err(Error::Api { status: 403, .. })
    ));
}

#[tokio::test]
async fn compare_and_write_exact_ingress_for_zero_one_and_many_routes() {
    let live = Arc::new(Mutex::new(json!([])));
    let observed = live.clone();
    let snapshot = live.clone();
    let fixture = Fixture::start(
        Router::new().route(
            CONFIG,
            get(move || {
                let live = live.clone();
                async move { success(json!({"config": {"ingress": *live.lock().unwrap()}})) }
            })
            .put(move |Json(body): Json<Value>| {
                let observed = observed.clone();
                async move {
                    *observed.lock().unwrap() = body["config"]["ingress"].clone();
                    success(json!({"version": 1}))
                }
            }),
        ),
    )
    .await;
    let routes = [
        Ingress {
            hostname: "a.example.com".into(),
            service: "http://10.10.40.1:80".into(),
        },
        Ingress {
            hostname: "b.example.com".into(),
            service: "https://10.10.40.2:443".into(),
        },
    ];
    for count in 0..=2 {
        let rules = &routes[..count];
        fixture
            .client
            .put_ingress(ACCOUNT, ID, rules)
            .await
            .unwrap();
        let expected = match count {
            0 => json!([{ "service": "http_status:404" }]),
            1 => {
                json!([{ "hostname": "a.example.com", "service": "http://10.10.40.1:80" }, { "service": "http_status:404" }])
            }
            _ => {
                json!([{ "hostname": "a.example.com", "service": "http://10.10.40.1:80" }, { "hostname": "b.example.com", "service": "https://10.10.40.2:443" }, { "service": "http_status:404" }])
            }
        };
        assert_eq!(*snapshot.lock().unwrap(), expected);
        assert!(
            fixture
                .client
                .ingress_matches(ACCOUNT, ID, rules)
                .await
                .unwrap()
        );
    }
}

#[tokio::test]
async fn invalid_configuration_fails_closed() {
    let fixture = Fixture::start(
        Router::new().route(CONFIG, get(|| async { success(json!({"config": {}})) })),
    )
    .await;
    assert!(
        fixture
            .client
            .ingress_matches(ACCOUNT, ID, &[])
            .await
            .is_err()
    );
}
