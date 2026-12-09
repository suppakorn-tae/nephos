use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use nephos_store::sdn_apply::{lock, progress, request};
use nephos_store::{Database, TestDatabase};
use sqlx::PgPool;

use super::*;

/// A fresh migrated test database and a pool to it. The `TestDatabase`
/// handle must stay alive (bound to `_test`) for the whole test, otherwise
/// the database is dropped out from under the pool.
async fn test_db() -> Option<(TestDatabase, PgPool)> {
    let test = match TestDatabase::new().await {
        Ok(t) => t,
        Err(e) => {
            eprintln!("nephos-engine: no test Postgres (set NEPHOS_TEST_ADMIN_URL): {e}");
            return None;
        }
    };
    let db = Database::connect(test.url())
        .await
        .expect("connect and migrate");
    let pool = db.pool().clone();
    Some((test, pool))
}

/// A fake Proxmox SDN client: counts `apply` calls and reports whatever task
/// state the test sets.
#[derive(Debug, Clone)]
struct FakeClusterSdn {
    apply_count: Arc<AtomicU32>,
    state: Arc<Mutex<TaskState>>,
    fail_apply: Arc<Mutex<bool>>,
    last_upid: Arc<Mutex<Option<String>>>,
}

impl Default for FakeClusterSdn {
    fn default() -> Self {
        Self {
            apply_count: Arc::new(AtomicU32::new(0)),
            state: Arc::new(Mutex::new(TaskState::Done)),
            fail_apply: Arc::new(Mutex::new(false)),
            last_upid: Arc::new(Mutex::new(None)),
        }
    }
}

impl FakeClusterSdn {
    fn new() -> Self {
        Self::default()
    }

    fn apply_count(&self) -> u32 {
        self.apply_count.load(Ordering::Relaxed)
    }

    /// The task state `task_state` answers.
    fn set_state(&self, state: TaskState) {
        *self.state.lock().expect("fake lock") = state;
    }

    /// Make `apply` return an error while set.
    fn fail_apply(&self, on: bool) {
        *self.fail_apply.lock().expect("fake lock") = on;
    }
}

#[async_trait::async_trait]
impl ClusterSdn for FakeClusterSdn {
    async fn apply(&self) -> Result<String, String> {
        let n = self.apply_count.fetch_add(1, Ordering::Relaxed) + 1;
        if *self.fail_apply.lock().expect("fake lock") {
            return Err("apply refused".into());
        }
        let upid = format!("UPID:node-1:0001:{n:04X}:00000000:00000000:reloadnetwork::root@pam:");
        *self.last_upid.lock().expect("fake lock") = Some(upid.clone());
        Ok(upid)
    }

    async fn task_state(&self, _upid: &str) -> Result<TaskState, String> {
        Ok(self.state.lock().expect("fake lock").clone())
    }
}

fn app(pool: PgPool) -> (SdnApplier, Arc<FakeClusterSdn>) {
    let fake = Arc::new(FakeClusterSdn::new());
    (
        SdnApplier::new(pool.clone(), Arc::clone(&fake) as Arc<dyn ClusterSdn>),
        fake,
    )
}

