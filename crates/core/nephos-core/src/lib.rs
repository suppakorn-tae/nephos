//! Shared domain types for Nephos: the vocabulary the API, the engine, the
//! store and the providers agree on (ARC-06).
//!
//! - **IDs** — [`ResourceId`], [`ProjectId`], [`UserId`]; all UUIDv7 (AD-09);
//! - **The kind registry** — [`Kind`], one per provider (ARC-07);
//! - **The resource envelope** — [`Resource`] with [`Phase`], generations,
//!   and errors that say what to do next (UX-03);
//! - **Observed conditions** — [`Condition`], [`ConditionType`];
//! - **Operations and steps** — [`Operation`], the live progress the
//!   dashboard shows (UX-02);
//! - **The provider contract** — the [`Provider`] trait every resource kind
//!   implements, with its [`Outcome`]s.
//!
//! **No I/O in this crate**: no database, network or filesystem access.
//! Timestamps are UTC everywhere (AD-11).

pub mod addon;

#[cfg(test)]
mod addon_tests;

pub mod condition;
pub mod error;
pub mod ids;
pub mod kinds;
pub mod operation;
pub mod provider;
pub mod resource;

pub use addon::{Device, Manifest, ManifestError, Require, Scripts, Version, VersionSource};
pub use condition::{Condition, ConditionStatus, ConditionType};
pub use error::{Error, Result};
pub use ids::{ProjectId, ResourceId, UserId};
pub use kinds::Kind;
pub use operation::{Operation, OperationStatus, OperationStep, StepOutcome};
pub use provider::{Outcome, Provider, Step, UserError, ValidationFailure, WaitReason};
pub use resource::{Phase, Resource};

/// Re-exported so every provider crate resolves `ToSchema` against the same
/// `utoipa` the workspace pins (it appears in the `Provider::Spec` and
/// `Provider::Status` bounds).
pub use utoipa;
