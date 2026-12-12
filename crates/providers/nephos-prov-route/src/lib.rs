//! Reconciles published routes into a VPC tunnel and Cloudflare DNS.

use std::time::Duration;

use async_trait::async_trait;
use cf_client::{CfClient, DnsRecord, Ingress};
use nephos_core::{
    provider::{Outcome, Provider, UserError, ValidationFailure, WaitReason},
    resource::Resource,
};
use nephos_store::{cloudflare, secrets::SecretStore};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use utoipa::ToSchema;
use uuid::Uuid;

/// Services required by the route provider.
pub struct RouteCtx {
    pub pool: PgPool,
    pub secrets: SecretStore,
}
/// The authoritative route input lives in the subtype tables.
#[derive(Clone, Debug, Default, Serialize, Deserialize, ToSchema)]
pub struct RouteSpec {}
/// Route status is represented by the resource lifecycle.
#[derive(Clone, Debug, Default, Serialize, Deserialize, ToSchema)]
pub struct RouteStatus {}
/// Publishes and removes a route.
pub struct RouteProvider;

#[async_trait]
impl Provider for RouteProvider {
    const KIND: &'static str = "route";
    type Spec = RouteSpec;
    type Status = RouteStatus;
    type Ctx = RouteCtx;
    async fn validate(
        &self,
        _: &RouteCtx,
        _: &RouteSpec,
        _: Option<&RouteSpec>,
    ) -> Result<(), ValidationFailure> {
        Ok(())
    }
    async fn reconcile(&self, ctx: &RouteCtx, r: &mut Resource<RouteSpec, RouteStatus>) -> Outcome {
        run(ctx, r.id.as_uuid(), false).await
    }
    async fn delete(&self, ctx: &RouteCtx, r: &mut Resource<RouteSpec, RouteStatus>) -> Outcome {
        run(ctx, r.id.as_uuid(), true).await
    }
}

async fn run(ctx: &RouteCtx, id: Uuid, deleting: bool) -> Outcome {
    match apply(ctx, id, deleting).await {
        Ok(true) => Outcome::Done,
        Ok(false) => Outcome::Wait(
            WaitReason::new("waiting for the VPC tunnel or Virtual Machine address"),
            Duration::from_secs(10),
        ),
        Err(RouteError::DnsConflict) => Outcome::Failed(UserError::new(
            "a conflicting Cloudflare CNAME already exists for this hostname",
            Some("use another hostname or ask an administrator to resolve the DNS conflict".into()),
        )),
        Err(RouteError::Reconcile) => Outcome::Failed(UserError::new(
            "failed to publish or unpublish the route",
            Some("check Cloudflare, route DNS ownership and the database, then retry".into()),
        )),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RouteError {
    DnsConflict,
    Reconcile,
}

impl From<()> for RouteError {
    fn from(_: ()) -> Self {
        Self::Reconcile
    }
}

async fn apply(ctx: &RouteCtx, id: Uuid, deleting: bool) -> Result<bool, RouteError> {
    let pool = &ctx.pool;
    let vpc: Uuid = sqlx::query_scalar("select s.vpc_id from public_routes p join endpoints e on e.id = p.endpoint_id join virtual_machines v on v.id = e.resource_id join subnets s on s.id = v.subnet_id where p.id = $1")
        .bind(id).fetch_one(pool).await.map_err(|_| ())?;
    // Hold this across the snapshot and remote writes to avoid lost ingress updates.
    let mut tx = pool.begin().await.map_err(|_| ())?;
    sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("vpc-route:{vpc}"))
        .execute(&mut *tx)
        .await
        .map_err(|_| ())?;
    let tunnel: (Option<Uuid>, Option<String>, Option<Uuid>) = sqlx::query_as(
        "select cf_connection_id, cf_tunnel_id, cf_tunnel_token_id from vpcs where id = $1",
    )
    .bind(vpc)
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| ())?;
    let Some((connection, tunnel_id)) = tunnel_identity(tunnel)? else {
        return Ok(false);
    };
    let (zone, zone_connection, hostname): (String, Uuid, String) = sqlx::query_as("select z.cf_zone_id, z.connection_id, p.hostname from public_routes p join cloudflare_zones z on z.id = p.zone_id where p.id = $1")
        .bind(id).fetch_one(&mut *tx).await.map_err(|_| ())?;
    if zone_connection != connection {
        return Err(RouteError::Reconcile);
    }
    let account: String =
        sqlx::query_scalar("select account_id from cloudflare_connections where id = $1")
            .bind(connection)
            .fetch_one(&mut *tx)
            .await
            .map_err(|_| ())?;
    let rows: Vec<(String, Option<String>, i32, String)> = sqlx::query_as("select p.hostname, host(v.private_ip), e.port, p.scheme::text from public_routes p join resources r on r.id = p.id join endpoints e on e.id = p.endpoint_id join virtual_machines v on v.id = e.resource_id join subnets s on s.id = v.subnet_id where s.vpc_id = $1 and r.deleting_at is null and ($2 = false or p.id <> $3) order by p.hostname")
        .bind(vpc).bind(deleting).bind(id).fetch_all(&mut *tx).await.map_err(|_| ())?;
    let mut rules = Vec::with_capacity(rows.len());
    for (hostname, ip, port, scheme) in rows {
        let Some(ip) = ip else {
            return Ok(false);
        };
        rules.push(Ingress {
            hostname,
            service: format!("{scheme}://{ip}:{port}"),
        });
    }
    let token = cloudflare::connection_token(pool, &ctx.secrets, connection)
        .await
        .map_err(|_| ())?
        .ok_or(())?;
    let client = CfClient::new(token).map_err(|_| ())?;
    sync(
        &client,
        &account,
        &tunnel_id,
        &zone,
        RouteDns {
            id,
            hostname: &hostname,
        },
        &rules,
        deleting,
    )
    .await?;
    tx.commit().await.map_err(|_| ())?;
    Ok(true)
}

