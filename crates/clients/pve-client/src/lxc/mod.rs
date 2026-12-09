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
mod nets;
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

/// One network interface of a container being created. The gateway gets one
/// leg per subnet (NET-11).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LxcNet {
    /// Bridge on the node, e.g. `vmbr0`.
    pub bridge: String,
    /// Address with prefix (`10.10.40.2/24`), `dhcp`, or `manual`.
    pub ip: Option<String>,
    /// Default gateway for this leg.
    pub gateway: Option<String>,
    /// Fixed MAC address; Proxmox generates one when absent.
    pub hwaddr: Option<String>,
    /// MTU for this leg (AD-12 uses 1450 inside a VPC).
    pub mtu: Option<u16>,
    /// Enable the container firewall on this leg.
    pub firewall: bool,
}

impl LxcNet {
    /// A leg on `bridge` with no address yet.
    pub fn new(bridge: impl Into<String>) -> Self {
        Self {
            bridge: bridge.into(),
            ip: None,
            gateway: None,
            hwaddr: None,
            mtu: None,
            firewall: false,
        }
    }

    /// Set a static address (`cidr`) and optionally its gateway.
    pub fn address(mut self, cidr: impl Into<String>, gateway: impl Into<String>) -> Self {
        self.ip = Some(cidr.into());
        self.gateway = Some(gateway.into());
        self
    }

    /// Use DHCP for this leg.
    pub fn dhcp(mut self) -> Self {
        self.ip = Some("dhcp".into());
        self
    }

    /// Set a fixed MAC address.
    pub fn mac(mut self, hwaddr: impl Into<String>) -> Self {
        self.hwaddr = Some(hwaddr.into());
        self
    }

    /// Set the MTU.
    pub fn mtu(mut self, mtu: u16) -> Self {
        self.mtu = Some(mtu);
        self
    }

    /// Enable the firewall on this leg.
    pub fn firewall(mut self) -> Self {
        self.firewall = true;
        self
    }

    /// The `netN` value Proxmox stores.
    fn config(&self, index: usize) -> Result<String> {
        if !valid_name(&self.bridge) {
            return Err(Error::Config(format!("invalid bridge `{}`", self.bridge)));
        }
        let mut parts = vec![
            format!("name=eth{index}"),
            format!("bridge={}", self.bridge),
        ];
        if let Some(ip) = &self.ip {
            if !valid_address(ip) {
                return Err(Error::Config(format!("invalid address `{ip}`")));
            }
            parts.push(format!("ip={ip}"));
        }
        if let Some(gateway) = &self.gateway {
            if !valid_address(gateway) || gateway.eq_ignore_ascii_case("dhcp") {
                return Err(Error::Config(format!("invalid gateway `{gateway}`")));
            }
            parts.push(format!("gw={gateway}"));
        }
        if let Some(mac) = &self.hwaddr {
            if !valid_mac(mac) {
                return Err(Error::Config(format!("invalid MAC address `{mac}`")));
            }
            parts.push(format!("hwaddr={mac}"));
        }
        if let Some(mtu) = self.mtu {
            if !(576..=65535).contains(&mtu) {
                return Err(Error::Config(format!("invalid MTU {mtu}")));
            }
            parts.push(format!("mtu={mtu}"));
        }
        if self.firewall {
            parts.push("firewall=1".into());
        }
        Ok(parts.join(","))
    }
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
            ("swap", self.swap_mib),
            ("rootfs", self.rootfs_gib),
        ] {
            if let Some(v) = value
                && v == 0
            {
                return Err(Error::Config(format!("{what} must not be 0")));
            }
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
        let Some(lxc) = self.find_lxc(vmid).await? else {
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

/// A container address: `dhcp`, `manual`, or an IPv4/IPv6 address with prefix.
fn valid_address(value: &str) -> bool {
    matches!(value, "dhcp" | "manual")
        || (!value.is_empty()
            && value.len() <= 64
            && value
                .chars()
                .all(|c| c.is_ascii_hexdigit() || matches!(c, '.' | ':' | '/')))
}

fn valid_mac(mac: &str) -> bool {
    let groups: Vec<&str> = mac.split(':').collect();
    groups.len() == 6
        && groups
            .iter()
            .all(|g| g.len() == 2 && g.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nets_are_formatted_and_validated() {
        let net = LxcNet::new("vmbr0")
            .address("10.10.40.2/24", "10.10.40.1")
            .mac("AA:BB:CC:DD:EE:01")
            .mtu(1450)
            .firewall();
        assert_eq!(
            net.config(1).unwrap(),
            "name=eth1,bridge=vmbr0,ip=10.10.40.2/24,gw=10.10.40.1,hwaddr=AA:BB:CC:DD:EE:01,mtu=1450,firewall=1"
        );
        assert!(LxcNet::new("vmbr0").mac("nope").config(0).is_err());
        assert!(LxcNet::new("a/b").config(0).is_err());
        assert!(LxcNet::new("vmbr0").mtu(1).config(0).is_err());
    }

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
