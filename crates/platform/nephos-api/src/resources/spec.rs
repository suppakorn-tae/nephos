//! The per-kind hook behind the generic resource routes: validate a spec and write it to the kind's subtype table.
//!
//! The generic routes own the `resources` row, the generation bump, the
//! operation and the reconcile job. What differs per kind is only the typed
//! subtype row (DB-01), so a provider crate registers one [`KindSpecStore`]
//! and gets every route without new route code (ARC-06).

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Map, Value};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::auth::ProjectMember;

/// Why a spec could not be saved.
#[derive(Debug, thiserror::Error)]
pub enum SpecError {
    /// The spec breaks a rule; `reason` and `hint` are shown to the user (UX-03).
    #[error("{reason}")]
    Invalid {
        /// What is wrong, in user words.
        reason: String,
        /// What to do next.
        hint: Option<String>,
    },
    /// The caller's role may not set something in the spec.
    #[error("the caller may not set this field")]
    Forbidden,
    /// The spec clashes with the current state (HTTP 409).
    #[error("{0}")]
    Conflict(&'static str),
    /// The database failed.
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
}

/// A [`SpecError`] for a spec the kind refuses, with a hint (UX-03).
pub(crate) fn invalid(reason: impl Into<String>, hint: &str) -> SpecError {
    SpecError::Invalid {
        reason: reason.into(),
        hint: Some(hint.to_owned()),
    }
}

/// The spec body as a JSON object; a non-object is refused.
pub(crate) fn object(value: &Value) -> Result<&Map<String, Value>, SpecError> {
    value.as_object().ok_or_else(|| {
        invalid(
            "the spec must be a JSON object",
            "send a JSON object, e.g. {\"vcpu\": 2}",
        )
    })
}

/// `old` with the keys of `patch` replaced.
pub(crate) fn merged(old: &Map<String, Value>, patch: &Map<String, Value>) -> Map<String, Value> {
    let mut out = old.clone();
    for (k, v) in patch {
        out.insert(k.clone(), v.clone());
    }
    out
}

/// Validates and stores the spec of one resource kind.
#[async_trait]
pub trait KindSpecStore: Send + Sync {
    /// The kind this store serves, e.g. `"vm"` (a `resource_kinds.kind` value).
    fn kind(&self) -> &str;

    /// Shape checks, quota and capacity. Reads the world, never writes. It
    /// runs before the transaction, so two concurrent writes can both pass a
    /// quota check: re-check limits in [`Self::insert`] where they must hold.
    /// `old` is the current spec on an update.
    async fn validate(
        &self,
        pool: &PgPool,
        project_id: Uuid,
        new: &Value,
        old: Option<&Value>,
    ) -> Result<(), SpecError>;

    /// Whether the caller's role may set everything in a create spec. Runs
    /// before [`Self::validate`], so a refusal reveals nothing about the world.
    /// The default allows everything.
    fn authorize(&self, _member: &ProjectMember, _spec: &Value) -> Result<(), SpecError> {
        Ok(())
    }

    /// Turns the client's create spec into the one [`Self::insert`] stores:
    /// checks what the caller's role may set, resolves references that belong
    /// to the caller (their saved keys, ...) and hashes secrets so no secret
    /// reaches the database or a log. Runs after [`Self::validate`]; the
    /// default keeps the spec as it is.
    async fn prepare(
        &self,
        _pool: &PgPool,
        _member: &ProjectMember,
        spec: Value,
    ) -> Result<Value, SpecError> {
        Ok(spec)
    }

    /// Inserts the subtype row for the new resource, inside the API's transaction.
    async fn insert(
        &self,
        conn: &mut PgConnection,
        resource_id: Uuid,
        spec: &Value,
    ) -> Result<(), SpecError>;

    /// Replaces the spec columns of the subtype row, inside the API's transaction.
    async fn update(
        &self,
        conn: &mut PgConnection,
        resource_id: Uuid,
        spec: &Value,
    ) -> Result<(), SpecError>;

    /// The stored spec of a resource, `None` when it has no subtype row.
    async fn read(&self, pool: &PgPool, resource_id: Uuid) -> Result<Option<Value>, SpecError>;
}

/// The registered [`KindSpecStore`]s by kind.
#[derive(Clone, Default)]
pub struct KindSpecs {
    stores: HashMap<String, Arc<dyn KindSpecStore>>,
}

impl KindSpecs {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `store` for its kind, replacing an earlier one.
    #[must_use]
    pub fn with(mut self, store: Arc<dyn KindSpecStore>) -> Self {
        self.stores.insert(store.kind().to_owned(), store);
        self
    }

    /// The store for `kind`, if one is registered.
    pub fn get(&self, kind: &str) -> Option<&Arc<dyn KindSpecStore>> {
        self.stores.get(kind)
    }
}
