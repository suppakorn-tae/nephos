//! Associates pair specifications with one VRRP instance and validates shared topology.

use std::collections::{BTreeMap, BTreeSet};

use nephos_proto::{DesiredHostConfig, KeepalivedInstance, NatRule, OneToOneNat};
use serde::{Deserialize, Serialize};

use crate::dataplane::DataPlaneError;
use crate::egress::pairs::{PairError, PoolRouting, invalid, resolve_each, safe_name};
use crate::host::Host;

use super::{FIRST_TABLE, Inventory, PairPolicy, Pool, kernel, runtime::Journal};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::keepalived) struct Target {
    pub instance: String,
    pub rule: OneToOneNat,
}

/// Associate a VIP with a unique instance before letting notifications act on it.
/// Keep invalid entries out of the journal so an old MASTER hook cannot revive them.
pub(in crate::keepalived) fn targets(
    config: &DesiredHostConfig,
    instances: &[KeepalivedInstance],
) -> (Vec<Target>, Option<PairError>) {
    let rules: Vec<_> = config
        .nat_rules
        .iter()
        .filter_map(|rule| match rule {
            NatRule::OneToOne(pair) => Some(pair),
            NatRule::EgressSnat(_) => None,
        })
        .collect();
    let mut error = None;
    let mut targets = Vec::new();
    for &rule in &rules {
        match target(rule, &rules, instances, config) {
            Ok(target) => targets.push(target),
            Err(failure) => {
                error.get_or_insert(failure);
            }
        }
    }
    targets.sort_by_key(|target| target.rule.ip_id);
    (targets, error)
}

fn target(
    rule: &OneToOneNat,
    rules: &[&OneToOneNat],
    instances: &[KeepalivedInstance],
    config: &DesiredHostConfig,
) -> Result<Target, PairError> {
    if !(1..=65535).contains(&rule.vrf_id) || !safe_name(&rule.public_interface) {
        return Err(invalid(rule, "invalid VNI or pool interface"));
    }
    if config.nat_rules.iter().any(|entry| {
        matches!(entry,
        NatRule::EgressSnat(snat) if snat.egress_interface == rule.public_interface
            && snat.source_address == rule.public_address)
    }) {
        return Err(invalid(rule, "VIP shared with subnet SNAT"));
    }
    let mut owners = instances
        .iter()
        .filter(|instance| instance.virtual_addresses.contains(&rule.public_address));
    let instance = owners
        .next()
        .filter(|owner| {
            owner.interface == rule.public_interface
                && owners.next().is_none()
                && instances
                    .iter()
                    .filter(|other| other.name == owner.name)
                    .count()
                    == 1
                && super::super::notify::valid_instance_name(&owner.name)
        })
        .ok_or_else(|| {
            invalid(
                rule,
                "VIP needs one keepalived instance on its pool interface",
            )
        })?;
    let mut rule = rule.clone();
    let Some(routing) = rule.routing.as_mut() else {
        return Err(invalid(&rule, "missing configured pool routing inputs"));
    };
    routing.vpc_subnets.sort_unstable();
    routing.vpc_subnets.dedup();
    let conflicting = rules
        .iter()
        .filter(|other| other.ip_id != rule.ip_id)
        .any(|other| {
            other.public_address == rule.public_address
                || other.private_address == rule.private_address
                || other.public_address == rule.private_address
                || other.private_address == rule.public_address
                || ((other.vpc_id == rule.vpc_id) != (other.vrf_id == rule.vrf_id))
                || other.routing.as_ref().is_some_and(|other_routing| {
                    let conflicting_subnets = other.vpc_id == rule.vpc_id
                        && other_routing
                            .vpc_subnets
                            .iter()
                            .copied()
                            .collect::<BTreeSet<_>>()
                            != routing.vpc_subnets.iter().copied().collect();
                    let a = routing.pool_subnet;
                    let b = other_routing.pool_subnet;
                    let conflicting_pool = other.public_interface == rule.public_interface
                        && (a.contains(&b.network()) || b.contains(&a.network()))
                        && (a != b || routing.pool_gateway != other_routing.pool_gateway);
                    conflicting_subnets || conflicting_pool
                })
        });
    if conflicting
        || rules
            .iter()
            .filter(|other| other.ip_id == rule.ip_id)
            .count()
            != 1
    {
        return Err(invalid(&rule, "ambiguous pair, pool, or VPC topology"));
    }
    if config.nat_rules.iter().any(|entry| {
        matches!(entry,
        NatRule::EgressSnat(snat) if snat.vpc_id == rule.vpc_id
            && !routing.vpc_subnets.contains(&snat.subnet))
    }) {
        return Err(invalid(&rule, "VPC topology omits a configured subnet"));
    }
    Ok(Target {
        instance: instance.name.clone(),
        rule,
    })
}

pub(super) fn wanted(
    host: &impl Host,
    live: &Inventory,
    journal: &Journal,
    instance: Option<&str>,
) -> Result<(Vec<PairPolicy>, Vec<DataPlaneError>), PairError> {
    let mut rules = Vec::new();
    let mut owners = BTreeMap::new();
    for target in &journal.targets {
        let rule = &target.rule;
        // The return policy is wanted on both exit nodes while the pair
        // exists. The VIP owner alone enables the ingress and hairpin entry
        // paths; PairPolicy::install keeps those fail-closed on the backup.
        if instance.is_none_or(|name| name == target.instance) {
            owners.insert(rule.ip_id, target.instance.clone());
            rules.push(NatRule::OneToOne(rule.clone()));
        }
    }
    let resolved = resolve_each(&rules, host)?;
    let mut blocked = live.blocked_tables(&journal.installed);
    // The topology lookup can race creation of a VRF after the initial dump.
    if !resolved.is_empty() {
        blocked.extend(kernel::vrf_tables(host)?);
    }
    let mut used = blocked.clone();
    let mut pools = BTreeMap::new();
    for policy in &journal.installed {
        used.insert(policy.return_table);
        if !blocked.contains(&policy.return_table) {
            pools.insert(policy.pool.clone(), policy.return_table);
        }
    }
    let mut wanted = Vec::new();
    let mut errors = Vec::new();
    for resolved in resolved {
        let result = resolved.and_then(|pair| {
            let rule = pair.rule;
            let routing = rule
                .routing
                .as_ref()
                .ok_or_else(|| invalid(rule, "missing pool routing"))?;
            let pool = Pool::new(&rule.public_interface, routing);
            let return_table = pools
                .get(&pool)
                .copied()
                .or_else(|| (FIRST_TABLE..=u32::MAX).find(|table| !used.contains(table)))
                .ok_or_else(|| invalid(rule, "no free pair return routing table"))?;
            pair.pool_subnets(&PoolRouting {
                network: routing.pool_subnet.addr(),
                prefix: routing.pool_subnet.prefix_len(),
                gateway: pool.gateway,
                return_table,
                vpc_subnets: &routing.vpc_subnets,
            })?;
            used.insert(return_table);
            pools.insert(pool.clone(), return_table);
            Ok(PairPolicy {
                instance: owners
                    .remove(&rule.ip_id)
                    .ok_or_else(|| invalid(rule, "missing keepalived owner"))?,
                vip: rule.public_address,
                guest: rule.private_address,
                realm: rule.vrf_id,
                vrf_table: pair.table,
                return_table,
                pool,
            })
        });
        match result {
            Ok(policy) => wanted.push(policy),
            Err(failure) => {
                errors.push(failure.into());
            }
        }
    }
    Ok((wanted, errors))
}
