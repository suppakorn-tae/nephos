//! Create a VM from an imported disk image (IMG-11, issue #160): the VM an
//! image template is built from.
//!
//! Proxmox cannot create a VM *with* tags under a pool-scoped token: setting
//! `tags` needs `VM.Config.Options` on `/vms/<id>`, which a pool ACL does not
//! grant before the VM is in the pool (decision of 2026-12-08). So a create is
//! three steps, each safe to run twice:
//!
//! 1. [`PveClient::create_vm`]: the VM is created in the Nephos pool, without
//!    tags, and its description carries a create token the caller recorded in
//!    its database first.
//! 2. wait for the task.
//! 3. [`PveClient::finish_untagged_create`]: adds the Nephos tag, but only when
//!    five checks hold (VMID in range, member of the Nephos pool, no tags yet,
//!    token in the description matches the caller's recorded token, and the
//!    caller says its database has this create open). Any mismatch is a guard
//!    error and nothing is changed. This is a separate path: [`PveClient::find_vm`]
//!    keeps refusing every untagged VM, and nothing is ever deleted here.

use crate::client::{GuestKind, PveClient, upid_from};
use crate::error::{Error, Result};
use std::collections::BTreeMap;

use serde_json::Value;

use crate::error::GuardViolation;
use crate::guard::{parse_tags, valid_name};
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
    /// The random token the caller recorded as "being created" for this VMID
    /// before this call. It is written to the VM description and is what lets
    /// [`PveClient::finish_untagged_create`] recognise the VM as ours.
    pub create_token: String,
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
        create_token: impl Into<String>,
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
            create_token: create_token.into(),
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

    fn validate(&self) -> Result<()> {
        for (what, value) in [("node", &self.node), ("storage", &self.storage)] {
            if !valid_name(value) {
                return Err(Error::Config(format!("invalid {what} `{value}`")));
            }
        }
        if !valid_vm_name(&self.name) {
            return Err(Error::Config(format!("invalid VM name `{}`", self.name)));
        }
        // the disk must come from an `import` volume: `import-from` of any
        // other volume would copy an arbitrary disk (the storage may differ
        // from `storage`; import volumes live on shared storage)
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
        validate_token(&self.create_token)
    }
}

/// The disk config value that allocates a new disk on `storage` and fills it
/// from `source`: `<storage>:0,import-from=<source>`. The create and the
/// OS-disk rebuild both build it here.
pub(crate) fn import_disk_value(storage: &str, source: &str) -> String {
    format!("{storage}:0,import-from={source}")
}

/// Description line that carries the create token.
const TOKEN_PREFIX: &str = "nephos-create-token=";

