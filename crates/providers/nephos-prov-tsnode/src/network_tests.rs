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

use super::*;
use crate::{TsnodeStatus, reconcile as dispatch};

#[derive(Clone)]
struct Tailnet {
    hostname: String,
    key_requests: Arc<AtomicUsize>,
    visible: Arc<AtomicUsize>,
}

#[tokio::test]
async fn retry_reuses_the_pending_key_and_records_the_existing_device() {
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
    };
    let app = Router::new()
        .route(
            "/api/v2/oauth/token",
            post(|| async { Json(json!({"access_token":"fixture-token","expires_in":3600})) }),
        )
        .route("/api/v2/tailnet/-/devices", get(devices))
        .route("/api/v2/tailnet/-/keys", post(key))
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

    let mut first_status = TsnodeStatus::default();
    let mut second_status = TsnodeStatus::default();
    let (first, second) = tokio::join!(
        dispatch(&ctx, node, &mut first_status),
        dispatch(&ctx, node, &mut second_status),
    );
    assert!(first.unwrap().is_some());
    assert!(second.unwrap().is_some());
    assert_eq!(tailnet.key_requests.load(Ordering::Relaxed), 1);

    tailnet.visible.store(1, Ordering::Relaxed);
    assert_eq!(dispatch(&ctx, node, &mut first_status).await.unwrap(), None);
    assert_eq!(dispatch(&ctx, node, &mut first_status).await.unwrap(), None);
    assert_eq!(tailnet.key_requests.load(Ordering::Relaxed), 1);
    let stored: (String, String) =
        sqlx::query_as("select ts_device_id, host(tailnet_ip) from tailscale_nodes where id = $1")
            .bind(node)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(stored, ("n-fixture".into(), "100.64.0.5".into()));
    let pending: i64 = sqlx::query_scalar("select count(*) from secrets where purpose = $1")
        .bind(key_purpose(node))
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(pending, 0);

    // A previously enrolled device is discovered before any new key is issued.
    sqlx::query("update tailscale_nodes set ts_hostname = null, ts_device_id = null where id = $1")
        .bind(node)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(dispatch(&ctx, node, &mut first_status).await.unwrap(), None);
    assert_eq!(tailnet.key_requests.load(Ordering::Relaxed), 1);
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

    tailnet.key_requests.fetch_add(1, Ordering::Relaxed);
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
