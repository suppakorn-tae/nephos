//! The provider contract (ARC-07): one `Provider` per resource kind moves the
//! real world — Proxmox, Cloudflare, Tailscale, the host agents — one step at
//! a time toward the stored spec, and is safe to run any number of times
//! (ARC-03). See "The provider contract" in `docs/architecture.md`.
//!
//! This crate stays I/O-free: the services a provider needs (database pool,
//! `pve-client`, …) are its own associated `Ctx`, defined by the provider
//! crate, not by `nephos-core`.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::operation::StepOutcome;
use crate::resource::Resource;

/// One provider per kind: it validates spec changes and moves the real world
/// toward the spec.
///
/// `Spec` and `Status` are the kind's typed shape; they feed the OpenAPI
/// document and the UI form (ARC-06). `Ctx` is the provider's own context —
/// the services it needs while working (database pool, `pve-client`, …),
/// defined per provider crate so this crate stays I/O-free.
#[async_trait]
pub trait Provider: Send + Sync {
    /// The kind this provider serves; must be one of
    /// [`Kind::as_str`](crate::Kind::as_str) values.
    const KIND: &'static str;

    /// What the user asked for (the spec of the kind's subtype table).
    type Spec: Serialize + DeserializeOwned + ToSchema + Send + Sync;

    /// What is true (the observed state the provider maintains).
    type Status: Serialize + DeserializeOwned + ToSchema + Send + Sync;

    /// The services this provider needs while working.
    type Ctx: Send;

    /// Pure: shape checks, quota and capacity. Runs in the API before
    /// anything is saved, so it must not mutate the world.
    async fn validate(
        &self,
        ctx: &Self::Ctx,
        new: &Self::Spec,
        old: Option<&Self::Spec>,
    ) -> std::result::Result<(), ValidationFailure>;

    /// Move the real world one step toward the spec.
    ///
    /// Must be safe to call any number of times (ARC-03): decide identity
    /// before creating, mark and re-adopt outside objects with the resource
    /// UUID, and checkpoint long tasks in the status.
    async fn reconcile(
        &self,
        ctx: &Self::Ctx,
        r: &mut Resource<Self::Spec, Self::Status>,
    ) -> Outcome;

    /// Remove what this resource created in the real world. Its children are
    /// already gone (ARC-08); the engine frees allocations and removes the
    /// row afterwards.
    async fn delete(&self, ctx: &Self::Ctx, r: &mut Resource<Self::Spec, Self::Status>) -> Outcome;
}

/// What a `reconcile` or `delete` call achieved.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Outcome {
    /// The spec is fully applied (or, for `delete`, everything is removed).
    Done,
    /// A step finished; more steps remain.
    Progress(Step),
    /// Do not retry yet: for example the cluster is read-only (NFR-06) or a
    /// VM is locked by Proxmox.
    Wait(WaitReason, Duration),
    /// A step failed; the resource goes to `error` with this reason (VM-06).
    Failed(UserError),
}

/// A step that finished (or was skipped), for the live progress display
/// (UX-02) and the step checkpoint of a retry (ARC-03).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Step {
    /// 0-based position of the step in the operation's plan.
    pub seq: u32,
    /// Stable, human-readable step name (`place`, `clone`, `boot`, …).
    pub name: &'static str,
    /// Whether the step did work (`Ok`) or found its work already done
    /// (`Skipped`). Use [`Outcome::Failed`] for failures.
    pub outcome: StepOutcome,
}

/// Why a provider asked to wait before the next attempt.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WaitReason(String);

impl WaitReason {
    /// A free-form wait reason, e.g. `cluster is read-only`.
    pub fn new(reason: impl Into<String>) -> Self {
        Self(reason.into())
    }

    /// The reason text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for WaitReason {
    fn from(reason: String) -> Self {
        Self(reason)
    }
}

impl From<&str> for WaitReason {
    fn from(reason: &str) -> Self {
        Self(reason.to_owned())
    }
}

impl fmt::Display for WaitReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A user-facing failure: what failed and what to do next (UX-03).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize, ToSchema)]
pub struct UserError {
    /// What failed, in words a user can act on.
    pub reason: String,
    /// What to do next.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl UserError {
    /// A failure with a "what to do next" hint.
    pub fn new(reason: impl Into<String>, hint: Option<String>) -> Self {
        Self {
            reason: reason.into(),
            hint,
        }
    }
}

