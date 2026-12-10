//! Proxmox task checkpoints: the UPID in `status.task` is waited on, so a
//! retry resumes the wait instead of starting the same work twice (ARC-03).

use std::time::{Duration, Instant};

use nephos_core::provider::{Outcome, UserError};
use pve_client::{Error as PveError, Upid};

use crate::GatewayPve;

/// How long one call may block on Proxmox tasks (the job lease is 60 s).
#[cfg(not(test))]
pub(crate) const TASK_BUDGET: Duration = Duration::from_secs(25);
/// Tests poll each task once per call, so the scripted fake stays exact.
#[cfg(test)]
pub(crate) const TASK_BUDGET: Duration = Duration::ZERO;

/// Reschedule delay while a task keeps running.
const TASK_RECHECK: Duration = Duration::from_secs(5);

/// What a checkpointed task does, read from the UPID's type field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TaskKind {
    Download,
    Create,
    Start,
    Stop,
    Destroy,
    Other,
}

impl TaskKind {
    pub(crate) fn of(upid: &str) -> Self {
        match upid.split(':').nth(5) {
            Some("download") => Self::Download,
            Some("vzcreate") => Self::Create,
            Some("vzstart") => Self::Start,
            Some("vzstop") => Self::Stop,
            Some("vzdestroy") => Self::Destroy,
            _ => Self::Other,
        }
    }

    pub(crate) fn can_create_container(self) -> bool {
        matches!(self, Self::Create | Self::Other)
    }

    fn label(self) -> &'static str {
        match self {
            Self::Download => "template download",
            Self::Create => "container create",
            Self::Start => "container start",
            Self::Stop => "container stop",
            Self::Destroy => "container delete",
            Self::Other => "container task",
        }
    }

    fn subject(self) -> &'static str {
        if self == Self::Download {
            "template"
        } else {
            "container"
        }
    }

    fn hint(self) -> &'static str {
        if self == Self::Download {
            "check the appliance download in Proxmox and retry"
        } else {
            "check the task log in Proxmox and retry"
        }
    }
}

/// Waits on the checkpointed task until `deadline` (at least one poll).
///
/// `Ok(None)`: no task, it ended well, or Proxmox no longer knows it; the
/// caller re-checks the world. `Ok(Some(error))`: the task failed. Both clear
/// the checkpoint. `Err` is the outcome to return while the task runs or
/// cannot be read; the checkpoint stays.
pub(crate) async fn await_task(
    pve: &dyn GatewayPve,
    checkpoint: &mut Option<String>,
    deadline: Instant,
) -> Result<Option<UserError>, Outcome> {
    await_checkpoint(pve, checkpoint, deadline, false).await
}

/// Keep an unresolved create checkpoint even when Proxmox lost its task log.
pub(crate) async fn await_stale_task(
    pve: &dyn GatewayPve,
    checkpoint: &mut Option<String>,
    deadline: Instant,
) -> Result<Option<UserError>, Outcome> {
    await_checkpoint(pve, checkpoint, deadline, true).await
}

async fn await_checkpoint(
    pve: &dyn GatewayPve,
    checkpoint: &mut Option<String>,
    deadline: Instant,
    stale: bool,
) -> Result<Option<UserError>, Outcome> {
    let Some(task) = checkpoint.as_deref() else {
        return Ok(None);
    };
    let kind = TaskKind::of(task);
    let upid = Upid::parse(task).map_err(|error| {
        Outcome::Failed(pve_error(
            &format!("invalid gateway {} task", kind.subject()),
            error,
        ))
    })?;
    let timeout = deadline.saturating_duration_since(Instant::now());
    match pve.wait_task(&upid, timeout).await {
        Ok(()) => {
            *checkpoint = None;
            Ok(None)
        }
        Err(PveError::TaskTimeout { .. }) => Err(task_wait(kind)),
        Err(PveError::TaskFailed { exit_status, .. }) => {
            *checkpoint = None;
            let exit = if exit_status.is_empty() {
                "no exit status reported"
            } else {
                &exit_status
            };
            Ok(Some(UserError::new(
                format!("gateway {} failed: {exit}", kind.label()),
                Some(kind.hint().into()),
            )))
        }
        Err(PveError::Api {
            status: 400,
            message,
        }) if message.contains(r#""upid":"no such task""#) => {
            if stale && kind.can_create_container() {
                return Err(task_wait(kind));
            }
            // Proxmox reports a missing task log as an UPID parameter error.
            // The next steps re-check the world before starting anything.
            *checkpoint = None;
            Ok(None)
        }
        Err(error) if transient_pve_error(&error) => {
            tracing::warn!(%error, %upid, "could not check gateway task");
            Err(task_wait(kind))
        }
        Err(
            error @ PveError::Api {
                status: 401 | 403, ..
            },
        ) => Err(Outcome::Failed(pve_error(
            &format!(
                "Proxmox denied access to the gateway {} task",
                kind.subject()
            ),
            error,
        ))),
        Err(error) => Err(Outcome::Failed(pve_error(
            &format!("could not read the Proxmox gateway {} task", kind.subject()),
            error,
        ))),
    }
}

/// Checkpoints a started task (if any) and waits on it. A failed task
/// becomes the outcome to return.
pub(crate) async fn run_task(
    pve: &dyn GatewayPve,
    checkpoint: &mut Option<String>,
    upid: Option<Upid>,
    deadline: Instant,
) -> Result<(), Outcome> {
    let Some(upid) = upid else {
        return Ok(());
    };
    *checkpoint = Some(upid.to_string());
    match await_task(pve, checkpoint, deadline).await? {
        Some(error) => Err(Outcome::Failed(error)),
        None => Ok(()),
    }
}

pub(crate) fn task_wait(kind: TaskKind) -> Outcome {
    Outcome::Wait(format!("gateway {}", kind.label()).into(), TASK_RECHECK)
}

/// A Proxmox call failed: wait out temporary errors, fail on the rest.
pub(crate) fn pve_call_failed(what: &str, error: PveError) -> Outcome {
    if transient_pve_error(&error) {
        tracing::warn!(%error, %what, "temporary Proxmox error for the gateway");
        return Outcome::Wait(
            format!("waiting for Proxmox to {what}").into(),
            Duration::from_secs(30),
        );
    }
    Outcome::Failed(pve_error(&format!("could not {what}"), error))
}

pub(crate) fn transient_pve_error(error: &PveError) -> bool {
    matches!(
        error,
        PveError::Transport(_)
            | PveError::Api {
                status: 408 | 429 | 500..=599,
                ..
            }
    )
}

pub(crate) fn pve_error(reason: &str, error: PveError) -> UserError {
    tracing::warn!(%error, %reason, "gateway Proxmox operation failed");
    UserError::new(
        reason,
        Some("check the Proxmox connection and appliance storage".into()),
    )
}
