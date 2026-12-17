//! Deleting a resource: provider delete steps, row removal, follow-up jobs.

use super::*;
use crate::queue::NewJob;

impl Reconciler {
    /// Deletes `resource`'s owned children first (post-order), then calls the
    /// kind's provider to remove what the resource created in the real world,
    /// and finally removes the resource row.
    ///
    /// `adopt` is the API's delete operation. Children are deleted before
    /// their parent (ARC-08). The provider's `delete` is idempotent (ARC-03):
    /// each step is committed once and a re-run continues from the last
    /// durable step. The delete step, the operation's end and the row removal
    /// commit together, so a re-run never finds a finished operation with the
    /// resource still there.
    pub(super) async fn delete_resource(
        &self,
        resource: &mut EngineResource,
        adopt: Option<Uuid>,
    ) -> Result<ReconcileOutcome> {
        // A parent goes only once every child is gone: a child that still
        // waits, or failed, keeps the parent (ARC-08).
        let mut blocked = ChildrenBlock::None;
        for child_id in self.load_children(resource.id).await? {
            let child = self.child_outcome(child_id).await?;
            blocked = blocked.and(child);
        }
        match blocked {
            ChildrenBlock::None => {}
            ChildrenBlock::Wait(run_after) => {
                let (operation_id, seq) = self.acquire_operation(resource, adopt).await?;
                let started = OffsetDateTime::now_utc();
                self.commit_step(
                    resource,
                    operation_id,
                    seq,
                    "wait",
                    started,
                    StepOutcome::Ok,
                    Tail::Wait(run_after, CHILDREN_WAIT_REASON.to_owned()),
                )
                .await?;
                return Ok(ReconcileOutcome::Waiting { run_after });
            }
            ChildrenBlock::Failed(reason) => {
                let (operation_id, seq) = self.acquire_operation(resource, adopt).await?;
                let started = OffsetDateTime::now_utc();
                return self
                    .fail_delete(resource, operation_id, seq, started, reason)
                    .await;
            }
        }

        let (operation_id, seq) = self.acquire_operation(resource, adopt).await?;
        let started = OffsetDateTime::now_utc();

        let step = match self.registry.get(&resource.kind) {
            Some(provider) => provider.delete(resource).await,
            None => {
                // A kind with no provider has no external state the engine
                // knows about, so delete = remove the row (issue #240).
                // Reuse the normal delete `Done` commit: one transaction for
                // the step, the operation's end and the row removal.
                let finished = OffsetDateTime::now_utc();
                let message = format!(
                    "no provider for kind {}: nothing to clean up",
                    resource.kind
                );
                return self
                    .commit_delete_done(resource, operation_id, seq, &message, started, finished)
                    .await;
            }
        };

        match step {
            Step::Done => {
                let finished = OffsetDateTime::now_utc();
                self.commit_delete_done(resource, operation_id, seq, "delete", started, finished)
                    .await
            }
            Step::Progress { name, outcome } => {
                let finished = OffsetDateTime::now_utc();
                let mut tx = self.pool.begin().await?;
                insert_step(&mut tx, operation_id, seq, name, started, finished, outcome).await?;
                update_resource(&mut tx, resource).await?;
                for condition in &resource.conditions {
                    upsert_condition(&mut tx, resource.id, condition).await?;
                }
                // Checkpoint and successor commit together. The current job
                // and jobs left by a previous operation can still be queued.
                let successor = NewJob::new(
                    "reconcile",
                    format!("reconcile:delete:{}:{operation_id}:{seq}", resource.id),
                )
                .for_resource(resource.id)
                .for_operation(operation_id);
                self.queue.enqueue_in(&mut tx, &successor).await?;
                tx.commit().await?;
                Ok(ReconcileOutcome::Waiting {
                    run_after: OffsetDateTime::now_utc(),
                })
            }
            Step::Wait(duration, reason) => {
                let run_after = OffsetDateTime::now_utc()
                    + TimeDuration::try_from(duration).unwrap_or(TimeDuration::ZERO);
                self.commit_step(
                    resource,
                    operation_id,
                    seq,
                    "wait",
                    started,
                    StepOutcome::Ok,
                    Tail::Wait(run_after, provider_wait_reason(reason)),
                )
                .await?;
                Ok(ReconcileOutcome::Waiting { run_after })
            }
            Step::Error(reason) => {
                self.fail_delete(resource, operation_id, seq, started, reason)
                    .await
            }
        }
    }

