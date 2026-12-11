//! Tests for [`allocate_vmid_in`]: the VMID row commits or rolls back with
//! the caller's transaction, and a lost race is retried inside a savepoint.

use super::*;
use crate::tests::setup;

#[tokio::test]
async fn allocate_in_rolls_back_with_the_transaction() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let mut tx = pool.begin().await.expect("begin");
    let vmid = allocate_vmid_in(&mut tx, VmidPurpose::Vm, DEFAULT_VMID_MIN)
        .await
        .expect("allocate");
    assert_eq!(vmid, DEFAULT_VMID_MIN);
    tx.rollback().await.expect("rollback");
    let count: i64 = sqlx::query_scalar("select count(*) from vmids where vmid = $1")
        .bind(vmid)
        .fetch_one(&pool)
        .await
        .expect("count");
    assert_eq!(count, 0, "the rollback frees the VMID again");
    // The freed number is allocated again from the start.
    assert_eq!(
        allocate_vmid(&pool, VmidPurpose::Vm, DEFAULT_VMID_MIN)
            .await
            .expect("allocate again"),
        vmid
    );
}

#[tokio::test]
async fn allocate_in_commits_with_the_transaction() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let mut tx = pool.begin().await.expect("begin");
    let vmid = allocate_vmid_in(&mut tx, VmidPurpose::Gateway, DEFAULT_VMID_MIN)
        .await
        .expect("allocate");
    tx.commit().await.expect("commit");
    let count: i64 = sqlx::query_scalar("select count(*) from vmids where vmid = $1")
        .bind(vmid)
        .fetch_one(&pool)
        .await
        .expect("count");
    assert_eq!(count, 1, "the commit keeps the VMID");
    // The committed row is visible: the next allocation takes the one after.
    assert_eq!(
        allocate_vmid(&pool, VmidPurpose::Vm, DEFAULT_VMID_MIN)
            .await
            .expect("allocate"),
        vmid + 1
    );
}

#[tokio::test]
async fn allocate_in_after_a_lost_race_keeps_the_transaction_usable() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    // Another connection inserts `min` and holds the row lock until it
    // commits, so the allocation below either waits on that insert, loses
    // the race and retries in its savepoint, or simply sees the committed
    // row: both paths must return `min + 1` and leave the transaction usable.
    let mut blocker = pool.begin().await.expect("begin");
    sqlx::query("insert into vmids (vmid, purpose) values ($1, $2::vmid_purpose)")
        .bind(DEFAULT_VMID_MIN)
        .bind("vm")
        .execute(&mut *blocker)
        .await
        .expect("blocking insert");
    let committed = tokio::spawn(async move { blocker.commit().await.expect("blocker commit") });
    let mut tx = pool.begin().await.expect("begin");
    let vmid = allocate_vmid_in(&mut tx, VmidPurpose::Vm, DEFAULT_VMID_MIN)
        .await
        .expect("allocate after the lost race");
    assert_eq!(vmid, DEFAULT_VMID_MIN + 1);
    committed.await.expect("join blocker");
    // The transaction survived the race: a later statement on it succeeds.
    let ok: i32 = sqlx::query_scalar("select 1")
        .fetch_one(&mut *tx)
        .await
        .expect("later");
    assert_eq!(ok, 1);
    tx.commit().await.expect("commit");
}

#[tokio::test]
async fn allocate_in_refuses_min_below_default() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let mut tx = pool.begin().await.expect("begin");
    match allocate_vmid_in(&mut tx, VmidPurpose::Vm, DEFAULT_VMID_MIN - 1).await {
        Err(Error::InvalidVmidMin(min)) => assert_eq!(min, DEFAULT_VMID_MIN - 1),
        other => panic!("expected InvalidVmidMin, got {other:?}"),
    }
    // Nothing touched the transaction: it still commits.
    tx.commit().await.expect("commit");
}

#[tokio::test]
async fn volume_vmid_records_its_purpose() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let vmid = allocate_vmid(&pool, VmidPurpose::Volume, DEFAULT_VMID_MIN)
        .await
        .expect("allocate volume VMID");
    let purpose: String = sqlx::query_scalar("select purpose::text from vmids where vmid = $1")
        .bind(vmid)
        .fetch_one(&pool)
        .await
        .expect("read purpose");
    assert_eq!(purpose, "volume");
}
