//! Reconciles the ordered Proxmox security group references for a VM.

use std::collections::HashSet;

use nephos_core::resource::Resource;
use pve_client::{OwnershipEvidence, Rule, RuleAction, RuleKind, RuleSpec, VmFirewallOptions};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::VmCtx;
use crate::configure::ConfigureInput;
use crate::error::{Error, Result};
use crate::row::VmRow;
use crate::spec::{VmSpec, VmStatus};

const ATTACHMENT_PREFIX: &str = "vm-sg-";
const BASELINE_ID: &str = "vm-sg-same-vpc";
const PENDING_CREATE: &str = "FirewallRuleCreatePending";
const PENDING_DELETE: &str = "FirewallRuleDeletePending";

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
    // PVE 9's netN schema has no `vnet` key: each VNet's bridge is named
    // after the vnet id, so the NIC attaches to `bridge=<vnet_id>`. PVE
    // normalises every netN update through `parse_net` + `print_net`
    // (qemu-server src/PVE/API2/Qemu.pm), which prints the model as the
    // positional default key combined with `macaddr` via its keyAlias:
    // `virtio=<mac>,bridge=<vnet_id>` (the same shape as the branch above).
    // Any other spelling never equals the normalised readback, so
    // `configure_diff` would re-send net0 on every pass (#1037).
    format!(
        "virtio={},bridge={}",
        input.status.mac_address, input.vnet_id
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
        .retain(|c| c.kind.as_str() != PENDING_CREATE && c.kind.as_str() != PENDING_DELETE);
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
    let pending = sqlx::query_as::<_, (String, OffsetDateTime, bool)>(
        "select reason, last_transition_at, last_transition_at <= now() - interval '2 minutes'
         from resource_conditions where resource_id = $1 and type = $2",
    )
    .bind(row.id)
    .bind(PENDING_CREATE)
    .fetch_optional(&ctx.pool)
    .await?;
    let mut current = pve.vm_firewall_rules(vmid).await?;
    if let Some((id, started, expired)) = pending {
        current = settle_create(ctx, row, &id, started, current, expired).await?;
    }

    let mut desired = Vec::new();
    for (id, group) in groups {
        // The stored row is live (the query above filters deleting groups) and
        // derives the group name: it is the allocation evidence that lets the
        // client claim an empty legacy group at the allocated name.
        let evidence = OwnershipEvidence::new(id, &group);
        if !pve.owns_security_group(&group, id, evidence).await? {
            return Err(Error::SecurityGroupNotProvisioned);
        }
        // Require the stored rules before backfilling the marker or attaching.
        let stored: i64 = sqlx::query_scalar(
            "select count(*) from security_group_rules where security_group_id = $1",
        )
        .bind(id)
        .fetch_one(&ctx.pool)
        .await?;
        if (pve.group_rules(&group).await?.len()) < stored as usize {
            return Err(Error::SecurityGroupNotProvisioned);
        }
        if !pve
            .verify_security_group_owner(&group, id, evidence)
            .await?
        {
            return Err(Error::SecurityGroupNotProvisioned);
        }
        desired.push((
            RuleSpec::new(
                format!("{ATTACHMENT_PREFIX}{id}"),
                RuleKind::Group,
                RuleAction::Group(group),
            ),
            Some(id),
        ));
    }

    let enable = !desired.is_empty();
    if enable || current.iter().any(|rule| managed_id(rule).is_some()) {
        let subnets: Vec<String> = sqlx::query_scalar(
            "select sibling.cidr::text from subnets own
             join subnets sibling on sibling.vpc_id = own.vpc_id
             where own.id = $1 order by sibling.cidr",
        )
        .bind(row.spec.subnet_id)
        .fetch_all(&ctx.pool)
        .await?;
        if subnets.is_empty() {
            return Err(Error::SubnetGone {
                subnet: row.spec.subnet_id,
            });
        }
        let mut baseline = RuleSpec::new(BASELINE_ID, RuleKind::In, RuleAction::Accept);
        baseline.source = Some(subnets.join(","));
        desired.push((baseline, None));
    }

    let wanted: HashSet<_> = desired.iter().map(|(rule, _)| rule.id.as_str()).collect();
    let mut seen = HashSet::new();
    let mut remove = HashSet::new();
    for id in current.iter().filter_map(managed_id) {
        if !wanted.contains(id) || !seen.insert(id) {
            remove.insert(id);
        }
    }
    // Drop checkpoints for references no longer being removed: a re-attach or
    // an external delete makes them stale, and a stale row would block the
    // security group delete forever.
    let removing: Vec<String> = remove.iter().copied().map(str::to_string).collect();
    sqlx::query(
        "delete from resource_conditions
         where resource_id = $1 and type = $2 and reason <> all($3)",
    )
    .bind(row.id)
    .bind(PENDING_DELETE)
    .bind(&removing)
    .execute(&ctx.pool)
    .await?;
    for id in &remove {
        // Track the reference removal so a concurrent security group delete
        // sees the live reference: the association row is already gone after
        // a detach. Only attachment references name a group.
        let tracked = id
            .strip_prefix(ATTACHMENT_PREFIX)
            .is_some_and(|uuid| uuid.parse::<Uuid>().is_ok());
        if tracked {
            sqlx::query(
                "insert into resource_conditions (resource_id, type, status, reason, observed_generation)
                 select $1, $2, 'unknown', $3, generation from resources
                 where id = $1 and deleting_at is null
                 on conflict (resource_id, type) do nothing",
            )
            .bind(row.id)
            .bind(PENDING_DELETE)
            .bind(id)
            .execute(&ctx.pool)
            .await?;
        }
        pve.delete_vm_firewall_rule(vmid, id).await?;
        if tracked {
            sqlx::query(
                "delete from resource_conditions
                 where resource_id = $1 and type = $2 and reason = $3",
            )
            .bind(row.id)
            .bind(PENDING_DELETE)
            .bind(id)
            .execute(&ctx.pool)
            .await?;
        }
    }
    for (rule, group) in &desired {
        if !seen.contains(rule.id.as_str()) || remove.contains(rule.id.as_str()) {
            create_disabled(ctx, row, rule, *group).await?;
        }
    }
    if desired.is_empty() {
        return Ok(());
    }

    let rules = pve.vm_firewall_rules(vmid).await?;
    let expected = || desired.iter().map(|(rule, _)| rule.id.as_str());
    let Some(start) = rules.len().checked_sub(desired.len()) else {
        return Err(Error::SecurityGroupRulesChanged);
    };
    if !ordered_suffix(&rules, start, expected()) {
        for (pos, (rule, _)) in (start..rules.len()).zip(&desired).rev() {
            pve.move_vm_firewall_rule(vmid, &rule.id, pos as u32)
                .await?;
        }
        let rules = pve.vm_firewall_rules(vmid).await?;
        if !ordered_suffix(&rules, start, expected()) {
            return Err(Error::SecurityGroupRulesChanged);
        }
    }
    for (pos, (rule, _)) in (start..).zip(&desired) {
        // A late, disabled create may have shifted the verified positions.
        if !pve
            .update_vm_firewall_rule_at(vmid, rule, pos as u32)
            .await?
        {
            return Err(Error::SecurityGroupRulesChanged);
        }
    }
    if enable {
        pve.set_vm_firewall_options(
            vmid,
            &VmFirewallOptions {
                enable: Some(true),
                ..Default::default()
            },
        )
        .await?;
    }
    Ok(())
}

