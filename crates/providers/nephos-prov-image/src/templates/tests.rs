//! Tests for templates, trimming and the host cache (IMG-10/11/21).

use std::time::Duration;

use super::{
    CacheOutcome, HostTarget, SharedStorage, TrimCandidate, keep_builds, make_build_template,
    plan_trim, refresh_host_cache, trim_release, version_key,
};
use crate::builds::TestResult;
use crate::download::tests::Fake;
use crate::testutil::{Seed, fresh_db, seed_build, seed_release};
use sqlx::PgPool;
use uuid::Uuid;

fn shared() -> SharedStorage {
    SharedStorage {
        node: "node-1".into(),
        storage: "backup-nfs".into(),
        vmid_min: nephos_ipam::DEFAULT_VMID_MIN,
        task_timeout: Duration::from_secs(1),
    }
}

fn cand(label: TestResult, in_use: bool) -> TrimCandidate {
    TrimCandidate {
        id: Uuid::now_v7(),
        test_result: label,
        in_use,
    }
}

#[test]
fn trim_plan_keeps_newest_n_and_spares_pending_and_in_use() {
    let b = [
        cand(TestResult::Pending, false),
        cand(TestResult::Full, false),
        cand(TestResult::Failed, false),
        cand(TestResult::Basic, false),
        cand(TestResult::Full, true), // third bootable: over the limit but pinned
        cand(TestResult::Full, false),
    ];
    let gone = plan_trim(&b, 2);
    assert_eq!(gone, vec![b[2].id, b[5].id]);
    assert!(plan_trim(&b, 10).iter().all(|id| *id == b[2].id));
}

#[test]
fn releases_compare_by_number_not_text() {
    assert!(version_key("24.04") > version_key("22.04"));
    assert!(version_key("13") > version_key("9"));
}

async fn with_template(pool: &PgPool, rel: Uuid, serial: &str, mins: i32, label: &str) -> Uuid {
    seed_build(
        pool,
        rel,
        &Seed {
            serial,
            label,
            pulled_minutes: mins,
            ..Seed::default()
        },
    )
    .await
}

