//! The real [`KindSpecStore`] of kind `vm`: the spec columns of `virtual_machines` (issue #177).
//!
//! A create body is a full [`VmSpec`] (without `project_id`, which the API
//! sets); a few fields have defaults. A PATCH body may carry only the fields
//! that change, e.g. `{"spec": {"desired_power": "stopped"}}`: they are merged
//! over the stored spec before validation, so the provider's checks
//! (`VmProvider::validate_spec`) always see a whole spec. The provider acts
//! on `desired_power` when the reconcile job runs.
//!
//! Login (KEY-01..04, VM-08) is create-only. A create body may carry
//! `ssh_key_ids` (the caller's saved keys), `ssh_public_keys` (pasted or
//! generated public keys), `member_key_user_ids` (project members whose profile
//! keys are added) and `password` (needs `password_login: true`). `prepare`
//! resolves them into `vm_ssh_keys` rows and a SHA-512 crypt hash; the
//! password itself is never stored, logged or returned. `pinned_host_id` is
//! admin-only until the role that may pin is decided (#190).
//!
//! The API allocates the VMID and derives the MAC before the row exists
//! (the `nephos-prov-vm` contract); the provider owns the status columns.

use async_trait::async_trait;
use nephos_ipam::{DEFAULT_VMID_MIN, VmidPurpose, allocate_vmid_in};
use nephos_prov_vm::{MacAddress, VmProvider, VmSpec, row};
use serde_json::{Map, Value, json};
use sha_crypt::{PasswordHasher as _, ShaCrypt};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::spec::{KindSpecStore, SpecError, invalid, merged, object};
use crate::auth::ProjectMember;

mod addons;
pub(super) use addons::{pin_and_validate_vendor_data, plan};
mod login;
mod parse;
pub(crate) mod quota;
pub(crate) mod rebuild;
mod room;
mod security_groups;
mod spec_sync;
pub(crate) use spec_sync::sync_resource_spec;

use login::*;
use parse::*;

/// Create-only login fields: consumed by `prepare`, never part of the typed spec.
const LOGIN_FIELDS: &[&str] = &[
    "ssh_key_ids",
    "ssh_public_keys",
    "member_key_user_ids",
    "password",
];

/// The most keys of one kind a create may carry.
const MAX_KEYS: usize = 20;
/// Password length limits (characters).
const PASSWORD_LEN: std::ops::RangeInclusive<usize> = 8..=128;

/// Fields that cannot change after the VM exists; a resize or move is not a spec edit.
const IMMUTABLE: &[&str] = &[
    "addons",
    "image_build_id",
    "subnet_id",
    "boot_storage_class_id",
    "pinned_host_id",
    "ssh_key_ids",
    "ssh_public_keys",
    "member_key_user_ids",
    "password",
];

/// Internal keys `prepare` adds for `insert`; clients cannot send them
/// (`check_keys` refuses unknown fields).
const RESOLVED_KEYS: &str = "_ssh_keys";
const PASSWORD_HASH: &str = "_password_hash";

/// Validates and stores the spec of `vm` resources.
#[derive(Clone)]
pub struct VmSpecStore {
    /// Kept for wiring; writes (VMID, quota, rows) run on the caller's
    /// transaction connection, never on a second pool connection (#202).
    _pool: PgPool,
}

impl VmSpecStore {
    /// A store over `pool`.
    pub fn new(pool: PgPool) -> Self {
        Self { _pool: pool }
    }
}

#[async_trait]
impl KindSpecStore for VmSpecStore {
    fn kind(&self) -> &str {
        "vm"
    }

