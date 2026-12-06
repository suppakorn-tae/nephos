use std::collections::BTreeSet;

use nephos_store::{Database, TestDatabase};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

use super::*;

/// A migrated test database whose connections skip foreign-key checks, so a
/// test inserts only the rows IPAM reads (the keys are not what is tested).
async fn setup() -> Option<(TestDatabase, PgPool)> {
    let test = match TestDatabase::new().await {
        Ok(t) => t,
        Err(e) => {
            eprintln!("nephos-ipam: no test Postgres (set NEPHOS_TEST_ADMIN_URL): {e}");
            return None;
        }
    };
    Database::connect(test.url()).await.expect("migrate");
    let pool = PgPoolOptions::new()
        .max_connections(24)
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("set session_replication_role = replica")
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(test.url())
        .await
        .expect("pool");
    Some((test, pool))
}

async fn resource(pool: &PgPool, project: Uuid, kind: &str, name: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query("insert into resources (id, project_id, kind, name) values ($1, $2, $3, $4)")
        .bind(id)
        .bind(project)
        .bind(kind)
        .bind(name)
        .execute(pool)
        .await
        .expect("resource");
    id
}

fn new_subnet(id: Uuid, n: i32, vnet: &str) -> NewSubnet<'_> {
    NewSubnet {
        id,
        vpc_id: Uuid::now_v7(),
        vni: 1000 + n,
        vnet_id: vnet,
    }
}

#[tokio::test]
async fn twenty_concurrent_subnets_take_the_next_twenty_blocks() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let project = Uuid::now_v7();
    let mut tasks = tokio::task::JoinSet::new();
    for n in 0..20 {
        let pool = pool.clone();
        tasks.spawn(async move {
            let id = resource(&pool, project, "subnet", &format!("s{n}")).await;
            let vnet = format!("vn{n}");
            allocate_subnet(&pool, DEFAULT_VPC_RANGE, &new_subnet(id, n, &vnet)).await
        });
    }
    let mut got = BTreeSet::new();
    while let Some(done) = tasks.join_next().await {
        assert!(
            got.insert(done.expect("task").expect("allocate").to_string()),
            "duplicate"
        );
    }
    let want: BTreeSet<String> = (4..24).map(|n| format!("172.16.{n}.0/24")).collect();
    assert_eq!(got, want, "no duplicates, no gaps beyond the reserved 0-3");
}

#[tokio::test]
async fn subnet_allocation_is_idempotent_and_release_frees_the_block() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let project = Uuid::now_v7();
    sqlx::query("insert into projects (id, name) values ($1, 'proj')")
        .bind(project)
        .execute(&pool)
        .await
        .expect("project");
    let a = resource(&pool, project, "subnet", "a").await;
    let b = resource(&pool, project, "subnet", "b").await;
    let first = allocate_subnet(&pool, DEFAULT_VPC_RANGE, &new_subnet(a, 1, "va"))
        .await
        .expect("a");
    let again = allocate_subnet(&pool, DEFAULT_VPC_RANGE, &new_subnet(a, 1, "va"))
        .await
        .expect("a again");
    assert_eq!(first.to_string(), "172.16.4.0/24");
    assert_eq!(first, again);
    let second = allocate_subnet(&pool, DEFAULT_VPC_RANGE, &new_subnet(b, 2, "vb"))
        .await
        .expect("b");
    assert_eq!(second.to_string(), "172.16.5.0/24");

    let map = address_map(&pool, DEFAULT_VPC_RANGE).await.expect("map");
    assert_eq!(map.len(), 256);
    assert_eq!(map[3].state, SubnetState::Reserved);
    assert!(matches!(&map[4].state, SubnetState::Used { subnet, .. } if subnet == "a"));
    assert_eq!(map[6].state, SubnetState::Free);

    assert!(release_subnet(&pool, a).await.expect("release"));
    assert!(!release_subnet(&pool, a).await.expect("release twice"));
    let c = resource(&pool, project, "subnet", "c").await;
    let reused = allocate_subnet(&pool, DEFAULT_VPC_RANGE, &new_subnet(c, 3, "vc"))
        .await
        .expect("c");
    assert_eq!(
        reused.to_string(),
        "172.16.4.0/24",
        "the lowest free block is reused"
    );
}

#[tokio::test]
async fn invalid_range_is_refused() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let id = Uuid::now_v7();
    let bad: Ipv4Net = "10.0.0.0/24".parse().expect("net");
    assert!(matches!(
        allocate_subnet(&pool, bad, &new_subnet(id, 1, "v")).await,
        Err(Error::InvalidRange(_))
    ));
}

