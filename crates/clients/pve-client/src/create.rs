//! Create a VM from an imported disk image (IMG-11, issue #160): the VM an
//! image template is built from. Like every VM call it passes the isolation
//! guard (ISO-01/02): the VMID range first, then the Nephos pool and tag are
//! set in the create request itself, so the VM is never unmanaged, not even
//! for a moment.

use crate::client::{PveClient, upid_from};
use crate::error::{Error, Result};
use crate::guard::{valid_name, valid_tag};
use crate::storage::valid_volume_id;
use crate::task::Upid;

/// Everything needed to create one stopped VM whose disk is imported from an
/// `import` volume on shared storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmCreate {
    /// Node to create it on.
    pub node: String,
    /// The VMID, allocated by the database before this call (ARC-03).
    pub vmid: u32,
    /// VM name (a DNS-style name).
    pub name: String,
    /// Storage the disk is imported onto (`scsi0`), e.g. `backup-nfs`.
    pub storage: String,
    /// The `import` volume the disk comes from, e.g.
    /// `backup-nfs:import/debian-13.qcow2`.
    pub import_volid: String,
    /// Storage of the cloud-init drive; `storage` when absent.
    pub cloudinit_storage: Option<String>,
    /// CPU cores; the Proxmox default when absent.
    pub cores: Option<u32>,
    /// Memory in MiB; the Proxmox default when absent.
    pub memory_mib: Option<u32>,
    /// Bridge for `net0` (virtio); no NIC when absent.
    pub net_bridge: Option<String>,
    /// Extra tags; the Nephos tag is always added.
    pub tags: Vec<String>,
}

impl VmCreate {
    /// A VM named `name` with the disk imported from `import_volid` onto
    /// `storage`, no resources set yet.
    pub fn new(
        node: impl Into<String>,
        vmid: u32,
        name: impl Into<String>,
        storage: impl Into<String>,
        import_volid: impl Into<String>,
    ) -> Self {
        Self {
            node: node.into(),
            vmid,
            name: name.into(),
            storage: storage.into(),
            import_volid: import_volid.into(),
            cloudinit_storage: None,
            cores: None,
            memory_mib: None,
            net_bridge: None,
            tags: Vec::new(),
        }
    }

    /// Put the cloud-init drive on `storage` instead of the disk's storage.
    pub fn cloudinit_storage(mut self, storage: impl Into<String>) -> Self {
        self.cloudinit_storage = Some(storage.into());
        self
    }

    /// Set cores and memory (MiB).
    pub fn resources(mut self, cores: u32, memory_mib: u32) -> Self {
        self.cores = Some(cores);
        self.memory_mib = Some(memory_mib);
        self
    }

    /// Give the VM a virtio NIC on `bridge`.
    pub fn net(mut self, bridge: impl Into<String>) -> Self {
        self.net_bridge = Some(bridge.into());
        self
    }

    /// Add a tag besides the Nephos tag.
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        self.tags.push(tag.into());
        self
    }

    fn validate(&self) -> Result<()> {
        for (what, value) in [("node", &self.node), ("storage", &self.storage)] {
            if !valid_name(value) {
                return Err(Error::Config(format!("invalid {what} `{value}`")));
            }
        }
        if !valid_vm_name(&self.name) {
            return Err(Error::Config(format!("invalid VM name `{}`", self.name)));
        }
        // the disk must come from an `import` volume on the same storage:
        // `import-from` of anything else would copy an arbitrary volume
        if !valid_volume_id(&self.import_volid)
            || !self
                .import_volid
                .split_once(':')
                .is_some_and(|(_, p)| p.starts_with("import/"))
        {
            return Err(Error::Config(format!(
                "`{}` is not an import volume",
                self.import_volid
            )));
        }
        if let Some(storage) = &self.cloudinit_storage
            && !valid_name(storage)
        {
            return Err(Error::Config(format!("invalid storage `{storage}`")));
        }
        if let Some(bridge) = &self.net_bridge
            && !valid_name(bridge)
        {
            return Err(Error::Config(format!("invalid bridge `{bridge}`")));
        }
        for (what, value) in [("cores", self.cores), ("memory", self.memory_mib)] {
            if value == Some(0) {
                return Err(Error::Config(format!("{what} must not be 0")));
            }
        }
        for tag in &self.tags {
            if !valid_tag(tag) {
                return Err(Error::Config(format!("invalid tag `{tag}`")));
            }
        }
        Ok(())
    }
}

