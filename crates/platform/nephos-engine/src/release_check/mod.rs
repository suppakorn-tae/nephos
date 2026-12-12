//! Daily and on-demand checks for a signed Nephos agent release.

mod feed;
#[cfg(test)]
mod tests;

use std::{
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use minisign_verify::{PublicKey, Signature};
use nephos_store::updates::{Release, get_release, insert_release};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, postgres::PgAdvisoryLock};
use time::OffsetDateTime;

use self::feed::{AGENT, CHECKSUM, Entry, Feed, Files, SIGNATURE};

const PUBLIC_KEY: &str = include_str!("../../../../../deploy/nephos-release.pub");
const LATEST_URL: &str = "https://api.github.com/repos/suppakorn-tae/nephos/releases/latest";
const DOWNLOAD_BASE: &str = "https://github.com/suppakorn-tae/nephos/releases/download";
const INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// A failed release check. Failed verification never publishes an agent.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("GitHub release request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("invalid GitHub release response: {0}")]
    Feed(#[from] serde_json::Error),
    #[error("invalid release: {0}")]
    InvalidRelease(&'static str),
    #[error("agent SHA-256 checksum failed")]
    Checksum,
    #[error("agent minisign verification failed")]
    Signature,
    #[error("release cache: {0}")]
    Cache(#[from] io::Error),
    #[error("could not discard the release cache after {check}: {source}")]
    Cleanup {
        check: Box<Error>,
        source: io::Error,
    },
    #[error("release database: {0}")]
    Database(#[from] sqlx::Error),
    #[error("release store: {0}")]
    Store(#[from] nephos_store::Error),
    #[error("release check task: {0}")]
    Task(#[from] tokio::task::JoinError),
}

/// Run a release check immediately and every 24 hours thereafter.
pub async fn run(pool: PgPool) {
    let mut ticker = tokio::time::interval(INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        let _ = check_now(&pool).await;
    }
}

/// Check GitHub immediately, returning the latest release after verification.
/// A failure is recorded in the panel log and returned to the caller.
pub async fn check_now(pool: &PgPool) -> Result<Option<Release>, Error> {
    let pool = pool.clone();
    // Complete the check even if the caller disconnects while it is running.
    tokio::spawn(async move {
        let result = check_github(&pool).await;
        if let Err(error) = &result {
            tracing::warn!(%error, "agent release check failed");
        }
        result
    })
    .await?
}

async fn check_github(pool: &PgPool) -> Result<Option<Release>, Error> {
    let client = reqwest::Client::builder()
        .user_agent("nephos-release-check")
        .https_only(true)
        .timeout(Duration::from_secs(120))
        .build()?;
    let feed = Feed {
        client: &client,
        latest_url: LATEST_URL,
        download_base: DOWNLOAD_BASE,
    };
    let data_dir = std::env::var_os("NEPHOS_DATA_DIR")
        .map_or_else(|| PathBuf::from("/var/lib/nephos"), PathBuf::from);
    if !data_dir.is_absolute() {
        return Err(Error::InvalidRelease("NEPHOS_DATA_DIR must be absolute"));
    }
    check(pool, &feed, &data_dir, PUBLIC_KEY).await
}

async fn check(
    pool: &PgPool,
    feed: &Feed<'_>,
    data_dir: &Path,
    public_key: &'static str,
) -> Result<Option<Release>, Error> {
    // Hold the session lock through cleanup even when PostgreSQL rejects the insert.
    let lock = PgAdvisoryLock::new("nephos:agent-release");
    let mut conn = lock.acquire(pool.acquire().await?).await?;
    let Some(entry) = feed.latest().await? else {
        return Ok(None);
    };
    let version = version(&entry.tag_name)?;
    let cache = data_dir.join("releases").join(&entry.tag_name);
    let agent_path = cache.join(AGENT);
    if let Some(release) = get_release(&mut *conn, &version).await? {
        if release.verified_at.is_some()
            && Path::new(&release.agent_path) == agent_path
            && tokio::fs::metadata(&agent_path).await?.is_file()
        {
            return Ok(Some(release));
        }
        return Err(Error::InvalidRelease("stored agent cache is unavailable"));
    }

    match cache_release(&mut conn, feed, entry, version, &cache, public_key).await {
        Ok(release) => Ok(Some(release)),
        Err(check) => match tokio::fs::remove_dir_all(&cache).await {
            Ok(()) => Err(check),
            Err(source) if source.kind() == io::ErrorKind::NotFound => Err(check),
            Err(source) => Err(Error::Cleanup {
                check: Box::new(check),
                source,
            }),
        },
    }
}

async fn cache_release(
    conn: &mut PgConnection,
    feed: &Feed<'_>,
    entry: Entry,
    version: String,
    cache: &Path,
    public_key: &'static str,
) -> Result<Release, Error> {
    entry.require_agent_assets()?;
    // Recover a directory published before the process could record the release.
    let downloaded = if tokio::fs::try_exists(cache).await? {
        None
    } else {
        Some(feed.download(&entry).await?)
    };
    let cache = cache.to_owned();
    let release = tokio::task::spawn_blocking(move || {
        verify_and_cache(entry, version, &cache, downloaded, public_key)
    })
    .await??;
    insert_release(conn, &release).await?;
    tracing::info!(version = %release.version, "verified agent release cached");
    Ok(release)
}

fn version(tag: &str) -> Result<String, Error> {
    let parsed = tag
        .strip_prefix('v')
        .and_then(|v| semver::Version::parse(v).ok())
        .filter(|v| v.pre.is_empty());
    match parsed {
        Some(version) => Ok(version.to_string()),
        None => Err(Error::InvalidRelease(
            "expected a stable v-prefixed version tag",
        )),
    }
}

fn verify_and_cache(
    entry: Entry,
    version: String,
    cache: &Path,
    downloaded: Option<Files>,
    public_key: &str,
) -> Result<Release, Error> {
    let is_new = downloaded.is_some();
    let files = match downloaded {
        Some(files) => files,
        None => Files {
            agent: fs::read(cache.join(AGENT))?,
            checksum: fs::read(cache.join(CHECKSUM))?,
            signature: fs::read(cache.join(SIGNATURE))?,
        },
    };
    let checksum = hex::encode(Sha256::digest(&files.agent));
    let checksum_file = std::str::from_utf8(&files.checksum).map_err(|_| Error::Checksum)?;
    if !checksum_file
        .trim_end()
        .eq_ignore_ascii_case(&format!("{checksum}  {AGENT}"))
    {
        return Err(Error::Checksum);
    }
    let signature = std::str::from_utf8(&files.signature).map_err(|_| Error::Signature)?;
    let parsed = Signature::decode(signature).map_err(|_| Error::Signature)?;
    let key = PublicKey::decode(public_key).map_err(|_| Error::Signature)?;
    if parsed.trusted_comment() != format!("nephos-node {}", entry.tag_name) {
        return Err(Error::Signature);
    }
    key.verify(&files.agent, &parsed, false)
        .map_err(|_| Error::Signature)?;

    let path = cache.join(AGENT);
    let agent_path = path
        .to_str()
        .ok_or(Error::InvalidRelease("agent path is not UTF-8"))?;
    if is_new {
        let parent = cache
            .parent()
            .ok_or(Error::InvalidRelease("cache has no parent"))?;
        fs::create_dir_all(parent)?;
        let staging = tempfile::tempdir_in(parent)?;
        for (name, bytes) in [
            (AGENT, &files.agent),
            (CHECKSUM, &files.checksum),
            (SIGNATURE, &files.signature),
        ] {
            let mut file = File::create(staging.path().join(name))?;
            file.write_all(bytes)?;
            file.sync_all()?;
        }
        File::open(staging.path())?.sync_all()?;
        fs::rename(staging.path(), cache)?;
        File::open(parent)?.sync_all()?;
    }
    Ok(Release {
        version,
        notes: entry.body.unwrap_or_default(),
        published_at: entry.published_at,
        agent_sha256: checksum,
        agent_minisig: signature.to_owned(),
        agent_path: agent_path.to_owned(),
        verified_at: Some(OffsetDateTime::now_utc()),
    })
}
