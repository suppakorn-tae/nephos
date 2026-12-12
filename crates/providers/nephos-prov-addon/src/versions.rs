//! Refreshes the built-in add-on version cache from its manifest sources.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::time::Duration;

use flate2::read::MultiGzDecoder;
use nephos_core::addon::{Manifest, ManifestError, VersionSource};
use semver::Version;
use serde::Deserialize;
use sqlx::PgPool;
use uuid::Uuid;

use crate::{BUILTINS, Builtin};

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
    if locked.is_none() {
        return Ok(());
    }

    // Another process may have finished the refresh while this one fetched.
    let fresh: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT FROM addon_versions WHERE addon_id = $1
             AND resolved_at > now() - interval '24 hours'
         )",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if fresh {
        return Ok(());
    }

    sqlx::query("DELETE FROM addon_versions WHERE addon_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let (tags, values): (Vec<_>, Vec<_>) = versions.into_iter().unzip();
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
struct GoRelease {
    version: String,
    stable: bool,
    files: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    #[serde(alias = "filename")]
    name: String,
}

#[derive(Deserialize)]
struct NodeRelease {
    version: String,
    files: Vec<String>,
    lts: NodeLts,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum NodeLts {
    Codename(String),
    Flag(bool),
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

fn parse(
    addon: &str,
    default_tag: &'static str,
    body: &[u8],
) -> Result<BTreeMap<String, String>, RefreshError> {
    let mut lts = None;
    let versions: BTreeSet<_> = match addon {
        "go" => serde_json::from_slice::<Vec<GoRelease>>(body)?
            .into_iter()
            .filter(|release| {
                let filename = format!("{}.linux-amd64.tar.gz", release.version);
                release.stable && release.files.iter().any(|asset| asset.name == filename)
            })
            .filter_map(|release| release.version.strip_prefix("go").and_then(stable_version))
            .collect(),
        "nodejs" => serde_json::from_slice::<Vec<NodeRelease>>(body)?
            .into_iter()
            .filter(|release| release.files.iter().any(|file| file == "linux-x64"))
            .filter_map(|release| {
                let version = stable_version(release.version.strip_prefix('v')?)?;
                match release.lts {
                    NodeLts::Codename(name) if !name.is_empty() => {
                        lts = lts.take().max(Some(version.clone()));
                    }
                    NodeLts::Flag(false) => {}
                    _ => return None,
                }
                Some(version)
            })
            .collect(),
        "rust" | "python" => serde_json::from_slice::<Vec<GitHubRelease>>(body)?
            .into_iter()
            .filter(|release| !release.draft && !release.prerelease)
            .flat_map(|release| {
                if addon == "rust" {
                    return stable_version(&release.tag_name).into_iter().collect();
                }
                release
                    .assets
                    .iter()
                    .filter_map(|asset| python_version(&asset.name))
                    .collect::<Vec<_>>()
            })
            .collect(),
        "docker" | "nvidia-cuda" => package_versions(addon, body)?,
        _ => return Err(RefreshError::Unsupported),
    };
    let latest = versions
        .last()
        .ok_or(RefreshError::Empty("latest"))?
        .to_string();
    let mut rows: BTreeMap<_, _> = versions
        .into_iter()
        .map(|version| {
            let exact = version.to_string();
            (exact.clone(), exact)
        })
        .collect();
    if default_tag == "stable" {
        rows.insert("stable".into(), latest.clone());
    }
    if let Some(lts) = lts {
        rows.insert("LTS".into(), lts.to_string());
    }
    rows.insert("latest".into(), latest);
    if !rows.contains_key(default_tag) {
        return Err(RefreshError::Empty(default_tag));
    }
    Ok(rows)
}

fn stable_version(value: &str) -> Option<Version> {
    let version = Version::parse(value).ok()?;
    (version.pre.is_empty() && version.build.is_empty()).then_some(version)
}

fn python_version(name: &str) -> Option<Version> {
    let (version, asset) = name.strip_prefix("cpython-")?.split_once('+')?;
    let (_, target) = asset.split_once('-')?;
    match target {
        "x86_64-unknown-linux-gnu-install_only.tar.gz"
        | "x86_64-unknown-linux-gnu-install_only_stripped.tar.gz" => stable_version(version),
        _ => None,
    }
}

fn package_versions(addon: &str, body: &[u8]) -> Result<BTreeSet<Version>, RefreshError> {
    let mut decoded = Vec::new();
    MultiGzDecoder::new(body)
        .take(MAX_BODY as u64 + 1)
        .read_to_end(&mut decoded)?;
    if decoded.len() > MAX_BODY {
        return Err(RefreshError::TooLarge);
    }

    let mut engine = BTreeSet::new();
    let mut cli = BTreeSet::new();
    let mut toolkit = BTreeSet::new();
    let index = std::str::from_utf8(&decoded).map_err(|_| RefreshError::Encoding)?;
    for stanza in index.split("\n\n") {
        let Some(package) = stanza
            .lines()
            .find_map(|line| line.strip_prefix("Package: "))
        else {
            continue;
        };
        let Some(version) = stanza
            .lines()
            .find_map(|line| line.strip_prefix("Version: "))
        else {
            continue;
        };
        match (addon, package) {
            ("docker", "docker-ce" | "docker-ce-cli") => {
                let version = version
                    .strip_prefix("5:")
                    .and_then(|value| value.strip_suffix("-1~ubuntu.24.04~noble"))
                    .and_then(stable_version);
                if package == "docker-ce" {
                    engine.extend(version);
                } else {
                    cli.extend(version);
                }
            }
            ("nvidia-cuda", name) if name.starts_with("cuda-toolkit-") => {
                if let Some(version) = version.strip_suffix("-1").and_then(stable_version)
                    && name == format!("cuda-toolkit-{}-{}", version.major, version.minor)
                {
                    toolkit.insert(version);
                }
            }
            _ => {}
        }
    }
    if addon == "docker" {
        Ok(engine.intersection(&cli).cloned().collect())
    } else {
        Ok(toolkit)
    }
}

#[cfg(test)]
#[path = "versions_tests.rs"]
mod tests;
