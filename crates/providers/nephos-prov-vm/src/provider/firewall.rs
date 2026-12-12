//! Reconciles the ordered Proxmox security group references for a VM.

use std::collections::{HashMap, HashSet};

use nephos_core::resource::Resource;
use pve_client::{GuardViolation, Rule, RuleAction, RuleKind, RuleSpec, VmFirewallOptions};
use uuid::Uuid;

use crate::VmCtx;
use crate::configure::ConfigureInput;
use crate::error::{Error, Result};
use crate::row::VmRow;
use crate::spec::{VmSpec, VmStatus};

const ATTACHMENT_PREFIX: &str = "vm-sg-";
const PENDING_CREATE: &str = "FirewallRuleCreatePending";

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

pub(super) async fn reconcile(
    ctx: &VmCtx,
    row: &VmRow,
    resource: &mut Resource<VmSpec, VmStatus>,
) -> Result<()> {
    // The checkpoint is written directly before submitting a POST. Do not let
    // the engine upsert a stale copy from the resource envelope after we clear it.
    resource
        .conditions
        .retain(|c| c.kind.as_str() != PENDING_CREATE);
    let pending: Option<String> = sqlx::query_scalar(
        "select reason from resource_conditions where resource_id = $1 and type = $2",
    )
    .bind(row.id)
    .bind(PENDING_CREATE)
    .fetch_optional(&ctx.pool)
    .await?;
    if let Some(id) = pending {
        confirm_create(ctx, row, &id).await?;
    }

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
    apply(ctx, row, groups).await
}

async fn apply(ctx: &VmCtx, row: &VmRow, groups: Vec<(Uuid, String)>) -> Result<()> {
    let pve = &ctx.pve;
    let vmid = row.status.vmid;
    if !groups.is_empty() {
        let available: HashMap<_, _> = pve
            .list_security_groups()
            .await?
            .into_iter()
            .map(|group| (group.group, group.comment))
            .collect();
        for (id, name) in &groups {
            let Some(comment) = available.get(name) else {
                return Err(Error::SecurityGroupNotProvisioned);
            };
            if comment.as_deref() != Some(&format!("nephos-uid-{id}")) {
                return Err(Error::Pve(
                    GuardViolation::NotOwned {
                        kind: "security group",
                        id: name.clone(),
                        why: "missing the matching Nephos resource marker".into(),
                    }
                    .into(),
                ));
            }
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
    // Proxmox prepends each create.
    for rule in desired.iter().rev() {
        ensure_attachment(ctx, row, rule).await?;
    }

    let wanted: HashMap<_, _> = desired
        .iter()
        .map(|rule| (rule.id.as_str(), rule))
        .collect();
    let current = pve.vm_firewall_rules(vmid).await?;
    let mut seen = HashSet::new();
    let mut remove = HashSet::new();
    for id in current.iter().filter_map(attachment_id) {
        if !wanted.contains_key(id) || !seen.insert(id) {
            remove.insert(id);
        }
    }
    if desired.is_empty() && remove.is_empty() {
        return Ok(());
    }
    for id in remove {
        pve.delete_vm_firewall_rule(vmid, id).await?;
        if let Some(rule) = wanted.get(id) {
            ensure_attachment(ctx, row, rule).await?;
        }
    }

    // Move retained rules in place to preserve them when only order changes.
    for (pos, rule) in (0..).zip(&desired) {
        pve.move_vm_firewall_rule_up(vmid, &rule.id, pos).await?;
    }
    let rules = pve.vm_firewall_rules(vmid).await?;
    if !rules
        .iter()
        .filter_map(attachment_id)
        .eq(desired.iter().map(|r| r.id.as_str()))
    {
        return Err(Error::SecurityGroupRulesChanged);
    }
    Ok(())
}

async fn ensure_attachment(ctx: &VmCtx, row: &VmRow, rule: &RuleSpec) -> Result<()> {
    let Some(create) = ctx
        .pve
        .prepare_vm_firewall_rule(row.status.vmid, rule)
        .await?
    else {
        return Ok(());
    };
    // Persist before sending so a different worker can recover after a crash
    // or lost response. Only one create may be outstanding for this VM.
    let inserted = sqlx::query(
        "insert into resource_conditions (resource_id, type, status, reason, observed_generation)
         select id, $2, 'unknown', $3, generation from resources where id = $1 and deleting_at is null
         on conflict (resource_id, type) do nothing",
    )
    .bind(row.id)
    .bind(PENDING_CREATE)
    .bind(&rule.id)
    .execute(&ctx.pool)
    .await?;
    if inserted.rows_affected() == 0 {
        return Err(Error::SecurityGroupCreatePending);
    }

    let result = create.await;
    if let Err(error) = &result
        && create_may_have_committed(error)
    {
        tracing::debug!(%error, rule = %rule.id, "checking ambiguous firewall rule create");
        return confirm_create(ctx, row, &rule.id).await;
    }
    clear_create(ctx, row, &rule.id).await?;
    result.map_err(Error::from)
}

fn create_may_have_committed(error: &pve_client::Error) -> bool {
    match error {
        pve_client::Error::Transport(error) => !error.is_connect() && !error.is_builder(),
        pve_client::Error::Api { status, .. } => *status == 408 || *status >= 500,
        pve_client::Error::Decode(_) => true,
        _ => false,
    }
}

async fn confirm_create(ctx: &VmCtx, row: &VmRow, id: &str) -> Result<()> {
    let rules = ctx
        .pve
        .vm_firewall_rules(row.status.vmid)
        .await
        .map_err(|error| {
            tracing::debug!(%error, rule = id, "could not verify pending firewall rule create");
            Error::SecurityGroupCreatePending
        })?;
    // An absent rule proves only that the create has not been observed yet.
    // Proxmox has no task ID or idempotency key for this synchronous POST.
    if !rules.iter().any(|rule| attachment_id(rule) == Some(id)) {
        return Err(Error::SecurityGroupCreatePending);
    }
    clear_create(ctx, row, id).await
}

async fn clear_create(ctx: &VmCtx, row: &VmRow, id: &str) -> Result<()> {
    sqlx::query(
        "delete from resource_conditions where resource_id = $1 and type = $2 and reason = $3",
    )
    .bind(row.id)
    .bind(PENDING_CREATE)
    .bind(id)
    .execute(&ctx.pool)
    .await?;
    Ok(())
}

fn attachment_id(rule: &Rule) -> Option<&str> {
    rule.id.as_deref().filter(|id| {
        id.strip_prefix(ATTACHMENT_PREFIX)
            .is_some_and(|uuid| uuid.parse::<Uuid>().is_ok())
    })
}
