//! Hairpin rules (IP-07): traffic from any VPC to a pseudo-public address is
//! translated on the exit node into the target VPC, so it never crosses the LAN.

use std::collections::{BTreeMap, BTreeSet};

use nephos_proto::{EgressSnat, OneToOneNat};

use super::nft::names;
use super::pairs::{Pair, safe_name};

/// Packet-mark bit set on hairpin flows before routing (`0x80000000` is the
/// return-policy bit). The guard drops marked packets that would leave through
/// the pool, and `post` source-translates marked flows.
pub(crate) const HAIRPIN_MARK: &str = "0x40000000";

/// One VPC the exit node knows: its VRF device and the bridges enslaved to it.
struct Vpc {
    vrf: String,
    bridges: BTreeSet<String>,
}

/// The VPCs that may hairpin, one entry per VRF device, sorted by name.
pub(crate) struct Hairpin {
    vpcs: Vec<Vpc>,
}

impl Hairpin {
    /// Every VPC named by a pair or a subnet SNAT rule. A VPC whose bridges are
    /// unknown gets no rule: nothing can match it, so it stays closed.
    pub fn collect(
        pairs: &[Pair<'_>],
        snats: &[&EgressSnat],
        vrf_bridges: &BTreeMap<String, BTreeSet<String>>,
    ) -> Self {
        let mut vpcs: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        for pair in pairs {
            vpcs.entry(&pair.vrf)
                .or_default()
                .extend(pair.bridges.iter().cloned());
        }
        if !pairs.is_empty() {
            for snat in snats {
                if safe_name(&snat.vrf_device) {
                    vpcs.entry(&snat.vrf_device).or_default();
                }
            }
        }
        let vpcs = vpcs
            .into_iter()
            .map(|(vrf, mut bridges)| {
                bridges.extend(vrf_bridges.get(vrf).into_iter().flatten().cloned());
                Vpc {
                    vrf: vrf.to_owned(),
                    bridges,
                }
            })
            .collect();
        Self { vpcs }
    }

    fn vpcs(&self) -> impl Iterator<Item = &Vpc> {
        self.vpcs.iter().filter(|vpc| !vpc.bridges.is_empty())
    }

    fn all_bridges(&self) -> BTreeSet<&str> {
        self.vpcs()
            .flat_map(|vpc| vpc.bridges.iter().map(String::as_str))
            .collect()
    }

    fn all_devices(&self) -> BTreeSet<&str> {
        let mut devices = self.all_bridges();
        devices.extend(self.vpcs().map(|vpc| vpc.vrf.as_str()));
        devices
    }

    /// The `foreign_guard` chain's drop of the public address on a foreign
    /// interface must let the hairpin sources through. It runs after conntrack,
    /// so the pair's reply-direction accept rendered ahead of it can carry a
    /// guest's reply that arrives on a PVE guest-firewall bridge (#946).
    pub fn foreign_drop(&self, pair: &Pair<'_>) -> String {
        let OneToOneNat {
            public_address,
            public_interface,
            ..
        } = pair.rule;
        let allowed = self
            .all_bridges()
            .into_iter()
            .chain([public_interface.as_str()])
            .collect::<BTreeSet<_>>();
        format!(
            "        ip daddr {public_address} iifname != {} counter drop\n",
            names(allowed)
        )
    }

    /// First prerouting pass (the VPC bridge is the input interface): mark the
    /// flow and put it in the target's conntrack zone.
    ///
    /// The pair's own guest is excluded: its packets to the public address are
    /// replies, not new flows. Only the node that owns the VIP tracks them in
    /// the target's zone (the guest line in `nft.rs` puts them there when the
    /// route to the pool is the return table); on the node that hosts the guest
    /// they belong to the zone-0 entry the forwarded request created. Zoning
    /// them there too left a loose-pickup ACK or data segment as a new entry
    /// that `pre` DNAT'd back to the guest, while the SYN-ACK and FIN, invalid
    /// as first packets, slipped through (#947, lab run 49749651936).
    pub fn zone(&self, pair: &Pair<'_>) -> String {
        let OneToOneNat {
            public_address,
            private_address,
            vrf_id,
            ..
        } = pair.rule;
        self.vpcs()
            .map(|vpc| {
                let bridges = names(vpc.bridges.iter().map(String::as_str));
                format!(
                    "        iifname {bridges} ip saddr != {private_address} ip daddr {public_address} meta mark set meta mark | {HAIRPIN_MARK} ct zone set {vrf_id}\n"
                )
            })
            .collect()
    }

    /// DNAT from the public address to the guest, for every VPC's bridges.
    pub fn pre(&self, pair: &Pair<'_>) -> String {
        let OneToOneNat {
            public_address,
            private_address,
            vrf_id,
            ..
        } = pair.rule;
        self.vpcs()
            .map(|vpc| {
                let bridges = names(vpc.bridges.iter().map(String::as_str));
                format!(
                    "        iifname {bridges} ip daddr {public_address} ct zone {vrf_id} counter dnat ip to {private_address}\n"
                )
            })
            .collect()
    }

    /// A packet to the public address that DNAT did not take must not reach a
    /// local service.
    pub fn local_guard(&self, pair: &Pair<'_>) -> String {
        let devices = names(self.all_devices());
        let public_address = pair.rule.public_address;
        format!("        iifname {devices} ip daddr {public_address} counter drop\n")
    }

    /// Source-translates a hairpin flow to the public address, so the guest
    /// answers through the exit node (also for its own VPC and its own VM).
    pub fn post(&self, pair: &Pair<'_>) -> String {
        let OneToOneNat {
            public_address,
            private_address,
            vrf_id,
            ..
        } = pair.rule;
        let bridges = names(pair.bridges.iter().map(String::as_str));
        format!(
            "        meta mark & {HAIRPIN_MARK} == {HAIRPIN_MARK} ip daddr {private_address} ct zone {vrf_id} ct status dnat oifname {bridges} counter snat ip to {public_address}\n"
        )
    }

    /// The forward rules, ahead of every pair rule so none of them can drop
    /// hairpin traffic first. Without the managed destination realm on the
    /// route, hairpin traffic is dropped.
    pub fn guard(&self, pairs: &[Pair<'_>]) -> String {
        // No pair, no hairpin mark: the whole guard body stays empty.
        if pairs.is_empty() {
            return String::new();
        }
        let mut out = String::new();
        let uplinks: BTreeSet<_> = pairs
            .iter()
            .map(|pair| pair.rule.public_interface.as_str())
            .collect();
        // The #933 hardening must only stop marked traffic that would leave
        // through an uplink. The blanket forward-hook form evaluated `ct status`
        // without the pair's conntrack zone, so a DNAT'd hairpin packet — DNAT'd
        // in the target's zone by `pre` — still looked non-DNAT here and was
        // dropped before the zone-scoped accepts below could take it (lab run
        // 49668539468: `pre` 20 packets, this guard 20/25, nothing on
        // `vrfbr_labz`). Scoping the drop to the uplinks keeps the leak closed
        // and lets marked DNAT'd traffic reach the VPC-bridge accepts (#944).
        out.push_str(&format!(
            "        oifname {} meta mark & {HAIRPIN_MARK} == {HAIRPIN_MARK} ct status != dnat counter drop\n",
            names(uplinks.iter().copied())
        ));
        for uplink in uplinks {
            out.push_str(&format!(
                "        oifname {uplink:?} meta mark & {HAIRPIN_MARK} == {HAIRPIN_MARK} counter drop\n"
            ));
        }
        let destinations = names(self.all_bridges());
        for pair in pairs {
            let OneToOneNat {
                private_address,
                vrf_id,
                ..
            } = pair.rule;
            let vrf = &pair.vrf;
            out.push_str(&format!(
                "        iifname {vrf:?} ip saddr {private_address} ct zone {vrf_id} ct direction reply ct status dnat meta mark & {HAIRPIN_MARK} == {HAIRPIN_MARK} oifname {destinations} counter accept\n"
            ));
        }
        for pair in pairs {
            let OneToOneNat {
                private_address,
                vrf_id,
                ..
            } = pair.rule;
            let bridges = names(pair.bridges.iter().map(String::as_str));
            for vpc in self.vpcs() {
                let source = &vpc.vrf;
                out.push_str(&format!(
                    "        iifname {source:?} ip daddr {private_address} ct zone {vrf_id} ct status dnat oifname {bridges} rt classid & 0x0000ffff == {vrf_id} meta mark & {HAIRPIN_MARK} == {HAIRPIN_MARK} counter accept\n"
                ));
            }
        }
        let sources = names(self.vpcs().map(|vpc| vpc.vrf.as_str()));
        for pair in pairs {
            let private_address = pair.rule.private_address;
            out.push_str(&format!(
                "        iifname {sources} ip daddr {private_address} ct status dnat counter drop\n"
            ));
        }
        out
    }
}