fn ordered_suffix<'a>(
    rules: &'a [Rule],
    start: usize,
    expected: impl Iterator<Item = &'a str>,
) -> bool {
    !rules
        .iter()
        .take(start)
        .any(|rule| managed_id(rule).is_some())
        && rules
            .iter()
            .skip(start)
            .map(managed_id)
            .eq(expected.map(Some))
}

async fn create_disabled(
    ctx: &VmCtx,
    row: &VmRow,
    rule: &RuleSpec,
    group: Option<Uuid>,
) -> Result<()> {
    // A prepended rule must have no effect until it is behind operator rules.
    let mut disabled = rule.clone();
    disabled.enable = false;
    let Some(create) = ctx
        .pve
        .prepare_vm_firewall_rule(row.status.vmid, &disabled)
        .await?
    else {
        return Ok(());
    };
    // Lock the live group through checkpoint commit, so group deletion sees
    // either this pending create or a group that is no longer attachable.
    let checkpoint = sqlx::query_scalar::<_, OffsetDateTime>(
        "with target as (
             select g.id from resources g join vm_security_groups m on m.security_group_id = g.id
             where g.id = $4 and m.vm_id = $1 and g.deleting_at is null for share of g
         )
         insert into resource_conditions (resource_id, type, status, reason, observed_generation)
         select id, $2, 'unknown', $3, generation from resources
         where id = $1 and deleting_at is null and ($4::uuid is null or exists (select 1 from target))
         on conflict (resource_id, type) do nothing returning last_transition_at",
    )
    .bind(row.id)
    .bind(PENDING_CREATE)
    .bind(&rule.id)
    .bind(group)
    .fetch_optional(&ctx.pool)
    .await?;
    let Some(started) = checkpoint else {
        return Err(Error::SecurityGroupCreatePending);
    };

    let result = create.await;
    if let Err(error) = &result
        && create_may_have_committed(error)
    {
        tracing::debug!(%error, rule = %rule.id, "checking ambiguous firewall rule create");
        let rules = ctx
            .pve
            .vm_firewall_rules(row.status.vmid)
            .await
            .map_err(|_| Error::SecurityGroupCreatePending)?;
        return settle_create(ctx, row, &rule.id, started, rules, false)
            .await
            .map(|_| ());
    }
    clear_create(ctx, row, &rule.id, started).await?;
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

