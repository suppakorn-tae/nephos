//! Exercise network enrollment with PostgreSQL and a fake tailnet.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    routing::{get, post},
};
use nephos_store::TestDatabase;
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};

use super::*;
use crate::{TsnodeStatus, reconcile as dispatch};

#[derive(Clone)]
struct Tailnet {
    hostname: String,
    key_requests: Arc<AtomicUsize>,
    visible: Arc<AtomicUsize>,
    live_keys: Arc<AtomicUsize>,
    description: String,
}

#[tokio::test]
async fn lost_create_is_revoked_before_another_key_is_minted() {
    let db = match TestDatabase::new().await {
        Ok(db) => db,
        Err(error) => {
            assert!(
                std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none(),
                "{error}"
            );
            return;
        }
    };
    let database = nephos_store::Database::connect(db.url()).await.unwrap();
    let pool = database.pool();
    let secrets = nephos_store::secrets::SecretStore::from_json(br#"{
      "version":1,"active_key_id":"test","keys":{"test":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}
    }"#).unwrap();
    let connection = nephos_store::tailscale::create_connection(
        pool,
        &secrets,
        "fixture",
        "-",
        "test-client",
        "test-secret",
        None,
        None,
    )
    .await
    .unwrap();
    let project: Uuid =
        sqlx::query_scalar("insert into projects (name) values ('fixture') returning id")
            .fetch_one(pool)
            .await
            .unwrap();
    let mut ids = Vec::new();
    for (kind, name) in [
        ("vpc", "fixture-vpc"),
        ("gateway", "fixture-gateway"),
        ("tsnode", "fixture-node"),
    ] {
        ids.push(sqlx::query_scalar::<_, Uuid>(
            "insert into resources (project_id, kind, name, phase) values ($1, $2, $3, 'ready') returning id",
        ).bind(project).bind(kind).bind(name).fetch_one(pool).await.unwrap());
    }
    let [vpc, gateway, node] = ids[..] else {
        panic!("expected three resources")
    };
    sqlx::query("insert into vpcs (id, vrf_vni, sdn_zone) values ($1, 6001, 'fixture')")
        .bind(vpc)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("insert into vmids (vmid, purpose) values (10500, 'gateway')")
        .execute(pool)
        .await
        .unwrap();
    let host: Uuid = sqlx::query_scalar(
        "insert into hosts (name, pve_node, cpu_threads, memory_mib) values ('node-1', 'node-1', 8, 16384) returning id",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into vpc_gateways (id, vpc_id, ct_vmid, host_id) values ($1, $2, 10500, $3)",
    )
    .bind(gateway)
    .bind(vpc)
    .bind(host)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("insert into tailscale_nodes (id, connection_id, node_type, vpc_id) values ($1, $2, 'network', $3)")
        .bind(node).bind(connection.id).bind(vpc).execute(pool).await.unwrap();

    let tailnet = Tailnet {
        hostname: format!("nephos-{}", node.simple()),
        key_requests: Arc::default(),
        visible: Arc::default(),
        live_keys: Arc::default(),
        description: key_attempt::description(node),
    };
    let app = Router::new()
        .route(
            "/api/v2/oauth/token",
            post(|| async { Json(json!({"access_token":"fixture-token","expires_in":3600})) }),
        )
        .route("/api/v2/tailnet/-/devices", get(devices))
        .route("/api/v2/tailnet/-/keys", get(keys).post(key))
        .route(
            "/api/v2/tailnet/-/keys/fixture",
            get(key_metadata).delete(revoke),
        )
        .with_state(tailnet.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pve = pve_client::PveClient::new(
        pve_client::Config::new("http://127.0.0.1:8006", "test@pve!test", "test").unwrap(),
    )
    .unwrap();
    let ctx = TsnodeCtx {
        pve,
        pool: pool.clone(),
        secrets,
        api_base: Some(format!("http://{}/api/v2/", listener.local_addr().unwrap())),
    };
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let placement = GatewayPlacement {
        gateway_id: gateway,
        host_id: host,
        vmid: 10500,
    };
    let pull_key = || {
        gateway_auth_key(
            pool,
            &ctx.secrets,
            ctx.api_base.as_deref(),
            node,
            &placement,
        )
    };
    let (first, concurrent) = tokio::join!(pull_key(), pull_key());
    assert!(first.unwrap().is_none());
    assert!(concurrent.unwrap().is_none());
    assert_eq!(tailnet.key_requests.load(Ordering::Relaxed), 1);
    assert_eq!(tailnet.live_keys.load(Ordering::Relaxed), 1);

    let checkpoint: (Option<String>, bool) =
        sqlx::query_as("select ts_hostname, node_scoped_key from tailscale_nodes where id = $1")
            .bind(node)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(checkpoint, (Some(tailnet.description.clone()), true));

    let mut first_status = TsnodeStatus::default();
    assert!(
        dispatch(&ctx, node, &mut first_status)
            .await
            .unwrap()
            .is_some()
    );
    assert!(pull_key().await.unwrap().is_none());
    assert_eq!(tailnet.live_keys.load(Ordering::Relaxed), 1);
    assert_eq!(tailnet.key_requests.load(Ordering::Relaxed), 1);
    assert!(
        dispatch(&ctx, node, &mut first_status)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(tailnet.live_keys.load(Ordering::Relaxed), 0);

    let key = pull_key().await.unwrap().expect("replacement key");
    assert_eq!(key.key, "fixture-join-key");
    assert_eq!(tailnet.key_requests.load(Ordering::Relaxed), 2);
    assert_eq!(tailnet.live_keys.load(Ordering::Relaxed), 1);
    assert!(pull_key().await.unwrap().is_none());

    tailnet.visible.store(1, Ordering::Relaxed);
    assert_eq!(dispatch(&ctx, node, &mut first_status).await.unwrap(), None);
    assert_eq!(dispatch(&ctx, node, &mut first_status).await.unwrap(), None);
    assert_eq!(tailnet.key_requests.load(Ordering::Relaxed), 2);
    let stored: (String, String) =
        sqlx::query_as("select ts_device_id, host(tailnet_ip) from tailscale_nodes where id = $1")
            .bind(node)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(stored, ("n-fixture".into(), "100.64.0.5".into()));
    // A previously enrolled device is discovered before any new key is issued.
    sqlx::query("update tailscale_nodes set ts_hostname = null, ts_device_id = null where id = $1")
        .bind(node)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(dispatch(&ctx, node, &mut first_status).await.unwrap(), None);
    assert_eq!(tailnet.key_requests.load(Ordering::Relaxed), 2);
}

async fn devices(State(tailnet): State<Tailnet>) -> Json<Value> {
    let devices = if tailnet.visible.load(Ordering::Relaxed) == 0 {
        json!([])
    } else {
        json!([{"nodeId":"n-fixture", "hostname":tailnet.hostname,
                "tags":["tag:nephos"], "addresses":["100.64.0.5"]}])
    };
    Json(json!({"devices": devices}))
}

async fn key(State(tailnet): State<Tailnet>, Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
    assert_eq!(body["expirySeconds"], 3600);
    assert_eq!(
        body["capabilities"]["devices"]["create"],
        json!({
            "reusable": false, "ephemeral": false, "preauthorized": true, "tags": ["tag:nephos"],
        })
    );
    use time::format_description::well_known::Rfc3339;

    assert_eq!(body["description"], tailnet.description);
    assert_eq!(tailnet.live_keys.fetch_add(1, Ordering::Relaxed), 0);
    if tailnet.key_requests.fetch_add(1, Ordering::Relaxed) == 0 {
        // The key exists, but the create response does not contain it.
        return (StatusCode::CREATED, Json(json!({})));
    }
    let expires = (OffsetDateTime::now_utc() + Duration::minutes(59))
        .format(&Rfc3339)
        .unwrap();
    (
        StatusCode::CREATED,
        Json(json!({
            "id":"fixture", "key":"fixture-join-key", "expires": expires,
        })),
    )
}

async fn keys(State(tailnet): State<Tailnet>) -> Json<Value> {
    let keys = if tailnet.live_keys.load(Ordering::Relaxed) == 0 {
        json!([])
    } else {
        json!([{ "id": "fixture" }])
    };
    Json(json!({ "keys": keys }))
}

async fn key_metadata(State(tailnet): State<Tailnet>) -> Json<Value> {
    Json(json!({ "description": tailnet.description }))
}

async fn revoke(State(tailnet): State<Tailnet>) -> StatusCode {
    assert_eq!(tailnet.live_keys.swap(0, Ordering::Relaxed), 1);
    StatusCode::NO_CONTENT
}
