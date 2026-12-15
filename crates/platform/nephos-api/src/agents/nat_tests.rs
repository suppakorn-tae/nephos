//! Tests for the 1:1 NAT config sections and the ARP probe report (#734).
//! Each test starts its own database and returns early when no test
//! PostgreSQL is reachable.

use axum::http::{Method, StatusCode};
use nephos_proto::{ADDON_SNIPPETS_VERSION, DesiredHostConfig};
use serde_json::{Value, json};
use uuid::Uuid;

use super::test_support::Server;

/// A host that can pull its config, with the fingerprint its "certificate"
/// has and the given `exit_priority` (null: not an exit node).
async fn add_host(server: &Server, name: &str, exit_priority: Option<i16>) -> (Uuid, String) {
    let id = server.add_host(name).await;
    let fingerprint = format!("fp-{name}");
    sqlx::query("update hosts set agent_cert_fingerprint = $2, exit_priority = $3 where id = $1")
        .bind(id)
        .bind(&fingerprint)
        .bind(exit_priority)
        .execute(&server.pool)
        .await
        .unwrap();
    (id, fingerprint)
}

/// One project with a VPC `net-<n>` (VNI 4000+n, subnet `172.16.<n>.0/24`),
/// a Virtual Machine at `172.16.<n>.3` in it, an IP pool on VLAN 40 and one
/// attached pseudo-public address at `10.10.<n>.101`.
struct World {
    vpc: Uuid,
    pool: Uuid,
    vm: Uuid,
    ip: Uuid,
}

async fn world(server: &Server, n: u16) -> World {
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
        .bind(4000 + i32::from(n))
        .bind(format!("nxtest{n}"))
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
    let vmid = 100 + i32::from(n);
    sqlx::query("insert into vmids (vmid, purpose) values ($1, 'vm')")
        .bind(vmid)
        .execute(&server.pool)
        .await
        .unwrap();
    let vm = Uuid::now_v7();
    sqlx::query("insert into resources (id, project_id, kind, name) values ($1, $2, 'vm', $3)")
        .bind(vm)
        .bind(project)
        .bind(format!("vm-{n}"))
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
    .bind(vm)
    .bind(vmid)
    .bind(subnet)
    .bind(build)
    .bind(class)
    .bind(format!("172.16.{n}.3"))
    .execute(&server.pool)
    .await
    .unwrap();

    let pool = Uuid::now_v7();
    sqlx::query(
        "insert into ip_pools (id, name, subnet, range_start, range_end, gateway, vlan_id) \
         values ($1, $2, $3::cidr, $4::inet, $5::inet, $6::inet, $7)",
    )
    .bind(pool)
    .bind(format!("pool-{n}"))
    .bind(format!("10.10.{n}.0/24"))
    .bind(format!("10.10.{n}.100"))
    .bind(format!("10.10.{n}.110"))
    .bind(format!("10.10.{n}.1"))
    .bind(40)
    .execute(&server.pool)
    .await
    .unwrap();

    let ip = Uuid::now_v7();
    sqlx::query("insert into resources (id, project_id, kind, name) values ($1, $2, 'ip', $3)")
        .bind(ip)
        .bind(project)
        .bind(format!("ip-{n}"))
        .execute(&server.pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into pseudo_public_ips (id, pool_id, address, vm_id) \
         values ($1, $2, $3::inet, $4)",
    )
    .bind(ip)
    .bind(pool)
    .bind(format!("10.10.{n}.101"))
    .bind(vm)
    .execute(&server.pool)
    .await
    .unwrap();
    World { vpc, pool, vm, ip }
}

