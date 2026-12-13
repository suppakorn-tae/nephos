//! Associates pair specifications with one VRRP instance and validates shared topology.

use std::collections::BTreeSet;

use nephos_proto::{DesiredHostConfig, KeepalivedInstance, NatRule, OneToOneNat};
use serde::{Deserialize, Serialize};

use crate::egress::pairs::{PairError, invalid, safe_name};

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
                && !owner.name.is_empty()
                && !owner.name.starts_with(['-', '.'])
                && owner
                    .name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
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
