use sqlx::types::ipnet::Ipv4Net;
use std::time::Duration;
use uuid::Uuid;

use crate::tests::setup;
use crate::*;
use sqlx::PgConnection;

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

pub(super) async fn vpcs_row<'e, E>(executor: E, id: Uuid, vni: i32, zone: &str)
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
async fn vpc_and_subnet_racing_for_the_same_vni_never_both_commit() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    // N: the lowest free VRF VNI on a fresh database (VRF_VNI_BASE = 1000).
    let n = VRF_VNI_BASE;
    let vpc_id = Uuid::now_v7();
    let subnet_id = Uuid::now_v7();
    let subnet_vpc = Uuid::now_v7();

    // tx A: allocate a VPC (picks N) and hold the transaction open.
    let mut tx_a = pool.begin().await.expect("tx a");
    let vni_a = allocate_vpc_in(&mut tx_a, vpc_id, "nxaaaaaa")
        .await
        .expect("a picks n");
    assert_eq!(vni_a, n, "tx A picks the lowest free VRF VNI");

    // tx B: ask for the same VNI as a subnet; it must block on the advisory lock.
    let tx_b = pool.begin().await.expect("tx b");
    let mut result = tokio::spawn(async move {
        let mut tx = tx_b;
        allocate_subnet_in(
            &mut tx,
            subnet_id,
            subnet_vpc,
            DEFAULT_VPC_RANGE,
            None,
            Some(n),
            true,
        )
        .await
    });

    // B must not finish while A still holds the VNI lock (NET-06).
    let blocked = tokio::time::timeout(Duration::from_millis(200), &mut result).await;
    assert!(
        blocked.is_err(),
        "tx B must block while tx A holds the VNI lock"
    );

    // Commit A releases the lock; B then observes the committed VNI and fails.
    tx_a.commit().await.expect("tx a commit");
    match result.await.expect("b task") {
        Err(Error::VniTaken(got)) => assert_eq!(got, n),
        other => panic!("expected Err(VniTaken({n})), got {other:?}"),
    }

    // N exists exactly once across vpcs.vrf_vni and subnets.vni.
    let count: i64 = sqlx::query_scalar(
        "select (select count(*) from vpcs where vrf_vni = $1) \
         + (select count(*) from subnets where vni = $1)",
    )
    .bind(n)
    .fetch_one(&pool)
    .await
    .expect("count");
    assert_eq!(count, 1, "N is held exactly once across vpcs and subnets");
}
