//! Verify a nested Proxmox hot-plugged disk's guest identity, data and ownership.

use std::{panic::AssertUnwindSafe, process::Command, time::Duration};

use futures::FutureExt;
use pve_client::{AgentExec, Error, PveClient, Upid, VmConfigUpdate, VolumeOwner};
use serde_json::Value;
use uuid::Uuid;

use super::{WAIT, client, env};

const NODE: &str = "pve-contract";
const STORAGE: &str = "local-lvm";
const GUEST: u32 = 19023;
const OWNER: u32 = 19024;
const SLOT: u8 = 1;
const SEED: &str = "local:iso/nephos-volume-contract-19023.iso";
const LIB: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../ci/pve/lib.sh");
const FEDORA: &str = "https://dl.fedoraproject.org/pub/fedora/linux/releases/44/Cloud/x86_64/images/Fedora-Cloud-Base-Generic-44-1.7.x86_64.qcow2";
const FEDORA_SHA256: &str = "28680fe5b371a5a82ebf43a31926e086a168e59949d03969c5093e7071f90b7f";

// Match the provider's udev rule for the 20-byte SCSI serial and full UUID alias.
const INSTALL_ALIAS: &str = r#"
while [ "$(getenforce)" != Permissive ]; do sleep 1; done
rule="/etc/udev/rules.d/99-nephos-volume-$1.rules"
printf 'SUBSYSTEM=="block", ENV{DEVTYPE}=="disk", ENV{ID_SCSI_SERIAL}=="%s", SYMLINK+="disk/by-id/%s"\n' "$1" "$2" > "$rule"
printf 'SUBSYSTEM=="block", ENV{DEVTYPE}=="disk", ENV{ID_SCSI_SERIAL}!="?*", ENV{ID_SERIAL_SHORT}=="%s", SYMLINK+="disk/by-id/%s"\n' "$1" "$2" >> "$rule"
udevadm control --reload-rules
udevadm trigger --action=change --subsystem-match=block --settle \
    --property-match="ID_SCSI_SERIAL=$1" --property-match="ID_SERIAL_SHORT=$1"
"#;

struct Fixture {
    client: PveClient,
    owner: VolumeOwner,
    task: Option<Upid>,
}

impl Fixture {
    fn new() -> Self {
        let url = url::Url::parse(&env("PVE_CONTRACT_URL")).unwrap();
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        assert_eq!(env("PVE_CONTRACT_NODE"), NODE);
        let fixture = Self {
            client: client(),
            owner: VolumeOwner::from_verified_reservation(OWNER, "volume", NODE, STORAGE).unwrap(),
            task: None,
        };
        fixture.assert_clean();
        Self::ssh(&format!(
            r#"seed=$(pvesm path {SEED}); test ! -e "$seed" && test ! -L "$seed""#
        ))
        .unwrap();
        fixture
    }

    fn assert_clean(&self) {
        for vmid in [GUEST, OWNER] {
            Self::ssh(&format!("pvesh get /cluster/nextid --vmid {vmid}")).unwrap();
            assert!(
                Self::disks(vmid).unwrap().is_empty(),
                "VMID {vmid} has disks"
            );
        }
    }

