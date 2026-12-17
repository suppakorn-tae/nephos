//! Dispatch adoption jobs and fence the pending Virtual Machine.

use std::ops::ControlFlow;

use super::{store::end_adoption_step, *};

const ADOPTION_FENCE: &str = "Virtual Machine adoption is unresolved";

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Prepare,
    Confirm,
    Rollback,
}

impl Action {
    fn parse(action: &str) -> Option<Self> {
        match action {
            "adoption_prepare" => Some(Self::Prepare),
            "adoption_confirm" => Some(Self::Confirm),
            "adoption_rollback" => Some(Self::Rollback),
            _ => None,
        }
    }

    fn is_active(self, status: &str, decision: Option<&str>) -> bool {
        matches!(
            (self, status, decision),
            (Self::Prepare, "copying" | "awaiting_confirm", None)
                | (Self::Confirm, "awaiting_confirm", Some("confirm"))
                | (
                    Self::Rollback,
                    "copying" | "awaiting_confirm" | "failed",
                    Some("rollback")
                )
        )
    }

    fn terminal_step(self) -> &'static str {
        match self {
            Self::Prepare => "awaiting_confirm",
            Self::Confirm => "publish",
            Self::Rollback => "release",
        }
    }
}

fn pending(status: &str) -> bool {
    // A completed rollback removes the VM. A legacy rolled_back row can still
    // have a VM and provides no proof that its copy was safely removed.
    status != "confirmed"
}

pub(super) async fn adoption_pending(
    conn: &mut PgConnection,
    resource_id: Uuid,
) -> std::result::Result<bool, sqlx::Error> {
    let status: Option<String> =
        sqlx::query_scalar("select status::text from adoptions where vm_id = $1")
            .bind(resource_id)
            .fetch_optional(conn)
            .await?;
    Ok(status.as_deref().is_some_and(pending))
}

impl Reconciler {
    pub(super) async fn dispatch_adoption(
        &self,
        resource: &EngineResource,
        operation_id: Option<Uuid>,
        leased: bool,
    ) -> Result<Option<ReconcileOutcome>> {
        let adoption: Option<(Uuid, Uuid, String, Option<String>)> = sqlx::query_as(
            "select id, project_id, status::text, decision from adoptions where vm_id = $1",
        )
        .bind(resource.id)
        .fetch_optional(&self.pool)
        .await?;
        let operation: Option<(String, String)> = if let Some(id) = operation_id {
            sqlx::query_as(
                "select action, status::text from operations
                 where id = $1 and resource_id = $2 and project_id = $3",
            )
            .bind(id)
            .bind(resource.id)
            .bind(resource.project_id)
            .fetch_optional(&self.pool)
            .await?
        } else {
            None
        };

        if let (Some(operation_id), Some((action, status))) = (operation_id, &operation)
            && let Some(action) = Action::parse(action)
        {
            if !leased || !matches!(status.as_str(), "queued" | "running" | "waiting") {
                return Ok(Some(ReconcileOutcome::Current));
            }
            let (_, seq) = self.acquire_operation(resource, Some(operation_id)).await?;
            if let Some((id, project, status, decision)) = &adoption
                && *project == resource.project_id
                && action.is_active(status, decision.as_deref())
            {
                return self
                    .run_adoption(resource.id, operation_id, seq, *id, action)
                    .await
                    .map(Some);
            }
            let reason = "operation does not match the active adoption action";
            let mut tx = self.pool.begin().await?;
            end_adoption_step(
                &mut tx,
                operation_id,
                seq,
                "adoption",
                OffsetDateTime::now_utc(),
                Some(reason),
            )
            .await?;
            tx.commit().await?;
            return Ok(Some(ReconcileOutcome::Errored {
                reason: reason.into(),
            }));
        }

        if adoption
            .as_ref()
            .is_some_and(|(_, _, status, _)| pending(status))
        {
            if leased
                && let (Some(id), Some((_, status))) = (operation_id, operation)
                && matches!(status.as_str(), "queued" | "running" | "waiting")
            {
                let (_, seq) = self.acquire_operation(resource, Some(id)).await?;
                return self
                    .adoption_wait(
                        resource.id,
                        id,
                        seq,
                        OffsetDateTime::now_utc(),
                        RECHECK_AFTER,
                        ADOPTION_FENCE,
                    )
                    .await
                    .map(Some);
            }
            return Ok(Some(ReconcileOutcome::Current));
        }
        Ok(None)
    }

