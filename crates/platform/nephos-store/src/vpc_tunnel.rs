//! Transactional storage for VPC Cloudflare tunnels and their encrypted tokens.

use sqlx::PgPool;
use uuid::Uuid;

use crate::secrets::{self, Plaintext, SecretId, SecretStore};
use crate::{Error, Result};

/// Encryption purpose for a tunnel token.
pub const TOKEN_PURPOSE: &str = "cf_tunnel_token";

/// A tunnel and its redacted, zeroizing token for internal use.
#[derive(Debug)]
pub struct VpcTunnel {
    pub connection_id: Uuid,
    pub tunnel_id: String,
    pub token: Plaintext,
}

/// Stable Cloudflare tunnel name, also used to adopt a tunnel after a retry.
pub fn tunnel_name(vpc_id: Uuid) -> String {
    format!("nephos-{vpc_id}")
}

/// Picks the default zone's connection only when the zone is allowed for the project.
/// The schema has no separate project default; explicit limits exclude other zones.
pub async fn tunnel_connection_for_project(
    pool: &PgPool,
    project_id: Uuid,
) -> Result<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "select z.connection_id from cloudflare_zones z
         where z.is_default and exists (select 1 from projects where id = $1)
           and (not exists (select 1 from project_cloudflare_zones where project_id = $1)
                or exists (select 1 from project_cloudflare_zones where project_id = $1 and zone_id = z.id))",
    )
    .bind(project_id)
    .fetch_optional(pool)
    .await?)
}

fn secret_error(error: secrets::Error) -> Error {
    match error {
        secrets::Error::Sql(error) => Error::Sql(error),
        error => Error::Sql(sqlx::Error::Encode(Box::new(error))),
    }
}

/// Stores a tunnel and its encrypted token atomically. An existing different tunnel
/// must be cleared explicitly so its remote identity cannot be silently lost.
pub async fn set_vpc_tunnel(
    pool: &PgPool,
    secrets: &SecretStore,
    vpc_id: Uuid,
    connection_id: Uuid,
    tunnel_id: &str,
    token: &[u8],
) -> Result<()> {
    let mut tx = pool.begin().await?;
    let (old_connection, old_tunnel, old_secret): (Option<Uuid>, Option<String>, Option<Uuid>) =
        sqlx::query_as("select cf_connection_id, cf_tunnel_id, cf_tunnel_token_id from vpcs where id = $1 for update")
            .bind(vpc_id).fetch_one(&mut *tx).await?;
    if old_connection.is_some_and(|id| id != connection_id)
        || old_tunnel.as_deref().is_some_and(|id| id != tunnel_id)
        || (old_connection.is_some() != old_tunnel.is_some())
        || (old_tunnel.is_some() != old_secret.is_some())
    {
        return Err(Error::Conflict(
            "VPC tunnel state conflicts or is incomplete".into(),
        ));
    }
    let secret = secrets
        .put_in_tx(&mut tx, TOKEN_PURPOSE, token)
        .await
        .map_err(secret_error)?;
    sqlx::query("update vpcs set cf_connection_id = $2, cf_tunnel_id = $3, cf_tunnel_token_id = $4 where id = $1")
        .bind(vpc_id).bind(connection_id).bind(tunnel_id).bind(secret.as_uuid())
        .execute(&mut *tx).await?;
    if let Some(id) = old_secret {
        sqlx::query("delete from secrets where id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Reads a tunnel and decrypts its token; missing VPCs and incomplete state fail closed.
pub async fn vpc_tunnel(
    pool: &PgPool,
    secrets: &SecretStore,
    vpc_id: Uuid,
) -> Result<Option<VpcTunnel>> {
    let mut tx = pool.begin().await?;
    let (connection, tunnel, secret): (Option<Uuid>, Option<String>, Option<Uuid>) =
        sqlx::query_as("select cf_connection_id, cf_tunnel_id, cf_tunnel_token_id from vpcs where id = $1 for share")
            .bind(vpc_id).fetch_one(&mut *tx).await?;
    let result = match (connection, tunnel, secret) {
        (None, None, None) => None,
        (Some(connection_id), Some(tunnel_id), Some(secret_id)) => Some(VpcTunnel {
            connection_id,
            tunnel_id,
            token: secrets
                .get_in_tx(&mut tx, SecretId::from_uuid(secret_id))
                .await
                .map_err(secret_error)?,
        }),
        _ => return Err(Error::Conflict("VPC tunnel state is incomplete".into())),
    };
    tx.commit().await?;
    Ok(result)
}

/// Clears tunnel metadata and deletes its encrypted token atomically; safe to repeat.
pub async fn clear_vpc_tunnel(pool: &PgPool, vpc_id: Uuid) -> Result<()> {
    let mut tx = pool.begin().await?;
    let secret: Option<Uuid> =
        sqlx::query_scalar("select cf_tunnel_token_id from vpcs where id = $1 for update")
            .bind(vpc_id)
            .fetch_one(&mut *tx)
            .await?;
    sqlx::query("update vpcs set cf_connection_id = null, cf_tunnel_id = null, cf_tunnel_token_id = null where id = $1")
        .bind(vpc_id).execute(&mut *tx).await?;
    if let Some(id) = secret {
        sqlx::query("delete from secrets where id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
#[path = "vpc_tunnel_tests.rs"]
mod tests;
