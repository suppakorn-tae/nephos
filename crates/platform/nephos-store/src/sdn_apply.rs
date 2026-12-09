//! The batched SDN applier's state (AD-05): providers take a ticket after
//! staging, the applier applies and records how far it got.
//!
//! One row in `sdn_apply` (id = 1). `request` hands out an increasing ticket
//! and stamps the request time; `lock` (`FOR UPDATE SKIP LOCKED`) hands the
//! row to a single applier worker; `record_started` / `record_done` /
//! `record_failed` track the running apply. Debounce and backoff are computed
//! in SQL with the DB clock (`quiet_for_secs`, `pending_for_secs`,
//! `retry_blocked`).

use std::time::Duration;

use sqlx::PgConnection;
use sqlx::PgExecutor;

use crate::Result;

/// The row, as the applier sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct ApplyRow {
    pub requested_seq: i64,
    pub applied_seq: i64,
    /// `(seq, upid)` while an apply is running, otherwise `None`.
    pub running: Option<(i64, String)>,
    pub last_error: Option<String>,
    /// `now() - last_requested_at` (0 if null): debounce age of the newest request.
    pub quiet_for_secs: f64,
    /// `now() - first_pending_at` (0 if null): age of the oldest unapplied request.
    pub pending_for_secs: f64,
    /// `retry_after > now()`: a failed apply is blocking new applies.
    pub retry_blocked: bool,
}

#[derive(sqlx::FromRow)]
struct ApplyRowDb {
    requested_seq: i64,
    applied_seq: i64,
    running_seq: Option<i64>,
    running_upid: Option<String>,
    last_error: Option<String>,
    quiet_for_secs: f64,
    pending_for_secs: f64,
    retry_blocked: bool,
}

impl From<ApplyRowDb> for ApplyRow {
    fn from(r: ApplyRowDb) -> Self {
        let running = match (r.running_seq, r.running_upid) {
            (Some(seq), Some(upid)) => Some((seq, upid)),
            _ => None,
        };
        Self {
            requested_seq: r.requested_seq,
            applied_seq: r.applied_seq,
            running,
            last_error: r.last_error,
            quiet_for_secs: r.quiet_for_secs,
            pending_for_secs: r.pending_for_secs,
            retry_blocked: r.retry_blocked,
        }
    }
}

/// The SELECT shared by `lock`: the live row plus the DB-clock-derived
/// debounce/backoff fields.
const SELECT: &str = "SELECT requested_seq, applied_seq, \
             running_seq, running_upid, last_error, \
             coalesce(extract(epoch from now() - last_requested_at), 0)::float8 AS quiet_for_secs, \
             coalesce(extract(epoch from now() - first_pending_at), 0)::float8 AS pending_for_secs, \
             coalesce(retry_after > now(), false) AS retry_blocked \
          FROM sdn_apply WHERE id = 1 \
          FOR UPDATE SKIP LOCKED";

/// Take a ticket after staging SDN edits. Bumps `requested_seq`, sets
/// `last_requested_at = now()` and `first_pending_at = coalesce(first_pending_at, now())`.
/// Returns the ticket number.
pub async fn request(db: impl PgExecutor<'_>) -> Result<i64> {
    let (seq,): (i64,) = sqlx::query_as(
        "UPDATE sdn_apply \
         SET requested_seq = requested_seq + 1, \
             last_requested_at = now(), \
             first_pending_at = coalesce(first_pending_at, now()), \
             updated_at = now() \
         WHERE id = 1 \
         RETURNING requested_seq",
    )
    .fetch_one(db)
    .await?;
    Ok(seq)
}

/// `(applied_seq, last_error)`: a ticket is applied when `applied_seq >= ticket`.
pub async fn progress(db: impl PgExecutor<'_>) -> Result<(i64, Option<String>)> {
    let (applied, last_error): (i64, Option<String>) =
        sqlx::query_as("SELECT applied_seq, last_error FROM sdn_apply WHERE id = 1")
            .fetch_one(db)
            .await?;
    Ok((applied, last_error))
}

/// Lock the row for the applier (`for update skip locked`); `None` when
/// another worker holds it. Call inside a transaction.
pub async fn lock(tx: &mut PgConnection) -> Result<Option<ApplyRow>> {
    let row = sqlx::query_as::<_, ApplyRowDb>(SELECT)
        .fetch_optional(tx)
        .await?;
    Ok(row.map(Into::into))
}

/// An apply for everything up to `seq` was issued as task `upid`.
pub async fn record_started(tx: &mut PgConnection, seq: i64, upid: &str) -> Result<()> {
    sqlx::query(
        "UPDATE sdn_apply \
         SET running_seq = $1, running_upid = $2, updated_at = now() \
         WHERE id = 1",
    )
    .bind(seq)
    .bind(upid)
    .execute(tx)
    .await?;
    Ok(())
}

/// The running apply finished OK: `applied_seq = greatest(applied_seq, running_seq)`,
/// clear `running_*`, `last_error`, `retry_after`; `first_pending_at = now()` if
/// `requested_seq > running_seq` (newer requests wait for the next apply), else null.
pub async fn record_done(tx: &mut PgConnection) -> Result<()> {
    sqlx::query(
        "UPDATE sdn_apply \
         SET applied_seq = greatest(applied_seq, running_seq), \
             running_seq = null, running_upid = null, \
             last_error = null, retry_after = null, \
             first_pending_at = case when requested_seq > running_seq then now() else null end, \
             updated_at = now() \
         WHERE id = 1",
    )
    .execute(tx)
    .await?;
    Ok(())
}

