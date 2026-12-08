//! Allocation helpers of the VPC provider: the VRF VNI and the `vpcs` row, and
//! the short SDN zone ID.

use std::result::Result as StdResult;

use nephos_core::error::{Error, Result};
use nephos_core::ids::ResourceId;

use crate::{SdnClient, VpcCtx};

/// How many VRF VNI candidates to try before giving up.
const MAX_VRF_VNI_ATTEMPTS: usize = 128;

/// Allocates the lowest free VRF VNI in the same window the API uses
/// (`[VRF_VNI_BASE, +4095]`, never a subnet's VNI) and creates the `vpcs`
/// row (`vrf_vni` and `sdn_zone` are NOT NULL, so the row cannot exist
/// before both are known). The `resources` row must already exist. A retry
/// reads back any VNI the row already holds (ARC-03). The `vpcs.vrf_vni`
/// unique constraint is the race backstop: a VNI claimed by another worker
/// between the pick and the insert surfaces as a unique violation and the
/// pick is repeated.
pub(crate) async fn allocate_vrf_vni(ctx: &VpcCtx, id: ResourceId, zone: &str) -> Result<i32> {
    let Some(pool) = &ctx.pool else {
        return Err(Error::InvalidId("no database pool configured".to_owned()));
    };
    let db_err = |e: sqlx::Error| Error::InvalidId(format!("sqlx error: {e}"));

    // Adopt a VRF VNI the row already holds (a retry or a crash-recovery).
    let current: Option<i32> = sqlx::query_scalar("select vrf_vni from vpcs where id = $1")
        .bind(id.as_uuid())
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
    if let Some(vni) = current {
        return Ok(vni);
    }

    for _ in 0..MAX_VRF_VNI_ATTEMPTS {
        let candidate: Option<i32> = sqlx::query_scalar(
            "select c from generate_series($1, $1 + 4095) as c \
             where not exists (select 1 from vpcs v where v.vrf_vni = c) \
               and not exists (select 1 from subnets s where s.vni = c) \
             order by c limit 1",
        )
        .bind(nephos_ipam::VRF_VNI_BASE)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
        let Some(candidate) = candidate else {
            return Err(Error::InvalidId("no free VRF VNI available".to_owned()));
        };
        let inserted = sqlx::query(
            "insert into vpcs (id, kind, vrf_vni, sdn_zone) values ($1, 'vpc', $2, $3) \
             on conflict (id) do nothing",
        )
        .bind(id.as_uuid())
        .bind(candidate)
        .bind(zone)
        .execute(pool)
        .await;
        match inserted {
            Ok(rows) if rows.rows_affected() == 1 => return Ok(candidate),
            // Another worker created this row meanwhile: adopt its VNI.
            Ok(_) => {
                let held: Option<i32> =
                    sqlx::query_scalar("select vrf_vni from vpcs where id = $1")
                        .bind(id.as_uuid())
                        .fetch_optional(pool)
                        .await
                        .map_err(db_err)?;
                if let Some(vni) = held {
                    return Ok(vni);
                }
            }
            Err(e) if is_unique_violation(&e) => {
                // A taken zone will not get free by trying other VNIs.
                if e.as_database_error()
                    .and_then(|d| d.constraint())
                    .is_some_and(|c| c.contains("sdn_zone"))
                {
                    return Err(Error::InvalidId(format!(
                        "SDN zone `{zone}` is already used"
                    )));
                }
                // A racer took the picked VNI: pick again.
            }
            Err(e) => return Err(db_err(e)),
        }
    }
    Err(Error::InvalidId("no free VRF VNI available".to_owned()))
}

/// The `(sdn_zone, vrf_vni)` the `vpcs` row holds, or `None` when the row
/// does not exist yet (or no pool is configured). The row the API writes
/// before the first reconcile (issue #188) is the source of truth.
pub(crate) async fn stored_vpcs_row(ctx: &VpcCtx, id: ResourceId) -> Result<Option<(String, i32)>> {
    let Some(pool) = &ctx.pool else {
        return Ok(None);
    };
    sqlx::query_as("select sdn_zone, vrf_vni from vpcs where id = $1")
        .bind(id.as_uuid())
        .fetch_optional(pool)
        .await
        .map_err(|e| Error::InvalidId(format!("sqlx error: {e}")))
}

/// Whether `e` is a Postgres unique violation (23505): two workers raced and
/// one lost.
pub(crate) fn is_unique_violation(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .is_some_and(|d| d.code().as_deref() == Some("23505"))
}

/// Returns the set of SDN zone IDs already taken by Nephos zones.
pub(crate) async fn zones_taken(sdn: &dyn SdnClient) -> StdResult<Vec<String>, pve_client::Error> {
    Ok(sdn.list_zones().await?.into_iter().map(|z| z.id).collect())
}

/// Generates a collision-free short SDN zone ID (`nx` + 6 hex chars).
/// [`nephos_ipam::derive_sdn_zone`] derives the candidates (from the random
/// bytes of the UUIDv7) and probes them against the supplied taken set; the
/// API's spec store uses the same derivation for the row it writes.
pub(crate) fn generate_sdn_zone_id(resource_id: ResourceId, taken: &[String]) -> Result<String> {
    nephos_ipam::derive_sdn_zone(resource_id.as_uuid(), taken)
        .ok_or_else(|| Error::InvalidId("no free short SDN zone ID".to_owned()))
}
