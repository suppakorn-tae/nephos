//! Queue tests: every test gets a fresh, migrated PostgreSQL database.
//!
//! Without a reachable test server (`NEPHOS_TEST_ADMIN_URL`, default the CI
//! `postgres:19` service) each test prints why and passes.

use std::collections::HashSet;
use std::time::Duration;

use nephos_store::{Database, TestDatabase};
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

use super::reap::REAP_DEAD_LETTER_LIMIT;
use super::*;

/// Now long enough for one queue step in a test.
const LEASE: Duration = Duration::from_secs(60);

/// A migrated database of its own, or `None` when no test server is reachable.
async fn database() -> Option<(TestDatabase, Database)> {
    let test = match TestDatabase::new().await {
        Ok(test) => test,
        Err(error) => {
            eprintln!("nephos-engine: no test Postgres (set NEPHOS_TEST_ADMIN_URL): {error}");
            return None;
        }
    };
    match Database::connect(test.url()).await {
        Ok(db) => Some((test, db)),
        Err(error) => {
            eprintln!("nephos-engine: cannot migrate the test database: {error}");
            None
        }
    }
}

fn worker(name: &str) -> WorkerId {
    WorkerId::new(name).expect("worker id")
}

async fn jobs_in_queue(pool: &PgPool) -> i64 {
    let (count,): (i64,) = sqlx::query_as("select count(*) from jobs")
        .fetch_one(pool)
        .await
        .expect("count jobs");
    count
}

/// A project resource, for the per-resource lease tests.
async fn make_resource(pool: &PgPool) -> Uuid {
    // The last 8 hex digits of a UUIDv7 are random (the first ones are time).
    let simple = Uuid::now_v7().simple().to_string();
    let suffix = simple[24..].to_owned();
    sqlx::query(
        "insert into resource_kinds (kind, service, display_name) \
         values ('vpc', 'network', 'VPC') on conflict (kind) do nothing",
    )
    .execute(pool)
    .await
    .expect("insert resource kind");
    let (project,): (Uuid,) =
        sqlx::query_as("insert into projects (name) values ($1) returning id")
            .bind(format!("p{suffix}"))
            .fetch_one(pool)
            .await
            .expect("insert project");
    let (resource,): (Uuid,) = sqlx::query_as(
        "insert into resources (project_id, kind, name) values ($1, 'vpc', $2) returning id",
    )
    .bind(project)
    .bind(format!("r{suffix}"))
    .fetch_one(pool)
    .await
    .expect("insert resource");
    resource
}

/// Hands a job's `run_after` to the past, as waiting would.
async fn make_due(pool: &PgPool, id: Uuid) {
    sqlx::query("update jobs set run_after = now() - interval '1 second' where id = $1")
        .bind(id)
        .execute(pool)
        .await
        .expect("make job due");
}

#[test]
fn channel_names_are_validated() {
    assert!(Queue::validate_channel(DEFAULT_CHANNEL).is_ok());
    assert!(Queue::validate_channel("another_queue_2").is_ok());
    assert!(Queue::validate_channel("").is_err());
    assert!(Queue::validate_channel("Bad-Name").is_err());
    assert!(Queue::validate_channel(&"a".repeat(64)).is_err());
}

#[tokio::test]
async fn enqueue_keeps_one_job_per_dedupe_key() {
    let Some((_test, db)) = database().await else {
        return;
    };
    let queue = Queue::new(db.pool());
    let job = NewJob::new("reconcile", "resource:abc");

    let first = queue.enqueue(&job).await.expect("first enqueue");
    let second = queue.enqueue(&job).await.expect("second enqueue");

    assert!(first.created, "the first call creates the job");
    assert!(!second.created, "the second call finds the live job");
    assert_eq!(second.id, first.id, "same job id");
    assert_eq!(jobs_in_queue(db.pool()).await, 1);
}

