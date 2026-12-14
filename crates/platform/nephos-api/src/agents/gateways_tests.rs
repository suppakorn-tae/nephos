//! Tests for the host-scoped sections of `GET /api/agent/v1/config`.
//!
//! Each test starts its own database and returns early when no test PostgreSQL is reachable.

use axum::http::{Method, StatusCode};
use nephos_proto::VPC_MTU;
use serde_json::{Value, json};
use uuid::Uuid;

use super::test_support::Server;

/// A host that can pull its config, with the fingerprint its "certificate" has.
async fn add_enrolled_host(server: &Server, name: &str) -> (Uuid, String) {
    let id = server.add_host(name).await;
    let fingerprint = format!("fp-{name}");
    sqlx::query("update hosts set agent_cert_fingerprint = $2 where id = $1")
        .bind(id)
        .bind(&fingerprint)
        .execute(&server.pool)
        .await
        .unwrap();
    (id, fingerprint)
}

/// One VPC with a subnet, its gateway resource and (optionally) a container on
/// `host_id`. Returns the ids the tests assert against.
struct World {
    project: Uuid,
    vpc: Uuid,
    subnet: Uuid,
    gateway: Uuid,
}

/// A VPC `net-<n>` with subnet `172.16.<n>.0/24` and a gateway placed on
/// `host_id` with container vmid `ct_vmid` (NULL: not built yet).
async fn make_world(server: &Server, host_id: Uuid, n: u16, ct_vmid: Option<i32>) -> World {
    let project: Uuid = sqlx::query_scalar("insert into projects (name) values ($1) returning id")
        .bind(format!("proj-{n}"))
        .fetch_one(&server.pool)
        .await
        .unwrap();
    let vpc = Uuid::now_v7();
    sqlx::query("insert into resources (id, project_id, kind, name) values ($1, $2, 'vpc', $3)")
        .bind(vpc)
        .bind(project)
        .bind(format!("net-{n}"))
        .execute(&server.pool)
        .await
        .unwrap();
    sqlx::query("insert into vpcs (id, vrf_vni, sdn_zone) values ($1, $2, $3)")
        .bind(vpc)
        .bind(6000 + i32::from(n))
        .bind(format!("nxtest{n}"))
        .execute(&server.pool)
        .await
        .unwrap();

    let gateway = Uuid::now_v7();
    sqlx::query(
        "insert into resources (id, project_id, kind, name) values ($1, $2, 'gateway', $3)",
    )
    .bind(gateway)
    .bind(project)
    .bind(format!("gw-{n}"))
    .execute(&server.pool)
    .await
    .unwrap();
    if let Some(vmid) = ct_vmid {
        sqlx::query("insert into vmids (vmid, purpose) values ($1, 'gateway')")
            .bind(vmid)
            .execute(&server.pool)
            .await
            .unwrap();
    }
    sqlx::query("insert into vpc_gateways (id, vpc_id, ct_vmid, host_id) values ($1, $2, $3, $4)")
        .bind(gateway)
        .bind(vpc)
        .bind(ct_vmid)
        .bind(host_id)
        .execute(&server.pool)
        .await
        .unwrap();

    let subnet = Uuid::now_v7();
    sqlx::query("insert into resources (id, project_id, kind, name) values ($1, $2, 'subnet', $3)")
        .bind(subnet)
        .bind(project)
        .bind(format!("sub-{n}"))
        .execute(&server.pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into subnets (id, vpc_id, cidr, vni, vnet_id) values ($1, $2, $3::cidr, $4, $5)",
    )
    .bind(subnet)
    .bind(vpc)
    .bind(format!("172.16.{n}.0/24"))
    .bind(6100 + i32::from(n))
    .bind(format!("nxsub{n}"))
    .execute(&server.pool)
    .await
    .unwrap();
    World {
        project,
        vpc,
        subnet,
        gateway,
    }
}

/// The image build and storage class every VM row needs (foreign keys).
struct VmWorld {
    build: Uuid,
    class: Uuid,
}

