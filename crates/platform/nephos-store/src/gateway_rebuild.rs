//! Asks for a gateway to be rebuilt on the newest template (UPD-07).

use sqlx::PgConnection;
use uuid::Uuid;

use crate::Result;

/// Counts one more rebuild request in the gateway's `spec.rebuild`, as the
/// resource write route does for a spec change: the generation goes up, the
/// phase becomes `updating` and an `update` operation is recorded, all in the
/// caller's transaction. The caller then queues the reconcile
/// (`nephos_engine::reconcile::request_reconcile` with the returned operation).
///
/// Returns the new `rebuild` value and the operation, or `None` when the
/// gateway does not exist or is being deleted. The row is locked first, so
/// concurrent requests take turns and each gets its own value.
pub async fn request_rebuild(
    conn: &mut PgConnection,
    gateway_id: Uuid,
    actor: Option<Uuid>,
) -> Result<Option<(u64, Uuid)>> {
    let live: Option<bool> = sqlx::query_scalar(
        "SELECT deleting_at IS NULL FROM resources WHERE id = $1 AND kind = 'gateway' FOR UPDATE",
    )
    .bind(gateway_id)
    .fetch_optional(&mut *conn)
    .await?;
    if live != Some(true) {
        return Ok(None);
    }
    let (rebuild, generation): (i64, i64) = sqlx::query_as(
        "UPDATE resources SET
             spec = jsonb_set(spec, '{rebuild}',
                    to_jsonb(coalesce((spec->>'rebuild')::bigint, 0) + 1)),
             generation = generation + 1,
             phase = CASE WHEN phase = 'pending' THEN phase ELSE 'updating' END,
             updated_at = now()
         WHERE id = $1
         RETURNING (spec->>'rebuild')::bigint, generation",
    )
    .bind(gateway_id)
    .fetch_one(&mut *conn)
    .await?;
    let operation: Uuid = sqlx::query_scalar(
        "INSERT INTO operations (project_id, resource_id, resource_kind, resource_name, action,
                                 actor_id, target_generation)
         SELECT project_id, id, kind, name, 'update', $2, $3 FROM resources WHERE id = $1
         RETURNING id",
    )
    .bind(gateway_id)
    .bind(actor)
    .bind(generation)
    .fetch_one(&mut *conn)
    .await?;
    Ok(Some((
        u64::try_from(rebuild).unwrap_or_default(),
        operation,
    )))
}

#[cfg(test)]
#[path = "gateway_rebuild_tests.rs"]
mod tests;
