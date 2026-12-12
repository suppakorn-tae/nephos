//! Stores Tailscale connections and keeps OAuth secrets encrypted at rest.

use crate::secrets::{self, SecretId, SecretStore};
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;
pub mod gateway;

/// Encryption purpose for Tailscale OAuth client secrets.
pub const SECRET_PURPOSE: &str = "ts_oauth";

/// Tailscale connection metadata, safe to return without credentials.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct Connection {
    pub id: Uuid,
    pub name: String,
    pub tailnet: String,
    pub oauth_client_id: String,
    pub device_tag: String,
    pub project_id: Option<Uuid>,
    pub created_at: OffsetDateTime,
}

/// Why a Tailscale connection operation failed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Conflict(&'static str),
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
    #[error("secrets: {0}")]
    Secrets(#[from] secrets::Error),
    #[error("the stored Tailscale OAuth secret is not UTF-8")]
    InvalidSecret(#[from] std::str::Utf8Error),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Creates a connection with an encrypted secret, cleaning up if the insert fails.
///
/// The schema enforces unique names, one connection per project, and one global connection.
#[expect(
    clippy::too_many_arguments,
    reason = "the store contract takes connection fields separately"
)]
pub async fn create_connection(
    pool: &PgPool,
    secrets: &SecretStore,
    name: &str,
    tailnet: &str,
    client_id: &str,
    client_secret: &str,
    device_tag: Option<&str>,
    project_id: Option<Uuid>,
) -> Result<Connection> {
    let secret = secrets
        .put(pool, SECRET_PURPOSE, client_secret.as_bytes())
        .await?;
    // The partial unique index arbitrates global inserts in the insert's transaction.
    let connection = sqlx::query_as::<_, Connection>(
        "insert into tailscale_connections
         (name, tailnet, oauth_client_id, oauth_secret_id, device_tag, project_id)
         values ($1, $2, $3, $4, coalesce($5, 'tag:nephos'), $6)
         on conflict ((true)) where project_id is null do nothing
         returning id, name, tailnet, oauth_client_id, device_tag, project_id, created_at",
    )
    .bind(name)
    .bind(tailnet)
    .bind(client_id)
    .bind(secret.as_uuid())
    .bind(device_tag)
    .bind(project_id)
    .fetch_optional(pool)
    .await
    .map_err(|error| {
        match error
            .as_database_error()
            .and_then(|error| error.constraint())
        {
            Some("tailscale_connections_name_key") => Error::Conflict("connection name is taken"),
            Some("tailscale_connections_project_id_key") => {
                Error::Conflict("the project already has a Tailscale connection")
            }
            _ => Error::Sql(error),
        }
    })
    .and_then(|row| {
        row.ok_or(Error::Conflict(
            "a global Tailscale connection already exists",
        ))
    });
    if connection.is_err() {
        secrets.delete(pool, secret).await?;
    }
    connection
}

/// Lists connection metadata in name order.
pub async fn list_connections(pool: &PgPool) -> Result<Vec<Connection>> {
    Ok(sqlx::query_as(
        "select id, name, tailnet, oauth_client_id, device_tag, project_id, created_at
         from tailscale_connections order by name",
    )
    .fetch_all(pool)
    .await?)
}

