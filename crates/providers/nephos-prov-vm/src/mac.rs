//! The VM's MAC address, derived from its UUID (ARC-03, rule 1: decide
//! identity before creating, so a retry finds the same value).

use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A MAC address in colon-separated lower-case text, as stored in
/// `virtual_machines.mac_address` and in Proxmox's `macaddr` option.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MacAddress(String);

impl MacAddress {
    /// Derives a locally-administered unicast MAC from a resource UUID.
    ///
    /// The last six bytes of the UUID carry the address; the local
    /// administration bit is set and the multicast bit cleared, so the result
    /// cannot collide with a hardware (OUI) address on the same VNet.
    pub fn from_uuid(id: Uuid) -> Self {
        let b = id.as_bytes();
        let mut m = [b[10], b[11], b[12], b[13], b[14], b[15]];
        m[0] |= 0x02;
        m[0] &= 0xfe;
        let mut text = String::with_capacity(17);
        for (i, octet) in m.iter().enumerate() {
            if i > 0 {
                text.push(':');
            }
            text.push_str(&format!("{octet:02x}"));
        }
        Self(text)
    }

    /// The address text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for MacAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn derivation_is_pure_and_locally_administered() {
        let id = Uuid::now_v7();
        let a = MacAddress::from_uuid(id);
        let b = MacAddress::from_uuid(id);
        assert_eq!(a, b, "a retry derives the same address");
        assert_eq!(a.0.len(), 17, "aa:bb:cc:dd:ee:ff shape");
        let first: u8 = u8::from_str_radix(&a.0[0..2], 16).expect("hex octet");
        assert!(first & 0x02 != 0, "local administration bit set");
        assert!(first & 0x01 == 0, "multicast bit clear");
        assert_eq!(
            a.0.chars().filter(|c| *c == ':').count(),
            5,
            "five separators"
        );
    }

    #[test]
    fn different_ids_differ() {
        let a = MacAddress::from_uuid(Uuid::now_v7());
        let b = MacAddress::from_uuid(Uuid::now_v7());
        assert_ne!(a, b);
    }

    #[test]
    fn display_and_serde_round_trip() {
        let m = MacAddress::from_uuid(Uuid::now_v7());
        let json = serde_json::to_string(&m).unwrap();
        assert!(json.starts_with('"') && json.ends_with('"'));
        let back: MacAddress = serde_json::from_str(&json).unwrap();
        assert_eq!(m, back);
        assert_eq!(m.to_string(), m.as_str());
    }
}
