//! Container steps: legs, create, start and host config (NET-11), and removal.

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use nephos_core::provider::{Outcome, UserError};
use nephos_core::resource::Resource;
use nephos_ipam::gateway_leg_address;
use nephos_proto::VPC_MTU;
use nephos_store::gateways;
use pve_client::{Error as PveError, GuardViolation, LxcCreate, LxcNet, PowerState, VmStatus};
use sqlx::PgPool;
use sqlx::types::ipnet::{IpNet, Ipv4Net};
use uuid::Uuid;

use crate::provider::database_error;
use crate::task::{pve_call_failed, run_task};
use crate::{CORES, GatewayCtx, GatewaySpec, GatewayStatus, ROOTFS_GIB};
use crate::{creation, follow};

/// Steps 4-7: legs, create, start and host config.
pub(crate) async fn provision(
    ctx: &GatewayCtx,
    r: &mut Resource<GatewaySpec, GatewayStatus>,
    node: &str,
    host_id: Uuid,
    deadline: Instant,
) -> Outcome {
    let id = r.id.as_uuid();
    let (Some(vmid), Some(template)) = (r.status.ct_vmid, r.status.template.clone()) else {
        return Outcome::Failed(UserError::new(
            "gateway allocation is incomplete",
            Some("retry the gateway".into()),
        ));
    };
    let (zone, subnets) = match load_subnets(&ctx.pool, id).await {
        Ok(found) => found,
        Err(error) => return Outcome::Failed(error),
    };
    let has_subnets = !subnets.is_empty();
    if !has_subnets && !r.status.created {
        return waiting_for_subnet();
    }

    let existing = match ctx.pve.find_lxc(vmid).await {
        Ok(existing) => existing,
        Err(error) => return pve_call_failed("find the gateway container", error),
    };
    let create = match existing {
        Some(lxc) if lxc.node == node => false,
        _ if !has_subnets => return waiting_for_subnet(),
        Some(lxc) => {
            // A leftover from an earlier host. Remove it before creating here.
            if let Err(outcome) =
                follow::clear_leftover(ctx, id, &mut r.status, vmid, &lxc.node, deadline).await
            {
                return outcome;
            }
            true
        }
        None => {
            follow::note_missing(&mut r.status);
            true
        }
    };
    if create {
        if let Err(outcome) = ensure_wanted(&ctx.pool, id).await {
            return outcome;
        }
        let storage = match gateways::default_storage(&ctx.pool, host_id).await {
            Ok(Some(storage)) => storage,
            Ok(None) => return no_default_storage(&ctx.pool, host_id).await,
            Err(error) => return Outcome::Failed(database_error(error)),
        };
        let size = match container_size(&ctx.pool, id).await {
            Ok(size) => size,
            Err(error) => return Outcome::Failed(database_error(error)),
        };
        let mut req = LxcCreate::new(node, vmid, template)
            .hostname(format!("gw-{zone}"))
            .resources(CORES, size.memory_mib)
            .cpuunits(size.cpuunits)
            .swap(size.swap_mib)
            .rootfs(storage, ROOTFS_GIB)
            .tag("gateway");
        for net in legs(&subnets) {
            req = req.net(net);
        }
        if let Err(outcome) = creation::submit(ctx, id, &mut r.status, &req, deadline).await {
            return outcome;
        }
    }
    r.status.created = true;

    let state = match container_state(ctx, vmid).await {
        Ok(state) => state,
        Err(outcome) => return outcome,
    };
    if let Some(lock) = state.lock {
        return if has_subnets {
            locked(&lock)
        } else {
            waiting_for_subnet()
        };
    }
    if let Err(outcome) = creation::confirm(&ctx.pool, id, &mut r.status, vmid).await {
        return outcome;
    }
    if has_subnets && state.power() != PowerState::Running {
        if let Err(outcome) = ensure_wanted(&ctx.pool, id).await {
            return outcome;
        }
        let upid = match ctx.pve.start_lxc(vmid).await {
            Ok(upid) => upid,
            Err(error) => return pve_call_failed("start the gateway container", error),
        };
        if let Err(outcome) = run_task(ctx.pve.as_ref(), &mut r.status.task, upid, deadline).await {
            return outcome;
        }
    }

    // A container created in this run already has these legs.
    if !create {
        if let Err(outcome) = follow::sync_legs(ctx, id, vmid, host_id, &legs(&subnets)).await {
            return outcome;
        }
        // With no legs left, stop it so Proxmox applies the pending removals.
        if !has_subnets
            && state.power() != PowerState::Stopped
            && let Err(outcome) =
                follow::stop_without_subnets(ctx, &mut r.status, vmid, deadline).await
        {
            return outcome;
        }
    }

    if r.status.config_bumped_generation != Some(r.generation) {
        if let Err(error) = gateways::bump_host_config(&ctx.pool, host_id).await {
            return Outcome::Failed(database_error(error));
        }
        r.status.config_bumped_generation = Some(r.generation);
    }
    if has_subnets {
        follow::watching(r)
    } else {
        waiting_for_subnet()
    }
}

