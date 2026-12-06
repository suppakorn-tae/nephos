//! User and system actions with their steps (the `operations` and
//! `operation_steps` tables, in domain form). An operation is what the
//! dashboard's live progress shows (UX-02) and what provisioning-time
//! statistics are computed from (MON-08). It is kept after the resource is
//! gone (DB-08), so the resource's kind and name are copied, not referenced.

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::ids::{ProjectId, ResourceId, UserId};
use crate::resource::Resource;

/// Where an operation is. Mirrors the `op_status` enum.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum OperationStatus {
    /// Queued for a worker.
    #[default]
    Queued,
    /// A worker is running it.
    Running,
    /// Paused, e.g. the cluster gate is read-only (NFR-06).
    Waiting,
    /// Finished successfully.
    Succeeded,
    /// A step failed; see `error_message`.
    Failed,
    /// The user cancelled it.
    Cancelled,
}

/// How a step ended. Mirrors the `step_outcome` enum.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum StepOutcome {
    /// The step did its work.
    Ok,
    /// The step failed; the operation goes to `failed`.
    Failed,
    /// The step found its work already done (a retry, ARC-03) and skipped it.
    Skipped,
}

impl std::fmt::Display for OperationStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            OperationStatus::Queued => "queued",
            OperationStatus::Running => "running",
            OperationStatus::Waiting => "waiting",
            OperationStatus::Succeeded => "succeeded",
            OperationStatus::Failed => "failed",
            OperationStatus::Cancelled => "cancelled",
        })
    }
}

impl std::fmt::Display for StepOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            StepOutcome::Ok => "ok",
            StepOutcome::Failed => "failed",
            StepOutcome::Skipped => "skipped",
        })
    }
}

/// One user or system action (a row of `operations`).
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize, ToSchema)]
pub struct Operation {
    /// UUIDv7 identity.
    pub id: Uuid,
    /// The project the action belongs to; `None` for an admin/system action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<ProjectId>,
    /// The resource the action changes; `None` once it is gone (DB-08).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<ResourceId>,
    /// Copy of the resource's kind, kept for history (DB-08). For resources
    /// this is `Kind::as_str()`.
    pub resource_kind: String,
    /// Copy of the resource's name, kept for history (DB-08).
    pub resource_name: String,
    /// What the action is: `create`, `resize`, `publish`, … (`^[a-z_]+$`).
    pub action: String,
    /// Who started the action, if a user did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_id: Option<UserId>,
    /// Where the action is.
    pub status: OperationStatus,
    /// The generation the action must apply; done when the resource's
    /// `observed_generation` reaches this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_generation: Option<u64>,
    /// The image build a create used (MON-08).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_build_id: Option<Uuid>,
    /// The shape a create used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shape_id: Option<Uuid>,
    /// The host the action runs on, once known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<Uuid>,
    /// Whether the action builds a golden image. The column exists in v0.1;
    /// golden images themselves are out of scope until v0.3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub golden: Option<bool>,
    /// What failed, in user words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// What to do next.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_hint: Option<String>,
    /// When the action was queued, UTC (AD-11).
    pub created_at: OffsetDateTime,
    /// When it reached a final state, UTC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<OffsetDateTime>,
    /// The ordered steps (1..*, enforced by the database).
    #[serde(default)]
    pub steps: Vec<OperationStep>,
}

/// The `operations.action` rule: `^[a-z_]+$`.
pub fn is_valid_action(action: &str) -> bool {
    !action.is_empty() && action.bytes().all(|c| c.is_ascii_lowercase() || c == b'_')
}

impl Operation {
    /// A new queued operation for a resource, copying the resource's kind
    /// and name (DB-08). The project defaults to the resource's project.
    pub fn for_resource<S, T>(
        id: Uuid,
        resource: &Resource<S, T>,
        action: impl Into<String>,
        actor: Option<UserId>,
        now: OffsetDateTime,
    ) -> Result<Self> {
        let action = action.into();
        if !is_valid_action(&action) {
            return Err(Error::InvalidAction(action));
        }
        Ok(Self {
            id,
            project_id: Some(resource.project_id),
            resource_id: Some(resource.id),
            resource_kind: resource.kind.as_str().to_owned(),
            resource_name: resource.name.clone(),
            action,
            actor_id: actor,
            status: OperationStatus::Queued,
            target_generation: None,
            image_build_id: None,
            shape_id: None,
            host_id: None,
            golden: None,
            error_message: None,
            error_hint: None,
            created_at: now,
            finished_at: None,
            steps: Vec::new(),
        })
    }

    /// A new queued admin/system operation with no project and no resource.
    pub fn system(
        id: Uuid,
        resource_kind: impl Into<String>,
        resource_name: impl Into<String>,
        action: impl Into<String>,
        actor: Option<UserId>,
        now: OffsetDateTime,
    ) -> Result<Self> {
        let action = action.into();
        if !is_valid_action(&action) {
            return Err(Error::InvalidAction(action));
        }
        Ok(Self {
            id,
            project_id: None,
            resource_id: None,
            resource_kind: resource_kind.into(),
            resource_name: resource_name.into(),
            action,
            actor_id: actor,
            status: OperationStatus::Queued,
            target_generation: None,
            image_build_id: None,
            shape_id: None,
            host_id: None,
            golden: None,
            error_message: None,
            error_hint: None,
            created_at: now,
            finished_at: None,
            steps: Vec::new(),
        })
    }

    /// Moves the operation to `running` (the step timestamps carry the time).
    pub fn start(&mut self) {
        self.status = OperationStatus::Running;
    }

