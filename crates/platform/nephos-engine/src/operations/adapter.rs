//! Adapts a typed [`nephos_core::provider::Provider`] into the engine's
//! object-safe [`Provider`](super::Provider), so a typed provider can be
//! registered by kind in the engine registry.
//!
//! The engine stores the kind's typed `spec` and `status` as JSONB on the
//! `resources` row. The adapter deserializes them into `P::Spec`/`P::Status`,
//! builds a [`nephos_core::resource::Resource`], runs the typed provider, then
//! writes the mutated `status` (and the lifecycle fields the provider touched
//! — phase, conditions, error, observed generation) back onto the
//! `EngineResource` so the engine can persist them after every step
//! (ARC-03) and rehydrate them on resume.

use std::{future::Future, ops::ControlFlow, pin::Pin};

use async_trait::async_trait;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};

use nephos_core::ids::{ProjectId, ResourceId};
use nephos_core::kinds::Kind;
use nephos_core::operation::StepOutcome;
use nephos_core::provider::{Outcome as CoreOutcome, Provider as CoreProvider};
use nephos_core::resource::Resource;

use super::{AdoptionStep, EngineResource, Step, StepOutcome as EngineStepOutcome};

type AdoptionHook<C> = for<'a> fn(
    &'a C,
    uuid::Uuid,
    bool,
) -> Pin<
    Box<
        dyn Future<Output = ControlFlow<sqlx::Transaction<'static, sqlx::Postgres>, CoreOutcome>>
            + Send
            + 'a,
    >,
>;

/// Wraps a typed [`CoreProvider`] together with the context `ctx` it needs on
/// every call, presenting it as the engine's object-safe [`Provider`].
pub struct TypedProvider<P: CoreProvider> {
    provider: P,
    ctx: P::Ctx,
    adoption: Option<AdoptionHook<P::Ctx>>,
}

impl<P> TypedProvider<P>
where
    P: CoreProvider,
{
    /// Wraps `provider` with the context `ctx` it needs on every call.
    pub fn new(provider: P, ctx: P::Ctx) -> Self {
        Self {
            provider,
            ctx,
            adoption: None,
        }
    }

    /// Registers the typed provider's adoption service alongside its ordinary lifecycle.
    pub fn with_adoption(mut self, hook: AdoptionHook<P::Ctx>) -> Self {
        self.adoption = Some(hook);
        self
    }
}

#[async_trait]
impl<P> super::Provider for TypedProvider<P>
where
    P: CoreProvider,
    P::Ctx: Sync,
    P::Spec: DeserializeOwned + Serialize,
    P::Status: DeserializeOwned + Serialize,
{
    fn kind(&self) -> &str {
        P::KIND
    }

    async fn reconcile(&self, resource: &mut EngineResource) -> Step {
        let mut res = match engine_to_resource::<P>(resource) {
            Ok(res) => res,
            Err(reason) => return Step::Error(reason),
        };
        let outcome = self.provider.reconcile(&self.ctx, &mut res).await;
        resource_from::<P>(&res, resource);
        map_outcome(outcome)
    }

    async fn adoption_step(&self, id: uuid::Uuid, finish: bool) -> AdoptionStep {
        match self.adoption {
            Some(hook) => hook(&self.ctx, id, finish).await.map_continue(map_outcome),
            None => ControlFlow::Continue(Step::Error("provider does not support adoption".into())),
        }
    }

    async fn delete(&self, resource: &mut EngineResource) -> Step {
        let mut res = match engine_to_resource::<P>(resource) {
            Ok(res) => res,
            Err(reason) => return Step::Error(reason),
        };
        let outcome = self.provider.delete(&self.ctx, &mut res).await;
        resource_from::<P>(&res, resource);
        map_outcome(outcome)
    }
}