#[tokio::test]
async fn twenty_concurrent_vmids_are_unique_and_start_at_10000() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let mut tasks = tokio::task::JoinSet::new();
    for n in 0..20 {
        let pool = pool.clone();
        let purpose = if n % 2 == 0 {
            VmidPurpose::Vm
        } else {
            VmidPurpose::Gateway
        };
        tasks.spawn(async move { allocate_vmid(&pool, purpose, DEFAULT_VMID_MIN).await });
    }
    let mut got = BTreeSet::new();
    while let Some(done) = tasks.join_next().await {
        assert!(
            got.insert(done.expect("task").expect("allocate")),
            "duplicate"
        );
    }
    assert_eq!(got, (10_000..10_020).collect());
    assert!(release_vmid(&pool, 10_005).await.expect("release"));
    assert!(!release_vmid(&pool, 10_005).await.expect("twice"));
    assert_eq!(
        allocate_vmid(&pool, VmidPurpose::Template, DEFAULT_VMID_MIN)
            .await
            .expect("reuse"),
        10_005
    );
}

async fn insert_vm(pool: &PgPool, subnet: Uuid, n: i32) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "insert into virtual_machines (id, vmid, subnet_id, image_build_id, vcpu, memory_mib, \
         boot_disk_gib, boot_storage_class_id, mac_address, login_user) \
         values ($1, $2, $3, $4, 1, 512, 10, $4, ('02:00:00:00:00:' || lpad(to_hex($2), 2, '0'))::macaddr, 'ubuntu')",
    )
    .bind(id)
    .bind(n)
    .bind(subnet)
    .bind(Uuid::now_v7())
    .execute(pool)
    .await
    .expect("vm");
    id
}

#[tokio::test]
async fn twenty_concurrent_vm_addresses_fill_from_dot_two() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let project = Uuid::now_v7();
    let subnet = resource(&pool, project, "subnet", "s").await;
    allocate_subnet(&pool, DEFAULT_VPC_RANGE, &new_subnet(subnet, 1, "v"))
        .await
        .expect("subnet");
    let mut vms = Vec::new();
    for n in 0..20 {
        vms.push(insert_vm(&pool, subnet, n).await);
    }
    let mut tasks = tokio::task::JoinSet::new();
    for vm in vms.clone() {
        let pool = pool.clone();
        tasks.spawn(async move { allocate_vm_address(&pool, vm).await });
    }
    let mut got = BTreeSet::new();
    while let Some(done) = tasks.join_next().await {
        assert!(
            got.insert(done.expect("task").expect("allocate")),
            "duplicate"
        );
    }
    let want: BTreeSet<Ipv4Addr> = (2..22).map(|n| Ipv4Addr::new(172, 16, 4, n)).collect();
    assert_eq!(got, want);

    let first = allocate_vm_address(&pool, vms[0]).await.expect("again");
    assert!(got.contains(&first), "a retry returns the held address");
    assert!(release_vm_address(&pool, vms[0]).await.expect("release"));
    assert!(!release_vm_address(&pool, vms[0]).await.expect("twice"));
    assert_eq!(
        allocate_vm_address(&pool, vms[0]).await.expect("reuse"),
        first
    );
}

#[tokio::test]
async fn pool_addresses_stay_in_range_and_skip_exclusions() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let project = Uuid::now_v7();
    let pool_id = Uuid::now_v7();
    sqlx::query(
        "insert into ip_pools (id, name, subnet, range_start, range_end, gateway) \
         values ($1, 'lan', '10.10.40.0/24', '10.10.40.100', '10.10.40.104', '10.10.40.1')",
    )
    .bind(pool_id)
    .execute(&pool)
    .await
    .expect("pool");
    sqlx::query("insert into ip_pool_exclusions (pool_id, address) values ($1, '10.10.40.101')")
        .bind(pool_id)
        .execute(&pool)
        .await
        .expect("exclusion");

    let mut tasks = tokio::task::JoinSet::new();
    for n in 0..4 {
        let pool = pool.clone();
        tasks.spawn(async move {
            let ip = resource(&pool, project, "ip", &format!("ip{n}")).await;
            allocate_pool_address(&pool, pool_id, ip).await
        });
    }
    let mut got = BTreeSet::new();
    while let Some(done) = tasks.join_next().await {
        assert!(
            got.insert(done.expect("task").expect("allocate")),
            "duplicate"
        );
    }
    let want: BTreeSet<Ipv4Addr> = [100, 102, 103, 104]
        .map(|d| Ipv4Addr::new(10, 10, 40, d))
        .into();
    assert_eq!(got, want);

    let extra = resource(&pool, project, "ip", "extra").await;
    assert!(matches!(
        allocate_pool_address(&pool, pool_id, extra).await,
        Err(Error::Exhausted(_))
    ));
    assert!(matches!(
        allocate_pool_address(&pool, Uuid::now_v7(), extra).await,
        Err(Error::NotFound(_))
    ));

    let again = allocate_pool_address(&pool, pool_id, extra).await;
    assert!(again.is_err());
    let held =
        sqlx::query_scalar::<_, Uuid>("select id from pseudo_public_ips order by address limit 1")
            .fetch_one(&pool)
            .await
            .expect("held");
    assert_eq!(
        allocate_pool_address(&pool, pool_id, held)
            .await
            .expect("retry"),
        Ipv4Addr::new(10, 10, 40, 100)
    );
    assert!(release_pool_address(&pool, held).await.expect("release"));
    assert_eq!(
        allocate_pool_address(&pool, pool_id, extra)
            .await
            .expect("reuse"),
        Ipv4Addr::new(10, 10, 40, 100)
    );
}