#[tokio::test]
async fn enqueue_in_rolls_back_with_the_transaction() {
    let Some((_test, db)) = database().await else {
        return;
    };
    let pool = db.pool();
    let queue = Queue::new(pool);

    let mut tx = pool.begin().await.expect("begin");
    let enqueued = queue
        .enqueue_in(&mut tx, &NewJob::new("reconcile", "rolled-back"))
        .await
        .expect("enqueue_in");
    assert!(
        enqueued.created,
        "the job is created inside the transaction"
    );
    tx.rollback().await.expect("rollback");

    assert_eq!(
        jobs_in_queue(pool).await,
        0,
        "no job row survives the rollback"
    );
}

#[tokio::test]
async fn run_after_holds_a_job_back() {
    let Some((_test, db)) = database().await else {
        return;
    };
    let queue = Queue::new(db.pool());
    let later = NewJob::new("reconcile", "later")
        .run_after(OffsetDateTime::now_utc() + time::Duration::seconds(600));
    let enqueued = queue.enqueue(&later).await.expect("enqueue");

    assert!(
        queue
            .claim(&worker("w1"), LEASE)
            .await
            .expect("claim")
            .is_none(),
        "a job due in ten minutes is not claimed"
    );
    make_due(db.pool(), enqueued.id).await;
    let claimed = queue
        .claim(&worker("w1"), LEASE)
        .await
        .expect("claim")
        .expect("the due job is claimable");
    assert_eq!(claimed.id, enqueued.id);
}

#[tokio::test]
async fn claim_and_complete_are_retry_safe() {
    let Some((_test, db)) = database().await else {
        return;
    };
    let queue = Queue::new(db.pool());
    let enqueued = queue
        .enqueue(&NewJob::new("reconcile", "one"))
        .await
        .expect("enqueue");
    let w1 = worker("w1");

    let job = queue
        .claim(&w1, LEASE)
        .await
        .expect("claim")
        .expect("one job is ready");
    assert_eq!(job.id, enqueued.id);
    assert_eq!(job.job_type, "reconcile");
    assert_eq!(job.attempts, 0);
    assert!(
        queue
            .claim(&worker("w2"), LEASE)
            .await
            .expect("claim")
            .is_none(),
        "a leased job cannot be claimed again"
    );

    assert!(
        !queue
            .complete(job.id, &worker("w2"))
            .await
            .expect("complete"),
        "another worker does not complete this job"
    );
    assert!(queue.complete(job.id, &w1).await.expect("complete"));
    assert!(
        !queue.complete(job.id, &w1).await.expect("complete"),
        "completing twice changes nothing"
    );
    assert_eq!(jobs_in_queue(db.pool()).await, 0);
}

