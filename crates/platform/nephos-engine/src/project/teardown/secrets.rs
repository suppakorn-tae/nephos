//! Secrets of a deleting project's Tailscale connection, which the row cascade would leave behind.

use sqlx::PgConnection;
use uuid::Uuid;

use super::Result;

/// The OAuth secrets of the project's own Tailscale connections, read before
/// the project row goes (its foreign key cascades the connection away).
pub(super) async fn of_connections(conn: &mut PgConnection, project_id: Uuid) -> Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "select oauth_secret_id from tailscale_connections where project_id = $1 order by 1",
    )
    .bind(project_id)
    .fetch_all(conn)
    .await?)
}

/// Deletes `secrets` once no connection uses them any more (the project row
/// delete removed its connections). Says `false` when a foreign key still
/// points at one of them: the caller rolls everything back and the project
/// stays (fail closed), as the error aborted the transaction.
pub(super) async fn delete(conn: &mut PgConnection, secrets: &[Uuid]) -> Result<bool> {
    if secrets.is_empty() {
        return Ok(true);
    }
    match sqlx::query(
        "delete from secrets s where s.id = any($1)
         and not exists (select 1 from tailscale_connections c where c.oauth_secret_id = s.id)",
    )
    .bind(secrets)
    .execute(conn)
    .await
    {
        Ok(_) => Ok(true),
        Err(sqlx::Error::Database(error))
            if matches!(error.code().as_deref(), Some("23001" | "23503")) =>
        {
            tracing::warn!(
                table = error.table().unwrap_or("unknown"),
                constraint = error.constraint().unwrap_or("unknown"),
                "project delete is blocked: a secret of its Tailscale connection is still used"
            );
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}
