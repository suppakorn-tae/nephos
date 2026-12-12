//! Mock Proxmox and Tailscale calls with the real enrollment checkpoint store.

use std::{
    io::{self, Write},
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{Method, StatusCode, Uri},
};
use nephos_store::{Database, TestDatabase};
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use super::*;

const KEY: &str = "tskey-auth-fixture-one-time";
const KEYS: &[u8] = br#"{"version":1,"active_key_id":"test","keys":{"test":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}}"#;
const TAG: &str = "tag:nephos";
const TAILNET: &str = "example.com";

#[derive(Clone, Default)]
struct LogWriter(Arc<Mutex<Vec<u8>>>);

impl Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Mock {
    vm: Uuid,
    hostname: String,
    agent: bool,
    device: bool,
    untagged: bool,
    mint: usize,
    installs: usize,
    joins: usize,
    live_key: Option<String>,
    descriptions: Vec<String>,
    hide_key: bool,
    lose_create_response: bool,
    lose_revoke_response: bool,
    device_deletes: usize,
    route_clears: usize,
    key_deletes: usize,
    fail_device_delete: bool,
}

async fn upstream(
    State(mock): State<Arc<Mutex<Mock>>>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    let mut mock = mock.lock().unwrap();
    let data = |value: Value| json!({"data":value});
    let json = match uri.path() {
        "/api/v2/oauth/token" => json!({"access_token":"test-token","expires_in":3600}),
        "/api/v2/tailnet/example.com/devices" => {
            assert_eq!(uri.query(), Some("fields=all"));
            let devices = if mock.device {
                vec![json!({"nodeId":"n-123", "hostname":mock.hostname,
                            "tags":if mock.untagged { vec![] } else { vec![TAG] }, "addresses":["100.64.0.5"]})]
            } else {
                vec![]
            };
            json!({"devices":devices})
        }
        "/api/v2/device/n-123/routes" if method == Method::POST => {
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap(),
                json!({"routes":[]})
            );
            mock.route_clears += 1;
            return (StatusCode::OK, Json(json!({})));
        }
        "/api/v2/device/n-123" if method == Method::DELETE => {
            if std::mem::take(&mut mock.fail_device_delete) {
                return (StatusCode::BAD_GATEWAY, Json(json!({})));
            }
            if mock.device {
                mock.device_deletes += 1;
                mock.device = false;
            }
            return (StatusCode::NO_CONTENT, Json(Value::Null));
        }
        "/api/v2/tailnet/example.com/keys" if method == Method::GET => {
            if mock.live_key.is_some() && !mock.hide_key {
                json!({"keys":[{"id":"key-id"}]})
            } else {
                json!({"keys":[]})
            }
        }
        "/api/v2/tailnet/example.com/keys/key-id" if method == Method::GET => {
            json!({"id":"key-id","description":mock.live_key.as_ref().unwrap()})
        }
        "/api/v2/tailnet/example.com/keys/key-id" if method == Method::DELETE => {
            let existed = mock.live_key.take().is_some();
            if existed {
                mock.key_deletes += 1;
            }
            let status = if std::mem::take(&mut mock.lose_revoke_response) {
                StatusCode::BAD_GATEWAY
            } else if existed {
                StatusCode::NO_CONTENT
            } else {
                StatusCode::NOT_FOUND
            };
            return (status, Json(Value::Null));
        }
        "/api/v2/tailnet/example.com/keys" if method == Method::POST => {
            assert!(mock.agent);
            assert!(mock.installs > mock.mint);
            assert!(mock.live_key.is_none(), "two keys would be live");
            let key: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(key["expirySeconds"], 3600);
            assert_eq!(
                key["capabilities"]["devices"]["create"],
                json!({"reusable":false,"ephemeral":false,"preauthorized":true,"tags":[TAG]})
            );
            let description = key["description"].as_str().unwrap().to_owned();
            assert!(description.starts_with("nephos-tsnode-"));
            mock.descriptions.push(description.clone());
            mock.live_key = Some(description);
            mock.mint += 1;
            if std::mem::take(&mut mock.lose_create_response) {
                return (StatusCode::BAD_GATEWAY, Json(Value::Null));
            }
            let expiry = OffsetDateTime::now_utc() + time::Duration::minutes(55);
            json!({"id":"key-id","key":KEY,"expires":expiry.format(&Rfc3339).unwrap()})
        }
        "/api2/json/pools/nephos" => data(json!({
            "members":[{"type":"qemu","vmid":10001,"node":"node-1"}]
        })),
        "/api2/json/nodes/node-1/qemu/10001/config" => {
            data(json!({"tags":format!("nephos-managed;nephos-uid-{}",mock.vm)}))
        }
        "/api2/json/nodes/node-1/qemu/10001/agent/ping" if mock.agent => data(Value::Null),
        "/api2/json/nodes/node-1/qemu/10001/agent/ping" => {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({})));
        }
        "/api2/json/nodes/node-1/qemu/10001/agent/exec-status" => {
            assert_eq!(uri.query(), Some("pid=40"));
            data(json!({"exited":true,"exitcode":0}))
        }
        "/api2/json/nodes/node-1/qemu/10001/agent/exec" => {
            let fields: Vec<_> = url::form_urlencoded::parse(&body).collect();
            let commands: Vec<_> = fields
                .iter()
                .filter(|(key, _)| key == "command")
                .map(|(_, value)| value.as_ref())
                .collect();
            assert!(mock.agent);
            assert!(!commands.iter().any(|value| value.contains(KEY)));
            assert!(!uri.to_string().contains(KEY));
            if fields.iter().all(|(name, _)| name == "command") {
                assert!(commands[2].contains("https://tailscale.com/install.sh"));
                assert!(fields.iter().all(|(name, _)| name == "command"));
                mock.installs += 1;
                data(json!({"pid":40}))
            } else {
                assert!(commands[2].contains("tailscale up --auth-key=file:/dev/stdin"));
                assert!(commands[2].contains("--ssh=false"));
                assert_eq!(commands[4], mock.hostname);
                let inputs: Vec<_> = fields
                    .iter()
                    .filter(|(name, _)| name != "command")
                    .collect();
                assert_eq!(inputs.len(), 1);
                assert_eq!(inputs[0].0, "input-data");
                assert_eq!(inputs[0].1, KEY);
                mock.joins += 1;
                assert!(mock.live_key.take().is_some());
                return (StatusCode::BAD_GATEWAY, Json(json!({"message":KEY})));
            }
        }
        path => panic!("unexpected mock path {path}"),
    };
    (StatusCode::OK, Json(json))
}

