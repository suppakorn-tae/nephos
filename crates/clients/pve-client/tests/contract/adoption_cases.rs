//! Adoption contract cases on disposable guests in the nested Proxmox fixture.

use std::{fmt::Debug, panic::AssertUnwindSafe, process::Command, time::Duration};

use futures::FutureExt;
use pve_client::{
    AdoptionCandidate, AdoptionCloneRequest, AdoptionCopyIdentity, AdoptionNetwork,
    ConfirmedAdoptionSource, Upid, VmidOccupancy,
};
use uuid::Uuid;

use super::{Error, GuardViolation, PveClient, WAIT, client, env};

const STORAGE: &str = "local-lvm";
const POOL: &str = "nephos";
const PAYLOAD: &str = "nephos-adoption-contract";
const LIB: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../ci/pve/lib.sh");

struct Fixture {
    client: PveClient,
    source: u32,
    copy: u32,
    bridge: &'static str,
    bridge_created: bool,
    task: Option<Upid>,
}

impl Fixture {
    fn new(source: u32, copy: u32, bridge: &'static str) -> Self {
        let url = url::Url::parse(&env("PVE_CONTRACT_URL")).unwrap();
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        assert_eq!(env("PVE_CONTRACT_NODE"), "pve-contract");
        let fixture = Self {
            client: client(),
            source,
            copy,
            bridge,
            bridge_created: false,
            task: None,
        };
        for vmid in [source, copy] {
            fixture
                .ssh(&format!("pvesh get /cluster/nextid --vmid {vmid}"))
                .unwrap();
            assert!(
                fixture.volumes(vmid).unwrap().is_empty(),
                "VMID {vmid} has disks"
            );
        }
        fixture
    }

