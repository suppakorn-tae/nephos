//! Reads and changes exact IPv4 policy entries owned by the NAT pair journal.

mod recovery;

use std::collections::BTreeSet;
use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::egress::pairs::PairError;
use crate::host::{Host, run_ok};

use super::{PairPolicy, RETURN_MARK};

/// A routing protocol tag on both the rules and the routes, so a coincident
/// preference or prefix owned by another process cannot match a deletion.
const PROTOCOL: &str = "242";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Entry {
    kind: Kind,
    args: String,
    key: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Kind {
    Rule,
    Route,
}

impl Entry {
    fn new(kind: Kind, args: String, mut key: Value) -> Self {
        key["protocol"] = json!(PROTOCOL);
        Self { kind, args, key }
    }

    pub(super) fn change(&self, host: &impl Host, verb: &str) -> Result<(), PairError> {
        let object = match self.kind {
            Kind::Rule => "rule",
            Kind::Route => "route",
        };
        let mut args = vec!["-4", object, verb];
        args.extend(self.args.split_ascii_whitespace());
        args.extend(["protocol", PROTOCOL]);
        run_ok(host, "ip", &args, None)?;
        Ok(())
    }
}

impl PairPolicy {
    pub(super) fn rules(&self) -> [Entry; 3] {
        let Self {
            guest,
            realm,
            vrf_table,
            return_table,
            ..
        } = self;
        let dev = &self.pool.dev;
        let mark = format!("{RETURN_MARK}/{RETURN_MARK}");
        let ingress = format!("iif {dev} to {guest}/32");
        [
            Entry::new(
                Kind::Rule,
                format!(
                    "pref 860 from {guest}/32 fwmark {mark} lookup {return_table} realms {realm}"
                ),
                json!({"priority":860,"src":guest,"fwmark":RETURN_MARK,"fwmask":RETURN_MARK,
                    "table":return_table.to_string(),"flow_to":realm.to_string()}),
            ),
            Entry::new(
                Kind::Rule,
                format!("pref 801 {ingress} prohibit"),
                json!({"priority":801,"src":"all","iif":dev,"dst":guest,"action":"8"}),
            ),
            Entry::new(
                Kind::Rule,
                format!(
                    "pref 800 {ingress} lookup {vrf_table} suppress_prefixlength 0 realms {realm}"
                ),
                json!({"priority":800,"src":"all","iif":dev,"dst":guest,
                    "table":vrf_table.to_string(),"suppress_prefixlen":0,"flow_to":realm.to_string()}),
            ),
        ]
    }

    pub(super) fn routes(&self) -> Vec<Entry> {
        let table = self.return_table.to_string();
        let super::Pool {
            dev,
            prefix,
            gateway,
            subnets,
        } = &self.pool;
        let mut routes: Vec<_> = subnets
            .iter()
            .map(|subnet| {
                let dst = format!("{subnet}/24");
                Entry::new(
                    Kind::Route,
                    format!("throw {dst} table {table}"),
                    json!({"type":"9","dst":dst,"table":table,"scope":"0"}),
                )
            })
            .collect();
        routes.extend([
            Entry::new(Kind::Route, format!("{prefix} dev {dev} scope link table {table}"),
                json!({"type":"1","dst":prefix,"table":table,"scope":"253","dev":dev})),
            Entry::new(Kind::Route, format!("default via {gateway} dev {dev} table {table}"),
                json!({"type":"1","dst":"default","table":table,"scope":"0","dev":dev,"gateway":gateway})),
        ]);
        routes
    }
}

#[derive(Default)]
pub(super) struct Inventory {
    rules: Vec<Value>,
    routes: Vec<Value>,
    vrfs: BTreeSet<u32>,
    addresses: BTreeSet<(String, Ipv4Addr)>,
}

impl Inventory {
    pub(super) fn read(host: &impl Host) -> Result<Self, PairError> {
        let rules = dump(host, &["-4", "-j", "-d", "-N", "rule", "show"])?;
        let routes = dump(
            host,
            &["-4", "-j", "-d", "-N", "route", "show", "table", "all"],
        )?;
        let vrfs = dump(host, &["-j", "-d", "link", "show", "type", "vrf"])?
            .iter()
            .filter_map(|link| {
                link.pointer("/linkinfo/info_data/table")?
                    .as_u64()?
                    .try_into()
                    .ok()
            })
            .collect();
        let addresses = addresses(host)?;
        Ok(Self {
            rules,
            routes,
            vrfs,
            addresses,
        })
    }

    pub(super) fn holds(&self, dev: &str, vip: Ipv4Addr) -> bool {
        self.addresses.contains(&(dev.to_owned(), vip))
    }

    pub(super) fn blocked_tables(&self, installed: &[PairPolicy]) -> BTreeSet<u32> {
        let managed: Vec<_> = installed
            .iter()
            .flat_map(|p| {
                let [return_rule, _, _] = p.rules();
                p.routes().into_iter().chain([return_rule])
            })
            .collect();
        let mut blocked = self.vrfs.clone();
        blocked.extend(
            self.rules
                .iter()
                .chain(&self.routes)
                .filter(|row| !managed.iter().any(|entry| Self::matches(entry, row)))
                .filter_map(|row| row["table"].as_str()?.parse::<u32>().ok()),
        );
        blocked
    }

    fn matches(entry: &Entry, row: &Value) -> bool {
        let (Some(key), Some(row)) = (entry.key.as_object(), row.as_object()) else {
            return false;
        };
        key.iter().all(|(name, value)| row.get(name) == Some(value))
            && row.keys().all(|name| {
                key.contains_key(name)
                    || match entry.kind {
                        Kind::Rule => name == "iif_detached",
                        Kind::Route => name == "flags",
                    }
            })
    }

    fn entries(&mut self, entry: &Entry) -> &mut Vec<Value> {
        match entry.kind {
            Kind::Rule => &mut self.rules,
            Kind::Route => &mut self.routes,
        }
    }

    pub(super) fn has(&self, entry: &Entry) -> bool {
        let rows = match entry.kind {
            Kind::Rule => &self.rules,
            Kind::Route => &self.routes,
        };
        rows.iter().filter(|row| Self::matches(entry, row)).count() == 1
    }

    pub(super) fn remove(&mut self, host: &impl Host, entry: &Entry) -> Result<(), PairError> {
        let rows = self.entries(entry);
        while let Some(index) = rows.iter().position(|row| Self::matches(entry, row)) {
            entry.change(host, "del")?;
            rows.swap_remove(index);
        }
        Ok(())
    }

    pub(super) fn add(&mut self, host: &impl Host, entry: &Entry) -> Result<(), PairError> {
        if !self.has(entry) {
            self.remove(host, entry)?;
            // An exclusive add cannot replace a route another process installed
            // after our inventory. Keep ingress closed if the add fails.
            entry.change(host, "add")?;
            self.entries(entry).push(entry.key.clone());
        }
        Ok(())
    }
}

fn dump(host: &impl Host, args: &[&str]) -> Result<Vec<Value>, PairError> {
    let output = run_ok(host, "ip", args, None)?;
    serde_json::from_str(&output.stdout).map_err(Into::into)
}

pub(super) fn addresses(host: &impl Host) -> Result<BTreeSet<(String, Ipv4Addr)>, PairError> {
    let mut addresses = BTreeSet::new();
    for link in dump(host, &["-4", "-j", "addr", "show"])? {
        if let (Some(dev), Some(addrs)) = (link["ifname"].as_str(), link["addr_info"].as_array()) {
            addresses.extend(
                addrs.iter().filter_map(|addr| {
                    Some((dev.to_owned(), addr["local"].as_str()?.parse().ok()?))
                }),
            );
        }
    }
    Ok(addresses)
}
