//! Operations and steps for the reconciler: a provider, registered by kind,
//! moves a resource one step at a time while the engine records start/end UTC
//! timings and outcomes (MON-08).

pub mod adapter;

use std::collections::HashMap;
use std::ops::ControlFlow;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use time::OffsetDateTime;
use uuid::Uuid;

use nephos_core::condition::{Condition, ConditionType};
pub use nephos_core::operation::{OperationStatus, StepOutcome};
use nephos_core::resource::Phase;

/// What one reconcile step achieved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// The resource is at spec; no more steps this generation.
    Done,
    /// One step finished; more steps may remain.
    Progress {
        /// Stable, human-readable step name: `place`, `clone`, `boot`, …
        name: &'static str,
        /// How the step ended.
        outcome: StepOutcome,
    },
    /// Do not retry yet: reschedule after this duration. The text says what
    /// the provider waits for (`None`: it gave no reason).
    Wait(Duration, Option<String>),
    /// A step failed; the resource goes to `error` with this reason.
    Error(String),
}

/// Provider-owned lifecycle changes to commit with the operation, or a single step.
pub type AdoptionStep = ControlFlow<sqlx::Transaction<'static, sqlx::Postgres>, Step>;

/// A provider registered by kind.
///
/// Object-safe so the registry can hold one boxed provider per resource kind.
/// The engine never knows a provider's typed spec/status; providers read and
/// write those through their own context and subtype tables.
#[async_trait]
pub trait Provider: Send + Sync {
    /// The resource kind this provider serves, e.g. `"vpc"`.
    fn kind(&self) -> &str;

    /// Move the resource one step toward its spec.
    ///
    /// `resource` holds the supertype lifecycle fields plus observed
    /// conditions and the typed `spec`/`status` (JSONB), which the provider
    /// may mutate. Returns what happened.
    async fn reconcile(&self, resource: &mut EngineResource) -> Step;

    /// Remove what this resource created in the real world. Its children are
    /// already gone (ARC-08); the engine frees allocations and removes the
    /// row afterwards. Safe to call any number of times (ARC-03).
    async fn delete(&self, resource: &mut EngineResource) -> Step;

    /// Advances an adoption, with the finish path reading the committed decision.
    async fn adoption_step(&self, _id: Uuid, _finish: bool) -> AdoptionStep {
        ControlFlow::Continue(Step::Error("provider does not support adoption".into()))
    }
}

/// One reconcile operation for a resource, tracked in memory and persisted
/// to the `operations` / `operation_steps` tables.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Operation {
    /// The operation's id (`operations.id`).
    pub id: Uuid,
    /// The project the operation belongs to (`operations.project_id`).
    pub project_id: Uuid,
    /// The resource this operation reconciles (`operations.resource_id`).
    pub resource_id: Uuid,
    /// The resource's kind (`operations.resource_kind`).
    pub kind: String,
    /// The resource's name (`operations.resource_name`).
    pub name: String,
    /// Where the operation is (`operations.status`, mirrors `op_status`).
    pub status: OperationStatus,
    /// The generation this operation must apply (`operations.target_generation`).
    pub target_generation: u64,
    /// When the operation was queued (`operations.created_at`).
    pub created_at: OffsetDateTime,
    /// When it reached a final state (`operations.finished_at`).
    pub finished_at: Option<OffsetDateTime>,
    /// The ordered steps recorded so far.
    pub steps: Vec<StepRecord>,
}

/// One recorded step (`operation_steps`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepRecord {
    /// 0-based position in the operation's plan (`operation_steps.seq`).
    pub seq: u32,
    /// Stable, human-readable step name.
    pub name: String,
    /// When the step started, UTC (`operation_steps.started_at`).
    pub started_at: OffsetDateTime,
    /// When it finished, UTC; `None` while it runs.
    pub finished_at: Option<OffsetDateTime>,
    /// How it ended; `None` while it runs.
    pub outcome: Option<StepOutcome>,
}

impl Operation {
    /// A new operation for `resource`, targeting its current generation.
    pub fn for_resource(id: Uuid, resource: &EngineResource, now: OffsetDateTime) -> Self {
        Self {
            id,
            project_id: resource.project_id,
            resource_id: resource.id,
            kind: resource.kind.clone(),
            name: resource.name.clone(),
            status: OperationStatus::Queued,
            target_generation: resource.generation,
            created_at: now,
            finished_at: None,
            steps: Vec::new(),
        }
    }

