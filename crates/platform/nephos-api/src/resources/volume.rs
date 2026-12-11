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
const SPEC_UPDATE_DISABLED: &str = "volume spec updates are not supported yet";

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
            return Err(SpecError::Conflict(SPEC_UPDATE_DISABLED));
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
        .execute(conn)
        .await?;
        Ok(())
    }

    async fn update(
        &self,
        _conn: &mut PgConnection,
        _resource_id: Uuid,
        _spec: &Value,
    ) -> Result<(), SpecError> {
        Err(SpecError::Conflict(SPEC_UPDATE_DISABLED))
    }

    async fn read(&self, pool: &PgPool, resource_id: Uuid) -> Result<Option<Value>, SpecError> {
        let row: Option<(i32, Uuid)> =
            sqlx::query_as("select size_gib, storage_class_id from volumes where id = $1")
                .bind(resource_id)
                .fetch_optional(pool)
                .await?;
        Ok(row.map(|(size_gib, storage_class_id)| {
            json!({ "size_gib": size_gib, "storage_class_id": storage_class_id })
        }))
    }
}
