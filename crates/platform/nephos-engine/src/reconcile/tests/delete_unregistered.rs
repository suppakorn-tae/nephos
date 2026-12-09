//! Deleting resources whose kind has no registered provider (volume, image,
//! ip, secgroup, route, gateway, ...). With no provider there is no external
//! state the engine knows about, so delete = remove the row (issue #240).

use super::*;

#[tokio::test]
async fn delete_of_unregistered_kind_removes_the_row() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let now = now();
    let id = insert_resource(pool, "volume", 1, 1, Some(now)).await;
    let (name,): (String,) = sqlx::query_as("select name from resources where id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("read name");

    // No provider registered for any kind.
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), Registry::new());
    let outcome = reconciler.reconcile_resource(id).await.expect("delete");
    assert!(matches!(outcome, ReconcileOutcome::Deleting));

    // The row is gone.
    let (gone,): (i64,) = sqlx::query_as("select count(*) from resources where id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("count resource");
    assert_eq!(gone, 0);

    // The operation finished as succeeded. `operations.resource_id` is nulled
    // when the resource row is deleted (ON DELETE SET NULL), so identify it by
    // the copied `resource_name`.
    let (status,): (String,) = sqlx::query_as(
        "select status::text from operations where resource_name = $1 and action = 'reconcile'
         order by created_at desc limit 1",
    )
    .bind(&name)
    .fetch_one(pool)
    .await
    .expect("read operation");
    assert_eq!(status, "succeeded");

    // The step carries the no-provider message.
    let (step_name,): (String,) = sqlx::query_as(
        "select name from operation_steps os
         join operations o on os.operation_id = o.id
         where o.resource_name = $1 order by os.seq desc limit 1",
    )
    .bind(&name)
    .fetch_one(pool)
    .await
    .expect("read step");
    assert_eq!(
        step_name,
        "no provider for kind volume: nothing to clean up"
    );
}

#[tokio::test]
async fn parent_delete_finishes_when_child_kind_is_unregistered() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let now = now();

    // Parent (registered kind) marked for deletion, with a child whose kind
    // has no provider.
    let parent_id = insert_resource(pool, "fake", 1, 1, Some(now)).await;
    let child_id = insert_resource(pool, "volume", 1, 0, None).await;
    sqlx::query("update resources set parent_id = $1 where id = $2")
        .bind(parent_id)
        .bind(child_id)
        .execute(pool)
        .await
        .expect("link child");

    let (parent_name,): (String,) = sqlx::query_as("select name from resources where id = $1")
        .bind(parent_id)
        .fetch_one(pool)
        .await
        .expect("read parent name");
    let (child_name,): (String,) = sqlx::query_as("select name from resources where id = $1")
        .bind(child_id)
        .fetch_one(pool)
        .await
        .expect("read child name");

    let mut registry = Registry::new();
    registry.register(Box::new(IdempotentProvider));
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry);

    let outcome = reconciler
        .reconcile_resource(parent_id)
        .await
        .expect("reconcile");
    assert!(matches!(outcome, ReconcileOutcome::Deleting));

    // Both rows removed: child first (unregistered kind), then the parent.
    for id in [child_id, parent_id] {
        let exists: (bool,) =
            sqlx::query_as("select exists(select 1 from resources where id = $1)")
                .bind(id)
                .fetch_one(pool)
                .await
                .expect("check resource");
        assert!(!exists.0, "resource {id} removed");
    }

    // Parent's operation finished as succeeded.
    let (status,): (String,) = sqlx::query_as(
        "select status::text from operations where resource_name = $1 and action = 'reconcile'
         order by created_at desc limit 1",
    )
    .bind(&parent_name)
    .fetch_one(pool)
    .await
    .expect("read parent operation");
    assert_eq!(status, "succeeded");

    // Child's operation finished as succeeded with the no-provider step.
    // `operations.resource_id` is nulled when its row is deleted
    // (ON DELETE SET NULL), so identify it by the copied `resource_name`.
    let (cstatus,): (String,) = sqlx::query_as(
        "select status::text from operations where resource_name = $1 and action = 'reconcile'
         order by created_at desc limit 1",
    )
    .bind(&child_name)
    .fetch_one(pool)
    .await
    .expect("read child operation");
    assert_eq!(cstatus, "succeeded");
    let (cname,): (String,) = sqlx::query_as(
        "select name from operation_steps os
         join operations o on os.operation_id = o.id
         where o.resource_name = $1 order by os.seq desc limit 1",
    )
    .bind(&child_name)
    .fetch_one(pool)
    .await
    .expect("read child step");
    assert_eq!(cname, "no provider for kind volume: nothing to clean up");
}

#[tokio::test]
async fn reconcile_of_unregistered_kind_still_fails() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "volume", 2, 0, None).await;

    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), Registry::new());
    let err = reconciler
        .reconcile_resource(id)
        .await
        .expect_err("no provider");
    assert!(matches!(err, Error::ProviderNotRegistered(_)));
}
