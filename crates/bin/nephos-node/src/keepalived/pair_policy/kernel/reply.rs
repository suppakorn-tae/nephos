//! The reverse hairpin rules (#947): carry a guest's reply to a hairpin flow
//! back into the source VPC, and read the VRF tables they point at.

use std::collections::BTreeMap;

use serde_json::json;

use crate::egress::pairs::PairError;
use crate::host::Host;

use super::{Entry, HAIRPIN_MARK, Kind, PairPolicy, dump};

/// Between the forward hairpin rule (840) and the return rule (860): a reply
/// carries both marks, and the return rule would send it into the pool table.
pub(in crate::keepalived::pair_policy) const REPLY_PREF: u32 = 845;

impl PairPolicy {
    /// One rule per hairpin source subnet: a marked packet from the guest to
    /// that subnet is looked up in the source VPC's own VRF table with the
    /// default route suppressed — the mirror of the forward pref-840 rule.
    pub(in crate::keepalived::pair_policy) fn reply_rules(&self) -> Vec<Entry> {
        let guest = self.guest;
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
