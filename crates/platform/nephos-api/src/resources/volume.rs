//! The volume spec store and its inventory-based capacity preflight.

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgExecutor, PgPool};
use uuid::Uuid;

use super::spec::{KindSpecStore, SpecError, invalid};

const BYTES_PER_GIB: i64 = 1 << 30;
// Match the scheduler's CAP-07 default. Placement rechecks the selected storage.
const STORAGE_REFUSE_PERCENT: i32 = 80;

/// Validates and stores the create spec for an independent block volume.
pub struct VolumeSpecStore;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VolumeInput {
    size_gib: i32,
    storage_class_id: Option<Uuid>,
}

impl VolumeInput {
    fn parse(spec: &Value) -> Result<Self, SpecError> {
        let input: Self = serde_json::from_value(spec.clone()).map_err(|_| {
            invalid(
                "invalid volume spec",
                "send integer size_gib and optionally a storage_class_id UUID",
            )
        })?;
        if input.size_gib <= 0 {
            return Err(invalid(
                "volume size must be positive",
                "set size_gib to at least 1",
            ));
        }
        Ok(input)
    }

    /// Resolves the class and checks inventory without choosing or reserving a storage.
    async fn preflight(&self, db: impl PgExecutor<'_>) -> Result<Uuid, SpecError> {
        let found: Option<(Uuid, bool)> = sqlx::query_as(
            "select c.id, exists (
                select 1
                from host_storages s join hosts h on h.id = s.host_id
                where s.storage_class_id = c.id and not h.maintenance
                  and s.total_bytes > 0
                  and (s.used_bytes::numeric + $2::bigint) * 100
                      <= s.total_bytes::numeric * $3::integer
             )
             from storage_classes c
             where c.id = $1 or ($1 is null and c.is_default)
             for key share of c",
        )
        .bind(self.storage_class_id)
        .bind(i64::from(self.size_gib) * BYTES_PER_GIB)
        .bind(STORAGE_REFUSE_PERCENT)
        .fetch_optional(db)
        .await?;
        match found {
            Some((class, true)) => Ok(class),
            Some((_, false)) => Err(invalid(
                "no storage in this class has enough free space",
                "choose a smaller volume or a different storage class",
            )),
            None => Err(invalid(
                if self.storage_class_id.is_some() {
                    "the storage class does not exist"
                } else {
                    "no default storage class is configured"
                },
                "choose an existing storage class",
            )),
        }
    }
}

struct VolumePatch {
    size_gib: Option<i32>,
    vm_id: Option<Option<Uuid>>,
}

impl VolumePatch {
    fn parse(spec: &Value) -> Result<Self, SpecError> {
        let patch = super::spec::object(spec)?;
        if patch
            .keys()
            .any(|key| !matches!(key.as_str(), "size_gib" | "vm_id"))
        {
            return Err(SpecError::Conflict(
                "only size_gib and the desired vm_id can be changed",
            ));
        }
        if patch.is_empty() {
            return Err(invalid("empty volume patch", "send size_gib or vm_id"));
        }
        let size_gib = patch
            .get("size_gib")
            .map(|value| {
                value
                    .as_i64()
                    .and_then(|n| i32::try_from(n).ok())
                    .filter(|&n| n > 0)
                    .ok_or_else(|| {
                        invalid(
                            "volume size is out of range",
                            "send an integer size_gib from 1 to 2147483647",
                        )
                    })
            })
            .transpose()?;
        let vm_id = patch
            .get("vm_id")
            .map(|value| match value {
                Value::Null => Ok(None),
                Value::String(id) => Uuid::parse_str(id)
                    .map(Some)
                    .map_err(|_| invalid("invalid vm_id", "send a VM UUID or null")),
                _ => Err(invalid("invalid vm_id", "send a VM UUID or null")),
            })
            .transpose()?;
        Ok(Self { size_gib, vm_id })
    }
}

const INVALID_VM: &str = "the Virtual Machine is not available in this project";

#[async_trait]
impl KindSpecStore for VolumeSpecStore {
    fn kind(&self) -> &str {
        "volume"
    }

    async fn validate(
        &self,
        pool: &PgPool,
        _project_id: Uuid,
        new: &Value,
        old: Option<&Value>,
    ) -> Result<(), SpecError> {
        if old.is_some() {
            VolumePatch::parse(new)?;
            return Ok(());
        }
        VolumeInput::parse(new)?.preflight(pool).await?;
        Ok(())
    }

