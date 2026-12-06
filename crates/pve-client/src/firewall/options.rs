//! Firewall options at cluster, VM and VNet level (FW-01, FW-03). Typed fields
//! only: the keys are fixed and the values are enums or booleans.

use std::collections::BTreeMap;

use reqwest::Method;
use serde::Deserialize;
use serde_json::Value;

use crate::client::PveClient;
use crate::error::Result;
use crate::sdn::names::{Form, flag, flex_bool, scalar};

/// Default action of a chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    /// Let traffic through.
    Accept,
    /// Drop and tell the sender.
    Reject,
    /// Drop silently.
    Drop,
}

impl Policy {
    fn as_str(self) -> &'static str {
        match self {
            Policy::Accept => "ACCEPT",
            Policy::Reject => "REJECT",
            Policy::Drop => "DROP",
        }
    }
}

/// Firewall log level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    /// `emerg`.
    Emerg,
    /// `alert`.
    Alert,
    /// `crit`.
    Crit,
    /// `err`.
    Err,
    /// `warning`.
    Warning,
    /// `notice`.
    Notice,
    /// `info`.
    Info,
    /// `debug`.
    Debug,
    /// `nolog`.
    Nolog,
}

impl LogLevel {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            LogLevel::Emerg => "emerg",
            LogLevel::Alert => "alert",
            LogLevel::Crit => "crit",
            LogLevel::Err => "err",
            LogLevel::Warning => "warning",
            LogLevel::Notice => "notice",
            LogLevel::Info => "info",
            LogLevel::Debug => "debug",
            LogLevel::Nolog => "nolog",
        }
    }
}

/// Options of one Nephos VM's firewall. `None` leaves a setting alone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VmFirewallOptions {
    /// Turn the VM's firewall on or off.
    pub enable: Option<bool>,
    /// Allow DHCP.
    pub dhcp: Option<bool>,
    /// Only the VM's own addresses may leave it.
    pub ipfilter: Option<bool>,
    /// Only the VM's own MAC may leave it.
    pub macfilter: Option<bool>,
    /// Allow IPv6 neighbour discovery.
    pub ndp: Option<bool>,
    /// Allow router advertisements.
    pub radv: Option<bool>,
    /// Default for inbound traffic.
    pub policy_in: Option<Policy>,
    /// Default for outbound traffic.
    pub policy_out: Option<Policy>,
    /// Log level of inbound traffic.
    pub log_level_in: Option<LogLevel>,
    /// Log level of outbound traffic.
    pub log_level_out: Option<LogLevel>,
}

impl VmFirewallOptions {
    fn form(&self) -> Form {
        let mut f = Form::new();
        for (key, v) in [
            ("enable", self.enable),
            ("dhcp", self.dhcp),
            ("ipfilter", self.ipfilter),
            ("macfilter", self.macfilter),
            ("ndp", self.ndp),
            ("radv", self.radv),
        ] {
            f.put_opt(key, v.map(flag));
        }
        f.put_opt("policy_in", self.policy_in.map(Policy::as_str))
            .put_opt("policy_out", self.policy_out.map(Policy::as_str))
            .put_opt("log_level_in", self.log_level_in.map(LogLevel::as_str))
            .put_opt("log_level_out", self.log_level_out.map(LogLevel::as_str));
        f
    }
}

/// Options of one Nephos VNet's firewall (the VPC firewall, FW-01).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VnetFirewallOptions {
    /// Turn the VNet's firewall on or off.
    pub enable: Option<bool>,
    /// Default for forwarded traffic.
    pub policy_forward: Option<Policy>,
    /// Log level of forwarded traffic.
    pub log_level_forward: Option<LogLevel>,
}

impl VnetFirewallOptions {
    fn form(&self) -> Form {
        let mut f = Form::new();
        f.put_opt("enable", self.enable.map(flag))
            .put_opt("policy_forward", self.policy_forward.map(Policy::as_str))
            .put_opt(
                "log_level_forward",
                self.log_level_forward.map(LogLevel::as_str),
            );
        f
    }
}