async fn seed(pool: &PgPool, secrets: &SecretStore) -> (Uuid, Uuid) {
    let project = Uuid::now_v7();
    let vpc = Uuid::now_v7();
    let subnet = Uuid::now_v7();
    let vm = Uuid::now_v7();
    let node = Uuid::now_v7();
    let storage = Uuid::now_v7();
    sqlx::query("insert into projects (id, name) values ($1, 'test-project')")
        .bind(project)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into resources (id, project_id, kind, name) values
        ($2, $1, 'vpc', 'vpc'), ($3, $1, 'subnet', 'subnet'), ($4, $1, 'vm', 'vm'),
        ($5, $1, 'tsnode', 'node')",
    )
    .bind(project)
    .bind(vpc)
    .bind(subnet)
    .bind(vm)
    .bind(node)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("insert into vpcs (id, vrf_vni, sdn_zone) values ($1, 1, 'zone1')")
        .bind(vpc)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into subnets (id, vpc_id, cidr, vni, vnet_id)
        values ($1, $2, '10.10.40.0/24', 101, 'nxsub1')",
    )
    .bind(subnet)
    .bind(vpc)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("insert into storage_classes (id, name) values ($1, 'fast')")
        .bind(storage)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("insert into vmids (vmid, purpose) values (10001, 'vm')")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("insert into virtual_machines
        (id, vmid, subnet_id, boot_storage_class_id, vcpu, memory_mib, boot_disk_gib, mac_address, login_user)
        values ($1, 10001, $2, $3, 2, 2048, 20, '02:00:00:00:00:01', 'debian')")
        .bind(vm).bind(subnet).bind(storage).execute(pool).await.unwrap();
    let connection = tailscale::create_connection(
        pool,
        secrets,
        "tailnet",
        TAILNET,
        "client",
        "oauth-secret",
        Some(TAG),
        None,
    )
    .await
    .unwrap();
    sqlx::query(
        "insert into tailscale_nodes (id, connection_id, node_type, vm_id)
        values ($1, $2, 'machine', $3)",
    )
    .bind(node)
    .bind(connection.id)
    .bind(vm)
    .execute(pool)
    .await
    .unwrap();
    (node, vm)
}