#[tokio::test]
async fn fail_requeues_with_growing_backoff_and_exhausts() {
    let Some((_test, db)) = database().await else {
        return;
    };
    let queue = Queue::new(db.pool());
    let policy =
        RetryPolicy::new(3, Duration::from_secs(1), Duration::from_secs(30)).expect("valid policy");
    let w1 = worker("w1");
    let w2 = worker("w2");
    queue
        .enqueue(&NewJob::new("reconcile", "fails"))
        .await
        .expect("enqueue");
    let job = queue
        .claim(&w1, LEASE)
        .await
        .expect("claim")
        .expect("one job");

    let first = queue
        .fail(job.id, &w1, "pve said no", &policy)
        .await
        .expect("first failure");
    let FailOutcome::Requeued {
        attempts: 1,
        retry_in: first_wait,
    } = first
    else {
        panic!("a failure is requeued: {first:?}");
    };
    assert!(first_wait >= Duration::from_secs(1));

    // Replaying the failure changes nothing: the lease is already released.
    assert_eq!(
        queue
            .fail(job.id, &w1, "again", &policy)
            .await
            .expect("replayed failure"),
        FailOutcome::NotLeased
    );
    let (attempts, last_error): (i32, Option<String>) =
        sqlx::query_as("select attempts, last_error from jobs where id = $1")
            .bind(job.id)
            .fetch_one(db.pool())
            .await
            .expect("read the job");
    assert_eq!(attempts, 1, "a replayed failure does not count twice");
    assert_eq!(last_error.as_deref(), Some("pve said no"));

    // Until the backoff has passed the job is not claimable.
    let (in_backoff,): (bool,) =
        sqlx::query_as("select run_after > clock_timestamp() from jobs where id = $1")
            .bind(job.id)
            .fetch_one(db.pool())
            .await
            .expect("read the backoff");
    assert!(in_backoff, "the job waits for its backoff");
    make_due(db.pool(), job.id).await;
    let job = queue
        .claim(&w2, LEASE)
        .await
        .expect("claim")
        .expect("the retried job is claimable");
    assert_eq!(job.attempts, 1, "the attempt counter moved");

    let second = queue
        .fail(job.id, &w2, "pve said no again", &policy)
        .await
        .expect("second failure");
    let FailOutcome::Requeued {
        attempts: 2,
        retry_in: second_wait,
    } = second
    else {
        panic!("a second failure is requeued: {second:?}");
    };
    assert!(
        second_wait > first_wait,
        "each retry waits longer than the one before"
    );

    make_due(db.pool(), job.id).await;
    let job = queue
        .claim(&w2, LEASE)
        .await
        .expect("claim")
        .expect("the retried job is claimable");
    assert_eq!(
        queue
            .fail(job.id, &w2, "third time", &policy)
            .await
            .expect("third failure"),
        FailOutcome::Exhausted { attempts: 3 }
    );
    assert_eq!(
        jobs_in_queue(db.pool()).await,
        0,
        "an exhausted job leaves the queue"
    );
}

#[tokio::test]
async fn exhausting_a_delete_predecessor_preserves_its_successor() {
    let Some((_test, db)) = database().await else {
        return;
    };
    let pool = db.pool();
    let queue = Queue::new(pool);
    let resource = make_resource(pool).await;
    let operation: Uuid = sqlx::query_scalar(
        "insert into operations (resource_id, resource_kind, resource_name, action, status)
         values ($1, 'vpc', 'delete-progress', 'delete', 'running') returning id",
    )
    .bind(resource)
    .fetch_one(pool)
    .await
    .expect("insert delete operation");
    let worker = worker("delete-worker");
    let status = || async {
        sqlx::query_scalar::<_, String>("select status::text from operations where id = $1")
            .bind(operation)
            .fetch_one(pool)
            .await
            .expect("read delete status")
    };
    let expire_with_budget_spent = |id| async move {
        sqlx::query(
            "update jobs set attempts = $2, lease_expires_at = now() - interval '1 second'
             where id = $1",
        )
        .bind(id)
        .bind(REAP_DEAD_LETTER_LIMIT - 1)
        .execute(pool)
        .await
        .expect("expire worker lease at the retry limit");
    };

    queue
        .enqueue(
            &NewJob::new("reconcile", "predecessor")
                .for_resource(resource)
                .for_operation(operation),
        )
        .await
        .expect("enqueue predecessor");
    let predecessor = queue
        .claim(&worker, LEASE)
        .await
        .expect("claim")
        .expect("predecessor");
    let successor = queue
        .enqueue(
            &NewJob::new("reconcile", "successor")
                .for_resource(resource)
                .for_operation(operation),
        )
        .await
        .expect("commit successor before settling predecessor");

    expire_with_budget_spent(predecessor.id).await;
    assert_eq!(queue.reap_expired().await.expect("reap predecessor"), 1);
    assert_eq!(status().await, "running");
    let next = queue
        .claim(&worker, LEASE)
        .await
        .expect("claim")
        .expect("successor");
    assert_eq!(next.id, successor.id);

    expire_with_budget_spent(next.id).await;
    assert_eq!(queue.reap_expired().await.expect("reap last job"), 1);
    assert_eq!(status().await, "failed");
    assert_eq!(jobs_in_queue(pool).await, 0);
}