    async fn validate(
        &self,
        pool: &PgPool,
        project_id: Uuid,
        new: &Value,
        old: Option<&Value>,
    ) -> Result<(), SpecError> {
        let patch = object(new)?;
        check_keys(patch)?;
        let Some(old) = old else {
            let defaulted = with_defaults(patch.clone());
            check_login(&defaulted)?;
            let spec = parse(defaulted, project_id)?;
            security_groups::validate(pool, project_id, &spec.security_group_ids).await?;
            return VmProvider::validate_spec(pool, &spec, None)
                .await
                .map_err(from_failure);
        };
        let old_map = object(old)?.clone();
        let old_spec = parse(old_map.clone(), project_id)?;
        // Ids compare as UUID values, so the same id resubmitted in another
        // spelling is not a change; login fields are create-only.
        if let Some(key) = immutable_change(patch, &old_spec) {
            return Err(invalid(
                format!("`{key}` cannot be changed after the VM is created"),
                "create a new VM instead",
            ));
        }
        let new_spec = parse(merged(&old_map, patch), project_id)?;
        if patch.contains_key("security_group_ids") {
            security_groups::validate(pool, project_id, &new_spec.security_group_ids).await?;
        }
        // Power, schedule and group changes do not depend on the image or quota.
        let only_power_schedule_or_groups = VmSpec {
            desired_power: old_spec.desired_power,
            backup_schedule: old_spec.backup_schedule.clone(),
            security_group_ids: old_spec.security_group_ids.clone(),
            ..new_spec.clone()
        } == old_spec;
        if only_power_schedule_or_groups {
            return Ok(());
        }
        if new_spec.boot_disk_gib < old_spec.boot_disk_gib {
            return Err(invalid(
                "the boot disk cannot shrink",
                "pick the current size or larger",
            ));
        }
        VmProvider::validate_spec(pool, &new_spec, Some(&old_spec))
            .await
            .map_err(from_failure)
    }

    fn authorize(&self, member: &ProjectMember, spec: &Value) -> Result<(), SpecError> {
        // Who may pin a VM to a host is open (#190); admins only until decided.
        // Checked before `validate`, so a refusal does not reveal whether the host exists.
        let pins = spec.get("pinned_host_id").is_some_and(|v| !v.is_null());
        if pins && !member.caller.is_admin() {
            return Err(SpecError::Forbidden);
        }
        Ok(())
    }

    async fn prepare(
        &self,
        pool: &PgPool,
        member: &ProjectMember,
        spec: Value,
    ) -> Result<Value, SpecError> {
        let Value::Object(mut map) = spec else {
            return Err(invalid(
                "the spec must be a JSON object",
                "send {\"vcpu\": 2, ...}",
            ));
        };
        let password = match map.remove("password") {
            Some(Value::String(p)) => Some(zeroize::Zeroizing::new(p)),
            _ => None,
        };
        let keys: Vec<Value> = resolve_keys(pool, member, &map)
            .await?
            .into_iter()
            .map(|k| {
                json!({
                    "fingerprint": k.fingerprint,
                    "public_key": k.public_key,
                    "source": k.source,
                    "ssh_key_id": k.ssh_key_id,
                    "for_user_id": k.for_user_id,
                })
            })
            .collect();
        let password_hash = match password {
            Some(p) => Some(hash_password(p).await?),
            None => None,
        };
        for key in LOGIN_FIELDS {
            map.remove(*key);
        }
        map.insert(RESOLVED_KEYS.to_owned(), Value::Array(keys));
        if let Some(hash) = password_hash {
            map.insert(PASSWORD_HASH.to_owned(), Value::from(hash));
        }
        Ok(Value::Object(map))
    }

