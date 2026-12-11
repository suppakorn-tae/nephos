//! Hand attached data disks to the volume provider before destroying a VM.

use nephos_prov_volume::VmDeleteVolumes;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{PowerState, Result, TASK_WAIT, VmCtx};

pub(super) async fn detach_data_volumes(
    ctx: &VmCtx,
    tx: &mut PgConnection,
    id: Uuid,
    vmid: u32,
    guest_exists: bool,
) -> Result<VmDeleteVolumes> {
    let volumes = VmDeleteVolumes::load(tx, id, vmid).await?;
    if guest_exists {
        let status = ctx.pve.vm_status(vmid).await?;
        if status.power() == PowerState::Running
            && let Some(upid) = ctx.pve.stop_vm(vmid).await?
        {
            ctx.pve.wait_task(&upid, TASK_WAIT).await?;
        }
        volumes.detach(&ctx.pve, vmid).await?;
    }
    Ok(volumes)
}