fn tunnel_identity(
    tunnel: (Option<Uuid>, Option<String>, Option<Uuid>),
) -> Result<Option<(Uuid, String)>, ()> {
    match tunnel {
        (None, None, None) => Ok(None),
        (Some(c), Some(t), Some(_)) => Ok(Some((c, t))),
        _ => Err(()),
    }
}

#[async_trait]
trait Cloudflare {
    async fn ingress(&self, account: &str, tunnel: &str, rules: &[Ingress]) -> Result<(), ()>;
    async fn find(&self, zone: &str, hostname: &str) -> Result<Option<DnsRecord>, ()>;
    async fn create(
        &self,
        zone: &str,
        hostname: &str,
        tunnel: &str,
        comment: &str,
    ) -> Result<(), ()>;
    async fn delete(&self, zone: &str, id: &str) -> Result<(), ()>;
}
#[async_trait]
impl Cloudflare for CfClient {
    async fn ingress(&self, a: &str, t: &str, r: &[Ingress]) -> Result<(), ()> {
        self.put_ingress(a, t, r).await.map_err(|_| ())
    }
    async fn find(&self, z: &str, h: &str) -> Result<Option<DnsRecord>, ()> {
        self.find_cname(z, h).await.map_err(|_| ())
    }
    async fn create(&self, z: &str, h: &str, t: &str, comment: &str) -> Result<(), ()> {
        self.create_tunnel_cname_with_comment(z, h, t, comment)
            .await
            .map(|_| ())
            .map_err(|_| ())
    }
    async fn delete(&self, z: &str, id: &str) -> Result<(), ()> {
        self.delete_dns_record(z, id).await.map_err(|_| ())
    }
}
struct RouteDns<'a> {
    id: Uuid,
    hostname: &'a str,
}

async fn sync(
    client: &impl Cloudflare,
    account: &str,
    tunnel: &str,
    zone: &str,
    route: RouteDns<'_>,
    rules: &[Ingress],
    deleting: bool,
) -> Result<(), RouteError> {
    let marker = format!("nephos-route:{}", route.id);
    let record = client.find(zone, route.hostname).await?;
    let owned = |record: &DnsRecord| record.comment.as_deref() == Some(marker.as_str());
    if !deleting
        && let Some(record) = &record
        && (!owned(record)
            || record.content != format!("{tunnel}.cfargotunnel.com")
            || !record.proxied)
    {
        return Err(RouteError::DnsConflict);
    }
    client.ingress(account, tunnel, rules).await?;
    match (deleting, record) {
        (true, Some(record)) if owned(&record) => client.delete(zone, &record.id).await?,
        (false, None) => client.create(zone, route.hostname, tunnel, &marker).await?,
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests;