/// An apply failed (could not start, or the task failed): clear `running_*`,
/// set `last_error = error`, `retry_after = now() + retry`.
pub async fn record_failed(tx: &mut PgConnection, error: &str, retry: Duration) -> Result<()> {
    let secs = retry.as_secs_f64();
    sqlx::query(
        "UPDATE sdn_apply \
         SET running_seq = null, running_upid = null, \
             last_error = $1, retry_after = now() + $2 * interval '1 second', \
             updated_at = now() \
         WHERE id = 1",
    )
    .bind(error)
    .bind(secs)
    .execute(tx)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Database, TestDatabase};

    async fn db() -> Option<(TestDatabase, Database)> {
        let test = match TestDatabase::new().await {
            Ok(t) => t,
            Err(e) => {
                eprintln!("nephos-store: no test Postgres (set NEPHOS_TEST_ADMIN_URL): {e}");
                return None;
            }
        };
        let db = Database::connect(test.url()).await.expect("connect");
        Some((test, db))
    }

    #[tokio::test]
    async fn request_hands_out_increasing_tickets_and_marks_pending() {
        let Some((_test, db)) = db().await else {
            return;
        };
        let pool = db.pool();

        let t1 = request(pool).await.unwrap();
        let t2 = request(pool).await.unwrap();
        assert_eq!(t1, 1);
        assert_eq!(t2, 2);
        assert!(t2 > t1);

        // Nothing applied yet.
        let (applied, last_error) = progress(pool).await.unwrap();
        assert_eq!(applied, 0);
        assert_eq!(last_error, None);

        // The row is marked pending: both request timestamps are set.
        let mut conn = pool.acquire().await.unwrap();
        let row = lock(&mut conn).await.unwrap().unwrap();
        assert_eq!(row.requested_seq, 2);
        assert_eq!(row.applied_seq, 0);
        assert_eq!(row.running, None);
        assert_eq!(row.last_error, None);
        assert!(!row.retry_blocked);
        assert!(row.pending_for_secs > 0.0, "first_pending_at must be set");
        assert!(row.quiet_for_secs >= 0.0);
    }

    #[tokio::test]
    async fn record_done_applies_up_to_the_running_seq_and_keeps_newer_requests_pending() {
        let Some((_test, db)) = db().await else {
            return;
        };
        let pool = db.pool();

        let _t1 = request(pool).await.unwrap(); // 1
        let _t2 = request(pool).await.unwrap(); // 2

        // Start an apply for everything up to ticket 2.
        let mut tx = pool.begin().await.unwrap();
        let row = lock(&mut tx).await.unwrap().unwrap();
        assert_eq!(row.requested_seq, 2);
        record_started(&mut tx, 2, "t/upid:1").await.unwrap();
        tx.commit().await.unwrap();

        // A newer request arrives while the apply runs: ticket 3.
        let t3 = request(pool).await.unwrap();
        assert_eq!(t3, 3);

        // The apply finishes: applied_seq becomes 2, running clears, ticket 3
        // stays pending (first_pending_at refreshed).
        let mut tx = pool.begin().await.unwrap();
        let row = lock(&mut tx).await.unwrap().unwrap();
        assert_eq!(row.running, Some((2, "t/upid:1".to_owned())));
        record_done(&mut tx).await.unwrap();
        tx.commit().await.unwrap();

        let (applied, last_error) = progress(pool).await.unwrap();
        assert_eq!(applied, 2, "tickets 1 and 2 are live");
        assert_eq!(last_error, None);

        let mut conn = pool.acquire().await.unwrap();
        let row = lock(&mut conn).await.unwrap().unwrap();
        assert_eq!(row.requested_seq, 3);
        assert_eq!(row.applied_seq, 2);
        assert_eq!(row.running, None);
        assert!(row.pending_for_secs > 0.0, "ticket 3 still pending");
    }

    #[tokio::test]
    async fn record_failed_sets_the_error_and_blocks_retry() {
        let Some((_test, db)) = db().await else {
            return;
        };
        let pool = db.pool();

        let _t = request(pool).await.unwrap(); // ticket 1

        let mut tx = pool.begin().await.unwrap();
        let row = lock(&mut tx).await.unwrap().unwrap();
        assert_eq!(row.running, None);
        record_failed(&mut tx, "task failed", Duration::from_secs(60))
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let (applied, last_error) = progress(pool).await.unwrap();
        assert_eq!(applied, 0);
        assert_eq!(last_error.as_deref(), Some("task failed"));

        let mut conn = pool.acquire().await.unwrap();
        let row = lock(&mut conn).await.unwrap().unwrap();
        assert_eq!(row.last_error.as_deref(), Some("task failed"));
        assert!(row.retry_blocked, "retry_after must be in the future");
        assert_eq!(row.running, None);
    }

    #[tokio::test]
    async fn lock_skips_when_another_transaction_holds_the_row() {
        let Some((_test, db)) = db().await else {
            return;
        };
        let pool = db.pool();

        let mut tx1 = pool.begin().await.unwrap();
        let held = lock(&mut tx1).await.unwrap().unwrap();
        assert_eq!(held.requested_seq, 0);

        // A second transaction cannot take the same row: SKIP LOCKED returns None.
        let mut tx2 = pool.begin().await.unwrap();
        let skipped = lock(&mut tx2).await.unwrap();
        assert_eq!(skipped, None, "the row is locked by tx1");

        tx1.commit().await.unwrap();
        tx2.commit().await.unwrap();
    }
}