#[tokio::test]
async fn a_dead_workers_lease_is_reaped_and_reclaimed() {
    let Some((_test, db)) = database().await else {
        return;
    };
    let queue = Queue::new(db.pool());
    let w1 = worker("w1");
    let w2 = worker("w2");
    let enqueued = queue
        .enqueue(&NewJob::new("reconcile", "dies"))
        .await
        .expect("enqueue");
    let job = queue
        .claim(&w1, LEASE)
        .await
        .expect("claim")
        .expect("one job");

    // The worker dies without finishing: its lease runs out unannounced.
    sqlx::query("update jobs set lease_expires_at = now() - interval '1 second' where id = $1")
        .bind(job.id)
        .execute(db.pool())
        .await
        .expect("expire the lease");

    assert_eq!(queue.reap_expired().await.expect("reap"), 1);
    assert_eq!(queue.reap_expired().await.expect("reap again"), 0);

    let claimed = queue
        .claim(&w2, LEASE)
        .await
        .expect("claim")
        .expect("the reaped job is claimable again");
    assert_eq!(claimed.id, enqueued.id);
    assert_eq!(
        claimed.attempts, 1,
        "a reap counts as an attempt: retries stay bounded (ARC-03)"
    );
    assert_eq!(
        claimed.last_error.as_deref(),
        Some("lease expired without a completion")
    );
    assert!(queue.renew(claimed.id, &w2, LEASE).await.expect("renew"));
    assert!(
        !queue.renew(claimed.id, &w1, LEASE).await.expect("renew"),
        "the previous owner cannot revive the lease"
    );

    sqlx::query("update jobs set lease_expires_at = now() - interval '1 second' where id = $1")
        .bind(claimed.id)
        .execute(db.pool())
        .await
        .expect("expire the lease");
    assert!(
        !queue.renew(claimed.id, &w2, LEASE).await.expect("renew"),
        "an expired lease is not renewed"
    );
}

#[tokio::test]
async fn a_job_whose_lease_keeps_expiring_is_dead_lettered() {
    let Some((_test, db)) = database().await else {
        return;
    };
    for job in [
        NewJob::new("reconcile", "crashes"),
        NewJob::new(crate::project::FINALIZE_JOB, "project-finalize:invalid"),
        NewJob::new("reconcile", crate::project::finalize_key(Uuid::now_v7())),
    ] {
        assert_crash_loop_is_bounded(db.pool(), job).await;
    }
}

async fn assert_crash_loop_is_bounded(pool: &PgPool, job: NewJob) {
    let queue = Queue::new(pool);
    let enqueued = queue.enqueue(&job).await.expect("enqueue");

    // Crash-loop the job: claim it, let the lease expire, reap it — until the
    // reaped-attempt budget is spent. A handler that never completes must not
    // requeue forever (ARC-03).
    for _ in 0..REAP_DEAD_LETTER_LIMIT {
        let claimed = queue
            .claim(&worker("w"), LEASE)
            .await
            .expect("claim")
            .expect("the reaped job comes back");
        assert_eq!(claimed.id, enqueued.id);
        sqlx::query("update jobs set lease_expires_at = now() - interval '1 second' where id = $1")
            .bind(claimed.id)
            .execute(pool)
            .await
            .expect("expire the lease");
        assert_eq!(
            queue.reap_expired().await.expect("reap"),
            1,
            "each crash is reaped"
        );
    }

    // The budget is spent: nothing more to reap, claimable, or left behind.
    assert_eq!(queue.reap_expired().await.expect("reap again"), 0);
    assert!(
        queue
            .claim(&worker("w"), LEASE)
            .await
            .expect("claim")
            .is_none(),
        "no job survives the dead-letter budget"
    );
    let (count,): (i64,) = sqlx::query_as("select count(*) from jobs where id = $1")
        .bind(enqueued.id)
        .fetch_one(pool)
        .await
        .expect("count");
    assert_eq!(count, 0, "the crash-looping job was dead-lettered");
}

