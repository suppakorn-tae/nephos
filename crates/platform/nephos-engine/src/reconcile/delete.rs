//! Deleting a resource: provider delete steps, row removal, follow-up jobs.

use super::*;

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
        let now = OffsetDateTime::now_utc();
        let children = self.load_children(resource.id).await?;
        for child_id in children {
            let mut child = self
                .load_resource(child_id)
                .await?
                .ok_or_else(|| Error::ResourceNotFound(child_id.to_string()))?;
            if child.deleting_at.is_none() {
                child.request_deletion(now);
            }
            Box::pin(self.delete_resource(&mut child, None)).await?;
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
                self.commit_step(
                    resource,
                    operation_id,
                    seq,
                    name,
                    started,
                    outcome,
                    Tail::Continue,
                )
                .await?;
                // Continue the delete on a fresh job, due at once.
                self.enqueue_delete(resource.id, operation_id).await?;
                Ok(ReconcileOutcome::Waiting {
                    run_after: OffsetDateTime::now_utc(),
                })
            }
            Step::Wait(duration) => {
                let run_after = OffsetDateTime::now_utc()
                    + TimeDuration::try_from(duration).unwrap_or(TimeDuration::ZERO);
                self.commit_step(
                    resource,
                    operation_id,
                    seq,
                    "wait",
                    started,
                    StepOutcome::Ok,
                    Tail::Wait(run_after, PROVIDER_WAIT_REASON),
                )
                .await?;
                Ok(ReconcileOutcome::Waiting { run_after })
            }
            Step::Error(reason) => {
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

    /// Queues a job to continue an in-progress delete, due at once. One job
    /// per resource; re-enqueueing is a no-op (ARC-03).
    pub(super) async fn enqueue_delete(&self, resource_id: Uuid, operation_id: Uuid) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "insert into jobs (job_type, dedupe_key, resource_id, operation_id, run_after)
             values ('reconcile', $1, $2, $3, clock_timestamp())
             on conflict (dedupe_key) do nothing",
        )
        .bind(format!("reconcile:delete:{resource_id}"))
        .bind(resource_id)
        .bind(operation_id)
        .execute(&mut *tx)
        .await?;
        notify(&mut tx).await?;
        tx.commit().await?;
        Ok(())
    }
}
