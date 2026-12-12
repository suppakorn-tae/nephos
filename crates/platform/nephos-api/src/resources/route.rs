//! Validates and stores a Virtual Machine's published route and TCP endpoint.

use std::num::NonZeroU16;

use async_trait::async_trait;
use nephos_core::resource::is_valid_name;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgExecutor, PgPool};
use uuid::Uuid;

use super::spec::{KindSpecStore, SpecError, invalid};

/// Store for a route publishing one TCP endpoint through its VPC's tunnel.
pub struct RouteSpecStore;

const HOSTNAME_TAKEN: SpecError = SpecError::Conflict("this hostname is already published");
const IMMUTABLE: SpecError =
    SpecError::Conflict("remove the published route and create a new one to change its spec");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteInput {
    vm_id: Uuid,
    port: NonZeroU16,
    hostname: Option<String>,
}

impl RouteInput {
    fn parse(spec: &Value) -> Result<Self, SpecError> {
        let mut input: Self = serde_json::from_value(spec.clone()).map_err(|_| {
            invalid(
                "invalid public route spec",
                "send a vm_id UUID, a port from 1 to 65535, and optionally a hostname",
            )
        })?;
        if let Some(hostname) = &mut input.hostname {
            hostname.make_ascii_lowercase();
            validate_hostname(hostname)?;
        }
        Ok(input)
    }

    async fn resolve_zone(
        &self,
        db: impl PgExecutor<'_>,
        project: Uuid,
        names: &(String, String),
    ) -> Result<(Uuid, String), SpecError> {
        // Match cloudflare::project_zones: explicit limits replace the default.
        // Use the caller's connection so writes can hold the zone-policy lock.
        let zones: Vec<(Uuid, String, bool)> = sqlx::query_as(
            "with limits as (select zone_id from project_cloudflare_zones where project_id = $1)
             select id, lower(name), is_default from cloudflare_zones
             where id in (select zone_id from limits)
                or (is_default and not exists (select 1 from limits))
             order by length(name) desc",
        )
        .bind(project)
        .fetch_all(db)
        .await?;

        if let Some(hostname) = &self.hostname {
            return zones
                .into_iter()
                .find(|(_, zone, _)| {
                    hostname == zone
                        || hostname
                            .strip_suffix(zone)
                            .is_some_and(|prefix| prefix.ends_with('.'))
                })
                .map(|(id, _, _)| (id, hostname.clone()))
                .ok_or_else(|| {
                    invalid(
                        "this hostname is outside the project's allowed zones",
                        "use a hostname in an allowed zone",
                    )
                });
        }

        let (zone_id, domain, _) = zones
            .into_iter()
            .find(|(_, _, is_default)| *is_default)
            .ok_or_else(|| {
                invalid(
                    "this project cannot use the default apps domain",
                    "choose a hostname in an allowed zone or ask an administrator to configure the default",
                )
            })?;
        let (vm_name, project_name) = names;
        let hostname = format!("{vm_name}-{project_name}.{domain}");
        validate_hostname(&hostname)?;
        Ok((zone_id, hostname))
    }
}

fn validate_hostname(hostname: &str) -> Result<(), SpecError> {
    if hostname.len() > 253 || !hostname.split('.').all(is_valid_name) {
        return Err(invalid(
            "invalid public hostname",
            "use a custom DNS hostname with 1 to 63 letters, digits or hyphens per label",
        ));
    }
    Ok(())
}

async fn target(
    db: impl PgExecutor<'_>,
    project: Uuid,
    vm: Uuid,
) -> Result<(String, String), SpecError> {
    sqlx::query_as(
        "select r.name, p.name from resources r
         join virtual_machines v on v.id = r.id
         join projects p on p.id = r.project_id
         where r.id = $1 and r.project_id = $2 and r.deleting_at is null
         for share of r, v",
    )
    .bind(vm)
    .bind(project)
    .fetch_optional(db)
    .await?
    .ok_or_else(|| {
        invalid(
            "the Virtual Machine is not available in this project",
            "choose an existing Virtual Machine in this project",
        )
    })
}

