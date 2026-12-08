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
async fn orphan_vmid_reaper_takes_back_only_unreferenced_aged_vmids() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    // Three VMIDs: one referenced by a VM row, one an aged orphan, one a
    // fresh orphan (younger than the grace period).
    let referenced = allocate_vmid(&pool, VmidPurpose::Vm, DEFAULT_VMID_MIN)
        .await
        .expect("referenced");
    let old_orphan = allocate_vmid(&pool, VmidPurpose::Gateway, DEFAULT_VMID_MIN)
        .await
        .expect("old orphan");
    let fresh_orphan = allocate_vmid(&pool, VmidPurpose::Cache, DEFAULT_VMID_MIN)
        .await
        .expect("fresh orphan");
    // Age the first two past the grace period; keep the third fresh.
    sqlx::query(
        "update vmids set allocated_at = now() - interval '2 hours' where vmid in ($1, $2)",
    )
    .bind(referenced)
    .bind(old_orphan)
    .execute(&pool)
    .await
    .expect("age");
    // A VM row references the first VMID (foreign keys off on this pool).
    insert_vm(&pool, Uuid::now_v7(), referenced).await;

    let reaped = reap_orphan_vmid(&pool, 60).await.expect("reap");
    assert_eq!(reaped, 1, "only the aged unreferenced VMID is reaped");

    let rows: Vec<i32> = sqlx::query_scalar("select vmid from vmids order by vmid")
        .fetch_all(&pool)
        .await
        .expect("rows");
    assert!(
        rows.contains(&referenced),
        "a still-referenced VMID is never reaped"
    );
    assert!(
        rows.contains(&fresh_orphan),
        "a VMID younger than the grace period is kept"
    );
    assert!(!rows.contains(&old_orphan), "the aged orphan is gone");

    // A second pass reaps nothing.
    assert_eq!(
        reap_orphan_vmid(&pool, 60).await.expect("reap again"),
        0,
        "the reaper is a no-op once the orphans are gone"
    );
    // A negative grace period is refused before touching the database.
    assert!(matches!(
        reap_orphan_vmid(&pool, -1).await,
        Err(Error::InvalidVmidGrace(m)) if m == -1
    ));
}

#[tokio::test]
async fn subnet_at_picks_the_requested_block_or_fails_clearly() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let project = Uuid::now_v7();
    let a = resource(&pool, project, "subnet", "a").await;
    let want: Ipv4Net = "172.16.10.0/24".parse().expect("net");
    let got = allocate_subnet_at(&pool, DEFAULT_VPC_RANGE, &new_subnet(a, 1, "va"), want)
        .await
        .expect("at");
    assert_eq!(
        got.to_string(),
        "172.16.10.0/24",
        "the requested block, not the lowest free one"
    );

    // A retry for the same subnet returns the held block.
    let again = allocate_subnet_at(&pool, DEFAULT_VPC_RANGE, &new_subnet(a, 1, "va"), want)
        .await
        .expect("retry");
    assert_eq!(again, got);

    // The same /24 for another subnet is a clear error, not a race.
    let b = resource(&pool, project, "subnet", "b").await;
    assert!(matches!(
        allocate_subnet_at(&pool, DEFAULT_VPC_RANGE, &new_subnet(b, 2, "vb"), want).await,
        Err(Error::SubnetTaken(cidr)) if cidr == "172.16.10.0/24"
    ));

    // The lowest-free allocation is untouched: it still takes .4.
    let c = resource(&pool, project, "subnet", "c").await;
    let lowest = allocate_subnet(&pool, DEFAULT_VPC_RANGE, &new_subnet(c, 3, "vc"))
        .await
        .expect("lowest");
    assert_eq!(lowest.to_string(), "172.16.4.0/24");

    // Releasing the block lets another subnet take exactly that one.
    assert!(release_subnet(&pool, a).await.expect("release"));
    let d = resource(&pool, project, "subnet", "d").await;
    let reused = allocate_subnet_at(&pool, DEFAULT_VPC_RANGE, &new_subnet(d, 4, "vd"), want)
        .await
        .expect("reused");
    assert_eq!(reused.to_string(), "172.16.10.0/24");
}

