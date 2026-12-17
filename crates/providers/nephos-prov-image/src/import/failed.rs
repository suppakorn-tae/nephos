//! Settle a pending project image build that has nothing left to reconcile.

use sqlx::PgConnection;
use uuid::Uuid;

use super::Error;

/// Writes `error` and its sources as one line: `outer: inner: cause`.
///
/// A source whose text the outer message already shows is skipped, because
/// `#[error("...: {0}")]` plus `#[from]`/`#[source]` would print it twice.
pub fn error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.contains(&cause_text) {
            text.push_str(": ");
            text.push_str(&cause_text);
        }
        source = cause.source();
    }
    text
}

/// Logs why an import was settled as failed (a retried failure is logged by the engine).
pub(super) fn log_failure(build: Uuid, error: &Error) {
    tracing::warn!(build_id = %build, error = %error_chain(error), "project image import failed");
}

/// Fails a pending project image once there is no transfer or clone to reconcile.
pub async fn mark_failed(conn: &mut PgConnection, build: Uuid) -> Result<bool, sqlx::Error> {
    let updated = sqlx::query(
        "update image_builds set test_result = 'failed', tested_at = now()
                 where id = $1 and (import_url is not null or import_upload_format is not null
                     or (reason = 'saved_vm' and template_vmid is null)
                     or (catalog_copy is not null and template_vmid is null))
                   and test_result = 'pending'
                   and import_test_vmid is null
                   and (import_download_node is null or nas_volid is not null)",
    )
    .bind(build)
    .execute(&mut *conn)
    .await?;
    if updated.rows_affected() != 0 {
        return Ok(true);
    }
    sqlx::query_scalar(
        "select not exists (select 1 from image_builds where id = $1 and (
              (reason = 'saved_vm' and template_vmid is not null and test_result in ('pending', 'failed'))
              or (test_result = 'pending' and ((catalog_copy is not null and template_vmid is not null)
                   or import_test_vmid is not null
                   or (import_download_node is not null and nas_volid is null)))))",
    )
    .bind(build)
    .fetch_one(conn)
    .await
}
