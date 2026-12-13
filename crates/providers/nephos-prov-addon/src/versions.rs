//! Refreshes the built-in add-on version cache from its manifest sources.

use std::time::Duration;

use nephos_core::addon::{Manifest, ManifestError, VersionSource};
use semver::Version;
use sqlx::PgPool;
use uuid::Uuid;

use crate::{BUILTINS, Builtin};

mod parse;
use parse::parse;

const CHECK_INTERVAL: Duration = Duration::from_secs(3600);
const MAX_BODY: usize = 64 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
enum RefreshError {
    #[error(transparent)]
    Manifest(#[from] ManifestError),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error("unexpected HTTP status {0}")]
    Status(reqwest::StatusCode),
    #[error("upstream version index exceeds {MAX_BODY} bytes")]
    TooLarge,
    #[error("invalid JSON version index: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid gzip package index: {0}")]
    Gzip(#[from] std::io::Error),
    #[error("package index is not UTF-8")]
    Encoding,
    #[error("unsupported upstream version source")]
    Unsupported,
    #[error("upstream index has no matching versions for tag {0}")]
    Empty(&'static str),
    #[error("skipped package stanza {0} with a missing, duplicate or invalid {1} field")]
    PackageField(usize, &'static str),
    #[error("skipped unparseable upstream version {0:?}")]
    Version(String),
    #[error("skipped Node.js version {0:?} with an invalid LTS marker")]
    Lts(String),
    #[error("upstream index would roll back tag {0} from {1}")]
    AliasRollback(String, Version),
}

/// Refreshes on startup and checks hourly for caches at least 24 hours old.
pub async fn run(pool: PgPool) {
    let client = match reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .user_agent("Nephos addon version cache")
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            tracing::warn!(%error, "could not start add-on version refresh");
            return;
        }
    };

    let mut ticker = tokio::time::interval(CHECK_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        for builtin in BUILTINS {
            if let Err(error) = refresh(&pool, builtin, |url| fetch(&client, url)).await {
                tracing::warn!(addon = builtin.display_name, %error, "add-on version refresh failed");
            }
        }
    }
}

async fn fetch(client: &reqwest::Client, url: String) -> Result<Vec<u8>, RefreshError> {
    let mut response = client.get(url).send().await?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(RefreshError::Status(response.status()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > MAX_BODY {
            return Err(RefreshError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn refresh<F>(
    pool: &PgPool,
    builtin: &Builtin,
    fetch: impl FnOnce(String) -> F,
) -> Result<(), RefreshError>
where
    F: Future<Output = Result<Vec<u8>, RefreshError>>,
{
    let manifest = Manifest::from_json(builtin.json)?;
    let VersionSource::Upstream { url } = manifest.version else {
        return Err(RefreshError::Unsupported);
    };

    // Use only the bundled source and verify that this row still uses it.
    let candidate: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM addons a WHERE name = $1 AND builtin AND manifest = $2
         AND NOT EXISTS (
             SELECT FROM addon_versions v WHERE v.addon_id = a.id
             AND v.resolved_at > now() - interval '24 hours'
         )",
    )
    .bind(&manifest.name)
    .bind(builtin.json)
    .fetch_optional(pool)
    .await?;
    let Some(id) = candidate else { return Ok(()) };

    let body = fetch(url).await?;
    // A skipped malformed entry makes the snapshot unsafe to replace as a whole.
    let versions = parse(&manifest.name, builtin.default_tag, &body)?;

    let mut tx = pool.begin().await?;
    let locked: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM addons
         WHERE id = $1 AND builtin AND manifest = $2 AND name = $3 FOR NO KEY UPDATE",
    )
    .bind(id)
    .bind(builtin.json)
    .bind(&manifest.name)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(id) = locked else { return Ok(()) };
    let cached: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT tag, version, resolved_at > now() - interval '24 hours' AS fresh
         FROM addon_versions WHERE addon_id = $1
         AND (tag IN ('latest', 'stable', 'LTS') OR resolved_at > now() - interval '24 hours')",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    // Another process may have finished the refresh while this one fetched.
    if cached.iter().any(|(_, _, fresh)| *fresh) {
        return Ok(());
    }
    // A well-formed prefix of an index can still be missing newer releases.
    for (tag, value, _) in cached {
        if !versions.is_empty()
            && let Ok(cached) = Version::parse(&value)
            && versions.get(&tag) < Some(&cached)
        {
            return Err(RefreshError::AliasRollback(tag, cached));
        }
    }

    sqlx::query("DELETE FROM addon_versions WHERE addon_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let (tags, values): (Vec<_>, Vec<_>) = versions
        .into_iter()
        .map(|(tag, version)| (tag, version.to_string()))
        .unzip();
    sqlx::query(
        "INSERT INTO addon_versions (addon_id, tag, version)
         SELECT $1, tag, version FROM unnest($2::text[], $3::text[]) AS v(tag, version)",
    )
    .bind(id)
    .bind(tags)
    .bind(values)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
#[path = "versions_tests.rs"]
mod tests;
