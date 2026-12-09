//! Best-effort gateway reconciliation after a subnet changes.

use nephos_core::ids::ResourceId;
use nephos_engine::queue::{NewJob, Queue};
use sqlx::PgPool;
use uuid::Uuid;

pub(super) async fn wake_gateway(pool: &PgPool, vpc_id: ResourceId) {
    let gateway = sqlx::query_scalar::<_, Uuid>("select id from vpc_gateways where vpc_id = $1")
        .bind(vpc_id.as_uuid())
        .fetch_optional(pool)
        .await;
    let id = match gateway {
        Ok(Some(id)) => id,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(%error, %vpc_id, "could not find gateway for subnet change");
            return;
        }
    };

    let job = NewJob::new("reconcile", format!("reconcile:gateway:{id}")).for_resource(id);
    if let Err(error) = Queue::new(pool).enqueue(&job).await {
        tracing::warn!(%error, %vpc_id, gateway_id = %id, "could not wake gateway for subnet change");
    }
}
