//! Pre-flight checks for an update run: host health, free disk and protocol compatibility.

use nephos_store::gateways::HEALTHY_WITHIN;
use semver::Version;
use serde_json::json;
use sqlx::PgPool;
use time::OffsetDateTime;

use super::{Config, Detail};

/// Free space the data directory needs unless configured otherwise: 2 GiB.
pub(super) const DEFAULT_MIN_FREE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Every enrolled host must have reported within [`HEALTHY_WITHIN`]. No hosts
/// at all fails too: nothing can then show the cluster is healthy.
pub(super) async fn hosts(pool: &PgPool) -> Result<Detail, Detail> {
    let rows: Vec<(String, Option<OffsetDateTime>)> =
        sqlx::query_as("SELECT name, agent_seen_at FROM hosts ORDER BY name")
            .fetch_all(pool)
            .await
            .map_err(|e| Detail::new(format!("cannot read hosts: {e}")))?;
    if rows.is_empty() {
        return Err(Detail::new("no hosts are enrolled"));
    }
    let limit = OffsetDateTime::now_utc() - HEALTHY_WITHIN;
    let silent: Vec<&str> = rows
        .iter()
        .filter(|(_, seen)| seen.is_none_or(|at| at < limit))
        .map(|(name, _)| name.as_str())
        .collect();
    if silent.is_empty() {
        return Ok(Detail::new(format!("{} hosts reporting", rows.len())));
    }
    Err(
        Detail::new(format!("hosts not reporting: {}", silent.join(", ")))
            .with("hosts", json!(silent)),
    )
}

/// The panel data directory needs `min_free_bytes` available to unprivileged use.
pub(super) fn disk(config: &Config) -> Result<Detail, Detail> {
    let stat = rustix::fs::statvfs(&config.data_dir).map_err(|e| {
        Detail::new(format!(
            "cannot read free disk of {}: {e}",
            config.data_dir.display()
        ))
    })?;
    let free = stat.f_bavail.saturating_mul(stat.f_frsize);
    let detail = Detail::new(format!(
        "{free} bytes free in {}, {} needed",
        config.data_dir.display(),
        config.min_free_bytes
    ))
    .with("free_bytes", json!(free));
    if free < config.min_free_bytes {
        return Err(detail);
    }
    Ok(detail)
}

/// A release carries no protocol field, so compatibility follows the SemVer
/// rule: the target is newer than the running panel and has the same major
/// (a major bump changes the protocol on both ends together, which the rolling
/// update cannot do). An unparsable version fails.
pub(super) fn protocol(config: &Config, target: &str) -> Result<Detail, Detail> {
    let parse = |v: &str| {
        Version::parse(v.trim_start_matches('v'))
            .map_err(|e| Detail::new(format!("version {v:?} is not SemVer: {e}")))
    };
    let current = parse(&config.current_version)?;
    let target = parse(target)?;
    if target <= current {
        return Err(Detail::new(format!(
            "target {target} is not newer than the running {current}"
        )));
    }
    if target.major != current.major {
        return Err(Detail::new(format!(
            "target {target} changes the major version of {current}; update by hand"
        )));
    }
    Ok(Detail::new(format!("{current} to {target} is compatible")))
}
