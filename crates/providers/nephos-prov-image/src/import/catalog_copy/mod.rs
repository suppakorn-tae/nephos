//! Admission and durable state for full copies into the shared catalog.

mod media;
#[cfg(test)]
mod tests;
mod worker;

use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, types::Json};
use uuid::Uuid;

pub(super) use worker::run;

#[derive(Debug, thiserror::Error)]
pub enum AdmissionError {
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
    #[error("the project image build does not exist")]
    NotFound,
    #[error("the source build is unavailable for copying")]
    Unavailable,
    #[error("the shared catalog name is already in use")]
    NameTaken,
}

#[derive(sqlx::FromRow)]
pub struct AdmittedCopy {
    pub release_id: Uuid,
    pub build_id: Uuid,
    pub test_result: String,
    #[sqlx(default)]
    pub created: bool,
}

#[derive(Serialize, Deserialize)]
struct CopyState {
    project: Uuid,
    source: Uuid,
    test_result: String,
    attempt: Option<worker::Attempt>,
}

/// Reserves a shared family and build in the same transaction as queue admission.
/// A repeated request finds its destination even if the source has been deleted.
pub async fn admit(
    conn: &mut PgConnection,
    project: Uuid,
    source: Uuid,
    name: &str,
) -> Result<AdmittedCopy, AdmissionError> {
    sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("image_catalog_name:{name}"))
        .execute(&mut *conn)
        .await?;
    if let Some(existing) = sqlx::query_as(
        "select r.id as release_id, b.id as build_id, b.test_result::text
         from image_releases r join image_builds b on b.release_id = r.id
         where r.project_id is null and r.source_id is null and r.release = $1
           and b.catalog_copy->>'project' = $2::uuid::text
           and b.catalog_copy->>'source' = $3::uuid::text",
    )
    .bind(name)
    .bind(project)
    .bind(source)
    .fetch_optional(&mut *conn)
    .await?
    {
        return Ok(existing);
    }

    let (family, test_result, ready): (Uuid, String, bool) = sqlx::query_as(
        "select r.id, b.test_result::text,
                b.removed_at is null and b.template_vmid is not null and p.deleting_at is null
         from image_builds b join image_releases r on r.id = b.release_id
         join projects p on p.id = r.project_id
         where b.id = $1 and p.id = $2 for share of p, r, b",
    )
    .bind(source)
    .bind(project)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(AdmissionError::NotFound)?;
    if !ready || !matches!(test_result.as_str(), "full" | "basic") {
        return Err(AdmissionError::Unavailable);
    }
    let release_id: Uuid = sqlx::query_scalar(
        "insert into image_releases (distro, release, display_name, codename, eol_standard, login_user)
         select distro, $2, $2, codename, eol_standard, login_user from image_releases where id = $1
         on conflict (source_id, project_id, release) do nothing returning id",
    )
    .bind(family)
    .bind(name)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(AdmissionError::NameTaken)?;
    let state = CopyState {
        project,
        source,
        test_result,
        attempt: None,
    };
    Ok(sqlx::query_as(
        "insert into image_builds (release_id, serial, reason, checksum, size_bytes, packages, catalog_copy)
         select $1, $1::uuid::text, 'manual', checksum, size_bytes, packages, $3
         from image_builds where id = $2
         returning release_id, id as build_id, test_result::text, true as created",
    )
    .bind(release_id)
    .bind(source)
    .bind(Json(state))
    .fetch_one(conn)
    .await?)
}
