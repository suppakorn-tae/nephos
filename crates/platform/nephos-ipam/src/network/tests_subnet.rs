use sqlx::PgPool;
use sqlx::types::ipnet::Ipv4Net;
use uuid::Uuid;

use super::tests::vpcs_row;
use crate::tests::setup;
use crate::*;
use sqlx::PgConnection;
use sqlx::postgres::PgPoolOptions;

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