#[tokio::test]
async fn subnet_at_rejects_reserved_out_of_range_and_wrong_prefix_blocks() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let id = Uuid::now_v7();
    let reserved: Ipv4Net = "172.16.0.0/24".parse().expect("net");
    assert!(matches!(
        allocate_subnet_at(&pool, DEFAULT_VPC_RANGE, &new_subnet(id, 1, "v"), reserved).await,
        Err(Error::SubnetReserved(o)) if o == 0
    ));
    let outside: Ipv4Net = "10.0.0.0/24".parse().expect("net");
    assert!(matches!(
        allocate_subnet_at(&pool, DEFAULT_VPC_RANGE, &new_subnet(id, 1, "v"), outside).await,
        Err(Error::SubnetOutsideRange(_, _))
    ));
    let too_wide: Ipv4Net = "172.16.0.0/16".parse().expect("net");
    assert!(matches!(
        allocate_subnet_at(&pool, DEFAULT_VPC_RANGE, &new_subnet(id, 1, "v"), too_wide).await,
        Err(Error::InvalidSubnet(_))
    ));
    let too_narrow: Ipv4Net = "172.16.0.0/25".parse().expect("net");
    assert!(matches!(
        allocate_subnet_at(
            &pool,
            DEFAULT_VPC_RANGE,
            &new_subnet(id, 1, "v"),
            too_narrow
        )
        .await,
        Err(Error::InvalidSubnet(_))
    ));
}

#[tokio::test]
async fn vni_and_vnet_id_conflicts_are_typed_errors() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let project = Uuid::now_v7();
    let a = resource(&pool, project, "subnet", "a").await;
    let first = NewSubnet {
        id: a,
        vpc_id: Uuid::now_v7(),
        vni: 2000,
        vnet_id: "vnetx",
    };
    allocate_subnet(&pool, DEFAULT_VPC_RANGE, &first)
        .await
        .expect("first");

    let b = resource(&pool, project, "subnet", "b").await;
    let same_vni = NewSubnet {
        id: b,
        vpc_id: Uuid::now_v7(),
        vni: 2000,
        vnet_id: "vny",
    };
    assert!(matches!(
        allocate_subnet(&pool, DEFAULT_VPC_RANGE, &same_vni).await,
        Err(Error::VniTaken(vni)) if vni == 2000
    ));

    let c = resource(&pool, project, "subnet", "c").await;
    let same_vnet = NewSubnet {
        id: c,
        vpc_id: Uuid::now_v7(),
        vni: 2001,
        vnet_id: "vnetx",
    };
    assert!(matches!(
        allocate_subnet(&pool, DEFAULT_VPC_RANGE, &same_vnet).await,
        Err(Error::VnetIdTaken(v)) if v == "vnetx"
    ));
}

