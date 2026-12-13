//! One reconcile run: provider steps, lease heartbeat, read-only waits.

use super::*;

impl Reconciler {
    pub(super) async fn reconcile(
        &self,
        resource_id: Uuid,
        adopt: Option<Uuid>,
        leased: bool,
    ) -> Result<Run> {
        let mut resource = match self.load_resource(resource_id).await? {
            Some(r) => r,
            None => return Ok(Run::new(ReconcileOutcome::Current, None)),
        };
        if resource.kind == "vm"
            && let Some(outcome) = self.dispatch_adoption(&resource, adopt, leased).await?
        {
            return Ok(Run::new(outcome, None));
        }
        let applied = Some(resource.generation);

        // Deletion: owned children first, then the resource itself (ARC-08).
        if resource.deleting_at.is_some() {
            if let Some((delete, failure)) =
                delete_operation_for_dispatch(&self.pool, resource_id, adopt).await?
            {
                // The explicit delete owns the resource. A superseded wait
                // will lose its job, so settle its operation too.
                if let Some(operation) = adopt
                    && operation != delete
                {
                    sqlx::query(
                        "update operations set status = 'cancelled', finished_at = clock_timestamp()
                         where id = $1 and resource_id = $2 and action <> 'delete'
                           and status in ('queued', 'running', 'waiting')",
                    )
                    .bind(operation)
                    .bind(resource_id)
                    .execute(&self.pool)
                    .await?;
                }
                if let Some(reason) = failure {
                    return Ok(Run::new(ReconcileOutcome::Errored { reason }, None));
                }
                if adopt != Some(delete) {
                    return Ok(Run::new(ReconcileOutcome::Current, None));
                }
            }
            if self.read_only() {
                let outcome = self.wait_read_only(&resource, adopt).await?;
                return Ok(Run::new(outcome, None));
            }
            let outcome = self.delete_resource(&mut resource, adopt).await?;
            return Ok(Run::new(outcome, None));
        }

        if resource.is_current() {
            // Nothing to apply; an operation still open for it is satisfied.
            let mut conn = self.pool.acquire().await?;
            finish_operations(
                &mut conn,
                &resource,
                adopt,
                OperationStatus::Succeeded,
                OffsetDateTime::now_utc(),
            )
            .await?;
            return Ok(Run::new(ReconcileOutcome::Current, applied));
        }

        // A run that ended in `Step::Error` already committed everything; a
        // worker that died before `settle` must not call the provider again or
        // open a second operation.
        if let Some(reason) = self.failed_run(&resource, adopt).await? {
            return Ok(Run::new(ReconcileOutcome::Errored { reason }, applied));
        }

        let provider = match self.registry.get(&resource.kind) {
            Some(p) => p,
            None => return Err(Error::ProviderNotRegistered(resource.kind.clone())),
        };

        let (operation_id, mut seq) = self.acquire_operation(&resource, adopt).await?;

        let mut terminal: Option<(OperationStatus, Option<OffsetDateTime>)> = None;
        for _ in 0..MAX_STEPS {
            let started = OffsetDateTime::now_utc();
            let (step, wait_reason) = if self.read_only() {
                tracing::debug!(resource = %resource.id, reason = READ_ONLY_REASON, "job waits");
                (Step::Wait(RECHECK_AFTER), READ_ONLY_REASON)
            } else {
                (
                    provider.reconcile(&mut resource).await,
                    PROVIDER_WAIT_REASON,
                )
            };
            match step {
                Step::Done => {
                    resource.mark_observed();
                    resource.phase = Phase::Ready;
                    resource.clear_error();
                    self.commit_step(
                        &resource,
                        operation_id,
                        seq,
                        "ready",
                        started,
                        StepOutcome::Ok,
                        Tail::Finish(OperationStatus::Succeeded),
                    )
                    .await?;
                    terminal = Some((OperationStatus::Succeeded, None));
                    break;
                }
                Step::Progress { name, outcome } => {
                    self.commit_step(
                        &resource,
                        operation_id,
                        seq,
                        name,
                        started,
                        outcome,
                        Tail::Continue,
                    )
                    .await?;
                    seq += 1;
                }
                Step::Wait(duration) => {
                    let run_after = OffsetDateTime::now_utc()
                        + TimeDuration::try_from(duration).unwrap_or(TimeDuration::ZERO);
                    self.commit_step(
                        &resource,
                        operation_id,
                        seq,
                        "wait",
                        started,
                        StepOutcome::Ok,
                        Tail::Wait(run_after, wait_reason),
                    )
                    .await?;
                    terminal = Some((OperationStatus::Waiting, Some(run_after)));
                    break;
                }
                Step::Error(reason) => {
                    resource.set_error(reason.clone(), None);
                    self.commit_step(
                        &resource,
                        operation_id,
                        seq,
                        "reconcile",
                        started,
                        StepOutcome::Failed,
                        Tail::Finish(OperationStatus::Failed),
                    )
                    .await?;
                    terminal = Some((OperationStatus::Failed, None));
                    break;
                }
            }
        }
        let Some((status, run_after)) = terminal else {
            // The provider never settled: fail the operation instead of
            // leaving it running.
            resource.set_error(Error::TooManySteps(MAX_STEPS as usize).to_string(), None);
            let mut tx = self.pool.begin().await?;
            update_resource(&mut tx, &resource).await?;
            finish_operations(
                &mut tx,
                &resource,
                Some(operation_id),
                OperationStatus::Failed,
                OffsetDateTime::now_utc(),
            )
            .await?;
            tx.commit().await?;
            return Ok(Run::new(
                ReconcileOutcome::Errored {
                    reason: resource.error_reason.unwrap_or_default(),
                },
                applied,
            ));
        };

        let outcome = match status {
            OperationStatus::Succeeded => ReconcileOutcome::Current,
            OperationStatus::Waiting => ReconcileOutcome::Waiting {
                run_after: run_after.unwrap_or_else(OffsetDateTime::now_utc),
            },
            _ => ReconcileOutcome::Errored {
                reason: resource.error_reason.unwrap_or_default(),
            },
        };
        Ok(Run::new(outcome, applied))
    }

