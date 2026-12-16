//! Turning provider errors into user messages and retry decisions.

use super::*;

/// Turns a provider error into the user-facing text (UX-03).
pub(crate) fn user_message(e: &Error) -> (String, Option<String>) {
    match e {
        Error::TailscaleCloudInit(reason) => (
            (*reason).to_owned(),
            Some("check the install-only Tailscale vendor snippet on the VM host".to_owned()),
        ),
        Error::AddonCloudInitConflict | Error::AddonCloudInit(_) | Error::AddonSnippet(_) => {
            (e.to_string(), None)
        }
        Error::AddonSnippetHost(_) => (
            e.to_string(),
            Some("ask an administrator to register and enroll the Proxmox host".to_owned()),
        ),
        Error::Placement(nephos_sched::PlacementError::NoCapacity(reasons)) => {
            let detail = reasons
                .iter()
                .take(2)
                .map(|(_, why)| why.to_string())
                .collect::<Vec<_>>()
                .join("; ");
            (
                "no host has room for this virtual machine".to_owned(),
                Some(detail),
            )
        }
        Error::Ipam(nephos_ipam::Error::Exhausted(_)) => (
            "the subnet has no free addresses".to_owned(),
            Some("add another subnet or free an address".to_owned()),
        ),
        Error::Placement(nephos_sched::PlacementError::UnknownHost) => (
            "the chosen host does not exist".to_owned(),
            Some("pick another host".to_owned()),
        ),
        Error::Ipam(_) => (
            "the address allocation failed".to_owned(),
            Some("free an address or enlarge the subnet".to_owned()),
        ),
        Error::Pve(pve_client::Error::TaskFailed { exit_status, .. }) => (
            format!("the Proxmox task failed: {exit_status}"),
            Some("try again; if it keeps failing, check the tasks on the host".to_owned()),
        ),
        Error::Pve(pve_client::Error::Api { status, message }) => (
            format!("Proxmox refused the request ({status}): {message}"),
            None,
        ),
        Error::Pve(other) => (
            format!("Proxmox error: {other}"),
            Some("check the Proxmox cluster health and try again".to_owned()),
        ),
        Error::NoTemplate => (
            "no template for this image on the selected host or the NAS".to_owned(),
            Some("the image may still be downloading; try again later".to_owned()),
        ),
        Error::DiskTooSmall(current) => (
            "the boot disk cannot be smaller than the template disk".to_owned(),
            Some(format!(
                "use a disk of {current} GiB or more, or another image"
            )),
        ),
        Error::StoppedDuringBoot => (
            "the virtual machine stopped during boot".to_owned(),
            Some("open the console to see what failed".to_owned()),
        ),
        Error::GuestTimeout => (
            "the guest did not become ready in time".to_owned(),
            Some("open the console or check the image; then try again".to_owned()),
        ),
        Error::RowMissing(_)
        | Error::SubnetGone { .. }
        | Error::BuildGone { .. }
        | Error::VmGone { .. }
        | Error::IpMissing { .. } => (
            "the record of this virtual machine is incomplete".to_owned(),
            Some("ask an administrator to check Nephos".to_owned()),
        ),
        Error::Db(_) => (
            "database error while creating the virtual machine".to_owned(),
            Some("ask an administrator to check Nephos".to_owned()),
        ),
        Error::Store(_) => (
            "the host inventory is unavailable".to_owned(),
            Some("the host inventory may be stale; try again".to_owned()),
        ),
        Error::BadRowValue { column, value } => (
            format!("the VM record holds an unknown value in `{column}`: {value}"),
            Some("ask an administrator to check Nephos".to_owned()),
        ),
        Error::NoProxmoxConnection | Error::Secret(_) => (
            "the panel cannot talk to Proxmox".to_owned(),
            Some("check the Proxmox connection settings".to_owned()),
        ),
        Error::ActiveDeleteTask(_)
        | Error::SecurityGroupNotProvisioned
        | Error::SecurityGroupRulesChanged
        | Error::SecurityGroupCreatePending => (e.to_string(), None),
        Error::SecurityGroupUnavailable => (
            e.to_string(),
            Some("choose existing security groups in this project".to_owned()),
        ),
        Error::Volume(_) | Error::UnconfirmedDestroy(_) => (
            e.to_string(),
            Some(
                "ask an administrator to check the virtual machine and its data volumes".to_owned(),
            ),
        ),
        Error::AgentNotReady(_) => ("the guest agent is not answering yet".to_owned(), None),
        Error::VmNotStopped { .. } => (
            "the virtual machine is still running and could not be stopped".to_owned(),
            Some("stop the virtual machine, then roll back again".to_owned()),
        ),
        Error::DevicePinsHost { .. } => (
            e.to_string(),
            Some(
                "move the virtual machine to the device's host, or detach the device first"
                    .to_owned(),
            ),
        ),
        Error::SnapshotRestore(_) | Error::SnapshotRestoreCleanup(_) | Error::Device(_) => {
            (e.to_string(), None)
        }
        Error::RebuildSnapshots => (
            e.to_string(),
            Some("delete the snapshots, then rebuild again".to_owned()),
        ),
        Error::RebuildState(_) => (
            e.to_string(),
            Some("ask an administrator to check the virtual machine's disks".to_owned()),
        ),
        Error::BackupMissing { .. } => (
            "Proxmox finished the backup but lists no backup file for it".to_owned(),
            Some("check the backup storage and try again".to_owned()),
        ),
    }
}

/// Whether the error is worth a pause and retry rather than a failure.
pub(crate) fn transient(e: &Error) -> bool {
    match e {
        Error::Pve(pve_client::Error::Transport(_))
        | Error::Volume(nephos_prov_volume::Error::Pve(pve_client::Error::Transport(_))) => true,
        Error::Pve(pve_client::Error::Api { status, .. })
        | Error::Volume(nephos_prov_volume::Error::Pve(pve_client::Error::Api {
            status, ..
        })) => *status >= 500,
        Error::Store(_) | Error::AgentNotReady(_) => true,
        _ => false,
    }
}

/// An in-flight restore cleanup must finish before the restore can fail.
pub(crate) fn retry_cleanup(error: &Error) -> Option<Outcome> {
    if let Error::SnapshotRestoreCleanup(cleanup) = error
        && let Error::Pve(
            recovery @ (pve_client::Error::RecoveryUnavailable { .. }
            | pve_client::Error::RecoveryBlocked { .. }
            | pve_client::Error::OperatorLockRequired { .. }),
        ) = cleanup.as_ref()
    {
        return Some(Outcome::Failed(nephos_core::provider::UserError::new(
            recovery.to_string(),
            None,
        )));
    }
    matches!(
        error,
        Error::SnapshotRestoreCleanup(_)
            | Error::ActiveDeleteTask(_)
            | Error::Pve(pve_client::Error::TaskTimeout { .. })
    )
    .then(|| wait("waiting for VM failure cleanup", TASK_WAIT_AFTER))
}
