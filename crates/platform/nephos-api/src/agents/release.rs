//! Serves verified agent binaries and advertises the release selected by a live update run.

use std::{fs::File, io::Read, path::Path as FsPath};

use axum::extract::{Path, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use nephos_proto::AgentRelease;
use nephos_store::updates::{Release, get_release};
use semver::Version;
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use super::{AgentError, AgentHost};
use crate::AppState;

// Match the release checker's download limit, including when the cache has changed on disk.
const MAX_AGENT_BYTES: u64 = 128 * 1024 * 1024;

pub(super) async fn download(
    _host: AgentHost,
    State(state): State<AppState>,
    Path(version): Path<String>,
) -> Result<Response, AgentError> {
    let release = get_release(state.db().pool(), &version)
        .await
        .map_err(|error| AgentError::Internal(error.to_string()))?
        .filter(|release| release.verified_at.is_some())
        .ok_or(AgentError::ReleaseNotFound)?;
    let (sha256, bytes) = tokio::task::spawn_blocking(move || read_verified_binary(release))
        .await
        .map_err(|error| AgentError::Internal(error.to_string()))??;

    Ok((
        [
            (header::CONTENT_TYPE.as_str(), "application/octet-stream"),
            (header::CACHE_CONTROL.as_str(), "no-store"),
            ("x-agent-sha256", sha256.as_str()),
        ],
        bytes,
    )
        .into_response())
}

fn read_verified_binary(release: Release) -> Result<(String, Vec<u8>), AgentError> {
    let cache_error =
        |error| AgentError::Internal(format!("agent release {} cache: {error}", release.version));
    let path = FsPath::new(&release.agent_path);
    if !path.is_absolute() {
        return Err(cache_error("expected an absolute path".into()));
    }
    let metadata = path
        .metadata()
        .map_err(|error| cache_error(error.to_string()))?;
    if !metadata.is_file() || metadata.len() > MAX_AGENT_BYTES {
        return Err(cache_error(
            "expected a regular file within the release size limit".into(),
        ));
    }
    let file = File::open(path).map_err(|error| cache_error(error.to_string()))?;
    let mut bytes = Vec::new();
    file.take(MAX_AGENT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| cache_error(error.to_string()))?;
    if bytes.len() as u64 > MAX_AGENT_BYTES {
        return Err(cache_error("binary exceeds the release size limit".into()));
    }
    if hex::encode(Sha256::digest(&bytes)) != release.agent_sha256 {
        return Err(cache_error(
            "binary does not match the stored SHA-256".into(),
        ));
    }
    Ok((release.agent_sha256, bytes))
}

pub(super) async fn for_host(
    pool: &PgPool,
    host_id: Uuid,
) -> Result<Option<AgentRelease>, AgentError> {
    // The rolling agents step (#697) writes the one current target into steps.agent_host_id.
    let release = sqlx::query_as::<_, (String, String, String, String)>(
        "with active_run as (
            select target_version, steps, count(*) over () as active_count
            from update_runs where state = 'agents' and finished_at is null
         )
         select hosts.agent_version, releases.version, releases.agent_sha256, releases.agent_minisig
         from active_run join releases on version = target_version
         join hosts on hosts.id = $1
         where active_count = 1 and steps->'agent_host_id' = to_jsonb(hosts.id)
           and verified_at is not null and hosts.agent_version is not null",
    )
    .bind(host_id)
    .fetch_optional(pool)
    .await?;
    Ok(release.and_then(|(current, version, sha256, minisig)| {
        let current = Version::parse(&current).ok()?;
        let target = Version::parse(&version).ok()?;
        (target.cmp_precedence(&current).is_gt()
            && sha256.len() == 64
            && sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
            && !minisig.trim().is_empty())
        .then_some(AgentRelease {
            version,
            sha256,
            minisig,
        })
    }))
}