#[tokio::test]
async fn template_is_made_once_on_shared_storage() {
    let Some((_t, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let rel = seed_release(pool, "tpl").await;
    let build = with_template(pool, rel, "20261203", 0, "pending").await;
    let fake = Fake::default();

    let a = make_build_template(pool, &fake, &shared(), build)
        .await
        .expect("make");
    let b = make_build_template(pool, &fake, &shared(), build)
        .await
        .expect("again");
    assert_eq!(a, b, "same VMID on a retry");
    assert_eq!(
        fake.state(|s| (s.creates, s.vms.get(&a).copied())),
        (1, Some(true))
    );
    let stored: i32 = sqlx::query_scalar("select template_vmid from image_builds where id = $1")
        .bind(build)
        .fetch_one(pool)
        .await
        .expect("row");
    assert_eq!(u32::try_from(stored).ok(), Some(a));
}

#[tokio::test]
async fn a_crash_between_create_and_tag_is_finished_with_the_same_token() {
    let Some((_t, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let rel = seed_release(pool, "tpl-crash").await;
    let build = with_template(pool, rel, "20261203", 0, "pending").await;
    let fake = Fake::default();
    let open = |pool: PgPool| async move {
        sqlx::query_as::<_, (Option<Uuid>, bool)>(
            "select template_create_token, template_created_at is not null \
             from image_builds where id = $1",
        )
        .bind(build)
        .fetch_one(&pool)
        .await
        .expect("row")
    };

    // dies after the VM exists but before it is tagged
    fake.state(|s| s.fail_finish = true);
    assert!(
        make_build_template(pool, &fake, &shared(), build)
            .await
            .is_err()
    );
    let (token, done) = open(pool.clone()).await;
    let token = token.expect("the token was recorded before Proxmox was asked");
    assert!(!done, "the create is still open");
    assert_eq!(
        fake.state(|s| s.untagged.values().copied().next()),
        Some(token)
    );

    // the retry creates nothing, finishes the open create with the same token
    fake.state(|s| s.fail_finish = false);
    let vmid = make_build_template(pool, &fake, &shared(), build)
        .await
        .expect("retry");
    assert_eq!(open(pool.clone()).await, (Some(token), true));
    assert_eq!(
        fake.state(|s| (s.creates, s.untagged.len(), s.vms.get(&vmid).copied())),
        (1, 0, Some(true))
    );

    // a finished create is never reopened: no second create, same token
    let again = make_build_template(pool, &fake, &shared(), build)
        .await
        .expect("again");
    assert_eq!(again, vmid);
    assert_eq!(open(pool.clone()).await, (Some(token), true));
    assert_eq!(fake.state(|s| s.creates), 1);
}

#[tokio::test]
async fn a_template_that_predates_the_create_token_counts_as_done() {
    let Some((_t, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let rel = seed_release(pool, "tpl-old").await;
    // a build row from before migration 0005: it owns a VMID whose VM exists
    // and is tagged, with no create token and no created-at
    let build = seed_build(
        pool,
        rel,
        &Seed {
            serial: "20261101",
            label: "full",
            template_vmid: Some(10_500),
            ..Seed::default()
        },
    )
    .await;
    let fake = Fake::default();
    fake.state(|s| {
        s.vms.insert(10_500, false);
    });

    let vmid = make_build_template(pool, &fake, &shared(), build)
        .await
        .expect("an existing tagged template is not refused");
    assert_eq!(vmid, 10_500);
    let done: bool = sqlx::query_scalar(
        "select template_created_at is not null from image_builds where id = $1",
    )
    .bind(build)
    .fetch_one(pool)
    .await
    .expect("row");
    assert!(done);
    assert_eq!(
        fake.state(|s| (s.creates, s.vms.get(&10_500).copied())),
        (0, Some(true)),
        "no second create; it is made a template"
    );
}

async fn put_template(pool: &PgPool, fake: &Fake, build: Uuid) -> u32 {
    make_build_template(pool, fake, &shared(), build)
        .await
        .expect("template")
}

#[tokio::test]
async fn trim_keeps_n_builds_and_never_a_build_a_vm_uses() {
    let Some((_t, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let rel = seed_release(pool, "trim").await; // keeps 3
    let fake = Fake::default();
    let mut ids = Vec::new();
    for (i, serial) in ["1", "2", "3", "4", "5"].iter().enumerate() {
        // serial 5 is the newest
        let id = with_template(
            pool,
            rel,
            serial,
            i32::try_from(5 - i).unwrap_or(0) * 10,
            "full",
        )
        .await;
        put_template(pool, &fake, id).await;
        ids.push(id);
    }
    assert_eq!(keep_builds(pool, rel).await.expect("keep"), 3);
    // The oldest build is pinned by a VM: trimming must leave it alone.
    pin_by_vm(pool, ids[0]).await;

    let first = trim_release(pool, &fake, &shared(), rel)
        .await
        .expect("trim");
    let again = trim_release(pool, &fake, &shared(), rel)
        .await
        .expect("trim again");
    assert_eq!(first, vec![ids[1]], "serial 2 goes; serial 1 is pinned");
    assert!(again.is_empty(), "second run finds nothing to do");
    assert_eq!(fake.state(|s| s.vms.len()), 4);
    let left: i64 = sqlx::query_scalar(
        "select count(*) from image_builds where release_id = $1 and removed_at is null",
    )
    .bind(rel)
    .fetch_one(pool)
    .await
    .expect("count");
    assert_eq!(left, 4);
}

/// Pins a build the way a VM does: a `virtual_machines` row naming it. The
/// row's other references are not the point here, so they are not enforced.
async fn pin_by_vm(pool: &PgPool, build: Uuid) {
    let mut tx = pool.begin().await.expect("tx");
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *tx)
        .await
        .expect("relax");
    sqlx::query(
        "insert into virtual_machines (id, vmid, subnet_id, image_build_id, vcpu, memory_mib, \
         boot_disk_gib, boot_storage_class_id, mac_address, login_user) \
         values (uuidv7(), 10999, uuidv7(), $1, 1, 512, 10, uuidv7(), '02:00:00:00:00:01', 'ubuntu')",
    )
    .bind(build)
    .execute(&mut *tx)
    .await
    .expect("vm row");
    tx.commit().await.expect("commit");
}

async fn host(pool: &PgPool, name: &str) -> HostTarget {
    let host_id: Uuid = sqlx::query_scalar(
        "insert into hosts (name, pve_node, cpu_threads, memory_mib) values ($1, $1, 8, 32768) returning id",
    )
    .bind(name)
    .fetch_one(pool)
    .await
    .expect("host");
    let storage_id: Uuid = sqlx::query_scalar(
        "insert into host_storages (host_id, pve_storage) values ($1, 'local-zfs') returning id",
    )
    .bind(host_id)
    .fetch_one(pool)
    .await
    .expect("storage");
    HostTarget {
        host_id,
        node: name.into(),
        storage: "local-zfs".into(),
        storage_id,
    }
}

async fn full_build(pool: &PgPool, fake: &Fake, rel: Uuid, serial: &str, mins: i32) -> (Uuid, u32) {
    let id = with_template(pool, rel, serial, mins, "full").await;
    (id, put_template(pool, fake, id).await)
}

#[tokio::test]
async fn host_cache_holds_one_template_and_follows_the_newest_build() {
    let Some((_t, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let rel = seed_release(pool, "cache").await;
    let fake = Fake::default();
    let host = host(pool, "node-1").await;

    let none = refresh_host_cache(pool, &fake, &shared(), &host, "ubuntu")
        .await
        .expect("empty");
    assert_eq!(none, CacheOutcome::NothingToCache);

    let (old, old_tpl) = full_build(pool, &fake, rel, "1", 60).await;
    let first = refresh_host_cache(pool, &fake, &shared(), &host, "ubuntu")
        .await
        .expect("cache");
    let CacheOutcome::Cached { build_id, vmid } = first else {
        panic!("{first:?}")
    };
    assert_eq!(build_id, old);
    let again = refresh_host_cache(pool, &fake, &shared(), &host, "ubuntu")
        .await
        .expect("again");
    assert_eq!(again, CacheOutcome::Unchanged);
    assert_eq!(
        fake.state(|s| s.clones.clone()),
        vec![(old_tpl, vmid, Some("node-1".into()))]
    );

    let (new, _) = full_build(pool, &fake, rel, "2", 0).await;
    let moved = refresh_host_cache(pool, &fake, &shared(), &host, "ubuntu")
        .await
        .expect("replace");
    let CacheOutcome::Cached {
        build_id,
        vmid: new_vmid,
    } = moved
    else {
        panic!("{moved:?}")
    };
    assert_eq!(build_id, new);
    assert!(
        fake.state(|s| !s.vms.contains_key(&vmid)),
        "the old cache copy is gone"
    );
    let rows: Vec<(Uuid, i32)> =
        sqlx::query_as("select build_id, template_vmid from host_image_cache")
            .fetch_all(pool)
            .await
            .expect("rows");
    assert_eq!(rows, vec![(new, i32::try_from(new_vmid).expect("vmid"))]);
}

#[tokio::test]
async fn a_cached_build_is_not_trimmed() {
    let Some((_t, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let rel = seed_release(pool, "cachetrim").await;
    sqlx::query("update image_releases set keep_builds = 1 where id = $1")
        .bind(rel)
        .execute(pool)
        .await
        .expect("keep one");
    let fake = Fake::default();
    let host = host(pool, "node-2").await;
    let (old, _) = full_build(pool, &fake, rel, "1", 60).await;
    refresh_host_cache(pool, &fake, &shared(), &host, "ubuntu")
        .await
        .expect("cache");
    let (new, _) = full_build(pool, &fake, rel, "2", 0).await;
    let gone = trim_release(pool, &fake, &shared(), rel)
        .await
        .expect("trim");
    assert!(gone.is_empty(), "{old} is cached, {new} is the newest");
}
