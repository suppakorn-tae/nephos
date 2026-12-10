//! Stores Cloudflare connections, encrypted tokens, and project zone limits.

use sqlx::{PgPool, Postgres, Transaction};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::secrets::{self, SecretId, SecretStore};
use crate::{Error, Result};

/// Encryption purpose for Cloudflare API tokens.
pub const TOKEN_PURPOSE: &str = "cf_token";

/// Cloudflare connection metadata safe to return to callers.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct Connection {
    pub id: Uuid,
    pub name: String,
    pub account_id: String,
    pub created_at: OffsetDateTime,
}

/// A Cloudflare zone and its owning connection.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct ZoneRow {
    pub id: Uuid,
    pub connection_id: Uuid,
    pub cf_zone_id: String,
    pub name: String,
    pub is_default: bool,
}

/// Encrypts the token and creates a connection, removing the secret if the insert fails.
pub async fn create_connection(
    pool: &PgPool,
    secrets: &SecretStore,
    name: &str,
    account_id: &str,
    token: &str,
) -> Result<Connection> {
    let secret = secrets
        .put(pool, TOKEN_PURPOSE, token.as_bytes())
        .await
        .map_err(secret_write_error)?;
    let connection = sqlx::query_as(
        "insert into cloudflare_connections (name, account_id, api_token_id)
         values ($1, $2, $3) returning id, name, account_id, created_at",
    )
    .bind(name)
    .bind(account_id)
    .bind(secret.as_uuid())
    .fetch_one(pool)
    .await;
    if connection.is_err() {
        secrets
            .delete(pool, secret)
            .await
            .map_err(secret_write_error)?;
    }
    let name_key = "cloudflare_connections_name_key";
    connection.map_err(|error| conflict(error, name_key, "connection name is taken"))
}

fn secret_write_error(error: secrets::Error) -> Error {
    match error {
        secrets::Error::Sql(error) => Error::Sql(error),
        error => Error::Sql(sqlx::Error::Encode(Box::new(error))),
    }
}

fn conflict(error: sqlx::Error, constraint: &str, message: &str) -> Error {
    let violated = error.as_database_error().and_then(|err| err.constraint());
    if violated == Some(constraint) {
        Error::Conflict(message.into())
    } else {
        Error::Sql(error)
    }
}

/// Lists connections in name order, without credentials.
pub async fn list_connections(pool: &PgPool) -> Result<Vec<Connection>> {
    Ok(sqlx::query_as(
        "select id, name, account_id, created_at from cloudflare_connections order by name",
    )
    .fetch_all(pool)
    .await?)
}

/// Reads the decrypted token for internal use.
pub async fn connection_token(
    pool: &PgPool,
    secrets: &SecretStore,
    id: Uuid,
) -> Result<Option<String>> {
    let Some(secret_id) =
        sqlx::query_scalar("select api_token_id from cloudflare_connections where id = $1")
            .bind(id)
            .fetch_optional(pool)
            .await?
    else {
        return Ok(None);
    };
    match secrets.get(pool, SecretId::from_uuid(secret_id)).await {
        Ok(token) => std::str::from_utf8(token.expose())
            .map(|token| Some(token.to_owned()))
            .map_err(|error| Error::Sql(sqlx::Error::Decode(Box::new(error)))),
        // A concurrent delete can remove the connection and secret between the reads.
        Err(secrets::Error::NotFound(_)) => Ok(None),
        Err(secrets::Error::Sql(error)) => Err(error.into()),
        Err(error) => Err(Error::Sql(sqlx::Error::Decode(Box::new(error)))),
    }
}

async fn begin_zone_write(pool: &PgPool) -> Result<Transaction<'static, Postgres>> {
    let mut tx = pool.begin().await?;
    // Serialize zone and project limit changes, including when no default exists yet.
    sqlx::query("lock table cloudflare_zones in share row exclusive mode")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// Deletes a connection, its zones and project limits, and its token in one transaction.
