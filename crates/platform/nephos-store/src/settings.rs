//! Admin settings: `key` -> JSON value stored in the `settings` table.
//! An admin changes these in the dashboard; the server reads them at runtime.
//! An absent setting falls back to its documented default (see
//! `docs/database/schema.md` and `docs/architecture.md`).

use std::ops::RangeInclusive;

use sqlx::PgPool;

use crate::Result;

/// The default CPU type for new Virtual Machines when no admin setting exists.
pub const DEFAULT_CPU_TYPE: &str = "x86-64-v3";

/// Setting key for the default VM CPU type.
pub const DEFAULT_CPU_TYPE_KEY: &str = "compute.default_cpu_type";

/// Setting key for the quota every new project gets (ACC-04).
pub const DEFAULT_PROJECT_QUOTA_KEY: &str = "quota.default";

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

/// The default CPU type for new VMs: the admin's setting when present,
/// otherwise `x86-64-v3`.
pub async fn default_cpu_type(pool: &PgPool) -> Result<String> {
    Ok(get_setting(pool, DEFAULT_CPU_TYPE_KEY)
        .await?
        .unwrap_or_else(|| DEFAULT_CPU_TYPE.to_owned()))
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
        64..=65536,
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
        1..=10000,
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
        0..=65536,
        DEFAULT_GATEWAY_SWAP_MIB,
    )
    .await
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
mod tests {
    use super::*;
    use crate::{Database, TestDatabase};

    pub(super) async fn fresh() -> Option<(TestDatabase, Database)> {
        let test = TestDatabase::new().await.ok()?;
        let db = Database::connect(test.url())
            .await
            .expect("connect and migrate");
        // `test` must outlive `db`: dropping it drops the database (see
        // testdb docs). Bind it to `_test` so it lives to the end of the test.
        Some((test, db))
    }

    #[tokio::test]
    async fn absent_setting_is_none() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        assert_eq!(
            get_setting(db.pool(), "compute.missing")
                .await
                .expect("query"),
            None
        );
    }

    #[tokio::test]
    async fn setting_reads_back_what_was_written() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        set_setting(db.pool(), "compute.default_cpu_type", "\"host\"")
            .await
            .expect("write");
        assert_eq!(
            get_setting(db.pool(), "compute.default_cpu_type")
                .await
                .expect("read"),
            Some("\"host\"".to_owned())
        );
    }

    #[tokio::test]
    async fn overwrite_replaces_the_value() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        set_setting(db.pool(), "compute.default_cpu_type", "\"host\"")
            .await
            .expect("first write");
        set_setting(db.pool(), "compute.default_cpu_type", "\"x86-64-v3\"")
            .await
            .expect("second write");
        assert_eq!(
            get_setting(db.pool(), "compute.default_cpu_type")
                .await
                .expect("read"),
            Some("\"x86-64-v3\"".to_owned())
        );
    }

    #[tokio::test]
    async fn default_cpu_type_falls_back_to_x86_64_v3() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        assert_eq!(
            default_cpu_type(db.pool()).await.expect("default"),
            DEFAULT_CPU_TYPE
        );
    }

    #[tokio::test]
    async fn gateway_memory_defaults_to_128() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        assert_eq!(gateway_memory_mib(db.pool()).await.expect("default"), 128);
    }

    #[tokio::test]
    async fn gateway_memory_reads_the_setting() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        set_setting(db.pool(), GATEWAY_MEMORY_MIB_KEY, "256")
            .await
            .expect("write");
        assert_eq!(gateway_memory_mib(db.pool()).await.expect("read"), 256);
    }

    #[tokio::test]
    async fn gateway_memory_ignores_an_invalid_setting() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        for value in [r#""abc""#, "32", "65537", "256.0"] {
            set_setting(db.pool(), GATEWAY_MEMORY_MIB_KEY, value)
                .await
                .expect("write");
            assert_eq!(gateway_memory_mib(db.pool()).await.expect("fallback"), 128);
        }
    }

    #[tokio::test]
    async fn gateway_cpuunits_defaults_to_50_and_reads_the_setting() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        assert_eq!(gateway_cpuunits(db.pool()).await.expect("default"), 50);
        for (value, expected) in [("200", 200), ("0", 50)] {
            set_setting(db.pool(), GATEWAY_CPUUNITS_KEY, value)
                .await
                .expect("write");
            assert_eq!(gateway_cpuunits(db.pool()).await.expect("read"), expected);
        }
    }

    #[tokio::test]
    async fn gateway_swap_defaults_to_128_and_reads_the_setting() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        assert_eq!(gateway_swap_mib(db.pool()).await.expect("default"), 128);
        for (value, expected) in [("0", 0), ("-1", 128)] {
            set_setting(db.pool(), GATEWAY_SWAP_MIB_KEY, value)
                .await
                .expect("write");
            assert_eq!(gateway_swap_mib(db.pool()).await.expect("read"), expected);
        }
    }
}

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