async fn vm_world(server: &Server) -> VmWorld {
    let release: Uuid = sqlx::query_scalar(
        "insert into image_releases (distro, release, display_name, offered) \
         values ('debian', '12', 'Debian 12', true) returning id",
    )
    .fetch_one(&server.pool)
    .await
    .unwrap();
    let build: Uuid = sqlx::query_scalar(
        "insert into image_builds (release_id, serial, reason, test_result) \
         values ($1, '1', 'manual', 'full') returning id",
    )
    .bind(release)
    .fetch_one(&server.pool)
    .await
    .unwrap();
    let class: Uuid =
        sqlx::query_scalar("insert into storage_classes (name) values ('flex') returning id")
            .fetch_one(&server.pool)
            .await
            .unwrap();
    VmWorld { build, class }
}

/// A VM in `subnet` with a MAC and (optionally) an address. `vmid` must be
/// 100..=255 so the generated MAC stays six groups.
async fn add_vm(
    server: &Server,
    world: &VmWorld,
    project: Uuid,
    subnet: Uuid,
    vmid: i32,
    name: &str,
    ip: Option<&str>,
) -> Uuid {
    sqlx::query("insert into vmids (vmid, purpose) values ($1, 'vm')")
        .bind(vmid)
        .execute(&server.pool)
        .await
        .unwrap();
    let id = Uuid::now_v7();
    sqlx::query("insert into resources (id, project_id, kind, name) values ($1, $2, 'vm', $3)")
        .bind(id)
        .bind(project)
        .bind(name)
        .execute(&server.pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into virtual_machines \
         (id, vmid, subnet_id, image_build_id, vcpu, memory_mib, boot_disk_gib, \
          boot_storage_class_id, mac_address, private_ip, login_user) \
         values ($1, $2, $3, $4, 1, 512, 10, $5, \
                 ('02:00:00:00:01:' || lpad(to_hex($2), 2, '0'))::macaddr, $6::inet, 'ubuntu')",
    )
    .bind(id)
    .bind(vmid)
    .bind(subnet)
    .bind(world.build)
    .bind(world.class)
    .bind(ip)
    .execute(&server.pool)
    .await
    .unwrap();
    id
}