#[tokio::test]
async fn pool_reuse_picks_the_lowest_free_and_never_duplicates() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let project = Uuid::now_v7();
    let pool_id = Uuid::now_v7();
    sqlx::query(
        "insert into ip_pools (id, name, subnet, range_start, range_end, gateway) \
         values ($1, 'lab', '10.10.40.0/24', '10.10.40.100', '10.10.40.107', '10.10.40.1')",
    )
    .bind(pool_id)
    .execute(&pool)
    .await
    .expect("pool");

    let first = resource(&pool, project, "ip", "first").await;
    assert_eq!(
        allocate_pool_address(&pool, pool_id, first)
            .await
            .expect("first"),
        Ipv4Addr::new(10, 10, 40, 100)
    );
    let second = resource(&pool, project, "ip", "second").await;
    assert_eq!(
        allocate_pool_address(&pool, pool_id, second)
            .await
            .expect("second"),
        Ipv4Addr::new(10, 10, 40, 101)
    );
    // Free the second one: the lowest free address is .101 again.
    assert!(release_pool_address(&pool, second).await.expect("release"));
    let third = resource(&pool, project, "ip", "third").await;
    assert_eq!(
        allocate_pool_address(&pool, pool_id, third)
            .await
            .expect("third"),
        Ipv4Addr::new(10, 10, 40, 101),
        "the freed address is reused"
    );

    // Six concurrent allocations fill the pool exactly once: no address is
    // handed out twice, and nothing is left but exhaustion.
    let mut tasks = tokio::task::JoinSet::new();
    for n in 0..6 {
        let pool = pool.clone();
        tasks.spawn(async move {
            let ip = resource(&pool, project, "ip", &format!("c{n}")).await;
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
    let want: BTreeSet<Ipv4Addr> = (102..108).map(|d| Ipv4Addr::new(10, 10, 40, d)).collect();
    assert_eq!(got, want, "the six free addresses, each exactly once");

    let extra = resource(&pool, project, "ip", "extra").await;
    assert!(matches!(
        allocate_pool_address(&pool, pool_id, extra).await,
        Err(Error::Exhausted(_))
    ));
}

#[tokio::test]
async fn address_map_shows_an_unnamed_subnet_as_used_not_free() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    // A subnet row without its resources row (only possible with foreign-key
    // checks off): the /24 must not be offered as free.
    sqlx::query(
        "insert into subnets (id, vpc_id, cidr, vni, vnet_id) \
         values ($1, $2, '172.16.9.0/24', 3000, 'vnetx')",
    )
    .bind(Uuid::now_v7())
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .expect("orphan subnet");
    let map = address_map(&pool, DEFAULT_VPC_RANGE).await.expect("map");
    assert!(matches!(
        &map[9].state,
        SubnetState::Used { project, subnet }
            if project.is_empty() && subnet.is_empty()
    ));
    assert_eq!(
        map[10].state,
        SubnetState::Free,
        "the neighbouring /24s are unaffected"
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

// --- In-transaction allocation (the API spec stores, issue #188) -----------

#[test]
fn in_range_covers_the_range_edges_and_refuses_outsiders() {
    let range: Ipv4Net = "172.16.0.0/16".parse().unwrap();
    let first: Ipv4Net = "172.16.0.0/24".parse().unwrap();
    let last: Ipv4Net = "172.16.255.0/24".parse().unwrap();
    let mid: Ipv4Net = "172.16.99.0/24".parse().unwrap();
    assert!(in_range(&range, &first));
    assert!(in_range(&range, &mid));
    assert!(in_range(&range, &last));
    let above: Ipv4Net = "172.17.0.0/24".parse().unwrap();
    assert!(!in_range(&range, &above));
    let other: Ipv4Net = "10.0.0.0/24".parse().unwrap();
    assert!(!in_range(&range, &other));
}

#[test]
fn derive_sdn_zone_is_deterministic_and_skips_taken() {
    let id = Uuid::now_v7();
    let first = derive_sdn_zone(id, &[]).expect("a free id");
    assert!(first.starts_with("nx") && first.len() == 8, "{first}");
    assert_eq!(
        derive_sdn_zone(id, &[]),
        Some(first.clone()),
        "the same id proposes the same zone first"
    );
    let second = derive_sdn_zone(id, std::slice::from_ref(&first)).expect("skips taken");
    assert_ne!(second, first);
    // Take every candidate this id can derive: the probe gives up, it does
    // not loop or return a duplicate.
    let mut taken = vec![first];
    while let Some(next) = derive_sdn_zone(id, &taken) {
        taken.push(next);
    }
    assert!(
        derive_sdn_zone(id, &taken).is_none(),
        "no duplicate once every candidate is taken"
    );
}

#[test]
fn derive_vnet_id_is_deterministic_and_skips_taken() {
    let id = Uuid::now_v7();
    let first = derive_vnet_id(id, &[]).expect("a free id");
    assert!(first.starts_with("nx") && first.len() <= 8, "{first}");
    assert_eq!(
        derive_vnet_id(id, &[]),
        Some(first.clone()),
        "deterministic"
    );
    let second = derive_vnet_id(id, std::slice::from_ref(&first)).expect("skips taken");
    assert_ne!(second, first);
    let mut taken = vec![first];
    while let Some(next) = derive_vnet_id(id, &taken) {
        taken.push(next);
    }
    assert!(derive_vnet_id(id, &taken).is_none());
}

async fn vpcs_row<'e, E>(executor: E, id: Uuid, vni: i32, zone: &str)
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    sqlx::query("insert into vpcs (id, kind, vrf_vni, sdn_zone) values ($1, 'vpc', $2, $3)")
        .bind(id)
        .bind(vni)
        .bind(zone)
        .execute(executor)
        .await
        .expect("vpcs row");
}

#[tokio::test]
async fn vpc_in_picks_the_lowest_free_vni_and_is_idempotent() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let a = Uuid::now_v7();
    let vni = allocate_vpc_in(&mut pool.acquire().await.expect("conn"), a, "nxaaaaaa")
        .await
        .expect("a");
    assert_eq!(vni, VRF_VNI_BASE, "the first free VRF VNI");
    // A retry adopts the stored VNI (ARC-03).
    let again = allocate_vpc_in(&mut pool.acquire().await.expect("conn"), a, "nxaaaaaa")
        .await
        .expect("a again");
    assert_eq!(again, vni);
    // The next VPC gets the next VNI.
    let b = Uuid::now_v7();
    let next = allocate_vpc_in(&mut pool.acquire().await.expect("conn"), b, "nxbbbbbb")
        .await
        .expect("b");
    assert_eq!(next, VRF_VNI_BASE + 1);
}

#[tokio::test]
async fn vpc_in_skips_vnis_held_by_subnets() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    // A subnet holds the VNI the VPC would derive from a /24's octet (NET-06:
    // subnet VNIs and VRF VNIs must not collide).
    sqlx::query(
        "insert into subnets (id, vpc_id, cidr, vni, vnet_id) \
         values ($1, $2, '172.16.4.0/24', 1000, 'nxsub001')",
    )
    .bind(Uuid::now_v7())
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .expect("subnet row");
    let a = Uuid::now_v7();
    let vni = allocate_vpc_in(&mut pool.acquire().await.expect("conn"), a, "nxaaaaaa")
        .await
        .expect("a");
    assert_eq!(vni, VRF_VNI_BASE + 1, "a held subnet VNI is skipped");
}