    /// Records a step and returns its sequence.
    pub fn add_step(&mut self, name: impl Into<String>, started_at: OffsetDateTime) -> u32 {
        let seq = self.steps.len() as u32;
        self.steps.push(StepRecord {
            seq,
            name: name.into(),
            started_at,
            finished_at: None,
            outcome: None,
        });
        seq
    }

    /// Whether the operation reached a final state.
    pub fn is_finished(&self) -> bool {
        matches!(
            self.status,
            OperationStatus::Succeeded | OperationStatus::Failed | OperationStatus::Cancelled
        )
    }
}

/// The registry of providers, keyed by resource kind.
#[derive(Default)]
pub struct Registry {
    providers: HashMap<String, Box<dyn Provider>>,
}

impl Registry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `provider` under its own [`Provider::kind`].
    pub fn register(&mut self, provider: Box<dyn Provider>) {
        self.providers.insert(provider.kind().to_owned(), provider);
    }

    /// Returns the provider for `kind`, if registered.
    pub fn get(&self, kind: &str) -> Option<&dyn Provider> {
        self.providers.get(kind).map(|p| p.as_ref())
    }

    /// The number of registered providers.
    pub fn len(&self) -> usize {
        self.providers.len()
    }

    /// Whether no provider is registered.
    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }
}

/// One resource, at the engine's level: the supertype lifecycle fields plus
/// the observed conditions. Providers mutate conditions and lifecycle fields
/// through this; the engine persists them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineResource {
    /// UUIDv7 identity (AD-09).
    pub id: Uuid,
    /// The project that owns the resource.
    pub project_id: Uuid,
    /// What kind of resource this is.
    pub kind: String,
    /// The user-visible name.
    pub name: String,
    /// The owning resource, if any.
    pub parent_id: Option<Uuid>,
    /// Where the lifecycle is.
    pub phase: Phase,
    /// Bumped by the API on every spec change; starts at 1.
    pub generation: u64,
    /// Set by the reconciler when the spec is fully applied.
    pub observed_generation: u64,
    /// What failed, in user words.
    pub error_reason: Option<String>,
    /// What to do next.
    pub error_hint: Option<String>,
    /// Creation time, UTC.
    pub created_at: OffsetDateTime,
    /// Last change, UTC.
    pub updated_at: OffsetDateTime,
    /// When deletion was requested; `None` until then.
    pub deleting_at: Option<OffsetDateTime>,
    /// The kind's typed spec, as JSON. Only the API writes it.
    pub spec: Value,
    /// The kind's typed status, as JSON. Only the reconciler writes it.
    pub status: Value,
    /// Observed conditions (`Placed`, `Cloned`, `Ready`, …).
    pub conditions: Vec<Condition>,
}

impl EngineResource {
    /// Whether the applied state matches the latest spec.
    pub fn is_current(&self) -> bool {
        self.observed_generation == self.generation
    }

    /// Marks the spec fully applied: `observed_generation = generation`.
    pub fn mark_observed(&mut self) {
        self.observed_generation = self.generation;
    }

    /// Moves the resource to `error` with the reason and hint (UX-03).
    pub fn set_error(&mut self, reason: impl Into<String>, hint: Option<String>) {
        self.phase = Phase::Error;
        self.error_reason = Some(reason.into());
        self.error_hint = hint;
    }

    /// Clears `error_reason` and `error_hint`.
    pub fn clear_error(&mut self) {
        self.error_reason = None;
        self.error_hint = None;
    }

    /// Records that deletion was requested; the engine deletes children first
    /// (ARC-08).
    pub fn request_deletion(&mut self, now: OffsetDateTime) {
        self.phase = Phase::Deleting;
        self.deleting_at = Some(now);
        self.updated_at = now;
    }

    /// The condition of the given type, if observed.
    pub fn condition(&self, kind: &ConditionType) -> Option<&Condition> {
        self.conditions.iter().find(|c| c.kind == *kind)
    }

    /// Upserts a condition, keeping the previous transition time when the
    /// status did not change.
    pub fn set_condition(&mut self, condition: Condition) {
        match self
            .conditions
            .iter_mut()
            .find(|c| c.kind == condition.kind)
        {
            Some(existing) => {
                let transitioned = existing.status != condition.status;
                let previous_transition = existing.last_transition_at;
                *existing = condition;
                if !transitioned {
                    existing.last_transition_at = previous_transition;
                }
            }
            None => self.conditions.push(condition),
        }
    }
}

/// The JSON `Value` a provider uses for its typed spec/status.
pub type JsonValue = Value;

#[cfg(test)]
mod tests;