#[tokio::test]
async fn an_expired_finalizer_at_max_attempts_recovers_without_overflow() {
    let Some((_test, db)) = database().await else {
        return;
    };
    let pool = db.pool();
    let queue = Queue::new(pool);
    let key = crate::project::finalize_key(Uuid::now_v7());
    let job = queue
        .enqueue(&NewJob::new(crate::project::FINALIZE_JOB, key))
        .await
        .expect("enqueue finalizer");
    queue
        .claim(&worker("w1"), LEASE)
        .await
        .expect("claim")
        .expect("finalizer");
    sqlx::query(
        "update jobs set attempts = $2, lease_expires_at = now() - interval '1 second' where id = $1",
    )
    .bind(job.id)
    .bind(i32::MAX)
    .execute(pool)
    .await
    .expect("expire lease at maximum attempts");
    assert_eq!(queue.reap_expired().await.expect("reap"), 1);
    let reclaimed = queue
        .claim(&worker("w2"), LEASE)
        .await
        .expect("claim")
        .expect("finalizer");
    assert_eq!((reclaimed.id, reclaimed.attempts), (job.id, 0));
}

#[tokio::test]
async fn two_workers_racing_get_the_job_once() {
    let Some((_test, db)) = database().await else {
        return;
    };
    let queue = Queue::new(db.pool());
    queue
        .enqueue(&NewJob::new("reconcile", "contested"))
        .await
        .expect("enqueue");
    let left_worker = worker("left");
    let right_worker = worker("right");
    let (left, right) = tokio::join!(
        queue.claim(&left_worker, LEASE),
        queue.claim(&right_worker, LEASE)
    );
    let claimed = usize::from(left.expect("left claim").is_some())
        + usize::from(right.expect("right claim").is_some());
    assert_eq!(claimed, 1, "exactly one worker gets the job");
}

#[tokio::test]
async fn a_resource_has_one_leased_job_at_a_time() {
    let Some((_test, db)) = database().await else {
        return;
    };
    let queue = Queue::new(db.pool());
    let w1 = worker("w1");
    let w2 = worker("w2");
    let first_resource = make_resource(db.pool()).await;
    queue
        .enqueue(&NewJob::new("reconcile", "a").for_resource(first_resource))
        .await
        .expect("enqueue a");
    queue
        .enqueue(&NewJob::new("reconcile", "b").for_resource(first_resource))
        .await
        .expect("enqueue b");

    let job = queue
        .claim(&w1, LEASE)
        .await
        .expect("claim")
        .expect("the first job of the resource");
    assert!(
        job.resource_id == Some(first_resource),
        "the claimed job belongs to the resource"
    );
    assert!(
        queue.claim(&w2, LEASE).await.expect("claim").is_none(),
        "the second job of the same resource waits for the first"
    );

    let other_resource = make_resource(db.pool()).await;
    queue
        .enqueue(&NewJob::new("reconcile", "c").for_resource(other_resource))
        .await
        .expect("enqueue c");
    let parallel = queue
        .claim(&w2, LEASE)
        .await
        .expect("claim")
        .expect("another resource runs in parallel");
    assert_eq!(parallel.dedupe_key, "c");

    assert!(queue.complete(job.id, &w1).await.expect("complete"));
    let second = queue
        .claim(&w1, LEASE)
        .await
        .expect("claim")
        .expect("the resource is free again");
    assert_eq!(second.resource_id, Some(first_resource));
    assert_ne!(
        second.dedupe_key, job.dedupe_key,
        "the other job of the resource runs next"
    );
}