impl fmt::Display for UserError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.reason)?;
        if let Some(hint) = &self.hint {
            write!(f, " ({hint})")?;
        }
        Ok(())
    }
}

impl std::error::Error for UserError {}

/// A spec that failed `validate`, with a user-readable reason (a 422 on the
/// API).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize, ToSchema)]
pub struct ValidationFailure {
    /// What is wrong with the spec.
    pub reason: String,
    /// What to change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl ValidationFailure {
    /// A validation failure with a "what to change" hint.
    pub fn new(reason: impl Into<String>, hint: Option<String>) -> Self {
        Self {
            reason: reason.into(),
            hint,
        }
    }
}

impl fmt::Display for ValidationFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.reason)?;
        if let Some(hint) = &self.hint {
            write!(f, " ({hint})")?;
        }
        Ok(())
    }
}

impl std::error::Error for ValidationFailure {}

#[cfg(test)]
mod tests {
    //! A fake provider showing the intended use of the contract: three
    //! idempotent steps (place, clone, boot), each safe to run twice (ARC-03).

    use super::*;
    use crate::condition::{Condition, ConditionStatus, ConditionType};
    use crate::ids::{ProjectId, ResourceId, UserId};
    use crate::kinds::Kind;
    use crate::resource::Phase;
    use time::OffsetDateTime;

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

    #[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize, ToSchema)]
    struct WidgetSpec {
        count: u32,
    }

    #[derive(Clone, Copy, Default, PartialEq, Eq, Debug, Serialize, Deserialize, ToSchema)]
    struct WidgetStatus {
        placed: bool,
        cloned: bool,
        booted: bool,
    }

    /// The fake provider needs no services.
    struct WidgetCtx;

    struct WidgetProvider;

    #[async_trait::async_trait]
    impl Provider for WidgetProvider {
        const KIND: &'static str = "widget";
        type Spec = WidgetSpec;
        type Status = WidgetStatus;
        type Ctx = WidgetCtx;

        async fn validate(
            &self,
            _ctx: &Self::Ctx,
            new: &Self::Spec,
            _old: Option<&Self::Spec>,
        ) -> std::result::Result<(), ValidationFailure> {
            if new.count == 0 {
                return Err(ValidationFailure::new(
                    "count must be >= 1",
                    Some("pick a shape with at least one widget".to_owned()),
                ));
            }
            Ok(())
        }

        async fn reconcile(
            &self,
            _ctx: &Self::Ctx,
            r: &mut Resource<Self::Spec, Self::Status>,
        ) -> Outcome {
            // Step 1: place. A retry finds the placement and skips.
            if !r.status.placed {
                r.status.placed = true;
                r.phase = Phase::Provisioning;
                r.set_condition(Condition::new(
                    ConditionType::Placed,
                    ConditionStatus::True,
                    r.generation,
                    at("2026-12-06T08:00:00Z"),
                ));
                return Outcome::Progress(Step {
                    seq: 0,
                    name: "place",
                    outcome: StepOutcome::Ok,
                });
            }
            // Step 2: clone. Already cloned on a retry, so skipped.
            if !r.status.cloned {
                r.status.cloned = true;
                r.set_condition(Condition::new(
                    ConditionType::Cloned,
                    ConditionStatus::True,
                    r.generation,
                    at("2026-12-06T08:01:00Z"),
                ));
                return Outcome::Progress(Step {
                    seq: 1,
                    name: "clone",
                    outcome: StepOutcome::Skipped,
                });
            }
            // Step 3: boot, then done.
            if !r.status.booted {
                r.status.booted = true;
                r.set_condition(Condition::new(
                    ConditionType::Booted,
                    ConditionStatus::True,
                    r.generation,
                    at("2026-12-06T08:02:00Z"),
                ));
                return Outcome::Progress(Step {
                    seq: 2,
                    name: "boot",
                    outcome: StepOutcome::Ok,
                });
            }
            r.phase = Phase::Ready;
            r.mark_observed();
            Outcome::Done
        }

        async fn delete(
            &self,
            _ctx: &Self::Ctx,
            r: &mut Resource<Self::Spec, Self::Status>,
        ) -> Outcome {
            r.status = WidgetStatus::default();
            Outcome::Done
        }
    }

