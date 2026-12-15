//! Newer-version notes (ADD-10): compares an installed version with the cached offers, no HTTP.

use semver::Version;
use sqlx::PgExecutor;
use uuid::Uuid;

/// The newest cached stable version of `addon_id` when it is newer than `installed`.
///
/// The target is the `latest` alias, else the highest exact cached version.
/// Prereleases are ignored. An unknown add-on or an empty cache gives `None`,
/// as does an installed version that is the same or newer than the cache.
pub async fn newer_version(
    db: impl PgExecutor<'_>,
    addon_id: Uuid,
    installed: &Version,
) -> Result<Option<Version>, sqlx::Error> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT tag, version FROM addon_versions WHERE addon_id = $1")
            .bind(addon_id)
            .fetch_all(db)
            .await?;
    Ok(newer(&rows, installed))
}

fn newer(rows: &[(String, String)], installed: &Version) -> Option<Version> {
    let stable = |value: &str| Version::parse(value).ok().filter(|v| v.pre.is_empty());
    let latest = rows
        .iter()
        .find(|(tag, _)| tag == "latest")
        .and_then(|(_, version)| stable(version));
    let target = latest.or_else(|| rows.iter().filter_map(|(_, v)| stable(v)).max())?;
    (target > *installed).then_some(target)
}

#[cfg(test)]
#[path = "newer_tests.rs"]
mod tests;