async fn settle_create(
    ctx: &VmCtx,
    row: &VmRow,
    id: &str,
    started: OffsetDateTime,
    rules: Vec<Rule>,
    expired: bool,
) -> Result<Vec<Rule>> {
    // Give a request with an ambiguous result time to finish. If it never
    // reached Proxmox, a fresh rules read after the grace period frees the
    // checkpoint and lets the latest desired list drive reconciliation.
    if !expired && !rules.iter().any(|rule| managed_id(rule) == Some(id)) {
        return Err(Error::SecurityGroupCreatePending);
    }
    // The grace period has passed: the earlier request either committed or
    // can no longer. Re-read immediately before the replay so a create that
    // landed late is observed instead of duplicated; the fresh list keeps the
    // single rule when it did, and the next reconciliation collapses any
    // duplicate that arrives after this read.
    let rules = if expired {
        ctx.pve.vm_firewall_rules(row.status.vmid).await?
    } else {
        rules
    };
    clear_create(ctx, row, id, started).await?;
    Ok(rules)
}

async fn clear_create(ctx: &VmCtx, row: &VmRow, id: &str, started: OffsetDateTime) -> Result<()> {
    sqlx::query(
        "delete from resource_conditions where resource_id = $1 and type = $2 and reason = $3
         and last_transition_at = $4",
    )
    .bind(row.id)
    .bind(PENDING_CREATE)
    .bind(id)
    .bind(started)
    .execute(&ctx.pool)
    .await?;
    Ok(())
}

fn managed_id(rule: &Rule) -> Option<&str> {
    rule.id.as_deref().filter(|id| {
        *id == BASELINE_ID
            || id
                .strip_prefix(ATTACHMENT_PREFIX)
                .is_some_and(|uuid| uuid.parse::<Uuid>().is_ok())
    })
}
