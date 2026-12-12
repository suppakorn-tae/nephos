//! Reconciles the ordered Proxmox security group references for a VM.

use std::collections::HashSet;

use pve_client::{PveClient, RuleAction, RuleKind, RuleSpec, VmFirewallOptions};
use uuid::Uuid;

use crate::VmCtx;
use crate::configure::ConfigureInput;
use crate::error::{Error, Result};
use crate::row::VmRow;

const ATTACHMENT_PREFIX: &str = "vm-sg-";

pub(crate) fn nic_config(input: &ConfigureInput, restore: bool) -> String {
    // Keep the guest's firewall enforced after detaching the last group.
    let firewall = !input.spec.security_group_ids.is_empty()
        || input
            .config
            .get("net0")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|nic| nic.split(',').any(|field| field == "firewall=1"));
    if firewall || restore {
        let flag = if firewall { ",firewall=1" } else { "" };
        return format!(
            "virtio={},bridge={}{flag}",
            input.status.mac_address.to_ascii_uppercase(),
            input.vnet_id
        );
    }
    format!(
        "vnet={},macaddr={}",
        input.vnet_id, input.status.mac_address
    )
}

pub(crate) async fn reconcile(ctx: &VmCtx, row: &VmRow) -> Result<()> {
    let ids = &row.spec.security_group_ids;
    let groups = if ids.is_empty() {
        Vec::new()
    } else {
        sqlx::query_as::<_, (Uuid, String)>(
            "select g.id, g.pve_group
             from unnest($1::uuid[]) with ordinality as wanted(id, ordinal)
             join security_groups g on g.id = wanted.id
             join resources r on r.id = g.id
             where r.project_id = $2 and r.deleting_at is null
             order by wanted.ordinal",
        )
        .bind(ids)
        .bind(row.spec.project_id.as_uuid())
        .fetch_all(&ctx.pool)
        .await?
    };
    if ids.len() != groups.len() {
        return Err(Error::SecurityGroupUnavailable);
    }
    apply(&ctx.pve, row.status.vmid, groups).await
}

async fn apply(pve: &PveClient, vmid: u32, groups: Vec<(Uuid, String)>) -> Result<()> {
    if !groups.is_empty() {
        let available: HashSet<_> = pve
            .list_security_groups()
            .await?
            .into_iter()
            .map(|group| group.group)
            .collect();
        if groups.iter().any(|(_, name)| !available.contains(name)) {
            return Err(Error::SecurityGroupNotProvisioned);
        }
        pve.set_vm_firewall_options(
            vmid,
            &VmFirewallOptions {
                enable: Some(true),
                ..Default::default()
            },
        )
        .await?;
    }

    let desired: Vec<_> = groups
        .into_iter()
        .map(|(id, group)| {
            RuleSpec::new(
                format!("{ATTACHMENT_PREFIX}{id}"),
                RuleKind::Group,
                RuleAction::Group(group),
            )
        })
        .collect();
    let ids: HashSet<_> = desired.iter().map(|rule| rule.id.as_str()).collect();
    for rule in pve.vm_firewall_rules(vmid).await? {
        if let Some(id) = rule.id
            && id
                .strip_prefix(ATTACHMENT_PREFIX)
                .is_some_and(|id| id.parse::<Uuid>().is_ok())
            && !ids.contains(id.as_str())
        {
            pve.delete_vm_firewall_rule(vmid, &id).await?;
        }
    }
    // Proxmox prepends creates. Moving from the top down after all creates
    // handles both new attachments and reorders without removing retained rules.
    for rule in desired.iter().rev() {
        pve.ensure_vm_firewall_rule(vmid, rule).await?;
    }
    for (pos, rule) in (0..).zip(&desired) {
        pve.move_vm_firewall_rule_up(vmid, &rule.id, pos).await?;
    }
    Ok(())
}
