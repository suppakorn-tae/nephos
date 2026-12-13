//! Refreshes the built-in add-on version cache from its manifest sources.

use std::time::Duration;

use nephos_core::addon::{Manifest, ManifestError, VersionSource};
use semver::Version;
use serde::Deserialize;
use sqlx::{Connection, Either, PgConnection, PgPool, postgres::PgAdvisoryLock};
use uuid::Uuid;

use crate::{BUILTINS, Builtin};

mod parse;
use parse::Snapshot;

const CHECK_INTERVAL: Duration = Duration::from_secs(3600);
const MAX_BODY: usize = 64 * 1024 * 1024;
const DOCKER_RELEASE: &str = "https://download.docker.com/linux/ubuntu/dists/noble/Release";
const CUDA_RELEASE: &str =
    "https://developer.download.nvidia.com/compute/cuda/repos/ubuntu2404/x86_64/Release";
// The Python catalog follows the latest uv release, resolved at refresh time
// so the cached versions and the installer in manifests/python.json advance
// together.
const UV_LATEST_RELEASE: &str = "https://api.github.com/repos/astral-sh/uv/releases/latest";
const UV_CATALOG_PATH: &str = "crates/uv-python-managed/download-metadata.json";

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
    #[error("invalid uv release tag {0}")]
    UvTag(String),
    #[error("uv catalog entry {0} has no download url or build")]
    UvEntry(String),
    #[error("package index does not match the upstream Release checksum and size")]
    PackageChecksum,
    #[error("could not parse the upstream version index: {0}")]
    ParseTask(#[from] tokio::task::JoinError),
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
        refresh_all(&pool, |url| fetch(&client, url)).await;
    }
}

async fn refresh_all<F>(pool: &PgPool, fetch: impl Fn(String) -> F)
where
    F: Future<Output = Result<Vec<u8>, RefreshError>>,
{
    for builtin in BUILTINS {
        if let Err(error) = refresh(pool, builtin, &fetch).await {
            tracing::warn!(addon = builtin.display_name, %error, "add-on version refresh failed");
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
    fetch: impl Fn(String) -> F,
) -> Result<(), RefreshError>
where
    F: Future<Output = Result<Vec<u8>, RefreshError>>,
{
    let manifest = Manifest::from_json(builtin.json)?;
    let VersionSource::Upstream { url } = manifest.version else {
        return Err(RefreshError::Unsupported);
    };

    let mut connection = pool.acquire().await?;
    let candidate: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM addons a WHERE name = $1 AND builtin AND manifest = $2
         AND NOT EXISTS (
             SELECT FROM addon_versions v WHERE v.addon_id = a.id
             AND v.resolved_at > now() - interval '24 hours'
         )",
    )
    .bind(&manifest.name)
    .bind(builtin.json)
    .fetch_optional(&mut *connection)
    .await?;
    let Some(id) = candidate else { return Ok(()) };

    // A session lock serializes workers without holding a write transaction
    // across HTTP and parsing. Closing the session also releases a lock whose
    // acquisition was canceled while the query was in flight.
    connection.close_on_drop();
    let lock = PgAdvisoryLock::new(format!("nephos-addon-versions:{id}"));
    let Either::Left(mut connection) = lock.try_acquire(connection).await? else {
        return Ok(());
    };
    let result = refresh_claimed(&mut connection, id, builtin, &manifest.name, url, fetch).await;
    let released = connection.release_now().await;
    result?;
    released?;
    Ok(())
}

async fn refresh_claimed<F>(
    connection: &mut PgConnection,
    id: Uuid,
    builtin: &Builtin,
    name: &str,
    url: String,
    fetch: impl Fn(String) -> F,
) -> Result<(), RefreshError>
where
    F: Future<Output = Result<Vec<u8>, RefreshError>>,
{
    // Every cached row: the aliases drive the rollback guard, the exact
    // versions tell a partial feed what it must not delete.
    let cached: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT tag, version, resolved_at > now() - interval '24 hours' AS fresh
         FROM addon_versions WHERE addon_id = $1",
    )
    .bind(id)
    .fetch_all(&mut *connection)
    .await?;
    // Another worker may have committed between the candidate check and the claim.
    if cached.iter().any(|(_, _, fresh)| *fresh) {
        return Ok(());
    }

    let body = fetch(url).await?;
    let uv_catalog = if name == "python" {
        Some(fetch(resolve_uv_catalog(&fetch).await?).await?)
    } else {
        None
    };
    let (snapshot, body) = parse_feed(name.into(), builtin.default_tag, body, uv_catalog).await?;
    let package_release = match name {
        "docker" => Some((DOCKER_RELEASE, "stable/binary-amd64/Packages.gz")),
        "nvidia-cuda" => Some((CUDA_RELEASE, "Packages.gz")),
        _ => None,
    };
    if let Some((url, path)) = package_release {
        let release = fetch(url.into()).await?;
        verify_package_index(connection, &release, path, &body).await?;
    }

    const ALIASES: [&str; 3] = ["latest", "stable", "LTS"];
    // An alias may only move backward when the source's verified offered set
    // shows the cached target is withdrawn. A feed without such evidence
    // never proves withdrawal, so it keeps the newer of the cached and
    // offered alias targets instead of rolling backward.
    let mut kept_aliases: Vec<(String, Version)> = Vec::new();
    for (tag, value, _) in &cached {
        if !ALIASES.contains(&tag.as_str()) {
            continue;
        }
        let Ok(target) = Version::parse(value) else {
            continue;
        };
        if snapshot.offered.is_some() {
            if let Some(next) = snapshot.rows.get(tag)
                && next < &target
                && !snapshot.withdrawn(&target)
            {
                return Err(RefreshError::AliasRollback(tag.clone(), target));
            }
        } else if snapshot.rows.get(tag).is_none_or(|next| next < &target) {
            kept_aliases.push((tag.clone(), target));
        }
    }
    // A feed without withdrawal evidence for a cached exact version cannot
    // delete it: a partial or truncated response may still leave it
    // installable upstream.
    let kept: Vec<(String, Version)> = cached
        .iter()
        .filter(|(tag, _, _)| !ALIASES.contains(&tag.as_str()))
        .filter_map(|(tag, value, _)| {
            Version::parse(value)
                .ok()
                .map(|version| (tag.clone(), version))
        })
        .filter(|(tag, version)| !snapshot.rows.contains_key(tag) && !snapshot.withdrawn(version))
        .collect();

    let mut rows = snapshot.rows;
    rows.extend(kept);
    rows.extend(kept_aliases);
    let (tags, values): (Vec<_>, Vec<_>) = rows
        .into_iter()
        .map(|(tag, version)| (tag, version.to_string()))
        .unzip();
    let mut tx = connection.begin().await?;
    sqlx::query("SET LOCAL lock_timeout = '500ms'")
        .execute(&mut *tx)
        .await?;
    let locked: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM addons
         WHERE id = $1 AND builtin AND manifest = $2 AND name = $3 FOR NO KEY UPDATE",
    )
    .bind(id)
    .bind(builtin.json)
    .bind(name)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(id) = locked else { return Ok(()) };

    sqlx::query("DELETE FROM addon_versions WHERE addon_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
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

#[derive(Deserialize)]
struct UvLatestRelease {
    tag_name: String,
}

/// The catalog URL of the latest stable uv release, validated as a plain
/// three-part version so a malformed tag can never shape a request.
async fn resolve_uv_catalog<F, Fut>(fetch: &F) -> Result<String, RefreshError>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<Vec<u8>, RefreshError>>,
{
    let body = fetch(UV_LATEST_RELEASE.into()).await?;
    let release: UvLatestRelease = serde_json::from_slice(&body)?;
    let tag = release.tag_name;
    let parts: Vec<_> = tag.split('.').collect();
    if parts.len() != 3
        || !parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return Err(RefreshError::UvTag(tag));
    }
    Ok(format!(
        "https://raw.githubusercontent.com/astral-sh/uv/{tag}/{UV_CATALOG_PATH}"
    ))
}

