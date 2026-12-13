//! The daily security build pull (IMG-03, IMG-04, AD-10, issue #721): for
//! each offered release whose source rule is `releases_security`, the check
//! compares the current build's package list with the distro feed's issues
//! and, when a newer upstream build's recorded manifest fixes at least one
//! open major issue, pulls that build through the existing download and
//! test-boot path with `reason = 'security'`, recording the issues it fixes
//! in `image_build_fixes`.
//!
//! Fail-closed (IMG-04): a candidate whose manifest is missing, malformed,
//! or does not prove a fix is never pulled — an open major issue stays open
//! until manifest evidence proves the fix. Every step is safe to run twice
//! (ARC-03): the build row, the download and the test boot are idempotent,
//! and the `image_build_fixes` rows gate a re-pull, so a fixing build is
//! pulled once.
//!
//! The daily pass reads the configured evidence feed before checking targets.

#[cfg(test)]
mod tests;

mod evidence;
mod job;
mod store;

use std::cmp::Ordering;
use std::collections::BTreeMap;

use sqlx::PgPool;
use uuid::Uuid;

use super::{
    BuildManifest, Package, SecurityIssue, VersionScheme, check::open_major_package_issues,
    cmp_deb, cmp_rpm, read_build_manifest,
};
use crate::builds::store as builds_store;
use crate::download::{Checksum, DownloadRequest, ImageOps, download_build};
use crate::templates::{SharedStorage, make_build_template_if_writable};
use crate::testboot::{TestBoot, TestBootConfig, VmOps};

pub use job::{SECURITY_PULL_INTERVAL, run_security_pull};

/// Why the pull did not happen: the outcome of one release check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PullOutcome {
    /// The release has no build with a recorded package list yet.
    NoCurrentBuild,
    /// The current build has no open major issue (IMG-04).
    NoOpenIssues,
    /// No newer upstream build to evaluate.
    NoCandidate,
    /// The candidate publishes no readable package manifest: no evidence,
    /// no pull (fail-closed, IMG-04).
    NoManifestEvidence,
    /// The candidate's packages fix no open major issue.
    NoFix,
    /// The candidate was already pulled for a fix; nothing left to do.
    AlreadyPulled,
    /// Cluster writes are paused. The next pass can resume the build.
    ReadOnly,
    /// The build was pulled with `reason = 'security'` and the issues it
    /// fixes are recorded in `image_build_fixes`.
    Pulled {
        /// The build that was pulled.
        build_id: Uuid,
        /// The ids of the open major issues the build fixes, sorted.
        fixed: Vec<String>,
    },
}

/// Where a build's image is fetched from, and what it must hash to.
#[derive(Clone, Debug)]
pub struct CandidateImage {
    /// The source URL of the build's disk image.
    pub url: String,
    /// The target file name (carries the image's extension).
    pub filename: String,
    /// The checksum the source publishes.
    pub checksum: Checksum,
}

/// A newer upstream build the check evaluates: its serial, its recorded
/// package manifest (`None` when the build publishes none), and its image.
#[derive(Clone, Debug)]
pub struct CandidateBuild {
    /// The upstream serial, e.g. `20261210`.
    pub serial: String,
    /// The recorded manifest content, which #720's reader parses; `None`
    /// when the build publishes no package manifest at all.
    pub manifest: Option<String>,
    /// Where the build's image is fetched from.
    pub image: CandidateImage,
}

/// One offered release's check: what the distro feed states and the newest
/// upstream build to evaluate, if any. The evidence is a recorded input, so
/// the check runs from fixtures without a network (issue #721).
pub struct ReleaseCheck<'a> {
    /// The offered release (its source's rule is `releases_security`).
    pub release_id: Uuid,
    /// The release's distro (`ubuntu`, `debian`, `rocky`), which picks the
    /// version scheme and the manifest reader.
    pub distro: &'a str,
    /// The distro feed's issues for this release, already parsed.
    pub issues: &'a [SecurityIssue],
    /// The newest upstream build newer than the current one, if any.
    pub candidate: Option<&'a CandidateBuild>,
}

