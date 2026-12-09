//! Requeues expired leases and dead-letters jobs whose retry budget is spent.

use uuid::Uuid;

use super::{Queue, Result};
use crate::project::{FINALIZE_JOB, finalize_project_id};

/// Ordinary jobs whose leases keep expiring use the default retry budget.
pub(super) const REAP_DEAD_LETTER_LIMIT: i32 = 10;

/// A reaped job: id, attempts, job type, resource and operation.
type Reaped = (Uuid, i32, String, Option<Uuid>, Option<Uuid>);

impl Queue {
    /// Requeues jobs whose leases expired and returns how many it processed.
    ///
    /// The transaction locks each expired row, so concurrent reapers process
    /// it once. A lease expiry counts against the default ten-attempt budget.
    /// Valid project finalize jobs get a fresh budget at every expiry, so a
    /// database outage cannot strand a project deletion.
    pub async fn reap_expired(&self) -> Result<u64> {
        let mut tx = self.pool.begin().await?;
        let expired: Vec<(Uuid, String, String)> = sqlx::query_as(
            "select id, job_type, dedupe_key from jobs
             where lease_owner is not null and lease_expires_at <= clock_timestamp()
             order by id for update",
        )
        .fetch_all(&mut *tx)
        .await?;
        if expired.is_empty() {
            tx.commit().await?;
            return Ok(0);
        }
        let mut ids = Vec::with_capacity(expired.len());
        let mut finalizers = Vec::new();
        for (id, job_type, dedupe_key) in expired {
            ids.push(id);
            if job_type == FINALIZE_JOB && finalize_project_id(&dedupe_key).is_some() {
                finalizers.push(id);
            }
        }
        let reaped: Vec<Reaped> = sqlx::query_as(
            "update jobs
             set lease_owner = null, lease_expires_at = null, run_after = clock_timestamp(),
                 attempts = case when id = any($2) then 0
                                 when attempts < $3 then attempts + 1 else attempts end,
                 last_error = 'lease expired without a completion'
             where id = any($1)
             returning id, attempts, job_type, resource_id, operation_id",
        )
        .bind(&ids)
        .bind(&finalizers)
        .bind(i32::MAX)
        .fetch_all(&mut *tx)
        .await?;
        for (id, attempts, job_type, resource_id, operation_id) in &reaped {
            if *attempts >= REAP_DEAD_LETTER_LIMIT {
                sqlx::query("delete from jobs where id = $1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                Self::fail_dead_work(
                    &mut tx,
                    job_type,
                    *resource_id,
                    *operation_id,
                    "lease kept expiring without a completion: the worker crashed on this job",
                )
                .await?;
                tracing::warn!(
                    job_id = %id,
                    attempts,
                    "job dead-lettered: its lease kept expiring without a completion"
                );
            }
        }
        Self::notify(&mut tx, &self.channel).await?;
        tx.commit().await?;
        Ok(reaped.len() as u64)
    }
}