/// Reads a connection's OAuth secret for internal use.
pub async fn connection_secret(
    pool: &PgPool,
    secrets: &SecretStore,
    id: Uuid,
) -> Result<Option<String>> {
    let secret_id =
        sqlx::query_scalar("select oauth_secret_id from tailscale_connections where id = $1")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    let Some(secret_id) = secret_id else {
        return Ok(None);
    };
    match secrets.get(pool, SecretId::from_uuid(secret_id)).await {
        Ok(plaintext) => Ok(Some(std::str::from_utf8(plaintext.expose())?.to_owned())),
        // The foreign key ensures a missing secret was deleted with its connection.
        Err(secrets::Error::NotFound(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Returns the project's own connection or falls back to the global connection.
pub async fn connection_for_project(pool: &PgPool, project_id: Uuid) -> Result<Option<Connection>> {
    Ok(sqlx::query_as(
        "select id, name, tailnet, oauth_client_id, device_tag, project_id, created_at
         from tailscale_connections where project_id = $1 or project_id is null
         order by project_id is null limit 1",
    )
    .bind(project_id)
    .fetch_optional(pool)
    .await?)
}

/// Deletes a connection and its secret. The foreign key keeps connections in use by nodes.
pub async fn delete_connection(pool: &PgPool, _secrets: &SecretStore, id: Uuid) -> Result<bool> {
    let mut tx = pool.begin().await?;
    let secret_id = sqlx::query_scalar::<_, Uuid>(
        "delete from tailscale_connections where id = $1 returning oauth_secret_id",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|error| {
        match error
            .as_database_error()
            .and_then(|error| error.constraint())
        {
            Some("tailscale_nodes_connection_id_fkey") => {
                Error::Conflict("connection has Tailscale nodes")
            }
            _ => Error::Sql(error),
        }
    })?;
    let Some(secret_id) = secret_id else {
        return Ok(false);
    };
    // Delete the secret in the owner's transaction.
    sqlx::query("delete from secrets where id = $1")
        .bind(secret_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::fresh_database;

    const EXAMPLE_SECRET: &str = "a-fake-test-secret";

    fn secret_store() -> SecretStore {
        SecretStore::from_json(br#"{"version":1,"active_key_id":"test","keys":{"test":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}}"#)
            .unwrap()
    }

    async fn add(pool: &PgPool, name: &str, project: Option<Uuid>) -> Result<Connection> {
        create_connection(
            pool,
            &secret_store(),
            name,
            "example.com",
            "test-client",
            EXAMPLE_SECRET,
            project.map(|_| "tag:custom"),
            project,
        )
        .await
    }

    async fn project(pool: &PgPool) -> Uuid {
        sqlx::query_scalar("insert into projects (name) values ('test') returning id")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn secret_count(pool: &PgPool) -> i64 {
        sqlx::query_scalar("select count(*) from secrets")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn secret_is_encrypted() {
        let Some((_test, db)) = fresh_database().await else {
            return;
        };
        let pool = db.pool();
        let id = add(pool, "global", None).await.unwrap().id;
        let (purpose, ciphertext): (String, Vec<u8>) =
            sqlx::query_as("select purpose, ciphertext from secrets")
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(purpose, SECRET_PURPOSE);
        assert_ne!(ciphertext, EXAMPLE_SECRET.as_bytes());
        let secrets = secret_store();
        let plaintext = connection_secret(pool, &secrets, id).await.unwrap();
        assert_eq!(plaintext.as_deref(), Some(EXAMPLE_SECRET));
        assert!(delete_connection(pool, &secrets, id).await.unwrap());
        assert!(!delete_connection(pool, &secrets, id).await.unwrap());
        assert_eq!(connection_secret(pool, &secrets, id).await.unwrap(), None);
        assert_eq!(secret_count(pool).await, 0);
    }

    #[tokio::test]
    async fn list_never_has_the_secret() {
        let Some((_test, db)) = fresh_database().await else {
            return;
        };
        let connection = add(db.pool(), "global", None).await.unwrap();
        let rows = list_connections(db.pool()).await.unwrap();
        assert_eq!(rows, [connection]);
        assert_eq!(rows[0].device_tag, "tag:nephos");
        assert!(!format!("{rows:?}").contains(EXAMPLE_SECRET));
    }

    #[tokio::test]
    async fn project_connection_overrides_global() {
        let Some((_test, db)) = fresh_database().await else {
            return;
        };
        let pool = db.pool();
        let id = project(pool).await;
        add(pool, "global", None).await.unwrap();
        let scoped = add(pool, "scoped", Some(id)).await.unwrap();
        assert_eq!(scoped.device_tag, "tag:custom");
        let selected = connection_for_project(pool, id).await.unwrap();
        assert_eq!(selected, Some(scoped));
        let duplicate = add(pool, "duplicate", Some(id)).await;
        assert!(matches!(duplicate, Err(Error::Conflict(_))));
        assert_eq!(secret_count(pool).await, 2);
    }

    #[tokio::test]
    async fn falls_back_to_global() {
        let Some((_test, db)) = fresh_database().await else {
            return;
        };
        let pool = db.pool();
        let id = project(pool).await;
        assert_eq!(connection_for_project(pool, id).await.unwrap(), None);
        let global = add(pool, "global", None).await.unwrap();
        let selected = connection_for_project(pool, id).await.unwrap();
        assert_eq!(selected, Some(global));
    }

    #[tokio::test]
    async fn second_global_is_refused() {
        let Some((_test, db)) = fresh_database().await else {
            return;
        };
        let pool = db.pool();
        let (first, second) =
            tokio::join!(add(pool, "global-a", None), add(pool, "global-b", None));
        assert_ne!(first.is_ok(), second.is_ok());
        let conflict = "a global Tailscale connection already exists";
        assert!(matches!(first.and(second), Err(Error::Conflict(message)) if message == conflict));
        assert_eq!(secret_count(pool).await, 1);
    }

    #[tokio::test]
    async fn delete_refuses_with_nodes() {
        let Some((_test, db)) = fresh_database().await else {
            return;
        };
        let pool = db.pool();
        let connection = add(pool, "global", None).await.unwrap();
        sqlx::query(
            "with project as (insert into projects (name) values ('test') returning id),
             resource as (
                 insert into resources (project_id, kind, name)
                 select id, 'vpc', 'test-vpc' from project returning id
             ), vpc as (
                 insert into vpcs (id, vrf_vni, sdn_zone)
                 select id, 6000, 'testvpc' from resource returning id), node as (
                 insert into resources (project_id, kind, name)
                 select id, 'tsnode', 'test-node' from project returning id)
             insert into tailscale_nodes (id, connection_id, node_type, vpc_id)
             select node.id, $1, 'network', vpc.id from node, vpc",
        )
        .bind(connection.id)
        .execute(pool)
        .await
        .unwrap();
        let result = delete_connection(pool, &secret_store(), connection.id).await;
        let conflict = "connection has Tailscale nodes";
        assert!(matches!(result, Err(Error::Conflict(message)) if message == conflict));
        assert_eq!(list_connections(pool).await.unwrap(), [connection]);
        assert_eq!(secret_count(pool).await, 1);
    }
}
