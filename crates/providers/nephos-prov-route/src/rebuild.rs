//! Rebuild a VPC tunnel's ingress from its stored routes.

use cf_client::Ingress;
use uuid::Uuid;

use crate::{Cloudflare, RouteCtx, RouteError, apply_vpc};

/// Repair a VPC's tunnel; returns false while its tunnel or an address is pending.
/// Errors leave the tunnel unchanged when its identity or snapshot cannot be verified.
pub async fn rebuild_vpc(ctx: &RouteCtx, vpc: Uuid) -> Result<bool, RebuildError> {
    apply_vpc(ctx, vpc, None).await.map_err(|_| RebuildError)
}

/// The stored state or Cloudflare configuration could not be safely reconciled.
#[derive(Debug, thiserror::Error)]
#[error("failed to rebuild VPC tunnel ingress")]
pub struct RebuildError;

pub(crate) async fn sync_ingress(
    client: &impl Cloudflare,
    account: &str,
    tunnel: &str,
    rules: &[Ingress],
) -> Result<(), RouteError> {
    if !client.ingress_matches(account, tunnel, rules).await? {
        client.ingress(account, tunnel, rules).await?;
    }
    Ok(())
}