#[tokio::test]
async fn vpc_in_reports_a_lost_vni_race() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let a = Uuid::now_v7();
    // The racer holds VNI 1000 uncommitted: invisible to A's snapshot, so A
    // picks 1000, and the insert is refused once the racer commits (the
    // `_in` functions cannot retry inside A's aborted transaction).
    let mut racer = pool.begin().await.expect("racer tx");
    let racer_conn: &mut PgConnection = &mut racer;
    sqlx::query(
        "insert into vpcs (id, kind, vrf_vni, sdn_zone) values ($1, 'vpc', 1000, 'nxracer0')",
    )
    .bind(Uuid::now_v7())
    .execute(racer_conn)
    .await
    .expect("racer row");
    let a_tx = pool.begin().await.expect("a tx");
    let result = tokio::spawn(async move {
        let mut tx = a_tx;
        allocate_vpc_in(&mut tx, a, "nxaaa188").await
    });
    // Let A reach (and be blocked on) its insert before the racer commits.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    racer.commit().await.expect("racer commit");
    match result.await.expect("a task") {
        Err(Error::VniTaken(vni)) => assert_eq!(vni, VRF_VNI_BASE),
        other => panic!("expected a lost VNI race, got {other:?}"),
    }
}

#[tokio::test]
async fn vpc_in_reports_a_lost_zone_race() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let a = Uuid::now_v7();
    let zone = derive_sdn_zone(a, &[]).expect("a zone");
    // The racer holds A's zone with a VNI outside the pick window
    // (1000..=5095), so A's VNI pick is unaffected: the insert can only fail
    // on the zone, no matter when the racer commits.
    let mut racer = pool.begin().await.expect("racer tx");
    let racer_conn: &mut PgConnection = &mut racer;
    vpcs_row(racer_conn, Uuid::now_v7(), VRF_VNI_BASE + 4096, &zone).await;
    let a_tx = pool.begin().await.expect("a tx");
    let spawned_zone = zone.clone();
    let result = tokio::spawn(async move {
        let mut tx = a_tx;
        allocate_vpc_in(&mut tx, a, &spawned_zone).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    racer.commit().await.expect("racer commit");
    match result.await.expect("a task") {
        Err(Error::ZoneTaken(got)) => assert_eq!(got, zone),
        other => panic!("expected a lost zone race, got {other:?}"),
    }
}

#[tokio::test]
async fn subnet_in_allocates_the_lowest_free_block_and_is_idempotent() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let vpc = Uuid::now_v7();
    let a = Uuid::now_v7();
    let (cidr, vni, vnet) = allocate_subnet_in(
        &mut pool.acquire().await.expect("conn"),
        a,
        vpc,
        DEFAULT_VPC_RANGE,
        None,
        None,
        true,
    )
    .await
    .expect("a");
    assert_eq!(cidr.to_string(), "172.16.4.0/24", "the first free /24");
    assert_eq!(vni, 4, "the VNI is the /24's third octet");
    assert_eq!(
        vnet,
        derive_vnet_id(a, &[]).unwrap(),
        "the VNet id is derived"
    );
    // A retry adopts the row it already holds (ARC-03).
    let again = allocate_subnet_in(
        &mut pool.acquire().await.expect("conn"),
        a,
        vpc,
        DEFAULT_VPC_RANGE,
        None,
        None,
        true,
    )
    .await
    .expect("a again");
    assert_eq!((cidr, vni, vnet), again);
    // The next subnet takes the next block.
    let b = Uuid::now_v7();
    let (next_cidr, next_vni, _) = allocate_subnet_in(
        &mut pool.acquire().await.expect("conn"),
        b,
        vpc,
        DEFAULT_VPC_RANGE,
        None,
        None,
        true,
    )
    .await
    .expect("b");
    assert_eq!(next_cidr.to_string(), "172.16.5.0/24");
    assert_eq!(next_vni, 5);
}