    async fn insert(
        &self,
        conn: &mut PgConnection,
        resource_id: Uuid,
        spec: &Value,
    ) -> Result<(), SpecError> {
        let mut map = object(spec)?.clone();
        let keys = map.remove(RESOLVED_KEYS);
        let password_hash = map
            .remove(PASSWORD_HASH)
            .and_then(|v| v.as_str().map(str::to_owned));
        let selections = map.remove("addons");
        // `project_id` is not a column; the nil id only satisfies the typed parse.
        let spec = parse(with_defaults(map), Uuid::nil())?;
        let image_build_id = spec
            .image_build_id
            .ok_or_else(|| invalid("an image build is required", "choose an image"))?;
        let addons = addons::plan(conn, image_build_id, selections).await?;
        let vmid_min: Option<i32> =
            sqlx::query_scalar("select vmid_min from proxmox_connections order by id limit 1")
                .fetch_optional(&mut *conn)
                .await?;
        // Allocated on the transaction's connection, so a failed create rolls
        // its VMID back with it (ISO-01).
        let vmid = allocate_vmid_in(
            conn,
            VmidPurpose::Vm,
            vmid_min.unwrap_or(DEFAULT_VMID_MIN).max(DEFAULT_VMID_MIN),
        )
        .await
        .map_err(|e| invalid(format!("no VMID could be allocated: {e}"), "try again"))?;
        // The quota is re-checked under its row lock: `validate` ran before
        // the transaction, so concurrent creates could both have passed it
        // (CAP-01, issue #202).
        quota::enforce(conn, resource_id, quota::Usage::of(&spec)).await?;
        let mac = MacAddress::from_uuid(resource_id);
        sqlx::query(
            "insert into virtual_machines (id, vmid, subnet_id, pinned_host_id, image_build_id, \
             shape_id, vcpu, memory_mib, boot_disk_gib, boot_storage_class_id, cpu_type, \
             cpu_limit, cpu_units, mac_address, login_user, password_login, package_upgrade, \
             serial_console, desired_power, password_hash, backup_schedule, backup_schedule_managed) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11::cpu_type, $12::float8::numeric, \
             $13, $14::macaddr, $15, $16, $17, $18, $19, $20, $21, $21 is not null)",
        )
        .bind(resource_id)
        .bind(vmid)
        .bind(spec.subnet_id)
        .bind(spec.pinned_host_id)
        .bind(image_build_id)
        .bind(spec.shape_id)
        .bind(i16::try_from(spec.vcpu).map_err(|_| too_large("the vCPU count"))?)
        .bind(i32::try_from(spec.memory_mib).map_err(|_| too_large("the memory"))?)
        .bind(i32::try_from(spec.boot_disk_gib).map_err(|_| too_large("the boot disk"))?)
        .bind(spec.boot_storage_class_id)
        .bind(spec.cpu_type.as_pve())
        .bind(spec.cpu_limit)
        .bind(spec.cpu_units)
        .bind(mac.as_str())
        .bind(&spec.login_user)
        .bind(spec.password_login)
        .bind(spec.package_upgrade)
        .bind(spec.serial_console)
        .bind(spec.desired_power.as_str())
        .bind(password_hash)
        .bind(spec.backup_schedule.as_ref().map(sqlx::types::Json))
        .execute(&mut *conn)
        .await?;
        if let Some(plan) = addons {
            plan.record_pending(conn, resource_id)
                .await
                .map_err(addons::refused)?;
        }
        security_groups::sync(conn, resource_id, &spec.security_group_ids).await?;
        for key in keys
            .as_ref()
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let text = |name: &str| key.get(name).and_then(Value::as_str);
            let id = |name: &str| text(name).and_then(|s| s.parse::<Uuid>().ok());
            sqlx::query(
                "insert into vm_ssh_keys (vm_id, fingerprint, public_key, source, ssh_key_id, \
                 for_user_id) values ($1, $2, $3, $4::key_source, $5, $6) \
                 on conflict do nothing",
            )
            .bind(resource_id)
            .bind(text("fingerprint"))
            .bind(text("public_key"))
            .bind(text("source"))
            .bind(id("ssh_key_id"))
            .bind(id("for_user_id"))
            .execute(&mut *conn)
            .await
            .map_err(|e| match e {
                // A saved key deleted between `prepare` and here.
                sqlx::Error::Database(d) if d.is_foreign_key_violation() => {
                    SpecError::Conflict("a saved key was removed while the VM was being created")
                }
                e => SpecError::Database(e),
            })?;
        }
        spec_sync::sync_resource_spec(conn, resource_id).await
    }

    async fn update(
        &self,
        conn: &mut PgConnection,
        resource_id: Uuid,
        spec: &Value,
    ) -> Result<(), SpecError> {
        let patch = object(spec)?;
        // Stay on the caller's transaction connection while its locks are held.
        let Some(current) = row::load(&mut *conn, resource_id)
            .await
            .map_err(to_spec_error)?
        else {
            return Err(invalid("the VM has no spec row", "contact an admin"));
        };
        let new = parse(merged(&stored(&current.spec)?, patch), Uuid::nil())?;
        // The handler locked the row before this call, so `current` is newer
        // than what `validate` saw: a shrink and the immutables are re-checked
        // here against the locked row (issue #203).
        if new.boot_disk_gib < current.spec.boot_disk_gib {
            return Err(invalid(
                "the boot disk cannot shrink",
                "pick the current size or larger",
            ));
        }
        if let Some(key) = immutable_change(patch, &current.spec) {
            return Err(invalid(
                format!("`{key}` cannot be changed after the VM is created"),
                "create a new VM instead",
            ));
        }
        if patch.contains_key("security_group_ids") {
            security_groups::sync(conn, resource_id, &new.security_group_ids).await?;
        }
        // A growing edit is re-checked under the quota row lock (CAP-01); a
        // power-only or shrinking edit is never blocked by a quota the
        // project already exceeds.
        if new.vcpu > current.spec.vcpu
            || new.memory_mib > current.spec.memory_mib
            || new.boot_disk_gib > current.spec.boot_disk_gib
        {
            quota::enforce(conn, resource_id, quota::Usage::of(&new)).await?;
        }
        // CAP-04 (VM-05): a live resize may only grow what the VM's host
        // still has room for, checked under the host row lock. An unplaced
        // VM has no host yet; its placement runs the room check.
        if (new.vcpu > current.spec.vcpu || new.memory_mib > current.spec.memory_mib)
            && let Some(host_id) = current.status.host_id
        {
            room::check_growth(conn, host_id, &current.spec, &new).await?;
        }
        // Hotplug can grow a running VM. A shrink needs a restart (VM-05).
        let shrunk = new.vcpu < current.spec.vcpu || new.memory_mib < current.spec.memory_mib;
        // Only the columns a user may edit; identity columns never change here.
        sqlx::query(
            "update virtual_machines set shape_id = $2, vcpu = $3, memory_mib = $4, \
             boot_disk_gib = $5, cpu_type = $6::cpu_type, cpu_limit = $7::float8::numeric, \
             cpu_units = $8, login_user = $9, password_login = $10, package_upgrade = $11, \
             serial_console = $12, desired_power = $13, needs_restart = needs_restart OR $14, \
             password_hash = case when $10 then password_hash end, backup_schedule = $15, \
             backup_schedule_managed = backup_schedule_managed or $15 is not null \
             where id = $1",
        )
        .bind(resource_id)
        .bind(new.shape_id)
        .bind(i16::try_from(new.vcpu).map_err(|_| too_large("the vCPU count"))?)
        .bind(i32::try_from(new.memory_mib).map_err(|_| too_large("the memory"))?)
        .bind(i32::try_from(new.boot_disk_gib).map_err(|_| too_large("the boot disk"))?)
        .bind(new.cpu_type.as_pve())
        .bind(new.cpu_limit)
        .bind(new.cpu_units)
        .bind(&new.login_user)
        .bind(new.password_login)
        .bind(new.package_upgrade)
        .bind(new.serial_console)
        .bind(new.desired_power.as_str())
        .bind(shrunk)
        .bind(new.backup_schedule.as_ref().map(sqlx::types::Json))
        .execute(&mut *conn)
        .await?;
        spec_sync::sync_resource_spec(conn, resource_id).await
    }

    async fn read(&self, pool: &PgPool, resource_id: Uuid) -> Result<Option<Value>, SpecError> {
        let Some(row) = row::load(pool, resource_id).await.map_err(to_spec_error)? else {
            return Ok(None);
        };
        Ok(Some(Value::Object(stored(&row.spec)?)))
    }
}
