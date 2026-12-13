//! The database side of the daily security pull (issue #721): the offered
//! `releases_security` targets, the current build's recorded package list,
//! and the `image_build_fixes` rows that gate a re-pull.

use sqlx::PgPool;
use uuid::Uuid;

use super::{CandidateBuild, Result};
use crate::security::{SecurityIssue, Severity};

/// One offered release the daily pass checks: a release offered for Create
/// VM whose source pulls security updates automatically (IMG-03).
#[derive(sqlx::FromRow)]
pub struct Target {
    /// The offered release's id.
    pub release_id: Uuid,
    /// The configured image source's unique name.
    pub source: String,
    /// The release's distro (`ubuntu`, `debian`, `rocky`, ...).
    pub distro: String,
    /// The release version (`24.04`, ...).
    pub release: String,
    /// The Debian security tracker keys releases by codename.
    pub codename: Option<String>,
}

/// The offered releases of the enabled sources whose rule is
/// `releases_security` (IMG-03). A project's custom release has no source
/// and no rule, so it is never a target.
const SECURITY_TARGETS: &str = "select r.id as release_id, s.name as source, r.distro, r.release, r.codename \
     from image_releases r \
     join image_sources s on s.id = r.source_id \
     where r.offered and s.enabled and s.update_rule = 'releases_security'::update_rule \
     order by s.name, r.release";

/// The daily pass's targets: the offered `releases_security` releases.
pub async fn security_targets(pool: &PgPool) -> Result<Vec<Target>> {
    let targets = sqlx::query_as(SECURITY_TARGETS).fetch_all(pool).await?;
    Ok(targets)
}

/// The current build of a release: the newest non-removed build whose test
/// boot recorded a package list. A security pull interrupted between test
/// boot and recording fixes must still compare against the preceding build.
#[derive(sqlx::FromRow)]
pub struct CurrentBuild {
    /// The upstream serial of the current build.
    pub serial: String,
    /// The package list the test boot recorded.
    pub packages: serde_json::Value,
}

/// Reads the current build's recorded package list (IMG-04).
pub async fn current_build(pool: &PgPool, release_id: Uuid) -> Result<Option<CurrentBuild>> {
    let row = sqlx::query_as(
        "select b.serial, b.packages \
         from image_builds b \
         where b.release_id = $1 and b.removed_at is null and b.packages is not null \
           and (b.reason <> 'security' or exists \
                (select 1 from image_build_fixes f where f.build_id = b.id)) \
         order by b.pulled_at desc, b.id desc limit 1",
    )
    .bind(release_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// A retry must use the same image as any download or template it resumes.
pub async fn conflicts_with_download(
    pool: &PgPool,
    release_id: Uuid,
    candidate: &CandidateBuild,
    storage: &str,
) -> Result<bool> {
    let conflict = sqlx::query_scalar(
        "select exists (select 1 from image_builds where release_id = $1 and serial = $2
         and (removed_at is not null or
              ((nas_volid is not null or template_vmid is not null or checksum is not null)
               and (nas_volid is distinct from $3 or checksum is distinct from $4))))",
    )
    .bind(release_id)
    .bind(&candidate.serial)
    .bind(format!("{storage}:import/{}", candidate.image.filename))
    .bind(format!("sha256:{}", candidate.image.checksum.hex()))
    .fetch_one(pool)
    .await?;
    Ok(conflict)
}

/// Whether the build already has its fixes recorded: the gate that keeps a
/// fixing build pulled once (issue #721: a second run does nothing).
pub async fn fixes_recorded(pool: &PgPool, build_id: Uuid) -> Result<bool> {
    let count: i64 =
        sqlx::query_scalar("select count(*) from image_build_fixes where build_id = $1")
            .bind(build_id)
            .fetch_one(pool)
            .await?;
    Ok(count > 0)
}

/// Records the issues a build fixes, one row each (idempotent: the same
/// (build, issue) is one row, ARC-03). Only major issues are recorded —
/// the table allows high and critical only, and the fixed set comes from
/// `open_major_issues`, which lists major issues only (IMG-04).
pub async fn record_fixes(pool: &PgPool, build_id: Uuid, fixed: &[SecurityIssue]) -> Result<()> {
    for issue in fixed {
        let severity = match issue.severity {
            Severity::High => "high",
            Severity::Critical => "critical",
            _ => continue, // not major: the table would refuse it
        };
        sqlx::query(
            "insert into image_build_fixes (build_id, issue_id, severity) \
             values ($1, $2, $3) on conflict (build_id, issue_id) do nothing",
        )
        .bind(build_id)
        .bind(&issue.id)
        .bind(severity)
        .execute(pool)
        .await?;
    }
    Ok(())
}
