//! Settles a failed import step and tells the engine whether an error is a failure or a wait.

use pve_client::Error as PveError;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{DownloadError, Error, ImportWorker, mark_failed};

/// What one run of an import left to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The build reached a terminal label, or there was nothing left to do.
    Done,
    /// Work is still in progress (a copy, a transfer or a cleanup): run again
    /// later. This is not a failure and does not count toward a retry budget.
    Waiting,
}

impl Error {
    /// Whether this error only says the import is still in progress: a copy
    /// or a cleanup that has not finished, or a transfer whose Proxmox task is
    /// locked or still running. Any other transfer error (a refusal, a
    /// transport or decode failure, a size or checksum mismatch) is a real
    /// failure and counts toward the retry budget.
    ///
    /// A read-only cluster is a wait too, but the engine handles it on its own
    /// faster recheck, so it stays an error here.
    #[must_use]
    pub fn is_wait(&self) -> bool {
        matches!(
            self,
            Self::CopyPending
                | Self::CleanupPending
                | Self::TransferPending(PveError::Locked { .. } | PveError::TaskTimeout { .. })
        )
    }
}

impl ImportWorker {
    /// Like [`Self::run`], with the in-progress waits returned as [`Outcome::Waiting`]
    /// instead of an error. Everything else that stops a run is still an error.
    pub async fn run_or_wait(&self, pool: &PgPool, build: Uuid) -> Result<Outcome, Error> {
        match self.run(pool, build).await {
            Ok(()) => Ok(Outcome::Done),
            Err(error) if error.is_wait() => {
                tracing::debug!(build_id = %build, reason = %error, "project image import still in progress");
                Ok(Outcome::Waiting)
            }
            Err(error) => Err(error),
        }
    }
}

pub(super) async fn settle_error(
    conn: &mut PgConnection,
    build: Uuid,
    error: Error,
) -> Result<(), Error> {
    use crate::testboot::Error as BootError;
    match error {
        Error::ReadOnly
        | Error::TransferPending(PveError::ReadOnly | PveError::QuorumUnavailable(_))
        | Error::Download(DownloadError::Pve(
            PveError::ReadOnly | PveError::QuorumUnavailable(_),
        ))
        | Error::TestBoot(BootError::Pve(PveError::ReadOnly | PveError::QuorumUnavailable(_))) => {
            return Err(Error::ReadOnly);
        }
        Error::TestBoot(BootError::Pve(
            ref recovery @ (PveError::RecoveryUnavailable { .. }
            | PveError::RecoveryBlocked { .. }
            | PveError::OperatorLockRequired { .. }),
        )) => {
            sqlx::query(
                "update image_builds set test_result = 'failed', tested_at = now()
                 where id = $1 and test_result = 'pending' and import_test_vmid is not null",
            )
            .bind(build)
            .execute(&mut *conn)
            .await?;
            tracing::warn!(build_id = %build, reason = %recovery, "project image recovery requires operator action");
            return Ok(());
        }
        Error::Sql(_)
        | Error::TestVmid(_)
        | Error::Stage(_)
        | Error::Probe(_)
        | Error::SourceUnavailable(_)
        | Error::CopyPending
        | Error::TransferPending(_)
        | Error::NoStorage
        | Error::Download(DownloadError::Sql(_) | DownloadError::Ipam(_)) => {
            return Err(error);
        }
        Error::Download(DownloadError::Pve(
            PveError::TaskTimeout { .. }
            | PveError::Locked { .. }
            | PveError::Transport(_)
            | PveError::Decode(_)
            | PveError::InvalidUpid(_)
            | PveError::Api {
                status: 500..=599, ..
            },
        )) => return Err(error),
        Error::TransferFailed(_) | Error::TransferMissing => {
            sqlx::query(
                "update image_builds set import_download_node = null, import_download_storage = null
                 where id = $1 and nas_volid is null and test_result = 'pending'",
            )
            .bind(build)
            .execute(&mut *conn)
            .await?;
        }
        _ => {}
    }
    if mark_failed(conn, build).await? {
        super::failed::log_failure(build, &error);
        Ok(())
    } else {
        Err(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_in_progress_errors_are_waits() {
        let timeout = PveError::TaskTimeout {
            upid: "UPID:node-1:1".into(),
            secs: 600,
        };
        let locked = PveError::Locked {
            vmid: 10001,
            lock: "create".into(),
        };
        assert!(Error::CopyPending.is_wait());
        assert!(Error::CleanupPending.is_wait());
        assert!(Error::TransferPending(timeout).is_wait());
        assert!(Error::TransferPending(locked).is_wait());
        // Refusals, transport and decode failures are real failures.
        for pve in [
            PveError::Api {
                status: 401,
                message: "no".into(),
            },
            PveError::Api {
                status: 500,
                message: "boom".into(),
            },
            PveError::Decode("size or SHA-256 does not match".into()),
            PveError::ReadOnly,
        ] {
            assert!(!Error::TransferPending(pve).is_wait());
        }
        assert!(!Error::NoStorage.is_wait());
        assert!(!Error::InvalidSource.is_wait());
        assert!(!Error::SourceUnavailable(reqwest::StatusCode::BAD_GATEWAY).is_wait());
        // A read-only cluster keeps the engine's own faster recheck.
        assert!(!Error::ReadOnly.is_wait());
    }
}
