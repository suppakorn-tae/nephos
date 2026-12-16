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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PairPolicy {
    instance: String,
    vip: Ipv4Addr,
    guest: Ipv4Addr,
    realm: u32,
    vrf_table: u32,
    return_table: u32,
    pool: Pool,
}

impl PairPolicy {
    fn complete(&self, live: &Inventory) -> bool {
        let rules = self.rules();
        // Both exit nodes carry the return policy (reply rule plus its managed
        // return table). The ingress and hairpin entry paths belong to the VIP
        // owner alone, so a non-owner is only complete once they are absent: a
        // host that just lost the VIP must withdraw them, not keep them.
        let owned = live.holds(&self.pool.dev, self.vip);
        let return_policy =
            live.has(&rules[0]) && self.routes().iter().all(|entry| live.has(entry));
        let entry_paths = if owned {
            rules[1..].iter().all(|entry| live.has(entry))
        } else {
            rules[1..].iter().all(|entry| !live.contains(entry))
        };
        return_policy && entry_paths
    }

    fn install(&self, host: &impl Host, live: &mut Inventory) -> Result<(), PairError> {
        if !self.complete(live) {
            let rules = self.rules();
            // Close both entry paths (ingress and hairpin) before replacing
            // anything; they reopen only once this host holds the VIP. The
            // prohibit rule stays while the VIP is held, so a repair on the
            // owner never leaves a window without it.
            live.remove(host, &rules[2])?;
            live.remove(host, &rules[3])?;
            // The return policy is installed on both exit nodes: the reply
            // rule plus its managed return table and routes.
            for entry in self.routes().iter().chain(std::iter::once(&rules[0])) {
                live.add(host, entry)?;
            }
            if kernel::addresses(host)?.contains(&(self.pool.dev.clone(), self.vip)) {
                live.add(host, &rules[1])?;
                live.add(host, &rules[2])?;
                live.add(host, &rules[3])?;
            } else {
                // A non-owner carries the return policy only.
                live.remove(host, &rules[1])?;
            }
        }
        Ok(())
    }

    /// Withdraw the VIP-owner entry paths (ingress, hairpin, prohibit) and keep
    /// the return policy, the state of a node that does not hold the VIP.
    fn close_entry_paths(&self, host: &impl Host, live: &mut Inventory) -> Result<(), PairError> {
        let [_, prohibit, ingress, hairpin] = self.rules();
        live.remove(host, &ingress)?;
        live.remove(host, &hairpin)?;
        live.remove(host, &prohibit)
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
        policy_result(
            [prohibit, reply]
                .into_iter()
                .chain(self.routes().into_iter().rev().filter(|_| !shared))
                .filter_map(|entry| live.remove(host, &entry).err().map(Into::into))
                .collect(),
        )
    }
}