async fn fixture() -> Option<(TestDatabase, TsnodeCtx, Uuid, Arc<Mutex<Mock>>)> {
    let test = match TestDatabase::new().await {
        Ok(test) => test,
        Err(error) if std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none() => {
            eprintln!("test Postgres unavailable: {error}");
            return None;
        }
        Err(error) => panic!("test Postgres unavailable: {error}"),
    };
    let db = Database::connect(test.url()).await.unwrap();
    let secrets = SecretStore::from_json(KEYS).unwrap();
    let (id, vm) = seed(db.pool(), &secrets).await;
    let hostname = format!("nephos-{}", id.simple());
    let mock = Arc::new(Mutex::new(Mock {
        vm,
        hostname: hostname.clone(),
        agent: false,
        device: false,
        untagged: false,
        mint: 0,
        installs: 0,
        joins: 0,
        live_key: None,
        descriptions: vec![],
        hide_key: false,
        lose_create_response: false,
        lose_revoke_response: false,
        device_deletes: 0,
        route_clears: 0,
        key_deletes: 0,
        fail_device_delete: false,
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().fallback(upstream).with_state(mock.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let pve =
        PveClient::new(pve_client::Config::new(&url, "test@pve!test", "secret").unwrap()).unwrap();
    let ctx = TsnodeCtx {
        pool: db.pool().clone(),
        secrets,
        pve,
        api_base: Some(format!("{url}/api/v2/")),
    };
    Some((test, ctx, id, mock))
}

#[tokio::test]
async fn joins_after_ping_and_recovers_lost_exec_response_without_resending_the_key() {
    let Some((_test, ctx, id, mock)) = fixture().await else {
        return;
    };
    let hostname = format!("nephos-{}", id.simple());
    let mut status = TsnodeStatus::default();
    let logs = LogWriter::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(move || writer.clone())
        .finish();
    // A thread-local dispatcher can miss events when parallel tests register
    // the same callsites. Capture logs across the test binary instead.
    tracing::subscriber::set_global_default(subscriber).unwrap();

    for _ in 0..3 {
        let result = reconcile(&ctx, id, &mut status).await;
        assert!(matches!(status.outcome(result), Outcome::Wait(..)));
        assert_eq!(status.message.as_deref(), Some(agent_join::AGENT_PENDING));
    }
    assert_eq!(mock.lock().unwrap().mint, 0);

    mock.lock().unwrap().agent = true;
    assert!(matches!(
        reconcile(&ctx, id, &mut status).await,
        Ok(Some(_))
    ));
    assert_eq!(mock.lock().unwrap().mint, 0);
    assert_eq!(
        reconcile(&ctx, id, &mut status).await,
        Ok(Some(DEVICE_PENDING))
    );

    // Simulate a restart after dispatch. The database reservation survives
    // even if the entire resource status was lost with the exec response.
    let mut status = TsnodeStatus::default();
    assert_eq!(
        reconcile(&ctx, id, &mut status).await,
        Ok(Some(DEVICE_PENDING))
    );
    mock.lock().unwrap().device = true;
    assert_eq!(reconcile(&ctx, id, &mut status).await, Ok(None));
    assert_eq!(reconcile(&ctx, id, &mut status).await, Ok(None));
    {
        let mock = mock.lock().unwrap();
        assert_eq!((mock.installs, mock.mint, mock.joins), (1, 1, 1));
    }

    let recorded: (String, String, String) = sqlx::query_as(
        "select ts_device_id, ts_hostname, host(tailnet_ip) from tailscale_nodes where id = $1",
    )
    .bind(id)
    .fetch_one(&ctx.pool)
    .await
    .unwrap();
    assert_eq!(recorded, ("n-123".into(), hostname, "100.64.0.5".into()));
    let status_json = serde_json::to_string(&status).unwrap();
    let stored: String = sqlx::query_scalar(
        "select json_build_array(t, r, s)::text from tailscale_nodes t
         join resources r on r.id = t.id join tailscale_connections c on c.id = t.connection_id
         join secrets s on s.id = c.oauth_secret_id where t.id = $1",
    )
    .bind(id)
    .fetch_one(&ctx.pool)
    .await
    .unwrap();
    assert!(!status_json.contains(KEY));
    assert!(!stored.contains(KEY));
    let logs = logs.0.lock().unwrap();
    assert!(!logs.is_empty());
    assert!(!String::from_utf8_lossy(&logs).contains(KEY));
}

#[tokio::test]
async fn lost_key_creation_response_revokes_before_another_key_can_be_minted() {
    let Some((_test, ctx, id, mock)) = fixture().await else {
        return;
    };
    {
        let mut mock = mock.lock().unwrap();
        mock.agent = true;
        mock.lose_create_response = true;
        mock.hide_key = true;
        mock.lose_revoke_response = true;
    }
    let mut status = TsnodeStatus::default();
    assert!(matches!(
        reconcile(&ctx, id, &mut status).await,
        Ok(Some(_))
    ));
    assert_eq!(
        reconcile(&ctx, id, &mut status).await,
        Ok(Some(key_attempt::KEY_PENDING))
    );

    // Recover from the database alone. An empty list cannot release the attempt.
    let mut status = TsnodeStatus::default();
    assert_eq!(
        reconcile(&ctx, id, &mut status).await,
        Ok(Some(key_attempt::KEY_PENDING))
    );
    assert_eq!(mock.lock().unwrap().mint, 1);
    mock.lock().unwrap().hide_key = false;
    for _ in 0..3 {
        // Match the description, attempt DELETE, then confirm its 404 after
        // the lost DELETE response. No create is allowed in these steps.
        assert_eq!(
            reconcile(&ctx, id, &mut status).await,
            Ok(Some(key_attempt::KEY_PENDING))
        );
        let mock = mock.lock().unwrap();
        assert_eq!((mock.mint, mock.joins), (1, 0));
    }
    assert!(mock.lock().unwrap().live_key.is_none());

    assert!(matches!(
        reconcile(&ctx, id, &mut status).await,
        Ok(Some(_))
    ));
    assert_eq!(
        reconcile(&ctx, id, &mut status).await,
        Ok(Some(DEVICE_PENDING))
    );
    let mock = mock.lock().unwrap();
    assert_eq!((mock.mint, mock.joins), (2, 1));
    assert_ne!(mock.descriptions[0], mock.descriptions[1]);
}

#[test]
fn refuses_a_conflicting_hostname_or_ambiguous_match() {
    let mut device = Device {
        id: "device".into(),
        hostname: "machine".into(),
        addresses: vec![],
        tags: vec![],
    };
    assert!(matching_device(std::slice::from_ref(&device), "machine", TAG).is_err());
    device.tags.push(TAG.into());
    assert!(matching_device(&[device.clone(), device], "machine", TAG).is_err());
}

#[tokio::test]
async fn removal_retries_after_partial_failure_and_revokes_key() {
    let Some((_test, ctx, id, mock)) = fixture().await else {
        return;
    };
    let attempt = key_attempt::reserve(&ctx.pool, id, None)
        .await
        .unwrap()
        .unwrap();
    // A network record uses the same device and key checkpoints after handoff.
    sqlx::query("update tailscale_nodes set node_type = 'network', vpc_id = (select vpc_id from subnets limit 1), vm_id = null, ts_hostname = $2, ts_device_id = 'n-123', node_scoped_key = true where id = $1")
        .bind(id).bind(format!("nephos-{}", id.simple())).execute(&ctx.pool).await.unwrap();
    {
        let mut state = mock.lock().unwrap();
        state.device = true;
        state.live_key = Some(attempt);
        state.fail_device_delete = true;
    }
    assert!(removal::delete(&ctx, id).await.is_err());
    assert_eq!(removal::delete(&ctx, id).await, Ok(None));
    assert_eq!(removal::delete(&ctx, id).await, Ok(None));
    let state = mock.lock().unwrap();
    assert_eq!(
        (state.key_deletes, state.device_deletes, state.route_clears),
        (1, 1, 2)
    );
}

#[tokio::test]
async fn removal_missing_device_and_foreign_hostname() {
    let Some((_test, ctx, id, mock)) = fixture().await else {
        return;
    };
    let hostname = format!("nephos-{}", id.simple());
    sqlx::query(
        "update tailscale_nodes set ts_hostname = $2, node_scoped_key = true where id = $1",
    )
    .bind(id)
    .bind(&hostname)
    .execute(&ctx.pool)
    .await
    .unwrap();
    // A differently named device must survive discovery.
    {
        let mut state = mock.lock().unwrap();
        state.device = true;
        state.hostname = "foreign".into();
    }
    assert_eq!(removal::delete(&ctx, id).await, Ok(None));
    let state = mock.lock().unwrap();
    assert!(state.device);
    assert_eq!(state.device_deletes, 0);
}

#[tokio::test]
async fn removal_never_revokes_an_unmarked_legacy_key() {
    let Some((_test, ctx, id, mock)) = fixture().await else {
        return;
    };
    // A legacy checkpoint can contain either its random description or the
    // key ID queued for revocation. Neither establishes node-scoped ownership.
    let description = key_attempt::legacy_description(Uuid::now_v7());
    mock.lock().unwrap().live_key = Some(description.clone());
    for checkpoint in [&description, "revoke-key:key-id"] {
        sqlx::query("update tailscale_nodes set ts_hostname = $2 where id = $1")
            .bind(id)
            .bind(checkpoint)
            .execute(&ctx.pool)
            .await
            .unwrap();
        assert!(removal::delete(&ctx, id).await.is_err());
        let stored: String =
            sqlx::query_scalar("select ts_hostname from tailscale_nodes where id = $1")
                .bind(id)
                .fetch_one(&ctx.pool)
                .await
                .unwrap();
        assert_eq!(stored, checkpoint);
    }
    let state = mock.lock().unwrap();
    assert_eq!(state.key_deletes, 0);
    assert_eq!(state.live_key.as_deref(), Some(description.as_str()));
}

#[tokio::test]
async fn removal_releases_an_expired_reservation_without_a_key() {
    let Some((_test, ctx, id, mock)) = fixture().await else {
        return;
    };
    let attempt = key_attempt::reserve(&ctx.pool, id, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        removal::delete(&ctx, id).await,
        Ok(Some(key_attempt::KEY_PENDING))
    );
    let checkpoint = || {
        sqlx::query_scalar::<_, Option<String>>(
            "select ts_hostname from tailscale_nodes where id = $1",
        )
        .bind(id)
        .fetch_one(&ctx.pool)
    };
    assert_eq!(checkpoint().await.unwrap(), Some(attempt));

    sqlx::query(
        "update tailscale_nodes set key_reserved_at = now() - interval '61 minutes' where id = $1",
    )
    .bind(id)
    .execute(&ctx.pool)
    .await
    .unwrap();
    assert_eq!(
        removal::delete(&ctx, id).await,
        Ok(Some(key_attempt::KEY_PENDING))
    );
    assert_eq!(checkpoint().await.unwrap(), None);
    assert_eq!(removal::delete(&ctx, id).await, Ok(None));
    assert_eq!(mock.lock().unwrap().key_deletes, 0);
}

#[path = "adopt_tests.rs"]
mod adopt_tests;