fn waiting_for_subnet() -> Outcome {
    Outcome::Wait(
        "gateway waits for its first subnet".into(),
        Duration::from_secs(10),
    )
}

/// The container's memory, CPU weight and swap.
struct Size {
    memory_mib: u32,
    cpuunits: u32,
    swap_mib: u32,
}

/// Records the memory setting on the gateway row if it has none, then reads
/// it back, so a retry after the setting changed keeps the stored size.
async fn container_size(pool: &PgPool, id: Uuid) -> nephos_store::Result<Size> {
    let setting = nephos_store::gateway_memory_mib(pool).await?;
    sqlx::query("update vpc_gateways set memory_mib = $2 where id = $1 and memory_mib is null")
        .bind(id)
        .bind(i32::try_from(setting).unwrap_or(i32::MAX))
        .execute(pool)
        .await?;
    let stored: Option<i32> =
        sqlx::query_scalar("select memory_mib from vpc_gateways where id = $1")
            .bind(id)
            .fetch_one(pool)
            .await?;
    Ok(Size {
        memory_mib: stored
            .and_then(|m| u32::try_from(m).ok())
            .unwrap_or(setting),
        cpuunits: nephos_store::gateway_cpuunits(pool).await?,
        swap_mib: nephos_store::gateway_swap_mib(pool).await?,
    })
}

/// Stops and deletes container `vmid`, waiting on each task. A no-op when it
/// is already gone.
pub(crate) async fn remove_container(
    ctx: &GatewayCtx,
    id: Uuid,
    status: &mut GatewayStatus,
    vmid: u32,
    deadline: Instant,
) -> Result<(), Outcome> {
    match ctx.pve.find_lxc(vmid).await {
        Ok(Some(_)) => {
            let state = removable_state(ctx, vmid).await?;
            creation::confirm(&ctx.pool, id, status, vmid).await?;
            remove_unlocked(ctx, &mut status.task, vmid, &state, deadline).await?;
            match ctx.pve.find_lxc(vmid).await {
                Ok(None) => Ok(()),
                Ok(Some(_)) => Err(Outcome::Wait(
                    "waiting for the gateway container to disappear".into(),
                    Duration::from_secs(5),
                )),
                Err(error) => Err(pve_call_failed("confirm gateway container removal", error)),
            }
        }
        Ok(None) if creation::unresolved(status, vmid) => Err(creation::unresolved_create()),
        Ok(None) => Ok(()),
        Err(error) => Err(pve_call_failed("find the gateway container", error)),
    }
}

pub(crate) async fn removable_state(ctx: &GatewayCtx, vmid: u32) -> Result<VmStatus, Outcome> {
    let state = container_state(ctx, vmid).await?;
    if let Some(lock) = &state.lock {
        // A create, start or delete is still running, e.g. after a lost
        // checkpoint. Proxmox refuses other changes until it ends.
        return Err(locked(lock));
    }
    Ok(state)
}

pub(crate) async fn remove_unlocked(
    ctx: &GatewayCtx,
    checkpoint: &mut Option<String>,
    vmid: u32,
    state: &VmStatus,
    deadline: Instant,
) -> Result<(), Outcome> {
    if state.power() != PowerState::Stopped {
        let upid = ctx
            .pve
            .stop_lxc(vmid)
            .await
            .map_err(|error| pve_call_failed("stop the gateway container", error))?;
        run_task(ctx.pve.as_ref(), checkpoint, upid, deadline).await?;
    }
    let upid = ctx
        .pve
        .delete_lxc(vmid)
        .await
        .map_err(|error| pve_call_failed("delete the gateway container", error))?;
    run_task(ctx.pve.as_ref(), checkpoint, upid, deadline).await
}

