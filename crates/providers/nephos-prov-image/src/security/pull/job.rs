//! Runs the daily evidence-backed security pull across the offered releases.

use std::time::Duration;

use nephos_store::{SECURITY_EVIDENCE_URL_KEY, get_setting, security_evidence_url};
use pve_client::PveClient;
use reqwest::Url;
use sqlx::PgPool;

use super::{PullConfig, PullOutcome, ReleaseCheck, SecurityPull, evidence, store};
use crate::download::PveImageOps;
use crate::testboot::PveOps;

/// How often the daily security pull pass runs (issue #721: daily).
pub const SECURITY_PULL_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, thiserror::Error)]
pub(super) enum Error {
    #[error(transparent)]
    Store(#[from] nephos_store::Error),
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
    #[error(transparent)]
    Evidence(#[from] evidence::Error),
    #[error(transparent)]
    Pull(#[from] super::Error),
}

/// Runs the security pull using the same guarded client as the other worker jobs.
pub async fn run_security_pull(
    pool: PgPool,
    pve: PveClient,
    config: PullConfig,
    interval: Duration,
    writes_enabled: impl Fn() -> bool,
) {
    let image_ops = PveImageOps::new(pve.clone());
    let vm_ops = PveOps::new(pve);
    let pull = SecurityPull::new(&pool, &image_ops, &vm_ops, config);
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        let result = daily_pass(&pull, &writes_enabled, async |url| {
            evidence::fetch(&evidence::client()?, url).await
        })
        .await;
        if let Err(error) = result {
            tracing::warn!(%error, "daily security build pull pass failed");
        }
    }
}

pub(super) async fn daily_pass(
    pull: &SecurityPull<'_>,
    writes_enabled: impl Fn() -> bool,
    fetch: impl AsyncFnOnce(Url) -> Result<Vec<u8>, evidence::Error>,
) -> Result<usize, Error> {
    let mut lock = pull.pool.begin().await?;
    let acquired: bool = sqlx::query_scalar(
        "select pg_try_advisory_xact_lock(hashtextextended('nephos-image-security-pull', 0))",
    )
    .fetch_one(&mut *lock)
    .await?;
    if !acquired {
        return Ok(0);
    }
    let targets = store::security_targets(pull.pool).await?;
    let url = get_setting(pull.pool, SECURITY_EVIDENCE_URL_KEY)
        .await?
        .ok_or(evidence::Error::Unconfigured)?;
    let value = serde_json::from_str(&url).map_err(evidence::Error::from)?;
    let url = security_evidence_url(&value).map_err(evidence::Error::Invalid)?;
    let feed = evidence::Feed::parse(&fetch(url).await?)?;
    for target in &targets {
        if !writes_enabled() {
            tracing::warn!("security build pulls paused while the cluster is read-only");
            break;
        }
        match check_target(pull, &feed, target).await {
            Ok(outcome) => {
                tracing::debug!(release_id = %target.release_id, ?outcome, "security build check finished")
            }
            Err(error) => {
                tracing::warn!(release_id = %target.release_id, %error, "security build check failed")
            }
        }
    }
    lock.rollback().await?;
    Ok(targets.len())
}

pub(super) async fn check_target(
    pull: &SecurityPull<'_>,
    feed: &evidence::Feed,
    target: &store::Target,
) -> Result<PullOutcome, Error> {
    let Some(current) = store::current_build(pull.pool, target.release_id).await? else {
        return Ok(PullOutcome::NoCurrentBuild);
    };
    let (issues, candidate) = feed.for_target(target, &current.serial)?;
    if let Some(candidate) = &candidate
        && store::conflicts_with_download(
            pull.pool,
            target.release_id,
            candidate,
            &pull.config.shared.storage,
        )
        .await?
    {
        return Err(evidence::Error::Invalid(
            "candidate conflicts with a previously recorded image or was removed",
        )
        .into());
    }
    Ok(pull
        .process_current(
            &ReleaseCheck {
                release_id: target.release_id,
                distro: &target.distro,
                issues: &issues,
                candidate: candidate.as_ref(),
            },
            current,
        )
        .await?)
}
