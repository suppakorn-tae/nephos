//! The real [`KindSpecStore`] of kind `vm`: the spec columns of `virtual_machines` (issue #177).
//!
//! A create body is a full [`VmSpec`] (without `project_id`, which the API
//! sets); a few fields have defaults. A PATCH body may carry only the fields
//! that change, e.g. `{"spec": {"desired_power": "stopped"}}`: they are merged
//! over the stored spec before validation, so the provider's checks
//! (`VmProvider::validate_spec`) always see a whole spec. The provider acts
//! on `desired_power` when the reconcile job runs.
//!
//! The API allocates the VMID and derives the MAC before the row exists
//! (the `nephos-prov-vm` contract); the provider owns the status columns.

use async_trait::async_trait;
use nephos_ipam::{DEFAULT_VMID_MIN, VmidPurpose, allocate_vmid};
use nephos_prov_vm::{MacAddress, VmProvider, VmSpec, row};
use serde_json::{Map, Value};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::spec::{KindSpecStore, SpecError};

/// The fields a client may send; anything else is refused instead of ignored.
const FIELDS: &[&str] = &[
    "image_build_id",
    "subnet_id",
    "shape_id",
    "vcpu",
    "memory_mib",
    "boot_disk_gib",
    "boot_storage_class_id",
    "cpu_type",
    "cpu_limit",
    "cpu_units",
    "login_user",
    "password_login",
    "package_upgrade",
    "serial_console",
    "pinned_host_id",
    "desired_power",
];

/// Fields that cannot change after the VM exists; a resize or move is not a spec edit.
const IMMUTABLE: &[&str] = &[
    "image_build_id",
    "subnet_id",
    "boot_storage_class_id",
    "pinned_host_id",
];

/// The Proxmox and database name of the default CPU model. `CpuType`'s serde
/// name for it is `x86-64--v3` (kebab-case splits every digit run), so the
/// API speaks the real name and converts at the edge.
const CPU_V3: &str = "x86-64-v3";
const CPU_V3_SERDE: &str = "x86-64--v3";

/// Swaps the `cpu_type` spelling between the API and serde, in `map`.
fn swap_cpu(map: &mut Map<String, Value>, from: &str, to: &str) {
    if let Some(v) = map.get_mut("cpu_type")
        && v.as_str() == Some(from)
    {
        *v = Value::from(to);
    }
}

/// Validates and stores the spec of `vm` resources.
#[derive(Clone)]
pub struct VmSpecStore {
    pool: PgPool,
}

