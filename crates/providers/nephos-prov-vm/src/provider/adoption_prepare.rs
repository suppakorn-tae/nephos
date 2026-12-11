//! Reserve, clone and configure the stopped copy of an admitted adoption.

use pve_client::{
    AdoptionCloneRequest, AdoptionCopyIdentity, AdoptionNetwork, AdoptionSourceIdentity,
};
use sqlx::{PgConnection, Postgres, Transaction};
use std::ops::ControlFlow;

use super::*;

pub(super) const SUBMITTING: &str = "adoption-clone-submitting";

#[derive(sqlx::FromRow)]
struct PendingCopy {
    vm_id: Uuid,
    vmid: i32,
    source_vmid: i32,
    source_identity: Option<String>,
    name: String,
    subnet_id: Uuid,
    vnet: String,
    mac: String,
    reserved: bool,
    upid: Option<String>,
    copy_smbios_uuid: Option<String>,
    copy_vmgenid: Option<String>,
    status: String,
    decision: Option<String>,
}

impl VmProvider {
    /// Drive the selected adoption path without running ordinary VM cleanup on failure.
    pub async fn adoption_step(
        ctx: &VmCtx,
        id: Uuid,
        finish: bool,
    ) -> ControlFlow<Transaction<'static, Postgres>, Outcome> {
        let result = if finish {
            Self::finish_adoption_step(ctx, id).await
        } else {
            Self::prepare_adoption(ctx, id)
                .await
                .map(ControlFlow::Continue)
        };
        result.unwrap_or_else(|error| {
            tracing::warn!(adoption_id = %id, %error, "adoption step failed");
            let (reason, hint) = user_message(&error);
            ControlFlow::Continue(Outcome::Failed(nephos_core::provider::UserError::new(
                reason, hint,
            )))
        })
    }

    /// Advance one checkpoint of an admitted full-clone adoption.
    pub async fn prepare_adoption(ctx: &VmCtx, adoption_id: Uuid) -> Result<Outcome> {
        let mut tx = ctx.pool.begin().await?;
        let copy = load(&mut tx, adoption_id).await?;
        if !matches!(copy.status.as_str(), "copying" | "awaiting_confirm")
            || copy.decision.is_some()
        {
            return Err(invalid("adoption is no longer preparing"));
        }
        let req = copy.request(adoption_id)?;
        ctx.pve
            .guard()
            .check_vmid(req.new_vmid)
            .map_err(pve_client::Error::from)?;
        let identity = copy.identity()?;
        if copy.status == "awaiting_confirm" {
            if identity.is_none()
                || !copy.reserved
                || copy
                    .upid
                    .as_deref()
                    .and_then(|task| Upid::parse(task).ok())
                    .is_none()
            {
                return Err(invalid("prepared adoption is missing its copy checkpoint"));
            }
            return Ok(Outcome::Done);
        }
        let Some(task) = copy.upid.as_deref() else {
            if identity.is_some() {
                return Err(invalid("copy identity exists without a clone task"));
            }
            ctx.pve.check_adoption_devices(&req).await?;
            if !copy.reserved {
                // IPAM takes its own transaction and follows host-before-VM lock ordering.
                tx.commit().await?;
                crate::gateway_bump::allocate_and_bump(&ctx.pool, copy.vm_id, copy.subnet_id)
                    .await?;
                return Ok(progress(0, "reserve"));
            }

            // Admission may have reserved the address before the gateway saw it.
            nephos_store::gateways::bump_for_subnet(&mut *tx, copy.subnet_id).await?;
            // Never submit another clone if the first response or its checkpoint is lost.
            set_task(&mut tx, copy.vm_id, SUBMITTING).await?;
            tx.commit().await?;

            let mut tx = ctx.pool.begin().await?;
            let current = load(&mut tx, adoption_id).await?;
            if current.status != "copying"
                || current.decision.is_some()
                || current.upid.as_deref() != Some(SUBMITTING)
                || current.request(adoption_id)?.new_vmid != req.new_vmid
            {
                return Err(invalid("adoption changed before clone submission"));
            }
            let upid = ctx.pve.clone_adoption_source(&req).await?;
            set_task(&mut tx, copy.vm_id, upid.as_str()).await?;
            tx.commit().await?;
            return Ok(wait("the adoption clone was submitted", TASK_WAIT_AFTER));
        };

        if task == SUBMITTING {
            return Err(invalid(
                "clone submission has no recorded task; inspect it before retrying",
            ));
        }
        if !copy.reserved {
            return Err(invalid("copy task exists without a DHCP reservation"));
        }
        let upid = Upid::parse(task)?;
        let Some(identity) = identity else {
            match ctx.pve.wait_task(&upid, Duration::ZERO).await {
                Ok(()) => {}
                Err(pve_client::Error::TaskTimeout { .. }) => {
                    return Ok(wait(
                        "the adoption clone task is still running",
                        TASK_WAIT_AFTER,
                    ));
                }
                Err(error) => return Err(error.into()),
            }
            let observed = ctx.pve.observe_adoption_copy(&req, &upid).await?;
            sqlx::query(
                "update adoptions set copy_smbios_uuid = $2, copy_vmgenid = $3 where id = $1",
            )
            .bind(adoption_id)
            .bind(observed.smbios_uuid.to_string())
            .bind(observed.vmgenid.to_string())
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(progress(1, "full_clone"));
        };

        let network = AdoptionNetwork {
            name: &copy.name,
            vnet: &copy.vnet,
            mac: &copy.mac,
        };
        if !ctx
            .pve
            .configure_adoption_copy(&req, &upid, &identity, &network)
            .await?
        {
            return Err(invalid("prepared copy is missing its adoption marker"));
        }
        sqlx::query("update adoptions set status = 'awaiting_confirm' where id = $1")
            .bind(adoption_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("update virtual_machines set power_state = 'stopped', desired_power = 'stopped' where id = $1")
            .bind(copy.vm_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(progress(2, "configure"))
    }
}

async fn load(conn: &mut PgConnection, adoption_id: Uuid) -> Result<PendingCopy> {
    sqlx::query_as(
        "select v.id as vm_id, v.vmid, a.source_vmid, a.source_identity, r.name, v.subnet_id,
                s.vnet_id as vnet, v.mac_address::text as mac, v.private_ip is not null as reserved,
                v.pve_task_upid as upid, a.copy_smbios_uuid, a.copy_vmgenid, a.status::text, a.decision
         from adoptions a
         join virtual_machines v on v.id = a.vm_id
         join resources r on r.id = v.id and r.project_id = a.project_id
         join subnets s on s.id = v.subnet_id
         join resources sr on sr.id = s.id and sr.project_id = a.project_id and sr.phase = 'ready'
         where a.id = $1 and a.method = 'full_clone' and v.image_build_id is null
         for update of a",
    )
    .bind(adoption_id)
    .fetch_optional(conn)
    .await?
    .ok_or_else(|| invalid("no pending copy with a usable subnet"))
}

async fn set_task(conn: &mut PgConnection, vm_id: Uuid, upid: &str) -> Result<()> {
    sqlx::query("update virtual_machines set pve_task_upid = $2 where id = $1")
        .bind(vm_id)
        .bind(upid)
        .execute(conn)
        .await?;
    Ok(())
}

impl PendingCopy {
    fn request(&self, adoption_id: Uuid) -> Result<AdoptionCloneRequest> {
        Ok(AdoptionCloneRequest {
            adoption_id,
            source_vmid: adoption_vmid(self.source_vmid)?,
            source_identity: source_identity(self.source_identity.as_deref())?,
            new_vmid: adoption_vmid(self.vmid)?,
            name: format!("adoption-{adoption_id}"),
        })
    }

    fn identity(&self) -> Result<Option<AdoptionCopyIdentity>> {
        copy_identity(
            self.copy_smbios_uuid.as_deref(),
            self.copy_vmgenid.as_deref(),
        )
    }
}

pub(super) fn adoption_vmid(value: i32) -> Result<u32> {
    u32::try_from(value).map_err(|_| invalid("invalid adoption VMID"))
}

pub(super) fn source_identity(value: Option<&str>) -> Result<AdoptionSourceIdentity> {
    let (uuid, digest) = value
        .and_then(|value| value.split_once(':'))
        .ok_or_else(|| invalid("source identity is missing or invalid"))?;
    if digest.len() != 40 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid("source identity has an invalid digest"));
    }
    Ok(AdoptionSourceIdentity {
        smbios_uuid: parse_uuid(uuid)?,
        config_digest: digest.to_ascii_lowercase(),
    })
}

pub(super) fn copy_identity(
    uuid: Option<&str>,
    genid: Option<&str>,
) -> Result<Option<AdoptionCopyIdentity>> {
    match (uuid, genid) {
        (None, None) => Ok(None),
        (Some(uuid), Some(genid)) => Ok(Some(AdoptionCopyIdentity {
            smbios_uuid: parse_uuid(uuid)?,
            vmgenid: parse_uuid(genid)?,
        })),
        _ => Err(invalid("copy identity is incomplete")),
    }
}

fn parse_uuid(value: &str) -> Result<Uuid> {
    Uuid::parse_str(value)
        .ok()
        .filter(|id| !id.is_nil())
        .ok_or_else(|| invalid("adoption contains an invalid UUID"))
}

pub(super) fn invalid(value: &str) -> Error {
    Error::BadRowValue {
        column: "adoptions",
        value: value.into(),
    }
}

fn progress(seq: u32, name: &'static str) -> Outcome {
    Outcome::Progress(Step {
        seq,
        name,
        outcome: StepOutcome::Ok,
    })
}
