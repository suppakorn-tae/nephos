//! Exercise network enrollment with PostgreSQL and a fake tailnet.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
};
use nephos_store::TestDatabase;
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use tokio::sync::Notify;

use super::*;
use crate::{TsnodeStatus, reconcile as dispatch};

#[derive(Clone)]
struct Tailnet {
    hostname: String,
    key_requests: Arc<AtomicUsize>,
    visible: Arc<AtomicUsize>,
    live_keys: Arc<AtomicUsize>,
    descriptions: Arc<Mutex<Vec<String>>>,
    pause_metadata: Arc<AtomicBool>,
    metadata_read: Arc<Notify>,
    resume_metadata: Arc<Notify>,
}

#[tokio::test]
async fn lost_create_recovery_cannot_overwrite_a_new_reservation() {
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
        descriptions: Arc::default(),
        pause_metadata: Arc::new(AtomicBool::new(true)),
        metadata_read: Arc::default(),
        resume_metadata: Arc::default(),
    };
    let app = Router::new()
        .route(
            "/api/v2/oauth/token",
            post(|| async { Json(json!({"access_token":"fixture-token","expires_in":3600})) }),
        )
        .route("/api/v2/tailnet/-/devices", get(devices))
        .route("/api/v2/tailnet/-/keys", get(keys).post(key))
        .route(
            "/api/v2/tailnet/-/keys/{id}",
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

    let checkpoint = || {
        sqlx::query_as::<_, (Option<String>, Option<String>, bool)>(
            "select ts_hostname, key_attempt_marker, node_scoped_key from tailscale_nodes where id = $1",
        )
            .bind(node)
            .fetch_one(pool)
    };
    let old = tailnet.descriptions.lock().unwrap()[0].clone();
    assert_eq!(
        checkpoint().await.unwrap(),
        (Some(old.clone()), Some(old.clone()), true)
    );

    let mut first_status = TsnodeStatus::default();
    let mut stale_status = TsnodeStatus::default();
    let advance_to_replacement = async {
        tailnet.metadata_read.notified().await;
        assert_eq!(
            dispatch(&ctx, node, &mut first_status).await,
            Ok(Some(key_attempt::KEY_PENDING))
        );
        let (revoke, marker, _) = checkpoint().await.unwrap();
        assert!(pull_key().await.unwrap().is_none());
        assert_eq!(tailnet.live_keys.load(Ordering::Relaxed), 1);
        assert_eq!(tailnet.key_requests.load(Ordering::Relaxed), 1);
        assert_eq!(
            dispatch(&ctx, node, &mut first_status).await,
            Ok(Some(key_attempt::KEY_PENDING))
        );
        assert_eq!(tailnet.live_keys.load(Ordering::Relaxed), 0);

        let replacement = key_attempt::reserve(pool, node, Some(&placement))
            .await
            .unwrap()
            .unwrap();
        tailnet.resume_metadata.notify_one();
        (replacement, revoke, marker)
    };
    // One recovery holds the old metadata response while the other revokes
    // that key and reserves a replacement.
    let (stale, (replacement, revoke, marker)) =
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(
                dispatch(&ctx, node, &mut stale_status),
                advance_to_replacement
            )
        })
        .await
        .unwrap();
    assert_eq!(stale, Ok(Some(key_attempt::KEY_PENDING)));
    assert_ne!(old, replacement);
    let expected = (Some(replacement.clone()), Some(replacement.clone()), true);
    assert_eq!(checkpoint().await.unwrap(), expected);

    let client = TsClient::with_base_url(
        ctx.api_base.as_deref().unwrap(),
        "-",
        "test-client",
        "test-secret",
    )
    .unwrap();
    assert_eq!(
        key_attempt::recover(pool, node, &client, revoke.as_deref(), marker.as_deref()).await,
        Ok(Some(key_attempt::KEY_PENDING))
    );
    assert_eq!(checkpoint().await.unwrap(), expected);
    let key = key_attempt::mint(
        pool,
        node,
        &client,
        "tag:nephos",
        &replacement,
        &tailnet.hostname,
    )
    .await
    .unwrap()
    .expect("replacement key");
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

    let description = body["description"].as_str().unwrap();
    assert!(description.starts_with("nephos-tsnode-"));
    assert!(description.len() <= 50);
    tailnet
        .descriptions
        .lock()
        .unwrap()
        .push(description.to_owned());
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
            "id":"2", "key":"fixture-join-key", "expires": expires,
        })),
    )
}

async fn keys(State(tailnet): State<Tailnet>) -> Json<Value> {
    let keys = if tailnet.live_keys.load(Ordering::Relaxed) == 0 {
        json!([])
    } else {
        json!([{ "id": tailnet.key_requests.load(Ordering::Relaxed).to_string() }])
    };
    Json(json!({ "keys": keys }))
}

async fn key_metadata(State(tailnet): State<Tailnet>, Path(id): Path<usize>) -> Json<Value> {
    let description = tailnet.descriptions.lock().unwrap()[id - 1].clone();
    if tailnet.pause_metadata.swap(false, Ordering::Relaxed) {
        tailnet.metadata_read.notify_one();
        tailnet.resume_metadata.notified().await;
    }
    Json(json!({ "description": description }))
}

async fn revoke(State(tailnet): State<Tailnet>, Path(id): Path<usize>) -> StatusCode {
    if tailnet.key_requests.load(Ordering::Relaxed) == id
        && tailnet.live_keys.swap(0, Ordering::Relaxed) == 1
    {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::NOT_FOUND
    }
}
