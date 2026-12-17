//! Tests for the engine operation types and the object-safe provider trait.

use super::*;
use nephos_core::condition::ConditionStatus;

fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

fn resource() -> EngineResource {
    EngineResource {
        id: Uuid::now_v7(),
        project_id: Uuid::now_v7(),
        kind: "fake".to_owned(),
        name: "fake-1".to_owned(),
        parent_id: None,
        phase: Phase::Pending,
        generation: 1,
        observed_generation: 0,
        error_reason: None,
        error_hint: None,
        created_at: now(),
        updated_at: now(),
        deleting_at: None,
        spec: Value::default(),
        status: Value::default(),
        conditions: Vec::new(),
    }
}

#[test]
fn operation_for_resource_copies_kind_and_targets_generation() {
    let now = now();
    let mut r = resource();
    r.generation = 3;
    let op = Operation::for_resource(Uuid::now_v7(), &r, now);
    assert_eq!(op.resource_id, r.id);
    assert_eq!(op.kind, "fake");
    assert_eq!(op.target_generation, 3);
    assert_eq!(op.status, OperationStatus::Queued);
    assert_eq!(op.created_at, now);
    assert!(!op.is_finished());
}

#[test]
fn operation_adds_and_finishes_steps() {
    let now = now();
    let mut op = Operation::for_resource(Uuid::now_v7(), &resource(), now);
    op.status = OperationStatus::Running;
    let seq = op.add_step("place", now);
    assert_eq!(seq, 0);
    assert!(op.steps[0].finished_at.is_none());
    op.steps[0].finished_at = Some(now);
    op.steps[0].outcome = Some(StepOutcome::Ok);
    assert_eq!(op.add_step("clone", now), 1);
    assert!(!op.is_finished());
    op.status = OperationStatus::Succeeded;
    op.finished_at = Some(now);
    assert!(op.is_finished());
}

#[test]
fn registry_registers_and_looks_up_by_kind() {
    let mut registry = Registry::new();
    assert!(registry.is_empty());
    assert_eq!(registry.len(), 0);
    registry.register(Box::new(TestProvider));
    assert!(!registry.is_empty());
    assert_eq!(registry.len(), 1);
    assert!(registry.get("fake").is_some());
    assert!(registry.get("vpc").is_none());
}

#[test]
fn condition_upsert_keeps_transition_time_until_status_changes() {
    let t0 = now();
    let t1 = t0 + time::Duration::seconds(60);
    let mut r = resource();
    r.set_condition(Condition::new(
        ConditionType::Ready,
        ConditionStatus::Unknown,
        1,
        t0,
    ));
    r.set_condition(Condition::new(
        ConditionType::Ready,
        ConditionStatus::Unknown,
        1,
        t1,
    ));
    assert_eq!(
        r.condition(&ConditionType::Ready)
            .unwrap()
            .last_transition_at,
        t0
    );
    r.set_condition(Condition::new(
        ConditionType::Ready,
        ConditionStatus::True,
        1,
        t1,
    ));
    let ready = r.condition(&ConditionType::Ready).unwrap();
    assert_eq!(ready.status, ConditionStatus::True);
    assert_eq!(ready.last_transition_at, t1);
    assert_eq!(r.conditions.len(), 1);
}

/// A fake provider for the operations unit tests: three idempotent steps,
/// each safe to run twice (ARC-03).
struct TestProvider;

#[async_trait::async_trait]
impl Provider for TestProvider {
    fn kind(&self) -> &str {
        "fake"
    }

    async fn reconcile(&self, resource: &mut EngineResource) -> Step {
        if resource.is_current() {
            return Step::Done;
        }
        if !matches!(
            resource.condition(&ConditionType::Placed),
            Some(c) if c.status == ConditionStatus::True
        ) {
            resource.set_condition(Condition::new(
                ConditionType::Placed,
                ConditionStatus::True,
                resource.generation,
                now(),
            ));
            return Step::Progress {
                name: "place",
                outcome: StepOutcome::Ok,
            };
        }
        if !matches!(
            resource.condition(&ConditionType::Cloned),
            Some(c) if c.status == ConditionStatus::True
        ) {
            resource.set_condition(Condition::new(
                ConditionType::Cloned,
                ConditionStatus::True,
                resource.generation,
                now(),
            ));
            return Step::Progress {
                name: "clone",
                outcome: StepOutcome::Skipped,
            };
        }
        resource.mark_observed();
        resource.phase = Phase::Ready;
        resource.set_condition(Condition::new(
            ConditionType::Ready,
            ConditionStatus::True,
            resource.generation,
            now(),
        ));
        Step::Done
    }

    async fn delete(&self, _resource: &mut EngineResource) -> Step {
        Step::Done
    }
}

#[tokio::test]
async fn test_provider_is_idempotent() {
    let provider = TestProvider;
    let mut r = resource();
    r.generation = 2;

    let mut outcomes = Vec::new();
    for _ in 0..10 {
        match provider.reconcile(&mut r).await {
            Step::Done => {
                outcomes.push(Step::Done);
                break;
            }
            other => outcomes.push(other),
        }
    }
    assert_eq!(
        outcomes,
        vec![
            Step::Progress {
                name: "place",
                outcome: StepOutcome::Ok
            },
            Step::Progress {
                name: "clone",
                outcome: StepOutcome::Skipped
            },
            Step::Done,
        ]
    );
    assert!(r.is_current());
    assert_eq!(r.phase, Phase::Ready);

    // Run twice more: already at spec, nothing happens again (ARC-03).
    let before = r.clone();
    assert_eq!(provider.reconcile(&mut r).await, Step::Done);
    assert_eq!(provider.reconcile(&mut r).await, Step::Done);
    assert_eq!(r, before);
}

/// A provider's wait reason travels with the engine's `Step::Wait`.
#[test]
fn a_provider_wait_reason_reaches_the_engine_step() {
    use nephos_core::provider::{Outcome, WaitReason};
    let step = adapter::map_outcome(Outcome::Wait(
        WaitReason::new("waiting for the VPC"),
        Duration::from_secs(3),
    ));
    assert_eq!(
        step,
        Step::Wait(Duration::from_secs(3), Some("waiting for the VPC".into()))
    );
}
