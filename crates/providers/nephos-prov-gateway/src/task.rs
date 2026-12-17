//! Proxmox task checkpoints: the UPID in `status.task` is waited on, so a
//! retry resumes the wait instead of starting the same work twice (ARC-03).

use std::time::{Duration, Instant};

use nephos_core::provider::{Outcome, UserError};
use pve_client::{Error as PveError, PreparedLxcTask, Upid};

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
    match poll_checkpoint(pve, checkpoint, deadline).await? {
        Completion::Finished(error) => Ok(error),
        Completion::Missing => {
            *checkpoint = None;
            Ok(None)
        }
        Completion::Unavailable(outcome) => Err(outcome),
    }
}

pub(crate) enum Completion {
    Finished(Option<UserError>),
    Missing,
    Unavailable(Outcome),
}

pub(crate) async fn poll_checkpoint(
    pve: &dyn GatewayPve,
    checkpoint: &mut Option<String>,
    deadline: Instant,
) -> Result<Completion, Outcome> {
    let Some(task) = checkpoint.as_deref() else {
        return Ok(Completion::Finished(None));
    };
    let kind = TaskKind::of(task);
    let upid = match Upid::parse(task) {
        Ok(upid) => upid,
        Err(error) => {
            return Ok(Completion::Unavailable(Outcome::Failed(pve_error(
                &format!("invalid gateway {} task", kind.subject()),
                error,
            ))));
        }
    };
    let timeout = deadline.saturating_duration_since(Instant::now());
    match pve.wait_task(&upid, timeout).await {
        Ok(()) => {
            *checkpoint = None;
            Ok(Completion::Finished(None))
        }
        Err(PveError::TaskTimeout { .. }) => Err(task_wait(kind)),
        Err(PveError::TaskFailed { exit_status, .. }) => {
            *checkpoint = None;
            let exit = if exit_status.is_empty() {
                "no exit status reported"
            } else {
                &exit_status
            };
            Ok(Completion::Finished(Some(UserError::new(
                format!("gateway {} failed: {exit}", kind.label()),
                Some(kind.hint().into()),
            ))))
        }
        Err(error) if missing_task(&error) => Ok(Completion::Missing),
        Err(error) if transient_pve_error(&error) => {
            tracing::warn!(%error, %upid, "could not check gateway task");
            Ok(Completion::Unavailable(task_wait(kind)))
        }
        Err(
            error @ PveError::Api {
                status: 401 | 403, ..
            },
        ) => Ok(Completion::Unavailable(Outcome::Failed(pve_error(
            &format!(
                "Proxmox denied access to the gateway {} task",
                kind.subject()
            ),
            error,
        )))),
        Err(error) => Ok(Completion::Unavailable(Outcome::Failed(pve_error(
            &format!("could not read the Proxmox gateway {} task", kind.subject()),
            error,
        )))),
    }
}

pub(crate) fn missing_task(error: &PveError) -> bool {
    matches!(error, PveError::TaskMissing { .. })
}

pub(crate) async fn send_power(
    action: &str,
    prepared: pve_client::Result<Option<PreparedLxcTask<'_>>>,
) -> Result<Option<Upid>, Outcome> {
    match prepared.map_err(|error| power_preflight_failed(action, error))? {
        Some(send) => send
            .await
            .map(Some)
            .map_err(|error| submission_wait(action, error)),
        None => Ok(None),
    }
}

/// Checkpoints a power task and retries when its result leaves state uncertain.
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
    match poll_checkpoint(pve, checkpoint, deadline).await? {
        Completion::Finished(Some(error)) => Err(task_recovery_wait(error)),
        Completion::Unavailable(_) => Err(named_wait(
            format!("R7 waiting for gateway task {upid} or guarded absence"),
            TASK_RECHECK,
        )),
        Completion::Missing => {
            *checkpoint = None;
            Err(named_wait(
                format!("R7 rechecking gateway state after missing task {upid}"),
                TASK_RECHECK,
            ))
        }
        Completion::Finished(None) => Ok(()),
    }
}

pub(crate) fn task_recovery_wait(error: UserError) -> Outcome {
    named_wait(
        format!("R7 rechecking gateway state after {}", error.reason),
        TASK_RECHECK,
    )
}

pub(crate) fn task_wait(kind: TaskKind) -> Outcome {
    Outcome::Wait(format!("gateway {}", kind.label()).into(), TASK_RECHECK)
}

pub(crate) fn named_wait(reason: impl Into<String>, delay: Duration) -> Outcome {
    let reason = reason.into();
    tracing::info!(%reason, "gateway lifecycle wait");
    Outcome::Wait(reason.into(), delay)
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

/// Retry any failed guarded read before a gateway mutation.
pub(crate) fn preflight_failed(what: &str, error: PveError) -> Outcome {
    tracing::warn!(%error, %what, "gateway preflight failed");
    named_wait(
        format!("R3' waiting for Proxmox to {what}"),
        Duration::from_secs(30),
    )
}

/// A power preflight failed. A guest on another node than the selected one is
/// a placement wait (re-checked next pass, never a failure and never a POST);
/// any other failed read is retried like every guarded read.
pub(crate) fn power_preflight_failed(action: &str, error: PveError) -> Outcome {
    if matches!(error, PveError::WrongNode { .. }) {
        return wrong_node_wait();
    }
    preflight_failed(&format!("{action} the gateway container"), error)
}

/// The container is not on the selected host: wait and look again.
pub(crate) fn wrong_node_wait() -> Outcome {
    Outcome::Wait(
        "waiting for the gateway container on the selected host".into(),
        Duration::from_secs(5),
    )
}

/// A request crossed the send boundary without yielding a usable task.
pub(crate) fn submission_wait(action: &str, error: PveError) -> Outcome {
    tracing::warn!(%error, %action, "gateway submission did not return a task");
    named_wait(
        format!("R7 waiting to confirm gateway {action} submission"),
        Duration::from_secs(30),
    )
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
