//! Crashed catalog clones: the destination and its reservation survive a restart.

use super::*;

#[tokio::test]
async fn crashed_clone_reclaims_only_its_reserved_guest_and_disk() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let (_, _, copy) = seed(pool, "manual").await;
    let (worker, pve) = fake_worker(Mode::CrashedClone).await;

    assert!(matches!(
        worker.run(pool, copy.build_id).await,
        Err(crate::import::Error::CopyPending)
    ));
    let target = pve.lock().unwrap().target;
    assert_eq!(
        copy_state(pool, copy.build_id).await,
        ("pending".to_owned(), Some(target as i32), false, 2)
    );
    {
        let mut fake = pve.lock().unwrap();
        assert!(fake.target_exists && fake.target_disk);
        assert!(fake.deleted_guests.is_empty());
        fake.mutation_active = false;
    }

    worker.run(pool, copy.build_id).await.unwrap();
    worker.run(pool, copy.build_id).await.unwrap();
    assert_eq!(
        copy_state(pool, copy.build_id).await,
        ("failed".to_owned(), None, false, 1)
    );
    let fake = pve.lock().unwrap();
    assert_eq!(fake.clone_requests, 1);
    assert_eq!(fake.template_requests, 0);
    assert_eq!(fake.deleted_guests, [target]);
    assert_eq!(fake.removed_disks, 1);
    assert!(!fake.target_exists && !fake.target_disk);
    assert!(fake.source_exists);
}

#[tokio::test]
async fn crashed_clone_locked_out_of_the_pool_surfaces_an_operator_action() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let (_, _, copy) = seed(pool, "manual").await;
    let (worker, pve) = fake_worker(Mode::CrashedCloneLocked).await;

    assert!(matches!(
        worker.run(pool, copy.build_id).await,
        Err(crate::import::Error::CopyPending)
    ));
    let target = {
        let mut fake = pve.lock().unwrap();
        fake.mutation_active = false;
        fake.target
    };

    // The destination never joined the pool and Proxmox left `lock: clone` on
    // it. Only root@pam may pass `skiplock`, so the worker must settle the build
    // instead of looping DELETE attempts that Proxmox refuses.
    worker.run(pool, copy.build_id).await.unwrap();
    assert_eq!(
        copy_state(pool, copy.build_id).await,
        ("failed".to_owned(), Some(target as i32), false, 2)
    );
    let attempt_kept: bool =
        sqlx::query_scalar("select catalog_copy ? 'attempt' from image_builds where id = $1")
            .bind(copy.build_id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(attempt_kept, "the stranded attempt stays traceable");
    {
        let fake = pve.lock().unwrap();
        assert_eq!(fake.guest_deletes, 0, "no destroy was attempted");
        assert!(fake.deleted_guests.is_empty());
        assert!(fake.target_exists && fake.target_disk);
    }

    // Nothing retries on its own: a later run finds the build settled.
    worker.run(pool, copy.build_id).await.unwrap();
    let fake = pve.lock().unwrap();
    assert_eq!(fake.guest_deletes, 0);
    assert_eq!(fake.clone_requests, 1);
    assert!(fake.target_exists && fake.target_disk);
}

#[tokio::test]
async fn crashed_clone_out_of_pool_settles_without_retry() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let (_, _, copy) = seed(pool, "manual").await;
    let (worker, pve) = fake_worker(Mode::CrashedCloneOutOfPool).await;

    assert!(matches!(
        worker.run(pool, copy.build_id).await,
        Err(crate::import::Error::CopyPending)
    ));
    let target = {
        let mut fake = pve.lock().unwrap();
        fake.mutation_active = false;
        fake.target
    };

    // The destination is named and unlocked but never joined the pool, so the
    // scoped token's DELETE would be refused with 403. The worker must settle
    // the build as an operator condition instead of retrying the destroy.
    worker.run(pool, copy.build_id).await.unwrap();
    assert_eq!(
        copy_state(pool, copy.build_id).await,
        ("failed".to_owned(), Some(target as i32), false, 2)
    );
    let attempt_kept: bool =
        sqlx::query_scalar("select catalog_copy ? 'attempt' from image_builds where id = $1")
            .bind(copy.build_id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(attempt_kept, "the stranded attempt stays traceable");
    {
        let fake = pve.lock().unwrap();
        assert_eq!(fake.guest_deletes, 0, "no destroy was attempted");
        assert!(fake.deleted_guests.is_empty());
        assert!(fake.target_exists && fake.target_disk);
    }

    // Nothing retries on its own: a later run finds the build settled.
    worker.run(pool, copy.build_id).await.unwrap();
    let fake = pve.lock().unwrap();
    assert_eq!(fake.guest_deletes, 0);
    assert_eq!(fake.clone_requests, 1);
    assert!(fake.target_exists && fake.target_disk);
}

#[tokio::test]
async fn crashed_clone_keeps_its_reservation_when_cleanup_is_refused() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let (_, _, copy) = seed(pool, "manual").await;
    let (worker, pve) = fake_worker(Mode::CrashedClone).await;
    assert!(worker.run(pool, copy.build_id).await.is_err());
    let target = {
        let mut fake = pve.lock().unwrap();
        fake.mutation_active = false;
        fake.foreign_references_target = true;
        fake.target
    };

    // A foreign guest references the clone's disk: the reference scan refuses
    // before any delete is attempted, and the build stays pending.
    let refused = worker.run(pool, copy.build_id).await.unwrap_err();
    assert!(
        matches!(
            refused,
            crate::import::Error::Save(crate::import::SaveError::Pve(pve_client::Error::Guard(_)))
        ),
        "{refused}"
    );
    assert_eq!(
        copy_state(pool, copy.build_id).await,
        ("pending".to_owned(), Some(target as i32), false, 2)
    );

    // The clone is outside the pool: operator action settles the build as
    // failed, keeps the reservation and attempt, and no delete is attempted.
    {
        let mut fake = pve.lock().unwrap();
        fake.foreign_references_target = false;
        fake.target_pool = None;
    }
    worker.run(pool, copy.build_id).await.unwrap();
    assert_eq!(
        copy_state(pool, copy.build_id).await,
        ("failed".to_owned(), Some(target as i32), false, 2)
    );
    let attempt_kept: bool =
        sqlx::query_scalar("select catalog_copy ? 'attempt' from image_builds where id = $1")
            .bind(copy.build_id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(attempt_kept, "the stranded attempt stays traceable");
    {
        let fake = pve.lock().unwrap();
        assert_eq!(fake.guest_deletes, 0, "no destroy was attempted");
        assert!(fake.deleted_guests.is_empty());
        assert!(fake.target_exists && fake.target_disk);
    }

    // Nothing retries on its own: a later run finds the build settled.
    worker.run(pool, copy.build_id).await.unwrap();
    let fake = pve.lock().unwrap();
    assert_eq!(fake.guest_deletes, 0);
    assert_eq!(fake.clone_requests, 1);
    assert!(fake.target_exists && fake.target_disk);
}
