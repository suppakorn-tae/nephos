//! Project lifecycle: default VPC + subnet on create; on delete, provider
//! teardown of every resource, then a finalize job.
//!
//! Project is not (yet) part of the closed [`Kind`](nephos_core::kinds::Kind)
//! set, so its lifecycle is managed here instead of through a provider. On
//! delete, [`request_delete`] asks the engine to delete every top-level
//! resource through its provider (children first, ARC-08), and the finalize
//! job runs [`cascade_delete_project`] once none is left (all idempotent).

use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

mod cascade;
mod defaults;
mod error;
mod teardown;
pub use self::cascade::cascade_delete_project;
use self::defaults::find_or_create_default;
pub use self::defaults::{subnet_spec, vpc_spec};
pub use self::error::{Error, Result};
pub use self::teardown::*;

/// Name of the project's first (default) VPC.
const DEFAULT_VPC_NAME: &str = "default-vpc";
/// Name of the project's first (default) subnet.
const DEFAULT_SUBNET_NAME: &str = "default-subnet";

/// Creates or adopts the default VPC and its subnet and queues reconciliation.
/// The project lock keeps both resources and jobs on the same side of teardown.
pub async fn create_default_resources(
    pool: &PgPool,
    queue: &crate::queue::Queue,
    project_id: Uuid,
    now: OffsetDateTime,
) -> Result<(Uuid, Uuid)> {
    let mut tx = pool.begin().await?;
    nephos_store::projects::lock_for_resource_write(&mut tx, project_id).await?;
    let vpc_id = find_or_create_default(
        &mut tx,
        project_id,
        "vpc",
        DEFAULT_VPC_NAME,
        None,
        &vpc_spec(DEFAULT_VPC_NAME),
        now,
    )
    .await?;
    let subnet_id = find_or_create_default(
        &mut tx,
        project_id,
        "subnet",
        DEFAULT_SUBNET_NAME,
        Some(vpc_id),
        &subnet_spec(vpc_id, true, None, None),
        now,
    )
    .await?;

    // Both reconcile jobs go through the queue's own insert, in this
    // transaction: they commit, are adopted or roll back with the resources.
    let vpc_job = crate::queue::NewJob::new("reconcile", format!("reconcile:vpc:{vpc_id}"))
        .for_resource(vpc_id);
    queue.enqueue_in(&mut tx, &vpc_job).await?;
    let subnet_job =
        crate::queue::NewJob::new("reconcile", format!("reconcile:subnet:{subnet_id}"))
            .for_resource(subnet_id);
    queue.enqueue_in(&mut tx, &subnet_job).await?;
    tx.commit().await?;
    Ok((vpc_id, subnet_id))
}

#[cfg(test)]
mod spec_tests;
#[cfg(test)]
mod tests;
