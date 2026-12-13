//! Runs the daily evidence-backed security pull across the offered releases.

use std::time::Duration;

use nephos_store::{SECURITY_EVIDENCE_URL_KEY, get_setting, security_evidence_url};
use pve_client::PveClient;
use reqwest::Url;
use sqlx::PgPool;

use super::{CandidateBuild, PullConfig, PullOutcome, ReleaseCheck, SecurityPull, evidence, store};
use crate::download::PveImageOps;
use crate::security::SecurityIssue;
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
        let _ = daily_pass(&pull, &writes_enabled, async |url| {
            evidence::fetch(&evidence::client()?, url).await
        })
        .await;
    }
}

pub(super) async fn daily_pass(
    pull: &SecurityPull<'_>,
    writes_enabled: impl Fn() -> bool,
    fetch: impl AsyncFnOnce(Url) -> Result<Vec<u8>, evidence::Error>,
) -> Result<usize, Error> {
    locked_pass(pull, &writes_enabled, fetch)
        .await
        .inspect_err(|error| tracing::warn!(%error, "daily security build pull pass failed"))
}

async fn locked_pass(
    pull: &SecurityPull<'_>,
    writes_enabled: &impl Fn() -> bool,
    fetch: impl AsyncFnOnce(Url) -> Result<Vec<u8>, evidence::Error>,
) -> Result<usize, Error> {
    if !writes_enabled() {
        tracing::warn!("security build pulls paused while the cluster is read-only");
        return Ok(0);
    }
    let mut lock = pull.pool.begin().await?;
    let result = async {
        let acquired: bool = sqlx::query_scalar(
            "select pg_try_advisory_xact_lock(hashtextextended('nephos-image-security-pull', 0))",
        )
        .fetch_one(&mut *lock)
        .await?;
        if !acquired {
            return Ok(0);
        }
        run_locked_pass(pull, writes_enabled, fetch).await
    }
    .await;
    lock.rollback().await?;
    result
}

async fn run_locked_pass(
    pull: &SecurityPull<'_>,
    writes_enabled: &impl Fn() -> bool,
    fetch: impl AsyncFnOnce(Url) -> Result<Vec<u8>, evidence::Error>,
) -> Result<usize, Error> {
    let targets = store::security_targets(pull.pool).await?;
    let url = get_setting(pull.pool, SECURITY_EVIDENCE_URL_KEY)
        .await?
        .ok_or(evidence::Error::Unconfigured)?;
    let value = serde_json::from_str(&url).map_err(evidence::Error::from)?;
    if value == serde_json::Value::Null {
        return Err(evidence::Error::Unconfigured.into());
    }
    let url = security_evidence_url(&value).map_err(evidence::Error::Invalid)?;
    let feed = evidence::Feed::parse(&fetch(url).await?)?;

    // Finish validating the snapshot and preparing every release before
    // any of them can start a download.
    let mut checks = Vec::with_capacity(targets.len());
    for target in &targets {
        checks.push(prepare_target(pull, &feed, target).await?);
    }
    for (target, check) in targets.iter().zip(checks) {
        if !writes_enabled() {
            tracing::warn!("security build pulls paused while the cluster is read-only");
            break;
        }
        match check.run(pull, target, writes_enabled).await {
            Ok(outcome) => {
                tracing::debug!(release_id = %target.release_id, ?outcome, "security build check finished")
            }
            Err(error) => {
                tracing::warn!(release_id = %target.release_id, %error, "security build check failed")
            }
        }
    }
    Ok(targets.len())
}

enum Work {
    UnsupportedManifest,
    MissingRelease,
    NoCurrentBuild,
    RecordFixes(store::PendingBuild),
    Resume(store::PendingBuild, CandidateBuild),
    Compare {
        current: store::CurrentBuild,
        issues: Vec<SecurityIssue>,
        candidate: Option<CandidateBuild>,
    },
}

async fn prepare_target(
    pull: &SecurityPull<'_>,
    feed: &evidence::Feed,
    target: &store::Target,
) -> Result<Work, Error> {
    let evidence = match feed.for_target(target) {
        Ok(Some(evidence)) => Some(evidence),
        Ok(None) => return Ok(Work::UnsupportedManifest),
        Err(evidence::Error::MissingRelease) => None,
        Err(error) => return Err(error.into()),
    };
    let pending = match store::pending_build(pull.pool, target.release_id).await? {
        // A newer snapshot can drop the serial or release after test boot.
        Some(build) if build.filename.is_some() && build.tested => {
            return Ok(Work::RecordFixes(build));
        }
        pending => pending,
    };
    let Some(evidence) = evidence else {
        return Ok(Work::MissingRelease);
    };
    let current = store::current_build(pull.pool, target.release_id).await?;
    if current.is_none()
        && pending
            .as_ref()
            .is_none_or(|pending| pending.filename.is_none())
    {
        return Ok(Work::NoCurrentBuild);
    }
    let candidate = evidence.candidate(
        target.release_id,
        current
            .as_ref()
            .map(|current| current.serial.as_str())
            .unwrap_or_default(),
        pending.as_ref().map(|pending| pending.serial.as_str()),
    )?;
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
    let candidate = match (pending, candidate) {
        (Some(pending), Some(candidate)) if pending.filename.is_some() => {
            if pending.filename.as_deref() != Some(&candidate.image.filename) {
                return Err(
                    evidence::Error::Invalid("interrupted build's image identity changed").into(),
                );
            }
            return Ok(Work::Resume(pending, candidate));
        }
        (_, candidate) => candidate,
    };
    let Some(current) = current else {
        return Ok(Work::NoCurrentBuild);
    };
    Ok(Work::Compare {
        current,
        issues: evidence.issues,
        candidate,
    })
}

impl Work {
    async fn run(
        self,
        pull: &SecurityPull<'_>,
        target: &store::Target,
        writes_enabled: &impl Fn() -> bool,
    ) -> super::Result<PullOutcome> {
        match self {
            Self::UnsupportedManifest => {
                tracing::info!(release_id = %target.release_id, "Rocky package manifests are unsupported; security pull skipped");
                Ok(PullOutcome::NoManifestEvidence)
            }
            Self::MissingRelease => {
                tracing::warn!(release_id = %target.release_id, error = %evidence::Error::MissingRelease, "security build check skipped");
                Ok(PullOutcome::NoCandidate)
            }
            Self::NoCurrentBuild => Ok(PullOutcome::NoCurrentBuild),
            Self::RecordFixes(build) => pull.complete_build(build.id, &build.serial).await,
            Self::Resume(build, candidate) => {
                pull.finish_build(build.id, &candidate, writes_enabled)
                    .await
            }
            Self::Compare {
                current,
                issues,
                candidate,
            } => {
                pull.process_current(
                    &ReleaseCheck {
                        release_id: target.release_id,
                        distro: &target.distro,
                        issues: &issues,
                        candidate: candidate.as_ref(),
                    },
                    current,
                    writes_enabled,
                )
                .await
            }
        }
    }
}