#[tokio::test]
async fn subnet_in_honors_a_chosen_block_and_vni() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let vpc = Uuid::now_v7();
    let a = Uuid::now_v7();
    let want: Ipv4Net = "172.16.10.0/24".parse().unwrap();
    let (cidr, vni, _) = allocate_subnet_in(
        &mut pool.acquire().await.expect("conn"),
        a,
        vpc,
        DEFAULT_VPC_RANGE,
        Some(want),
        None,
        false,
    )
    .await
    .expect("a");
    assert_eq!(cidr, want, "the chosen block, not the lowest free one");
    assert_eq!(vni, 10, "derived from the block's third octet");
    let ia: bool = sqlx::query_scalar("select internet_access from subnets where id = $1")
        .bind(a)
        .fetch_one(&pool)
        .await
        .expect("row");
    assert!(!ia, "the SNAT switch is stored");

    // An explicit VNI wins over the third octet.
    let b = Uuid::now_v7();
    let want2: Ipv4Net = "172.16.20.0/24".parse().unwrap();
    let (cidr2, vni2, _) = allocate_subnet_in(
        &mut pool.acquire().await.expect("conn"),
        b,
        vpc,
        DEFAULT_VPC_RANGE,
        Some(want2),
        Some(7777),
        true,
    )
    .await
    .expect("b");
    assert_eq!(cidr2, want2);
    assert_eq!(vni2, 7777, "the chosen VNI is kept");
}

#[tokio::test]
async fn subnet_in_refuses_bad_chosen_values() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let vpc = Uuid::now_v7();
    // Claim .10 first so the "already allocated" case has something to hit.
    let first = Uuid::now_v7();
    let taken: Ipv4Net = "172.16.10.0/24".parse().unwrap();
    allocate_subnet_in(
        &mut pool.acquire().await.expect("conn"),
        first,
        vpc,
        DEFAULT_VPC_RANGE,
        Some(taken),
        None,
        true,
    )
    .await
    .expect("first");
    // A VPC holds VNI 33; the first subnet derived VNI 10.
    vpcs_row(&pool, Uuid::now_v7(), 33, "nxvpc033").await;
    async fn try_alloc(
        pool: &PgPool,
        vpc: Uuid,
        want: Ipv4Net,
        vni: Option<i32>,
    ) -> Result<(Ipv4Net, i32, String)> {
        allocate_subnet_in(
            &mut pool.acquire().await.expect("conn"),
            Uuid::now_v7(),
            vpc,
            DEFAULT_VPC_RANGE,
            Some(want),
            vni,
            true,
        )
        .await
    }

    let reserved: Ipv4Net = "172.16.2.0/24".parse().unwrap();
    assert!(matches!(
        try_alloc(&pool, vpc, reserved, None).await,
        Err(Error::SubnetReserved(2))
    ));
    let outside: Ipv4Net = "10.0.0.0/24".parse().unwrap();
    assert!(matches!(
        try_alloc(&pool, vpc, outside, None).await,
        Err(Error::SubnetOutsideRange(_, _))
    ));
    let too_wide: Ipv4Net = "172.16.10.0/16".parse().unwrap();
    assert!(matches!(
        try_alloc(&pool, vpc, too_wide, None).await,
        Err(Error::InvalidSubnet(_))
    ));
    let host_bits: Ipv4Net = "172.16.10.5/24".parse().unwrap();
    assert!(matches!(
        try_alloc(&pool, vpc, host_bits, None).await,
        Err(Error::InvalidSubnet(_))
    ));
    let dup: Ipv4Net = "172.16.10.0/24".parse().unwrap();
    assert!(matches!(
        try_alloc(&pool, vpc, dup, None).await,
        Err(Error::SubnetTaken(_))
    ));
    let vpc_vni: Ipv4Net = "172.16.20.0/24".parse().unwrap();
    assert!(matches!(
        try_alloc(&pool, vpc, vpc_vni, Some(33)).await,
        Err(Error::VniTaken(33))
    ));
    let subnet_vni: Ipv4Net = "172.16.21.0/24".parse().unwrap();
    assert!(matches!(
        try_alloc(&pool, vpc, subnet_vni, Some(10)).await,
        Err(Error::VniTaken(10))
    ));
    // The range itself is still checked for the caller's range.
    let bad: Ipv4Net = "10.0.0.0/24".parse().unwrap();
    assert!(matches!(
        allocate_subnet_in(
            &mut pool.acquire().await.expect("conn"),
            Uuid::now_v7(),
            vpc,
            bad,
            None,
            None,
            true,
        )
        .await,
        Err(Error::InvalidRange(_))
    ));
    // Nothing but the first subnet was written.
    let n: i64 = sqlx::query_scalar("select count(*) from subnets")
        .fetch_one(&pool)
        .await
        .expect("count");
    assert_eq!(n, 1);
}

