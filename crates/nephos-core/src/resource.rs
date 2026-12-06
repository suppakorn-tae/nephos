//! The resource envelope: one row of `resources` (identity, name, owner tree,
//! lifecycle, generations) plus the kind-specific `spec` (what the user asked
//! for), `status` (what is true) and the observed conditions. Kind-specific
//! columns live in a typed subtype table per kind (DB-01); the provider
//! moves them between the real world and these fields.

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::ToSchema;

use crate::condition::{Condition, ConditionType};
use crate::error::{Error, Result};
use crate::ids::{ProjectId, ResourceId, UserId};
use crate::kinds::Kind;

/// Where a resource is in its lifecycle. Mirrors the `resource_phase` enum.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    /// Saved; no worker has picked it up yet.
    #[default]
    Pending,
    /// A worker is creating or applying it.
    Provisioning,
    /// Fully matches the spec.
    Ready,
    /// A spec change is being applied.
    Updating,
    /// A step failed; see `error_reason` and `error_hint`.
    Error,
    /// Deletion requested; children are deleted first (ARC-08).
    Deleting,
}

impl std::fmt::Display for Phase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Phase::Pending => "pending",
            Phase::Provisioning => "provisioning",
            Phase::Ready => "ready",
            Phase::Updating => "updating",
            Phase::Error => "error",
            Phase::Deleting => "deleting",
        })
    }
}

/// One resource: the supertype row plus spec, status and conditions.
///
/// `S` is the kind's spec (what the user asked for) and `T` its status (what
/// is true); both are the provider's associated types
/// (`Provider::Spec` / `Provider::Status`).
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize, ToSchema)]
pub struct Resource<S, T> {
    /// The resource's UUIDv7 identity (also the Proxmox `nephos-uid`).
    pub id: ResourceId,
    /// The project that owns the resource (PRJ-01).
    pub project_id: ProjectId,
    /// What kind of resource this is.
    pub kind: Kind,
    /// The user-visible name; unique per (project, kind).
    pub name: String,
    /// The owning resource, if any (ARC-08); `None` at the top level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<ResourceId>,
    /// Where the lifecycle is.
    pub phase: Phase,
    /// Bumped by the API on every spec change; starts at 1.
    pub generation: u64,
    /// Set by the reconciler when the spec is fully applied.
    pub observed_generation: u64,
    /// What failed, in user words (UX-03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_reason: Option<String>,
    /// What to do next (UX-03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_hint: Option<String>,
    /// Who created the resource, if a user did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<UserId>,
    /// Creation time, UTC (AD-11).
    pub created_at: OffsetDateTime,
    /// Last change, UTC (AD-11).
    pub updated_at: OffsetDateTime,
    /// When deletion was requested; `None` until then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleting_at: Option<OffsetDateTime>,
    /// What the user asked for; only the API writes it.
    pub spec: S,
    /// What is true; only the reconciler writes it.
    pub status: T,
    /// Observed conditions (`Placed`, `Cloned`, …, `Ready`).
    #[serde(default)]
    pub conditions: Vec<Condition>,
}

/// The `resources.name` rule: `^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$`.
pub fn is_valid_name(name: &str) -> bool {
    let b = name.as_bytes();
    if b.is_empty() || b.len() > 63 {
        return false;
    }
    let ascii_alnum = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    ascii_alnum(b[0])
        && (b.len() == 1 || ascii_alnum(b[b.len() - 1]))
        && b.iter().all(|c| ascii_alnum(*c) || *c == b'-')
}