/// Builds a typed [`Resource`] from an [`EngineResource`], deserializing the
/// JSONB `spec` and `status`.
///
/// Fails with a user-facing reason when the stored JSON does not match the
/// kind's typed `Spec`/`Status` (e.g. a row written before the kind was
/// wired up), so the engine records a failed step instead of panicking a
/// worker.
fn engine_to_resource<P: CoreProvider>(
    engine: &EngineResource,
) -> std::result::Result<Resource<P::Spec, P::Status>, String> {
    let kind: Kind = engine
        .kind
        .parse()
        .map_err(|e: <Kind as std::str::FromStr>::Err| {
            format!(
                "stored kind {:?} is not a registered resource kind: {e}",
                engine.kind
            )
        })?;
    let spec: P::Spec = serde_json::from_value(non_null(&engine.spec)).map_err(|e| {
        format!(
            "stored spec is not valid JSON for kind {:?}: {e}",
            engine.kind
        )
    })?;
    let status: P::Status = serde_json::from_value(non_null(&engine.status)).map_err(|e| {
        format!(
            "stored status is not valid JSON for kind {:?}: {e}",
            engine.kind
        )
    })?;
    Ok(Resource {
        id: ResourceId::from_uuid(engine.id),
        project_id: ProjectId::from_uuid(engine.project_id),
        kind,
        name: engine.name.clone(),
        parent_id: engine.parent_id.map(ResourceId::from_uuid),
        phase: engine.phase,
        generation: engine.generation,
        observed_generation: engine.observed_generation,
        error_reason: engine.error_reason.clone(),
        error_hint: engine.error_hint.clone(),
        created_by: None,
        created_at: engine.created_at,
        updated_at: engine.updated_at,
        deleting_at: engine.deleting_at,
        spec,
        status,
        conditions: engine.conditions.clone(),
    })
}

/// Copies the fields a provider may have mutated back onto the `EngineResource`
/// so the engine can persist them (`status` is re-serialized to JSONB).
fn resource_from<P: CoreProvider>(res: &Resource<P::Spec, P::Status>, engine: &mut EngineResource) {
    engine.phase = res.phase;
    engine.observed_generation = res.observed_generation;
    engine.error_reason = res.error_reason.clone();
    engine.error_hint = res.error_hint.clone();
    engine.deleting_at = res.deleting_at;
    engine.updated_at = res.updated_at;
    engine.status = serde_json::to_value(&res.status).unwrap_or(Value::Null);
    engine.conditions = res.conditions.clone();
}

/// A JSONB value that is never `null`: an absent or null value is treated as
/// an empty object so typed spec/status deserialize cleanly.
fn non_null(value: &Value) -> Value {
    if value == &Value::Null {
        Value::Object(Map::new())
    } else {
        value.clone()
    }
}

/// Maps a provider [`CoreOutcome`] into an engine [`Step`].
pub(super) fn map_outcome(outcome: CoreOutcome) -> Step {
    match outcome {
        CoreOutcome::Done => Step::Done,
        CoreOutcome::Progress(step) => Step::Progress {
            name: step.name,
            outcome: match step.outcome {
                StepOutcome::Ok => EngineStepOutcome::Ok,
                StepOutcome::Failed => EngineStepOutcome::Failed,
                StepOutcome::Skipped => EngineStepOutcome::Skipped,
            },
        },
        CoreOutcome::Wait(reason, duration) => {
            Step::Wait(duration, Some(reason.as_str().to_owned()))
        }
        CoreOutcome::Failed(err) => Step::Error(err.reason),
    }
}

#[cfg(test)]
mod tests {
    use super::{TypedProvider, non_null};
    use crate::operations::{EngineResource, Provider as EngineProvider, Step};
    use nephos_core::condition::{Condition, ConditionStatus, ConditionType};
    use nephos_core::ids::ProjectId;
    use nephos_core::kinds::Kind;
    use nephos_core::operation::StepOutcome as CoreStepOutcome;
    use nephos_core::provider::{Outcome as CoreOutcome, Provider as CoreProvider};
    use nephos_core::resource::{Phase, Resource};
    use serde::{Deserialize, Serialize};
    use serde_json::{Map, Value};
    use time::OffsetDateTime;
    use utoipa::ToSchema;
    use uuid::Uuid;

    fn at(s: &str) -> OffsetDateTime {
        let format =
            time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]Z");
        let defaults = time::parsing::Parsed::new()
            .with_offset_hour(0)
            .expect("0 is a valid offset hour")
            .with_offset_minute_signed(0)
            .expect("0 is a valid offset minute");
        OffsetDateTime::parse_with_defaults(s.as_bytes(), &format, defaults).expect("time")
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
    struct WidgetSpec {
        count: u32,
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
    struct WidgetStatus {
        placed: bool,
        ready: bool,
    }

    struct WidgetCtx;

    struct WidgetProvider;

    #[async_trait::async_trait]
    impl CoreProvider for WidgetProvider {
        const KIND: &'static str = "widget";
        type Spec = WidgetSpec;
        type Status = WidgetStatus;
        type Ctx = WidgetCtx;

        async fn validate(
            &self,
            _ctx: &Self::Ctx,
            _new: &Self::Spec,
            _old: Option<&Self::Spec>,
        ) -> std::result::Result<(), nephos_core::provider::ValidationFailure> {
            Ok(())
        }

