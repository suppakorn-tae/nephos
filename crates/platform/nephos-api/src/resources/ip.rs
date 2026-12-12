//! The spec store for project-owned pseudo-public IP addresses.

use async_trait::async_trait;
use nephos_ipam::{Error as IpamError, allocate_pool_address_in};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::spec::{KindSpecStore, SpecError, invalid};

/// Allocates a project address and manages its optional Virtual Machine attachment.
pub struct IpSpecStore;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    pool_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Attachment {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    vm_id: Option<Uuid>,
}

fn parse<T: DeserializeOwned>(spec: &Value, hint: &str) -> Result<T, SpecError> {
    T::deserialize(spec).map_err(|error| invalid(error.to_string(), hint))
}

const CREATE_HINT: &str = "provide the UUID of an enabled pool as pool_id";
const ATTACH_HINT: &str = "set vm_id to a Virtual Machine UUID in this project or null to detach";

async fn enforce_quota(conn: &mut PgConnection, project_id: Uuid) -> Result<(), SpecError> {
    // The generic create path holds a shared project lock, which serializes
    // quota configuration changes. The quota row lock serializes allocations.
    let limit = sqlx::query_scalar::<_, Option<i32>>(
        "select max_pseudo_public_ips from project_quotas where project_id = $1 for update",
    )
    .bind(project_id)
    .fetch_optional(&mut *conn)
    .await?
    .flatten();
    if let Some(limit) = limit {
        let held: i64 = sqlx::query_scalar(
            "select count(*) from pseudo_public_ips i join resources r on r.id = i.id
             where r.project_id = $1",
        )
        .bind(project_id)
        .fetch_one(conn)
        .await?;
        if held >= i64::from(limit) {
            return Err(invalid(
                "the project's pseudo-public IP quota would be exceeded",
                "release a pseudo-public IP or raise the quota",
            ));
        }
    }
    Ok(())
}

#[async_trait]
impl KindSpecStore for IpSpecStore {
    fn kind(&self) -> &str {
        "ip"
    }

    async fn validate(
        &self,
        _pool: &PgPool,
        _project_id: Uuid,
        new: &Value,
        old: Option<&Value>,
    ) -> Result<(), SpecError> {
        if old.is_some() {
            parse::<Attachment>(new, ATTACH_HINT)?;
        } else {
            parse::<Create>(new, CREATE_HINT)?;
        }
        Ok(())
    }

    async fn insert(
        &self,
        conn: &mut PgConnection,
        resource_id: Uuid,
        spec: &Value,
    ) -> Result<(), SpecError> {
        let Create { pool_id } = parse(spec, CREATE_HINT)?;
        let (project_id, parent_id): (Uuid, Option<Uuid>) =
            sqlx::query_as("select project_id, parent_id from resources where id = $1")
                .bind(resource_id)
                .fetch_one(&mut *conn)
                .await?;
        if parent_id.is_some() {
            return Err(invalid(
                "a pseudo-public IP belongs directly to its project",
                "omit parent_id and use vm_id in a PATCH to attach the address",
            ));
        }
        enforce_quota(conn, project_id).await?;
        allocate_pool_address_in(conn, pool_id, resource_id)
            .await
            .map_err(|error| match error {
                IpamError::Sql(error) => SpecError::Database(error),
                IpamError::NotFound(_) => invalid("the enabled IP pool was not found", CREATE_HINT),
                IpamError::Exhausted(_) => SpecError::Conflict("the IP pool has no free addresses"),
                IpamError::Contended(_) => {
                    SpecError::Conflict("the IP pool is busy. Retry the allocation")
                }
                _ => invalid(
                    "the IP pool could not allocate an IPv4 address",
                    CREATE_HINT,
                ),
            })?;
        Ok(())
    }

    async fn update(
        &self,
        conn: &mut PgConnection,
        resource_id: Uuid,
        spec: &Value,
    ) -> Result<(), SpecError> {
        let Attachment { vm_id } = parse(spec, ATTACH_HINT)?;
        if let Some(vm_id) = vm_id {
            let target: Option<Uuid> = sqlx::query_scalar(
                "select vm.id from virtual_machines vm
                 join resources target on target.id = vm.id
                 join resources ip on ip.project_id = target.project_id
                 where ip.id = $1 and vm.id = $2 and target.deleting_at is null
                 for share of target",
            )
            .bind(resource_id)
            .bind(vm_id)
            .fetch_optional(&mut *conn)
            .await?;
            if target.is_none() {
                return Err(invalid(
                    "the Virtual Machine is unavailable in this project",
                    ATTACH_HINT,
                ));
            }
        }
        sqlx::query_scalar::<_, Uuid>(
            "update pseudo_public_ips set vm_id = $2 where id = $1 returning id",
        )
        .bind(resource_id)
        .bind(vm_id)
        .fetch_one(conn)
        .await?;
        Ok(())
    }

    async fn read(&self, pool: &PgPool, resource_id: Uuid) -> Result<Option<Value>, SpecError> {
        let row: Option<(Uuid, String, Option<Uuid>)> = sqlx::query_as(
            "select pool_id, host(address), vm_id from pseudo_public_ips where id = $1",
        )
        .bind(resource_id)
        .fetch_optional(pool)
        .await?;
        Ok(row.map(|(pool_id, address, vm_id)| {
            json!({ "pool_id": pool_id, "address": address, "vm_id": vm_id })
        }))
    }
}
