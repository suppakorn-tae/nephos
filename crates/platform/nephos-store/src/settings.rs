//! Admin settings: `key` -> JSON value stored in the `settings` table.
//! An admin changes these in the dashboard; the server reads them at runtime.
//! An absent setting falls back to its documented default (see
//! `docs/database/schema.md` and `docs/architecture.md`).
use serde_json::Value;
use sqlx::PgPool;
use std::ops::RangeInclusive;
use uuid::Uuid;

use crate::Result;

/// The default CPU type for new Virtual Machines when no admin setting exists.
pub const DEFAULT_CPU_TYPE: &str = "x86-64-v3";
/// Setting key for the default VM CPU type.
pub const DEFAULT_CPU_TYPE_KEY: &str = "compute.default_cpu_type";
/// Setting key for the quota every new project gets (ACC-04).
pub const DEFAULT_PROJECT_QUOTA_KEY: &str = "quota.default";
/// Setting key for the most live projects one user may have created.
pub const MAX_PROJECTS_PER_USER_KEY: &str = "projects.max_per_user";
/// Setting key for who may create projects (ACC-05).
pub const PROJECTS_CREATION_KEY: &str = "projects.creation";
/// Setting key for the trusted security build evidence feed.
pub const SECURITY_EVIDENCE_URL_KEY: &str = "image.security_evidence_url";

/// Parses an HTTPS evidence feed URL suitable for storage as a setting.
pub fn security_evidence_url(value: &Value) -> std::result::Result<url::Url, &'static str> {
    value
        .as_str()
        .filter(|url| url.starts_with("https://") && url.len() <= 2048)
        .and_then(|url| url::Url::parse(url).ok())
        .filter(|url| {
            url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.fragment().is_none()
        })
        .ok_or("security evidence URL must be an HTTPS URL without credentials or a fragment")
}

/// The default quota for new projects. A field set to `None` is unlimited.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct DefaultQuota {
    pub max_vcpu: Option<i32>,
    pub max_memory_mib: Option<i64>,
    pub max_disk_gib: Option<i32>,
    pub max_pseudo_public_ips: Option<i32>,
    pub max_vpcs: Option<i32>,
    pub max_subnets_per_vpc: Option<i32>,
}

impl DefaultQuota {
    /// Whether every resource in the quota is unlimited.
    pub fn is_unlimited(&self) -> bool {
        self.limits().into_iter().flatten().next().is_none()
    }

    fn limits(&self) -> [Option<i64>; 6] {
        [
            self.max_vcpu.map(i64::from),
            self.max_memory_mib,
            self.max_disk_gib.map(i64::from),
            self.max_pseudo_public_ips.map(i64::from),
            self.max_vpcs.map(i64::from),
            self.max_subnets_per_vpc.map(i64::from),
        ]
    }
}

/// Default memory of a new VPC gateway when no admin setting exists, MiB.
pub const DEFAULT_GATEWAY_MEMORY_MIB: u32 = 128;

/// Setting key for the memory of a new VPC gateway, MiB.
pub const GATEWAY_MEMORY_MIB_KEY: &str = "network.gateway_memory_mib";

/// Default CPU weight (`cpuunits`) of a VPC gateway; VMs use Proxmox's 100.
pub const DEFAULT_GATEWAY_CPUUNITS: u32 = 50;
/// Setting key for the gateway CPU weight.
pub const GATEWAY_CPUUNITS_KEY: &str = "network.gateway_cpuunits";
/// Default swap of a VPC gateway, MiB.
pub const DEFAULT_GATEWAY_SWAP_MIB: u32 = 128;
/// Setting key for gateway swap, MiB.
pub const GATEWAY_SWAP_MIB_KEY: &str = "network.gateway_swap_mib";
/// Default per-VM memory overhead counted in host capacity, MiB (CAP-11).
pub const DEFAULT_VM_MEMORY_OVERHEAD_MIB: u32 = 64;
/// Setting key for the per-VM memory overhead counted in host capacity.
pub const VM_MEMORY_OVERHEAD_MIB_KEY: &str = "capacity.vm_memory_overhead_mib";
/// Setting key for the cluster-wide totals Nephos may use (CAP-10).
pub const CLUSTER_LIMITS_KEY: &str = "capacity.cluster_limits";