impl VmSpecStore {
    /// A store over `pool` (VMIDs are allocated through it).
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn invalid(reason: impl Into<String>, hint: &str) -> SpecError {
    SpecError::Invalid {
        reason: reason.into(),
        hint: Some(hint.to_owned()),
    }
}

fn too_large(what: &str) -> SpecError {
    invalid(format!("{what} is too large"), "pick a smaller size")
}

fn object(value: &Value) -> Result<&Map<String, Value>, SpecError> {
    value
        .as_object()
        .ok_or_else(|| invalid("the spec must be a JSON object", "send {\"vcpu\": 2, ...}"))
}

/// Refuses unknown keys, so a typo is not silently dropped.
fn check_keys(map: &Map<String, Value>) -> Result<(), SpecError> {
    match map.keys().find(|k| !FIELDS.contains(&k.as_str())) {
        Some(key) => Err(invalid(
            format!("unknown spec field `{key}`"),
            "check the field name",
        )),
        None => Ok(()),
    }
}

/// The create defaults, for fields a client may leave out.
fn with_defaults(mut map: Map<String, Value>) -> Map<String, Value> {
    for (key, value) in [
        ("cpu_type", Value::from(CPU_V3)),
        ("password_login", Value::from(false)),
        ("package_upgrade", Value::from(true)),
        ("serial_console", Value::from(true)),
        ("desired_power", Value::from("running")),
    ] {
        map.entry(key).or_insert(value);
    }
    map
}

/// Builds the typed spec from a complete body.
fn parse(mut map: Map<String, Value>, project_id: Uuid) -> Result<VmSpec, SpecError> {
    map.insert("project_id".to_owned(), Value::from(project_id.to_string()));
    swap_cpu(&mut map, CPU_V3, CPU_V3_SERDE);
    serde_json::from_value(Value::Object(map)).map_err(|e| {
        invalid(
            format!("the spec is not valid: {e}"),
            "check the field names and values",
        )
    })
}

/// The stored spec as a JSON object without `project_id`.
fn stored(spec: &VmSpec) -> Result<Map<String, Value>, SpecError> {
    match serde_json::to_value(spec) {
        Ok(Value::Object(mut map)) => {
            map.remove("project_id");
            swap_cpu(&mut map, CPU_V3_SERDE, CPU_V3);
            Ok(map)
        }
        _ => Err(invalid(
            "the stored spec cannot be read",
            "contact an admin",
        )),
    }
}

/// `old` with the keys of `patch` replaced.
fn merged(old: &Map<String, Value>, patch: &Map<String, Value>) -> Map<String, Value> {
    let mut out = old.clone();
    for (k, v) in patch {
        out.insert(k.clone(), v.clone());
    }
    out
}

fn to_spec_error(error: nephos_prov_vm::Error) -> SpecError {
    match error {
        nephos_prov_vm::Error::Db(e) => SpecError::Database(e),
        other => invalid(other.to_string(), "try again"),
    }
}

fn from_failure(f: nephos_core::provider::ValidationFailure) -> SpecError {
    SpecError::Invalid {
        reason: f.reason,
        hint: f.hint,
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
            let spec = parse(with_defaults(patch.clone()), project_id)?;
            return VmProvider::validate_spec(pool, &spec, None)
                .await
                .map_err(from_failure);
        };
        let old_map = object(old)?.clone();
        for key in IMMUTABLE {
            if patch
                .get(*key)
                .is_some_and(|v| Some(v) != old_map.get(*key))
            {
                return Err(invalid(
                    format!("`{key}` cannot be changed after the VM is created"),
                    "create a new VM instead",
                ));
            }
        }
        let old_spec = parse(old_map.clone(), project_id)?;
        let new_spec = parse(merged(&old_map, patch), project_id)?;
        // A power action must not be blocked by a later change of the world
        // (a removed image, a full quota); only a real edit is re-checked.
        let only_power = VmSpec {
            desired_power: old_spec.desired_power,
            ..new_spec.clone()
        } == old_spec;
        if only_power {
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

    async fn insert(
        &self,
        conn: &mut PgConnection,
        resource_id: Uuid,
        spec: &Value,
    ) -> Result<(), SpecError> {
        // `project_id` is not a column; the nil id only satisfies the typed parse.
        let spec = parse(with_defaults(object(spec)?.clone()), Uuid::nil())?;
        let vmid_min: Option<i32> =
            sqlx::query_scalar("select vmid_min from proxmox_connections order by id limit 1")
                .fetch_optional(&self.pool)
                .await?;
        // Allocated through the pool, so an abandoned create leaves a VMID
        // the orphan reaper frees (ISO-01).
        let vmid = allocate_vmid(
            &self.pool,
            VmidPurpose::Vm,
            vmid_min.unwrap_or(DEFAULT_VMID_MIN).max(DEFAULT_VMID_MIN),
        )
        .await
        .map_err(|e| invalid(format!("no VMID could be allocated: {e}"), "try again"))?;
        let mac = MacAddress::from_uuid(resource_id);
        sqlx::query(
            "insert into virtual_machines (id, vmid, subnet_id, pinned_host_id, image_build_id, \
             shape_id, vcpu, memory_mib, boot_disk_gib, boot_storage_class_id, cpu_type, \
             cpu_limit, cpu_units, mac_address, login_user, password_login, package_upgrade, \
             serial_console, desired_power) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11::cpu_type, $12::float8::numeric, \
             $13, $14::macaddr, $15, $16, $17, $18, $19)",
        )
        .bind(resource_id)
        .bind(vmid)
        .bind(spec.subnet_id)
        .bind(spec.pinned_host_id)
        .bind(spec.image_build_id)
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
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    async fn update(
        &self,
        conn: &mut PgConnection,
        resource_id: Uuid,
        spec: &Value,
    ) -> Result<(), SpecError> {
        let patch = object(spec)?;
        let Some(current) = row::load(&self.pool, resource_id)
            .await
            .map_err(to_spec_error)?
        else {
            return Err(invalid("the VM has no spec row", "contact an admin"));
        };
        let new = parse(merged(&stored(&current.spec)?, patch), Uuid::nil())?;
        // Only the columns a user may edit; identity columns never change here.
        sqlx::query(
            "update virtual_machines set shape_id = $2, vcpu = $3, memory_mib = $4, \
             boot_disk_gib = $5, cpu_type = $6::cpu_type, cpu_limit = $7::float8::numeric, \
             cpu_units = $8, login_user = $9, password_login = $10, package_upgrade = $11, \
             serial_console = $12, desired_power = $13 \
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
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    async fn read(&self, pool: &PgPool, resource_id: Uuid) -> Result<Option<Value>, SpecError> {
        let Some(row) = row::load(pool, resource_id).await.map_err(to_spec_error)? else {
            return Ok(None);
        };
        Ok(Some(Value::Object(stored(&row.spec)?)))
    }
}
