//! The egress policy route the keepalived notify scripts install (#486), and
//! the gateway-ARP exemption that keeps it from breaking the gateway's ARP
//! (#490).
//!
//! The lab reference (`ci/lab/egress.sh`) proved the shape: on MASTER, an
//! `ip rule` at preference 900 sends every VPC subnet's traffic into a private
//! routing table (98) whose default goes out the egress interface — so the VIP
//! and the egress path move together. On BACKUP the rule is torn down and the
//! VPC's traffic rides the SDN's BGP steering in the VRF table instead. Rule
//! 900 also matches the ARP requests VPC senders make, though: without an
//! exemption below it, the kernel's ARP locality check enters table 98 first
//! for the node's own VPC gateway address and stops answering ARP for it
//! (#490) — the reference prevents that with `ip rule add pref 850 to
//! <vpc-gateway> lookup <vrf-table>`, which both scripts install. This module
//! derives those commands from the config and renders them into the notify
//! scripts; [`super::render_conf`] embeds them.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr};

use nephos_proto::{DesiredHostConfig, NatRule};
use serde_json::Value;

use crate::dataplane::DataPlaneError;
use crate::host::{Host, run_ok};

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

/// The preference of the gateway-ARP exemption rule (#490), below
/// [`EGRESS_RULE_PREF`]: rule 900 matches an ARP request by its sender (a VPC
/// address), so without the exemption the kernel's ARP locality check for the
/// node's own VPC gateway address enters table 98 first, finds a non-local
/// match, and MASTER stops answering ARP for the gateway — container-to-
/// gateway pings and same-subnet traffic die. A lower preference is evaluated
/// first, so the gateway's lookups resolve in the VRF table (which carries the
/// `local` route for the gateway) instead; container-to-container traffic still
/// matches table 98. The value mirrors the lab reference's proven pref 850
/// (`ci/lab/egress.sh`). The reference keeps the rule alive on BACKUP too —
/// ARP reachability of the gateway does not depend on which node owns the
/// egress VIP — so both scripts install it.
pub const GATEWAY_EXEMPT_RULE_PREF: u32 = 850;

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
    /// Remove live subnet lookups that the new configuration no longer owns.
    /// A reload need not trigger a VRRP event if the VIP is still held.
    pub(super) fn withdraw_retired(&self, host: &impl Host) -> Result<(), DataPlaneError> {
        let pref = EGRESS_RULE_PREF.to_string();
        let table = EGRESS_TABLE.to_string();
        let rules = run_ok(host, "ip", &["-4", "-j", "-d", "-N", "rule", "show"], None)?;
        let mut table_in_use = false;
        for row in inventory(&rules.stdout)?
            .iter()
            .filter(|row| row["table"] == table)
        {
            let subnet = subnet_lookup(row)
                .filter(|subnet| !self.vpc_routes.iter().any(|(wanted, _)| wanted == subnet));
            if let Some(subnet) = subnet {
                let source = format!("{subnet}/{VPC_PREFIX}");
                run_ok(
                    host,
                    "ip",
                    &[
                        "-4", "rule", "del", "pref", &pref, "from", &source, "lookup", &table,
                        "protocol", "0",
                    ],
                    None,
                )?;
            } else {
                table_in_use = true;
            }
        }
        if self.vpc_routes.is_empty() && !table_in_use {
            // Read back the table even if the lookups are already gone. A
            // previous apply may have stopped between deletion and flush.
            let routes = run_ok(
                host,
                "ip",
                &["-4", "-j", "-N", "route", "show", "table", "all"],
                None,
            )?;
            if inventory(&routes.stdout)?
                .iter()
                .any(|row| row["table"] == table)
            {
                run_ok(host, "ip", &["-4", "route", "flush", "table", &table], None)?;
            }
        }
        Ok(())
    }

    /// The commands the MASTER notify script runs after writing its state file:
    /// tear any previous policy down, then rebuild it. Safe on every election
    /// flip: the teardown runs first, the subnet routes are `replace`, the
    /// gateway-ARP exemption goes in **before** rule 900, and the `ip rule` is
    /// added last — a failure mid-way leaves no rule pointing at a half-built
    /// table, so VPC traffic falls back to the main table's BGP steering
    /// instead of blackholing, and a script that dies between the exemption and
    /// rule 900 leaves 850 without 900 — harmless, while the reverse (900
    /// without 850) is the ARP gap (#490). The order mirrors the reference's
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
        commands.extend(self.exemption_commands());
        for (subnet, _) in &self.vpc_routes {
            commands.push(format!(
                "ip rule add pref {EGRESS_RULE_PREF} from {subnet}/{VPC_PREFIX} lookup {EGRESS_TABLE} || exit 1"
            ));
        }
        commands
    }

    /// The commands the BACKUP notify script runs after writing its state
    /// file: reassert the gateway-ARP exemption first — ARP reachability of the
    /// gateway is independent of which node owns the egress VIP, and the
    /// reference keeps pref 850 alive on backup too (#490) — then tear the
    /// policy down and leave egress to the SDN's BGP steering in the VRF table.
    /// Withdraw all subnet lookups before flushing routing table 98. A node
    /// that was never MASTER might have no routes to flush.
    pub fn backup_commands(&self) -> Vec<String> {
        let mut commands = self.exemption_commands();
        commands.extend(self.teardown_commands());
        commands
    }

    /// The gateway-ARP exemption (#490): one best-effort `del` of a previous
    /// pref-850 rule, then one block per VPC route that (re)installs it —
    /// idempotent on every election flip, like the rest of the policy.
    ///
    /// A block discovers the gateway at election time — the node's own address
    /// inside the VPC subnet, filtered out of `ip -4 -o addr show` by the
    /// configured subnet (the anycast gateway; the config carries no gateway
    /// address, and `.1` is a convention, not config) — reads the VRF's table
    /// id dynamically, and adds `ip rule pref 850 to <gateway> lookup
    /// <vrf-table>`. A host with no address in the subnet logs and skips: a
    /// node that does not host the gateway has no local ARP to protect. A VRF
    /// whose table cannot be read fails the script loudly (the reference's
    /// behaviour) rather than skipping silently.
    ///
    /// With no VPC routes there is no exemption and nothing to reassert, so the
    /// notify scripts stay pure teardown.
    fn exemption_commands(&self) -> Vec<String> {
        if self.vpc_routes.is_empty() {
            return Vec::new();
        }
        // The blocks carry their own single quotes as shell syntax (the awk
        // programs, the `case` pattern). The file carrier (notify.rs) joins
        // command bodies VERBATIM into a root-owned `#!/bin/sh` file, so each
        // block is pushed as the raw shell command it must run as — the
        // conf-era `sh_single_quoted` escaping must NOT be applied here: its
        // `'\''` sequences exist only for keepalived's conf splitter to
        // resolve, and in a raw file body they reach the shell literally and
        // break it ("Unterminated quoted string"). The config's subnet and
        // VRF device interpolate raw, exactly as #489's commands effectively
        // do for every value the panel can carry (interface names exclude
        // `'`; subnets are dotted quads — #489's per-part escaping is the
        // identity for those values, raw-vs-escaped byte-identical). `$`
        // appears only in the shell syntax for the runtime-discovered values
        // (the gateway, the table id); no config value reaches the shell
        // through a variable.
        let mut commands = vec![format!(
            "ip rule del pref {GATEWAY_EXEMPT_RULE_PREF} 2>/dev/null || true"
        )];
        for (subnet, dev) in &self.vpc_routes {
            let raw = format!(
                "gw=$(ip -4 -o addr show to {subnet}/{VPC_PREFIX} | awk 'NR==1 {{ print $4 }}' | cut -d/ -f1); \
                 if [ -n \"$gw\" ]; then \
                 t=$(ip vrf show {dev} | awk '{{ print $2 }}'); \
                 case \"$t\" in ''|*[!0-9]*) echo \"ERROR: no routing table for {dev}\" >&2; exit 1;; esac; \
                 ip rule add pref {GATEWAY_EXEMPT_RULE_PREF} to \"$gw\" lookup \"$t\" || exit 1; \
                 else echo \"gateway ARP exemption skipped: no local address in {subnet}/{VPC_PREFIX}\" >&2; fi"
            );
            commands.push(raw);
        }
        commands
    }

    fn teardown_commands(&self) -> Vec<String> {
        vec![
            format!(
                "ip -4 rule flush pref {EGRESS_RULE_PREF} lookup {EGRESS_TABLE} protocol 0 || exit 1"
            ),
            format!("ip route flush table {EGRESS_TABLE} 2>/dev/null || true"),
        ]
    }
}

fn inventory(text: &str) -> Result<Vec<Value>, DataPlaneError> {
    serde_json::from_str(text).map_err(|source| DataPlaneError::Render {
        section: "keepalived egress inventory",
        source,
    })
}

fn subnet_lookup(row: &Value) -> Option<Ipv4Addr> {
    let fields = row.as_object()?;
    if fields.len() == 5
        && row["priority"] == EGRESS_RULE_PREF
        && row["srclen"] == VPC_PREFIX
        && row["protocol"] == "0"
    {
        row["src"].as_str()?.parse().ok()
    } else {
        None
    }
}

/// The network address of `addr` under a `/prefix` mask.
fn network_of(addr: Ipv4Addr, prefix: u8) -> Ipv4Addr {
    let mask = u32::MAX << (32 - prefix);
    Ipv4Addr::from(u32::from(addr) & mask)
}
