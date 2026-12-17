//! Tests of the project teardown: delete requests and the finalize job.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use time::OffsetDateTime;

use super::*;
use crate::operations::{EngineResource, Provider, Registry, Step};
use crate::project::create_default_resources;
use crate::project::tests::{insert_project, test_db};
use crate::queue::{Queue, WorkerId};
use crate::reconcile::{ReconcileOutcome, Reconciler};

mod image;
mod project_row;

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
async fn request_delete_keeps_a_running_delete() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let actor = insert_user(pool).await;
    let (project, ..) = project_with_resources(pool, "teardown-twice").await;

    request_delete(pool, project, actor).await.expect("first");
    sqlx::query("update operations set status = 'running' where action = 'delete'")
        .execute(pool)
        .await
        .expect("start deleting");
    let operations = delete_operations(pool, project).await;
    let queued = jobs(pool).await;
    assert_eq!(operations.len(), 2);
    request_delete(pool, project, actor).await.expect("second");

    assert_eq!(delete_operations(pool, project).await, operations);
    assert_eq!(jobs(pool).await, queued);
}

/// A child provider that succeeds on the second delete attempt.
#[derive(Default)]
struct SubnetDelete(AtomicBool);

#[async_trait::async_trait]
impl Provider for SubnetDelete {
    fn kind(&self) -> &str {
        "subnet"
    }

    async fn reconcile(&self, _resource: &mut EngineResource) -> Step {
        panic!("a deleting subnet is never reconciled");
    }

    async fn delete(&self, _resource: &mut EngineResource) -> Step {
        if self.0.swap(true, Ordering::SeqCst) {
            Step::Done
        } else {
            Step::Error("subnet deletion failed".to_owned())
        }
    }
}

#[tokio::test]
async fn request_delete_retries_after_a_failed_delete() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let actor = insert_user(pool).await;
    let (project, vpc, subnet, _) = project_with_resources(pool, "teardown-retry").await;
    let mut registry = Registry::new();
    registry.register(Box::<SubnetDelete>::default());
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry);

    request_delete(pool, project, actor)
        .await
        .expect("first delete");
    sqlx::query("update jobs set run_after = now() + interval '1 hour' where resource_id is distinct from $1")
        .bind(vpc)
        .execute(pool)
        .await
        .expect("only the VPC delete is due");
    let first = delete_operations(pool, project).await;
    let failed = first
        .iter()
        .find(|(id, ..)| *id == vpc)
        .expect("VPC operation")
        .1;
    let outcome = reconciler.run_once().await.expect("run first delete");
    assert!(
        matches!(outcome, Some(ReconcileOutcome::Errored { reason }) if reason.contains("subnet deletion failed"))
    );
    let failed_status: String =
        sqlx::query_scalar("select status::text from operations where id = $1")
            .bind(failed)
            .fetch_one(pool)
            .await
            .expect("read failed operation");
    assert_eq!(failed_status, "failed");

    let (retry, repeated) = tokio::join!(
        request_delete(pool, project, actor),
        request_delete(pool, project, actor)
    );
    retry.expect("retry project delete");
    repeated.expect("repeat project delete");
    let operations = delete_operations(pool, project).await;
    assert_eq!(operations.len(), first.len() + 1);
    let (_, retry, retry_actor) = operations
        .into_iter()
        .find(|(id, op, _)| *id == vpc && *op != failed)
        .expect("new VPC delete operation");
    assert_eq!(retry_actor, Some(actor));
    assert!(
        jobs(pool)
            .await
            .contains(&(format!("reconcile:{vpc}"), Some(retry)))
    );

    let outcome = reconciler.run_once().await.expect("run retry");
    assert_eq!(outcome, Some(ReconcileOutcome::Deleting));
    let remaining: i64 = sqlx::query_scalar("select count(*) from resources where id in ($1, $2)")
        .bind(vpc)
        .bind(subnet)
        .fetch_one(pool)
        .await
        .expect("count remaining VPC and subnet rows");
    assert_eq!(remaining, 0);
}

#[tokio::test]
async fn a_stale_failed_delete_cannot_cancel_its_retry() {
    retry_after_stale_delete(false).await;
}

#[tokio::test]
async fn a_retry_preserves_successive_delete_progress_jobs() {
    retry_after_stale_delete(true).await;
}