    fn ssh(command: &str) -> Result<String, String> {
        let output = Command::new("bash")
            .args([
                "-c",
                r#"source "$1"; pve_ssh "set -eu; test \$(hostname -s) = pve-contract; $2""#,
                "volume-fixture",
                LIB,
                command,
            ])
            .output()
            .map_err(|error| error.to_string())?;
        if !output.status.success() {
            return Err(format!(
                "nested fixture command failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        String::from_utf8(output.stdout).map_err(|error| error.to_string())
    }

    fn disks(vmid: u32) -> Result<Vec<String>, String> {
        let result = Self::ssh(&format!(
            "timeout -k 5s 10s pvesh get /nodes/{NODE}/storage/{STORAGE}/content --vmid {vmid} --output-format json"
        ))?;
        let disks: Vec<Value> = serde_json::from_str(&result).map_err(|error| error.to_string())?;
        disks
            .into_iter()
            .map(|entry| {
                let disk = entry["volid"].as_str().unwrap_or_default();
                if !disk.starts_with(&format!("{STORAGE}:vm-{vmid}-"))
                    || !disk
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b":-".contains(&b))
                {
                    return Err(format!("unexpected fixture volume ID: {disk:?}"));
                }
                Ok(disk.to_owned())
            })
            .collect()
    }

    fn create_guest() {
        // Fedora's SELinux policy restricts guest-agent commands. Set
        // permissive mode in this disposable, network-isolated guest so it
        // can run Nephos's udev rule and access the raw disk via the alias.
        Self::ssh(&format!(
            r#"work=$(mktemp -d)
               trap 'rm -rf "$work"' EXIT
               image="$work/fedora.qcow2"
               curl -fsSL --retry 2 --max-time 180 -o "$image" '{FEDORA}'
               printf '%s  %s\n' '{FEDORA_SHA256}' "$image" | sha256sum -c -
               printf '%s\n' '#cloud-config' 'bootcmd:' '  - [setenforce, "0"]' > "$work/user-data"
               printf '%s\n' 'instance-id: nephos-volume-contract' > "$work/meta-data"
               genisoimage -quiet -J -R -V cidata -o "$(pvesm path {SEED})" "$work/user-data" "$work/meta-data"
               qm create {GUEST} --name contract-volume --pool nephos --tags nephos-managed \
                   --cores 2 --memory 1024 --cpu max --kvm 0 --ostype l26 --agent 1 \
                   --scsihw virtio-scsi-single --hotplug disk --serial0 socket \
                   --ide2 {SEED},media=cdrom
               qm set {GUEST} --scsi0 "{STORAGE}:0,import-from=$image" --boot order=scsi0"#
        ))
        .expect("provision the Fedora volume guest");
    }

    async fn wait(&mut self, task: Option<Upid>, step: &str) {
        self.task = task;
        let task = self
            .task
            .as_ref()
            .unwrap_or_else(|| panic!("{step}: expected a task"));
        self.client
            .wait_task(task, WAIT)
            .await
            .unwrap_or_else(|error| panic!("{step}: {error}"));
        self.task = None;
    }

    async fn guest(&self, script: &str, args: &[&str]) -> String {
        let exec = AgentExec::new(
            [
                "timeout", "60s", "bash", "-euo", "pipefail", "-c", script, "bash",
            ]
            .into_iter()
            .chain(args.iter().copied()),
        );
        let pid = self
            .client
            .agent_exec(GUEST, &exec)
            .await
            .expect("start guest command");
        tokio::time::timeout(Duration::from_secs(90), async {
            loop {
                let status = self
                    .client
                    .agent_exec_status(GUEST, pid)
                    .await
                    .expect("poll guest command");
                if status.exited {
                    assert!(
                        status.exitcode == Some(0)
                            && status.signal.is_none()
                            && !status.out_truncated,
                        "guest command failed: {script}\n{status:?}"
                    );
                    return status.out_data.unwrap_or_default();
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        })
        .await
        .expect("guest command timed out")
    }

    async fn settle_task(&self, task: &Upid) -> Result<(), String> {
        if task.node() != NODE
            || !task
                .as_str()
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b":-_.@!".contains(&b))
        {
            return Err(format!("unexpected fixture task: {task}"));
        }
        let wait = Duration::from_secs(30);
        if matches!(self.client.task_status(task).await, Ok(status) if status.status == "stopped") {
            return Ok(());
        }
        let cancel = Self::ssh(&format!(
            "timeout 10s pvesh delete '/nodes/{NODE}/tasks/{task}'"
        ));
        let result = tokio::time::timeout(wait, self.client.wait_task(task, wait)).await;
        if matches!(result, Ok(Ok(()) | Err(Error::TaskFailed { .. }))) {
            Ok(())
        } else {
            Err(format!(
                "could not settle {task}: {result:?}; cancel: {cancel:?}"
            ))
        }
    }

    async fn cleanup(&self) -> Result<(), String> {
        let mut errors = Vec::new();
        if let Some(task) = &self.task {
            record(
                &mut errors,
                "settle recorded task",
                self.settle_task(task).await,
            );
        }
        // Also check workers whose submission response was lost. An imgdel
        // worker identifies a volume by `owner@storage`, not a bare VMID.
        let active = Self::ssh(&format!(
            "timeout -k 5s 10s pvesh get /nodes/{NODE}/tasks --source active --output-format json"
        ))
        .and_then(|output| serde_json::from_str::<Vec<Value>>(&output).map_err(|e| e.to_string()));
        for entry in record(&mut errors, "list active tasks", active).unwrap_or_default() {
            let id = entry["id"].as_str().unwrap_or_default();
            if [
                GUEST.to_string(),
                OWNER.to_string(),
                format!("{OWNER}@{STORAGE}"),
            ]
            .iter()
            .any(|candidate| candidate == id)
                && let Some(upid) = record(
                    &mut errors,
                    "parse active task",
                    Upid::parse(entry["upid"].as_str().unwrap_or_default())
                        .map_err(|e| e.to_string()),
                )
                && self.task.as_ref() != Some(&upid)
            {
                record(
                    &mut errors,
                    "settle active task",
                    self.settle_task(&upid).await,
                );
            }
        }

        // Continue after worker or guest cleanup failures. Both IDs and the
        // seed were checked vacant before setup on this disposable node.
        let guest_vacant =
            format!("timeout -k 5s 10s pvesh get /cluster/nextid --vmid {GUEST} >/dev/null 2>&1");
        let steps = [
            (
                "stop guest",
                format!(
                    "if ! {guest_vacant} &&
                    ! timeout -k 5s 10s qm status {GUEST} | grep -qx 'status: stopped'; then
                     timeout -k 5s 25s qm stop {GUEST}
                 fi"
                ),
            ),
            (
                "destroy guest",
                format!(
                    "if ! {guest_vacant}; then
                     timeout -k 5s 25s qm destroy {GUEST} --purge 1 --destroy-unreferenced-disks 1
                 fi"
                ),
            ),
            (
                "remove seed",
                format!(r#"seed=$(timeout -k 5s 10s pvesm path {SEED}); rm -f "$seed""#),
            ),
        ];
        for (step, command) in steps {
            retry_cleanup(&mut errors, step, &command).await;
        }

        for vmid in [GUEST, OWNER] {
            let step = format!("list disks for VMID {vmid}");
            for disk in record(&mut errors, &step, Self::disks(vmid)).unwrap_or_default() {
                retry_cleanup(
                    &mut errors,
                    &format!("free {disk}"),
                    &format!("timeout -k 5s 25s pvesm free {disk}"),
                )
                .await;
            }
        }
        for vmid in [GUEST, OWNER] {
            record(
                &mut errors,
                &format!("verify VMID {vmid} is vacant"),
                Self::ssh(&format!(
                    "timeout -k 5s 10s pvesh get /cluster/nextid --vmid {vmid}"
                )),
            );
            if let Some(disks) = record(
                &mut errors,
                &format!("verify disks for VMID {vmid}"),
                Self::disks(vmid),
            ) && !disks.is_empty()
            {
                errors.push(format!("VMID {vmid} still has disks: {disks:?}"));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("\n"))
        }
    }

    async fn exercise(&mut self) {
        Self::create_guest();
        let start = self.client.start_vm(GUEST).await.unwrap();
        self.wait(start, "start guest").await;
        tokio::time::timeout(WAIT, async {
            while self.client.agent_ping(GUEST).await.is_err() {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        })
        .await
        .expect("Fedora guest agent never answered");

        let id = Uuid::now_v7();
        let serial = id.simple().to_string().split_off(12);
        let alias = format!("nephos-vol-{id}");
        let path = format!("/dev/disk/by-id/{alias}");
        let marker = id.to_string();
        let disk = self
            .client
            .create_volume_disk(&self.owner, 1)
            .await
            .expect("allocate independent disk");
        assert_eq!(disk, self.owner.volume_id());

        assert!(
            self.client
                .attach_volume_disk(&self.owner, GUEST, SLOT, &serial)
                .await
                .expect("hot attach")
        );
        self.guest(INSTALL_ALIAS, &[&serial, &alias]).await;
        self.guest(
            r#"while ! test -b "$1"; do sleep 1; done
               test "$(blockdev --getsize64 "$1")" = 1073741824
               printf %s "$2" | dd of="$1" conv=fsync status=none"#,
            &[&path, &marker],
        )
        .await;

        assert!(
            self.client
                .detach_volume_disk(&self.owner, GUEST, SLOT)
                .await
                .expect("hot detach")
        );
        // Proxmox can turn scsi1 into unusedN first. Reconcile that entry
        // away, then require the guard to observe a fully detached disk.
        self.client
            .detach_volume_disk(&self.owner, GUEST, SLOT)
            .await
            .expect("clear unused reference");
        assert!(
            !self
                .client
                .detach_volume_disk(&self.owner, GUEST, SLOT)
                .await
                .expect("confirm detach")
        );
        self.guest(
            r#"udevadm settle; test ! -e "$1" && test ! -L "$1""#,
            &[&path],
        )
        .await;
        assert!(self.client.volume_disk_exists(&self.owner).await.unwrap());

        assert!(
            self.client
                .attach_volume_disk(&self.owner, GUEST, SLOT, &serial)
                .await
                .expect("hot reattach")
        );
        let actual = self
            .guest(
                r#"while ! test -b "$1"; do sleep 1; done
               dd if="$1" iflag=direct bs=512 count=1 status=none | head -c "$2""#,
                &[&path, &marker.len().to_string()],
            )
            .await;
        assert_eq!(actual, marker, "bytes read through the same guest alias");

        let stop = self.client.stop_vm(GUEST).await.unwrap();
        self.wait(stop, "stop guest").await;
        self.client
            .detach_volume_disk_for_vm_delete(&self.owner, GUEST, SLOT)
            .await
            .expect("detach for destroy");
        let guest = self.client.find_vm(GUEST).await.unwrap().unwrap();
        assert!(guest.config_str("scsi1").is_none());
        if !guest.config.keys().any(|key| key.starts_with("unused")) {
            // PVE may discard the foreign reference on unplug. Exercise the
            // destroy ownership check with an explicit, detached reference.
            self.client
                .set_vm_config(GUEST, &VmConfigUpdate::new().set("unused0", &disk))
                .await
                .expect("seed a foreign unused reference on the stopped guest");
            self.client
                .detach_volume_disk_for_vm_delete(&self.owner, GUEST, SLOT)
                .await
                .expect("preserve the unused reference for destroy");
        }
        let guest = self.client.find_vm(GUEST).await.unwrap().unwrap();
        assert!(
            guest.config.iter().any(|(key, value)| {
                key.starts_with("unused") && value.as_str() == Some(disk.as_str())
            }),
            "the foreign-owned disk must still be referenced when destroy runs"
        );

        let destroy = self.client.delete_vm(GUEST).await.unwrap();
        self.wait(destroy, "destroy guest").await;
        assert!(self.client.find_vm(GUEST).await.unwrap().is_none());
        assert!(
            self.client
                .volume_disk_exists(&self.owner)
                .await
                .expect("inspect the exact disk after guest destroy")
        );
        let free = self.client.free_volume_disk(&self.owner).await.unwrap();
        self.wait(free, "free independent volume").await;
        assert!(!self.client.volume_disk_exists(&self.owner).await.unwrap());
    }
}

fn record<T>(errors: &mut Vec<String>, step: &str, result: Result<T, String>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            errors.push(format!("{step}: {error}"));
            None
        }
    }
}

async fn retry_cleanup(errors: &mut Vec<String>, step: &str, command: &str) {
    for attempt in 1..=3 {
        if record(
            errors,
            &format!("{step} (attempt {attempt})"),
            Fixture::ssh(command),
        )
        .is_some()
        {
            break;
        }
        if attempt < 3 {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

pub(super) async fn run() {
    let mut fixture = Fixture::new();
    let outcome = AssertUnwindSafe(fixture.exercise()).catch_unwind().await;
    let cleanup = fixture.cleanup().await;
    if let Err(panic) = outcome {
        if let Err(error) = cleanup {
            eprintln!("volume fixture cleanup: {error}");
        }
        std::panic::resume_unwind(panic);
    }
    cleanup.expect("clean up volume fixture");
}
