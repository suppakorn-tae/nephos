//! Insert (or adopt) a project's default VPC and subnet with a typed spec (#978).
//!
//! The reconciler rehydrates a resource from its `resources.spec` column, so
//! a default row needs a spec that deserializes into the kind's typed spec
//! (`VpcSpec` needs `name`, the subnet `Spec` needs `vpc_id`). The engine
//! cannot name those types (the providers depend on the engine), so the JSON
//! is written here and a test in `project/tests.rs` deserializes it into the
//! real types. The API builds the spec of a user-created VPC or subnet with
//! the same two functions (#990), so there is one source of truth.

use nephos_core::ids::ResourceId;
use serde_json::{Value, json};
use sqlx::PgConnection;
use time::OffsetDateTime;
use uuid::Uuid;

use super::Result;

/// The `VpcSpec` of a VPC: its name, and no range (the configured default
/// range applies). Shared by the default VPC and the API's create path (#990).
pub fn vpc_spec(name: &str) -> Value {
    json!({ "name": name })
}

/// The subnet `Spec` of a subnet in `vpc_id` with internet access `snat`.
/// A default subnet passes no `cidr` and no `vni`, so the allocator picks the
/// next free /24; the API passes the values it allocated (#990).
pub fn subnet_spec(vpc_id: Uuid, snat: bool, cidr: Option<&str>, vni: Option<i32>) -> Value {
    let mut spec = json!({ "vpc_id": vpc_id, "snat": snat });
    if let Some(cidr) = cidr {
        spec["cidr"] = json!(cidr);
    }
    if let Some(vni) = vni {
        spec["vni"] = json!(vni);
    }
    spec
}

/// Adopt a default that already exists, including one created by a concurrent
/// seed. An adopted row that still has the empty spec an earlier build wrote
/// gets `spec` filled in; a spec that is already set is never touched.
pub(super) async fn find_or_create_default(
    conn: &mut PgConnection,
    project_id: Uuid,
    kind: &str,
    name: &str,
    parent: Option<Uuid>,
    spec: &Value,
    now: OffsetDateTime,
) -> Result<Uuid> {
    loop {
        if let Some(id) = sqlx::query_scalar::<_, Uuid>(
            "select id from resources where project_id = $1 and kind = $2 and name = $3
             for key share",
        )
        .bind(project_id)
        .bind(kind)
        .bind(name)
        .fetch_optional(&mut *conn)
        .await?
        {
            sqlx::query("update resources set spec = $2 where id = $1 and spec = '{}'::jsonb")
                .bind(id)
                .bind(spec)
                .execute(&mut *conn)
                .await?;
            return Ok(id);
        }
        if let Some(id) = sqlx::query_scalar(
            "insert into resources
             (id, project_id, kind, name, parent_id, spec, generation, observed_generation, created_at, updated_at)
             values ($1, $2, $3, $4, $5, $6, 1, 0, $7, $7)
             on conflict (project_id, kind, name) do nothing returning id",
        )
        .bind(ResourceId::new().as_uuid())
        .bind(project_id)
        .bind(kind)
        .bind(name)
        .bind(parent)
        .bind(spec)
        .bind(now)
        .fetch_optional(&mut *conn)
        .await?
        {
            return Ok(id);
        }
    }
}