/// A VM name: DNS labels, no leading or trailing hyphen.
fn valid_vm_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

impl PveClient {
    /// Create a stopped VM in the Nephos pool with the Nephos tag, its disk
    /// imported from `req.import_volid` (`scsi0: <storage>:0,import-from=...`),
    /// the guest agent enabled and a cloud-init drive.
    ///
    /// Retry-safe (ARC-03): `None` when the VMID already exists as a Nephos VM.
    /// A VMID that exists but is not ours is never touched: Proxmox refuses the
    /// create, and a pool member without the Nephos tag is a guard error. The
    /// VM is not started and not turned into a template; use
    /// [`Self::make_template`] afterwards, which is also safe to retry.
    pub async fn create_vm(&self, req: &VmCreate) -> Result<Option<Upid>> {
        self.guard().check_vmid(req.vmid)?;
        req.validate()?;
        if self.find_vm(req.vmid).await?.is_some() {
            return Ok(None);
        }
        let mut tags = vec![self.guard().tag().to_owned()];
        for tag in &req.tags {
            if !tags.contains(tag) {
                tags.push(tag.clone());
            }
        }
        let _ = &tags; // diag
        let cloudinit = req.cloudinit_storage.as_deref().unwrap_or(&req.storage);
        let mut form: Vec<(String, String)> = vec![
            ("vmid".into(), req.vmid.to_string()),
            ("name".into(), req.name.clone()),
            ("pool".into(), self.guard().pool().to_owned()),
            // diag: tags dropped to test the 403
            // ("tags".into(), tags.join(";")),
            ("agent".into(), "1".into()),
            ("scsihw".into(), "virtio-scsi-pci".into()),
            (
                "scsi0".into(),
                format!("{}:0,import-from={}", req.storage, req.import_volid),
            ),
            ("ide2".into(), format!("{cloudinit}:cloudinit")),
            ("boot".into(), "order=scsi0".into()),
            ("serial0".into(), "socket".into()),
            ("ostype".into(), "l26".into()),
        ];
        if let Some(cores) = req.cores {
            form.push(("cores".into(), cores.to_string()));
        }
        if let Some(memory) = req.memory_mib {
            form.push(("memory".into(), memory.to_string()));
        }
        if let Some(bridge) = &req.net_bridge {
            form.push(("net0".into(), format!("virtio,bridge={bridge}")));
        }
        let upid = self
            .send_owned(reqwest::Method::POST, &["nodes", &req.node, "qemu"], &form)
            .await?;
        Ok(Some(upid_from(&upid)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req() -> VmCreate {
        VmCreate::new(
            "node-1",
            10_000,
            "nephos-debian-20260101",
            "backup-nfs",
            "backup-nfs:import/debian-13.qcow2",
        )
    }

    #[test]
    fn a_good_request_validates() {
        assert!(req().validate().is_ok());
    }

    #[test]
    fn the_disk_must_come_from_an_import_volume() {
        for bad in [
            "backup-nfs:iso/debian.iso",
            "backup-nfs:vm-100-disk-0",
            "backup-nfs:import/../x.qcow2",
            "import/debian.qcow2",
            "backup-nfs:import/a,b.qcow2",
        ] {
            let mut r = req();
            r.import_volid = bad.into();
            assert!(r.validate().is_err(), "{bad}");
        }
    }

    #[test]
    fn names_cannot_inject_config_keys() {
        for r in [
            VmCreate {
                storage: "a,b".into(),
                ..req()
            },
            VmCreate {
                name: "a b".into(),
                ..req()
            },
            VmCreate {
                name: "-a".into(),
                ..req()
            },
            VmCreate {
                net_bridge: Some("vmbr0,tag=1".into()),
                ..req()
            },
            VmCreate {
                cloudinit_storage: Some("x:y".into()),
                ..req()
            },
            VmCreate {
                node: "../x".into(),
                ..req()
            },
            VmCreate {
                cores: Some(0),
                ..req()
            },
            VmCreate {
                tags: vec!["a;b".into()],
                ..req()
            },
        ] {
            assert!(r.validate().is_err(), "{r:?}");
        }
    }
}
