//! Keeps 1:1 NAT routing policy synchronized with desired topology and VRRP ownership.

mod kernel;
mod ownership;
mod runtime;
#[cfg(test)]
mod tests;
mod topology;

use std::collections::BTreeSet;
use std::net::Ipv4Addr;

use nephos_proto::OneToOneRouting;
use serde::{Deserialize, Serialize};

use crate::dataplane::DataPlaneError;
use crate::egress::hairpin::HAIRPIN_MARK;
use crate::egress::pairs::{PairError, RETURN_MARK};
use crate::host::Host;

pub(super) use self::kernel::{Entry, Inventory, Kind};
pub(crate) use self::runtime::event;
pub(super) use self::runtime::{Runtime, policy_result};
pub(super) use self::topology::{Target, targets};

const FIRST_TABLE: u32 = 10400;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Pool {
    dev: String,
    prefix: String,
    gateway: Ipv4Addr,
    subnets: BTreeSet<Ipv4Addr>,
}

impl Pool {
    fn new(dev: &str, routing: &OneToOneRouting) -> Self {
        Self {
            dev: dev.to_owned(),
            prefix: routing.pool_subnet.to_string(),
            gateway: routing.pool_gateway,
            subnets: routing.vpc_subnets.iter().copied().collect(),
        }
    }
}

/// One hairpin source subnet and the routing table of the VRF that holds it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(super) struct ReplyRoute {
    pub subnet: Ipv4Addr,
    pub table: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PairPolicy {
    instance: String,
    vip: Ipv4Addr,
    guest: Ipv4Addr,
    realm: u32,
    vrf_table: u32,
    return_table: u32,
    pool: Pool,
    /// The reverse hairpin routes (#947); a journal written before them has none.
    #[serde(default)]
    reply: Vec<ReplyRoute>,
    /// The bridges of those source VPCs, for the reply's source validation.
    #[serde(default)]
    reply_bridges: Vec<String>,
}

impl PairPolicy {
    fn complete(&self, live: &Inventory) -> bool {
        self.rules()
            .iter()
            .chain(&self.routes())
            .chain(&self.reply_rules())
            .all(|entry| live.has(entry))
    }

    fn install(&self, host: &impl Host, live: &mut Inventory) -> Result<(), PairError> {
        if !self.complete(live) {
            let rules = self.rules();
            // Close both entry paths (ingress and hairpin) before replacing
            // anything; they reopen only once this host holds the VIP.
            live.remove(host, &rules[2])?;
            live.remove(host, &rules[3])?;
            for entry in self.routes().iter().chain(&rules[..2]) {
                live.add(host, entry)?;
            }
            if kernel::addresses(host)?.contains(&(self.pool.dev.clone(), self.vip)) {
                live.add(host, &rules[2])?;
                live.add(host, &rules[3])?;
                // The hairpin reply routes open together with the forward path.
                for entry in &self.reply_rules() {
                    live.add(host, entry)?;
                }
            }
        }
        Ok(())
    }

    fn teardown(
        &self,
        host: &impl Host,
        live: &mut Inventory,
        shared: bool,
    ) -> Result<(), DataPlaneError> {
        let [reply, prohibit, ingress, hairpin] = self.rules();
        // Keep the pair's remaining dependencies in place if an entry path
        // could not be withdrawn. Other pairs are still reconciled by the
        // caller.
        live.remove(host, &ingress)?;
        live.remove(host, &hairpin)?;
        for entry in &self.reply_rules() {
            live.remove(host, entry)?;
        }
        policy_result(
            [prohibit, reply]
                .into_iter()
                .chain(self.routes().into_iter().rev().filter(|_| !shared))
                .filter_map(|entry| live.remove(host, &entry).err().map(Into::into))
                .collect(),
        )
    }
}
