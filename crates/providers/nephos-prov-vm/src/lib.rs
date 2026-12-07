//! Provider for kind `vm` (VM-01..07): create a virtual machine from an
//! image build — place it on a host, clone the template, configure it,
//! inject cloud-init, start it, wait until it is ready — and manage its
//! lifecycle: start, stop and restart as idempotent reconcile operations,
//! delete (releasing the VMID and the reserved address, keeping data volumes
//! unless `delete_with_vm` is set), and power-state/uptime sync from
//! Proxmox (VM-07, MON-02).
//!
//! The steps, in order:
//!
//! | step       | what it does                                                        |
//! |------------|---------------------------------------------------------------------|
//! | `place`    | host + storage (nephos-sched), the MAC (`mac_for`), the address     |
//! | `clone`    | full clone of the build's template, VMID and name from the row      |
//! | `configure`| vCPU, memory, CPU, hotplug, NIC on the subnet VNet, identity, disk  |
//! | `cloud-init`| `ciuser`, `sshkeys`, DHCP, nameserver, hostname, `ciupgrade` (VM-01) |
//! | `start`    | power on, power state to `booting`                                  |
//! | `ready`    | power `running` and the guest agent reports the reserved address    |
//! | `start`/`stop`/`restart` | reconcile operations driven by `desired_power` (VM-07) |
//! | `delete`   | remove the Proxmox VM, release VMID + address, keep data volumes      |
//!
//! Every step is idempotent (ARC-03): the `virtual_machines` row is the
//! source of truth between calls, the outside object is marked with the
//! resource UUID (tag `nephos-uid-<uuid>`, description `nephos-uid-<uuid>`),
//! and long tasks are checkpointed in `pve_task_upid` before being waited on.
//!
//! The API creates the `resources` and `virtual_machines` rows before the
//! engine runs this provider: it allocates the VMID
//! (`nephos_ipam::allocate_vmid`), derives the MAC ([`MacAddress::from_uuid`])
//! and writes the spec columns. This provider owns the status columns.
//!
//! Only `pve-client` talks to Proxmox (ARC-01); the guard (ISO-01/02) runs
//! inside every call.

pub mod cloudinit;
pub mod configure;
pub mod error;
pub mod lifecycle;
pub mod mac;
mod provider;
pub mod row;
pub mod spec;

pub use cloudinit::{CloudInitInput, cloud_init, cloud_init_applied, cloud_init_update};
pub use configure::{ConfigureInput, configure_diff};
pub use error::{Error, Result};
pub(crate) use lifecycle::sync_power_state;
pub use mac::MacAddress;
pub use row::VmRow;
pub use spec::{CpuType, DesiredPower, VmPowerState, VmSpec, VmStatus};

use std::time::Duration;

use async_trait::async_trait;
use nephos_core::provider::{Outcome, Provider, UserError, ValidationFailure};
use nephos_core::resource::Resource;
use nephos_store::secrets::SecretId;
use pve_client::{Config, Guard, PveClient, TlsTrust};
use sqlx::PgPool;

/// The VM provider (kind `vm`, ARC-07).
#[derive(Clone, Copy, Default, Debug)]
pub struct VmProvider;

/// The services the provider needs while working (ARC-07): the database
/// (the subtype row, the host inventory, the allocations) and the guarded
/// Proxmox client (the only thing that talks to Proxmox, ARC-01).
#[derive(Clone, Debug)]
pub struct VmCtx {
    /// The database pool.
    pub pool: PgPool,
    /// The guarded Proxmox client.
    pub pve: PveClient,
    /// How long `ready` may wait for the guest before failing (VM-04 aims
    /// for 2 minutes; this is the hard stop).
    pub ready_timeout: Duration,
}

/// The default ready window: well past the 2-minute target of VM-04.
pub const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// The `proxmox_connections` row returned by [`VmCtx::connect`]:
/// `(api_url, token_id, token_secret_id, tls_fingerprint, pool, tag, vmid_min)`.
type ProxmoxConnectionRow = (
    String,
    String,
    uuid::Uuid,
    Option<String>,
    String,
    String,
    i32,
);

