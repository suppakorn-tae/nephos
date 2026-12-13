//! Reconciles security groups and their peer sets through the guarded Proxmox client.

use std::time::Duration;

use async_trait::async_trait;
use nephos_core::kinds::Kind;
use nephos_core::provider::{Outcome, Provider, UserError, ValidationFailure};
use nephos_core::resource::Resource;
use pve_client::{OwnershipEvidence, PveClient};
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

mod firewall;
pub mod peers;
mod snapshot;

#[cfg(test)]
mod tests;

/// Services used by the security group provider.
#[derive(Clone)]
pub struct SecgroupCtx {
    pub pool: PgPool,
    pub pve: PveClient,
}

/// Reconciles the security group subtype and its ordered rules.
pub struct SecgroupProvider;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("security group snapshot: {0}")]
    Snapshot(#[from] sqlx::Error),
    #[error("security group firewall: {0}")]
    Firewall(#[from] pve_client::Error),
    #[error("{0}")]
    Invalid(&'static str),
    #[error("waiting for Virtual Machines to detach the security group")]
    Attached,
}

// A peer set is shared by multiple owners. Serialize their Proxmox reads and
// writes with peer deletion and periodic membership refresh across workers.
async fn lock(pool: &PgPool) -> Result<Transaction<'_, Postgres>, Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("select pg_advisory_xact_lock(hashtextextended('nephos-secgroup-firewall', 0))")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

impl SecgroupCtx {
    async fn apply(&self, id: Uuid) -> Result<(), Error> {
        let mut tx = lock(&self.pool).await?;
        let Some((group, project)) = snapshot::group(&mut tx, id, false).await? else {
            // Deletion may have superseded the job while it waited for the lock.
            return Ok(());
        };
        let rows = snapshot::rules(&mut tx, id).await?;
        let peers = snapshot::addresses(&mut tx, Some(project)).await?;
        let (rules, sets) = firewall::plan(rows, &peers)?;
        for (peer, addresses) in sets {
            firewall::sync_set(&self.pve, peer, addresses).await?;
        }
        // The live row is the durable allocation evidence: it derives the
        // group name, so an empty legacy group at that name is ours to claim.
        firewall::apply_rules(
            &self.pve,
            id,
            &group,
            &rules,
            OwnershipEvidence::new(id, &group),
        )
        .await
    }

    async fn remove(&self, id: Uuid) -> Result<(), Error> {
        let mut tx = lock(&self.pool).await?;
        let Some((group, project)) = snapshot::group(&mut tx, id, true).await? else {
            return Ok(());
        };
        let attached: bool = sqlx::query_scalar(
            "select exists (select 1 from vm_security_groups where security_group_id = $1)
                 or exists (select 1 from resource_conditions c join virtual_machines vm on vm.id = c.resource_id
                            where c.type = 'FirewallRuleCreatePending' and c.reason = 'vm-sg-' || $1::uuid::text)
                 or exists (select 1 from resource_conditions c join virtual_machines vm on vm.id = c.resource_id
                            where c.type = 'FirewallRuleDeletePending' and c.reason = 'vm-sg-' || $1::uuid::text)",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        if attached {
            return Err(Error::Attached);
        }
        // A committed detach removes the DB association before the VM worker
        // removes its rule. Wait for the live reference to disappear on any
        // managed Virtual Machine as well: a reference on another project's VM
        // must not be missed.
        let vmids: Vec<i32> = sqlx::query_scalar("select vmid from virtual_machines")
            .fetch_all(&mut *tx)
            .await?;
        for vmid in vmids {
            let vmid = u32::try_from(vmid).map_err(|_| Error::Invalid("invalid VMID"))?;
            let rules = match self.pve.vm_firewall_rules(vmid).await {
                Ok(rules) => rules,
                Err(pve_client::Error::Guard(pve_client::GuardViolation::NotInPool { .. })) => {
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            if rules.iter().any(|rule| {
                rule.fields.get("type").is_some_and(|kind| kind == "group")
                    && rule.fields.get("action") == Some(&group)
            }) {
                return Err(Error::Attached);
            }
        }
        let owners = snapshot::project_groups(&mut tx, project, id).await?;
        firewall::remove_group(
            &self.pve,
            id,
            &group,
            &owners,
            OwnershipEvidence::new(id, &group),
        )
        .await
    }

    /// Refresh live, referenced peer sets even when no rule owner's spec changed.
    pub async fn refresh_membership(&self) -> Result<(), Error> {
        let mut tx = lock(&self.pool).await?;
        let peers = snapshot::addresses(&mut tx, None).await?;
        for (id, addresses) in peers {
            if let Err(error) = firewall::sync_set(&self.pve, id, &addresses).await {
                tracing::warn!(%error, peer_group = %id, "security group peer set refresh failed");
            }
        }
        Ok(())
    }
}

fn outcome(result: Result<(), Error>) -> Outcome {
    match result {
        Ok(()) => Outcome::Done,
        Err(error @ Error::Invalid(_)) => Outcome::Failed(UserError::new(error.to_string(), None)),
        // A group at the name that is not this resource's will never fix
        // itself: surface the conflict instead of retrying.
        Err(
            error @ Error::Firewall(pve_client::Error::Guard(
                pve_client::GuardViolation::NotOwned { .. },
            )),
        ) => Outcome::Failed(UserError::new(error.to_string(), None)),
        Err(error @ Error::Attached) => {
            Outcome::Wait(error.to_string().into(), Duration::from_secs(5))
        }
        Err(error) => {
            tracing::warn!(%error, "security group reconciliation will retry");
            Outcome::Wait(
                "security group firewall reconciliation pending".into(),
                Duration::from_secs(5),
            )
        }
    }
}

#[async_trait]
impl Provider for SecgroupProvider {
    const KIND: &'static str = Kind::Secgroup.as_str();

    type Spec = Value;
    type Status = Value;
    type Ctx = SecgroupCtx;

    async fn validate(
        &self,
        _ctx: &Self::Ctx,
        _new: &Value,
        _old: Option<&Value>,
    ) -> Result<(), ValidationFailure> {
        // The API validates and stores the authoritative subtype rows.
        Ok(())
    }

    async fn reconcile(&self, ctx: &Self::Ctx, resource: &mut Resource<Value, Value>) -> Outcome {
        outcome(ctx.apply(resource.id.as_uuid()).await)
    }

    async fn delete(&self, ctx: &Self::Ctx, resource: &mut Resource<Value, Value>) -> Outcome {
        outcome(ctx.remove(resource.id.as_uuid()).await)
    }
}
