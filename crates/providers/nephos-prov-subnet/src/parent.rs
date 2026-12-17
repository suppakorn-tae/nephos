//! Waiting for the parent VPC: a subnet never fails because its VPC is still provisioning.

use crate::*;

/// What a subnet needs from its parent VPC before it can allocate.
#[derive(sqlx::FromRow)]
struct ParentRow {
    name: String,
    phase: String,
    deleting: bool,
    error_reason: Option<String>,
    sdn_zone: Option<String>,
}

pub(crate) fn waiting_for_vpc() -> Outcome {
    Outcome::Wait(WaitReason::new("waiting for the VPC"), RETRY_AFTER)
}

impl SubnetProvider {
    /// Gate for step 1. `None` means the VPC has its `vpcs` row and SDN zone,
    /// so the subnet may allocate. A VPC that is still provisioning is a
    /// `Wait`; one that is gone, failed or being deleted is a `Failed` that
    /// names it (the subnet could never become ready).
    pub(crate) async fn check_parent(ctx: &Ctx, vpc_id: ResourceId) -> Option<Outcome> {
        let row: Option<ParentRow> = match sqlx::query_as(
            "select r.name, r.phase::text as phase, r.deleting_at is not null as deleting, \
                    r.error_reason, v.sdn_zone \
               from resources r left join vpcs v on v.id = r.id \
              where r.id = $1 and r.kind = 'vpc'",
        )
        .bind(vpc_id.as_uuid())
        .fetch_optional(&ctx.pool)
        .await
        {
            Ok(row) => row,
            Err(e) => {
                tracing::warn!(error = %e, "reading the parent VPC failed, will retry");
                return Some(waiting_for_vpc());
            }
        };
        let Some(vpc) = row else {
            return Some(Outcome::Failed(UserError::new(
                format!("the VPC {vpc_id} does not exist"),
                Some("create the subnet in an existing VPC".into()),
            )));
        };
        if vpc.deleting {
            return Some(Outcome::Failed(UserError::new(
                format!("the VPC `{}` is being deleted", vpc.name),
                Some("create the subnet in another VPC".into()),
            )));
        }
        if vpc.phase == "error" {
            let why = vpc
                .error_reason
                .unwrap_or_else(|| "unknown error".to_owned());
            return Some(Outcome::Failed(UserError::new(
                format!("the VPC `{}` failed: {why}", vpc.name),
                Some("fix or recreate the VPC, then create the subnet again".into()),
            )));
        }
        vpc.sdn_zone.is_none().then(waiting_for_vpc)
    }

    /// The SDN zone of the parent VPC (its `sdn_zone` column). A missing
    /// row or zone means the VPC is not provisioned yet: the caller waits.
    pub(crate) async fn zone_of(
        ctx: &Ctx,
        vpc_id: ResourceId,
    ) -> std::result::Result<String, Outcome> {
        match sqlx::query_scalar("select sdn_zone from vpcs where id = $1")
            .bind(vpc_id.as_uuid())
            .fetch_optional(&ctx.pool)
            .await
        {
            Ok(Some(zone)) => Ok(zone),
            Ok(None) => Err(waiting_for_vpc()),
            Err(e) => {
                tracing::warn!(error = %e, "reading the VPC zone failed, will retry");
                Err(waiting_for_vpc())
            }
        }
    }
}

/// Whether `e` is the `subnets.vpc_id` foreign key failing: the VPC row was
/// removed between the parent check and the insert.
pub(crate) fn is_vpc_fk_violation(e: &sqlx::Error) -> bool {
    e.as_database_error().is_some_and(|d| {
        d.code().as_deref() == Some("23503") && d.constraint() == Some("subnets_vpc_id_fkey")
    })
}