/// Whether a reconcile of gateway `id` may still be running in another job.
///
/// The race: a reconcile passes [`ensure_wanted`], then a delete commits the
/// marker, finds no container (the create request has not landed yet) and
/// releases the VMID; the create then lands on a free VMID and nothing owns
/// the container. Call this only after the deletion marker is committed:
///
/// - A gateway reconcile runs only under a job leased for the gateway
///   (`jobs.resource_id`), and the engine leases at most one job per
///   resource. A run that holds such a lease now may be past its marker
///   check, so delete waits for it to end before it looks for the container.
/// - A run claimed after this check loads the resource with the committed
///   marker, so the engine runs delete for it, never reconcile.
///
/// When delete itself runs under the gateway's own job, that lease is ours
/// and no other gateway job can be leased. Only a recursive delete, which runs
/// under the parent VPC's lease, can overlap a gateway reconcile. So a leased
/// gateway job counts only while the parent also holds a lease. If a VPC
/// reconcile happens to run beside the gateway's own delete, the delete just
/// waits for it.
pub(crate) async fn reconcile_running(
    pool: &PgPool,
    id: Uuid,
    parent: Option<Uuid>,
) -> Result<bool, UserError> {
    let Some(parent) = parent else {
        return Ok(false);
    };
    sqlx::query_scalar(
        "select exists (
                    select 1 from jobs where resource_id = $1
                    and lease_owner is not null and lease_expires_at > clock_timestamp())
                and exists (
                    select 1 from jobs where resource_id = $2
                    and lease_owner is not null and lease_expires_at > clock_timestamp())",
    )
    .bind(id)
    .bind(parent)
    .fetch_one(pool)
    .await
    .map_err(database_error)
}

/// One leg per subnet at `.2`; only the first leg has a default gateway.
fn legs(subnets: &[(String, Ipv4Net)]) -> Vec<LxcNet> {
    subnets
        .iter()
        .enumerate()
        .map(|(i, (vnet, cidr))| {
            let address = format!("{}/24", gateway_leg_address(*cidr));
            let mut net = LxcNet::new(vnet.as_str());
            if i == 0 {
                let router = Ipv4Addr::from(u32::from(cidr.network()) + 1);
                net = net.address(address, router.to_string());
            } else {
                net.ip = Some(address);
            }
            net.mtu(VPC_MTU).firewall()
        })
        .collect()
}

/// The VPC's SDN zone and its live subnets in address order.
async fn load_subnets(
    pool: &PgPool,
    id: Uuid,
) -> Result<(String, Vec<(String, Ipv4Net)>), UserError> {
    let (vpc_id, zone): (Uuid, String) = sqlx::query_as(
        "select g.vpc_id, v.sdn_zone from vpc_gateways g join vpcs v on v.id = g.vpc_id
         where g.id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .map_err(database_error)?;
    let rows: Vec<(String, IpNet)> = sqlx::query_as(
        "select s.vnet_id, s.cidr from subnets s join resources r on r.id = s.id
         where s.vpc_id = $1 and r.deleting_at is null order by s.cidr",
    )
    .bind(vpc_id)
    .fetch_all(pool)
    .await
    .map_err(database_error)?;
    let mut subnets = Vec::with_capacity(rows.len());
    for (vnet, cidr) in rows {
        let IpNet::V4(cidr) = cidr else {
            return Err(database_error(format!("subnet {vnet} is not IPv4")));
        };
        subnets.push((vnet, cidr));
    }
    Ok((zone, subnets))
}

/// Re-reads the deletion marker just before a create or start, so a
/// reconcile that raced a delete does not bring the container back.
async fn ensure_wanted(pool: &PgPool, id: Uuid) -> Result<(), Outcome> {
    let live: Option<bool> =
        sqlx::query_scalar("select deleting_at is null from resources where id = $1")
            .bind(id)
            .fetch_optional(pool)
            .await
            .map_err(|error| Outcome::Failed(database_error(error)))?;
    if live == Some(true) {
        Ok(())
    } else {
        Err(Outcome::Wait(
            "gateway deletion is in progress".into(),
            Duration::from_secs(5),
        ))
    }
}

async fn no_default_storage(pool: &PgPool, host_id: Uuid) -> Outcome {
    let name: String = match sqlx::query_scalar("select name from hosts where id = $1")
        .bind(host_id)
        .fetch_one(pool)
        .await
    {
        Ok(name) => name,
        Err(error) => return Outcome::Failed(database_error(error)),
    };
    Outcome::Failed(UserError::new(
        format!("no default storage class on host {name}"),
        Some("set a default storage class".into()),
    ))
}

/// The container's status. It was just found, so a guard refusal means it
/// went away in between (a concurrent delete): re-check on the next run.
async fn container_state(ctx: &GatewayCtx, vmid: u32) -> Result<VmStatus, Outcome> {
    match ctx.pve.lxc_status(vmid).await {
        Ok(state) => Ok(state),
        Err(PveError::Guard(GuardViolation::NotInPool { .. })) => Err(Outcome::Wait(
            "gateway container disappeared".into(),
            Duration::from_secs(5),
        )),
        Err(error) => Err(pve_call_failed("read the gateway container status", error)),
    }
}

fn locked(lock: &str) -> Outcome {
    Outcome::Wait(
        format!("gateway container is locked ({lock})").into(),
        Duration::from_secs(5),
    )
}