pub async fn delete_connection(pool: &PgPool, _secrets: &SecretStore, id: Uuid) -> Result<bool> {
    let mut tx = begin_zone_write(pool).await?;
    // Project limits cascade. The route foreign key also catches concurrent publication.
    sqlx::query("delete from cloudflare_zones where connection_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(|error| {
            conflict(
                error,
                "public_routes_zone_id_fkey",
                "connection has published routes",
            )
        })?;
    let Some(secret_id) = sqlx::query_scalar::<_, Uuid>(
        "delete from cloudflare_connections where id = $1 returning api_token_id",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(false);
    };
    sqlx::query("delete from secrets where id = $1")
        .bind(secret_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

/// Upserts the token's zones and prunes missing zones that have no published routes.
pub async fn sync_zones(
    pool: &PgPool,
    connection_id: Uuid,
    zones: &[(String, String)],
) -> Result<()> {
    let mut tx = begin_zone_write(pool).await?;
    let ids: Vec<_> = zones.iter().map(|(id, _)| id.as_str()).collect();
    // Wait for in-flight route inserts and block new references while checking for routes.
    sqlx::query(
        "select id from cloudflare_zones
         where connection_id = $1 and not (cf_zone_id = any($2)) for update",
    )
    .bind(connection_id)
    .bind(&ids)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "delete from cloudflare_zones z where connection_id = $1 and not (cf_zone_id = any($2))
         and not exists (select 1 from public_routes where zone_id = z.id)",
    )
    .bind(connection_id)
    .bind(&ids)
    .execute(&mut *tx)
    .await?;
    for (cf_zone_id, name) in zones {
        sqlx::query(
            "insert into cloudflare_zones (connection_id, cf_zone_id, name) values ($1, $2, $3)
             on conflict (cf_zone_id) do update set connection_id = excluded.connection_id,
                                                    name = excluded.name",
        )
        .bind(connection_id)
        .bind(cf_zone_id)
        .bind(name)
        .execute(&mut *tx)
        .await?;
    }
    Ok(tx.commit().await?)
}

/// Lists all zones in name order.
pub async fn list_zones(pool: &PgPool) -> Result<Vec<ZoneRow>> {
    Ok(sqlx::query_as(
        "select id, connection_id, cf_zone_id, name, is_default from cloudflare_zones order by name",
    )
    .fetch_all(pool)
    .await?)
}

