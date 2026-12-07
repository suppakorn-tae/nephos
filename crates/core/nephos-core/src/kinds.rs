//! The registry of resource kinds (the `resource_kinds` table, migration
//! `0001_init.sql`). The registry drives the API routes and the service-first
//! navigation (ARC-06/11); each kind is served by exactly one
//! [`Provider`](crate::Provider) (ARC-07).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::error::{Error, Result};

/// Every resource kind of v0.1. The set matches the `check (kind = '…')`
/// constraints of the subtype tables in `migrations/0001_init.sql`.
#[derive(
    Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// A VPC: one EVPN zone and VRF, owning its gateway and subnets (`vpc`).
    Vpc,
    /// A VPC's gateway LXC container; owned by its VPC and hidden from lists (`gateway`).
    Gateway,
    /// A /24 subnet inside a VPC, with its VNet and SDN subnet (`subnet`).
    Subnet,
    /// A security group with its rules, on the Proxmox firewall (`secgroup`).
    Secgroup,
    /// A pseudo-public IP from an admin pool, with 1:1 NAT (`ip`).
    Ip,
    /// A public route through the VPC's Cloudflare tunnel, with DNS (`route`).
    Route,
    /// A Tailscale machine or a VPC subnet-router node (`tsnode`).
    Tsnode,
    /// A Virtual Machine (`vm`).
    Vm,
    /// A block volume: create, attach, detach, grow, snapshot (`volume`).
    Volume,
}

impl Kind {
    /// Every kind, in the order of the migration's subtype tables.
    pub const ALL: &'static [Kind] = &[
        Kind::Vpc,
        Kind::Gateway,
        Kind::Subnet,
        Kind::Secgroup,
        Kind::Ip,
        Kind::Route,
        Kind::Tsnode,
        Kind::Vm,
        Kind::Volume,
    ];

    /// The kind's value in the database and in `Provider::KIND`, e.g. `"vm"`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Kind::Vpc => "vpc",
            Kind::Gateway => "gateway",
            Kind::Subnet => "subnet",
            Kind::Secgroup => "secgroup",
            Kind::Ip => "ip",
            Kind::Route => "route",
            Kind::Tsnode => "tsnode",
            Kind::Vm => "vm",
            Kind::Volume => "volume",
        }
    }
}

impl FromStr for Kind {
    type Err = Error;

    /// Parses a database kind value; unknown values are an error, since the
    /// closed set of kinds is exactly [`Kind::ALL`].
    fn from_str(s: &str) -> Result<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|k| k.as_str() == s)
            .ok_or_else(|| Error::UnknownKind(s.to_owned()))
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_matches_the_database_rule() {
        // resource_kinds.check: kind ~ '^[a-z][a-z0-9]{1,15}$'
        for kind in Kind::ALL {
            let s = kind.as_str();
            let b = s.as_bytes();
            assert!(b.len() >= 2 && b.len() <= 16 && b[0].is_ascii_lowercase());
            assert!(
                b.iter()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            );
        }
    }

    #[test]
    fn every_kind_round_trips() {
        for kind in Kind::ALL {
            let s = kind.as_str();
            assert_eq!(s.parse::<Kind>().unwrap(), *kind);
            assert_eq!(kind.to_string(), s);
            assert_eq!(serde_json::to_string(&kind).unwrap(), format!("\"{s}\""));
        }
    }

    #[test]
    fn unknown_kind_is_rejected() {
        // `image` and `addon` are provider crates, not resource kinds in v0.1.
        for s in ["image", "addon", "gatewayx", "VM", ""] {
            assert!(s.parse::<Kind>().is_err(), "{s:?} must not parse");
        }
    }
}
