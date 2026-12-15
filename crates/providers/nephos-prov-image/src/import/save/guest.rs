//! Isolate a full clone and clear its guest-specific cloud-init state.

use pve_client::{AgentExec, Vm, VmConfigUpdate};

use super::*;

pub(super) fn validate_source(vm: &Vm) -> Result<(), SaveError> {
    let storage_disk = |key: &str| {
        vm.config_str(key)
            .and_then(|drive| drive.split(',').next().map(str::to_owned))
            .filter(|volume| {
                volume.split_once(':').is_some_and(|(store, path)| {
                    !store.is_empty() && !store.contains('/') && !path.starts_with('/')
                })
            })
    };
    let unsupported = vm.config.keys().any(|key| {
        let kind = key.trim_end_matches(|c: char| c.is_ascii_digit());
        matches!(
            kind,
            "hostpci"
                | "usb"
                | "virtiofs"
                | "parallel"
                | "rng"
                | "tpmstate"
                | "ivshmem"
                | "args"
                | "hookscript"
                | "vmstate"
        ) || matches!(kind, "ide" | "sata" | "scsi" | "virtio") && key != "scsi0" && key != "ide2"
            || kind == "serial" && vm.config_str(key).as_deref() != Some("socket")
    });
    let boot = vm.config_str("boot");
    if unsupported
        || vm
            .config_str("template")
            .is_some_and(|v| v != "0" && v != "false")
        || vm
            .config_str("onboot")
            .is_some_and(|v| v != "0" && v != "false")
        || boot.as_deref() != Some("order=scsi0")
        || storage_disk("scsi0").is_none()
        || vm
            .config_str("scsi0")
            .is_some_and(|v| v.contains("media=cdrom"))
        || !storage_disk("ide2").is_some_and(|v| {
            ["cloudinit", "cloudinit.raw", "cloudinit.qcow2"]
                .iter()
                .any(|suffix| v.ends_with(suffix))
        })
    {
        return Err(SaveError::UnsupportedSource);
    }
    Ok(())
}

pub(super) async fn clean(
    pve: &PveClient,
    clone: &Vm,
    config: &TestBootConfig,
) -> Result<(), Error> {
    validate_source(clone)?;
    // A replacement lease can find a clone with an earlier cleanup still
    // running in its guest. Start from a stopped copy before issuing commands.
    wait(pve, pve.stop_vm(clone.vmid).await?).await?;
    let mut update = VmConfigUpdate::new()
        .set("tags", pve.guard().tag())
        .set("agent", "enabled=1")
        .set("serial0", "socket");
    for key in clone.config.keys() {
        let kind = key.trim_end_matches(|c: char| c.is_ascii_digit());
        if matches!(
            kind,
            "net"
                | "ipconfig"
                | "ciuser"
                | "cipassword"
                | "cicustom"
                | "ciupgrade"
                | "sshkeys"
                | "nameserver"
                | "searchdomain"
        ) {
            update = update.delete(key);
        }
    }
    pve.set_vm_config(clone.vmid, &update).await?;
    wait(pve, pve.start_vm(clone.vmid).await?).await?;

    let deadline = tokio::time::Instant::now() + config.agent_deadline;
    while let Err(error) = pve.agent_ping(clone.vmid).await {
        if matches!(
            error,
            PveError::Guard(_) | PveError::ReadOnly | PveError::QuorumUnavailable(_)
        ) {
            return Err(error.into());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(SaveError::GuestCleanup.into());
        }
        tokio::time::sleep(config.status_poll).await;
    }

    // Let the boot's cloud-init stages finish so they cannot repopulate state
    // after the reset. Flush the reset before shutting the isolated copy down.
    exec(pve, clone.vmid, ["cloud-init", "status", "--wait"], config).await?;
    exec(
        pve,
        clone.vmid,
        ["cloud-init", "clean", "--logs", "--machine-id", "--seed"],
        config,
    )
    .await?;
    exec(pve, clone.vmid, ["sync"], config).await?;
    wait(pve, pve.shutdown_vm(clone.vmid, 60).await?).await?;
    Ok(())
}

async fn exec(
    pve: &PveClient,
    vmid: u32,
    command: impl IntoIterator<Item = &str>,
    config: &TestBootConfig,
) -> Result<(), Error> {
    let pid = pve.agent_exec(vmid, &AgentExec::new(command)).await?;
    let deadline = tokio::time::Instant::now() + config.cloudinit_deadline;
    loop {
        let status = pve.agent_exec_status(vmid, pid).await?;
        if status.exited && status.exitcode == Some(0) {
            return Ok(());
        }
        if status.exited || tokio::time::Instant::now() >= deadline {
            return Err(SaveError::GuestCleanup.into());
        }
        tokio::time::sleep(config.exec_poll).await;
    }
}
