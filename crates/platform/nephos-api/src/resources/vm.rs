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
use nephos_ipam::{DEFAULT_VMID_MIN, VmidPurpose, allocate_vmid};
use nephos_prov_vm::{MacAddress, VmProvider, VmSpec, row};
use serde_json::{Map, Value, json};
use sha_crypt::{PasswordHasher as _, ShaCrypt};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::spec::{KindSpecStore, SpecError};
use crate::auth::ProjectMember;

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
    "ssh_key_ids",
    "ssh_public_keys",
    "member_key_user_ids",
    "password",
];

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
    for key in LOGIN_FIELDS {
        map.remove(*key);
    }
    map.insert("project_id".to_owned(), Value::from(project_id.to_string()));
    swap_cpu(&mut map, CPU_V3, CPU_V3_SERDE);
    serde_json::from_value(Value::Object(map)).map_err(|e| {
        invalid(
            format!("the spec is not valid: {e}"),
            "check the field names and values",
        )
    })
}

/// A string array field; absent means empty.
fn string_list<'a>(map: &'a Map<String, Value>, key: &str) -> Result<Vec<&'a str>, SpecError> {
    let Some(value) = map.get(key).filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let items = value
        .as_array()
        .filter(|a| a.len() <= MAX_KEYS)
        .and_then(|a| a.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
        .ok_or_else(|| {
            invalid(
                format!("`{key}` must be a list of at most {MAX_KEYS} strings"),
                "check the field",
            )
        })?;
    Ok(items)
}

/// A uuid array field; absent means empty.
fn uuid_list(map: &Map<String, Value>, key: &str) -> Result<Vec<Uuid>, SpecError> {
    string_list(map, key)?
        .into_iter()
        .map(|s| {
            s.parse::<Uuid>().map_err(|_| {
                invalid(
                    format!("`{key}` holds an id that is not valid"),
                    "check the id",
                )
            })
        })
        .collect()
}

/// The password, if sent; only its shape is checked here.
fn password_of(map: &Map<String, Value>) -> Result<Option<&str>, SpecError> {
    match map.get("password") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(p)) if PASSWORD_LEN.contains(&p.chars().count()) => Ok(Some(p)),
        Some(_) => Err(invalid(
            "the password must be 8 to 128 characters",
            "pick another password",
        )),
    }
}

/// The longest key text accepted (a 16384-bit RSA key is about 3 KiB).
const MAX_KEY_LEN: usize = 8192;
/// The longest comment kept on a key line.
const MAX_COMMENT_LEN: usize = 100;

/// The canonical one-line form and SHA-256 fingerprint of a public key.
///
/// The line is built only from the parsed key: `algorithm base64`, plus the
/// comment when it is short and free of control characters. Raw text (a
/// newline in a comment, trailing data) never reaches `vm_ssh_keys` or
/// Proxmox, so one key cannot smuggle in a second `authorized_keys` line.
fn canonical_key(text: &str) -> Result<(String, String), SpecError> {
    let bad = || {
        invalid(
            "a key is not a valid OpenSSH public key",
            "use the whole line of a .pub file",
        )
    };
    if text.len() > MAX_KEY_LEN {
        return Err(bad());
    }
    let mut key = ssh_key::PublicKey::from_openssh(text.trim()).map_err(|_| bad())?;
    let comment = key.comment().to_string();
    if comment.chars().any(char::is_control) || comment.chars().count() > MAX_COMMENT_LEN {
        key.set_comment("");
    }
    let fingerprint = ssh_key::Fingerprint::new(ssh_key::HashAlg::Sha256, key.key_data());
    let line = key.to_openssh().map_err(|_| bad())?;
    if line.chars().any(char::is_control) {
        return Err(bad());
    }
    Ok((line, fingerprint.to_string()))
}

/// Shape checks of the login fields on a create (no database).
fn check_login(map: &Map<String, Value>) -> Result<(), SpecError> {
    uuid_list(map, "ssh_key_ids")?;
    uuid_list(map, "member_key_user_ids")?;
    for key in string_list(map, "ssh_public_keys")? {
        canonical_key(key)?;
    }
    if password_of(map)?.is_some() && map.get("password_login") != Some(&Value::Bool(true)) {
        return Err(invalid(
            "a password needs `password_login` to be true",
            "turn password login on, or remove the password",
        ));
    }
    Ok(())
}

/// A key to place in the VM, as a `vm_ssh_keys` row.
struct KeyRow {
    fingerprint: String,
    public_key: String,
    source: &'static str,
    ssh_key_id: Option<Uuid>,
    for_user_id: Option<Uuid>,
}