/// Project quota row:
/// `(max_vcpu, used_vcpu, max_memory_mib, used_memory_mib, max_disk_gib, used_disk_gib)`.
type ProjectQuota = (Option<i64>, i64, Option<i64>, i64, Option<i64>, i64);

impl VmCtx {
    /// A context over an existing pool and client (tests, wiring).
    pub fn new(pool: PgPool, pve: PveClient) -> Self {
        Self {
            pool,
            pve,
            ready_timeout: DEFAULT_READY_TIMEOUT,
        }
    }

    /// The pool.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Builds the context from the `proxmox_connections` row and the secrets
    /// store (DB-09).
    pub async fn connect(
        pool: &PgPool,
        secrets: &nephos_store::secrets::SecretStore,
    ) -> Result<Self> {
        let row: Option<ProxmoxConnectionRow> = sqlx::query_as(
            "select api_url, token_id, token_secret_id, tls_fingerprint, pool, managed_tag, \
                     vmid_min from proxmox_connections order by id limit 1",
        )
        .fetch_optional(pool)
        .await?;
        let (api_url, token_id, secret_id, tls, pool_name, tag, vmid_min) =
            row.ok_or(Error::NoProxmoxConnection)?;
        let secret = secrets
            .get(pool, SecretId::from_uuid(secret_id))
            .await
            .map_err(|e| Error::Secret(e.to_string()))?;
        let secret = String::from_utf8(secret.expose().to_vec())
            .map_err(|_| Error::Secret("token is not UTF-8".to_owned()))?;
        let mut cfg = Config::new(&api_url, token_id, secret)?;
        if let Some(fingerprint) = tls {
            cfg.trust = TlsTrust::Fingerprint(fingerprint);
        }
        cfg.guard = Guard::new(pool_name, tag, vmid_min.max(0) as u32)?;
        Ok(Self::new(pool.clone(), PveClient::new(cfg)?))
    }
}

#[async_trait]
impl Provider for VmProvider {
    const KIND: &'static str = "vm";
    type Spec = VmSpec;
    type Status = VmStatus;
    type Ctx = VmCtx;

    async fn validate(
        &self,
        ctx: &Self::Ctx,
        new: &Self::Spec,
        old: Option<&Self::Spec>,
    ) -> std::result::Result<(), ValidationFailure> {
        self.validate_inner(ctx, new, old).await
    }

    async fn reconcile(
        &self,
        ctx: &Self::Ctx,
        r: &mut Resource<Self::Spec, Self::Status>,
    ) -> Outcome {
        match self.reconcile_inner(ctx, r).await {
            Ok(outcome) => outcome,
            Err(e) => {
                tracing::warn!(error = %e, "VM reconcile failed");
                if provider::transient(&e) {
                    // Worth a pause: the world may be back on the next try.
                    let (reason, _hint) = provider::user_message(&e);
                    return Outcome::Wait(
                        nephos_core::provider::WaitReason::new(format!("{reason}; retrying")),
                        std::time::Duration::from_secs(30),
                    );
                }
                // VM-06: free what the failed step allocated (address; a
                // half-cloned VM). The resource goes to Error with the
                // reason and hint.
                let _ = self.rollback(ctx, r).await;
                let (reason, hint) = provider::user_message(&e);
                Outcome::Failed(UserError::new(reason, hint))
            }
        }
    }

    async fn delete(&self, ctx: &Self::Ctx, r: &mut Resource<Self::Spec, Self::Status>) -> Outcome {
        match self.delete_inner(ctx, r.id.as_uuid(), r.status.vmid).await {
            Ok(()) => {
                // Freeing the address is a no-op when the engine frees the
                // allocations afterwards (the trait contract).
                let _ = nephos_ipam::release_vm_address(&ctx.pool, r.id.as_uuid()).await;
                Outcome::Done
            }
            Err(e) => {
                if provider::transient(&e) {
                    return Outcome::Wait(
                        nephos_core::provider::WaitReason::new("Proxmox is unreachable; retrying"),
                        std::time::Duration::from_secs(30),
                    );
                }
                let (reason, hint) = provider::user_message(&e);
                Outcome::Failed(UserError::new(reason, hint))
            }
        }
    }
}

