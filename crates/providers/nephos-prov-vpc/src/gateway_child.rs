//! The gateway child of a VPC (NET-11, ARC-08): once the SDN zone is
//! applied, every VPC gets its gateway as a child resource, and the engine
//! reconciles it through the job enqueued here.

use nephos_core::error::{Error, Result};
use nephos_core::operation::StepOutcome;
use nephos_core::provider::{Outcome, Step, UserError};
use nephos_core::resource::Resource;
use nephos_engine::queue::{NewJob, Queue};
use uuid::Uuid;

use crate::{VpcCtx, VpcSpec, VpcStatus};

/// The step after the SDN apply: ensure the VPC's gateway child, then let
/// the next call settle (`Done`). A resume whose status already records the
/// gateway id skips the step (ARC-03). A VPC that has its gateway first
/// follows the host inventory ([`crate::exit_sync::sync`], #1025).
pub(crate) async fn finish_ready(ctx: &VpcCtx, r: &mut Resource<VpcSpec, VpcStatus>) -> Outcome {
    if r.status.gateway_id.is_some() {
        if let Some(outcome) = crate::exit_sync::sync(ctx, r).await {
            return outcome;
        }
        return crate::tunnel::reconcile(ctx, r).await;
    }
    match ensure_gateway(ctx, r).await {
        Ok(_) => Outcome::Progress(Step {
            seq: 3,
            name: "ensure-gateway",
            outcome: StepOutcome::Ok,
        }),
        Err(e) => Outcome::Failed(UserError::new(
            format!("failed to ensure the gateway child: {e}"),
            Some("check the database and try again".to_owned()),
        )),
    }
}

/// Ensures the VPC's gateway child (NET-11): the `resources` row and the
/// `vpc_gateways` row in one transaction, then the gateway's reconcile job.
///
/// The id is stable: the row this VPC already owns is adopted, and a fresh
/// UUIDv7 (AD-09) is minted only when there is none. Idempotent (ARC-03):
/// the conflict-tolerant inserts and the job's dedupe key make a retry a
/// no-op that returns the same id. The caller records the id in
/// `status.gateway_id` so a resume skips the step.
pub(crate) async fn ensure_gateway(
    ctx: &VpcCtx,
    r: &mut Resource<VpcSpec, VpcStatus>,
) -> Result<Uuid> {
    let Some(pool) = &ctx.pool else {
        return Err(Error::InvalidId("no database pool configured".to_owned()));
    };
    let db_err = |e: sqlx::Error| Error::InvalidId(format!("sqlx error: {e}"));
    let vpc = r.id.as_uuid();
    let Some(zone) = r.status.sdn_zone.as_deref() else {
        return Err(Error::InvalidId(
            "the VPC has no SDN zone yet, cannot name its gateway".to_owned(),
        ));
    };
    let name = format!("gw-{zone}");

    // A stable id: adopt the gateway row this VPC already owns, and mint a
    // new one only when there is none.
    let existing: Option<Uuid> =
        sqlx::query_scalar("select id from vpc_gateways where vpc_id = $1")
            .bind(vpc)
            .fetch_optional(pool)
            .await
            .map_err(db_err)?;
    let id = existing.unwrap_or_else(Uuid::now_v7);

    // One transaction: the child resource row, then the subtype row that
    // hangs off it (`vpc_gateways(id, kind)` -> `resources(id, kind)`).
    // Both inserts are conflict-tolerant: a raced or repeated run changes
    // nothing (ARC-03).
    let mut tx = pool.begin().await.map_err(db_err)?;
    sqlx::query(
        "insert into resources (id, project_id, kind, name, parent_id)
         values ($1, $2, 'gateway', $3, $4) on conflict do nothing",
    )
    .bind(id)
    .bind(r.project_id.as_uuid())
    .bind(&name)
    .bind(vpc)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    sqlx::query(
        "insert into vpc_gateways (id, vpc_id) values ($1, $2) on conflict (vpc_id) do nothing",
    )
    .bind(id)
    .bind(vpc)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;

    // Enqueue the reconcile job exactly as `create_default_resources` does:
    // the dedupe key `reconcile:gateway:{id}` keeps a retry from queueing
    // the same work twice (ARC-03).
    Queue::new(pool)
        .enqueue(&NewJob::new("reconcile", format!("reconcile:gateway:{id}")).for_resource(id))
        .await
        .map_err(|e| Error::InvalidId(format!("failed to enqueue the gateway job: {e}")))?;

    r.status.gateway_id = Some(id);
    Ok(id)
}
