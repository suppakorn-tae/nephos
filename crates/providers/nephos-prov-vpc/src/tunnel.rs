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
