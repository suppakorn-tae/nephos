//! Parsing and shaping of VM spec JSON: field checks, defaults, CPU spelling.

use super::*;

/// The fields a client may send; anything else is refused instead of ignored.
const FIELDS: &[&str] = &[
    "addons",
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
    "backup_schedule",
    "security_group_ids",
    "ssh_key_ids",
    "ssh_public_keys",
    "member_key_user_ids",
    "password",
];

/// The Proxmox and database name of the default CPU model. `CpuType`'s serde
/// name for it is `x86-64--v3` (kebab-case splits every digit run), so the
/// API speaks the real name and converts at the edge.
pub(super) const CPU_V3: &str = "x86-64-v3";
pub(super) const CPU_V3_SERDE: &str = "x86-64--v3";

/// Swaps the `cpu_type` spelling between the API and serde, in `map`.
pub(super) fn swap_cpu(map: &mut Map<String, Value>, from: &str, to: &str) {
    if let Some(v) = map.get_mut("cpu_type")
        && v.as_str() == Some(from)
    {
        *v = Value::from(to);
    }
}

/// The first `IMMUTABLE` key the patch changes, compared against the stored
/// spec. Id fields compare as UUID values, so the same id in another spelling
/// (upper case) is not a change; a string that does not parse counts as a
/// change. Login fields are set at create only: any presence is a change.
pub(super) fn immutable_change(
    patch: &Map<String, Value>,
    current: &VmSpec,
) -> Option<&'static str> {
    for key in IMMUTABLE {
        let Some(value) = patch.get(*key) else {
            continue;
        };
        let changed = match *key {
            "image_build_id" | "subnet_id" | "boot_storage_class_id" | "pinned_host_id" => {
                let now = match *key {
                    "image_build_id" => current.image_build_id,
                    "subnet_id" => Some(current.subnet_id),
                    "boot_storage_class_id" => Some(current.boot_storage_class_id),
                    _ => current.pinned_host_id,
                };
                match value {
                    Value::Null => now.is_some(),
                    Value::String(s) => match s.parse::<Uuid>() {
                        Ok(id) => Some(id) != now,
                        Err(_) => true,
                    },
                    _ => true,
                }
            }
            _ => true,
        };
        if changed {
            return Some(key);
        }
    }
    None
}

pub(super) fn too_large(what: &str) -> SpecError {
    invalid(format!("{what} is too large"), "pick a smaller size")
}

/// Refuses unknown keys, so a typo is not silently dropped.
pub(super) fn check_keys(map: &Map<String, Value>) -> Result<(), SpecError> {
    match map.keys().find(|k| !FIELDS.contains(&k.as_str())) {
        Some(key) => Err(invalid(
            format!("unknown spec field `{key}`"),
            "check the field name",
        )),
        None => Ok(()),
    }
}

/// The create defaults, for fields a client may leave out.
pub(super) fn with_defaults(mut map: Map<String, Value>) -> Map<String, Value> {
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
pub(super) fn parse(mut map: Map<String, Value>, project_id: Uuid) -> Result<VmSpec, SpecError> {
    for key in LOGIN_FIELDS {
        map.remove(*key);
    }
    map.insert("project_id".to_owned(), Value::from(project_id.to_string()));
    // The serde spelling is an internal detail: refuse it instead of
    // silently accepting a name no user chose.
    if map.get("cpu_type").and_then(Value::as_str) == Some(CPU_V3_SERDE) {
        return Err(invalid(
            "`cpu_type` must be `x86-64-v3` or `host`",
            "use `x86-64-v3`",
        ));
    }
    swap_cpu(&mut map, CPU_V3, CPU_V3_SERDE);
    let spec: VmSpec = serde_json::from_value(Value::Object(map)).map_err(|e| {
        invalid(
            format!("the spec is not valid: {e}"),
            "check the field names and values",
        )
    })?;
    if spec
        .backup_schedule
        .as_ref()
        .is_some_and(|schedule| schedule.calendar().is_none())
    {
        return Err(invalid(
            "invalid backup schedule",
            "use HH:MM, an optional weekday (mon to sun), and a positive keep count",
        ));
    }
    security_groups::check_ids(&spec.security_group_ids)?;
    Ok(spec)
}

/// A string array field; absent means empty.
pub(super) fn string_list<'a>(
    map: &'a Map<String, Value>,
    key: &str,
) -> Result<Vec<&'a str>, SpecError> {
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
pub(super) fn uuid_list(map: &Map<String, Value>, key: &str) -> Result<Vec<Uuid>, SpecError> {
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
pub(super) fn password_of(map: &Map<String, Value>) -> Result<Option<&str>, SpecError> {
    match map.get("password") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(p)) if PASSWORD_LEN.contains(&p.chars().count()) => Ok(Some(p)),
        Some(_) => Err(invalid(
            "the password must be 8 to 128 characters",
            "pick another password",
        )),
    }
}

/// The stored spec as a JSON object without `project_id`.
pub(super) fn stored(spec: &VmSpec) -> Result<Map<String, Value>, SpecError> {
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

pub(super) fn to_spec_error(error: nephos_prov_vm::Error) -> SpecError {
    match error {
        nephos_prov_vm::Error::Db(e) => SpecError::Database(e),
        other => invalid(other.to_string(), "try again"),
    }
}

pub(super) fn from_failure(f: nephos_core::provider::ValidationFailure) -> SpecError {
    SpecError::Invalid {
        reason: f.reason,
        hint: f.hint,
    }
}