/// Sets the global default. An unknown zone leaves the existing default in place.
pub async fn set_default_zone(pool: &PgPool, zone_id: Uuid) -> Result<bool> {
    let mut tx = begin_zone_write(pool).await?;
    sqlx::query(
        "update cloudflare_zones set is_default = false where is_default and id <> $1
         and exists (select 1 from cloudflare_zones where id = $1)",
    )
    .bind(zone_id)
    .execute(&mut *tx)
    .await?;
    let result = sqlx::query("update cloudflare_zones set is_default = true where id = $1")
        .bind(zone_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(result.rows_affected() != 0)
}

/// Replaces the project's explicit zone limits. An empty list uses the default zone.
pub async fn set_project_zones(pool: &PgPool, project_id: Uuid, zone_ids: &[Uuid]) -> Result<()> {
    let mut tx = begin_zone_write(pool).await?;
    sqlx::query("delete from project_cloudflare_zones where project_id = $1")
        .bind(project_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "insert into project_cloudflare_zones (project_id, zone_id)
         select $1, zone_id from unnest($2::uuid[]) as zone_id on conflict do nothing",
    )
    .bind(project_id)
    .bind(zone_ids)
    .execute(&mut *tx)
    .await?;
    Ok(tx.commit().await?)
}

/// Lists the project's explicitly allowed zones or the global default when there are no limits.
pub async fn project_zones(pool: &PgPool, project_id: Uuid) -> Result<Vec<ZoneRow>> {
    Ok(sqlx::query_as(
        "with limits as (select zone_id from project_cloudflare_zones where project_id = $1)
         select id, connection_id, cf_zone_id, name, is_default from cloudflare_zones
         where id in (select zone_id from limits) or (is_default and not exists (select 1 from limits))
         order by name",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Database, TestDatabase, tests::fresh_database};

    const TOKEN: &str = "fake-cloudflare-token";

    async fn fixture() -> Option<(TestDatabase, Database, SecretStore, Connection)> {
        let (test, db) = fresh_database().await?;
        let secrets = SecretStore::from_json(br#"{"version":1,"active_key_id":"test","keys":{"test":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}}"#).unwrap();
        let connection = create_connection(db.pool(), &secrets, "test", "account", TOKEN)
            .await
            .unwrap();
        Some((test, db, secrets, connection))
    }

    async fn add_zones(pool: &PgPool, id: Uuid) -> Vec<ZoneRow> {
        let zones = ["a", "b"].map(|id| (id.into(), format!("{id}.example.com")));
        sync_zones(pool, id, &zones).await.unwrap();
        list_zones(pool).await.unwrap()
    }

    async fn project(pool: &PgPool) -> Uuid {
        sqlx::query_scalar("insert into projects (name) values ('test') returning id")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn create_stores_token_encrypted() {
        let Some((_test, db, secrets, saved)) = fixture().await else {
            return;
        };
        let pool = db.pool();
        let duplicate =
            create_connection(pool, &secrets, &saved.name, "other", "other token").await;
        assert!(matches!(duplicate, Err(Error::Conflict(_))));
        let rows: Vec<Vec<u8>> = sqlx::query_scalar("select ciphertext from secrets")
            .fetch_all(pool)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_ne!(rows[0], TOKEN.as_bytes());
        let token = connection_token(pool, &secrets, saved.id).await.unwrap();
        assert_eq!(token.as_deref(), Some(TOKEN));
    }

    #[tokio::test]
    async fn list_never_has_the_token() {
        let Some((_test, db, _, saved)) = fixture().await else {
            return;
        };
        let listed = list_connections(db.pool()).await.unwrap();
        assert_eq!(listed, vec![saved]);
        assert!(!format!("{listed:?}").contains(TOKEN));
    }

    #[tokio::test]
    async fn delete_refuses_with_routes() {
        let Some((_test, db, secrets, saved)) = fixture().await else {
            return;
        };
        let pool = db.pool();
        let zones = add_zones(pool, saved.id).await;
        sqlx::query(
            "with app as (insert into resources (project_id, kind, name) values ($1, 'vm', 'app') returning id),
             route as (insert into resources (project_id, kind, name) values ($1, 'route', 'app') returning id),
             endpoint as (insert into endpoints (resource_id, name, port) select id, 'http', 80 from app returning id)
             insert into public_routes (id, endpoint_id, zone_id, hostname)
             select route.id, endpoint.id, $2, 'app.a.example.com' from route, endpoint",
        )
        .bind(project(pool).await).bind(zones[0].id).execute(pool).await.unwrap();
        let result = delete_connection(pool, &secrets, saved.id).await;
        assert!(
            matches!(result, Err(Error::Conflict(message)) if message == "connection has published routes")
        );
        assert_eq!(list_zones(pool).await.unwrap(), zones);
        sync_zones(pool, saved.id, &[]).await.unwrap();
        assert_eq!(list_zones(pool).await.unwrap(), zones[..1]);
    }

    #[tokio::test]
    async fn delete_removes_secret() {
        let Some((_test, db, secrets, saved)) = fixture().await else {
            return;
        };
        let pool = db.pool();
        add_zones(pool, saved.id).await;
        assert!(delete_connection(pool, &secrets, saved.id).await.unwrap());
        assert!(!delete_connection(pool, &secrets, saved.id).await.unwrap());
        assert!(list_zones(pool).await.unwrap().is_empty());
        let count: i64 = sqlx::query_scalar("select count(*) from secrets")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn sync_zones_upserts_and_prunes() {
        let Some((_test, db, _, saved)) = fixture().await else {
            return;
        };
        let pool = db.pool();
        let mut expected = add_zones(pool, saved.id).await.remove(0);
        set_default_zone(pool, expected.id).await.unwrap();
        let zones = [("a".into(), "renamed.example.com".into())];
        sync_zones(pool, saved.id, &zones).await.unwrap();
        sync_zones(pool, saved.id, &zones).await.unwrap();
        expected.name = zones[0].1.clone();
        expected.is_default = true;
        assert_eq!(list_zones(pool).await.unwrap(), vec![expected]);
    }

    #[tokio::test]
    async fn one_default_zone() {
        let Some((_test, db, _, saved)) = fixture().await else {
            return;
        };
        let pool = db.pool();
        let zones = add_zones(pool, saved.id).await;
        let (first, second) = tokio::join!(
            set_default_zone(pool, zones[0].id),
            set_default_zone(pool, zones[1].id)
        );
        assert!(first.unwrap() && second.unwrap());
        let current = list_zones(pool).await.unwrap();
        assert_ne!(current[0].is_default, current[1].is_default);
        assert!(!set_default_zone(pool, Uuid::now_v7()).await.unwrap());
        assert_eq!(list_zones(pool).await.unwrap(), current);
    }

    #[tokio::test]
    async fn empty_project_limit_means_default_zone() {
        let Some((_test, db, _, saved)) = fixture().await else {
            return;
        };
        let pool = db.pool();
        let id = project(pool).await;
        let mut zones = add_zones(pool, saved.id).await;
        set_default_zone(pool, zones[0].id).await.unwrap();
        zones[0].is_default = true;
        set_project_zones(pool, id, &[zones[1].id]).await.unwrap();
        assert_eq!(project_zones(pool, id).await.unwrap(), zones[1..]);
        set_project_zones(pool, id, &[]).await.unwrap();
        assert_eq!(project_zones(pool, id).await.unwrap(), zones[..1]);
    }
}