    /// Moves the operation to `waiting`, e.g. under the cluster gate.
    pub fn wait(&mut self) {
        self.status = OperationStatus::Waiting;
    }

    /// Moves the operation to `succeeded`.
    pub fn succeed(&mut self, now: OffsetDateTime) {
        self.status = OperationStatus::Succeeded;
        self.finished_at = Some(now);
    }

    /// Moves the operation to `failed` with the reason and hint.
    pub fn fail(&mut self, reason: impl Into<String>, hint: Option<String>, now: OffsetDateTime) {
        self.status = OperationStatus::Failed;
        self.error_message = Some(reason.into());
        self.error_hint = hint;
        self.finished_at = Some(now);
    }

    /// Moves the operation to `cancelled`.
    pub fn cancel(&mut self, now: OffsetDateTime) {
        self.status = OperationStatus::Cancelled;
        self.finished_at = Some(now);
    }

    /// Adds a step starting at `seq` (0-based, matching the database).
    pub fn add_step(&mut self, name: impl Into<String>, now: OffsetDateTime) -> u32 {
        let seq = self.steps.len() as u32;
        self.steps.push(OperationStep::start(seq, name, now));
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

/// One step of an operation (a row of `operation_steps`).
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize, ToSchema)]
pub struct OperationStep {
    /// 0-based position in the operation's plan (`smallint >= 0` in the database).
    pub seq: u32,
    /// Stable, human-readable name: `place`, `clone`, `boot`, …
    pub name: String,
    /// When the step started, UTC (AD-11).
    pub started_at: OffsetDateTime,
    /// When it finished, UTC; `None` while it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<OffsetDateTime>,
    /// How it ended; `None` while it runs (the database ties this to
    /// `finished_at`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<StepOutcome>,
}

impl OperationStep {
    /// A running step.
    pub fn start(seq: u32, name: impl Into<String>, started_at: OffsetDateTime) -> Self {
        Self {
            seq,
            name: name.into(),
            started_at,
            finished_at: None,
            outcome: None,
        }
    }

    /// Finishes the step; the database requires `finished_at >= started_at`.
    pub fn finish(&mut self, outcome: StepOutcome, finished_at: OffsetDateTime) {
        debug_assert!(finished_at >= self.started_at);
        self.outcome = Some(outcome);
        self.finished_at = Some(finished_at);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kinds::Kind;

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

    fn resource(now: OffsetDateTime) -> Resource<(), ()> {
        Resource::new(
            ResourceId::new(),
            ProjectId::new(),
            Kind::Vm,
            "web-1",
            None,
            (),
            (),
            None,
            now,
        )
        .expect("valid resource")
    }

    #[test]
    fn operation_copies_kind_and_name_for_history() {
        let now = at("2026-12-06T08:00:00Z");
        let r = resource(now);
        let op = Operation::for_resource(Uuid::now_v7(), &r, "create", Some(UserId::new()), now)
            .unwrap();
        assert_eq!(op.resource_kind, "vm");
        assert_eq!(op.resource_name, "web-1");
        assert_eq!(op.resource_id, Some(r.id));
        assert_eq!(op.project_id, Some(r.project_id));
        assert_eq!(op.status, OperationStatus::Queued);

        let sys =
            Operation::system(Uuid::now_v7(), "project", "demo", "create", None, now).unwrap();
        assert!(sys.project_id.is_none() && sys.resource_id.is_none());
    }

    #[test]
    fn action_rule_matches_the_database() {
        assert!(is_valid_action("create"));
        assert!(is_valid_action("make_public"));
        assert!(!is_valid_action(""));
        assert!(!is_valid_action("Create"));
        assert!(!is_valid_action("make-public"));
        assert!(
            Operation::for_resource(
                Uuid::now_v7(),
                &resource(at("2026-12-06T08:00:00Z")),
                "Make",
                None,
                at("2026-12-06T08:00:00Z")
            )
            .is_err()
        );
    }

    #[test]
    fn operation_transitions_and_steps() {
        let t0 = at("2026-12-06T08:00:00Z");
        let t1 = at("2026-12-06T08:00:30Z");
        let t2 = at("2026-12-06T08:01:00Z");
        let mut op =
            Operation::system(Uuid::now_v7(), "project", "demo", "create", None, t0).unwrap();

        op.start();
        assert_eq!(op.status, OperationStatus::Running);
        assert!(!op.is_finished());

        let seq = op.add_step("place", t0);
        assert_eq!(seq, 0);
        assert_eq!(op.steps[0].started_at, t0);
        assert!(op.steps[0].outcome.is_none());
        op.steps[0].finish(StepOutcome::Skipped, t1);
        assert_eq!(op.steps[0].outcome, Some(StepOutcome::Skipped));
        assert_eq!(op.steps[0].finished_at, Some(t1));

        op.wait();
        assert_eq!(op.status, OperationStatus::Waiting);

        op.fail(
            "cluster is read-only".to_owned(),
            Some("wait for quorum".to_owned()),
            t2,
        );
        assert_eq!(op.status, OperationStatus::Failed);
        assert!(op.is_finished());
        assert_eq!(op.finished_at, Some(t2));
    }

    #[test]
    fn operation_serializes() {
        let now = at("2026-12-06T08:00:00Z");
        let mut op =
            Operation::system(Uuid::now_v7(), "project", "demo", "create", None, now).unwrap();
        op.start();
        op.add_step("place", now);
        let json = serde_json::to_string(&op).unwrap();
        assert!(json.contains(r#""status":"running""#));
        let back: Operation = serde_json::from_str(&json).unwrap();
        assert_eq!(op, back);
    }
}
