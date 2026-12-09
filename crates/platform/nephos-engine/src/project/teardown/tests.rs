//! Tests of the project teardown: delete requests and the finalize job.

use time::OffsetDateTime;

use super::*;
use crate::operations::Registry;
use crate::project::create_default_resources;
use crate::project::tests::{insert_project, test_db};
use crate::queue::Queue;
use crate::reconcile::{ReconcileOutcome, Reconciler};

/// Inserts a user to act as the deleting owner.
async fn insert_user(pool: &PgPool) -> Uuid {
    sqlx::query_scalar(
        "insert into users (username, first_name, last_name) values ('owner', 'O', 'W') returning id",
    )
    .fetch_one(pool)
    .await
    .expect("insert user")
}

/// A deleting project with its default VPC and subnet, plus a top-level
/// resource of a kind without a provider. Returns (project, vpc, subnet, other).
async fn project_with_resources(pool: &PgPool, name: &str) -> (Uuid, Uuid, Uuid, Uuid) {
    let project = insert_project(pool, name).await;
    let (vpc, subnet) =
        create_default_resources(pool, &Queue::new(pool), project, OffsetDateTime::now_utc())
            .await
            .expect("default resources");
    // The create jobs have run: only the delete request queues work now.
    sqlx::query("delete from jobs")
        .execute(pool)
        .await
        .expect("clear jobs");
    let other: Uuid = sqlx::query_scalar(
        "insert into resources (project_id, kind, name) values ($1, 'ip', 'ip-1') returning id",
    )
    .bind(project)
    .fetch_one(pool)
    .await
    .expect("insert top-level resource");
    sqlx::query("update projects set deleting_at = now() where id = $1")
        .bind(project)
        .execute(pool)
        .await
        .expect("mark project deleting");
    (project, vpc, subnet, other)
}

/// The `delete` operations, as (resource, operation, actor).
async fn delete_operations(pool: &PgPool, project: Uuid) -> Vec<(Uuid, Uuid, Option<Uuid>)> {
    sqlx::query_as(
        "select resource_id, id, actor_id from operations
         where project_id = $1 and action = 'delete' order by resource_id",
    )
    .bind(project)
    .fetch_all(pool)
    .await
    .expect("read operations")
}

/// The jobs, as (dedupe key, operation).
async fn jobs(pool: &PgPool) -> Vec<(String, Option<Uuid>)> {
    sqlx::query_as("select dedupe_key, operation_id from jobs order by dedupe_key")
        .fetch_all(pool)
        .await
        .expect("read jobs")
}

fn reconciler(pool: &PgPool) -> Reconciler {
    Reconciler::new(pool.clone(), Queue::new(pool), Registry::new())
}

#[tokio::test]
async fn request_delete_marks_top_level_and_enqueues() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let actor = insert_user(pool).await;
    let (project, vpc, subnet, other) = project_with_resources(pool, "teardown-marks").await;

    request_delete(pool, project, actor)
        .await
        .expect("request delete");

    let marked: Vec<(Uuid, bool, String)> = sqlx::query_as(
        "select id, deleting_at is not null, phase::text from resources
         where project_id = $1 order by id",
    )
    .bind(project)
    .fetch_all(pool)
    .await
    .expect("read resources");
    assert_eq!(marked.len(), 3);
    for (id, deleting, phase) in marked {
        if id == subnet {
            // A child is deleted by its parent's delete (ARC-08).
            assert!(!deleting, "the subnet is left to the VPC's delete");
        } else {
            assert!(deleting, "{id} is deleting");
            assert_eq!(phase, "deleting");
        }
    }

    let mut expected = vec![vpc, other];
    expected.sort();
    let operations = delete_operations(pool, project).await;
    assert_eq!(
        operations.iter().map(|o| o.0).collect::<Vec<_>>(),
        expected,
        "one delete operation per top-level resource"
    );
    assert!(operations.iter().all(|o| o.2 == Some(actor)));

    let mut want: Vec<(String, Option<Uuid>)> = operations
        .iter()
        .map(|(resource, op, _)| (format!("reconcile:{resource}"), Some(*op)))
        .collect();
    want.push((finalize_key(project), None));
    want.sort();
    assert_eq!(jobs(pool).await, want);

    let later: bool = sqlx::query_scalar(
        "select run_after > now() + interval '10 seconds' from jobs where dedupe_key = $1",
    )
    .bind(finalize_key(project))
    .fetch_one(pool)
    .await
    .expect("read finalize job");
    assert!(later, "the finalize job first looks in 15 s");
}

