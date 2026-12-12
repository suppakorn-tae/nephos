//! Cluster and VM firewall: options, rules, security groups and IP sets
//! (FW-01..03, NET-05).
//!
//! Nephos only touches security groups and IP sets with its own name prefix
//! (see [`GROUP_PREFIX`](crate::GROUP_PREFIX)) and rules carrying its marker
//! (`nephos:<id>` in the comment). It never edits the cluster's own rule list
//! and never reads or changes foreign rules. VM-level calls go through the VM
//! guard: VMID range, pool and tag, checked against a fresh read, before any
//! request. Values are validated and keys are fixed, so a caller cannot slip
//! in a control parameter. Every call is safe to repeat.
//!
//! Rule changes are applied by Proxmox's firewall daemon, which reloads within
//! seconds (FW-03); there is nothing to apply from here.

mod groups;
mod options;
mod rule;

pub use groups::{IpSet, IpSetEntry, IpSetEntrySpec, SecurityGroup};
pub use options::{FirewallOptions, LogLevel, Policy, VmFirewallOptions, VnetFirewallOptions};
pub use rule::{Rule, RuleAction, RuleKind, RuleSpec};

use self::groups::check_rule_id;
use self::rule::RuleScope;
use crate::client::PveClient;
use crate::error::{Error, Result};

impl PveClient {
    // ---- VM firewall rules (through the guard) -------------------------------

    /// Rules of a Nephos VM's firewall.
    pub async fn vm_firewall_rules(&self, vmid: u32) -> Result<Vec<Rule>> {
        let vm = self.require_vm(vmid).await?;
        let vmid = vmid.to_string();
        self.rules_at(&base(&vm.node, &vmid)).await
    }

    /// Create or update one rule in a Nephos VM's firewall. `true` when
    /// something was sent.
    pub async fn ensure_vm_firewall_rule(&self, vmid: u32, rule: &RuleSpec) -> Result<bool> {
        rule.validate(RuleScope::Vm)?;
        let vm = self.require_vm(vmid).await?;
        let vmid = vmid.to_string();
        self.ensure_rule_at(&base(&vm.node, &vmid), rule).await
    }

    /// Place a marked VM rule at an earlier position, retaining its contents.
    pub async fn move_vm_firewall_rule_up(&self, vmid: u32, id: &str, pos: u32) -> Result<()> {
        check_rule_id(id)?;
        let vm = self.require_vm(vmid).await?;
        let vmid = vmid.to_string();
        let path = base(&vm.node, &vmid);
        let rules = self.rules_at(&path).await?;
        let rule = rules
            .iter()
            .find(|r| r.id.as_deref() == Some(id))
            .ok_or_else(|| Error::Decode("the VM firewall rule disappeared".into()))?;
        if rule.pos == pos {
            return Ok(());
        }
        if rule.pos < pos {
            return Err(Error::Decode("cannot move the VM firewall rule up".into()));
        }
        let digest = rule
            .digest
            .as_ref()
            .ok_or_else(|| Error::Decode("the VM firewall rule has no digest".into()))?;
        let current = rule.pos.to_string();
        let mut path = path.to_vec();
        path.push(&current);
        self.send(
            reqwest::Method::PUT,
            &path,
            &[],
            &[("moveto", pos.to_string()), ("digest", digest.clone())],
        )
        .await?;
        Ok(())
    }

    /// Delete a rule of a Nephos VM's firewall by its Nephos ID. `false` when it
    /// is already gone, or the VM is not in the Nephos pool any more.
    pub async fn delete_vm_firewall_rule(&self, vmid: u32, id: &str) -> Result<bool> {
        check_rule_id(id)?;
        let Some(vm) = self.find_vm(vmid).await? else {
            return Ok(false);
        };
        let vmid = vmid.to_string();
        self.delete_rule_at(&base(&vm.node, &vmid), id).await
    }

    // ---- VNet firewall rules (the VPC firewall) -------------------------------

    /// Rules of a Nephos VNet's firewall.
    pub async fn vnet_firewall_rules(&self, vnet: &str) -> Result<Vec<Rule>> {
        self.require_vnet(vnet).await?;
        self.rules_at(&["cluster", "sdn", "vnets", vnet, "firewall", "rules"])
            .await
    }

    /// Create or update one `forward` rule in a Nephos VNet's firewall.
    pub async fn ensure_vnet_firewall_rule(&self, vnet: &str, rule: &RuleSpec) -> Result<bool> {
        rule.validate(RuleScope::Vnet)?;
        self.require_vnet(vnet).await?;
        self.ensure_rule_at(
            &["cluster", "sdn", "vnets", vnet, "firewall", "rules"],
            rule,
        )
        .await
    }

    /// Delete a rule of a Nephos VNet's firewall by its Nephos ID. `false` when
    /// it, or the VNet, is already gone.
    pub async fn delete_vnet_firewall_rule(&self, vnet: &str, id: &str) -> Result<bool> {
        crate::sdn::names::owned_vnet(vnet)?;
        check_rule_id(id)?;
        if self.list_vnets().await?.iter().all(|v| v.id != vnet) {
            return Ok(false);
        }
        self.require_vnet(vnet).await?;
        self.delete_rule_at(&["cluster", "sdn", "vnets", vnet, "firewall", "rules"], id)
            .await
    }
}

fn base<'a>(node: &'a str, vmid: &'a str) -> [&'a str; 6] {
    ["nodes", node, "qemu", vmid, "firewall", "rules"]
}
