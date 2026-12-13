//! Requeues expired leases and dead-letters jobs whose retry budget is spent.

use uuid::Uuid;

use super::{Queue, Result, Tx};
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
        let mut image_builds = std::collections::HashMap::new();
        for (id, job_type, dedupe_key) in expired {
            ids.push(id);
            if job_type == nephos_prov_image::import::JOB_TYPE
                && let Some(build) = nephos_prov_image::import::build_id(&dedupe_key)
            {
                image_builds.insert(id, build);
            }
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
                if let Some(build) = image_builds.get(id)
                    && !nephos_prov_image::import::mark_failed(&mut tx, *build).await?
                {
                    // Keep the job available until a worker can remove the test clone.
                    continue;
                }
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

    /// Records a terminal job failure in the transaction that deleted the job.
    ///
    /// A delete checkpoint can have a successor on the same operation before
    /// its predecessor settles. The operation fails when its last job is
    /// exhausted. Other operations use the normal per-job failure rule.
    pub(super) async fn fail_dead_work(
        tx: &mut Tx<'_>,
        job_type: &str,
        resource_id: Option<Uuid>,
        operation_id: Option<Uuid>,
        reason: &str,
    ) -> Result<()> {
        sqlx::query(
            "update operations set status = 'failed', finished_at = clock_timestamp(),
                    error_message = $3
             where status in ('queued', 'running', 'waiting')
               and (id = $1
                    or ($1::uuid is null and $2::uuid is not null and $4 = 'reconcile'
                        and resource_id = $2 and action = 'reconcile'))
               and not ($4 = 'reconcile' and action = 'delete' and exists (
                   select 1 from jobs
                   where job_type = 'reconcile' and resource_id = $2
                     and operation_id = operations.id
               ))",
        )
        .bind(operation_id)
        .bind(resource_id)
        .bind(reason)
        .bind(job_type)
        .execute(&mut **tx)
        .await?;
        if job_type == "reconcile"
            && let Some(resource_id) = resource_id
        {
            sqlx::query(
                "update resources
                 set phase = 'error', error_reason = $2, updated_at = now()
                 where id = $1 and deleting_at is null
                   and observed_generation < generation
                   and (phase <> 'error' or error_reason is distinct from $2)",
            )
            .bind(resource_id)
            .bind(reason)
            .execute(&mut **tx)
            .await?;
        }
        Ok(())
    }
}