#[tokio::test]
async fn request_delete_twice_keeps_operations() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let actor = insert_user(pool).await;
    let (project, ..) = project_with_resources(pool, "teardown-twice").await;

    request_delete(pool, project, actor).await.expect("first");
    let operations = delete_operations(pool, project).await;
    let queued = jobs(pool).await;
    assert_eq!(operations.len(), 2);
    request_delete(pool, project, actor).await.expect("second");

    assert_eq!(delete_operations(pool, project).await, operations);
    assert_eq!(jobs(pool).await, queued);
}

#[tokio::test]
async fn finalize_waits_while_resources_remain() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let actor = insert_user(pool).await;
    let (project, ..) = project_with_resources(pool, "teardown-waits").await;
    request_delete(pool, project, actor).await.expect("request");

    assert_eq!(
        finalize(pool, project).await.expect("finalize"),
        Finalized::Waiting
    );
    let count: i64 = sqlx::query_scalar("select count(*) from resources where project_id = $1")
        .bind(project)
        .fetch_one(pool)
        .await
        .expect("count");
    assert_eq!(
        count, 3,
        "no row goes while its provider has not deleted it"
    );

    // Through the worker: only the finalize job is due. It is put back,
    // unleased, 15 s out, with a fresh retry budget.
    sqlx::query(
        "update jobs set run_after = now() + interval '1 hour' where resource_id is not null",
    )
    .execute(pool)
    .await
    .expect("hold resource jobs");
    sqlx::query("update jobs set run_after = now(), attempts = 3 where resource_id is null")
        .execute(pool)
        .await
        .expect("make finalize due");
    let outcome = reconciler(pool).run_once().await.expect("run finalize");
    assert!(matches!(outcome, Some(ReconcileOutcome::Waiting { .. })));
    let job: (bool, bool, i32) = sqlx::query_as(
        "select lease_owner is not null, run_after > now() + interval '10 seconds', attempts
         from jobs where dedupe_key = $1",
    )
    .bind(finalize_key(project))
    .fetch_one(pool)
    .await
    .expect("read finalize job");
    assert_eq!(job, (false, true, 0));
}

#[tokio::test]
async fn finalize_cleans_up_when_empty() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let actor = insert_user(pool).await;
    let project = insert_project(pool, "teardown-empty").await;
    // Not deleting: finalize leaves a live project alone.
    assert_eq!(
        finalize(pool, project).await.expect("live"),
        Finalized::Done
    );
    sqlx::query("update projects set deleting_at = now() where id = $1")
        .bind(project)
        .execute(pool)
        .await
        .expect("mark deleting");
    request_delete(pool, project, actor).await.expect("request");
    sqlx::query("update jobs set run_after = now()")
        .execute(pool)
        .await
        .expect("due");

    let outcome = reconciler(pool).run_once().await.expect("run finalize");
    assert_eq!(outcome, Some(ReconcileOutcome::Deleting));
    assert!(jobs(pool).await.is_empty(), "the finalize job ends");
    // Twice is the same; a missing project is nothing to do.
    assert_eq!(
        finalize(pool, project).await.expect("again"),
        Finalized::Done
    );
    assert_eq!(
        finalize(pool, Uuid::now_v7()).await.expect("missing"),
        Finalized::Done
    );
}