/// Sends one report from `fingerprint` speaking protocol 1.3, so the next
/// config may carry the pair's routing (protocol 1.2 and later).
async fn report(server: &Server, host: Uuid, fingerprint: &str, arp_probes: Value) {
    let (status, body) = server
        .call(
            Method::POST,
            super::REPORT_PATH,
            Some(fingerprint),
            None,
            Some(json!({
                "protocol_version": ADDON_SNIPPETS_VERSION,
                "host_id": host,
                "agent_version": "test",
                "applied_version": 4,
                "outcome": "applied",
                "messages": [],
                "keepalived": [],
                "arp_probes": arp_probes,
                "gateways": []
            })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

fn probe_result(ip: Uuid, address: &str, conflict: bool) -> Value {
    json!({
        "ip_id": ip,
        "address": address,
        "interface": "vmbr0.40",
        "conflict": conflict,
        "answered_by": null
    })
}

/// Pulls the host's config, checks it validates, and returns the body.
async fn pull_valid(server: &Server, fingerprint: &str) -> Value {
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
    let config: DesiredHostConfig = serde_json::from_value(body.clone()).expect("config decodes");
    config.validate().expect("config validates");
    body
}

#[tokio::test]
async fn attached_never_probed_gets_one_probe_and_nothing_published() {
    let Some(server) = Server::start(false).await else {
        return;
    };
    let (_host, fingerprint) = add_host(&server, "node-1", Some(10)).await;
    let world = world(&server, 1).await;

    let config = pull_valid(&server, &fingerprint).await;
    let probes = config["arp_probes"].as_array().expect("probes array");
    assert_eq!(probes.len(), 1, "{config}");
    assert_eq!(probes[0]["ip_id"], world.ip.to_string());
    assert_eq!(probes[0]["address"], "10.10.1.101");
    assert_eq!(probes[0]["interface"], "vmbr0.40");
    assert_eq!(probes[0]["interval_seconds"], 30);
    assert_eq!(config["nat_rules"], json!([]), "{config}");
    assert_eq!(config["keepalived_instances"], json!([]), "{config}");
}

#[tokio::test]
async fn a_conflict_free_report_publishes_the_pair_and_the_vip() {
    let Some(server) = Server::start(false).await else {
        return;
    };
    let (host, fingerprint) = add_host(&server, "node-1", Some(10)).await;
    let world = world(&server, 1).await;

    report(
        &server,
        host,
        &fingerprint,
        json!([probe_result(world.ip, "10.10.1.101", false)]),
    )
    .await;

    let config = pull_valid(&server, &fingerprint).await;
    assert_eq!(config["arp_probes"], json!([]), "{config}");
    let rules = config["nat_rules"].as_array().expect("rules array");
    assert_eq!(rules.len(), 1, "{config}");
    let pair = &rules[0];
    assert_eq!(pair["type"], "one_to_one");
    assert_eq!(pair["ip_id"], world.ip.to_string());
    assert_eq!(pair["vm_id"], world.vm.to_string());
    assert_eq!(pair["vpc_id"], world.vpc.to_string());
    assert_eq!(pair["public_address"], "10.10.1.101");
    assert_eq!(pair["private_address"], "172.16.1.3");
    assert_eq!(pair["vrf_id"], 4001);
    assert_eq!(pair["public_interface"], "vmbr0.40");
    let routing = &pair["routing"];
    assert_eq!(routing["pool_subnet"], "10.10.1.0/24");
    assert_eq!(routing["pool_gateway"], "10.10.1.1");
    assert_eq!(routing["vpc_subnets"], json!(["172.16.1.0"]));
    let instances = config["keepalived_instances"]
        .as_array()
        .expect("instances array");
    assert_eq!(instances.len(), 1, "{config}");
    // `nat-` plus the id's UUIDv7 random tail (bytes 12..16 as eight hex
    // digits), `docs/dev-decisions.md`.
    let pool_tail = world.pool.as_bytes();
    assert_eq!(
        instances[0]["name"],
        format!(
            "nat-{:02x}{:02x}{:02x}{:02x}",
            pool_tail[12], pool_tail[13], pool_tail[14], pool_tail[15]
        )
    );
    assert_eq!(instances[0]["interface"], "vmbr0.40");
    assert_eq!(instances[0]["virtual_addresses"], json!(["10.10.1.101"]));
    assert_eq!(instances[0]["priority"], 245);
}

#[tokio::test]
async fn a_conflict_report_withholds_the_address_without_reprobing() {
    let Some(server) = Server::start(false).await else {
        return;
    };
    let (host, fingerprint) = add_host(&server, "node-1", Some(10)).await;
    let world = world(&server, 1).await;

    report(
        &server,
        host,
        &fingerprint,
        json!([probe_result(world.ip, "10.10.1.101", true)]),
    )
    .await;

    let config = pull_valid(&server, &fingerprint).await;
    // Reported, not retried forever: no pair, no VIP and no further probe.
    assert_eq!(config["nat_rules"], json!([]), "{config}");
    assert_eq!(config["keepalived_instances"], json!([]), "{config}");
    assert_eq!(config["arp_probes"], json!([]), "{config}");
    let (conflict, checked): (bool, Option<time::OffsetDateTime>) =
        sqlx::query_as("select conflict, arp_checked_at from pseudo_public_ips where id = $1")
            .bind(world.ip)
            .fetch_one(&server.pool)
            .await
            .unwrap();
    assert!(conflict, "the conflict is stored");
    assert!(checked.is_some(), "the probe time is stored");
}

#[tokio::test]
async fn detaching_removes_the_probe_pair_and_vip() {
    let Some(server) = Server::start(false).await else {
        return;
    };
    let (host, fingerprint) = add_host(&server, "node-1", Some(10)).await;
    let world = world(&server, 1).await;
    report(
        &server,
        host,
        &fingerprint,
        json!([probe_result(world.ip, "10.10.1.101", false)]),
    )
    .await;
    let config = pull_valid(&server, &fingerprint).await;
    assert_eq!(config["nat_rules"].as_array().map(Vec::len), Some(1));

    sqlx::query("update pseudo_public_ips set vm_id = null where id = $1")
        .bind(world.ip)
        .execute(&server.pool)
        .await
        .unwrap();

    let config = pull_valid(&server, &fingerprint).await;
    assert_eq!(config["nat_rules"], json!([]), "{config}");
    assert_eq!(config["keepalived_instances"], json!([]), "{config}");
    assert_eq!(config["arp_probes"], json!([]), "{config}");
}

#[tokio::test]
async fn a_non_exit_host_gets_nothing_and_its_report_is_ignored() {
    let Some(server) = Server::start(false).await else {
        return;
    };
    let (_exit, exit_fp) = add_host(&server, "node-1", Some(10)).await;
    let (worker, worker_fp) = add_host(&server, "node-9", None).await;
    let world = world(&server, 1).await;

    // The non-exit host's config has none of the three sections.
    let config = pull_valid(&server, &worker_fp).await;
    assert_eq!(config["nat_rules"], json!([]), "{config}");
    assert_eq!(config["keepalived_instances"], json!([]), "{config}");
    assert_eq!(config["arp_probes"], json!([]), "{config}");

    // A report from the non-exit host does not populate the table.
    report(
        &server,
        worker,
        &worker_fp,
        json!([probe_result(world.ip, "10.10.1.101", false)]),
    )
    .await;
    let (conflict, checked): (bool, Option<time::OffsetDateTime>) =
        sqlx::query_as("select conflict, arp_checked_at from pseudo_public_ips where id = $1")
            .bind(world.ip)
            .fetch_one(&server.pool)
            .await
            .unwrap();
    assert!(!conflict);
    assert!(checked.is_none(), "a non-exit report never lands");

    // The exit node still sees the address as never probed.
    let config = pull_valid(&server, &exit_fp).await;
    assert_eq!(config["arp_probes"].as_array().map(Vec::len), Some(1));
}

#[tokio::test]
async fn both_exit_nodes_get_the_same_pair_and_vip_with_different_priorities() {
    let Some(server) = Server::start(false).await else {
        return;
    };
    let (master, master_fp) = add_host(&server, "node-1", Some(10)).await;
    let (backup, backup_fp) = add_host(&server, "node-2", Some(20)).await;
    let world = world(&server, 1).await;

    for (host, fingerprint) in [(master, &master_fp), (backup, &backup_fp)] {
        report(
            &server,
            host,
            fingerprint,
            json!([probe_result(world.ip, "10.10.1.101", false)]),
        )
        .await;
    }

    let first = pull_valid(&server, &master_fp).await;
    let second = pull_valid(&server, &backup_fp).await;
    assert_eq!(first["nat_rules"], second["nat_rules"], "same pairs");
    let first_instances = first["keepalived_instances"].as_array().expect("instances");
    let second_instances = second["keepalived_instances"]
        .as_array()
        .expect("instances");
    assert_eq!(first_instances.len(), 1);
    assert_eq!(first_instances.len(), second_instances.len());
    for (mine, theirs) in first_instances.iter().zip(second_instances) {
        assert_eq!(mine["name"], theirs["name"]);
        assert_eq!(mine["virtual_router_id"], theirs["virtual_router_id"]);
        assert_eq!(mine["interface"], theirs["interface"]);
        assert_eq!(mine["virtual_addresses"], theirs["virtual_addresses"]);
        assert_ne!(mine["priority"], theirs["priority"], "one MASTER at a time");
    }
    assert_eq!(first_instances[0]["priority"], 245);
    assert_eq!(second_instances[0]["priority"], 235);
}

#[tokio::test]
async fn a_pool_without_a_vlan_fails_the_config_instead_of_dropping() {
    let Some(server) = Server::start(false).await else {
        return;
    };
    let (_host, fingerprint) = add_host(&server, "node-1", Some(10)).await;
    let world = world(&server, 1).await;
    sqlx::query("update ip_pools set vlan_id = null where id = $1")
        .bind(world.pool)
        .execute(&server.pool)
        .await
        .unwrap();

    let (status, body) = server
        .call(
            Method::GET,
            super::CONFIG_PATH,
            Some(&fingerprint),
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
}