#[tokio::test]
async fn a_thousand_jobs_run_once() {
    const JOBS: usize = 1000;
    const WORKERS: usize = 8;
    let Some((_test, db)) = database().await else {
        return;
    };
    let queue = Queue::new(db.pool());
    for index in 0..JOBS {
        queue
            .enqueue(&NewJob::new("reconcile", format!("load:{index}")))
            .await
            .expect("enqueue");
    }

    let mut tasks = Vec::with_capacity(WORKERS);
    for index in 0..WORKERS {
        let queue = queue.clone();
        tasks.push(tokio::spawn(async move {
            let worker = WorkerId::new(format!("load-{index}")).expect("worker id");
            let mut seen = HashSet::new();
            while let Some(job) = queue.claim(&worker, LEASE).await.expect("claim") {
                assert!(seen.insert(job.id), "{} claimed twice", job.id);
                assert!(queue.complete(job.id, &worker).await.expect("complete"));
            }
            seen
        }));
    }
    let mut ran = HashSet::new();
    for task in tasks {
        for id in task.await.expect("worker task") {
            assert!(ran.insert(id), "job {id} ran twice");
        }
    }
    assert_eq!(ran.len(), JOBS, "every job ran exactly once");
    assert_eq!(jobs_in_queue(db.pool()).await, 0);
}

#[tokio::test]
async fn an_enqueue_wakes_a_listener() {
    let Some((_test, db)) = database().await else {
        return;
    };
    let queue = Queue::new(db.pool());
    let mut listener = queue.listener().await.expect("listener");
    assert_eq!(
        listener
            .wait(Duration::from_millis(100))
            .await
            .expect("wait"),
        Wake::Timeout
    );

    let enqueueing = queue.clone();
    let task =
        tokio::spawn(async move { enqueueing.enqueue(&NewJob::new("reconcile", "wake")).await });
    assert_eq!(
        listener
            .wait(Duration::from_secs(10))
            .await
            .expect("wait for the notification"),
        Wake::Notified
    );
    task.await.expect("enqueue task").expect("enqueue");
}

#[tokio::test]
async fn settle_completes_an_unchanged_job_once_and_reruns_a_changed_one() {
    let Some((_test, db)) = database().await else {
        return;
    };
    let pool = db.pool();
    let queue = Queue::new(pool);
    let (w, policy) = (worker("w"), RetryPolicy::default());
    let done = Settle::Succeeded {
        applied_generation: None,
    };

    queue
        .enqueue(&NewJob::new("reconcile", "k1"))
        .await
        .expect("enqueue");
    let job = queue.claim(&w, LEASE).await.expect("claim").expect("job");
    assert_eq!(
        queue.settle(&job, &w, done, &policy).await.expect("settle"),
        Settled::Completed
    );
    assert_eq!(
        queue.settle(&job, &w, done, &policy).await.expect("again"),
        Settled::NotLeased,
        "a second settle changes nothing"
    );
    assert_eq!(jobs_in_queue(pool).await, 0);

    // A write lands on the job while it is leased: it stays, due now.
    let resource = make_resource(pool).await;
    queue
        .enqueue(&NewJob::new("reconcile", "k2").for_resource(resource))
        .await
        .expect("enqueue");
    let job = queue.claim(&w, LEASE).await.expect("claim").expect("job");
    let (operation,): (Uuid,) = sqlx::query_as(
        "insert into operations (resource_kind, resource_name, action) \
         values ('vpc', 'x', 'update') returning id",
    )
    .fetch_one(pool)
    .await
    .expect("operation");
    sqlx::query("update jobs set operation_id = $2 where id = $1")
        .bind(job.id)
        .bind(operation)
        .execute(pool)
        .await
        .expect("swap operation");
    assert_eq!(
        queue.settle(&job, &w, done, &policy).await.expect("settle"),
        Settled::Rerun
    );
    assert_eq!(jobs_in_queue(pool).await, 1);
    let again = queue.claim(&w, LEASE).await.expect("claim").expect("job");
    assert_eq!((again.id, again.operation_id), (job.id, Some(operation)));
}