impl VmProvider {
    /// The spec checks (shape, referential, project quotas). Runs in the API
    /// before anything is saved, so it reads the world but never writes.
    async fn validate_inner(
        &self,
        ctx: &VmCtx,
        new: &VmSpec,
        old: Option<&VmSpec>,
    ) -> std::result::Result<(), ValidationFailure> {
        let bad =
            |reason: &str, hint: &str| Err(ValidationFailure::new(reason, Some(hint.to_owned())));
        if !(1..=32).contains(&new.vcpu) {
            return bad(
                "vCPUs must be between 1 and 32",
                "pick a smaller size (CAP-03)",
            );
        }
        if new.memory_mib < 256 {
            return bad("memory must be at least 256 MiB", "pick a larger size");
        }
        if new.boot_disk_gib < 1 {
            return bad("the boot disk must be at least 1 GiB", "pick a larger disk");
        }
        if let Some(limit) = new.cpu_limit
            && !(1.0..=100.0).contains(&limit)
        {
            return bad(
                "the CPU limit must be between 1 and 100 percent",
                "use 100 for unlimited",
            );
        }
        if let Some(units) = new.cpu_units
            && !(1..=10_000).contains(&units)
        {
            return bad(
                "the CPU weight must be between 1 and 10000",
                "leave it unset for the default",
            );
        }
        if !valid_login_user(&new.login_user) {
            return bad(
                "the login user must start with a letter and use letters, digits, - or _",
                "at most 32 characters",
            );
        }

        // The subnet exists and belongs to the same project (VM-01).
        let sub: Option<(uuid::Uuid, uuid::Uuid)> = sqlx::query_as(
            "select s.vpc_id, r.project_id from subnets s \
             join resources r on r.id = s.id where s.id = $1",
        )
        .bind(new.subnet_id)
        .fetch_optional(ctx.pool())
        .await
        .map_err(|e| ValidationFailure::new("database error", Some(e.to_string())))?;
        let Some((_, project)) = sub else {
            return bad("the subnet does not exist", "pick another subnet");
        };
        if project != uuid::Uuid::from(new.project_id) {
            return bad(
                "the subnet belongs to another project",
                "pick a subnet of this project",
            );
        }

        // The image build exists, is offered and finished testing (IMG-09).
        let build: Option<(String, bool, bool, Option<uuid::Uuid>)> = sqlx::query_as(
            "select b.test_result::text, b.removed_at is not null, rel.offered, rel.project_id \
             from image_builds b \
             join image_releases rel on rel.id = b.release_id \
             where b.id = $1",
        )
        .bind(new.image_build_id)
        .fetch_optional(ctx.pool())
        .await
        .map_err(|e| ValidationFailure::new("database error", Some(e.to_string())))?;
        let Some((test_result, removed, offered, release_project)) = build else {
            return bad("the image does not exist", "pick another image");
        };
        if removed {
            return bad("the image was removed", "pick another image");
        }
        if !matches!(test_result.as_str(), "full" | "basic") {
            return bad(
                "the image has not finished testing",
                "pick a different image or try again later",
            );
        }
        if !offered {
            return bad("the image release is not offered", "pick another image");
        }
        if let Some(p) = release_project
            && p != uuid::Uuid::from(new.project_id)
        {
            return bad(
                "the image belongs to another project",
                "pick an image of this project",
            );
        }

        // The optional references exist.
        if let Some(shape) = new.shape_id
            && !exists(ctx, "select 1 from shapes where id = $1", &shape).await?
        {
            return bad("the shape does not exist", "pick another shape");
        }
        if let Some(host) = new.pinned_host_id
            && !exists(ctx, "select 1 from hosts where id = $1", &host).await?
        {
            return bad("the chosen host does not exist", "pick another host");
        }
        if !exists(
            ctx,
            "select 1 from storage_classes where id = $1",
            &new.boot_storage_class_id,
        )
        .await?
        {
            return bad(
                "the storage class does not exist",
                "pick another storage class",
            );
        }

        // Project quotas (PRJ-04): the used totals already include this VM's
        // old values when it exists, so an update nets out against `old`.
        if let Some((max_vcpu, used_vcpu, max_mem, used_mem, max_disk, used_disk)) =
            quota(ctx, uuid::Uuid::from(new.project_id)).await?
        {
            let over = |used: i64, max: Option<i64>, new_v: u64, old_v: Option<u64>| -> bool {
                let Some(max) = max else {
                    return false;
                };
                let added = i64::try_from(new_v).unwrap_or(i64::MAX)
                    - old_v
                        .map(|v| i64::try_from(v).unwrap_or(i64::MAX))
                        .unwrap_or(0);
                used + added > max
            };
            if over(
                used_vcpu,
                max_vcpu,
                u64::from(new.vcpu),
                old.map(|o| u64::from(o.vcpu)),
            ) {
                return bad(
                    "the project's vCPU quota would be exceeded",
                    "free vCPUs or raise the quota",
                );
            }
            if over(used_mem, max_mem, new.memory_mib, old.map(|o| o.memory_mib)) {
                return bad(
                    "the project's memory quota would be exceeded",
                    "free memory or raise the quota",
                );
            }
            if over(
                used_disk,
                max_disk,
                new.boot_disk_gib,
                old.map(|o| o.boot_disk_gib),
            ) {
                return bad(
                    "the project's disk quota would be exceeded",
                    "free disk or raise the quota",
                );
            }
        }
        Ok(())
    }
}

