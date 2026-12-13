//! Reconciles the subnet SNAT routing table and the gateway ARP exemptions (#486, #490).

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr};

use nephos_proto::{DesiredHostConfig, KeepalivedInstance, NatRule};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::dataplane::DataPlaneError;
use crate::egress::pairs::{PairError, safe_name};
use crate::host::{Host, run_ok};

use super::pair_policy::{Entry, Inventory, Kind, policy_result};

const TABLE: &str = "98";
const PROTOCOL: &str = "243";

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Subnet {
    vip: Ipv4Addr,
    interface: String,
    network: Ipv4Addr,
    vrf: String,
    gateway: Ipv4Addr,
    egress_device: String,
    egress_network: Ipv4Addr,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct EgressPolicy(Vec<Subnet>);

pub(super) fn derive(config: &DesiredHostConfig, instances: &[KeepalivedInstance]) -> EgressPolicy {
    let mut subnets = BTreeSet::new();
    for rule in &config.nat_rules {
        let NatRule::EgressSnat(snat) = rule else {
            continue;
        };
        let IpAddr::V4(vip) = snat.source_address else {
            continue;
        };
        let owners = instances.iter().filter(|instance| {
            instance.interface == snat.egress_interface && instance.virtual_addresses.contains(&vip)
        });
        if !safe_name(&snat.vrf_device) || owners.count() != 1 {
            continue;
        }
        let Some(route) = config
            .vrf_routes
            .iter()
            .find(|route| route.vpc_id == snat.vpc_id)
        else {
            continue;
        };
        let (IpAddr::V4(gateway), IpAddr::V4(source)) = (route.default_via, route.source_address)
        else {
            continue;
        };
        if !safe_name(&route.egress_interface) {
            continue;
        }
        let [a, b, c, _] = source.octets();
        subnets.insert(Subnet {
            vip,
            interface: snat.egress_interface.clone(),
            network: snat.subnet,
            vrf: snat.vrf_device.clone(),
            gateway,
            egress_device: route.egress_interface.clone(),
            egress_network: Ipv4Addr::new(a, b, c, 0),
        });
    }
    EgressPolicy(subnets.into_iter().collect())
}

#[derive(Default)]
struct Plan {
    routes: Vec<Entry>,
    exemptions: Vec<Entry>,
    lookups: Vec<Entry>,
}

impl Plan {
    fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.routes
            .iter()
            .chain(&self.exemptions)
            .chain(&self.lookups)
    }
}

impl EgressPolicy {
    fn live_lookup(&self, live: &Inventory, network: Ipv4Addr) -> bool {
        self.0
            .iter()
            .any(|subnet| subnet.network == network && live.holds(&subnet.interface, subnet.vip))
    }

    pub(super) fn withdraw_lost(
        &self,
        host: &impl Host,
        live: &mut Inventory,
        instance: Option<&KeepalivedInstance>,
    ) -> Vec<DataPlaneError> {
        let mut entries = Vec::new();
        for subnet in &self.0 {
            if instance.is_none_or(|owner| {
                owner.interface == subnet.interface && owner.virtual_addresses.contains(&subnet.vip)
            }) && !self.live_lookup(live, subnet.network)
            {
                let lookup = lookup(subnet.network);
                push_unique(&mut entries, lookup.legacy());
                push_unique(&mut entries, lookup);
            }
        }
        entries
            .iter()
            .filter_map(|entry| live.remove(host, entry).err().map(Into::into))
            .collect()
    }

    fn legacy(&self, plan: &Plan) -> Vec<(bool, Entry)> {
        let mut entries = Vec::new();
        for subnet in &self.0 {
            push_unique(&mut entries, lookup(subnet.network).legacy());
        }
        let mut legacy: Vec<_> = entries.into_iter().map(|entry| (true, entry)).collect();
        legacy.extend(plan.exemptions.iter().map(|entry| (false, entry.legacy())));
        let mut routes = Vec::new();
        for subnet in &self.0 {
            for route in [
                connected(subnet.network, &subnet.vrf),
                connected(subnet.egress_network, &subnet.egress_device),
                default_route(subnet.gateway, &subnet.egress_device),
            ] {
                push_unique(&mut routes, route.legacy());
            }
        }
        legacy.extend(routes.into_iter().map(|entry| (false, entry)));
        legacy
    }

    fn plan(&self, host: &impl Host, live: &Inventory) -> (Plan, Vec<DataPlaneError>) {
        let mut plan = Plan::default();
        let mut errors = Vec::new();
        let mut links = Vec::new();
        let mut defaults = Vec::new();
        for subnet in &self.0 {
            if let Some(address) = live.gateway(subnet.network) {
                match vrf_table(host, &subnet.vrf) {
                    Ok(table) => push_unique(&mut plan.exemptions, exemption(address, table)),
                    Err(error) => {
                        errors.push(error.into());
                        continue;
                    }
                }
            } else {
                tracing::debug!(subnet = %subnet.network, "gateway ARP exemption skipped: no local address");
            }
            if live.holds(&subnet.interface, subnet.vip) {
                push_unique(&mut plan.routes, connected(subnet.network, &subnet.vrf));
                push_unique(
                    &mut links,
                    connected(subnet.egress_network, &subnet.egress_device),
                );
                push_unique(
                    &mut defaults,
                    default_route(subnet.gateway, &subnet.egress_device),
                );
                push_unique(&mut plan.lookups, lookup(subnet.network));
            }
        }
        plan.routes.extend(links);
        plan.routes.extend(defaults);
        (plan, errors)
    }