// Share integer bounds with the runtime readers below.
const GATEWAY_MEMORY_RANGE: RangeInclusive<u32> = 64..=65536;
const GATEWAY_CPUUNITS_RANGE: RangeInclusive<u32> = 1..=10000;
const GATEWAY_SWAP_RANGE: RangeInclusive<u32> = 0..=65536;
const VM_MEMORY_OVERHEAD_RANGE: RangeInclusive<u32> = 0..=1024;
const PROJECT_LIMIT_RANGE: RangeInclusive<u32> = 1..=u32::MAX;

const QUOTA_FIELDS: [&str; 6] = [
    "max_vcpu",
    "max_memory_mib",
    "max_disk_gib",
    "max_pseudo_public_ips",
    "max_vpcs",
    "max_subnets_per_vpc",
];
/// Validates an allow-listed setting value; JSON null is handled by the setter.
pub fn validate_admin_setting(key: &str, value: &Value) -> std::result::Result<(), &'static str> {
    let (range, rule) = match key {
        DEFAULT_CPU_TYPE_KEY => return cpu_type(value).map(|_| ()),
        SECURITY_EVIDENCE_URL_KEY => return security_evidence_url(value).map(|_| ()),
        DEFAULT_PROJECT_QUOTA_KEY => {
            return value
                .as_object()
                .filter(|fields| {
                    fields.iter().all(|(key, value)| {
                        QUOTA_FIELDS.contains(&key.as_str()) && value.as_u64().is_some()
                    })
                })
                .and_then(|_| serde_json::from_value::<DefaultQuota>(value.clone()).ok())
                .map(|_| ())
                .ok_or("quota must contain only known fields with nonnegative integers within their storage ranges");
        }
        PROJECTS_CREATION_KEY => {
            return match value.as_object() {
                Some(fields)
                    if fields.len() == 1
                        && matches!(
                            fields.get("mode").and_then(Value::as_str),
                            Some("open" | "admins_only")
                        ) =>
                {
                    Ok(())
                }
                _ => Err("project creation mode must be open or admins_only"),
            };
        }
        GATEWAY_MEMORY_MIB_KEY => (
            GATEWAY_MEMORY_RANGE,
            "gateway memory must be an integer from 64 through 65536",
        ),
        GATEWAY_CPUUNITS_KEY => (
            GATEWAY_CPUUNITS_RANGE,
            "gateway CPU weight must be an integer from 1 through 10000",
        ),
        GATEWAY_SWAP_MIB_KEY => (
            GATEWAY_SWAP_RANGE,
            "gateway swap must be an integer from 0 through 65536",
        ),
        MAX_PROJECTS_PER_USER_KEY => (
            PROJECT_LIMIT_RANGE,
            "project limit must be an integer from 1 through 4294967295",
        ),
        VM_MEMORY_OVERHEAD_MIB_KEY => (
            VM_MEMORY_OVERHEAD_RANGE,
            "Virtual Machine memory overhead must be an integer from 0 through 1024",
        ),
        CLUSTER_LIMITS_KEY => {
            return value
                .as_object()
                .filter(|fields| {
                    fields.iter().all(|(key, value)| {
                        matches!(key.as_str(), "cpu_threads" | "memory_mib" | "disk_bytes")
                            && value.as_u64().is_some()
                    })
                })
                .and_then(|_| {
                    serde_json::from_value::<nephos_sched::ClusterLimits>(value.clone()).ok()
                })
                .map(|_| ())
                .ok_or("cluster limits must set only cpu_threads, memory_mib and disk_bytes to nonnegative integers")
        },
        _ => return Err("setting is not editable"),
    };
    value
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| range.contains(value))
        .map(|_| ())
        .ok_or(rule)
}
fn cpu_type(value: &Value) -> std::result::Result<&str, &'static str> {
    value
        .as_str()
        .filter(|cpu| matches!(*cpu, DEFAULT_CPU_TYPE | "host"))
        .ok_or("CPU type must be x86-64-v3 or host")
}
/// Stores a validated admin setting, or deletes the row to restore its default.
pub async fn set_admin_setting(
    pool: &PgPool,
    key: &str,
    value: &Value,
    updated_by: Uuid,
) -> Result<()> {
    if value.is_null() {
        sqlx::query("DELETE FROM settings WHERE key = $1")
            .bind(key)
            .execute(pool)
            .await?;
    } else {
        sqlx::query(
            "INSERT INTO settings (key, value, updated_by) VALUES ($1, $2, $3) \
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, \
             updated_by = EXCLUDED.updated_by, updated_at = now()",
        )
        .bind(key)
        .bind(value)
        .bind(updated_by)
        .execute(pool)
        .await?;
    }
    Ok(())
}
/// Reads a setting's JSON value as text.
///
/// Returns `None` when the key is absent.
pub async fn get_setting(pool: &PgPool, key: &str) -> Result<Option<String>> {
    Ok(setting_value(pool, key).await?)
}
async fn setting_value(pool: &PgPool, key: &str) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT value::text FROM settings WHERE key = $1")
        .bind(key)
        .fetch_optional(pool)
        .await
}
/// Writes (inserts or replaces) a setting's JSON value as text.
pub async fn set_setting(pool: &PgPool, key: &str, value: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO settings (key, value) VALUES ($1, $2::jsonb) \
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = now()",
    )
    .bind(key)
    .bind(value)
    .execute(pool)
    .await?;
    Ok(())
}
/// The default CPU type for new VMs, falling back to `x86-64-v3`.
pub async fn default_cpu_type(pool: &PgPool) -> Result<String> {
    let Some(value) = get_setting(pool, DEFAULT_CPU_TYPE_KEY).await? else {
        return Ok(DEFAULT_CPU_TYPE.to_owned());
    };
    if let Ok(value) = serde_json::from_str::<Value>(&value)
        && let Ok(cpu) = cpu_type(&value)
    {
        return Ok(cpu.to_owned());
    }
    tracing::warn!(
        key = DEFAULT_CPU_TYPE_KEY,
        "invalid admin setting, using default"
    );
    Ok(DEFAULT_CPU_TYPE.to_owned())
}
/// The most live projects one user may have created. `None` (unlimited) when
/// the setting is absent or not a JSON integer >= 1 (invalid logs a warning).
pub async fn max_projects_per_user(pool: &PgPool) -> Result<Option<u32>> {
    let Some(value) = get_setting(pool, MAX_PROJECTS_PER_USER_KEY).await? else {
        return Ok(None);
    };
    match serde_json::from_str::<u32>(&value) {
        Ok(limit) if PROJECT_LIMIT_RANGE.contains(&limit) => Ok(Some(limit)),
        _ => {
            tracing::warn!(
                key = MAX_PROJECTS_PER_USER_KEY,
                "invalid admin setting, using no project limit"
            );
            Ok(None)
        }
    }
}
/// Reads the default quota. Missing or invalid settings fall back to unlimited.
pub async fn default_project_quota(pool: &PgPool) -> Result<DefaultQuota> {
    Ok(read_default_project_quota(pool).await?)
}

