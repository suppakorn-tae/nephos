//! LXC containers: the VPC gateway (NET-11, ARC-08).
//!
//! A container is a guest like a VM, so it passes the same isolation guard
//! (ISO-01/02): VMID range, Nephos pool and Nephos tag, checked against a fresh
//! read. Only unprivileged containers are created; a privileged one would need
//! root-level host access that Nephos does not use.

use crate::client::{GuestKind, PveClient, upid_from};
use crate::error::{Error, Result};
use crate::guard::{valid_name, valid_tag};
use crate::storage::valid_volume_id;
use crate::task::Upid;
use crate::types::{PowerState, VmStatus};

mod net;
mod nets;
mod power;

pub use net::LxcNet;

/// A Nephos container that passed the guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lxc {
    /// Container ID (always in the Nephos range).
    pub vmid: u32,
    /// Node it lives on.
    pub node: String,
    /// Tag list as stored by Proxmox (`a;b`).
    pub tags: String,
}

/// Everything needed to create one unprivileged container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LxcCreate {
    /// Node to create it on.
    pub node: String,
    /// Container ID, allocated by the database before this call (ARC-03).
    pub vmid: u32,
    /// Template volume, e.g. `local:vztmpl/debian-13-standard_amd64.tar.zst`.
    pub ostemplate: String,
    /// Host name inside the container.
    pub hostname: Option<String>,
    /// CPU cores.
    pub cores: Option<u32>,
    /// CPU weight (Proxmox `cpuunits`), 1..=10000; Proxmox's default is 100.
    pub cpuunits: Option<u32>,
    /// Memory, MiB.
    pub memory_mib: Option<u32>,
    /// Swap, MiB.
    pub swap_mib: Option<u32>,
    /// Storage for the root filesystem, with `rootfs_gib`.
    pub storage: Option<String>,
    /// Root filesystem size, GiB.
    pub rootfs_gib: Option<u32>,
    /// Network legs (`net0`, `net1`, ...).
    pub nets: Vec<LxcNet>,
    /// Extra tags; the Nephos tag is always added.
    pub tags: Vec<String>,
}

impl LxcCreate {
    /// A container from `ostemplate` with no resources set yet.
    pub fn new(node: impl Into<String>, vmid: u32, ostemplate: impl Into<String>) -> Self {
        Self {
            node: node.into(),
            vmid,
            ostemplate: ostemplate.into(),
            hostname: None,
            cores: None,
            cpuunits: None,
            memory_mib: None,
            swap_mib: None,
            storage: None,
            rootfs_gib: None,
            nets: Vec::new(),
            tags: Vec::new(),
        }
    }

    /// Set the host name.
    pub fn hostname(mut self, hostname: impl Into<String>) -> Self {
        self.hostname = Some(hostname.into());
        self
    }

    /// Set cores and memory (MiB).
    pub fn resources(mut self, cores: u32, memory_mib: u32) -> Self {
        self.cores = Some(cores);
        self.memory_mib = Some(memory_mib);
        self
    }

    /// Set the CPU weight (`cpuunits`): a share under contention, not a cap.
    pub fn cpuunits(mut self, units: u32) -> Self {
        self.cpuunits = Some(units);
        self
    }

    /// Set swap, MiB; 0 means none. Proxmox uses 512 when unset.
    pub fn swap(mut self, swap_mib: u32) -> Self {
        self.swap_mib = Some(swap_mib);
        self
    }

    /// Put the root filesystem on `storage`.
    pub fn rootfs(mut self, storage: impl Into<String>, gib: u32) -> Self {
        self.storage = Some(storage.into());
        self.rootfs_gib = Some(gib);
        self
    }

    /// Add a network leg.
    pub fn net(mut self, net: LxcNet) -> Self {
        self.nets.push(net);
        self
    }

