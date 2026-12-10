//! The egress policy route the keepalived notify scripts install (#486).
//!
//! The lab reference (`ci/lab/egress.sh`) proved the shape: on MASTER, an
//! `ip rule` at preference 900 sends every VPC subnet's traffic into a private
//! routing table (98) whose default goes out the egress interface — so the VIP
//! and the egress path move together. On BACKUP the rule is torn down and the
//! VPC's traffic rides the SDN's BGP steering in the VRF table instead. This
//! module derives those commands from the config and renders them into the
//! notify scripts; [`super::render_conf`] embeds them.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr};

use nephos_proto::{DesiredHostConfig, NatRule};

use super::render::sh_single_quoted;

/// The routing table the egress policy route lives in, and the `ip rule`'s
/// lookup target. The number mirrors the lab reference's proven value
/// (`ci/lab/egress.sh`, table 98) and is deliberately **not** the VRRP
/// `virtual_router_id` — also 98 in the lab, by coincidence: the two live in
/// different namespaces (a routing table id vs. a VRRP id), and coupling them
/// would break any host whose VRRP ids are renumbered. The table is
/// agent-private: BGP/SDN routes live in the VRF table (e.g. 1001) and the
/// main table, never here, so flushing it cannot delete a route the agent does
/// not own (#486).
pub const EGRESS_TABLE: u32 = 98;

/// The preference of the `ip rule` that points VPC traffic at [`EGRESS_TABLE`].
/// A lower preference is evaluated first, so 900 wins over the kernel's VRF
/// (`l3mdev`) rules (preference 1000) on the MASTER: the VPC's traffic follows
/// the policy route instead of the VRF table's BGP steering. With the rule
/// absent (BACKUP), the l3mdev rules take over and steering works as before.
pub const EGRESS_RULE_PREF: u32 = 900;

/// VPC subnets are always /24 (NET-02): the mask is not sent on the wire, so
/// the prefix length is fixed here.
const VPC_PREFIX: u8 = 24;

/// The egress VLAN's connected network: the /24 that holds the VRF route's
/// source address (the reference's `198.51.100.11` gives `198.51.100.0/24`).
/// The connected route makes the default's next hop reachable inside the
/// policy table, exactly as the reference's master script installs it.
const EGRESS_PREFIX: u8 = 24;

/// One egress next hop in the policy table: the default's gateway and the
/// connected network beside it, on one interface.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Egress {
    /// The default route's next hop on the egress network.
    via: Ipv4Addr,
    /// The egress interface, e.g. `vmbr1.98`.
    dev: String,
    /// The /24 network address of the VRF route's source address.
    net: Ipv4Addr,
}

/// The egress policy derived from a config: what the notify scripts install on
/// MASTER and tear down on BACKUP. A host without egress sections derives an
/// empty policy, and the scripts then only tear down — a config that drops
/// every egress section still cleans up after itself.
///
/// The derivation assumes one egress group per host (as the lab has): every
/// VPC's VRF route shares the same gateway and egress interface, and the
/// per-egress routes below are deduplicated, so several VPCs on one egress
/// network install the connected route and the default exactly once.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EgressPolicy {
    /// One `(subnet, VRF device)` pair per VPC that has both an SNAT rule and
    /// a VRF egress route, sorted for a stable render.
    vpc_routes: Vec<(Ipv4Addr, String)>,
    /// The deduplicated egress next hops, sorted for a stable render.
    egresses: Vec<Egress>,
}

/// Derives the [`EgressPolicy`] from the whole config: the VPC subnet and its
/// VRF device from the `EgressSnat` rule, the gateway, egress interface and
/// connected network from the same VPC's `VrfEgressRoute` (joined on `vpc_id`).
///
/// A rule is skipped — nothing installed for it — when it has no VRF device
/// (a panel that does not send one decodes as `""`), when its VPC has no VRF
/// egress route, or when the route's addresses are not IPv4: table 98 is an
/// IPv4 table, and a policy route without a usable default would blackhole
/// VPC traffic instead of falling back to steering.
pub fn derive(config: &DesiredHostConfig) -> EgressPolicy {
    let mut vpc_routes = BTreeSet::new();
    let mut egresses = BTreeSet::new();
    for rule in &config.nat_rules {
        let NatRule::EgressSnat(snat) = rule else {
            continue;
        };
        if snat.vrf_device.is_empty() {
            continue;
        }
        let Some(route) = config
            .vrf_routes
            .iter()
            .find(|route| route.vpc_id == snat.vpc_id)
        else {
            continue;
        };
        let (IpAddr::V4(via), IpAddr::V4(source)) = (route.default_via, route.source_address)
        else {
            continue;
        };
        vpc_routes.insert((snat.subnet, snat.vrf_device.clone()));
        egresses.insert(Egress {
            via,
            dev: route.egress_interface.clone(),
            net: network_of(source, EGRESS_PREFIX),
        });
    }
    EgressPolicy {
        vpc_routes: vpc_routes.into_iter().collect(),
        egresses: egresses.into_iter().collect(),
    }
}

impl EgressPolicy {
    /// The commands the MASTER notify script runs after writing its state file:
    /// tear any previous policy down, then rebuild it. Safe on every election
    /// flip: the teardown runs first, the subnet routes are `replace`, and the
    /// `ip rule` is added last — a failure mid-way leaves no rule pointing at
    /// a half-built table, so VPC traffic falls back to the main table's BGP
    /// steering instead of blackholing. The order mirrors the reference's
    /// master script.
    pub fn master_commands(&self) -> Vec<String> {
        let mut commands = self.teardown_commands();
        for (subnet, dev) in &self.vpc_routes {
            let dev = sh_single_quoted(dev);
            commands.push(format!(
                "ip route replace {subnet}/{VPC_PREFIX} dev {dev} table {EGRESS_TABLE} || exit 1"
            ));
        }
        for egress in &self.egresses {
            let dev = sh_single_quoted(&egress.dev);
            commands.push(format!(
                "ip route add {}/{EGRESS_PREFIX} dev {dev} scope link table {EGRESS_TABLE} || exit 1",
                egress.net,
            ));
        }
        for egress in &self.egresses {
            let dev = sh_single_quoted(&egress.dev);
            commands.push(format!(
                "ip route add default via {} dev {dev} table {EGRESS_TABLE} || exit 1",
                egress.via,
            ));
        }
        for (subnet, _) in &self.vpc_routes {
            commands.push(format!(
                "ip rule add pref {EGRESS_RULE_PREF} from {subnet}/{VPC_PREFIX} lookup {EGRESS_TABLE} || exit 1"
            ));
        }
        commands
    }

    /// The commands the BACKUP notify script runs after writing its state
    /// file: tear the policy down and leave egress to the SDN's BGP steering
    /// in the VRF table. The teardown is best-effort (`|| true`) — there is
    /// nothing to fail on a node that was never MASTER.
    pub fn backup_commands(&self) -> Vec<String> {
        self.teardown_commands()
    }

    fn teardown_commands(&self) -> Vec<String> {
        vec![
            format!("ip rule del pref {EGRESS_RULE_PREF} 2>/dev/null || true"),
            format!("ip route flush table {EGRESS_TABLE} 2>/dev/null || true"),
        ]
    }
}

/// The network address of `addr` under a `/prefix` mask.
fn network_of(addr: Ipv4Addr, prefix: u8) -> Ipv4Addr {
    let mask = u32::MAX << (32 - prefix);
    Ipv4Addr::from(u32::from(addr) & mask)
}
