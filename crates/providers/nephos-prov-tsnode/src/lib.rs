//! Reconciles a Tailscale machine node through its managed Virtual Machine.

use std::{net::IpAddr, time::Duration};

use async_trait::async_trait;
use nephos_core::{
    provider::{Outcome, Provider, UserError, ValidationFailure, WaitReason},
    resource::Resource,
};
use nephos_store::{secrets::SecretStore, tailscale};
use pve_client::PveClient;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use ts_client::{Device, TsClient};
use utoipa::ToSchema;
use uuid::Uuid;

mod agent_join;

const POLL: Duration = Duration::from_secs(10);

/// Services used by the worker.
pub struct TsnodeCtx {
    pool: PgPool,
    secrets: SecretStore,
    pve: PveClient,
    api_base: Option<String>,
}

impl TsnodeCtx {
    pub fn new(pool: PgPool, secrets: SecretStore, pve: PveClient) -> Self {
        Self {
            pool,
            secrets,
            pve,
            api_base: std::env::var("NEPHOS_TAILSCALE_API_BASE").ok(),
        }
    }
}

/// The authoritative spec lives in the Tailscale subtype table.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct TsnodeSpec {}

/// User-visible progress plus guest-agent checkpoints. No credentials.
#[derive(Default, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct TsnodeStatus {
    message: Option<String>,
    install_pid: Option<u64>,
    join_pid: Option<u64>,
}

pub struct TsnodeProvider;

#[async_trait]
impl Provider for TsnodeProvider {
    const KIND: &'static str = "tsnode";
    type Spec = TsnodeSpec;
    type Status = TsnodeStatus;
    type Ctx = TsnodeCtx;

    async fn validate(
        &self,
        _: &TsnodeCtx,
        _: &TsnodeSpec,
        _: Option<&TsnodeSpec>,
    ) -> Result<(), ValidationFailure> {
        Ok(())
    }

    async fn reconcile(
        &self,
        ctx: &TsnodeCtx,
        resource: &mut Resource<TsnodeSpec, TsnodeStatus>,
    ) -> Outcome {
        let result = reconcile(ctx, resource.id.as_uuid(), &mut resource.status).await;
        resource.status.outcome(result)
    }

    async fn delete(
        &self,
        ctx: &TsnodeCtx,
        resource: &mut Resource<TsnodeSpec, TsnodeStatus>,
    ) -> Outcome {
        // Once a dispatch has been reserved, deletion requires the TS-04 path.
        let result = sqlx::query_scalar::<_, bool>(
            "select ts_hostname is not null or ts_device_id is not null from tailscale_nodes where id = $1",
        )
        .bind(resource.id.as_uuid())
        .fetch_optional(&ctx.pool)
        .await;
        match result {
            Ok(None | Some(false)) => Outcome::Done,
            _ => Outcome::Failed(UserError::new(
                "Tailscale removal requires verifying the tailnet device",
                None,
            )),
        }
    }
}

impl TsnodeStatus {
    fn outcome(&mut self, result: Result<Option<&'static str>, &'static str>) -> Outcome {
        let (message, outcome) = match result {
            Ok(None) => ("Tailscale device recorded", Outcome::Done),
            Ok(Some(reason)) => (reason, Outcome::Wait(WaitReason::new(reason), POLL)),
            Err(reason) => (reason, Outcome::Failed(UserError::new(reason, None))),
        };
        self.message = Some(message.into());
        outcome
    }
}

#[derive(sqlx::FromRow)]
struct Machine {
    node_type: String,
    vm_id: Option<Uuid>,
    vmid: Option<i32>,
    vm_deleting: Option<bool>,
    ts_hostname: Option<String>,
    ts_device_id: Option<String>,
    connection_id: Uuid,
    tailnet: String,
    oauth_client_id: String,
    device_tag: String,
}

const DB_ERROR: &str = "the Tailscale node could not be read or recorded";
const DEVICE_PENDING: &str = "waiting for Tailscale to report the enrolled device";