#[tokio::test]
async fn full_subnet_is_exhausted_and_leaves_the_vm_unchanged() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let project = Uuid::now_v7();
    let subnet = resource(&pool, project, "subnet", "s").await;
    allocate_subnet(&pool, DEFAULT_VPC_RANGE, &new_subnet(subnet, 1, "v"))
        .await
        .expect("subnet");
    for n in 0..253 {
        let vm = insert_vm(&pool, subnet, n).await;
        allocate_vm_address(&pool, vm).await.expect("fill");
    }
    let extra = insert_vm(&pool, subnet, 253).await;
    assert!(matches!(
        allocate_vm_address(&pool, extra).await,
        Err(Error::Exhausted(_))
    ));
    let ip: Option<IpNet> =
        sqlx::query_scalar("select private_ip from virtual_machines where id = $1")
            .bind(extra)
            .fetch_one(&pool)
            .await
            .expect("row");
    assert!(ip.is_none(), "a full subnet leaves private_ip unset");
    // Freeing one address lets the extra VM take exactly that one.
    let held: Ipv4Addr = Ipv4Addr::new(172, 16, 4, 100);
    sqlx::query(
        "update virtual_machines set private_ip = null where private_ip = '172.16.4.100/32'",
    )
    .execute(&pool)
    .await
    .expect("free");
    assert_eq!(allocate_vm_address(&pool, extra).await.expect("now"), held);
}

#[tokio::test]
async fn vmid_floor_below_10000_is_refused() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    for min in [0, 100, 9_999] {
        assert!(matches!(
            allocate_vmid(&pool, VmidPurpose::Vm, min).await,
            Err(Error::InvalidVmidMin(m)) if m == min
        ));
    }
    assert_eq!(
        allocate_vmid(&pool, VmidPurpose::Vm, 20_000)
            .await
            .expect("ok"),
        20_000
    );
}

#[tokio::test]
async fn release_vmid_is_refused_while_a_vm_references_it() {
    let Some((test, replica)) = setup().await else {
        return;
    };
    // Foreign keys on: the allocator and release run on a plain pool.
    let strict = PgPoolOptions::new()
        .max_connections(2)
        .connect(test.url())
        .await
        .expect("strict pool");
    let vmid = allocate_vmid(&strict, VmidPurpose::Vm, DEFAULT_VMID_MIN)
        .await
        .expect("allocate");
    // The VM row's other parents are not needed to test the vmids key, so it is
    // inserted on the replica pool; the restrict key on vmids still applies.
    let vm = insert_vm(&replica, Uuid::now_v7(), vmid).await;
    match release_vmid(&strict, vmid).await {
        // 23001 (restrict_violation) or 23503 (foreign_key_violation), by server version.
        Err(Error::Sql(e)) => {
            let code = e
                .as_database_error()
                .and_then(|d| d.code().map(|c| c.to_string()));
            assert!(
                matches!(code.as_deref(), Some("23001" | "23503")),
                "restrict foreign key, got {code:?}"
            );
        }
        other => panic!("expected a foreign key violation, got {other:?}"),
    }
    sqlx::query("delete from virtual_machines where id = $1")
        .bind(vm)
        .execute(&replica)
        .await
        .expect("delete vm");
    assert!(release_vmid(&strict, vmid).await.expect("released"));
}
