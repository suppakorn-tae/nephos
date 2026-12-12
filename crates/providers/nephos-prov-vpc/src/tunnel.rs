//! Reconcile the VPC's remote-managed Cloudflare tunnel.

use cf_client::CfClient;
use nephos_core::{
    provider::{Outcome, UserError},
    resource::Resource,
};
use nephos_store::{cloudflare, vpc_tunnel};
use uuid::Uuid;

use crate::{VpcCtx, VpcSpec, VpcStatus};

pub(crate) async fn reconcile(ctx: &VpcCtx, r: &mut Resource<VpcSpec, VpcStatus>) -> Outcome {
    match ensure(ctx, r, None).await {
        Ok(note) => {
            r.status.tunnel_status = Some(note.into());
            Outcome::Done
        }
        Err(()) => Outcome::Failed(UserError::new(
            "failed to provision the Cloudflare tunnel",
            Some("check the Cloudflare connection and database, then retry".into()),
        )),
    }
}

async fn ensure(
    ctx: &VpcCtx,
    r: &Resource<VpcSpec, VpcStatus>,
    override_client: Option<&CfClient>,
) -> Result<&'static str, ()> {
    let pool = ctx.pool.as_ref().ok_or(())?;
    let vpc = r.id.as_uuid();
    // Serialize concurrent reconciles, including the find/create gap. The lock
    // is released on crash; the next attempt adopts by the stable name.
    let mut lock = pool.begin().await.map_err(|_| ())?;
    sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("vpc-tunnel:{vpc}"))
        .execute(&mut *lock)
        .await
        .map_err(|_| ())?;
    let connection = vpc_tunnel::tunnel_connection_for_project(pool, r.project_id.as_uuid())
        .await
        .map_err(|_| ())?;
    let Some(connection) = connection else {
        return Ok("skipped: no Cloudflare connection available");
    };
    let secrets = ctx.secrets.as_ref().ok_or(())?;
    if let Some(existing) = vpc_tunnel::vpc_tunnel(pool, secrets, vpc)
        .await
        .map_err(|_| ())?
    {
        if existing.connection_id != connection {
            return Err(());
        }
        return Ok("ready");
    }
    let account: String =
        sqlx::query_scalar("select account_id from cloudflare_connections where id = $1")
            .bind(connection)
            .fetch_one(pool)
            .await
            .map_err(|_| ())?;
    let token = cloudflare::connection_token(pool, secrets, connection)
        .await
        .map_err(|_| ())?
        .ok_or(())?;
    let client = match override_client {
        Some(client) => client.clone(),
        None => CfClient::new(token).map_err(|_| ())?,
    };
    let tunnel = find_or_create(&client, &account, vpc).await?;
    let token = client
        .tunnel_token(&account, &tunnel)
        .await
        .map_err(|_| ())?;
    vpc_tunnel::set_vpc_tunnel(pool, secrets, vpc, connection, &tunnel, token.as_bytes())
        .await
        .map_err(|_| ())?;
    Ok("ready")
}

pub(crate) async fn delete(ctx: &VpcCtx, r: &Resource<VpcSpec, VpcStatus>) -> Result<(), ()> {
    delete_with_client(ctx, r, None).await
}

async fn delete_with_client(
    ctx: &VpcCtx,
    r: &Resource<VpcSpec, VpcStatus>,
    override_client: Option<&CfClient>,
) -> Result<(), ()> {
    let pool = ctx.pool.as_ref().ok_or(())?;
    let vpc = r.id.as_uuid();
    let mut lock = pool.begin().await.map_err(|_| ())?;
    sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("vpc-tunnel:{vpc}"))
        .execute(&mut *lock)
        .await
        .map_err(|_| ())?;
    let state: Option<(Option<Uuid>, Option<String>, Option<Uuid>)> = sqlx::query_as(
        "select cf_connection_id, cf_tunnel_id, cf_tunnel_token_id from vpcs where id = $1",
    )
    .bind(vpc)
    .fetch_optional(pool)
    .await
    .map_err(|_| ())?;
    if matches!(state, None | Some((None, None, None))) {
        return Ok(());
    }
    let secrets = ctx.secrets.as_ref().ok_or(())?;
    let tunnel = vpc_tunnel::vpc_tunnel(pool, secrets, vpc)
        .await
        .map_err(|_| ())?
        .ok_or(())?;
    let account: String =
        sqlx::query_scalar("select account_id from cloudflare_connections where id = $1")
            .bind(tunnel.connection_id)
            .fetch_one(pool)
            .await
            .map_err(|_| ())?;
    let token = cloudflare::connection_token(pool, secrets, tunnel.connection_id)
        .await
        .map_err(|_| ())?
        .ok_or(())?;
    let client = match override_client {
        Some(client) => client.clone(),
        None => CfClient::new(token).map_err(|_| ())?,
    };
    let zones = cloudflare::project_zones(pool, r.project_id.as_uuid())
        .await
        .map_err(|_| ())?;
    for zone in zones
        .iter()
        .filter(|z| z.connection_id == tunnel.connection_id)
    {
        let records = client.list_cnames(&zone.cf_zone_id).await.map_err(|_| ())?;
        let target = format!("{}.cfargotunnel.com", tunnel.tunnel_id);
        for record in records.iter().filter(|record| {
            record.comment.as_deref() == Some("nephos")
                && record
                    .content
                    .trim_end_matches('.')
                    .eq_ignore_ascii_case(&target)
        }) {
            client
                .delete_dns_record(&zone.cf_zone_id, &record.id)
                .await
                .map_err(|_| ())?;
        }
    }
    client
        .delete_tunnel(&account, &tunnel.tunnel_id)
        .await
        .map_err(|_| ())?;
    vpc_tunnel::clear_vpc_tunnel(pool, vpc)
        .await
        .map_err(|_| ())?;
    Ok(())
}

#[async_trait::async_trait]
trait TunnelClient {
    async fn find(&self, account: &str, name: &str) -> Result<Option<String>, ()>;
    async fn create(&self, account: &str, name: &str) -> Result<String, ()>;
}

#[async_trait::async_trait]
impl TunnelClient for CfClient {
    async fn find(&self, account: &str, name: &str) -> Result<Option<String>, ()> {
        Ok(self
            .find_tunnel(account, name)
            .await
            .map_err(|_| ())?
            .map(|t| t.id))
    }
    async fn create(&self, account: &str, name: &str) -> Result<String, ()> {
        Ok(self.create_tunnel(account, name).await.map_err(|_| ())?.id)
    }
}

async fn find_or_create(
    client: &impl TunnelClient,
    account: &str,
    vpc: Uuid,
) -> Result<String, ()> {
    let name = vpc_tunnel::tunnel_name(vpc);
    let tunnel = match client.find(account, &name).await? {
        Some(tunnel) => tunnel,
        None => client.create(account, &name).await?,
    };
    Ok(tunnel)
}

#[cfg(test)]
#[path = "tunnel_tests.rs"]
mod tests;