async fn retry_after_stale_delete(progress: bool) {
    struct IpDelete(AtomicUsize, bool);

    #[async_trait::async_trait]
    impl Provider for IpDelete {
        fn kind(&self) -> &str {
            "ip"
        }

        async fn reconcile(&self, _: &mut EngineResource) -> Step {
            panic!("a deleting IP is never reconciled");
        }

        async fn delete(&self, _: &mut EngineResource) -> Step {
            match self.0.fetch_add(1, Ordering::SeqCst) {
                0 | 2 | 3 if self.1 => Step::Progress {
                    name: "remove network state",
                    outcome: crate::operations::StepOutcome::Ok,
                },
                0 => Step::Wait(Duration::from_secs(5), None),
                1 => Step::Error("IP deletion failed".to_owned()),
                _ => Step::Done,
            }
        }
    }

    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let actor = insert_user(pool).await;
    let (project, _, _, ip) = project_with_resources(pool, "teardown-stale-retry").await;
    request_delete(pool, project, actor)
        .await
        .expect("first delete");
    sqlx::query("update jobs set run_after = now() + interval '1 hour' where resource_id is distinct from $1")
        .bind(ip)
        .execute(pool)
        .await
        .expect("hold unrelated jobs");
    let mut registry = Registry::new();
    registry.register(Box::new(IpDelete(AtomicUsize::new(0), progress)));
    let queue = Queue::new(pool);
    let reconciler = Reconciler::new(pool.clone(), queue.clone(), registry);
    assert!(matches!(
        reconciler.run_once().await.expect("first run"),
        Some(ReconcileOutcome::Waiting { .. })
    ));
    sqlx::query("update jobs set run_after = now() - interval '1 second' where resource_id = $1")
        .bind(ip)
        .execute(pool)
        .await
        .expect("make continuation due");
    let job = queue
        .claim(&WorkerId::generate(), Duration::from_secs(15))
        .await
        .expect("claim continuation")
        .expect("continuation job");
    assert!(job.dedupe_key.starts_with(if progress {
        "reconcile:delete:"
    } else {
        "reconcile:wait:"
    }));
    let first = job.operation_id.expect("first delete operation");
    let failure = ReconcileOutcome::Errored {
        reason: "IP deletion failed".to_owned(),
    };
    assert_eq!(
        reconciler
            .reconcile_operation(ip, Some(first))
            .await
            .expect("persist failure before the worker crashes"),
        failure
    );
    if progress {
        request_delete(pool, project, actor)
            .await
            .expect("queue retry before reaping");
    }
    sqlx::query("update jobs set lease_expires_at = now() - interval '1 second' where id = $1")
        .bind(job.id)
        .execute(pool)
        .await
        .expect("expire the crashed worker's lease");
    assert_eq!(queue.reap_expired().await.expect("reap lease"), 1);

    request_delete(pool, project, actor)
        .await
        .expect("retry delete");
    let retry = delete_operations(pool, project)
        .await
        .into_iter()
        .find(|(id, op, _)| *id == ip && *op != first)
        .expect("new delete operation")
        .1;
    if progress {
        assert!(matches!(
            reconciler
                .run_once()
                .await
                .expect("run explicit retry first"),
            Some(ReconcileOutcome::Waiting { .. })
        ));
        assert!(jobs(pool).await.iter().any(|(_, op)| *op == Some(retry)));
    }
    assert_eq!(
        reconciler.run_once().await.expect("settle old job"),
        Some(failure)
    );
    let operation_status = |operation| async move {
        sqlx::query_scalar::<_, String>("select status::text from operations where id = $1")
            .bind(operation)
            .fetch_one(pool)
            .await
            .expect("read delete operation status")
    };
    if progress {
        assert!(matches!(
            reconciler
                .run_once()
                .await
                .expect("continue retry progress"),
            Some(ReconcileOutcome::Waiting { .. })
        ));
        assert_eq!(operation_status(retry).await, "running");
    } else {
        assert_eq!(operation_status(retry).await, "queued");
    }
    assert_eq!(
        reconciler.run_once().await.expect("run explicit retry"),
        Some(ReconcileOutcome::Deleting)
    );
    assert_eq!(operation_status(first).await, "failed");
    assert_eq!(operation_status(retry).await, "succeeded");
}