async fn reconcile(
    ctx: &TsnodeCtx,
    id: Uuid,
    status: &mut TsnodeStatus,
) -> Result<Option<&'static str>, &'static str> {
    let machine: Machine = sqlx::query_as(
        "select t.node_type::text, t.vm_id, v.vmid, (r.deleting_at is not null) as vm_deleting,
                t.ts_hostname, t.ts_device_id, t.connection_id, c.tailnet, c.oauth_client_id, c.device_tag
         from tailscale_nodes t join tailscale_connections c on c.id = t.connection_id
         left join virtual_machines v on v.id = t.vm_id
         left join resources r on r.id = v.id where t.id = $1",
    )
    .bind(id)
    .fetch_one(&ctx.pool)
    .await
    .map_err(|_| DB_ERROR)?;
    if machine.node_type != "machine" {
        return Err("only Tailscale machine enrollment is available");
    }
    if machine.ts_device_id.is_some() {
        return Ok(None);
    }
    let vm = machine
        .vm_id
        .ok_or("the target Virtual Machine is unavailable")?;
    let vmid = machine
        .vmid
        .and_then(|value| u32::try_from(value).ok())
        .ok_or("the target Virtual Machine has no valid VMID")?;
    if machine.vm_deleting != Some(false) {
        return Err("the target Virtual Machine is being deleted");
    }
    let hostname = format!("nephos-{}", id.simple());
    let client = ctx.client(&machine).await?;
    let devices = client
        .list_devices()
        .await
        .map_err(|_| "cannot list Tailscale devices")?;
    if let Some(device) = matching_device(&devices, &hostname, &machine.device_tag)? {
        record_device(&ctx.pool, id, device).await?;
        status.install_pid = None;
        status.join_pid = None;
        return Ok(None);
    }
    if machine.ts_hostname.is_some() {
        return agent_join::observe_join(&ctx.pve, vmid, status.join_pid).await;
    }
    let Some(guest) = ctx
        .pve
        .find_vm(vmid)
        .await
        .map_err(|_| "cannot verify the target Virtual Machine")?
    else {
        return Ok(Some(agent_join::AGENT_PENDING));
    };
    let identity = format!("nephos-uid-{vm}");
    if !guest.tags.split(';').any(|tag| tag == identity) {
        return Err("the Proxmox guest does not match the target Virtual Machine");
    }
    if let Some(reason) = agent_join::prepare(&ctx.pve, vmid, status).await? {
        return Ok(Some(reason));
    }

    // Commit the chosen hostname before handing off a credential. Without a
    // device ID this is a dispatch reservation, including after a lost reply.
    let reserved = sqlx::query(
        "update tailscale_nodes t set ts_hostname = $2 from resources own, resources vm
         where t.id = $1 and own.id = t.id and vm.id = t.vm_id and t.ts_hostname is null
           and t.ts_device_id is null and own.deleting_at is null and vm.deleting_at is null",
    )
    .bind(id)
    .bind(&hostname)
    .execute(&ctx.pool)
    .await
    .map_err(|_| DB_ERROR)?;
    if reserved.rows_affected() == 0 {
        return Ok(Some(DEVICE_PENDING));
    }
    status.install_pid = None;
    match agent_join::dispatch(&ctx.pve, vmid, &client, &hostname, &machine.device_tag).await {
        Ok(pid) => status.join_pid = pid,
        Err(reason) => {
            // No guest exec was attempted, so a new reconcile can safely try again.
            sqlx::query(
                "update tailscale_nodes set ts_hostname = null
                         where id = $1 and ts_hostname = $2 and ts_device_id is null",
            )
            .bind(id)
            .bind(&hostname)
            .execute(&ctx.pool)
            .await
            .map_err(|_| DB_ERROR)?;
            return Err(reason);
        }
    }
    Ok(Some(DEVICE_PENDING))
}

impl TsnodeCtx {
    async fn client(&self, machine: &Machine) -> Result<TsClient, &'static str> {
        let secret = tailscale::connection_secret(&self.pool, &self.secrets, machine.connection_id)
            .await
            .map_err(|_| "cannot read the Tailscale OAuth secret")?
            .ok_or("the Tailscale OAuth secret is unavailable")?;
        match &self.api_base {
            Some(base) => {
                TsClient::with_base_url(base, &machine.tailnet, &machine.oauth_client_id, secret)
            }
            None => TsClient::new(&machine.tailnet, &machine.oauth_client_id, secret),
        }
        .map_err(|_| "the Tailscale connection is invalid")
    }
}

fn matching_device<'a>(
    devices: &'a [Device],
    hostname: &str,
    tag: &str,
) -> Result<Option<&'a Device>, &'static str> {
    let mut matches = devices.iter().filter(|device| device.hostname == hostname);
    match (matches.next(), matches.next()) {
        (None, _) => Ok(None),
        (Some(device), None) if !device.id.is_empty() && device.tags.iter().any(|t| t == tag) => {
            Ok(Some(device))
        }
        _ => Err("a conflicting device already uses the Tailscale hostname"),
    }
}

async fn record_device(pool: &PgPool, id: Uuid, device: &Device) -> Result<(), &'static str> {
    let ip = device
        .addresses
        .iter()
        .filter_map(|ip| ip.parse::<IpAddr>().ok())
        .min()
        .ok_or("the Tailscale device has no valid tailnet address")?;
    sqlx::query(
        "update tailscale_nodes set ts_device_id = $2, ts_hostname = $3, tailnet_ip = $4::inet
         where id = $1 and (ts_device_id is null or ts_device_id = $2)",
    )
    .bind(id)
    .bind(&device.id)
    .bind(&device.hostname)
    .bind(ip.to_string())
    .execute(pool)
    .await
    .map_err(|_| DB_ERROR)
    .and_then(|result| {
        if result.rows_affected() == 1 {
            Ok(())
        } else {
            Err(DB_ERROR)
        }
    })
}

#[cfg(test)]
mod tests;