/// Pulls the host's config and returns its decoded body.
async fn pull(server: &Server, fingerprint: &str) -> Value {
    let (status, body) = server
        .call(
            Method::GET,
            super::CONFIG_PATH,
            Some(fingerprint),
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

#[tokio::test]
async fn config_lists_the_gateways_on_this_host_only() {
    let Some(server) = Server::start(false).await else {
        return;
    };
    let (here, fp_here) = add_enrolled_host(&server, "node-1").await;
    let (_, fp_there) = add_enrolled_host(&server, "node-2").await;
    let world = make_world(&server, here, 1, Some(20001)).await;
    let vms = vm_world(&server).await;
    add_vm(
        &server,
        &vms,
        world.project,
        world.subnet,
        101,
        "web",
        Some("172.16.1.3"),
    )
    .await;

    let config = pull(&server, &fp_here).await;
    let gateways = config["gateways"].as_array().expect("gateways array");
    assert_eq!(gateways.len(), 1, "{config}");
    let gateway = &gateways[0];
    assert_eq!(gateway["gateway_id"], world.gateway.to_string());
    assert_eq!(gateway["vpc_id"], world.vpc.to_string());
    assert_eq!(gateway["ct_vmid"], 20001);
    assert_eq!(gateway["dns_domain"], "net-1.internal");
    assert_eq!(gateway["dhcp_mtu"], VPC_MTU);
    assert_eq!(gateway["reservations"].as_array().map(Vec::len), Some(1));

    // The other host runs no gateway, so its config lists none.
    let config = pull(&server, &fp_there).await;
    assert_eq!(config["gateways"], json!([]), "{config}");
}

#[tokio::test]
async fn reservations_cover_every_addressed_vm_of_the_vpc() {
    let Some(server) = Server::start(false).await else {
        return;
    };
    let (host, fp) = add_enrolled_host(&server, "node-1").await;
    let world = make_world(&server, host, 2, Some(20002)).await;
    let vms = vm_world(&server).await;
    // Two addressed VMs and one without; a VM of another VPC must not appear.
    let high = add_vm(
        &server,
        &vms,
        world.project,
        world.subnet,
        102,
        "db",
        Some("172.16.2.4"),
    )
    .await;
    let low = add_vm(
        &server,
        &vms,
        world.project,
        world.subnet,
        103,
        "web",
        Some("172.16.2.3"),
    )
    .await;
    add_vm(
        &server,
        &vms,
        world.project,
        world.subnet,
        104,
        "dhcp-only",
        None,
    )
    .await;
    let other_vpc = make_world(&server, host, 3, None).await;
    add_vm(
        &server,
        &vms,
        other_vpc.project,
        other_vpc.subnet,
        105,
        "elsewhere",
        Some("172.16.3.3"),
    )
    .await;

    let config = pull(&server, &fp).await;
    let reservations = config["gateways"][0]["reservations"]
        .as_array()
        .expect("reservations");
    assert_eq!(reservations.len(), 2, "{config}");
    // Ordered by address, with the resource name as the hostname.
    assert_eq!(reservations[0]["vm_id"], low.to_string());
    assert_eq!(reservations[0]["hostname"], "web");
    assert_eq!(reservations[0]["address"], "172.16.2.3");
    assert_eq!(reservations[0]["mac_address"], "02:00:00:00:01:67");
    assert_eq!(reservations[1]["vm_id"], high.to_string());
    assert_eq!(reservations[1]["hostname"], "db");
    assert_eq!(reservations[1]["address"], "172.16.2.4");
    assert_eq!(reservations[1]["mac_address"], "02:00:00:00:01:66");
    // No reservation ever takes the gateway leg (.2, #246): only VM addresses appear.
    assert!(
        !reservations
            .iter()
            .any(|r| r["address"].as_str() == Some("172.16.2.2")),
        "{config}"
    );
}

#[tokio::test]
async fn a_gateway_without_a_vmid_is_left_out() {
    let Some(server) = Server::start(false).await else {
        return;
    };
    let (host, fp) = add_enrolled_host(&server, "node-1").await;
    let world = make_world(&server, host, 4, None).await;
    let vms = vm_world(&server).await;
    add_vm(
        &server,
        &vms,
        world.project,
        world.subnet,
        106,
        "web",
        Some("172.16.4.3"),
    )
    .await;

    // Placed but not yet built: the agent has no container to configure it for.
    let config = pull(&server, &fp).await;
    assert_eq!(config["gateways"], json!([]), "{config}");
}

#[tokio::test]
async fn tunnel_token_is_scoped_to_its_vpc_gateway() {
    let Some(server) = Server::start(false).await else {
        return;
    };
    let (host, fp) = add_enrolled_host(&server, "node-1").await;
    let first = make_world(&server, host, 1, Some(20001)).await;
    let second = make_world(&server, host, 2, Some(20002)).await;
    let secrets = super::test_support::test_secrets();
    let connection = nephos_store::cloudflare::create_connection(
        &server.pool,
        &secrets,
        "cf",
        "account",
        "api-token",
    )
    .await
    .unwrap();
    nephos_store::vpc_tunnel::set_vpc_tunnel(
        &server.pool,
        &secrets,
        first.vpc,
        connection.id,
        "tunnel",
        b"gateway-token",
    )
    .await
    .unwrap();
    let config = pull(&server, &fp).await;
    let gateways = config["gateways"].as_array().unwrap();
    let get = |id: Uuid| {
        gateways
            .iter()
            .find(|g| g["vpc_id"] == id.to_string())
            .unwrap()
    };
    assert_eq!(get(first.vpc)["tunnel"]["token"], "gateway-token");
    assert!(get(second.vpc).get("tunnel").is_none());
}

#[tokio::test]
async fn tailscale_gateway_key_and_routes_follow_the_vpc() {
    use axum::{
        Json, Router,
        routing::{get, post},
    };
    use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

    let app = Router::new()
        .route(
            "/api/v2/oauth/token",
            post(|| async { Json(json!({"access_token": "fixture-token", "expires_in": 3600})) }),
        )
        .route(
            "/api/v2/tailnet/-/devices",
            get(|| async { Json(json!({"devices": []})) }),
        )
        .route(
            "/api/v2/tailnet/-/keys",
            post(|| async {
                let expires = (OffsetDateTime::now_utc() + Duration::minutes(59))
                    .format(&Rfc3339)
                    .unwrap();
                Json(json!({"id": "k-fixture", "key": "fixture-gateway-key", "expires": expires}))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/api/v2/", listener.local_addr().unwrap());
    let Some(server) = Server::start_with_tailscale(false, Some(base)).await else {
        assert!(
            std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none(),
            "test database unavailable"
        );
        return;
    };
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (host, fp) = add_enrolled_host(&server, "node-1").await;
    let other = add_enrolled_host(&server, "node-2").await;
    let world = make_world(&server, host, 40, Some(20040)).await;
    make_world(&server, other.0, 41, Some(20041)).await;
    let secrets = super::test_support::test_secrets();
    let connection = nephos_store::tailscale::create_connection(
        &server.pool,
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
    let node: Uuid = sqlx::query_scalar(
        "insert into resources (project_id, kind, name) values ($1, 'tsnode', 'fixture') returning id",
    ).bind(world.project).fetch_one(&server.pool).await.unwrap();
    sqlx::query(
        "insert into tailscale_nodes (id, connection_id, node_type, vpc_id)
         values ($1, $2, 'network', $3)",
    )
    .bind(node)
    .bind(connection.id)
    .bind(world.vpc)
    .execute(&server.pool)
    .await
    .unwrap();
    sqlx::query("update resources set phase = 'ready' where id = $1")
        .bind(world.gateway)
        .execute(&server.pool)
        .await
        .unwrap();

    let config = pull(&server, &fp).await;
    assert_eq!(
        config["gateways"][0]["tailscale"]["auth_key"],
        "fixture-gateway-key"
    );
    assert_eq!(
        config["gateways"][0]["tailscale"]["routes"],
        json!(["172.16.40.0/24"])
    );
    assert!(
        pull(&server, &other.1).await["gateways"][0]
            .get("tailscale")
            .is_none()
    );

    // Check rows while the key is live. The only secret row is the OAuth
    // credential, so the enrollment key cannot have been stored encrypted either.
    let secret_count: i64 = sqlx::query_scalar("select count(*) from secrets")
        .fetch_one(&server.pool)
        .await
        .unwrap();
    assert_eq!(secret_count, 1);
    let tables: Vec<String> = sqlx::query_scalar(
        "select quote_ident(tablename) from pg_tables where schemaname = 'public'",
    )
    .fetch_all(&server.pool)
    .await
    .unwrap();
    for table in tables {
        // The catalog query supplies the identifier through PostgreSQL's quote_ident.
        let found: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select exists(select 1 from public.{table} as row where strpos(to_jsonb(row)::text, $1) > 0)"
        )))
        .bind("fixture-gateway-key")
        .fetch_one(&server.pool)
        .await
        .unwrap();
        assert!(!found, "enrollment key found in {table}");
    }

    let added: Uuid = sqlx::query_scalar(
        "insert into resources (project_id, kind, name) values ($1, 'subnet', 'added') returning id",
    ).bind(world.project).fetch_one(&server.pool).await.unwrap();
    sqlx::query("insert into subnets (id, vpc_id, cidr, vni, vnet_id) values ($1, $2, '172.16.42.0/24', 6200, 'nxadded')")
        .bind(added).bind(world.vpc).execute(&server.pool).await.unwrap();
    let config = pull(&server, &fp).await;
    let tailscale = &config["gateways"][0]["tailscale"];
    assert_eq!(
        tailscale["routes"],
        json!(["172.16.40.0/24", "172.16.42.0/24"])
    );
    assert_eq!(tailscale["auth_key"], "fixture-gateway-key");

    sqlx::query("update resources set deleting_at = now() where id = $1")
        .bind(world.subnet)
        .execute(&server.pool)
        .await
        .unwrap();
    sqlx::query("update tailscale_nodes set ts_device_id = 'n-fixture' where id = $1")
        .bind(node)
        .execute(&server.pool)
        .await
        .unwrap();
    let config = pull(&server, &fp).await;
    let tailscale = &config["gateways"][0]["tailscale"];
    assert_eq!(tailscale["routes"], json!(["172.16.42.0/24"]));
    assert_eq!(tailscale["device_id"], "n-fixture");
    assert!(tailscale.get("auth_key").is_none());
}

#[tokio::test]
async fn config_delivers_bounded_snippet_batches_only_to_the_capable_vm_host() {
    use nephos_proto::{ADDON_SNIPPET_MAX_BYTES, ADDON_SNIPPETS_VERSION, PAIR_ROUTING_VERSION};
    use sha2::{Digest, Sha256};

    let Some(server) = Server::start(false).await else {
        assert!(std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
        return;
    };
    let (host, fingerprint) = add_enrolled_host(&server, "node-1").await;
    let (other_host, other_fingerprint) = add_enrolled_host(&server, "node-2").await;
    let world = make_world(&server, host, 18, None).await;
    let vm_world = vm_world(&server).await;
    for index in 0..11 {
        let vm = add_vm(
            &server,
            &vm_world,
            world.project,
            world.subnet,
            100 + index,
            &format!("vm-{index}"),
            None,
        )
        .await;
        let content = if index < 2 {
            "x".repeat(ADDON_SNIPPET_MAX_BYTES)
        } else {
            "#cloud-config\n".to_owned()
        };
        let checksum = hex::encode(Sha256::digest(content.as_bytes()));
        sqlx::query(
            "insert into vm_addon_snippets (vm_id, host_id, volid, content, checksum)
             values ($1, $2, $3, $4, $5)",
        )
        .bind(vm)
        .bind(host)
        .bind(format!("nephos-snippets:vendor-{index}.yaml"))
        .bind(&content)
        .bind(checksum)
        .execute(&server.pool)
        .await
        .unwrap();
    }
    let report = |id, fp, protocol, version| {
        let server = &server;
        async move {
            let (status, body) = server
                .call(
                    Method::POST,
                    super::REPORT_PATH,
                    Some(fp),
                    None,
                    Some(json!({
                        "protocol_version": protocol, "host_id": id, "agent_version": "test",
                        "applied_version": version, "outcome": "applied", "messages": [],
                        "keepalived": [], "arp_probes": [], "gateways": []
                    })),
                )
                .await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        }
    };

    report(host, &fingerprint, PAIR_ROUTING_VERSION, 4).await;
    let legacy = pull(&server, &fingerprint).await;
    assert!(legacy.get("addon_snippets").is_none());
    assert_eq!(legacy["protocol_version"]["minor"], 1);
    let legacy_version = legacy["version"].as_u64().unwrap();

    report(host, &fingerprint, ADDON_SNIPPETS_VERSION, legacy_version).await;
    report(other_host, &other_fingerprint, ADDON_SNIPPETS_VERSION, 4).await;
    let first = pull(&server, &fingerprint).await;
    assert_eq!(first["protocol_version"], json!(ADDON_SNIPPETS_VERSION));
    assert_eq!(first["version"], legacy_version + 1);
    let entries = first["addon_snippets"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["volid"], "nephos-snippets:vendor-0.yaml");
    assert_eq!(
        entries[0]["content"].as_str().unwrap().len(),
        ADDON_SNIPPET_MAX_BYTES
    );
    assert!(
        pull(&server, &other_fingerprint)
            .await
            .get("addon_snippets")
            .is_none()
    );

    sqlx::query("delete from vm_addon_snippets where octet_length(content) = $1")
        .bind(ADDON_SNIPPET_MAX_BYTES as i32)
        .execute(&server.pool)
        .await
        .unwrap();
    let next = pull(&server, &fingerprint).await;
    assert_eq!(next["version"], legacy_version + 3);
    let entries = next["addon_snippets"].as_array().unwrap();
    assert_eq!(entries.len(), 8);
    assert_eq!(entries[0]["volid"], "nephos-snippets:vendor-2.yaml");
    assert_eq!(entries[7]["volid"], "nephos-snippets:vendor-9.yaml");
}