    /// Add a tag besides the Nephos tag.
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        self.tags.push(tag.into());
        self
    }

    fn validate(&self) -> Result<()> {
        if !valid_name(&self.node) {
            return Err(Error::Config(format!("invalid node `{}`", self.node)));
        }
        if !valid_volume_id(&self.ostemplate)
            || !self
                .ostemplate
                .split_once(':')
                .is_some_and(|(_, p)| p.starts_with("vztmpl/"))
        {
            return Err(Error::Config(format!(
                "`{}` is not a container template",
                self.ostemplate
            )));
        }
        if let Some(hostname) = &self.hostname
            && !valid_hostname(hostname)
        {
            return Err(Error::Config(format!("invalid host name `{hostname}`")));
        }
        for (what, value) in [
            ("cores", self.cores),
            ("memory", self.memory_mib),
            ("rootfs", self.rootfs_gib),
        ] {
            if let Some(v) = value
                && v == 0
            {
                return Err(Error::Config(format!("{what} must not be 0")));
            }
        }
        if self
            .cpuunits
            .is_some_and(|units| !(1..=10_000).contains(&units))
        {
            return Err(Error::Config("cpuunits must be between 1 and 10000".into()));
        }
        if self.storage.is_some() != self.rootfs_gib.is_some() {
            return Err(Error::Config(
                "storage and rootfs size must be given together".into(),
            ));
        }
        if let Some(storage) = &self.storage
            && !valid_name(storage)
        {
            return Err(Error::Config(format!("invalid storage `{storage}`")));
        }
        for tag in &self.tags {
            if !valid_tag(tag) {
                return Err(Error::Config(format!("invalid tag `{tag}`")));
            }
        }
        for (i, net) in self.nets.iter().enumerate() {
            net.config(i)?;
        }
        Ok(())
    }
}

impl PveClient {
    /// Read one container through the guard (ISO-01/02).
    pub async fn find_lxc(&self, vmid: u32) -> Result<Option<Lxc>> {
        Ok(self.find_guest(GuestKind::Lxc, vmid).await?.map(|g| Lxc {
            vmid: g.vmid,
            node: g.node,
            tags: g.tags,
        }))
    }

    async fn require_lxc(&self, vmid: u32) -> Result<Lxc> {
        let guest = self.require_guest(GuestKind::Lxc, vmid).await?;
        Ok(Lxc {
            vmid: guest.vmid,
            node: guest.node,
            tags: guest.tags,
        })
    }

    /// Power state and lock of a Nephos container.
    pub async fn lxc_status(&self, vmid: u32) -> Result<VmStatus> {
        let lxc = self.require_lxc(vmid).await?;
        self.guest_status(GuestKind::Lxc, &lxc.node, vmid).await
    }

    /// Create an unprivileged container in the Nephos pool with the Nephos tag.
    ///
    /// Retry-safe: `None` when the container already exists. The container is
    /// not started; call [`Self::start_lxc`] afterwards, which is also safe to
    /// retry.
    pub async fn create_lxc(&self, req: &LxcCreate) -> Result<Option<Upid>> {
        self.guard().check_vmid(req.vmid)?;
        req.validate()?;
        if self.find_lxc(req.vmid).await?.is_some() {
            return Ok(None);
        }
        let mut tags = vec![self.guard().tag().to_owned()];
        for tag in &req.tags {
            if tag != self.guard().tag() && !tags.contains(tag) {
                tags.push(tag.clone());
            }
        }
        let mut form: Vec<(String, String)> = vec![
            ("vmid".into(), req.vmid.to_string()),
            ("ostemplate".into(), req.ostemplate.clone()),
            ("pool".into(), self.guard().pool().to_owned()),
            ("tags".into(), tags.join(";")),
            // NET-11 requires an unprivileged container.
            ("unprivileged".into(), "1".into()),
        ];
        for (key, value) in [
            ("hostname", req.hostname.clone()),
            ("cores", req.cores.map(|v| v.to_string())),
            ("cpuunits", req.cpuunits.map(|v| v.to_string())),
            ("memory", req.memory_mib.map(|v| v.to_string())),
            ("swap", req.swap_mib.map(|v| v.to_string())),
            ("storage", req.storage.clone()),
        ] {
            if let Some(value) = value {
                form.push((key.to_owned(), value));
            }
        }
        if let (Some(storage), Some(gib)) = (&req.storage, req.rootfs_gib) {
            form.push(("rootfs".into(), format!("{storage}:{gib}")));
        }
        for (i, net) in req.nets.iter().enumerate() {
            form.push((format!("net{i}"), net.config(i)?));
        }
        let upid = self
            .send_owned(reqwest::Method::POST, &["nodes", &req.node, "lxc"], &form)
            .await?;
        Ok(Some(upid_from(&upid)?))
    }