    /// Runs the reconcile of `job` while a heartbeat task keeps its lease.
    ///
    /// The heartbeat renews at a third of the lease time, in its own task, so
    /// neither a provider that blocks nor the renewal query delays the other.
    /// It gives up when the lease is gone (`renew` says `false`) or when a whole
    /// lease has passed since the last renewal that worked; the run future is
    /// then dropped and [`Error::LeaseLost`] returned. Dropping is safe: each
    /// step is one transaction, and the job's next owner resumes from what is
    /// durable (ARC-03 rule 4: one worker per resource).
    pub(super) async fn run_renewing(
        &self,
        job: &Job,
        worker: &WorkerId,
        resource_id: Uuid,
    ) -> Result<Run> {
        self.with_heartbeat(
            job,
            worker,
            self.reconcile(resource_id, job.operation_id, true),
        )
        .await
    }

    pub(super) async fn with_heartbeat<T>(
        &self,
        job: &Job,
        worker: &WorkerId,
        run: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let (lost_tx, lost_rx) = tokio::sync::oneshot::channel::<()>();
        let heartbeat = tokio::spawn(heartbeat(
            self.queue.clone(),
            job.id,
            worker.clone(),
            self.lease,
            lost_tx,
        ));
        // Aborts the heartbeat however this function ends.
        let _stop = AbortOnDrop(heartbeat);
        tokio::select! {
            result = run => result,
            _ = lost_rx => {
                tracing::warn!(job_id = %job.id, "job lease lost while it ran; run stopped");
                Err(Error::LeaseLost(job.id))
            }
        }
    }

    /// Records a wait on `operation` and re-queues the job, without touching
    /// Proxmox: the cluster is read-only.
    pub(super) async fn wait_read_only(
        &self,
        resource: &EngineResource,
        adopt: Option<Uuid>,
    ) -> Result<ReconcileOutcome> {
        // The gate holds the delete on purpose, though it only removes rows:
        // while the cluster is read-only nothing changes (NFR-06), and the
        // delete runs with the other paused jobs once quorum is back.
        tracing::debug!(resource = %resource.id, reason = READ_ONLY_REASON, "job waits");
        let (operation_id, seq) = self.acquire_operation(resource, adopt).await?;
        let started = OffsetDateTime::now_utc();
        let run_after =
            started + TimeDuration::try_from(RECHECK_AFTER).unwrap_or(TimeDuration::ZERO);
        self.commit_step(
            resource,
            operation_id,
            seq,
            "wait",
            started,
            StepOutcome::Ok,
            Tail::Wait(run_after, READ_ONLY_REASON),
        )
        .await?;
        Ok(ReconcileOutcome::Waiting { run_after })
    }
}

/// Stops a task when dropped.
pub(super) struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Renews the lease of `job_id` every `lease / 3`; sends on `lost` and ends
/// when the lease is gone or has gone unrenewed for a whole `lease`.
pub(super) async fn heartbeat(
    queue: Queue,
    job_id: Uuid,
    worker: WorkerId,
    lease: StdDuration,
    lost: tokio::sync::oneshot::Sender<()>,
) {
    let period = (lease / 3).max(StdDuration::from_millis(10));
    let mut last_renewed = tokio::time::Instant::now();
    loop {
        tokio::time::sleep(period).await;
        let remaining = lease.saturating_sub(last_renewed.elapsed());
        // A renewal that hangs must not outlive the lease it protects.
        match tokio::time::timeout(remaining, queue.renew(job_id, &worker, lease)).await {
            Ok(Ok(true)) => last_renewed = tokio::time::Instant::now(),
            Ok(Ok(false)) => break,
            Ok(Err(error)) => {
                tracing::warn!(%job_id, %error, "lease renewal failed");
                if last_renewed.elapsed() >= lease {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let _ = lost.send(());
}

/// What a committed step does besides recording itself.
#[derive(Clone, Copy)]
pub(super) enum Tail {
    /// More steps follow.
    Continue,
    /// The operation ends with this status.
    Finish(OperationStatus),
    /// The operation waits for `reason`; a job runs again at this time.
    Wait(OffsetDateTime, &'static str),
}

/// One run: what happened, and the generation it applied (when it applies one).
pub(super) struct Run {
    pub(super) outcome: ReconcileOutcome,
    pub(super) applied_generation: Option<u64>,
}

impl Run {
    fn new(outcome: ReconcileOutcome, applied_generation: Option<u64>) -> Self {
        Self {
            outcome,
            applied_generation,
        }
    }
}