pub(super) async fn read_default_project_quota(pool: &PgPool) -> sqlx::Result<DefaultQuota> {
    let Some(value) = setting_value(pool, DEFAULT_PROJECT_QUOTA_KEY).await? else {
        return Ok(DefaultQuota::default());
    };
    if value.trim_start().starts_with('{')
        && let Ok(quota) = serde_json::from_str::<DefaultQuota>(&value)
        && quota.limits().into_iter().flatten().all(|limit| limit >= 0)
    {
        return Ok(quota);
    }
    tracing::warn!(
        key = DEFAULT_PROJECT_QUOTA_KEY,
        "invalid admin setting, using unlimited project quota"
    );
    Ok(DefaultQuota::default())
}

/// Memory for a new VPC gateway: the admin's setting when present and a
/// JSON integer in `64..=65536`, otherwise `128` MiB.
pub async fn gateway_memory_mib(pool: &PgPool) -> Result<u32> {
    integer_setting(
        pool,
        GATEWAY_MEMORY_MIB_KEY,
        GATEWAY_MEMORY_RANGE,
        DEFAULT_GATEWAY_MEMORY_MIB,
    )
    .await
}
/// Gateway CPU weight: the admin's setting when present and a JSON integer
/// in `1..=10000`, otherwise `50`.
pub async fn gateway_cpuunits(pool: &PgPool) -> Result<u32> {
    integer_setting(
        pool,
        GATEWAY_CPUUNITS_KEY,
        GATEWAY_CPUUNITS_RANGE,
        DEFAULT_GATEWAY_CPUUNITS,
    )
    .await
}
/// Gateway swap: the admin's setting when present and a JSON integer in
/// `0..=65536`, otherwise `128` MiB. A value of `0` disables swap.
pub async fn gateway_swap_mib(pool: &PgPool) -> Result<u32> {
    integer_setting(
        pool,
        GATEWAY_SWAP_MIB_KEY,
        GATEWAY_SWAP_RANGE,
        DEFAULT_GATEWAY_SWAP_MIB,
    )
    .await
}
/// Per-VM memory overhead in capacity: the setting in `0..=1024`, else `64`.
pub async fn vm_memory_overhead_mib(pool: &PgPool) -> Result<u32> {
    integer_setting(
        pool,
        VM_MEMORY_OVERHEAD_MIB_KEY,
        VM_MEMORY_OVERHEAD_RANGE,
        DEFAULT_VM_MEMORY_OVERHEAD_MIB,
    )
    .await
}
/// Cluster-wide totals Nephos may use; absent or invalid = no limit (CAP-10).
pub async fn cluster_limits(pool: &PgPool) -> Result<nephos_sched::ClusterLimits> {
    Ok(get_setting(pool, CLUSTER_LIMITS_KEY)
        .await?
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or_default())
}
async fn integer_setting(
    pool: &PgPool,
    key: &str,
    range: RangeInclusive<u32>,
    default: u32,
) -> Result<u32> {
    let Some(value) = get_setting(pool, key).await? else {
        return Ok(default);
    };
    if let Ok(value) = serde_json::from_str::<u32>(&value)
        && range.contains(&value)
    {
        return Ok(value);
    }
    tracing::warn!(key, default, "invalid admin setting, using default");
    Ok(default)
}

