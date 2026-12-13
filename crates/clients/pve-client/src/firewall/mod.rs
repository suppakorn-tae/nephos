//! Cluster and VM firewall: options, rules, security groups and IP sets
//! (FW-01..03, NET-05).
//!
//! Nephos only touches security groups and IP sets with its own name prefix
//! (see [`GROUP_PREFIX`](crate::GROUP_PREFIX)) and rules carrying its marker
//! (`nephos:<id>` in the comment). It never edits the cluster's own rule list
//! and never reads or changes foreign rules. VM-level calls go through the VM
//! guard: VMID range, pool and tag, checked against a fresh read, before any
//! request. Values are validated and keys are fixed, so a caller cannot slip
//! in a control parameter. Rule creation prepends an entry, so callers
//! recovering an ambiguous POST must confirm its outcome before retrying.
//!
//! Rule changes are applied by Proxmox's firewall daemon, which reloads within
//! seconds (FW-03); there is nothing to apply from here.

mod groups;
mod options;
mod ownership;
mod rule;

pub use groups::{IpSet, IpSetEntry, IpSetEntrySpec, SecurityGroup};
pub use options::{FirewallOptions, LogLevel, Policy, VmFirewallOptions, VnetFirewallOptions};
pub use ownership::OwnershipEvidence;
pub use rule::{Rule, RuleAction, RuleKind, RuleSpec};

use self::groups::check_rule_id;
use reqwest::Method;

use self::rule::{RuleScope, diff};
use crate::client::PveClient;
use crate::error::{Error, Result};

enum RuleChange {
    Existing(bool),
    Create(Vec<(&'static str, String)>),
}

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

    /// Ensure an existing marked rule, or return its unsent POST if absent.
    /// Poll the returned future once the caller has checkpointed the create.
    pub async fn prepare_vm_firewall_rule<'a>(
        &'a self,
        vmid: u32,
        rule: &RuleSpec,
    ) -> Result<Option<impl Future<Output = Result<()>> + use<'a>>> {
        rule.validate(RuleScope::Vm)?;
        let vm = self.require_vm(vmid).await?;
        let vmid_path = vmid.to_string();
        match self
            .prepare_rule_at(&base(&vm.node, &vmid_path), rule)
            .await?
        {
            RuleChange::Existing(_) => Ok(None),
            RuleChange::Create(form) => Ok(Some(async move {
                let vm = self.require_vm(vmid).await?;
                self.send(Method::POST, &base(&vm.node, &vmid_path), &[], &form)
                    .await?;
                Ok(())
            })),
        }
    }

    /// Place a marked VM rule at its final zero-based position.
    pub async fn move_vm_firewall_rule(&self, vmid: u32, id: &str, pos: u32) -> Result<()> {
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
        if pos as usize >= rules.len() {
            return Err(Error::Config(
                "VM firewall destination is out of range".into(),
            ));
        }
        // Proxmox inserts before this index in the original list, or appends.
        let moveto = pos + u32::from(rule.pos < pos);
        let digest = rule
            .digest
            .as_ref()
            .ok_or_else(|| Error::Decode("the VM firewall rule has no digest".into()))?;
        let current = rule.pos.to_string();
        let mut path = path.to_vec();
        path.push(&current);
        self.send(
            Method::PUT,
            &path,
            &[],
            &[("moveto", moveto.to_string()), ("digest", digest.clone())],
        )
        .await?;
        Ok(())
    }

    /// Update a marked rule in place if it still occupies the expected position.
    /// Returns false if the list changed before the update could be prepared.
    pub async fn update_vm_firewall_rule_at(
        &self,
        vmid: u32,
        spec: &RuleSpec,
        pos: u32,
    ) -> Result<bool> {
        spec.validate(RuleScope::Vm)?;
        let vm = self.require_vm(vmid).await?;
        let vmid = vmid.to_string();
        let path = base(&vm.node, &vmid);
        let rules = self.rules_at(&path).await?;
        let Some(rule) = rules
            .iter()
            .find(|r| r.pos == pos && r.id.as_deref() == Some(&spec.id))
        else {
            return Ok(false);
        };
        if rule.digest.is_none() {
            return Err(Error::Decode("the VM firewall rule has no digest".into()));
        }
        self.update_rule_at(&path, rule, &spec.render()).await?;
        Ok(true)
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

    /// Create the rule if absent, update it in place if it differs. `true` when
    /// something was sent.
    pub(crate) async fn ensure_rule_at(&self, base: &[&str], spec: &RuleSpec) -> Result<bool> {
        match self.prepare_rule_at(base, spec).await? {
            RuleChange::Existing(changed) => Ok(changed),
            RuleChange::Create(form) => {
                self.send(Method::POST, base, &[], &form).await?;
                Ok(true)
            }
        }
    }

    async fn prepare_rule_at(&self, base: &[&str], spec: &RuleSpec) -> Result<RuleChange> {
        let desired = spec.render();
        let rules = self.rules_at(base).await?;
        let Some(found) = rules.iter().find(|r| r.id.as_deref() == Some(&spec.id)) else {
            let mut form = desired;
            if let Some(p) = spec.pos {
                form.push(("pos", p.to_string()));
            }
            return Ok(RuleChange::Create(form));
        };
        Ok(RuleChange::Existing(
            self.update_rule_at(base, found, &desired).await?,
        ))
    }

    async fn update_rule_at(
        &self,
        base: &[&str],
        found: &Rule,
        desired: &[(&'static str, String)],
    ) -> Result<bool> {
        let Some((mut set, delete)) = diff(&found.fields, desired)? else {
            return Ok(false);
        };
        if !delete.is_empty() {
            set.push(("delete", delete.join(",")));
        }
        if let Some(d) = &found.digest {
            set.push(("digest", d.clone()));
        }
        let pos = found.pos.to_string();
        let mut path = base.to_vec();
        path.push(&pos);
        self.send(Method::PUT, &path, &[], &set).await?;
        Ok(true)
    }
}

fn base<'a>(node: &'a str, vmid: &'a str) -> [&'a str; 6] {
    ["nodes", node, "qemu", vmid, "firewall", "rules"]
}