#[tokio::test]
async fn an_old_create_wait_does_not_take_over_an_explicit_delete() {
    #[derive(Default)]
    struct IpDelete(AtomicBool);

    #[async_trait::async_trait]
    impl Provider for IpDelete {
        fn kind(&self) -> &str {
            "ip"
        }

        async fn reconcile(&self, _: &mut EngineResource) -> Step {
            Step::Wait(Duration::from_secs(3_600), None)
        }

        async fn delete(&self, _: &mut EngineResource) -> Step {
            if self.0.swap(true, Ordering::SeqCst) {
                Step::Done
            } else {
                Step::Error("IP deletion failed".to_owned())
            }
        }
    }

    for retry_requested in [true, false] {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let project = insert_project(pool, "teardown-create-wait").await;
        let actor = insert_user(pool).await;
        let ip: Uuid = sqlx::query_scalar(
            "insert into resources (project_id, kind, name) values ($1, 'ip', 'ip-1') returning id",
        )
        .bind(project)
        .fetch_one(pool)
        .await
        .expect("insert IP");
        let mut tx = pool.begin().await.expect("create transaction");
        let create: Uuid = sqlx::query_scalar(
            "insert into operations (project_id, resource_id, resource_kind, resource_name, action)
             values ($1, $2, 'ip', 'ip-1', 'create') returning id",
        )
        .bind(project)
        .bind(ip)
        .fetch_one(&mut *tx)
        .await
        .expect("insert create operation");
        crate::reconcile::request_reconcile(&mut tx, ip, create)
            .await
            .expect("enqueue create");
        tx.commit().await.expect("commit create");

        let mut registry = Registry::new();
        registry.register(Box::<IpDelete>::default());
        let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry);
        assert!(matches!(
            reconciler.run_once().await.expect("run create"),
            Some(ReconcileOutcome::Waiting { .. })
        ));
        let delete_request = || async {
            let mut tx = pool.begin().await.expect("delete transaction");
            let id = crate::reconcile::request_delete(&mut tx, ip, Some(actor))
                .await
                .expect("request delete")
                .expect("delete operation");
            tx.commit().await.expect("commit delete");
            id
        };
        let first = delete_request().await;
        let failure = ReconcileOutcome::Errored {
            reason: "IP deletion failed".to_owned(),
        };
        assert_eq!(
            reconciler.run_once().await.expect("first delete"),
            Some(failure.clone())
        );
        let wait_key: String = sqlx::query_scalar(
            "update jobs set run_after = now() - interval '1 second'
             where operation_id = $1 returning dedupe_key",
        )
        .bind(create)
        .fetch_one(pool)
        .await
        .expect("make the create wait due before any retry");
        assert!(wait_key.starts_with("reconcile:wait:"));

        let operation = |id| async move {
            sqlx::query_as::<_, (String, String, Option<Uuid>, Vec<String>)>(
                "select action, status::text, actor_id,
                        array(select name from operation_steps where operation_id = $1 order by seq)
                 from operations where id = $1",
            )
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("read operation ownership and steps")
        };
        if retry_requested {
            let retry = delete_request().await;
            assert_ne!(first, retry);
            let stale = reconciler.run_once().await.expect("settle stale wait");
            assert_eq!(operation(create).await.1, "cancelled");
            let deletion = reconciler.run_once().await.expect("run explicit retry");
            assert_eq!(
                operation(retry).await,
                (
                    "delete".into(),
                    "succeeded".into(),
                    Some(actor),
                    vec!["delete".into()]
                )
            );
            assert_eq!(stale, Some(ReconcileOutcome::Current));
            assert_eq!(deletion, Some(ReconcileOutcome::Deleting));
            let create = operation(create).await;
            assert_eq!(create.1, "cancelled");
            assert_eq!(create.3, ["wait"]);
        } else {
            assert_eq!(
                reconciler.run_once().await.expect("settle stale wait"),
                Some(failure)
            );
            let create = operation(create).await;
            assert_eq!(create.1, "cancelled");
            assert_eq!(create.3, ["wait"]);
        }
        assert_eq!(operation(first).await.1, "failed");
    }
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
async fn finalize_puts_back_on_database_error() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let actor = insert_user(pool).await;
    let project = insert_project(pool, "teardown-database-error").await;
    sqlx::query("update projects set deleting_at = now() where id = $1")
        .bind(project)
        .execute(pool)
        .await
        .expect("mark project deleting");
    request_delete(pool, project, actor).await.expect("request");
    // Break finalize's resource lookup while leaving the queue usable.
    sqlx::query("alter table resources rename column project_id to unavailable_project_id")
        .execute(pool)
        .await
        .expect("inject database error");
    let reconciler = reconciler(pool);
    let mut all_waiting = true;
    for _ in 0..11 {
        sqlx::query("update jobs set run_after = now() where dedupe_key = $1")
            .bind(finalize_key(project))
            .execute(pool)
            .await
            .expect("make finalize due");
        all_waiting &= matches!(
            reconciler.run_once().await,
            Ok(Some(ReconcileOutcome::Waiting { .. }))
        );
    }

    let job: (bool, bool, i32) = sqlx::query_as(
        "select lease_owner is null, run_after > now() + interval '50 seconds', attempts
         from jobs where dedupe_key = $1",
    )
    .bind(finalize_key(project))
    .fetch_one(pool)
    .await
    .expect("finalize job still exists");
    assert_eq!(job, (true, true, 0));
    assert!(all_waiting);
}