#[async_trait]
impl KindSpecStore for RouteSpecStore {
    fn kind(&self) -> &str {
        "route"
    }

    async fn validate(
        &self,
        pool: &PgPool,
        project: Uuid,
        new: &Value,
        old: Option<&Value>,
    ) -> Result<(), SpecError> {
        if old.is_some() {
            return Err(IMMUTABLE);
        }
        let input = RouteInput::parse(new)?;
        let names = target(pool, project, input.vm_id).await?;
        let (_, hostname) = input.resolve_zone(pool, project, &names).await?;
        let taken: bool =
            sqlx::query_scalar("select exists (select 1 from public_routes where hostname = $1)")
                .bind(&hostname)
                .fetch_one(pool)
                .await?;
        if taken {
            return Err(HOSTNAME_TAKEN);
        }
        Ok(())
    }

    async fn insert(
        &self,
        conn: &mut PgConnection,
        id: Uuid,
        spec: &Value,
    ) -> Result<(), SpecError> {
        let input = RouteInput::parse(spec)?;
        let (project, parent): (Uuid, Option<Uuid>) =
            sqlx::query_as("select project_id, parent_id from resources where id = $1")
                .bind(id)
                .fetch_one(&mut *conn)
                .await?;
        if parent.is_some_and(|parent| parent != input.vm_id) {
            return Err(invalid(
                "the route's parent must be the Virtual Machine it publishes",
                "omit parent_id or set it to vm_id",
            ));
        }
        let names = target(&mut *conn, project, input.vm_id).await?;
        // Admin zone/default/allow-list writes lock this same table in ShareRowExclusive mode.
        sqlx::query("lock table cloudflare_zones in share mode")
            .execute(&mut *conn)
            .await?;
        let (zone_id, hostname) = input.resolve_zone(&mut *conn, project, &names).await?;
        let endpoint: Uuid = sqlx::query_scalar(
            "insert into endpoints (resource_id, name, port)
             values ($1, $2, $3)
             on conflict (resource_id, port, protocol) do update set port = excluded.port
             returning id",
        )
        .bind(input.vm_id)
        .bind(format!("tcp-{}", input.port))
        .bind(i32::from(input.port.get()))
        .fetch_one(&mut *conn)
        .await?;
        sqlx::query(
            "insert into public_routes (id, endpoint_id, zone_id, hostname)
             values ($1, $2, $3, $4)",
        )
        .bind(id)
        .bind(endpoint)
        .bind(zone_id)
        .bind(hostname)
        .execute(&mut *conn)
        .await
        .map_err(
            |error| match error.as_database_error().and_then(|e| e.constraint()) {
                Some("public_routes_hostname_key") => HOSTNAME_TAKEN,
                _ => error.into(),
            },
        )?;
        // Deletion walks owned resources first, before the VM's endpoint FK is removed.
        sqlx::query("update resources set parent_id = $2 where id = $1")
            .bind(id)
            .bind(input.vm_id)
            .execute(conn)
            .await?;
        Ok(())
    }

    async fn update(
        &self,
        _conn: &mut PgConnection,
        _id: Uuid,
        _spec: &Value,
    ) -> Result<(), SpecError> {
        Err(IMMUTABLE)
    }

    async fn read(&self, pool: &PgPool, id: Uuid) -> Result<Option<Value>, SpecError> {
        let row: Option<(Uuid, i32, String)> = sqlx::query_as(
            "select e.resource_id, e.port, p.hostname
             from public_routes p join endpoints e on e.id = p.endpoint_id where p.id = $1",
        )
        .bind(id)
        .fetch_optional(pool)
        .await?;
        Ok(
            row.map(
                |(vm, port, hostname)| json!({"vm_id": vm, "port": port, "hostname": hostname}),
            ),
        )
    }
}
