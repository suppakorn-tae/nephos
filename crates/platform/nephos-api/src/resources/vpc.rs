//! The real [`KindSpecStore`] of kind `vpc`: the `vpcs` row (issue #188).
//!
//! A VPC has no user-editable spec fields. The VRF VNI and the short SDN
//! zone are allocated by the API — through `nephos-ipam`, inside the create
//! transaction (option A) — and written to the `vpcs` row, which the
//! provider then realizes as an EVPN zone in Proxmox (NET-01, NET-08). A
//! spec edit is therefore refused; the only change is a rename, which the
//! generic route handles. The create also stores the kind spec
//! (`{"name": ..}`, the shape of a default VPC) in `resources.spec`, in the
//! same transaction, because the reconciler loads that column (#990).

use async_trait::async_trait;
use serde_json::{Map, Value};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::spec::{KindSpecStore, SpecError, invalid, object};

/// Validates and stores the spec of `vpc` resources.
#[derive(Clone)]
pub struct VpcSpecStore {
    pool: PgPool,
}

impl VpcSpecStore {
    /// A store over `pool` (VRF VNIs and SDN zones are allocated through it).
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

/// The spec a VPC accepts: none. Anything else is a typo or a future field.
fn no_fields() -> SpecError {
    invalid(
        "a VPC has no spec fields",
        "send an empty spec {}; the address range comes from the network.vpc_range setting",
    )
}

/// Whether the `vpcs` row exists for `id` (on the given executor).
async fn has_row<'e, E>(executor: E, id: Uuid) -> Result<bool, SpecError>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    Ok(
        sqlx::query_scalar("select exists (select 1 from vpcs where id = $1)")
            .bind(id)
            .fetch_one(executor)
            .await?,
    )
}

fn map_ipam_error(e: nephos_ipam::Error) -> SpecError {
    match e {
        nephos_ipam::Error::VniTaken(vni) => {
            invalid(format!("VNI {vni} is already in use"), "try again")
        }
        nephos_ipam::Error::ZoneTaken(zone) => invalid(
            format!("the SDN zone {zone} is already in use"),
            "try again",
        ),
        nephos_ipam::Error::Exhausted(what) => {
            invalid(format!("no free {what} left"), "ask an admin to free some")
        }
        nephos_ipam::Error::Sql(e) => SpecError::Database(e),
        other => invalid(other.to_string(), "try again"),
    }
}

async fn enforce_quota(conn: &mut PgConnection, resource_id: Uuid) -> Result<(), SpecError> {
    let quota: Option<(Uuid, Option<i32>)> = sqlx::query_as(
        "select project_id, max_vpcs from project_quotas \
         where project_id = (select project_id from resources where id = $1) for update",
    )
    .bind(resource_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((project_id, Some(max_vpcs))) = quota else {
        return Ok(());
    };

    // Count after acquiring the lock so a concurrent create that just committed is visible.
    let live: i64 = sqlx::query_scalar(
        "select count(*) from resources \
         where project_id = $1 and kind = 'vpc' and deleting_at is null and id <> $2",
    )
    .bind(project_id)
    .bind(resource_id)
    .fetch_one(&mut *conn)
    .await?;
    if live >= i64::from(max_vpcs) {
        return Err(invalid(
            "the project's VPC quota would be exceeded",
            "delete a VPC or ask an admin to raise the quota",
        ));
    }
    Ok(())
}

#[async_trait]
impl KindSpecStore for VpcSpecStore {
    fn kind(&self) -> &str {
        "vpc"
    }

    async fn validate(
        &self,
        _pool: &PgPool,
        _project_id: Uuid,
        new: &Value,
        _old: Option<&Value>,
    ) -> Result<(), SpecError> {
        if !object(new)?.is_empty() {
            return Err(no_fields());
        }
        Ok(())
    }

    async fn insert(
        &self,
        conn: &mut PgConnection,
        resource_id: Uuid,
        spec: &Value,
    ) -> Result<(), SpecError> {
        if !object(spec)?.is_empty() {
            return Err(no_fields());
        }
        enforce_quota(conn, resource_id).await?;
        // Derive the zone from the id, probing the held zones (including this
        // transaction's own rows). Allocation and row write are one step.
        let taken: Vec<String> = sqlx::query_scalar("select sdn_zone from vpcs")
            .fetch_all(&mut *conn)
            .await?;
        let Some(zone) = nephos_ipam::derive_sdn_zone(resource_id, &taken) else {
            return Err(invalid(
                "no free short SDN zone ID",
                "ask an admin to free some",
            ));
        };
        // The VNI is written to the row by the allocator.
        nephos_ipam::allocate_vpc_in(&mut *conn, resource_id, &zone)
            .await
            .map_err(map_ipam_error)?;
        // The reconciler rehydrates the resource from `resources.spec`: store
        // the typed spec next to the row (#990).
        let name: String = sqlx::query_scalar("select name from resources where id = $1")
            .bind(resource_id)
            .fetch_one(&mut *conn)
            .await?;
        sqlx::query("update resources set spec = $2 where id = $1")
            .bind(resource_id)
            .bind(nephos_engine::project::vpc_spec(&name))
            .execute(&mut *conn)
            .await?;
        Ok(())
    }

    async fn update(
        &self,
        _conn: &mut PgConnection,
        resource_id: Uuid,
        spec: &Value,
    ) -> Result<(), SpecError> {
        if !object(spec)?.is_empty() {
            return Err(no_fields());
        }
        // The row is committed (this transaction has not written it yet);
        // read it on the pool, like the update of a VM.
        if !has_row(&self.pool, resource_id).await? {
            return Err(invalid("the VPC has no spec row yet", "try again shortly"));
        }
        // Nothing changes: the row is the whole spec.
        Ok(())
    }

    async fn read(&self, pool: &PgPool, resource_id: Uuid) -> Result<Option<Value>, SpecError> {
        Ok(has_row(pool, resource_id)
            .await?
            .then(|| Value::Object(Map::new())))
    }
}