    fn widget() -> Resource<WidgetSpec, WidgetStatus> {
        Resource::new(
            ResourceId::new(),
            ProjectId::new(),
            Kind::Vm,
            "widget-1",
            None,
            WidgetSpec { count: 2 },
            WidgetStatus::default(),
            Some(UserId::new()),
            at("2026-12-06T08:00:00Z"),
        )
        .expect("valid resource")
    }

    #[tokio::test]
    async fn validate_rejects_and_accepts_specs() {
        let provider = WidgetProvider;
        let ctx = WidgetCtx;
        assert!(
            provider
                .validate(&ctx, &WidgetSpec { count: 0 }, None)
                .await
                .is_err()
        );
        assert!(
            provider
                .validate(&ctx, &WidgetSpec { count: 2 }, None)
                .await
                .is_ok()
        );
        assert!(
            provider
                .validate(
                    &ctx,
                    &WidgetSpec { count: 4 },
                    Some(&WidgetSpec { count: 2 })
                )
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn reconcile_drives_a_resource_to_ready() {
        let provider = WidgetProvider;
        let ctx = WidgetCtx;
        let mut r = widget();

        let mut outcomes = Vec::new();
        for _ in 0..10 {
            match provider.reconcile(&ctx, &mut r).await {
                Outcome::Done => break,
                other => outcomes.push(other),
            }
        }

        assert_eq!(
            outcomes,
            vec![
                Outcome::Progress(Step {
                    seq: 0,
                    name: "place",
                    outcome: StepOutcome::Ok
                }),
                Outcome::Progress(Step {
                    seq: 1,
                    name: "clone",
                    outcome: StepOutcome::Skipped
                }),
                Outcome::Progress(Step {
                    seq: 2,
                    name: "boot",
                    outcome: StepOutcome::Ok
                }),
            ]
        );
        assert_eq!(r.phase, Phase::Ready);
        assert!(r.is_current());
        assert_eq!(r.conditions.len(), 3);
        for ty in [
            ConditionType::Placed,
            ConditionType::Cloned,
            ConditionType::Booted,
        ] {
            assert_eq!(
                r.condition(&ty).unwrap().status,
                ConditionStatus::True,
                "{ty} observed true"
            );
        }
    }

    #[tokio::test]
    async fn retrying_reconcile_is_idempotent() {
        let provider = WidgetProvider;
        let ctx = WidgetCtx;
        let mut r = widget();
        loop {
            if matches!(provider.reconcile(&ctx, &mut r).await, Outcome::Done) {
                break;
            }
        }
        let before = r.clone();
        // Run it twice more: the world is already at the spec, so nothing
        // happens again (ARC-03).
        assert_eq!(provider.reconcile(&ctx, &mut r).await, Outcome::Done);
        assert_eq!(provider.reconcile(&ctx, &mut r).await, Outcome::Done);
        assert_eq!(r, before);
    }

    #[tokio::test]
    async fn delete_rolls_the_status_back() {
        let provider = WidgetProvider;
        let ctx = WidgetCtx;
        let mut r = widget();
        loop {
            if matches!(provider.reconcile(&ctx, &mut r).await, Outcome::Done) {
                break;
            }
        }
        assert_eq!(provider.delete(&ctx, &mut r).await, Outcome::Done);
        assert_eq!(r.status, WidgetStatus::default());
    }

    #[test]
    fn wait_and_failed_carry_details() {
        let wait = Outcome::Wait(
            WaitReason::new("cluster is read-only"),
            Duration::from_secs(30),
        );
        assert_eq!(
            wait,
            Outcome::Wait(
                WaitReason::from("cluster is read-only"),
                Duration::from_secs(30)
            )
        );

        let err = UserError::new(
            "the host has no free memory",
            Some("free a VM or add capacity".to_owned()),
        );
        let UserError { reason, hint } = &err;
        assert_eq!(reason.as_str(), "the host has no free memory");
        assert_eq!(hint.as_deref(), Some("free a VM or add capacity"));
        assert_eq!(
            err.to_string(),
            "the host has no free memory (free a VM or add capacity)"
        );

        let failed = Outcome::Failed(err.clone());
        assert!(matches!(failed, Outcome::Failed(_)));

        let failure = ValidationFailure::new(
            "vcpu must be a power of two",
            Some("use 1, 2, 4 or 8".to_owned()),
        );
        assert_eq!(
            failure.to_string(),
            "vcpu must be a power of two (use 1, 2, 4 or 8)"
        );
    }
}
