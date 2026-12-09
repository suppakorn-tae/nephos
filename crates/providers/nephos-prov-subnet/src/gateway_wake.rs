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

    let key = format!("reconcile:gateway:{id}");
    let job = NewJob::new("reconcile", key.clone()).for_resource(id);
    let enqueued = match Queue::new(pool).enqueue(&job).await {
        Ok(enqueued) => enqueued,
        Err(error) => {
            tracing::warn!(%error, %vpc_id, gateway_id = %id, "could not wake gateway for subnet change");
            return;
        }
    };
    if enqueued.created {
        return;
    }
    // A waiting job already exists: run it now. A leased job is left alone,
    // the running reconcile reads the subnets itself.
    let woken = sqlx::query(
        "update jobs set run_after = now() \
         where dedupe_key = $1 and lease_owner is null and run_after > now()",
    )
    .bind(&key)
    .execute(pool)
    .await;
    if let Err(error) = woken {
        tracing::warn!(%error, %vpc_id, gateway_id = %id, "could not wake gateway for subnet change");
    }
}