#[cfg(test)]
#[path = "settings_tests.rs"]
mod tests;

#[cfg(test)]
mod quota_tests {
    use super::tests::fresh;
    use super::*;

    #[tokio::test]
    async fn default_quota_absent_is_unlimited() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let quota = default_project_quota(db.pool())
            .await
            .expect("read default");
        assert_eq!(quota, DefaultQuota::default());
        assert!(quota.is_unlimited());
    }

    #[tokio::test]
    async fn default_quota_reads_partial_fields() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        set_setting(db.pool(), DEFAULT_PROJECT_QUOTA_KEY, r#"{"max_vpcs": 2}"#)
            .await
            .expect("set quota");
        let quota = default_project_quota(db.pool()).await.expect("read quota");
        assert_eq!(
            quota,
            DefaultQuota {
                max_vpcs: Some(2),
                ..DefaultQuota::default()
            }
        );
        assert!(!quota.is_unlimited());
    }

    #[tokio::test]
    async fn default_quota_ignores_invalid_values() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        for value in [
            r#"{"max_vcpu": -1, "max_vpcs": 2}"#,
            r#"{"max_memory_mib": "128"}"#,
            "[0, null, null, null, null, null]",
        ] {
            set_setting(db.pool(), DEFAULT_PROJECT_QUOTA_KEY, value)
                .await
                .expect("set malformed quota");
            assert_eq!(
                default_project_quota(db.pool()).await.expect("read quota"),
                DefaultQuota::default()
            );
        }
    }
}