    /// Commits the delete's final step, ends the operation as `succeeded` and
    /// removes the resource row, all in one transaction. Used both by a
    /// provider's delete `Done` and by a delete whose kind has no provider:
    /// there is nothing external to clean up, so the row just goes.
    async fn commit_delete_done(
        &self,
        resource: &EngineResource,
        operation_id: Uuid,
        seq: u32,
        name: &str,
        started: OffsetDateTime,
        finished: OffsetDateTime,
    ) -> Result<ReconcileOutcome> {
        let mut tx = self.pool.begin().await?;
        insert_step(
            &mut tx,
            operation_id,
            seq,
            name,
            started,
            finished,
            StepOutcome::Ok,
        )
        .await?;
        update_resource(&mut tx, resource).await?;
        for condition in &resource.conditions {
            upsert_condition(&mut tx, resource.id, condition).await?;
        }
        // This operation succeeds; every other open one for the
        // resource is moot once it is gone.
        sqlx::query(
            "update operations set status = 'cancelled', finished_at = $3
             where resource_id = $1 and id <> $2
               and status in ('queued', 'running', 'waiting')",
        )
        .bind(resource.id)
        .bind(operation_id)
        .bind(finished)
        .execute(&mut *tx)
        .await?;
        sqlx::query("update operations set status = 'succeeded', finished_at = $2 where id = $1")
            .bind(operation_id)
            .bind(finished)
            .execute(&mut *tx)
            .await?;
        sqlx::query("delete from resources where id = $1")
            .bind(resource.id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(ReconcileOutcome::Deleting)
    }

    /// Drives one owned child's delete and says whether it holds the parent.
    ///
    /// The child's marker is persisted first, so its own jobs (a wait, a
    /// follow-up step) run its delete and never a reconcile that would build
    /// it again. A child with a job of its own is left to that job, which
    /// runs under the child's lease: running its provider here as well would
    /// race it.
    async fn child_outcome(&self, child_id: Uuid) -> Result<ChildrenBlock> {
        if adoption_pending(&mut *self.pool.acquire().await?, child_id).await? {
            let poll = OffsetDateTime::now_utc()
                + TimeDuration::try_from(CHILD_POLL).unwrap_or(TimeDuration::ZERO);
            return Ok(ChildrenBlock::Wait(poll));
        }
        sqlx::query(
            "update resources set phase = 'deleting', deleting_at = now(), updated_at = now()
             where id = $1 and deleting_at is null",
        )
        .bind(child_id)
        .execute(&self.pool)
        .await?;
        // A child's long wait must not hold its parent's delete.
        sqlx::query(
            "update jobs set run_after = clock_timestamp()
             where resource_id = $1 and lease_owner is null and run_after > clock_timestamp()",
        )
        .bind(child_id)
        .execute(&self.pool)
        .await?;
        let own_job: Option<OffsetDateTime> =
            sqlx::query_scalar("select min(run_after) from jobs where resource_id = $1")
                .bind(child_id)
                .fetch_one(&self.pool)
                .await?;
        if let Some(run_after) = own_job {
            let poll = OffsetDateTime::now_utc()
                + TimeDuration::try_from(CHILD_POLL).unwrap_or(TimeDuration::ZERO);
            return Ok(ChildrenBlock::Wait(run_after.max(poll)));
        }
        // Gone meanwhile: its own job finished the delete.
        let Some(mut child) = self.load_resource(child_id).await? else {
            return Ok(ChildrenBlock::None);
        };
        Ok(
            match Box::pin(self.delete_resource(&mut child, None)).await? {
                ReconcileOutcome::Deleting | ReconcileOutcome::Current => ChildrenBlock::None,
                ReconcileOutcome::Waiting { run_after } => ChildrenBlock::Wait(run_after),
                ReconcileOutcome::Errored { reason } => ChildrenBlock::Failed(format!(
                    "could not delete the owned {} {}: {reason}",
                    child.kind, child.name
                )),
            },
        )
    }

    /// Ends a delete that cannot go on: the failed step, the resource's
    /// `error` state and the failed operation, in one transaction. The row
    /// stays.
    async fn fail_delete(
        &self,
        resource: &mut EngineResource,
        operation_id: Uuid,
        seq: u32,
        started: OffsetDateTime,
        reason: String,
    ) -> Result<ReconcileOutcome> {
        resource.set_error(reason.clone(), None);
        let finished = OffsetDateTime::now_utc();
        let mut tx = self.pool.begin().await?;
        insert_step(
            &mut tx,
            operation_id,
            seq,
            "delete",
            started,
            finished,
            StepOutcome::Failed,
        )
        .await?;
        update_resource(&mut tx, resource).await?;
        sqlx::query(
            "update operations set status = 'failed', finished_at = $2, error_message = $3
             where id = $1",
        )
        .bind(operation_id)
        .bind(finished)
        .bind(&reason)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(ReconcileOutcome::Errored {
            reason: resource.error_reason.clone().unwrap_or_default(),
        })
    }
}

/// Why a parent's delete waits while it still has children.
const CHILDREN_WAIT_REASON: &str = "owned resources are still being deleted";

/// How long a parent waits, at least, before it looks at a child that its
/// own job is deleting.
const CHILD_POLL: StdDuration = StdDuration::from_secs(5);

/// What the owned children leave for their parent's delete.
enum ChildrenBlock {
    /// Every child is gone: the parent may go.
    None,
    /// A child is still being deleted; look again at this time.
    Wait(OffsetDateTime),
    /// A child's delete failed for this reason; the parent stays.
    Failed(String),
}

impl ChildrenBlock {
    /// Both children's verdicts: a failure wins, then the earliest wait.
    fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::Failed(reason), _) | (_, Self::Failed(reason)) => Self::Failed(reason),
            (Self::Wait(a), Self::Wait(b)) => Self::Wait(a.min(b)),
            (Self::Wait(at), Self::None) | (Self::None, Self::Wait(at)) => Self::Wait(at),
            (Self::None, Self::None) => Self::None,
        }
    }
}