#[tokio::test]
async fn finalize_survives_expired_leases_when_put_back_fails() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let actor = insert_user(pool).await;
    let project = insert_project(pool, "teardown-lease-expiry").await;
    sqlx::query("update projects set deleting_at = now() where id = $1")
        .bind(project)
        .execute(pool)
        .await
        .expect("mark project deleting");
    request_delete(pool, project, actor).await.expect("request");
    let job: Uuid =
        sqlx::query_scalar("update jobs set run_after = now() where dedupe_key = $1 returning id")
            .bind(finalize_key(project))
            .fetch_one(pool)
            .await
            .expect("make finalize due");
    sqlx::raw_sql(
        "alter table resources rename column project_id to unavailable_project_id;
         create function reject_put_back() returns trigger language plpgsql as $$
         begin
             raise exception 'injected put_back failure';
         end;
         $$;
         create trigger reject_put_back before update on jobs for each row
         when (old.lease_owner is not null and new.lease_owner is null and new.last_error is null)
         execute function reject_put_back();",
    )
    .execute(pool)
    .await
    .expect("inject finalize and put_back failures");

    let queue = Queue::new(pool);
    let reconciler = reconciler(pool);
    for _ in 0..12 {
        let error = reconciler.run_once().await.expect_err("put_back fails");
        assert!(
            error.to_string().contains("injected put_back failure"),
            "{error}"
        );
        sqlx::query("update jobs set lease_expires_at = now() - interval '1 second' where id = $1")
            .bind(job)
            .execute(pool)
            .await
            .expect("expire the lease");
        assert_eq!(queue.reap_expired().await.expect("reap"), 1);
    }
    let attempts: i32 = sqlx::query_scalar("select attempts from jobs where id = $1")
        .bind(job)
        .fetch_one(pool)
        .await
        .expect("finalizer remains queued");
    assert_eq!(attempts, 0);

    sqlx::raw_sql(
        "drop trigger reject_put_back on jobs;
         alter table resources rename column unavailable_project_id to project_id;",
    )
    .execute(pool)
    .await
    .expect("restore finalization");
    assert_eq!(
        reconciler
            .run_once()
            .await
            .expect("run recovered finalizer"),
        Some(ReconcileOutcome::Deleting)
    );
    assert!(
        jobs(pool).await.is_empty(),
        "the recovered finalizer completed"
    );
}

#[tokio::test]
async fn finalize_marks_unmarked_top_level_leftovers() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let actor = insert_user(pool).await;
    let (project, _, subnet, _) = project_with_resources(pool, "teardown-leftover").await;
    request_delete(pool, project, actor).await.expect("request");
    let leftover: Uuid = sqlx::query_scalar(
        "insert into resources (project_id, kind, name) values ($1, 'ip', 'late-ip') returning id",
    )
    .bind(project)
    .fetch_one(pool)
    .await
    .expect("insert late resource");

    // A concurrent API delete may hold this row while it waits on the project lock.
    let mut blocker = pool.begin().await.expect("begin concurrent delete");
    sqlx::query("select id from resources where id = $1 for update")
        .bind(leftover)
        .execute(&mut *blocker)
        .await
        .expect("lock leftover");
    let contested = tokio::time::timeout(Duration::from_secs(5), finalize(pool, project))
        .await
        .expect("finalize does not wait for the resource lock")
        .expect("finalize with contested leftover");
    assert_eq!(contested, Finalized::Waiting);
    assert_eq!(delete_operations(pool, project).await.len(), 2);
    blocker.rollback().await.expect("release resource lock");

    assert_eq!(
        finalize(pool, project).await.expect("finalize"),
        Finalized::Waiting
    );
    let marked: Vec<(Uuid, bool)> =
        sqlx::query_as("select id, deleting_at is not null from resources where id in ($1, $2)")
            .bind(subnet)
            .bind(leftover)
            .fetch_all(pool)
            .await
            .expect("read leftover and owned child");
    assert!(marked.contains(&(subnet, false)));
    assert!(marked.contains(&(leftover, true)));
    let operations = delete_operations(pool, project).await;
    assert_eq!(operations.len(), 3);
    let (_, operation, actor) = operations
        .iter()
        .find(|(id, ..)| *id == leftover)
        .expect("leftover delete operation");
    assert_eq!(*actor, None);
    let queued = jobs(pool).await;
    assert!(queued.contains(&(format!("reconcile:{leftover}"), Some(*operation))));

    assert_eq!(
        finalize(pool, project).await.expect("run again"),
        Finalized::Waiting
    );
    assert_eq!(delete_operations(pool, project).await, operations);
    assert_eq!(jobs(pool).await, queued);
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
