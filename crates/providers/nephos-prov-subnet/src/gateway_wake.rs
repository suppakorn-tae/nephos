//! Best-effort gateway reconciliation after a subnet changes.

use nephos_core::ids::ResourceId;
use nephos_engine::queue::DEFAULT_CHANNEL;
use sqlx::{PgConnection, PgPool};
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

    if let Err(error) = schedule_gateway(pool, id).await {
        tracing::warn!(%error, %vpc_id, gateway_id = %id, "could not wake gateway for subnet change");
    }
}

async fn schedule_gateway(pool: &PgPool, gateway_id: Uuid) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    // Upsert and hold the job row through the operation swap. If settlement
    // deletes the job first, the insert still queues the wake.
    let (job_id, leased, previous_operation): (Uuid, bool, Option<Uuid>) = sqlx::query_as(
        "insert into jobs (job_type, dedupe_key, resource_id)
         values ('reconcile', $1, $2)
         on conflict (dedupe_key) do update
         set run_after = case when jobs.lease_owner is null
                              then least(jobs.run_after, clock_timestamp())
                              else jobs.run_after end
         returning id, lease_owner is not null, operation_id",
    )
    .bind(format!("reconcile:gateway:{gateway_id}"))
    .bind(gateway_id)
    .fetch_one(&mut *tx)
    .await?;
    if leased {
        swap_operation(&mut tx, gateway_id, job_id, previous_operation).await?;
    } else {
        sqlx::query("select pg_notify($1, '')")
            .bind(DEFAULT_CHANNEL)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await
}

async fn swap_operation(
    conn: &mut PgConnection,
    gateway_id: Uuid,
    job_id: Uuid,
    previous_operation: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    // The queue compares this ID with the one it claimed, including after
    // Wait. The foreign key requires a real operation for the rerun.
    let operation_id: Uuid = sqlx::query_scalar(
        "insert into operations
             (project_id, resource_id, resource_kind, resource_name, action, target_generation)
         select project_id, id, kind, name, 'reconcile', generation
         from resources where id = $1
         returning id",
    )
    .bind(gateway_id)
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query("update jobs set operation_id = $1 where id = $2")
        .bind(operation_id)
        .bind(job_id)
        .execute(&mut *conn)
        .await?;

    if let Some(previous) = previous_operation {
        // Repeated wakes replace a pending operation. A running or waiting
        // operation still owns the current attempt or its scheduled wait.
        sqlx::query(
            "delete from operations where id = $1 and resource_id = $2
             and action = 'reconcile' and status = 'queued'
             and not exists (select 1 from jobs where operation_id = $1)",
        )
        .bind(previous)
        .bind(gateway_id)
        .execute(conn)
        .await?;
    }
    Ok(())
}
