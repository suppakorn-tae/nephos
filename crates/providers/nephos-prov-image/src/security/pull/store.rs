//! The database side of the daily security pull (issue #721): the offered
//! `releases_security` targets, the current build's recorded package list,
//! and the `image_build_fixes` rows that gate a re-pull.

use std::collections::BTreeMap;

use sqlx::{PgPool, types::Json};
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
           and (b.reason <> 'security' or (b.security_pull_plan is null and exists \
                (select 1 from image_build_fixes f where f.build_id = b.id))) \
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

/// A security build whose fixes have yet to be published.
#[derive(sqlx::FromRow)]
pub(super) struct PendingBuild {
    pub id: Uuid,
    pub serial: String,
    pub filename: Option<String>,
    pub tested: bool,
}

/// Recover the in-progress serial before considering a newer candidate.
pub(super) async fn pending_build(pool: &PgPool, release_id: Uuid) -> Result<Option<PendingBuild>> {
    Ok(sqlx::query_as(
        "select b.id, b.serial, b.security_pull_plan->>'filename' as filename,
                b.tested_at is not null as tested
         from image_builds b
         where b.release_id = $1 and b.reason = 'security' and b.removed_at is null
           and (b.security_pull_plan is not null or not exists
                (select 1 from image_build_fixes f where f.build_id = b.id))
         order by b.pulled_at, b.id limit 1",
    )
    .bind(release_id)
    .fetch_optional(pool)
    .await?)
}

/// Freeze the proven fixes when creating or resuming a security build.
pub(super) async fn reserve_build(
    pool: &PgPool,
    release_id: Uuid,
    candidate: &CandidateBuild,
    fixed: &[&SecurityIssue],
) -> Result<(Uuid, bool)> {
    let fixes: BTreeMap<_, _> = fixed
        .iter()
        .filter_map(|issue| {
            let severity = match issue.severity {
                Severity::Unknown => Severity::from_cvss(issue.cvss?),
                severity => severity,
            };
            match severity {
                Severity::High => Some((&issue.id, "high")),
                Severity::Critical => Some((&issue.id, "critical")),
                _ => None,
            }
        })
        .collect();
    Ok(sqlx::query_as(
        "insert into image_builds as b (release_id, serial, reason, security_pull_plan)
         values ($1, $2, 'security', $3)
         on conflict (release_id, serial) do update set reason = excluded.reason,
           security_pull_plan = case
             when b.security_pull_plan is not null then b.security_pull_plan
             when exists (select 1 from image_build_fixes f where f.build_id = b.id) then null
             else excluded.security_pull_plan
           end
         returning id, security_pull_plan is not null",
    )
    .bind(release_id)
    .bind(&candidate.serial)
    .bind(Json(
        serde_json::json!({ "filename": candidate.image.filename, "fixes": fixes }),
    ))
    .fetch_one(pool)
    .await?)
}

/// Publish the complete fix set and clear the pending plan together.
pub(super) async fn record_fixes(pool: &PgPool, build_id: Uuid) -> Result<Vec<String>> {
    let mut tx = pool.begin().await?;
    let result = async {
        let fixed: Vec<String> = sqlx::query_scalar(
            "insert into image_build_fixes (build_id, issue_id, severity)
             select b.id, fix.key, fix.value
             from image_builds b cross join lateral jsonb_each_text(b.security_pull_plan->'fixes') fix
             where b.id = $1 order by fix.key
             on conflict (build_id, issue_id) do update set severity = excluded.severity
             returning issue_id",
        )
        .bind(build_id)
        .fetch_all(&mut *tx)
        .await?;
        sqlx::query("update image_builds set security_pull_plan = null where id = $1")
            .bind(build_id)
            .execute(&mut *tx)
            .await?;
        Ok::<_, sqlx::Error>(fixed)
    }
    .await;
    match result {
        Ok(mut fixed) => {
            tx.commit().await?;
            fixed.sort();
            Ok(fixed)
        }
        Err(error) => {
            tx.rollback().await?;
            Err(error.into())
        }
    }
}
