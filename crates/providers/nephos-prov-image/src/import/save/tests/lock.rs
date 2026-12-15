//! A stale snapshot-delete lock settles a saved build, and an operator clearing it lets a retry finish.

use super::*;

#[tokio::test]
async fn stale_snapshot_delete_lock_settles_with_the_reservation_then_a_retry_releases_once() {
    let (_test, db, req) = fixture().await;
    let pool = db.pool();
    let (worker, state) = worker(&req, true, false).await;
    state.lock().unwrap().lock_source_after_clone = true;
    worker.queue_save(pool, &req).await.unwrap();

    // The build-owned snapshot cannot be deleted past the lock: no retry, no failure.
    worker.run(pool, req.build).await.unwrap();
    let identity = format!("nephos-uid-{}", req.source);
    let blocked = worker
        .pve
        .delete_image_source_snapshot(SOURCE, &identity, req.build)
        .await
        .unwrap_err();
    assert!(matches!(
        blocked,
        PveError::OperatorLockRequired { ref node, vmid: SOURCE, ref lock }
            if node == "node-1" && lock == "snapshot-delete"
    ));
    let settled: (String, Option<i32>, Option<String>) = sqlx::query_as(
        "select test_result::text, template_vmid, import_download_node
         from image_builds where id = $1",
    )
    .bind(req.build)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(settled.0, "failed");
    let reserved = settled.1.expect("the reservation is kept");
    assert_eq!(settled.2.as_deref(), Some("node-1"));
    age_clone_checkpoint(pool, req.build).await;
    worker.run(pool, req.build).await.unwrap();
    let reserved_now: bool =
        sqlx::query_scalar("select exists(select 1 from vmids where vmid = $1)")
            .bind(reserved)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(reserved_now);
    {
        let state = state.lock().unwrap();
        assert_eq!(state.snapshots.len(), 1);
        assert!(!state.guests.contains_key(&(reserved as u32)));
    }

    // The operator clears the lock: the same build finishes its cleanup once.
    state.lock().unwrap().source_lock = None;
    worker.run(pool, req.build).await.unwrap();
    worker.run(pool, req.build).await.unwrap();
    assert_save(pool, &req, "failed").await;
    let state = state.lock().unwrap();
    assert!(state.snapshots.is_empty());
    assert_eq!(
        state
            .calls
            .iter()
            .filter(|(id, step, _)| *id == SOURCE && step.starts_with("snapshot/"))
            .count(),
        1
    );
}
