//! Recovers journal identities from the tagged IPv4 rules and routes.

use std::collections::BTreeSet;
use std::net::Ipv4Addr;

use serde_json::Value;

use crate::dataplane::DataPlaneError;
use crate::egress::pairs::safe_name;
use crate::host::Host;

use super::super::{FIRST_TABLE, PairPolicy, Pool, Target};
use super::{Entry, HAIRPIN_MARK, Inventory, Kind, PROTOCOL, RETURN_MARK};

impl Inventory {
    pub(in crate::keepalived::pair_policy) fn recover(
        &mut self,
        host: &impl Host,
        targets: &[Target],
    ) -> (Vec<PairPolicy>, Vec<DataPlaneError>) {
        let rules: Vec<_> = self.rules.iter().filter_map(rule).collect();
        let routes: Vec<_> = self.routes.iter().filter_map(route).collect();
        let installed = known_policies(targets, &rules, &routes);
        let owned: Vec<_> = installed
            .iter()
            .flat_map(|policy| policy.rules().into_iter().chain(policy.routes()))
            .collect();
        // Retire unclaimed entry paths (ingress and hairpin) first, before
        // removing any return paths.
        let (ingress, remaining): (Vec<_>, Vec<_>) = rules
            .iter()
            .chain(&routes)
            .filter(|entry| !owned.contains(entry))
            .partition(|entry| entry.key["priority"] == 800 || entry.key["priority"] == 840);
        let mut errors: Vec<_> = ingress
            .into_iter()
            .filter_map(|entry| self.remove(host, entry).err().map(DataPlaneError::from))
            .collect();
        if errors.is_empty() {
            errors.extend(
                remaining
                    .into_iter()
                    .filter_map(|entry| self.remove(host, entry).err().map(DataPlaneError::from)),
            );
        }
        (installed, errors)
    }

    pub(in crate::keepalived::pair_policy) fn known_policies(
        &self,
        targets: &[Target],
    ) -> Vec<PairPolicy> {
        let rules: Vec<_> = self.rules.iter().filter_map(rule).collect();
        let routes: Vec<_> = self.routes.iter().filter_map(route).collect();
        known_policies(targets, &rules, &routes)
    }

    /// Retire the return-only remains that no recovered policy claims. A pair
    /// that never held the VIP leaves no `pref 800` rule to recover its table
    /// from, so a hook after journal loss reinstalls such a pair from scratch;
    /// keeping the old reply rule would leave two for one guest. A table that
    /// nothing references afterwards loses its managed routes too.
    pub(in crate::keepalived::pair_policy) fn withdraw_unclaimed_return(
        &mut self,
        host: &impl Host,
        installed: &[PairPolicy],
        targets: &[Target],
    ) -> Vec<DataPlaneError> {
        let claimed: Vec<_> = installed
            .iter()
            .map(|policy| policy.rules()[0].clone())
            .collect();
        let stale: Vec<_> = self
            .rules
            .iter()
            .filter_map(rule)
            .filter(|entry| {
                entry.key["priority"] == 860
                    && !claimed.contains(entry)
                    && targets.iter().any(|target| {
                        address(&entry.key, "src") == Some(target.rule.private_address)
                            && entry.key["flow_to"]
                                .as_str()
                                .and_then(|realm| realm.parse().ok())
                                == Some(target.rule.vrf_id)
                    })
            })
            .collect();
        let tables: BTreeSet<u32> = stale.iter().filter_map(|entry| table(&entry.key)).collect();
        let mut errors: Vec<_> = stale
            .iter()
            .filter_map(|entry| self.remove(host, entry).err().map(DataPlaneError::from))
            .collect();
        if errors.is_empty() {
            let orphaned: Vec<_> = self
                .routes
                .iter()
                .filter_map(route)
                .filter(|entry| {
                    table(&entry.key).is_some_and(|number| {
                        tables.contains(&number)
                            && !self.rules.iter().any(|row| table(row) == Some(number))
                    })
                })
                .collect();
            errors.extend(
                orphaned
                    .iter()
                    .filter_map(|entry| self.remove(host, entry).err().map(DataPlaneError::from)),
            );
        }
        errors
    }

    pub(in crate::keepalived::pair_policy) fn withdraw_ingress(
        &mut self,
        host: &impl Host,
        selected: impl Fn(&Entry) -> bool,
    ) -> Vec<DataPlaneError> {
        let ingress: Vec<_> = self
            .rules
            .iter()
            .filter_map(rule)
            .filter(|entry| entry.key["priority"] == 800 && selected(entry))
            .collect();
        ingress
            .iter()
            .filter_map(|entry| self.remove(host, entry).err().map(DataPlaneError::from))
            .collect()
    }
}

fn known_policies(targets: &[Target], rules: &[Entry], routes: &[Entry]) -> Vec<PairPolicy> {
    targets
        .iter()
        .filter_map(|target| recover_policy(target, rules, routes))
        .collect()
}

impl Entry {
    pub(in crate::keepalived::pair_policy) fn ingress_for(&self, target: &Target) -> bool {
        let pair = &target.rule;
        self.key["priority"] == 800
            && address(&self.key, "dst") == Some(pair.private_address)
            && self.key["flow_to"]
                .as_str()
                .and_then(|realm| realm.parse().ok())
                == Some(pair.vrf_id)
            && self.key["iif"] == pair.public_interface
    }
}