/// The parts of a firewall's options Nephos reads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct FirewallOptions {
    /// Whether this firewall is on.
    #[serde(default, deserialize_with = "flex_bool")]
    pub enable: bool,
    /// Default for inbound traffic.
    #[serde(default)]
    pub policy_in: Option<String>,
    /// Default for outbound traffic.
    #[serde(default)]
    pub policy_out: Option<String>,
    /// Default for forwarded traffic (VNet firewall).
    #[serde(default)]
    pub policy_forward: Option<String>,
}

impl PveClient {
    /// Send only the options that differ from what Proxmox has, with the
    /// digest of that read, so a retry sends nothing. `true` when it wrote.
    pub(crate) async fn set_options_at(&self, base: &[&str], desired: &Form) -> Result<bool> {
        if desired.is_empty() {
            return Ok(false);
        }
        let current: BTreeMap<String, Value> = self.get(base, &[]).await?;
        let mut form: Vec<(&str, String)> = desired
            .as_slice()
            .iter()
            .filter(|(k, v)| current.get(*k).and_then(scalar).as_deref() != Some(v.as_str()))
            .cloned()
            .collect();
        if form.is_empty() {
            return Ok(false);
        }
        if let Some(d) = current.get("digest").and_then(scalar) {
            form.push(("digest", d));
        }
        self.send(Method::PUT, base, &[], &form).await?;
        Ok(true)
    }

    // ---- cluster -----------------------------------------------------------

    /// `GET /cluster/firewall/options`.
    pub async fn cluster_firewall_options(&self) -> Result<FirewallOptions> {
        self.get(&["cluster", "firewall", "options"], &[]).await
    }

    /// Switch the *cluster-wide* firewall on. This also controls every node's
    /// host firewall, so only the installer or the engine's setup step should
    /// call it. There is deliberately no way to switch it off, and policies and
    /// other cluster options are not settable (decided on #24: widen only when a
    /// feature needs it). `true` when it changed.
    pub async fn enable_cluster_firewall(&self) -> Result<bool> {
        let mut f = Form::new();
        f.put("enable", flag(true));
        self.set_options_at(&["cluster", "firewall", "options"], &f)
            .await
    }

    // ---- VM (through the guard) --------------------------------------------

    /// Firewall options of a Nephos VM.
    pub async fn vm_firewall_options(&self, vmid: u32) -> Result<FirewallOptions> {
        let vm = self.require_vm(vmid).await?;
        self.get(
            &[
                "nodes",
                &vm.node,
                "qemu",
                &vmid.to_string(),
                "firewall",
                "options",
            ],
            &[],
        )
        .await
    }

    /// Change the firewall options of a Nephos VM. `true` when it changed.
    pub async fn set_vm_firewall_options(
        &self,
        vmid: u32,
        options: &VmFirewallOptions,
    ) -> Result<bool> {
        let vm = self.require_vm(vmid).await?;
        self.set_options_at(
            &[
                "nodes",
                &vm.node,
                "qemu",
                &vmid.to_string(),
                "firewall",
                "options",
            ],
            &options.form(),
        )
        .await
    }

    // ---- VNet ----------------------------------------------------------------

    /// Firewall options of a Nephos VNet.
    pub async fn vnet_firewall_options(&self, vnet: &str) -> Result<FirewallOptions> {
        self.require_vnet(vnet).await?;
        self.get(
            &["cluster", "sdn", "vnets", vnet, "firewall", "options"],
            &[],
        )
        .await
    }

    /// Change the firewall options of a Nephos VNet. `true` when it changed.
    pub async fn set_vnet_firewall_options(
        &self,
        vnet: &str,
        options: &VnetFirewallOptions,
    ) -> Result<bool> {
        self.require_vnet(vnet).await?;
        self.set_options_at(
            &["cluster", "sdn", "vnets", vnet, "firewall", "options"],
            &options.form(),
        )
        .await
    }
}
