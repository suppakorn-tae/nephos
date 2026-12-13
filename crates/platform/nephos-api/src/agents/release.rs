//! Serves verified agent binaries and advertises the release selected by a live update run.

use std::{convert::Infallible, fs::File, io::Read, path::Path as FsPath, sync::Arc};

use axum::Extension;
use axum::body::{Body, Bytes};
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get};
use nephos_proto::AgentRelease;
use nephos_store::updates::{Release, get_release};
use semver::Version;
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

use super::{AgentError, AgentHost};
use crate::AppState;

// Match the release checker's download limit, including when the cache has changed on disk.
const MAX_AGENT_BYTES: u64 = 128 * 1024 * 1024;
// Keep HTTP write buffers small even on transports that copy data frames.
const CHUNK_BYTES: usize = 64 * 1024;

pub(super) fn download_route() -> MethodRouter<AppState> {
    // Rolling updates target one agent at a time. Share one buffer slot across this router.
    get(download).layer(Extension(Arc::new(Semaphore::new(1))))
}

async fn download(
    _host: AgentHost,
    State(state): State<AppState>,
    Extension(download_slot): Extension<Arc<Semaphore>>,
    version: Result<Path<String>, PathRejection>,
) -> Result<Response, AgentError> {
    let Path(version) = version.map_err(|_| AgentError::ReleaseNotFound)?;
    Version::parse(&version).map_err(|_| AgentError::ReleaseNotFound)?;
    let release = get_release(state.db().pool(), &version)
        .await
        .map_err(|error| AgentError::Internal(error.to_string()))?
        .filter(|release| release.verified_at.is_some())
        .ok_or(AgentError::ReleaseNotFound)?;
    let slot = download_slot
        .try_acquire_owned()
        .map_err(|_| AgentError::Unavailable("an agent release download is already in progress"))?;
    let (sha256, bytes) = tokio::task::spawn_blocking(move || {
        let bytes = read_verified_binary(&release)?;
        Ok::<_, AgentError>((
            release.agent_sha256,
            Bytes::from_owner(DownloadBuffer { bytes, _slot: slot }),
        ))
    })
    .await
    .map_err(|error| AgentError::Internal(error.to_string()))??;

    let length = bytes.len().to_string();
    let chunks = futures::stream::unfold(bytes, |mut bytes| async move {
        if bytes.is_empty() {
            return None;
        }
        let chunk = bytes.split_to(bytes.len().min(CHUNK_BYTES));
        Some((Ok::<_, Infallible>(chunk), bytes))
    });

    Ok((
        [
            (header::CONTENT_TYPE.as_str(), "application/octet-stream"),
            (header::CONTENT_LENGTH.as_str(), length.as_str()),
            (header::CACHE_CONTROL.as_str(), "no-store"),
            ("x-agent-sha256", sha256.as_str()),
        ],
        Body::from_stream(chunks),
    )
        .into_response())
}

// Bytes keeps the permit alive through the last chunk, including chunks still owned by HTTP I/O.
struct DownloadBuffer {
    bytes: Vec<u8>,
    _slot: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for DownloadBuffer {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

fn read_verified_binary(release: &Release) -> Result<Vec<u8>, AgentError> {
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
    let mut file = File::open(path).map_err(|error| cache_error(error.to_string()))?;
    let mut bytes = vec![0; metadata.len() as usize];
    file.read_exact(&mut bytes)
        .map_err(|error| cache_error(error.to_string()))?;
    if file
        .read(&mut [0])
        .map_err(|error| cache_error(error.to_string()))?
        != 0
    {
        return Err(cache_error("binary grew while it was being read".into()));
    }
    if hex::encode(Sha256::digest(&bytes)) != release.agent_sha256 {
        return Err(cache_error(
            "binary does not match the stored SHA-256".into(),
        ));
    }
    Ok(bytes)
}

pub(super) async fn for_host(
    pool: &PgPool,
    host_id: Uuid,
) -> Result<Option<AgentRelease>, AgentError> {
    // The rolling agents step (#697) writes the one current target into steps.agent_host_id.
    let release = sqlx::query_as::<_, (String, String, String, String)>(
        "with active_run as (
            select target_version, state, steps, count(*) over () as active_count
            from update_runs where finished_at is null
         )
         select hosts.agent_version, releases.version, releases.agent_sha256, releases.agent_minisig
         from active_run join releases on version = target_version
         join hosts on hosts.id = $1
         where active_count = 1 and state = 'agents' and steps->'agent_host_id' = to_jsonb(hosts.id)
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