async fn parse_feed(
    addon: String,
    default_tag: &'static str,
    body: Vec<u8>,
    uv_catalog: Option<Vec<u8>>,
) -> Result<(Snapshot, Vec<u8>), RefreshError> {
    tokio::task::spawn_blocking(move || {
        let snapshot = parse::parse(&addon, default_tag, &body, uv_catalog.as_deref())?;
        Ok((snapshot, body))
    })
    .await?
}

async fn verify_package_index(
    connection: &mut PgConnection,
    release: &[u8],
    path: &str,
    body: &[u8],
) -> Result<(), RefreshError> {
    if release.len() > 256 * 1024 {
        return Err(RefreshError::PackageChecksum);
    }
    let release = std::str::from_utf8(release).map_err(|_| RefreshError::Encoding)?;
    let mut checksums = release
        .lines()
        .skip_while(|line| *line != "SHA256:")
        .skip(1)
        .take_while(|line| line.starts_with(' '))
        .filter_map(|line| {
            let mut fields = line.split_ascii_whitespace();
            let (digest, size, file) = (fields.next()?, fields.next()?, fields.next()?);
            (file == path && fields.next().is_none()).then_some((digest, size))
        });
    let (digest, size) = checksums.next().ok_or(RefreshError::PackageChecksum)?;
    if checksums.next().is_some() || size.parse() != Ok(body.len()) || digest.len() != 64 {
        return Err(RefreshError::PackageChecksum);
    }
    // PostgreSQL provides SHA-256 without adding another dependency to the provider.
    let matches: bool = sqlx::query_scalar("SELECT encode(sha256($1::bytea), 'hex') = $2")
        .bind(body)
        .bind(digest)
        .fetch_one(connection)
        .await?;
    matches.then_some(()).ok_or(RefreshError::PackageChecksum)
}

#[cfg(test)]
#[path = "versions/refresh_tests.rs"]
mod refresh_tests;
#[cfg(test)]
#[path = "versions_tests.rs"]
mod tests;
