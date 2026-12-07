//! Release tracker: reads enabled sources' release indexes, parses them and
//! adds new releases as families (IMG-04).
//!
//! Running the tracker twice on the same indexes is idempotent: the same
//! releases are offered and the same default release is selected.

mod parser;

#[cfg(test)]
mod tests;

use self::parser::{ParsedRelease, PullReason};
use super::sources::Error;
use super::sources::Source;
use super::sources::model::ImageTrack;
use super::sources::store;
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

/// The outcome of processing one source.
#[derive(Debug)]
pub struct SourceResult {
    /// The source that was processed.
    pub source_id: Uuid,
    /// The source's name.
    pub source_name: String,
    /// How many releases from the index matched the source's track.
    pub parsed: usize,
    /// Releases newly added as families, with why each was pulled.
    pub added: Vec<AddedRelease>,
}

/// A release newly added as a family and the reason it was pulled.
#[derive(Debug)]
pub struct AddedRelease {
    /// The new release's id.
    pub release_id: Uuid,
    /// The release version.
    pub version: String,
    /// Why the release was pulled.
    pub reason: PullReason,
}

/// The tracker job.
pub struct Tracker;

impl Tracker {
    /// Processes one enabled source from already-fetched index content.
    ///
    /// This is the testable entry point: tests feed it recorded index files
    /// instead of making real HTTP requests.
    pub async fn process_source(
        pool: &PgPool,
        source: &Source,
        content: &str,
    ) -> Result<SourceResult> {
        let parsed = parser::parse_index(content).map_err(|e| Error::IndexParse(e.to_string()))?;
        let today = OffsetDateTime::now_utc().date();

        let mut active: Vec<(Uuid, String)> = vec![]; // (release_id, version)
        let mut added = Vec::new();

        for release in &parsed {
            if !matches_track(release, &source.track) {
                continue;
            }
            let existing = store::get_release_by_version(pool, source.id, &release.version).await?;
            let (release_id, reason) = match existing {
                Some(existing) => {
                    // Keep the end-of-standard-support date in sync with the index.
                    if existing.eol_standard != release.eol_standard {
                        sqlx::query("update image_releases set eol_standard = $1 where id = $2")
                            .bind(release.eol_standard)
                            .bind(existing.id)
                            .execute(pool)
                            .await?;
                    }
                    let reason = if release
                        .eol_standard
                        .map(|eol| eol <= today)
                        .unwrap_or(false)
                    {
                        Some(PullReason::Eol)
                    } else {
                        None
                    };
                    (existing.id, reason)
                }
                None => {
                    let release_id = store::create_release(
                        pool,
                        source.id,
                        &store::NewRelease {
                            distro: source.distro.clone(),
                            release: release.version.clone(),
                            codename: release.codename.clone(),
                            display_name: release.display_name.clone(),
                            eol_standard: release.eol_standard,
                            offered: false,
                            login_user: Some(source.default_login_user.clone()),
                            keep_builds: source.keep_builds,
                        },
                    )
                    .await?
                    .id;
                    (release_id, Some(PullReason::NewRelease))
                }
            };
            if let Some(reason) = reason {
                added.push(AddedRelease {
                    release_id,
                    version: release.version.clone(),
                    reason,
                });
            }
            active.push((release_id, release.version.clone()));
        }

        // Offered: among the active releases, the newest `offered` are offered.
        active.sort_by_key(|(_, v)| std::cmp::Reverse(version_key(v)));
        // Reset every release for this source first so the result is stable
        // across re-runs (ARC-03: idempotent).
        sqlx::query("update image_releases set offered = false where source_id = $1")
            .bind(source.id)
            .execute(pool)
            .await?;
        let offered = source.offered as usize;
        for (index, (release_id, _)) in active.iter().enumerate() {
            store::set_release_offered(pool, *release_id, index < offered).await?;
        }

        // Default release: the newest active release.
        if let Some((release_id, _)) = active.first() {
            store::set_source_default_release(pool, source.id, Some(*release_id)).await?;
        } else {
            store::set_source_default_release(pool, source.id, None).await?;
        }

        Ok(SourceResult {
            source_id: source.id,
            source_name: source.name.clone(),
            parsed: active.len(),
            added,
        })
    }

    /// Runs the tracker against every enabled source, fetching each index over
    /// HTTP.
    pub async fn run(pool: &PgPool) -> Result<Vec<SourceResult>> {
        let sources = store::list_sources(pool, true).await?;
        let client = reqwest::Client::new();
        let mut results = Vec::with_capacity(sources.len());
        for source in sources {
            let Some(index_url) = &source.index_url else {
                continue;
            };
            let content = client.get(index_url).send().await?.text().await?;
            let result = Self::process_source(pool, &source, &content).await?;
            let parsed = result.parsed;
            let added_len = result.added.len();
            results.push(result);
            tracing::info!(
                source_id = %source.id,
                source = %source.name,
                parsed = parsed,
                added = added_len,
                "tracker processed source"
            );
        }
        Ok(results)
    }
}

/// Whether a parsed release matches the source's track.
fn matches_track(release: &ParsedRelease, track: &ImageTrack) -> bool {
    match track {
        ImageTrack::All => true,
        ImageTrack::Lts => release.track.as_deref() == Some("lts"),
        ImageTrack::Stable => release.track.as_deref() == Some("stable"),
    }
}

/// Turns a version like `26.04` into `[26, 4]` so versions sort correctly.
fn version_key(version: &str) -> Vec<u32> {
    version
        .split('.')
        .filter_map(|part| part.parse::<u32>().ok())
        .collect()
}

/// Result type alias used across the tracker module.
pub type Result<T> = std::result::Result<T, Error>;