/// Where a pulled build lands and how long its steps may take.
#[derive(Clone, Debug)]
pub struct PullConfig {
    /// The shared storage the image is downloaded onto and the template made
    /// on (IMG-11), and the node that does both.
    pub shared: SharedStorage,
    /// The test boot's timings (IMG-09).
    pub testboot: TestBootConfig,
}

/// Why a security pull did not finish.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The database refused a query.
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
    /// A build row could not be read or written.
    #[error("build store: {0}")]
    Build(#[from] builds_store::Error),
    /// The download did not finish (IMG-06).
    #[error("download: {0}")]
    Download(#[from] crate::download::Error),
    /// The test boot did not finish (IMG-09).
    #[error("test boot: {0}")]
    TestBoot(#[from] crate::testboot::Error),
    /// The build's recorded package list is not a package list.
    #[error("the build's recorded package list is malformed: {0}")]
    BadPackages(#[from] serde_json::Error),
}

/// The result type of the security pull.
pub type Result<T> = std::result::Result<T, Error>;

/// The daily security build pull job (issue #721).
pub struct SecurityPull<'a> {
    pool: &'a PgPool,
    image_ops: &'a dyn ImageOps,
    vm_ops: &'a dyn VmOps,
    config: PullConfig,
}

impl<'a> SecurityPull<'a> {
    /// The job over one database and the guarded Proxmox operations: the
    /// download and the test boot go through `image_ops` and `vm_ops`
    /// (ARC-01), and the timings come from `config`.
    pub fn new(
        pool: &'a PgPool,
        image_ops: &'a dyn ImageOps,
        vm_ops: &'a dyn VmOps,
        config: PullConfig,
    ) -> Self {
        Self {
            pool,
            image_ops,
            vm_ops,
            config,
        }
    }

    /// The check for one offered release: the testable entry point (issue
    /// #721's Done-when).
    ///
    /// Checks open major issues against the current build's recorded package
    /// list; when the candidate's manifest proves it fixes at least one of
    /// those issues, the build is pulled through the existing download and
    /// test-boot path with `reason = 'security'` and its fixes recorded in
    /// `image_build_fixes`. Fail-closed: no manifest evidence, no pull.
    pub async fn process_release(&self, check: &ReleaseCheck<'_>) -> Result<PullOutcome> {
        // The current build: the newest non-removed build whose test boot
        // recorded a package list — the list the check compares (IMG-04).
        let Some(current) = store::current_build(self.pool, check.release_id).await? else {
            return Ok(PullOutcome::NoCurrentBuild);
        };
        self.process_current(check, current, &|| true).await
    }

    async fn process_current(
        &self,
        check: &ReleaseCheck<'_>,
        current: store::CurrentBuild,
        writes_enabled: &impl Fn() -> bool,
    ) -> Result<PullOutcome> {
        let packages: Vec<Package> = serde_json::from_value(current.packages)?;
        // The open major issues the current build still has (IMG-04).
        let scheme = version_scheme(check.distro);
        let mut open = open_major_package_issues(&packages, check.issues, scheme).peekable();
        if open.peek().is_none() {
            return Ok(PullOutcome::NoOpenIssues);
        }
        // The candidate: a newer upstream build. Without one there is
        // nothing to evaluate.
        let Some(candidate) = check.candidate else {
            return Ok(PullOutcome::NoCandidate);
        };
        // Fail-closed (IMG-04, #720): a missing, malformed or unreadable
        // manifest is no evidence — the build is never pulled on a guess.
        let candidate_packages =
            match read_build_manifest(check.distro, candidate.manifest.as_deref()) {
                Ok(BuildManifest::Packages(packages)) => packages,
                Ok(BuildManifest::Unknown) => {
                    tracing::info!(
                        release_id = %check.release_id,
                        serial = %candidate.serial,
                        "the candidate publishes no package manifest; not pulled (fail-closed)"
                    );
                    return Ok(PullOutcome::NoManifestEvidence);
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        release_id = %check.release_id,
                        serial = %candidate.serial,
                        "the candidate's manifest is malformed; not pulled (fail-closed)"
                    );
                    return Ok(PullOutcome::NoManifestEvidence);
                }
            };
        // The issues the candidate fixes: open in the current build, and the
        // candidate states their package at or above the fix.
        let fixed = fixed_issues(open, &candidate_packages, scheme);
        if fixed.is_empty() {
            return Ok(PullOutcome::NoFix);
        }
        if !writes_enabled() {
            return Ok(PullOutcome::ReadOnly);
        }
        let (build_id, pending) =
            store::reserve_build(self.pool, check.release_id, candidate, &fixed).await?;
        if !pending {
            return Ok(PullOutcome::AlreadyPulled);
        }
        self.finish_build(build_id, candidate, writes_enabled).await
    }

    async fn finish_build(
        &self,
        build_id: Uuid,
        candidate: &CandidateBuild,
        writes_enabled: &impl Fn() -> bool,
    ) -> Result<PullOutcome> {
        if !writes_enabled() {
            return Ok(PullOutcome::ReadOnly);
        }
        let request = DownloadRequest {
            build_id,
            node: self.config.shared.node.clone(),
            storage: self.config.shared.storage.clone(),
            url: candidate.image.url.clone(),
            filename: candidate.image.filename.clone(),
            checksum: candidate.image.checksum.clone(),
            timeout: self.config.shared.task_timeout,
        };
        download_build(self.pool, self.image_ops, &request).await?;
        if !writes_enabled() {
            return Ok(PullOutcome::ReadOnly);
        }
        match make_build_template_if_writable(
            self.pool,
            self.image_ops,
            &self.config.shared,
            build_id,
            writes_enabled,
        )
        .await
        {
            Err(crate::download::Error::ReadOnly) => return Ok(PullOutcome::ReadOnly),
            result => result?,
        };
        if !writes_enabled() {
            return Ok(PullOutcome::ReadOnly);
        }
        TestBoot::new(self.pool, self.vm_ops, self.config.testboot.clone())
            .run(build_id)
            .await?;
        self.complete_build(build_id, &candidate.serial).await
    }

    async fn complete_build(&self, build_id: Uuid, serial: &str) -> Result<PullOutcome> {
        let fixed = store::record_fixes(self.pool, build_id).await?;
        tracing::info!(%build_id, %serial, ?fixed, "security build pulled");
        Ok(PullOutcome::Pulled { build_id, fixed })
    }
}

/// The version order a distro's feeds and manifests use: Rocky states RPM
/// versions, the Debian-family distros state dpkg versions (IMG-04).
fn version_scheme(distro: &str) -> VersionScheme {
    match distro {
        "rocky" => VersionScheme::Rpm,
        _ => VersionScheme::Deb,
    }
}

/// The open major issues the candidate build's package list proves fixed:
/// an issue counts when it is open in the current build, the feed states a
/// fixed version for it, and the candidate states the same package at a
/// version at or above the fix (the distro's version scheme). Fail-closed
/// (IMG-04, #720): a package the manifest does not state, or an issue
/// without a fixed version, is never a fix. Feed order.
fn fixed_issues<'a>(
    open: impl IntoIterator<Item = &'a SecurityIssue>,
    candidate: &BTreeMap<String, String>,
    scheme: VersionScheme,
) -> Vec<&'a SecurityIssue> {
    open.into_iter()
        .filter(|issue| {
            let Some(fixed_version) = issue.fixed_version.as_deref() else {
                return false;
            };
            let Some(version) = candidate.get(&issue.package) else {
                return false;
            };
            let candidate_vs_fixed = match scheme {
                VersionScheme::Deb => cmp_deb(version, fixed_version),
                VersionScheme::Rpm => cmp_rpm(version, fixed_version),
            };
            candidate_vs_fixed != Ordering::Less
        })
        .collect()
}
