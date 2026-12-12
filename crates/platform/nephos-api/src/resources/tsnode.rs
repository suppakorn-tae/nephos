//! Validates and stores Tailscale machine and network resource specs.

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::spec::{KindSpecStore, SpecError, invalid};

/// Store for a Tailscale node attached to a project resource.
pub struct TsnodeSpecStore;

#[derive(Deserialize)]
#[serde(tag = "node_type", rename_all = "snake_case", deny_unknown_fields)]
enum Input {
    Machine {
        vm_id: Uuid,
        device_id: Option<String>,
        hostname: Option<String>,
    },
    Network {
        vpc_id: Uuid,
    },
}

impl Input {
    fn parse(spec: &Value) -> Result<Self, SpecError> {
        serde_json::from_value(spec.clone()).map_err(|_| {
            invalid(
                "invalid Tailscale node spec",
                "send node_type machine with vm_id, or network with vpc_id",
            )
        })
    }
}

#[async_trait]
impl KindSpecStore for TsnodeSpecStore {
    fn kind(&self) -> &str {
        "tsnode"
    }

    async fn validate(
        &self,
        _pool: &PgPool,
        _project_id: Uuid,
        new: &Value,
        old: Option<&Value>,
    ) -> Result<(), SpecError> {
        if old.is_some() {
            return Err(SpecError::Conflict(
                "Tailscale node specs cannot be changed",
            ));
        }
        if let Input::Machine {
            device_id,
            hostname,
            ..
        } = Input::parse(new)?
            && (device_id.is_some() && hostname.is_some()
                || device_id.as_deref().is_some_and(|s| s.trim().is_empty())
                || hostname.as_deref().is_some_and(|s| s.trim().is_empty()))
        {
            return Err(invalid(
                "invalid Tailscale device selector",
                "provide one non-empty device_id or hostname",
            ));
        }
        Ok(())
    }

    async fn insert(
        &self,
        conn: &mut PgConnection,
        id: Uuid,
        spec: &Value,
    ) -> Result<(), SpecError> {
        let input = Input::parse(spec)?;
        let (node_type, target, query, device_id, hostname) = match input {
            Input::Machine {
                vm_id,
                device_id,
                hostname,
            } => (
                "machine",
                vm_id,
                "select target.id from resources own join resources target on target.project_id = own.project_id join virtual_machines subtype on subtype.id = target.id where own.id = $1 and target.id = $2 and target.deleting_at is null for share of target, subtype",
                device_id,
                hostname,
            ),
            Input::Network { vpc_id } => (
                "network",
                vpc_id,
                "select target.id from resources own join resources target on target.project_id = own.project_id join vpcs subtype on subtype.id = target.id where own.id = $1 and target.id = $2 and target.deleting_at is null for share of target, subtype",
                None,
                None,
            ),
        };
        // Lock references until insertion so deletion cannot invalidate the checks.
        let found: Option<Uuid> = sqlx::query_scalar(query)
            .bind(id)
            .bind(target)
            .fetch_optional(&mut *conn)
            .await?;
        if found.is_none() {
            return Err(invalid(
                "the target is not available in this project",
                "choose a Virtual Machine or VPC in this project",
            ));
        }
        let connection: Option<Uuid> = sqlx::query_scalar("select c.id from tailscale_connections c join resources r on c.project_id = r.project_id or c.project_id is null where r.id = $1 order by c.project_id is null limit 1 for key share of c")
            .bind(id).fetch_optional(&mut *conn).await?;
        let connection = connection.ok_or_else(|| {
            invalid(
                "no Tailscale connection is configured for this project",
                "configure a Tailscale connection first",
            )
        })?;
        sqlx::query("insert into tailscale_nodes (id, connection_id, node_type, vm_id, vpc_id, adopted, adopt_device_id, adopt_hostname) values ($1, $2, $3::ts_node_type, $4, $5, $6, $7, $8)")
            .bind(id).bind(connection).bind(node_type)
            .bind((node_type == "machine").then_some(target))
            .bind((node_type == "network").then_some(target))
            .bind(device_id.is_some() || hostname.is_some()).bind(device_id).bind(hostname)
            .execute(conn).await.map_err(|error| {
                if matches!(error.as_database_error().and_then(|e| e.constraint()), Some("tailscale_nodes_vm_id_key" | "tailscale_nodes_vpc_id_key")) {
                    SpecError::Conflict("a Tailscale node already exists for this target")
                } else { error.into() }
            })?;
        Ok(())
    }

    async fn update(
        &self,
        _conn: &mut PgConnection,
        _id: Uuid,
        _spec: &Value,
    ) -> Result<(), SpecError> {
        Err(SpecError::Conflict(
            "Tailscale node specs cannot be changed",
        ))
    }

    async fn read(&self, pool: &PgPool, id: Uuid) -> Result<Option<Value>, SpecError> {
        let row: Option<(String, Option<Uuid>, Option<Uuid>, Option<String>, Option<String>)> = sqlx::query_as(
            "select node_type::text, vm_id, vpc_id, adopt_device_id, adopt_hostname from tailscale_nodes where id = $1",
        )
        .bind(id)
        .fetch_optional(pool)
        .await?;
        Ok(row.map(|(kind, vm, vpc, device_id, hostname)| {
            if kind == "machine" {
                {
                    let mut spec = json!({"node_type": kind, "vm_id": vm});
                    if let Some(value) = device_id {
                        spec["device_id"] = json!(value);
                    }
                    if let Some(value) = hostname {
                        spec["hostname"] = json!(value);
                    }
                    spec
                }
            } else {
                json!({"node_type": kind, "vpc_id": vpc})
            }
        }))
    }
}