#[tokio::test]
async fn subnet_in_follows_the_callers_transaction() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let vpc = Uuid::now_v7();
    let a = Uuid::now_v7();
    // Rolled back: nothing is written, and the allocation can start again.
    let mut tx = pool.begin().await.expect("tx");
    allocate_subnet_in(&mut tx, a, vpc, DEFAULT_VPC_RANGE, None, None, true)
        .await
        .expect("alloc");
    tx.rollback().await.expect("rollback");
    let n: i64 = sqlx::query_scalar("select count(*) from subnets where id = $1")
        .bind(a)
        .fetch_one(&pool)
        .await
        .expect("count");
    assert_eq!(n, 0, "the rollback undid the allocation");
    // Committed: the row is there, and a retry adopts it.
    let mut tx = pool.begin().await.expect("tx");
    let first = allocate_subnet_in(&mut tx, a, vpc, DEFAULT_VPC_RANGE, None, None, true)
        .await
        .expect("alloc");
    tx.commit().await.expect("commit");
    let mut tx = pool.begin().await.expect("tx");
    let again = allocate_subnet_in(&mut tx, a, vpc, DEFAULT_VPC_RANGE, None, None, true)
        .await
        .expect("adopt");
    tx.commit().await.expect("commit");
    assert_eq!(first, again, "a retry reads back the stored allocation");
}

#[tokio::test]
async fn subnet_in_reports_a_lost_cidr_race() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let vpc = Uuid::now_v7();
    // The racer holds .4 uncommitted: A's snapshot (taken after the racer's
    // insert) still offers .4, and the insert is refused once the racer
    // commits.
    let mut racer = pool.begin().await.expect("racer tx");
    let racer_conn: &mut PgConnection = &mut racer;
    sqlx::query(
        "insert into subnets (id, vpc_id, cidr, vni, vnet_id) \
         values ($1, $2, '172.16.4.0/24', 99, 'nxracer4')",
    )
    .bind(Uuid::now_v7())
    .bind(vpc)
    .execute(racer_conn)
    .await
    .expect("racer row");
    let a = Uuid::now_v7();
    let a_tx = pool.begin().await.expect("a tx");
    let result = tokio::spawn(async move {
        let mut tx = a_tx;
        allocate_subnet_in(&mut tx, a, vpc, DEFAULT_VPC_RANGE, None, None, true).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    racer.commit().await.expect("racer commit");
    match result.await.expect("a task") {
        Err(Error::SubnetTaken(cidr)) => assert_eq!(cidr, "172.16.4.0/24"),
        other => panic!("expected a lost cidr race, got {other:?}"),
    }
}

#[tokio::test]
async fn release_vmid_in_follows_the_callers_transaction() {
    let Some((test, _replica)) = setup().await else {
        return;
    };
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(test.url())
        .await
        .expect("pool");
    let vmid = allocate_vmid(&pool, VmidPurpose::Vm, DEFAULT_VMID_MIN)
        .await
        .expect("allocate");
    // Rolled back: the VMID stays allocated.
    let mut tx = pool.begin().await.expect("begin");
    assert!(release_vmid_in(&mut tx, vmid).await.expect("release"));
    tx.rollback().await.expect("rollback");
    let count: i64 = sqlx::query_scalar("select count(*) from vmids where vmid = $1")
        .bind(vmid)
        .fetch_one(&pool)
        .await
        .expect("count");
    assert_eq!(count, 1, "rollback keeps the vmid");
    // Committed: gone, and a second release reports nothing to free.
    let mut tx = pool.begin().await.expect("begin");
    assert!(release_vmid_in(&mut tx, vmid).await.expect("release"));
    tx.commit().await.expect("commit");
    let mut tx = pool.begin().await.expect("begin");
    assert!(!release_vmid_in(&mut tx, vmid).await.expect("twice"));
    tx.commit().await.expect("commit");
}