    async fn insert(
        &self,
        conn: &mut PgConnection,
        resource_id: Uuid,
        spec: &Value,
    ) -> Result<(), SpecError> {
        let input = VolumeInput::parse(spec)?;
        let has_parent: bool =
            sqlx::query_scalar("select parent_id is not null from resources where id = $1")
                .bind(resource_id)
                .fetch_one(&mut *conn)
                .await?;
        if has_parent {
            return Err(invalid(
                "a block volume cannot have a parent resource",
                "remove parent_id from the create request",
            ));
        }
        let class = input.preflight(&mut *conn).await?;
        sqlx::query(
            "insert into volumes (id, size_gib, storage_class_id, serial) values ($1, $2, $3, $4)",
        )
        .bind(resource_id)
        .bind(input.size_gib)
        .bind(class)
        .bind(format!("nephos-vol-{resource_id}"))
        .execute(&mut *conn)
        .await?;
        sync_resource_spec(conn, resource_id).await
    }

    async fn update(
        &self,
        conn: &mut PgConnection,
        resource_id: Uuid,
        spec: &Value,
    ) -> Result<(), SpecError> {
        let patch = VolumePatch::parse(spec)?;
        if let Some(size) = patch.size_gib {
            let current: i32 =
                sqlx::query_scalar("select size_gib from volumes where id = $1 for no key update")
                    .bind(resource_id)
                    .fetch_one(&mut *conn)
                    .await?;
            if size < current {
                return Err(SpecError::Conflict("volume size cannot be reduced"));
            }
        }
        if let Some(Some(vm)) = patch.vm_id {
            let hosts: Option<(Option<Uuid>, Option<Uuid>)> = sqlx::query_as(
                "select vm.host_id, s.host_id
                 from volumes v join resources r on r.id = v.id
                 join resources target on target.id = $2 and target.project_id = r.project_id
                 join virtual_machines vm on vm.id = target.id
                 left join host_storages s on s.id = v.storage_id
                 where r.id = $1 and target.deleting_at is null
                 for key share of vm nowait",
            )
            .bind(resource_id)
            .bind(vm)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|err| {
                if err.as_database_error().and_then(|e| e.code()).as_deref() == Some("55P03") {
                    SpecError::Conflict("the Virtual Machine is busy; retry the attachment")
                } else {
                    err.into()
                }
            })?;
            let (vm_host, volume_host) = hosts
                .ok_or_else(|| invalid(INVALID_VM, "choose a Virtual Machine in this project"))?;
            match (vm_host, volume_host) {
                (Some(vm), Some(volume)) if vm == volume => {}
                (Some(_), Some(_)) => {
                    return Err(SpecError::Conflict(
                        "the volume and Virtual Machine are on different hosts; move required",
                    ));
                }
                _ => {
                    return Err(SpecError::Conflict(
                        "the volume and Virtual Machine must be placed",
                    ));
                }
            }
        }
        sqlx::query(
            "update volumes set desired_vm_id = case when $2 then $3 else desired_vm_id end,
                                size_gib = coalesce($4, size_gib)
             where id = $1",
        )
        .bind(resource_id)
        .bind(patch.vm_id.is_some())
        .bind(patch.vm_id.flatten())
        .bind(patch.size_gib)
        .execute(&mut *conn)
        .await?;
        sync_resource_spec(conn, resource_id).await
    }

    async fn read(&self, pool: &PgPool, resource_id: Uuid) -> Result<Option<Value>, SpecError> {
        Ok(row_spec(pool, resource_id).await?)
    }
}

/// The spec of a volume as its `volumes` row holds it, `None` without a row.
async fn row_spec(
    db: impl PgExecutor<'_>,
    resource_id: Uuid,
) -> Result<Option<Value>, sqlx::Error> {
    let row: Option<(i32, Uuid, Option<Uuid>)> = sqlx::query_as(
        "select size_gib, storage_class_id, desired_vm_id from volumes where id = $1",
    )
    .bind(resource_id)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|(size_gib, storage_class_id, vm_id)| {
        json!({ "size_gib": size_gib, "storage_class_id": storage_class_id, "vm_id": vm_id })
    }))
}

/// Stores the row's spec in `resources.spec`, which the reconciler loads
/// (`VolumeSpec` needs `size_gib`; the column's default `{}` fails to parse, #1027).
async fn sync_resource_spec(conn: &mut PgConnection, resource_id: Uuid) -> Result<(), SpecError> {
    let spec = row_spec(&mut *conn, resource_id).await?;
    sqlx::query("update resources set spec = $2 where id = $1")
        .bind(resource_id)
        .bind(spec.unwrap_or_else(|| json!({})))
        .execute(&mut *conn)
        .await?;
    Ok(())
}