/// A create token: a canonical (lower-case, hyphenated) UUID, nothing else.
/// It is the only proof that an untagged pool member is ours, so it must not be
/// a short or guessable string.
fn validate_token(token: &str) -> Result<()> {
    match uuid::Uuid::try_parse(token) {
        Ok(id) if id.hyphenated().to_string() == token => Ok(()),
        _ => Err(Error::Config(
            "create token must be a canonical UUID".into(),
        )),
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
    /// Create a stopped VM in the Nephos pool, its disk imported from
    /// `req.import_volid` (`scsi0: <storage>:0,import-from=...`), the guest
    /// agent enabled and a cloud-init drive. The VM has **no tags yet**: wait
    /// for the returned task, then call [`Self::finish_untagged_create`].
    ///
    /// Retry-safe (ARC-03): `None`, with nothing sent, when the VMID is already
    /// a member of the Nephos pool, whatever its tags (a half-finished create of
    /// ours is for [`Self::finish_untagged_create`], not for a second create).
    /// A VMID that exists outside the pool is refused by Proxmox itself.
    pub async fn create_vm(&self, req: &VmCreate) -> Result<Option<Upid>> {
        self.guard().check_vmid(req.vmid)?;
        req.validate()?;
        if self
            .pool_member_node(GuestKind::Vm, req.vmid)
            .await?
            .is_some()
        {
            return Ok(None);
        }
        if self.config.require_write_quorum
            && self
                .node_has_active_vm_mutations(&req.node, req.vmid)
                .await?
        {
            return Err(Error::Locked {
                vmid: req.vmid,
                lock: "active task".into(),
            });
        }
        let cloudinit = req.cloudinit_storage.as_deref().unwrap_or(&req.storage);
        let mut form: Vec<(String, String)> = vec![
            ("vmid".into(), req.vmid.to_string()),
            ("name".into(), req.name.clone()),
            ("pool".into(), self.guard().pool().to_owned()),
            (
                "description".into(),
                format!("{TOKEN_PREFIX}{}", req.create_token),
            ),
            ("agent".into(), "1".into()),
            ("scsihw".into(), "virtio-scsi-pci".into()),
            (
                "scsi0".into(),
                import_disk_value(&req.storage, &req.import_volid),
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

    /// Add the Nephos tag to a VM that [`Self::create_vm`] made, or finish an
    /// interrupted create. Returns `true` when the tag was added now, `false`
    /// when the VM is already ours and tagged.
    ///
    /// `create_token` must come from the caller's database, and only while its
    /// record says this VMID is being created. Besides that, all of these must
    /// hold, else [`GuardViolation::CreateRecoveryRefused`] (or `NotInPool`,
    /// `VmidOutOfRange`) and nothing is changed:
    ///
    /// 1. the VMID is in the Nephos range,
    /// 2. the VM is a member of the Nephos pool,
    /// 3. it has no tags at all (or already carries the Nephos tag),
    /// 4. its description is exactly `nephos-create-token=<create_token>`
    ///    (surrounding whitespace aside; no other line, no other case).
    ///
    /// A VM that carries a Proxmox `lock` (the create task still running) is
    /// not tagged: [`Error::Locked`], retry later.
    ///
    /// This is deliberately not [`Self::find_vm`]: that keeps refusing every
    /// untagged VM. Nothing is deleted, ever.
    pub async fn finish_untagged_create(&self, vmid: u32, create_token: &str) -> Result<bool> {
        self.guard().check_vmid(vmid)?;
        validate_token(create_token)?;
        let Some(node) = self.pool_member_node(GuestKind::Vm, vmid).await? else {
            return Err(GuardViolation::NotInPool {
                vmid,
                pool: self.guard().pool().to_owned(),
            }
            .into());
        };
        let config: BTreeMap<String, Value> = self
            .get(&["nodes", &node, "qemu", &vmid.to_string(), "config"], &[])
            .await?;
        let text = |key: &str| match config.get(key) {
            Some(Value::String(t)) => t.clone(),
            _ => String::new(),
        };
        let refuse = |why: &str| -> Error {
            GuardViolation::CreateRecoveryRefused {
                vmid,
                why: why.to_owned(),
            }
            .into()
        };
        if text("description").trim() != format!("{TOKEN_PREFIX}{create_token}") {
            return Err(refuse("its description does not carry this create token"));
        }
        let tags = text("tags");
        if self.guard().has_tag(&tags) {
            return Ok(false);
        }
        if parse_tags(&tags).next().is_some() {
            return Err(refuse("it already has tags that are not the Nephos tag"));
        }
        // the create task may still be running (a retry after a crash between
        // the POST and the wait): do not tag, and do not turn into a template,
        // a half-built VM. Retryable, not a guard violation.
        if let Some(lock) = config.get("lock") {
            return Err(Error::Locked {
                vmid,
                lock: lock.as_str().unwrap_or("unknown").to_owned(),
            });
        }
        let vm = crate::types::Vm {
            vmid,
            node,
            tags,
            config,
        };
        self.put_config(
            &vm,
            &crate::client::VmConfigUpdate::new().set("tags", self.guard().tag()),
        )
        .await?;
        Ok(true)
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
            "0190e0a0-0000-7000-8000-000000000001",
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
                create_token: "not a token".into(),
                ..req()
            },
        ] {
            assert!(r.validate().is_err(), "{r:?}");
        }
    }
}
