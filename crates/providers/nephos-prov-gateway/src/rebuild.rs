//! Rebuilding a built gateway on the newest template (UPD-07): the existing
//! container is destroyed with the teardown proofs, then the normal create path
//! builds it again on the same host and VMID.

use std::time::Instant;

use nephos_core::provider::Outcome;
use nephos_core::resource::Resource;

use crate::{GatewayCtx, GatewaySpec, GatewayStatus, creation, follow, teardown};

/// Starts the rebuild requested by `spec.rebuild`, or notes one under way.
///
/// `idle` says no other work holds the container (no destroy or create in
/// flight). Every step is safe to run twice: the destroy checkpoints in
/// `status.removals` tell a later run that it is resuming, and the template is
/// forgotten whenever a destroy is known, so a crash anywhere resumes.
/// `status.rebuilt` is answered by `follow::watching`, once the new container
/// runs and is configured.
pub(crate) async fn begin(
    ctx: &GatewayCtx,
    r: &mut Resource<GatewaySpec, GatewayStatus>,
    node: &str,
    idle: bool,
    deadline: Instant,
) -> Result<(), Outcome> {
    let id = r.id.as_uuid();
    let wanted = r.spec.rebuild;
    let status = &mut r.status;
    let Some(vmid) = status.ct_vmid.filter(|_| status.rebuilt < wanted) else {
        return Ok(());
    };
    if teardown::has_destroy(status, vmid) {
        forget_built(status);
        return Ok(());
    }
    if !idle || !status.created || status.task.is_some() || creation::pending(status, vmid) {
        return Ok(());
    }
    let newest = follow::newest_appliance(ctx, status, node).await?;
    if status.template.as_deref() == Some(newest.as_str()) {
        // `follow::watching` answers the request once the container runs.
        tracing::info!(%vmid, "gateway already runs the newest template");
        return Ok(());
    }
    tracing::info!(%vmid, "rebuilding the gateway on the newest template");
    let destroyed = follow::clear_leftover(ctx, id, status, vmid, None, deadline).await;
    // Forget the old build only once a destroy is recorded: until then a
    // failed first attempt leaves a gateway that simply starts again.
    if teardown::has_destroy(status, vmid) {
        forget_built(status);
    }
    destroyed
}

/// The container is gone or going: the create path picks the template again
/// and tells the host agent about the new container.
fn forget_built(status: &mut GatewayStatus) {
    status.template = None;
    status.created = false;
    status.config_bumped_generation = None;
}
