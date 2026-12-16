//! The reverse hairpin rules (#947): carry a guest's reply to a hairpin flow
//! back into the source VPC (pref 845), keep its reverse-path check happy
//! (pref 846), and read the VRF tables they point at.

use std::collections::BTreeMap;

use serde_json::json;

use crate::egress::pairs::PairError;
use crate::host::Host;

use super::{Entry, HAIRPIN_MARK, Kind, PairPolicy, dump};

/// Between the forward hairpin rule (840) and the return rule (860): a reply
/// carries both marks, and the return rule would send it into the pool table.
pub(in crate::keepalived::pair_policy) const REPLY_PREF: u32 = 845;

/// Right after the reply rule: the source-validation twin (see `reply_rules`).
pub(in crate::keepalived::pair_policy) const SOURCE_PREF: u32 = 846;

impl PairPolicy {
    /// The reply path of the hairpin flow, both opened and withdrawn with the
    /// forward pref-840 rule.
    ///
    /// Pref 845, one per hairpin source subnet: a marked packet from the guest
    /// to that subnet is looked up in the source VPC's own VRF table with the
    /// default route suppressed — the mirror of the forward rule.
    ///
    /// Pref 846, one per source VPC bridge: the reply is routed inside the
    /// bridge-netfilter hook, whose input device is the VXLAN bridge (it has no
    /// IPv4 address). Loose reverse-path filtering then asks for a route back
    /// to the guest from the reply's *output* device, and without a rule of
    /// its own that lookup lands in the egress table 98, whose route leaves
    /// through the VRF device instead of the bridge — the reply is dropped as
    /// `IP_RPFILTER` (lab run 49746548982). This rule answers that lookup from
    /// the guest's own table, like pref 800 does for the pool. It matches only
    /// packets routed with the source bridge as input device, which the
    /// bridge-netfilter hook produces for a marked hairpin flow (pref 840
    /// catches those first).
    pub(in crate::keepalived::pair_policy) fn reply_rules(&self) -> Vec<Entry> {
        let guest = self.guest;
        let (table, realm) = (self.vrf_table, self.realm);
        let source = self.reply_bridges.iter().map(|dev| {
            Entry::new(
                Kind::Rule,
                format!(
                    "pref {SOURCE_PREF} iif {dev} to {guest}/32 lookup {table} suppress_prefixlength 0 realms {realm}"
                ),
                json!({"priority":SOURCE_PREF,"src":"all","iif":dev,"dst":guest,
                    "table":table.to_string(),"suppress_prefixlen":0,"flow_to":realm.to_string()}),
            )
        });
        self.reply
            .iter()
            .map(|route| {
                let (subnet, table) = (route.subnet, route.table);
                Entry::new(
                    Kind::Rule,
                    format!(
                        "pref {REPLY_PREF} from {guest}/32 to {subnet}/24 fwmark {HAIRPIN_MARK}/{HAIRPIN_MARK} lookup {table} suppress_prefixlength 0"
                    ),
                    json!({"priority":REPLY_PREF,"src":guest,"dst":subnet,"dstlen":24,
                        "fwmark":HAIRPIN_MARK,"fwmask":HAIRPIN_MARK,"table":table.to_string(),
                        "suppress_prefixlen":0}),
                )
            })
            .chain(source)
            .collect()
    }
}

/// Every VRF device on the host with its routing table.
pub(in crate::keepalived::pair_policy) fn vrf_table_map(
    host: &impl Host,
) -> Result<BTreeMap<String, u32>, PairError> {
    Ok(dump(host, &["-j", "-d", "link", "show", "type", "vrf"])?
        .iter()
        .filter_map(|link| {
            let table = link.pointer("/linkinfo/info_data/table")?.as_u64()?;
            Some((link["ifname"].as_str()?.to_owned(), table.try_into().ok()?))
        })
        .collect())
}