        async fn reconcile(
            &self,
            _ctx: &Self::Ctx,
            r: &mut Resource<Self::Spec, Self::Status>,
        ) -> CoreOutcome {
            if !r.status.placed {
                r.status.placed = true;
                r.phase = Phase::Provisioning;
                return CoreOutcome::Progress(nephos_core::provider::Step {
                    seq: 0,
                    name: "place",
                    outcome: CoreStepOutcome::Ok,
                });
            }
            if !r.status.ready {
                r.status.ready = true;
                r.phase = Phase::Ready;
                r.mark_observed();
                return CoreOutcome::Done;
            }
            CoreOutcome::Done
        }

        async fn delete(
            &self,
            _ctx: &Self::Ctx,
            _r: &mut Resource<Self::Spec, Self::Status>,
        ) -> CoreOutcome {
            CoreOutcome::Done
        }
    }

    fn engine_resource() -> EngineResource {
        EngineResource {
            id: Uuid::now_v7(),
            project_id: Uuid::now_v7(),
            kind: Kind::Vm.as_str().to_owned(),
            name: "w".to_owned(),
            parent_id: None,
            phase: Phase::Pending,
            generation: 2,
            observed_generation: 1,
            error_reason: None,
            error_hint: None,
            created_at: at("2026-12-06T08:00:00Z"),
            updated_at: at("2026-12-06T08:00:00Z"),
            deleting_at: None,
            spec: serde_json::to_value(&WidgetSpec { count: 1 }).unwrap(),
            status: serde_json::to_value(WidgetStatus::default()).unwrap(),
            conditions: vec![Condition::new(
                ConditionType::Ready,
                ConditionStatus::True,
                1,
                at("2026-12-06T08:00:00Z"),
            )],
        }
    }

    #[tokio::test]
    async fn typed_adapter_runs_reconcile_and_writes_status_back() {
        let provider = TypedProvider::new(WidgetProvider, WidgetCtx);
        let mut engine = engine_resource();

        // Not current (generation 2 vs observed 1): place, then ready.
        let step = provider.reconcile(&mut engine).await;
        assert!(
            matches!(step, Step::Progress { name, .. } if name == "place"),
            "{step:?}"
        );
        assert!(engine.phase == Phase::Provisioning);
        // The provider's typed status is persisted to the engine resource.
        let status: WidgetStatus = serde_json::from_value(engine.status.clone()).unwrap();
        assert!(status.placed);
        assert!(!status.ready);

        // Second call: ready → Done.
        let step = provider.reconcile(&mut engine).await;
        assert_eq!(step, Step::Done);
        assert_eq!(engine.phase, Phase::Ready);
        assert!(engine.is_current());
        let status: WidgetStatus = serde_json::from_value(engine.status).unwrap();
        assert!(status.ready);
    }

    #[tokio::test]
    async fn typed_adapter_delete_is_idempotent() {
        let provider = TypedProvider::new(WidgetProvider, WidgetCtx);
        let mut engine = engine_resource();

        let before = engine.status.clone();
        let first = provider.delete(&mut engine).await;
        let second = provider.delete(&mut engine).await;
        assert_eq!(first, Step::Done);
        assert_eq!(second, Step::Done);
        assert_eq!(
            engine.status, before,
            "delete does not change status twice (ARC-03)"
        );
    }

    #[test]
    fn engine_resource_defaults_spec_and_status_to_empty_object() {
        // `Value::default()` is `null`; the adapter treats null as `{}`.
        assert!(non_null(&Value::Null) == Value::Object(Map::new()));
        assert!(non_null(&serde_json::json!({"a": 1})) == serde_json::json!({"a": 1}));
    }

    #[test]
    fn widget_project_id_conversion() {
        let id = ProjectId::new();
        let _: Uuid = id.into();
    }

    #[tokio::test]
    async fn invalid_stored_status_is_an_error_step_not_a_panic() {
        let provider = TypedProvider::new(WidgetProvider, WidgetCtx);
        let mut engine = engine_resource();
        // A row written before the kind was wired up: `ready` is missing.
        engine.status = serde_json::json!({ "placed": true });
        let step = provider.reconcile(&mut engine).await;
        match step {
            Step::Error(reason) => {
                assert!(reason.contains("status"), "{reason}")
            }
            other => panic!("expected an error step, got {other:?}"),
        }
        // The delete path fails the same way; the engine records the failure,
        // retries, and never drops the worker (ARC-03).
        let step = provider.delete(&mut engine).await;
        assert!(matches!(step, Step::Error(_)), "{step:?}");
    }
}