impl<S, T> Resource<S, T> {
    /// Builds a fresh resource in phase `pending`, generation 1, observed 0.
    ///
    /// Validates the rules the database enforces: the name rule,
    /// `parent_id <> id` and `observed_generation <= generation`.
    // The constructor mirrors the `resources` supertype row, whose identity
    // columns are all mandatory; splitting it would only move the width.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: ResourceId,
        project_id: ProjectId,
        kind: Kind,
        name: impl Into<String>,
        parent_id: Option<ResourceId>,
        spec: S,
        status: T,
        created_by: Option<UserId>,
        now: OffsetDateTime,
    ) -> Result<Self> {
        let name = name.into();
        if !is_valid_name(&name) {
            return Err(Error::InvalidName(name));
        }
        if Some(id) == parent_id {
            return Err(Error::OwnParent);
        }
        Ok(Self {
            id,
            project_id,
            kind,
            name,
            parent_id,
            phase: Phase::Pending,
            generation: 1,
            observed_generation: 0,
            error_reason: None,
            error_hint: None,
            created_by,
            created_at: now,
            updated_at: now,
            deleting_at: None,
            spec,
            status,
            conditions: Vec::new(),
        })
    }

    /// Bumps `generation` by one. The API calls this after changing `spec`,
    /// before saving (every spec change is a new generation).
    pub fn bump_generation(&mut self) {
        self.generation += 1;
    }

    /// Marks the spec fully applied: `observed_generation = generation`.
    pub fn mark_observed(&mut self) {
        self.observed_generation = self.generation;
    }

    /// Whether the applied state matches the latest spec.
    pub fn is_current(&self) -> bool {
        self.observed_generation == self.generation
    }

    /// Moves the resource to `error` with the reason and hint (UX-03).
    pub fn set_error(&mut self, reason: impl Into<String>, hint: Option<String>) {
        self.phase = Phase::Error;
        self.error_reason = Some(reason.into());
        self.error_hint = hint;
    }

    /// Clears `error_reason` and `error_hint`; the engine sets the phase.
    pub fn clear_error(&mut self) {
        self.error_reason = None;
        self.error_hint = None;
    }

    /// Records that deletion was requested; the engine deletes children
    /// first (ARC-08).
    pub fn request_deletion(&mut self, now: OffsetDateTime) {
        self.phase = Phase::Deleting;
        self.deleting_at = Some(now);
        self.updated_at = now;
    }

    /// The condition of the given type, if observed.
    pub fn condition(&self, kind: &ConditionType) -> Option<&Condition> {
        self.conditions.iter().find(|c| c.kind == *kind)
    }

    /// Upserts a condition. The condition's `last_transition_at` is kept from
    /// the previous observation when the status did not change; the caller
    /// sets it to the observation time in `Condition::new`.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::condition::{ConditionStatus, ConditionType};
    use serde::{Deserialize, Serialize};
    use utoipa::ToSchema;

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

    #[derive(Clone, Copy, Default, PartialEq, Eq, Debug, Serialize, Deserialize, ToSchema)]
    struct Spec {
        vcpu: u32,
    }

    #[derive(Clone, Copy, Default, PartialEq, Eq, Debug, Serialize, Deserialize, ToSchema)]
    struct Status;

    fn resource(now: OffsetDateTime) -> Resource<Spec, Status> {
        Resource::new(
            ResourceId::new(),
            ProjectId::new(),
            Kind::Vm,
            "web-1",
            None,
            Spec { vcpu: 2 },
            Status,
            Some(UserId::new()),
            now,
        )
        .expect("valid resource")
    }

    #[test]
    fn name_rule_matches_the_database() {
        for ok in ["a", "web-1", "a-1", "abc-def-ghi", &"x".repeat(63)] {
            assert!(is_valid_name(ok), "{ok:?} must be valid");
        }
        for bad in ["", "X", "web_", "-web", "web-", &"x".repeat(64), "web.1"] {
            assert!(!is_valid_name(bad), "{bad:?} must be invalid");
        }
    }

    #[test]
    fn constructor_rejects_own_parent_and_bad_names() {
        let now = at("2026-12-06T08:00:00Z");
        let id = ResourceId::new();
        let own = Resource::new(
            id,
            ProjectId::new(),
            Kind::Vm,
            "web-1",
            Some(id),
            Spec::default(),
            Status,
            None,
            now,
        );
        assert!(matches!(own, Err(Error::OwnParent)));
        assert!(matches!(
            Resource::new(
                ResourceId::new(),
                ProjectId::new(),
                Kind::Vm,
                "Bad Name",
                None,
                Spec::default(),
                Status,
                None,
                now
            ),
            Err(Error::InvalidName(_))
        ));
    }

    #[test]
    fn generation_lifecycle() {
        let now = at("2026-12-06T08:00:00Z");
        let mut r = resource(now);
        assert_eq!(r.generation, 1);
        assert_eq!(r.observed_generation, 0);
        assert!(!r.is_current());

        r.mark_observed();
        assert!(r.is_current());

        r.spec = Spec { vcpu: 4 };
        r.bump_generation();
        assert_eq!(r.generation, 2);
        assert!(!r.is_current());

        r.mark_observed();
        assert!(r.is_current());
        assert_eq!(r.observed_generation, 2);
    }

    #[test]
    fn error_and_deletion_transitions() {
        let now = at("2026-12-06T08:00:00Z");
        let mut r = resource(now);
        r.set_error(
            "host is out of capacity".to_owned(),
            Some("try again later".to_owned()),
        );
        assert_eq!(r.phase, Phase::Error);
        assert_eq!(r.error_hint.as_deref(), Some("try again later"));
        r.clear_error();
        assert!(r.error_reason.is_none() && r.error_hint.is_none());

        let later = at("2026-12-06T09:00:00Z");
        r.request_deletion(later);
        assert_eq!(r.phase, Phase::Deleting);
        assert_eq!(r.deleting_at, Some(later));
        assert_eq!(r.updated_at, later);
    }

    #[test]
    fn conditions_upsert_keeps_transition_time_until_the_status_changes() {
        let t0 = at("2026-12-06T08:00:00Z");
        let t1 = at("2026-12-06T08:01:00Z");
        let t2 = at("2026-12-06T08:02:00Z");
        let mut r = resource(t0);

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
            t2,
        ));
        let ready = r.condition(&ConditionType::Ready).unwrap();
        assert_eq!(ready.status, ConditionStatus::True);
        assert_eq!(ready.last_transition_at, t2);
        assert_eq!(r.conditions.len(), 1);
    }

    #[test]
    fn resource_envelope_serializes() {
        let r = resource(at("2026-12-06T08:00:00Z"));
        let json = serde_json::to_string(&r).unwrap();
        assert!(json.contains(r#""kind":"vm""#));
        assert!(json.contains(r#""phase":"pending""#));
        let back: Resource<Spec, Status> = serde_json::from_str(&json).unwrap();
        assert_eq!(r, back);
    }
}