    async fn run_adoption(
        &self,
        resource: Uuid,
        operation: Uuid,
        mut seq: u32,
        adoption: Uuid,
        action: Action,
    ) -> Result<ReconcileOutcome> {
        for attempt in 0..=MAX_STEPS {
            let started = OffsetDateTime::now_utc();
            if self.read_only() {
                return self
                    .adoption_wait(
                        resource,
                        operation,
                        seq,
                        started,
                        RECHECK_AFTER,
                        READ_ONLY_REASON,
                    )
                    .await;
            }
            let provider = self
                .registry
                .get("vm")
                .ok_or_else(|| Error::ProviderNotRegistered("vm".into()))?;
            let step = if attempt == MAX_STEPS {
                ControlFlow::Continue(Step::Error(
                    Error::TooManySteps(MAX_STEPS as usize).to_string(),
                ))
            } else {
                provider
                    .adoption_step(adoption, action != Action::Prepare)
                    .await
            };
            match step {
                ControlFlow::Continue(Step::Progress { name, outcome }) => {
                    let mut conn = self.pool.acquire().await?;
                    insert_step(
                        &mut conn,
                        operation,
                        seq,
                        name,
                        started,
                        OffsetDateTime::now_utc(),
                        outcome,
                    )
                    .await?;
                    seq += 1;
                }
                ControlFlow::Continue(Step::Wait(duration, reason)) => {
                    return self
                        .adoption_wait(
                            resource,
                            operation,
                            seq,
                            started,
                            duration,
                            &provider_wait_reason(reason),
                        )
                        .await;
                }
                ControlFlow::Continue(Step::Error(reason)) => {
                    let mut tx = self.pool.begin().await?;
                    if action == Action::Prepare {
                        sqlx::query(
                            "update adoptions set status = 'failed'
                                    where id = $1 and status = 'copying' and decision is null",
                        )
                        .bind(adoption)
                        .execute(&mut *tx)
                        .await?;
                    }
                    end_adoption_step(&mut tx, operation, seq, "adoption", started, Some(&reason))
                        .await?;
                    tx.commit().await?;
                    return Ok(ReconcileOutcome::Errored { reason });
                }
                done => {
                    // Publish/release and operation success share a commit. Release
                    // cascades the leased job, so there may be no job left to retry.
                    let mut tx = match done {
                        ControlFlow::Break(tx) => tx,
                        _ => self.pool.begin().await?,
                    };
                    end_adoption_step(
                        &mut tx,
                        operation,
                        seq,
                        action.terminal_step(),
                        started,
                        None,
                    )
                    .await?;
                    tx.commit().await?;
                    return Ok(ReconcileOutcome::Current);
                }
            }
        }
        Err(Error::TooManySteps(MAX_STEPS as usize))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operations::Provider;
    use crate::reconcile::tests::*;
    use std::sync::Mutex;

    struct Fake(Mutex<std::collections::VecDeque<Step>>, Uuid, bool);

    #[async_trait::async_trait]
    impl Provider for Fake {
        fn kind(&self) -> &str {
            "vm"
        }
        async fn reconcile(&self, _: &mut EngineResource) -> Step {
            panic!("ordinary reconcile crossed the adoption fence");
        }
        async fn delete(&self, _: &mut EngineResource) -> Step {
            panic!("ordinary delete crossed the adoption fence");
        }
        async fn adoption_step(&self, id: Uuid, finish: bool) -> crate::operations::AdoptionStep {
            assert_eq!((id, finish), (self.1, self.2));
            ControlFlow::Continue(self.0.lock().unwrap().pop_front().expect("unexpected step"))
        }
    }

    #[tokio::test]
    async fn prepare_resumes_one_operation_and_keeps_the_fence() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let (vm, adoption) = adoption_fixture(pool).await;
        let op = api_operation(pool, vm, "adoption_prepare", 1).await;
        let steps = [
            Step::Progress {
                name: "reserve",
                outcome: StepOutcome::Ok,
            },
            Step::Wait(RECHECK_AFTER, None),
            Step::Done,
        ];
        let fake = Fake(Mutex::new(steps.into()), adoption, false);
        let engine = Reconciler::new(pool.clone(), Queue::new(pool), registry_of(fake));
        assert_eq!(
            engine.reconcile_resource(vm).await.unwrap(),
            ReconcileOutcome::Current
        );
        api_request(pool, vm, op).await;
        assert!(matches!(
            engine.run_once().await.unwrap(),
            Some(ReconcileOutcome::Waiting { .. })
        ));
        assert_eq!(op_status(pool, op).await.0, "waiting");
        make_all_due(pool).await;
        assert_eq!(
            engine.run_once().await.unwrap(),
            Some(ReconcileOutcome::Current)
        );
        assert_eq!(op_status(pool, op).await.0, "succeeded");
        assert_eq!(
            step_names(pool, op).await,
            ["reserve", "wait", "awaiting_confirm"]
        );
        assert_eq!(read_resource(pool, vm).await.observed_generation, 0);
        let project = read_resource(pool, vm).await.project_id;
        crate::project::request_delete(pool, project, Uuid::now_v7())
            .await
            .unwrap();
        assert_eq!(operation_count(pool).await, 1);
        let mut tx = pool.begin().await.unwrap();
        assert_eq!(request_delete(&mut tx, vm, None).await.unwrap(), None);
    }

    #[tokio::test]
    async fn cluster_gate_pauses_finish_and_failure_preserves_the_fence() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let (vm, adoption) = adoption_fixture(pool).await;
        sqlx::query(
            "update adoptions set decision = 'confirm', status = 'awaiting_confirm' where id = $1",
        )
        .bind(adoption)
        .execute(pool)
        .await
        .unwrap();
        let op = api_operation(pool, vm, "adoption_confirm", 1).await;
        api_request(pool, vm, op).await;
        let fake = Fake(
            Mutex::new([Step::Error("unverified copy".into())].into()),
            adoption,
            true,
        );
        let gate = ClusterGate::new();
        gate.set_quorate(false);
        let engine = Reconciler::new(pool.clone(), Queue::new(pool), registry_of(fake))
            .with_gate(gate.clone());
        assert!(matches!(
            engine.run_once().await.unwrap(),
            Some(ReconcileOutcome::Waiting { .. })
        ));
        let reason: String = sqlx::query_scalar(
            "select detail->>'reason' from operation_steps where operation_id = $1",
        )
        .bind(op)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(reason, READ_ONLY_REASON);
        gate.set_quorate(true);
        make_all_due(pool).await;
        assert!(matches!(
            engine.run_once().await.unwrap(),
            Some(ReconcileOutcome::Errored { .. })
        ));
        assert_eq!(
            op_status(pool, op).await,
            ("failed".into(), Some("unverified copy".into()))
        );
        api_request(pool, vm, op).await;
        assert_eq!(
            engine.run_once().await.unwrap(),
            Some(ReconcileOutcome::Current)
        );
        assert_eq!(step_names(pool, op).await, ["wait", "adoption"]);
    }
}
