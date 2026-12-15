//! Admit a verified image source and register its build and queue job.

use super::*;

/// An authorized save into an existing project image release.
pub struct SaveRequest {
    /// Project containing both the source and destination.
    pub project: Uuid,
    /// Project-owned release to receive the new version.
    pub release: Uuid,
    /// Resource UUID of the source Virtual Machine.
    pub source: Uuid,
    /// Stable UUIDv7 for this build. Repeat the same request with this ID.
    pub build: Uuid,
}

/// Save admission and reconciliation failures.
#[derive(Debug, thiserror::Error)]
pub enum SaveError {
    /// The project, release or managed source could not be verified.
    #[error("the source Virtual Machine or project image was not found")]
    NotFound,
    /// The source is running or has a power transition pending.
    #[error("the source Virtual Machine must be stopped")]
    NotStopped,
    /// This build ID was already used by another request.
    #[error("the image build ID is already in use")]
    Conflict,
    /// The source must have a standalone boot disk and safe guest configuration.
    #[error("the source Virtual Machine has an unsupported disk or device configuration")]
    UnsupportedSource,
    /// The guest failed to confirm that its image was cleaned.
    #[error("the image clone did not complete cloud-init and machine ID cleanup")]
    GuestCleanup,
    /// A Proxmox operation failed.
    #[error(transparent)]
    Pve(#[from] PveError),
    /// Database admission failed.
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
}

pub(super) struct SourceVm {
    pub(super) vmid: u32,
    pub(super) identity: String,
}

pub(super) async fn source_vm(
    conn: &mut PgConnection,
    project: Uuid,
    source: Uuid,
) -> Result<SourceVm, SaveError> {
    let (vmid, stopped): (i32, bool) = sqlx::query_as(
        "select v.vmid, v.power_state = 'stopped' and v.desired_power = 'stopped'
         from virtual_machines v join resources r on r.id = v.id
         where v.id = $1 and r.project_id = $2 and r.deleting_at is null
         for share of v, r",
    )
    .bind(source)
    .bind(project)
    .fetch_optional(conn)
    .await?
    .ok_or(SaveError::NotFound)?;
    if !stopped {
        return Err(SaveError::NotStopped);
    }
    Ok(SourceVm {
        vmid: u32::try_from(vmid).map_err(|_| SaveError::NotFound)?,
        identity: format!("nephos-uid-{source}"),
    })
}

impl SourceVm {
    pub(super) async fn verify(&self, pve: &PveClient) -> Result<pve_client::Vm, SaveError> {
        let vm = pve
            .stopped_image_source(self.vmid, &self.identity)
            .await
            .map_err(|error| match error {
                PveError::Guard(_) => SaveError::NotFound,
                PveError::ImageSourceNotStopped { .. } => SaveError::NotStopped,
                error => error.into(),
            })?;
        guest::validate_source(&vm)?;
        Ok(vm)
    }
}

impl ImportWorker {
    /// Admit a stopped VM from the caller's authorized project. Admission
    /// only reads Proxmox. The build and the engine job commit together.
    pub async fn queue_save(&self, pool: &PgPool, req: &SaveRequest) -> Result<Uuid, SaveError> {
        let mut tx = pool.begin().await?;
        sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("{JOB_TYPE}:{}", req.build))
            .execute(&mut *tx)
            .await?;
        let release = sqlx::query_scalar::<_, Uuid>(
            "select r.id from image_releases r join projects p on p.id = r.project_id
             where r.id = $1 and p.id = $2 and r.distro = 'custom'
               and p.deleting_at is null for share of p, r",
        )
        .bind(req.release)
        .bind(req.project)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(SaveError::NotFound)?;
        let existing: Option<bool> = sqlx::query_scalar(
            "select coalesce(release_id = $2 and reason = 'saved_vm' and from_vm_id = $3, false)
             from image_builds where id = $1",
        )
        .bind(req.build)
        .bind(release)
        .bind(req.source)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(matches) = existing {
            return if matches {
                Ok(req.build)
            } else {
                Err(SaveError::Conflict)
            };
        }
        let source = source_vm(&mut tx, req.project, req.source).await?;
        source.verify(&self.pve).await?;
        sqlx::query(
            "insert into image_builds (id, release_id, serial, reason, from_vm_id)
             values ($1, $2, $1::uuid::text, 'saved_vm', $3)",
        )
        .bind(req.build)
        .bind(release)
        .bind(req.source)
        .execute(&mut *tx)
        .await?;
        // The provider cannot depend on the engine that dispatches this job.
        sqlx::query("insert into jobs (job_type, dedupe_key) values ($1, $2)")
            .bind(JOB_TYPE)
            .bind(format!("{JOB_TYPE}:{}", req.build))
            .execute(&mut *tx)
            .await?;
        sqlx::query("select pg_notify('nephos_jobs', '')")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(req.build)
    }
}