    // Only setup, external admin actions and fallback cleanup use the existing
    // fixture's root SSH. Adoption itself always uses the pool-scoped token.
    fn ssh(&self, command: &str) -> Result<String, String> {
        let output = Command::new("bash")
            .args([
                "-c",
                r#"source "$1"; pve_ssh "set -eu; test \$(hostname -s) = pve-contract; $2""#,
                "adoption-fixture",
                LIB,
                command,
            ])
            .output()
            .map_err(|error| error.to_string())?;
        if !output.status.success() {
            return Err(format!(
                "fixture command failed ({command}): {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        String::from_utf8(output.stdout).map_err(|error| error.to_string())
    }

    fn volumes(&self, vmid: u32) -> Result<Vec<String>, String> {
        let output = self.ssh(&format!("pvesm list {STORAGE} --vmid {vmid}"))?;
        Ok(output
            .lines()
            .skip(1)
            .filter_map(|line| line.split_whitespace().next())
            .map(str::to_owned)
            .collect())
    }

    fn cleanup_guest(&self, vmid: u32) -> Result<(), String> {
        self.ssh(&format!(
            "if qm status {vmid} >/dev/null 2>&1; then
                 if qm status {vmid} | grep -qx 'status: running'; then qm stop {vmid}; fi
                 qm destroy {vmid} --purge 1 --destroy-unreferenced-disks 1
             fi
             pvesh get /cluster/nextid --vmid {vmid}"
        ))?;
        // A failed create or clone can leave storage behind without a guest.
        for volume in self.volumes(vmid)? {
            self.disk_command(&volume, |path| format!("pvesm free {path}"))?;
        }
        if self.volumes(vmid)?.is_empty() {
            Ok(())
        } else {
            Err(format!("VMID {vmid} still has disks"))
        }
    }

    async fn stop_cleanup_task(&self, task: &Upid) -> Result<(), String> {
        let wait = Duration::from_secs(30);
        if matches!(
            tokio::time::timeout(wait, self.client.task_status(task)).await,
            Ok(Ok(status)) if status.status == "stopped"
        ) {
            return Ok(());
        }

        // UPIDs come from the API. Restrict shell arguments to fixture task IDs.
        if task.node() != "pve-contract"
            || !task
                .as_str()
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b":-_.@!".contains(&byte))
        {
            return Err(format!("unexpected adoption fixture task: {task}"));
        }
        let stop = self.ssh(&format!(
            "timeout 10s pvesh delete '/nodes/pve-contract/tasks/{task}'"
        ));
        // The task may have exited before DELETE arrived. Require a terminal
        // state even if cancellation failed, and accept the canceled exit code.
        match tokio::time::timeout(wait, self.client.wait_task(task, wait)).await {
            Ok(Ok(()) | Err(Error::TaskFailed { .. })) => Ok(()),
            result => Err(format!(
                "could not settle adoption task {task}: {result:?}; stop: {stop:?}"
            )),
        }
    }

    async fn finish(self, outcome: std::thread::Result<()>) {
        if let Some(task) = &self.task
            && let Err(error) = self.stop_cleanup_task(task).await
        {
            // A still-active worker can create the target after a vacancy check.
            eprintln!("adoption fixture cleanup: {error}");
            match outcome {
                Err(panic) => std::panic::resume_unwind(panic),
                Ok(()) => panic!("{error}"),
            }
        }
        // Recheck through qm after the worker stops, including late-created VMs.
        let copy = self.cleanup_guest(self.copy);
        let source = self.cleanup_guest(self.source);
        let bridge = if self.bridge_created {
            self.ssh(&format!("ip link delete dev {}", self.bridge))
                .map(|_| ())
        } else {
            Ok(())
        };
        if let Err(panic) = outcome {
            for error in [copy, source, bridge].into_iter().filter_map(Result::err) {
                eprintln!("adoption fixture cleanup: {error}");
            }
            std::panic::resume_unwind(panic);
        }
        copy.unwrap();
        source.unwrap();
        bridge.unwrap();
    }

    fn disk_command(
        &self,
        volume: &str,
        command: impl FnOnce(&str) -> String,
    ) -> Result<String, String> {
        if ![self.source, self.copy]
            .iter()
            .any(|vmid| volume.starts_with(&format!("{STORAGE}:vm-{vmid}-")))
            || !volume
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b":-".contains(&byte))
        {
            return Err(format!("unexpected adoption fixture volume: {volume}"));
        }
        self.ssh(&command(volume))
    }

    fn create_source(&self, running: bool) {
        let vmid = self.source;
        let uuid = Uuid::now_v7();
        self.ssh(&format!(
            "qm create {vmid} --pool {POOL} --name adoption-source --tags contract-adoption \
             --smbios1 uuid={uuid} --vmgenid {uuid} --memory 128 --cores 1 --cpu qemu64 \
             --kvm 0 --ostype l26 --scsihw virtio-scsi-single --serial0 socket \
             --scsi0 {STORAGE}:1 --scsi1 {STORAGE}:1 \
             --net0 virtio=02:00:00:00:00:10,bridge=vmbr0,link_down=1 \
             --net1 e1000=02:00:00:00:00:11,bridge=vmbr0,link_down=1"
        ))
        .unwrap();
        let disk = self
            .ssh(&format!(
                "qm config {vmid} | sed -n 's/^scsi0: \\([^,]*\\).*/\\1/p'"
            ))
            .unwrap();
        self.disk_command(disk.trim(), |volume| {
            format!(
                r#"printf %s {PAYLOAD} | dd of="$(pvesm path {volume})" conv=notrunc status=none"#
            )
        })
        .unwrap();
        if running {
            self.ssh(&format!("qm start {vmid}")).unwrap();
        }
    }

    async fn candidate(&self, vmid: u32) -> AdoptionCandidate {
        self.client
            .get_adoption_candidate(vmid)
            .await
            .unwrap()
            .unwrap()
    }

    async fn wait(&mut self, task: Upid, kind: &str, vmid: u32) {
        self.task = Some(task);
        let task = self.task.as_ref().unwrap();
        let mut fields = task.as_str().split(':').skip(5);
        assert_eq!(fields.next(), Some(kind), "{task}");
        assert_eq!(fields.next(), Some(vmid.to_string().as_str()), "{task}");
        self.client.wait_task(task, WAIT).await.unwrap();
        assert_eq!(
            self.client
                .task_status(task)
                .await
                .unwrap()
                .exitstatus
                .as_deref(),
            Some("OK"),
            "{task}"
        );
        self.task = None;
    }

    async fn prepare(
        &mut self,
        source: &AdoptionCandidate,
    ) -> (AdoptionCloneRequest, Upid, AdoptionCopyIdentity) {
        // Live cloning warns if the original tap has no bridge. Keep both
        // original NICs attached with links down and rewire only the copy.
        self.ssh(&format!("ip link add {} type bridge", self.bridge))
            .unwrap();
        self.bridge_created = true;
        self.ssh(&format!("ip link set dev {} up", self.bridge))
            .unwrap();
        let network = self.network();
        let adoption_id = Uuid::now_v7();
        let req = AdoptionCloneRequest {
            adoption_id,
            source_vmid: self.source,
            source_identity: source.identity.clone().expect("reviewed source identity"),
            new_vmid: self.copy,
            name: format!("adoption-{adoption_id}"),
        };

        let c = self.client.clone();
        c.check_adoption_devices(&req).await.unwrap();
        let task = c.clone_adoption_source(&req).await.unwrap();
        self.wait(task.clone(), "qmclone", self.source).await;
        let identity = c.observe_adoption_copy(&req, &task).await.unwrap();
        assert_ne!(identity.smbios_uuid, req.source_identity.smbios_uuid);
        assert_refused(c.clone_adoption_source(&req).await, self.copy);
        assert_eq!(self.candidate(self.source).await, *source);
        assert!(matches!(
            c.find_vm(self.copy).await,
            Err(Error::Guard(GuardViolation::MissingTag { .. }))
        ));

        for _ in 0..2 {
            assert!(
                c.configure_adoption_copy(&req, &task, &identity, &network)
                    .await
                    .unwrap(),
                "preparation keeps the copy fenced by its adoption marker"
            );
        }
        let copy = self.candidate(self.copy).await;
        assert_eq!(copy.status, "stopped");
        assert_eq!(copy.name.as_deref(), Some(network.name));
        assert_eq!(copy.disks.len(), 2);
        for (slot, disk) in &copy.disks {
            let volume = disk.split(',').next().unwrap();
            assert_ne!(disk, &source.disks[slot]);
            assert!(volume.starts_with(&format!("{STORAGE}:vm-{}-", self.copy)));
        }
        let boot_disk = copy.disks["scsi0"].split(',').next().unwrap();
        let data = self
            .disk_command(boot_disk, |volume| {
                format!(r#"head -c {} "$(pvesm path {volume})""#, PAYLOAD.len())
            })
            .unwrap();
        assert_eq!(data, PAYLOAD);
        assert_eq!(copy.nics.len(), 2);
        let primary = &copy.nics["net0"];
        assert!(primary.starts_with(&format!("virtio={}", network.mac)));
        assert!(
            primary
                .split(',')
                .any(|part| part == format!("bridge={}", network.vnet))
        );
        assert!(primary.split(',').any(|part| part == "link_down=1"));
        let secondary = &copy.nics["net1"];
        assert!(secondary.starts_with("e1000="));
        assert!(!secondary.split(',').any(|part| part.starts_with("bridge=")));
        assert!(secondary.split(',').any(|part| part == "link_down=1"));
        assert_eq!(self.candidate(self.source).await, *source);
        (req, task, identity)
    }
    fn network(&self) -> AdoptionNetwork<'static> {
        AdoptionNetwork {
            name: "adopted-contract",
            vnet: self.bridge,
            mac: "02:00:00:00:00:20",
        }
    }
}

fn assert_refused<T: Debug>(result: pve_client::Result<T>, vmid: u32) {
    let error = result.expect_err("adoption request should fail closed");
    assert!(
        matches!(&error, Error::Guard(GuardViolation::NotOwned { kind: "adoption VM", id, .. })
            if id == &vmid.to_string()),
        "expected an adoption guard refusal for {vmid}: {error:?}"
    );
}

#[tokio::test]
async fn adoption_full_clone_rollback() {
    let mut fixture = Fixture::new(9800, 19020, "adopt20");
    let c = fixture.client.clone();
    let outcome = AssertUnwindSafe(async {
        fixture.create_source(false);
        let source = fixture.candidate(fixture.source).await;
        assert_eq!(source.status, "stopped");
        let (req, clone, identity) = fixture.prepare(&source).await;

        let wrong_task = Upid::parse(&clone.as_str().replace(":qmclone:", ":qmstart:")).unwrap();
        assert_refused(
            c.delete_adoption_copy(&req, &wrong_task, &identity).await,
            fixture.copy,
        );
        let wrong_identity = AdoptionCopyIdentity {
            vmgenid: Uuid::now_v7(),
            ..identity.clone()
        };
        assert_refused(
            c.delete_adoption_copy(&req, &clone, &wrong_identity).await,
            fixture.copy,
        );
        let delete = c
            .delete_adoption_copy(&req, &clone, &identity)
            .await
            .unwrap();
        fixture.wait(delete, "qmdestroy", fixture.copy).await;
        assert_eq!(
            c.vmid_occupancy(fixture.copy).await.unwrap(),
            VmidOccupancy::Free
        );
        assert!(fixture.volumes(fixture.copy).unwrap().is_empty());
        assert_eq!(fixture.candidate(fixture.source).await, source);
    })
    .catch_unwind()
    .await;
    fixture.finish(outcome).await;
}

#[tokio::test]
async fn adoption_confirm_retires_source() {
    let mut fixture = Fixture::new(9801, 19021, "adopt21");
    let c = fixture.client.clone();
    let outcome = AssertUnwindSafe(async {
        fixture.create_source(true);
        let source = fixture.candidate(fixture.source).await;
        assert_eq!(source.status, "running");
        let (mut req, clone, identity) = fixture.prepare(&source).await;
        let retire = ConfirmedAdoptionSource {
            source_vmid: fixture.source,
            source_identity: req.source_identity.clone(),
            copy_vmid: fixture.copy,
            copy_identity: identity.clone(),
        };
        assert_refused(c.stop_adoption_source(&retire).await, fixture.source);

        // Confirm uses the prepared VM's final name and then retires the source.
        let network = fixture.network();
        req.name = network.name.into();
        c.finish_adoption_clone(&req, &clone, &identity)
            .await
            .unwrap();
        c.verify_prepared_adoption_copy(&req, &clone, &identity, &network)
            .await
            .unwrap();
        let copy = c.find_vm(fixture.copy).await.unwrap().unwrap();
        assert!(c.guard().has_tag(&copy.tags));
        assert!(copy.tags.split(';').any(|tag| tag == "contract-adoption"));
        assert_eq!(copy.config_str("serial0").as_deref(), Some("socket"));
        assert!(
            copy.config_str("description")
                .is_none_or(|value| value.is_empty())
        );
        assert_eq!(fixture.candidate(fixture.source).await, source);

        assert_refused(c.delete_adoption_source(&retire).await, fixture.source);

        let stop = c
            .stop_adoption_source(&retire)
            .await
            .unwrap()
            .expect("source stop task");
        fixture.wait(stop, "qmstop", fixture.source).await;
        let stopped = AdoptionCandidate {
            status: "stopped".into(),
            ..source
        };
        assert_eq!(fixture.candidate(fixture.source).await, stopped);
        assert_eq!(c.stop_adoption_source(&retire).await.unwrap(), None);

        // Outside the pool the same guest is no longer eligible, even with its
        // original identity and a verified, finalized destination.
        fixture
            .ssh(&format!(
                "pvesh set /pools/{POOL} --vms {} --delete 1",
                fixture.source
            ))
            .unwrap();
        assert!(
            c.get_adoption_candidate(fixture.source)
                .await
                .unwrap()
                .is_none()
        );
        assert_refused(c.stop_adoption_source(&retire).await, fixture.source);
        assert_refused(c.delete_adoption_source(&retire).await, fixture.source);
        fixture
            .ssh(&format!("pvesh set /pools/{POOL} --vms {}", fixture.source))
            .unwrap();
        assert_eq!(fixture.candidate(fixture.source).await, stopped);

        let delete = c
            .delete_adoption_source(&retire)
            .await
            .unwrap()
            .expect("source deletion task");
        fixture.wait(delete, "qmdestroy", fixture.source).await;
        fixture
            .ssh(&format!(
                "pvesh get /cluster/nextid --vmid {}",
                fixture.source
            ))
            .unwrap();
        assert!(fixture.volumes(fixture.source).unwrap().is_empty());
        assert_eq!(fixture.volumes(fixture.copy).unwrap().len(), 2);
        assert_eq!(
            c.find_vm(fixture.copy).await.unwrap().unwrap().config,
            copy.config
        );

        // A same-name, same-pool guest at the same VMID cannot satisfy the
        // recorded source identity, even though it is stopped and untagged.
        fixture.create_source(false);
        let replacement = fixture.candidate(fixture.source).await;
        assert_ne!(
            replacement.identity.as_ref().unwrap().smbios_uuid,
            retire.source_identity.smbios_uuid
        );
        assert_refused(c.stop_adoption_source(&retire).await, fixture.source);
        assert_refused(c.delete_adoption_source(&retire).await, fixture.source);
        assert_eq!(fixture.candidate(fixture.source).await, replacement);
    })
    .catch_unwind()
    .await;
    fixture.finish(outcome).await;
}