#[tokio::test]
async fn ten_requests_inside_the_debounce_cause_one_apply() {
    let Some((_test, pool)) = test_db().await else {
        return;
    };
    let (applier, fake) = app(pool.clone());

    // Ten requests inside the debounce window: nothing is applied yet.
    for _ in 0..10 {
        request(&pool).await.unwrap();
    }
    assert_eq!(applier.tick().await.unwrap(), Tick::Idle);
    assert_eq!(fake.apply_count(), 0);

    // Backdate the last request so the debounce passes.
    sqlx::query("UPDATE sdn_apply SET last_requested_at = now() - interval '4 seconds'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(applier.tick().await.unwrap(), Tick::Started { seq: 10 });
    assert_eq!(fake.apply_count(), 1);

    // The task finishes: applied_seq reaches the requested ticket.
    fake.set_state(TaskState::Done);
    assert_eq!(applier.tick().await.unwrap(), Tick::Applied { seq: 10 });
    assert_eq!(fake.apply_count(), 1);

    let (applied, last_error) = progress(&pool).await.unwrap();
    assert_eq!(applied, 10);
    assert_eq!(last_error, None);
}

#[tokio::test]
async fn constant_requests_still_apply_after_max_wait() {
    let Some((_test, pool)) = test_db().await else {
        return;
    };
    let (applier, fake) = app(pool.clone());

    // Two requests keep `last_requested_at` fresh, so the debounce never
    // passes on its own.
    request(&pool).await.unwrap();
    request(&pool).await.unwrap();
    assert_eq!(applier.tick().await.unwrap(), Tick::Idle);
    assert_eq!(fake.apply_count(), 0);

    // But the oldest request has been pending past MAX_WAIT: apply anyway.
    sqlx::query("UPDATE sdn_apply SET first_pending_at = now() - interval '16 seconds'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(applier.tick().await.unwrap(), Tick::Started { seq: 2 });
    assert_eq!(fake.apply_count(), 1);
}

#[tokio::test]
async fn a_failed_apply_is_reported_and_retried_after_the_backoff() {
    let Some((_test, pool)) = test_db().await else {
        return;
    };
    let (applier, fake) = app(pool.clone());

    request(&pool).await.unwrap();
    // Backdate the request so the debounce passes and the applier applies.
    sqlx::query("UPDATE sdn_apply SET last_requested_at = now() - interval '4 seconds'")
        .execute(&pool)
        .await
        .unwrap();
    fake.fail_apply(true);

    // The apply fails: reported, backoff set, no apply_seq progress.
    assert_eq!(
        applier.tick().await.unwrap(),
        Tick::Failed {
            error: "apply refused".into()
        }
    );
    assert_eq!(fake.apply_count(), 1);
    let (applied, last_error) = progress(&pool).await.unwrap();
    assert_eq!(applied, 0);
    assert_eq!(last_error.as_deref(), Some("apply refused"));

    // Before the backoff elapses: Idle, no second apply.
    assert_eq!(applier.tick().await.unwrap(), Tick::Idle);
    assert_eq!(fake.apply_count(), 1);

    // Backdate retry_after so the backoff elapses, then the apply retries.
    sqlx::query("UPDATE sdn_apply SET retry_after = now() - interval '11 seconds'")
        .execute(&pool)
        .await
        .unwrap();
    fake.fail_apply(false);
    assert_eq!(applier.tick().await.unwrap(), Tick::Started { seq: 1 });
    assert_eq!(fake.apply_count(), 2);

    fake.set_state(TaskState::Done);
    assert_eq!(applier.tick().await.unwrap(), Tick::Applied { seq: 1 });
    let (applied, last_error) = progress(&pool).await.unwrap();
    assert_eq!(applied, 1);
    assert_eq!(last_error, None);
}

#[tokio::test]
async fn a_request_during_a_running_apply_gets_a_second_apply() {
    let Some((_test, pool)) = test_db().await else {
        return;
    };
    let (applier, fake) = app(pool.clone());

    request(&pool).await.unwrap(); // ticket 1
    sqlx::query("UPDATE sdn_apply SET last_requested_at = now() - interval '4 seconds'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(applier.tick().await.unwrap(), Tick::Started { seq: 1 });
    assert_eq!(fake.apply_count(), 1);

    // A second request arrives while the apply runs: ticket 2.
    request(&pool).await.unwrap();
    fake.set_state(TaskState::Running);
    assert_eq!(applier.tick().await.unwrap(), Tick::StillRunning);
    assert_eq!(fake.apply_count(), 1);

    // The first apply finishes; ticket 2 stays pending.
    fake.set_state(TaskState::Done);
    assert_eq!(applier.tick().await.unwrap(), Tick::Applied { seq: 1 });
    assert_eq!(fake.apply_count(), 1);
    assert_eq!(applier.tick().await.unwrap(), Tick::Idle);

    // Debounce passes: the second request gets its own apply.
    sqlx::query("UPDATE sdn_apply SET last_requested_at = now() - interval '4 seconds'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(applier.tick().await.unwrap(), Tick::Started { seq: 2 });
    assert_eq!(fake.apply_count(), 2);
}

#[tokio::test]
async fn a_second_applier_is_busy_while_the_first_holds_the_row() {
    let Some((_test, pool)) = test_db().await else {
        return;
    };
    let (_applier1, fake) = app(pool.clone());
    let applier2 = SdnApplier::new(pool.clone(), Arc::clone(&fake) as Arc<dyn ClusterSdn>);

    request(&pool).await.unwrap(); // ticket 1

    // The first applier takes the row lock and holds it (in-flight apply).
    let mut tx = pool.begin().await.unwrap();
    let row = lock(&mut tx).await.unwrap().unwrap();
    assert_eq!(row.requested_seq, 1);

    // A second applier cannot take the same row: Busy.
    assert_eq!(applier2.tick().await.unwrap(), Tick::Busy);

    tx.commit().await.unwrap();
}