fn recover_policy(target: &Target, rules: &[Entry], routes: &[Entry]) -> Option<PairPolicy> {
    let pair = &target.rule;
    let realm = pair.vrf_id.to_string();
    let guest = pair.private_address.to_string();
    let ingress = rules.iter().find(|entry| entry.ingress_for(target))?;
    let mut tables = rules
        .iter()
        .filter(|entry| {
            let row = &entry.key;
            row["priority"] == 860 && row["src"] == guest && row["flow_to"] == realm
        })
        .filter_map(|entry| table(&entry.key))
        .collect::<BTreeSet<_>>()
        .into_iter();
    let return_table = tables.next()?;
    if tables.next().is_some() {
        return None;
    }
    let policy = PairPolicy {
        instance: target.instance.clone(),
        vip: pair.public_address,
        guest: pair.private_address,
        realm: pair.vrf_id,
        vrf_table: table(&ingress.key)?,
        return_table,
        pool: Pool::new(&pair.public_interface, pair.routing.as_ref()?),
    };
    let expected = policy.routes();
    // Adopt a compatible table in place. An older pool or a partial install
    // with different route identities is retired before normal allocation.
    (expected.iter().all(|entry| routes.contains(entry))
        && routes
            .iter()
            .filter(|entry| table(&entry.key) == Some(return_table))
            .all(|entry| expected.contains(entry)))
    .then_some(policy)
}

fn table(row: &Value) -> Option<u32> {
    row["table"].as_str()?.parse().ok()
}

fn address(row: &Value, field: &str) -> Option<Ipv4Addr> {
    row[field].as_str()?.parse().ok()
}

fn device<'a>(row: &'a Value, field: &str) -> Option<&'a str> {
    row[field].as_str().filter(|name| safe_name(name))
}

fn rule(row: &Value) -> Option<Entry> {
    if row["protocol"] != PROTOCOL {
        return None;
    }
    let priority = row["priority"].as_u64()?;
    let args = match priority {
        800 if row["suppress_prefixlen"] == 0 => {
            let (dev, guest) = (device(row, "iif")?, address(row, "dst")?);
            let realm: u32 = row["flow_to"].as_str()?.parse().ok()?;
            let table = table(row)?;
            format!(
                "pref 800 iif {dev} to {guest}/32 lookup {table} suppress_prefixlength 0 realms {realm}"
            )
        }
        801 if row["action"] == "8" => {
            let (dev, guest) = (device(row, "iif")?, address(row, "dst")?);
            format!("pref 801 iif {dev} to {guest}/32 prohibit")
        }
        840 if row["fwmark"] == HAIRPIN_MARK
            && row["fwmask"] == HAIRPIN_MARK
            && row["suppress_prefixlen"] == 0 =>
        {
            let guest = address(row, "dst")?;
            let realm: u32 = row["flow_to"].as_str()?.parse().ok()?;
            let table = table(row)?;
            format!(
                "pref 840 fwmark {HAIRPIN_MARK}/{HAIRPIN_MARK} to {guest}/32 lookup {table} suppress_prefixlength 0 realms {realm}"
            )
        }
        860 if row["fwmark"] == RETURN_MARK && row["fwmask"] == RETURN_MARK => {
            let guest = address(row, "src")?;
            let realm: u32 = row["flow_to"].as_str()?.parse().ok()?;
            let table = table(row).filter(|table| *table >= FIRST_TABLE)?;
            format!(
                "pref 860 from {guest}/32 fwmark {RETURN_MARK}/{RETURN_MARK} lookup {table} realms {realm}"
            )
        }
        _ => return None,
    };
    // A rule with extra selectors isn't one this policy installed.
    let mut key = row.as_object()?.clone();
    key.remove("iif_detached");
    let fields = match priority {
        800 => 8,
        801 => 6,
        840 => 9,
        _ => 7,
    };
    if key.len() != fields
        || (priority != 860 && row["src"] != "all")
        || row.get("srclen").is_some()
        || row.get("dstlen").is_some()
    {
        return None;
    }
    Some(Entry::new(Kind::Rule, args, Value::Object(key)))
}

fn route(row: &Value) -> Option<Entry> {
    if row["protocol"] != PROTOCOL {
        return None;
    }
    let table = table(row).filter(|table| *table >= FIRST_TABLE)?;
    let dst = row["dst"].as_str()?;
    let (args, fields) = match (row["type"].as_str()?, row["scope"].as_str()?, dst) {
        ("9", "0", prefix) if prefix.strip_suffix("/24")?.parse::<Ipv4Addr>().is_ok() => {
            (format!("throw {prefix} table {table}"), 5)
        }
        ("1", "253", prefix) => {
            let (addr, len) = prefix.split_once('/')?;
            addr.parse::<Ipv4Addr>().ok()?;
            len.parse::<u8>().ok().filter(|len| *len <= 32)?;
            let dev = device(row, "dev")?;
            (format!("{prefix} dev {dev} scope link table {table}"), 6)
        }
        ("1", "0", "default") => {
            let (via, dev) = (address(row, "gateway")?, device(row, "dev")?);
            (format!("default via {via} dev {dev} table {table}"), 7)
        }
        _ => return None,
    };
    let mut key = row.as_object()?.clone();
    key.remove("flags");
    (key.len() == fields).then(|| Entry::new(Kind::Route, args, Value::Object(key)))
}
