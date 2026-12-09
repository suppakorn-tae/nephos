//! Bumps the gateway host's config version when a VM's address changes.

use sqlx::PgPool;
use tracing::warn;
use uuid::Uuid;

/// Bumps the config version of the host running this subnet's VPC gateway,
/// so its agent pulls the new dnsmasq config within one poll (AD-06). Call
/// it only when the address actually changed. A bump error is a warning
/// only: it never fails the VM.
pub(crate) async fn bump_gateway(pool: &PgPool, subnet_id: Uuid) {
    if let Err(e) = nephos_store::gateways::bump_for_subnet(pool, subnet_id).await {
        warn!(error = %e, %subnet_id, "gateway host config bump failed");
    }
}