/// The login-user rule of `virtual_machines.login_user`.
fn valid_login_user(user: &str) -> bool {
    let b = user.as_bytes();
    if b.is_empty() || b.len() > 32 {
        return false;
    }
    let first = b[0];
    let ok_first = first.is_ascii_lowercase() || first == b'_';
    ok_first
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_'))
}

/// Whether `select 1 …` finds a row.
async fn exists(
    ctx: &VmCtx,
    query: &'static str,
    id: &uuid::Uuid,
) -> std::result::Result<bool, ValidationFailure> {
    let found: Option<i32> = sqlx::query_scalar(query)
        .bind(id)
        .fetch_optional(ctx.pool())
        .await
        .map_err(|e| ValidationFailure::new("database error", Some(e.to_string())))?;
    Ok(found.is_some())
}

/// The project quotas and the used totals:
/// `(max_vcpu, used_vcpu, max_memory_mib, used_memory_mib, max_disk_gib, used_disk_gib)`.
/// `None` when the project has no quota row (unlimited).
async fn quota(
    ctx: &VmCtx,
    project: uuid::Uuid,
) -> std::result::Result<Option<ProjectQuota>, ValidationFailure> {
    let row: Option<ProjectQuota> = sqlx::query_as(
        "select q.max_vcpu, coalesce(sum(v.vcpu::bigint), 0), \
                q.max_memory_mib, coalesce(sum(v.memory_mib::bigint), 0), \
                q.max_disk_gib, coalesce(sum(v.boot_disk_gib::bigint), 0) \
         from project_quotas q \
         left join resources r on r.project_id = q.project_id \
             and r.kind = 'vm' and r.deleting_at is null \
         left join virtual_machines v on v.id = r.id \
         where q.project_id = $1",
    )
    .bind(project)
    .fetch_optional(ctx.pool())
    .await
    .map_err(|e| ValidationFailure::new("database error", Some(e.to_string())))?;
    Ok(row.map(|r| (r.0, r.1, r.2, r.3, r.4, r.5)))
}