/// Resolves the three key sources into rows, one per fingerprint (first wins).
async fn resolve_keys(
    pool: &PgPool,
    member: &ProjectMember,
    map: &Map<String, Value>,
) -> Result<Vec<KeyRow>, SpecError> {
    let mut rows: Vec<KeyRow> = Vec::new();
    let saved = uuid_list(map, "ssh_key_ids")?;
    if !saved.is_empty() {
        let found: Vec<(Uuid, String)> = sqlx::query_as(
            "select id, public_key from ssh_keys \
             where id = any($1) and user_id = $2 order by created_at, id",
        )
        .bind(&saved)
        .bind(member.caller.id())
        .fetch_all(pool)
        .await?;
        let distinct: std::collections::HashSet<_> = saved.iter().collect();
        if found.len() != distinct.len() {
            return Err(invalid(
                "a saved key is not on your profile",
                "pick keys from your own profile",
            ));
        }
        for (id, text) in found {
            let (public_key, fingerprint) = canonical_key(&text)?;
            rows.push(KeyRow {
                fingerprint,
                public_key,
                source: "saved",
                ssh_key_id: Some(id),
                for_user_id: None,
            });
        }
    }
    let users = uuid_list(map, "member_key_user_ids")?;
    if !users.is_empty() {
        let members: i64 = sqlx::query_scalar(
            "select count(*) from project_members where project_id = $1 and user_id = any($2)",
        )
        .bind(member.project_id)
        .bind(&users)
        .fetch_one(pool)
        .await?;
        let distinct: std::collections::HashSet<_> = users.iter().collect();
        if usize::try_from(members).ok() != Some(distinct.len()) {
            return Err(invalid(
                "a user whose keys you asked for is not a member of this project",
                "pick project members",
            ));
        }
        let found: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
            "select id, user_id, public_key from ssh_keys \
             where user_id = any($1) order by created_at, id",
        )
        .bind(&users)
        .fetch_all(pool)
        .await?;
        for (id, user_id, text) in found {
            // A member's stored key that no longer parses is skipped, not trusted.
            let Ok((public_key, fingerprint)) = canonical_key(&text) else {
                continue;
            };
            rows.push(KeyRow {
                fingerprint,
                public_key,
                source: "member",
                ssh_key_id: Some(id),
                for_user_id: Some(user_id),
            });
        }
    }
    for text in string_list(map, "ssh_public_keys")? {
        let (public_key, fingerprint) = canonical_key(text)?;
        rows.push(KeyRow {
            fingerprint,
            public_key,
            source: "uploaded",
            ssh_key_id: None,
            for_user_id: None,
        });
    }
    let mut seen = std::collections::HashSet::new();
    rows.retain(|r| seen.insert(r.fingerprint.clone()));
    Ok(rows)
}

/// SHA-crypt rounds: well above the library default of 5000.
const HASH_ROUNDS: u32 = 100_000;

/// The salted SHA-512 crypt hash of `password` (`$6$rounds=...`), computed off
/// the async threads; the plaintext is wiped when the work is done.
async fn hash_password(password: zeroize::Zeroizing<String>) -> Result<String, SpecError> {
    let failed = || invalid("the password could not be hashed", "try again");
    let params = sha_crypt::Params::new(HASH_ROUNDS).map_err(|_| failed())?;
    let hasher = ShaCrypt::new(sha_crypt::Algorithm::Sha512Crypt, params);
    tokio::task::spawn_blocking(move || {
        hasher
            .hash_password(password.as_bytes())
            .map(|h| h.to_string())
    })
    .await
    .map_err(|_| failed())?
    .map_err(|_| failed())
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
            let defaulted = with_defaults(patch.clone());
            check_login(&defaulted)?;
            let spec = parse(defaulted, project_id)?;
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
        // `project_id` is not a column; the nil id only satisfies the typed parse.
        let spec = parse(with_defaults(map), Uuid::nil())?;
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
             serial_console, desired_power, password_hash) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11::cpu_type, $12::float8::numeric, \
             $13, $14::macaddr, $15, $16, $17, $18, $19, $20)",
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
        .bind(password_hash)
        .execute(&mut *conn)
        .await?;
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
             serial_console = $12, desired_power = $13, \
             password_hash = case when $10 then password_hash end \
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

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIDvqaOcw1cS5tOLE9yq0NsfKcJkuiOQuqKcB1IidWonF";

    #[test]
    fn canonical_key_keeps_a_clean_comment() {
        let (line, fp) = canonical_key(&format!("{KEY} laptop@nephos\n")).expect("key");
        assert_eq!(line, format!("{KEY} laptop@nephos"));
        assert!(fp.starts_with("SHA256:"));
    }

    #[test]
    fn canonical_key_never_emits_a_second_line() {
        for text in [
            format!("{KEY} a\nssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAAAgQC evil"),
            format!("{KEY} a\r\nb"),
            format!("{KEY} a\u{7}b"),
        ] {
            if let Ok((line, _)) = canonical_key(&text) {
                assert!(!line.chars().any(char::is_control), "{line:?}");
                assert!(!line.contains("evil"), "{line:?}");
            }
        }
    }

    #[test]
    fn canonical_key_refuses_junk_and_huge_input() {
        assert!(canonical_key("not a key").is_err());
        assert!(canonical_key(&format!("{KEY} {}", "x".repeat(MAX_KEY_LEN))).is_err());
    }
}
