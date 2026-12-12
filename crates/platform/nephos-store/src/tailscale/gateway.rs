//! Encrypted, short-lived enrollment handoff scoped to a Tailscale resource.

use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::Result;
use crate::secrets::{Plaintext, SecretId, SecretStore};

/// Gateways receive the key only while its enrollment is pending.
pub fn key_purpose(node: Uuid) -> String {
    format!("ts_gateway_key:{node}")
}

/// Load the pending key within the gateway configuration snapshot.
pub async fn gateway_key(
    tx: &mut Transaction<'_, Postgres>,
    secrets: &SecretStore,
    node: Uuid,
) -> Result<Option<Plaintext>> {
    let id: Option<Uuid> = sqlx::query_scalar(
        "select id from secrets where purpose = $1
         and created_at > now() - interval '1 hour'",
    )
    .bind(key_purpose(node))
    .fetch_optional(&mut **tx)
    .await?;
    match id {
        Some(id) => Ok(Some(secrets.get_in_tx(tx, SecretId::from_uuid(id)).await?)),
        None => Ok(None),
    }
}