    /// Start a Nephos container. `None` when it is already running.
    pub async fn start_lxc(&self, vmid: u32) -> Result<Option<Upid>> {
        self.power_lxc(vmid, "start", PowerState::Running).await
    }

    /// Stop a Nephos container. `None` when it is already stopped.
    pub async fn stop_lxc(&self, vmid: u32) -> Result<Option<Upid>> {
        self.power_lxc(vmid, "stop", PowerState::Stopped).await
    }

    /// Ask a Nephos container to shut down. `None` when it is already stopped.
    pub async fn shutdown_lxc(&self, vmid: u32) -> Result<Option<Upid>> {
        self.power_lxc(vmid, "shutdown", PowerState::Stopped).await
    }

    async fn power_lxc(
        &self,
        vmid: u32,
        action: &str,
        done_when: PowerState,
    ) -> Result<Option<Upid>> {
        let lxc = self.require_lxc(vmid).await?;
        if self
            .guest_status(GuestKind::Lxc, &lxc.node, vmid)
            .await?
            .power()
            == done_when
        {
            return Ok(None);
        }
        let upid = self
            .send(
                reqwest::Method::POST,
                &[
                    "nodes",
                    &lxc.node,
                    "lxc",
                    &vmid.to_string(),
                    "status",
                    action,
                ],
                &[],
                &[],
            )
            .await?;
        Ok(Some(upid_from(&upid)?))
    }

    /// Delete a Nephos container and its disks. `None` when it is already gone.
    /// A running container is refused by Proxmox; stop it first so a delete
    /// never hides a live gateway.
    pub async fn delete_lxc(&self, vmid: u32) -> Result<Option<Upid>> {
        let lxc = self.find_lxc(vmid).await.map_err(|error| match error {
            Error::Guard(_) => error,
            _ => Error::LxcDeletePreflight(Box::new(error)),
        })?;
        let Some(lxc) = lxc else {
            return Ok(None);
        };
        let upid = self
            .send(
                reqwest::Method::DELETE,
                &["nodes", &lxc.node, "lxc", &vmid.to_string()],
                &[("purge", "1".into())],
                &[],
            )
            .await?;
        Ok(Some(upid_from(&upid)?))
    }
}

/// A host name: one or more DNS labels, no leading or trailing hyphen.
fn valid_hostname(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

#[cfg(test)]
mod tests {
    use super::net::valid_address;
    use super::*;

    #[test]
    fn create_requests_are_validated() {
        let base = || {
            LxcCreate::new("node-1", 10_100, "local:vztmpl/debian-13.tar.zst")
                .resources(1, 256)
                .rootfs("local-lvm", 4)
                .net(LxcNet::new("vmbr0").dhcp())
                .tag("vpc-abc")
        };
        assert!(base().validate().is_ok());
        for invalid in [0, 10_001] {
            assert!(matches!(
                base().cpuunits(invalid).validate(),
                Err(Error::Config(message)) if message == "cpuunits must be between 1 and 10000"
            ));
        }
        assert!(base().cpuunits(1).validate().is_ok());
        assert!(base().cpuunits(10_000).validate().is_ok());
        assert!(base().swap(0).validate().is_ok());
        assert!(
            LxcCreate::new("node-1", 10_100, "local:iso/x.iso")
                .validate()
                .is_err()
        );
        assert!(
            LxcCreate::new("../n", 10_100, "local:vztmpl/x.tar.zst")
                .validate()
                .is_err()
        );
        assert!(base().hostname("-bad").validate().is_err());
        assert!(base().rootfs("local-lvm", 0).validate().is_err());
        let mut no_rootfs = base();
        no_rootfs.rootfs_gib = None;
        assert!(no_rootfs.validate().is_err());
        assert!(base().tag("bad tag").validate().is_err());
    }

    #[test]
    fn host_names_and_addresses() {
        assert!(valid_hostname("vpc-abc123"));
        assert!(valid_hostname("a.b.example"));
        assert!(!valid_hostname(""));
        assert!(!valid_hostname("-a"));
        assert!(!valid_hostname("a-"));
        assert!(!valid_hostname("a_b"));
        assert!(valid_address("10.0.0.2/24"));
        assert!(valid_address("fd00::2/64"));
        assert!(valid_address("dhcp"));
        assert!(!valid_address("1.2.3.4 && reboot"));
    }
}