    pub(super) fn current(&self, host: &impl Host, live: &Inventory) -> bool {
        let (plan, errors) = self.plan(host, live);
        errors.is_empty()
            && plan.entries().all(|entry| live.has(entry))
            && self
                .legacy(&plan)
                .iter()
                .all(|(_, entry)| !live.contains(entry))
            && managed(live)
                .iter()
                .all(|entry| plan.entries().any(|wanted| wanted == entry))
    }

    pub(super) fn reconcile(
        &self,
        host: &impl Host,
        live: &mut Inventory,
    ) -> Result<(), DataPlaneError> {
        let (plan, mut errors) = self.plan(host, live);
        // Remove lookups before changing the routes or exemptions they depend on.
        let ready = plan
            .routes
            .iter()
            .chain(&plan.exemptions)
            .all(|entry| live.has(entry));
        let mut lookup_failed = false;
        let mut entries = self.legacy(&plan);
        entries.extend(managed(live).into_iter().map(|entry| {
            let lookup = live
                .rules
                .iter()
                .any(|row| row["priority"] == 900 && entry.matches(row));
            (lookup, entry)
        }));
        entries.sort_by_key(|(lookup, _)| !lookup);
        for (lookup, entry) in entries {
            let keep = plan.entries().any(|wanted| *wanted == entry);
            if lookup_failed && !lookup {
                // A surviving lookup can still use the shared routes and exemptions.
                continue;
            }
            if (!keep || (lookup && !ready))
                && let Err(error) = live.remove(host, &entry)
            {
                lookup_failed |= lookup;
                errors.push(error.into());
            }
        }
        if lookup_failed {
            return policy_result(errors);
        }
        for entry in plan.routes.iter().chain(&plan.exemptions) {
            if let Err(error) = live.add(host, entry) {
                errors.push(error.into());
            }
        }
        if errors.is_empty() {
            for entry in &plan.lookups {
                if let Err(error) = live.add(host, entry) {
                    errors.push(error.into());
                }
            }
        }
        policy_result(errors)
    }
}

fn push_unique(entries: &mut Vec<Entry>, entry: Entry) {
    if !entries.contains(&entry) {
        entries.push(entry);
    }
}

fn vrf_table(host: &impl Host, device: &str) -> Result<u32, PairError> {
    let output = run_ok(host, "ip", &["vrf", "show", device], None)?;
    let mut fields = output.stdout.split_whitespace();
    if let (Some(name), Some(id), None) = (fields.next(), fields.next(), fields.next())
        && name == device
        && let Ok(table) = id.parse::<u32>()
        && !matches!(table, 0 | 253..=255)
    {
        return Ok(table);
    }
    Err(PairError::Policy(format!("no routing table for {device}")))
}

fn lookup(network: Ipv4Addr) -> Entry {
    Entry::tagged(
        Kind::Rule,
        format!("pref 900 from {network}/24 lookup {TABLE}"),
        json!({"priority":900,"src":network,"srclen":24,"table":TABLE}),
        PROTOCOL,
    )
}

fn exemption(address: Ipv4Addr, table: u32) -> Entry {
    Entry::tagged(
        Kind::Rule,
        format!("pref 850 to {address}/32 lookup {table}"),
        json!({"priority":850,"src":"all","dst":address,"table":table.to_string()}),
        PROTOCOL,
    )
}

fn connected(network: Ipv4Addr, device: &str) -> Entry {
    let dst = format!("{network}/24");
    Entry::tagged(
        Kind::Route,
        format!("{dst} dev {device} scope link table {TABLE}"),
        json!({"type":"1","dst":dst,"table":TABLE,"scope":"253","dev":device}),
        PROTOCOL,
    )
}

fn default_route(gateway: Ipv4Addr, device: &str) -> Entry {
    Entry::tagged(
        Kind::Route,
        format!("default via {gateway} dev {device} table {TABLE}"),
        json!({"type":"1","dst":"default","table":TABLE,"scope":"0","dev":device,"gateway":gateway}),
        PROTOCOL,
    )
}

fn managed(live: &Inventory) -> Vec<Entry> {
    let mut rules: Vec<_> = live.rules.iter().filter_map(managed_rule).collect();
    // Policy lookups must go before their dependencies.
    rules.sort_by_key(|(priority, _)| std::cmp::Reverse(*priority));
    rules
        .into_iter()
        .map(|(_, entry)| entry)
        .chain(live.routes.iter().filter_map(managed_route))
        .collect()
}

fn managed_rule(row: &Value) -> Option<(u64, Entry)> {
    let priority = row["priority"].as_u64()?;
    let entry = match priority {
        900 => lookup(row["src"].as_str()?.parse().ok()?),
        850 => exemption(
            row["dst"].as_str()?.parse().ok()?,
            row["table"].as_str()?.parse().ok()?,
        ),
        _ => return None,
    };
    entry.matches(row).then_some((priority, entry))
}

fn managed_route(row: &Value) -> Option<Entry> {
    let device = row["dev"].as_str().filter(|dev| safe_name(dev))?;
    let entry = match row["dst"].as_str()? {
        "default" => default_route(row["gateway"].as_str()?.parse().ok()?, device),
        prefix => connected(prefix.strip_suffix("/24")?.parse().ok()?, device),
    };
    entry.matches(row).then_some(entry)
}
