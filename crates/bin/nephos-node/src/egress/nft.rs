//! Renders the `nat_rules` egress section into the `inet nephos` nftables table
//! that `docs/egress-reference.md` proved on the lab, as one `nft -f` file.

use std::collections::BTreeSet;

use nephos_proto::{EgressSnat, NatRule, OneToOneNat};

use super::hairpin::{HAIRPIN_MARK, Hairpin};
use super::pairs::{self, Pair, PairError, RETURN_MARK};
use crate::host::Host;

/// The private ranges the guard blocks for every egress VPC — "everything else
/// private stays blocked" (`docs/egress-reference.md`). The order is the
/// reference's; the set is the one runs 3+4 proved.
pub const GUARDED: &[&str] = &[
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "100.64.0.0/10",
    "169.254.0.0/16",
];

/// The [`GUARDED`] set rendered the way the reference writes it.
fn guarded_set() -> String {
    format!("{{ {} }}", GUARDED.join(", "))
}

/// The whole `table inet nephos` for these rules, as one `nft -f` file that
/// first deletes and re-creates the table (atomic replace). Pair topology
/// is resolved before any rules are emitted.
///
/// The text follows `docs/egress-reference.md` (step 3, proven on the lab in
/// runs 3+4) exactly:
///
/// - `destroy table`, not `delete table`: nft's destroy "does not fail if it
///   does not exist" (nft(8), TABLES), so the same file applies on a host that
///   has no `nephos` table yet and replaces the old state everywhere else — no
///   duplicated rules on re-apply, and no rules left over for subnets that
///   left `nat_rules`.
/// - The guard excepts each VPC's own subnet first (run #2: the private block
///   also eats SNAT replies, because the VPC subnet sits inside
///   `172.16.0.0/12`), then the VRF-`iifname` drop (VRF traffic reaches
///   netfilter with the VRF device as `iif`, observed on the lab) and the
///   source-address backstop. `counter` always precedes the terminal `drop` /
///   `snat` statement (run #1: a terminal statement takes nothing after it).
/// - Rules render in `(vrf_id, subnet)` order, so the same input always gives
///   the same text.
/// - A rule whose `vrf_device` is empty (the proto field is `#[serde(default)]`,
///   so a panel that does not send it decodes as `""`) gets no `iifname` rule:
///   `iifname ""` could never match, and the source-address backstop still
///   guards.
/// - Only 1:1 NAT flows use conntrack zones. Their guards require the
///   routing realm installed by the pair policy (#894).
/// - Every pair also gets one reply-direction exception for its guest, last in
///   the pair's guard block and ahead of the per-SNAT private-range drops, so
///   the reply of a 1:1 NAT flow survives on the exit node that did not DNAT it
///   (#941). No pair, no exception.
/// - Hairpin (IP-07) is derived, not configured: every pair gets zone, DNAT,
///   input-guard and forward rules for every VPC the rules name (see
///   [`super::hairpin`]), and a source translation in `post`. The guard's
///   marked-not-DNAT'd drop is scoped to the pair uplinks (#944): the blanket
///   form evaluated `ct status` outside the pair's zone and dropped DNAT'd
///   hairpin packets before the zone-scoped accepts could take them.
pub fn render_nft(rules: &[NatRule], host: &impl Host) -> Result<String, PairError> {
    let resolved = pairs::resolve_all(rules, host)?;
    let pairs = resolved.pairs.into_iter().collect::<Result<Vec<_>, _>>()?;
    let mut snats: Vec<&EgressSnat> = rules
        .iter()
        .filter_map(|rule| match rule {
            NatRule::EgressSnat(snat) => Some(snat),
            NatRule::OneToOne(_) => None,
        })
        .collect();
    for pair in &pairs {
        // Replies to subnet SNAT must stay out of the VIP's conntrack zone.
        if snats.iter().any(|snat| {
            snat.source_address == pair.rule.public_address
                && snat.egress_interface == pair.rule.public_interface
        }) {
            return Err(pairs::invalid(pair.rule, "VIP shared with subnet SNAT"));
        }
    }
    // Deterministic order: the same input always renders the same text.
    snats.sort_by_key(|snat| (snat.vrf_id, snat.subnet));
    let hairpin = Hairpin::collect(&pairs, &snats, &resolved.vrf_bridges);
    let set = guarded_set();

    let mut out = String::new();
    out.push_str("destroy table inet nephos\n");
    out.push_str("table inet nephos {\n");
    zone_chain(&mut out, &pairs, &hairpin);
    foreign_guard_chain(&mut out, &pairs, &hairpin);
    pair_chain(
        &mut out,
        &pairs,
        "pre",
        "nat hook prerouting priority -100",
        |pair| format!("{}{}", pre(pair), hairpin.pre(pair)),
    );
    pair_chain(
        &mut out,
        &pairs,
        "local_guard",
        "filter hook input priority 0",
        |pair| format!("{}{}", local_guard(pair), hairpin.local_guard(pair)),
    );
    out.push_str("    chain guard {\n");
    out.push_str("        type filter hook forward priority 0;\n");
    out.push_str(&hairpin.guard(&pairs));
    for pair in &pairs {
        out.push_str(&guard(pair));
    }
    for snat in &snats {
        out.push_str(&format!("        ip daddr {}/24 accept\n", snat.subnet));
        if !snat.vrf_device.is_empty() {
            out.push_str(&format!(
                "        iifname {:?} ip daddr {set} counter drop\n",
                snat.vrf_device
            ));
        }
        out.push_str(&format!(
            "        ip saddr {}/24 ip daddr {set} counter drop\n",
            snat.subnet
        ));
    }
    out.push_str("    }\n");
    out.push_str("    chain post {\n");
    out.push_str("        type nat hook postrouting priority 100;\n");
    for pair in &pairs {
        out.push_str(&hairpin.post(pair));
        let OneToOneNat {
            public_address,
            private_address,
            public_interface,
            vrf_id,
            ..
        } = pair.rule;
        out.push_str(&format!(
            "        ip saddr {private_address} oifname {public_interface:?} ct zone {vrf_id} counter snat ip to {public_address}\n"
        ));
    }
    for snat in &snats {
        out.push_str(&format!(
            "        ip saddr {}/24 oifname {:?} counter snat to {}\n",
            snat.subnet, snat.egress_interface, snat.source_address
        ));
    }
    out.push_str("    }\n");
    pair_chain(
        &mut out,
        &pairs,
        "vip_guard",
        "filter hook postrouting priority 101",
        vip_guard,
    );
    out.push_str("}\n");
    Ok(out)
}

fn pair_chain(
    out: &mut String,
    pairs: &[Pair<'_>],
    name: &str,
    hook: &str,
    rules: impl Fn(&Pair<'_>) -> String,
) {
    if pairs.is_empty() {
        return;
    }
    out.push_str(&format!("    chain {name} {{\n        type {hook};\n"));
    for pair in pairs {
        out.push_str(&rules(pair));
    }
    out.push_str("    }\n");
}

fn zone_chain(out: &mut String, pairs: &[Pair<'_>], hairpin: &Hairpin) {
    if pairs.is_empty() {
        return;
    }
    out.push_str("    chain zone {\n        type filter hook prerouting priority -300;\n");
    for pair in pairs {
        out.push_str(&zone(pair));
    }
    // Every hairpin line must come after every pair's own lines. A pair's guest
    // line carries the return mark (`RETURN_MARK`), so it also matches hairpin
    // traffic from another VPC and, when it came later, would overwrite the
    // zone the hairpin line set — and `pre` then DNATs in the wrong zone. The
    // hairpin lines of different pairs match different `ip daddr`s, so their
    // order among themselves does not matter; only that they are last.
    for pair in pairs {
        out.push_str(&hairpin.zone(pair));
    }
    out.push_str("    }\n");
}

fn zone(pair: &Pair<'_>) -> String {
    let OneToOneNat {
        public_address,
        private_address,
        public_interface,
        vrf_id,
        ..
    } = pair.rule;
    let ingress = names(pair.bridges.iter().map(String::as_str));
    format!(
        "        iifname {public_interface:?} ip daddr {public_address} fib daddr . iif type != local counter drop
        iifname {public_interface:?} ip daddr {public_address} ct zone set {vrf_id}
        iifname {ingress} ip saddr {private_address} meta mark set meta mark | {RETURN_MARK}
        iifname {ingress} ip saddr {private_address} fib daddr . mark oifname {public_interface:?} ct zone set {vrf_id}
        iifname {ingress} ip saddr {private_address} ip daddr {public_address} fib daddr . mark oifname {public_interface:?} meta mark set meta mark | {HAIRPIN_MARK} ct zone set {vrf_id}
"
    )
}

/// The public address must stay unreachable from an interface that is neither a
/// hairpin source nor the pool, but a guest's reply to a pseudo-public address
/// arrives on the PVE guest-firewall bridge of the node that does not own the
/// VIP, and that bridge is not a hairpin source. The reply is a reply to a flow
/// this node already tracks, so the drop lives in its own chain *after*
/// conntrack — the `zone` chain runs at raw priority, before conntrack has run —
/// and the pair's reply direction is accepted ahead of it (#946). Without the
/// stateful accept the reply would be dropped before conntrack ever sees it.
fn foreign_guard_chain(out: &mut String, pairs: &[Pair<'_>], hairpin: &Hairpin) {
    if pairs.is_empty() {
        return;
    }
    out.push_str(
        "    chain foreign_guard {\n        type filter hook prerouting priority filter;\n",
    );
    for pair in pairs {
        let OneToOneNat {
            public_address,
            private_address,
            ..
        } = pair.rule;
        out.push_str(&format!(
            "        ip saddr {private_address} ip daddr {public_address} ct state established,related ct direction reply counter accept\n"
        ));
        out.push_str(&hairpin.foreign_drop(pair));
    }
    out.push_str("    }\n");
}

/// The bridge sets on the zone chain's guest-source and hairpin rules, keyed by
/// the guest or public address. nft can list the anonymous set elements in a
/// different order than the renderer emitted them, and prints a one-element set
/// without braces.
pub(super) fn zone_bridge_matches(table: &str) -> impl Iterator<Item = (&str, BTreeSet<&str>)> {
    table
        .lines()
        .map(str::trim)
        .skip_while(|line| *line != "chain zone {")
        .skip(1)
        .take_while(|line| *line != "}")
        .filter_map(|line| {
            let rest = line.strip_prefix("iifname ")?;
            let (bridges, rule) = match rest.strip_prefix('{') {
                Some(set) => set.split_once('}')?,
                None => rest.split_once(' ')?,
            };
            let rule = rule.trim_start();
            let key = rule.strip_prefix("ip saddr ").or_else(|| {
                rule.strip_prefix("ip daddr ")
                    .filter(|rest| rest.contains(" meta mark set "))
            })?;
            let key = key.split_ascii_whitespace().next()?;
            Some((key, bridges.split(',').map(str::trim).collect()))
        })
}

fn pre(pair: &Pair<'_>) -> String {
    let OneToOneNat {
        public_address,
        private_address,
        public_interface,
        vrf_id,
        ..
    } = pair.rule;
    format!(
        "        iifname {public_interface:?} ip daddr {public_address} ct zone {vrf_id} counter dnat ip to {private_address}\n"
    )
}

fn local_guard(pair: &Pair<'_>) -> String {
    let OneToOneNat {
        public_address,
        private_address,
        public_interface,
        ..
    } = pair.rule;
    format!(
        "        iifname {public_interface:?} ip daddr {{ {public_address}, {private_address} }} counter drop\n"
    )
}

/// The pair's forward rules, in order: the pool-side accepts and drops, the
/// reply accept/drop pair that needs the zone the VIP owner assigned, the
/// uplink restriction, and last the 1:1 NAT reply exception (#941).
///
/// The last rule is the exception the non-VIP exit node needs. Its replies to
/// the pair's guest are `ct state established` — the exit node that owns the
/// VIP DNAT'd the flow and put it in the zone, so on the *other* node the pair's
/// own reply accept (which requires `ct status dnat`) can never fire, and the
/// SYN-ACK would fall into the per-SNAT private-range drop below the pair rules
/// (lab run 49650057147: 115 packets / 6900 bytes dropped there). Allowing
/// `established,related` in the **reply** direction only re-admits the return
/// leg of a flow conntrack already knows: a guest that starts a new connection
/// into a guarded range still sends an original-direction packet, which no rule
/// here accepts, so it stays dropped and the connection never opens. It is the
/// last rule so every pair drop above still wins, and it renders only for a pair
/// that exists — a config without one keeps the reference's text byte for byte.
fn guard(pair: &Pair<'_>) -> String {
    let OneToOneNat {
        private_address,
        public_interface,
        vrf_id,
        ..
    } = pair.rule;
    let vrf = &pair.vrf;
    let bridges = names(pair.bridges.iter().map(String::as_str));
    let allowed = names(
        pair.bridges
            .iter()
            .chain([public_interface, vrf])
            .map(String::as_str)
            .collect::<BTreeSet<_>>(),
    );
    format!(
        "        iifname {public_interface:?} ip daddr {private_address} ct zone {vrf_id} oifname {bridges} rt classid & 0x0000ffff == {vrf_id} counter accept
        iifname {public_interface:?} ip daddr {private_address} counter drop
        oifname {public_interface:?} ip saddr {private_address} rt classid & 0x0000ffff != {vrf_id} counter drop
        oifname {public_interface:?} ip saddr {private_address} ct state invalid,untracked counter drop
        oifname {public_interface:?} ip saddr {private_address} ct zone != {vrf_id} counter drop
        iifname {vrf:?} oifname {public_interface:?} ip saddr {private_address} ct zone {vrf_id} ct direction reply ct status dnat counter accept
        iifname {vrf:?} ip saddr {private_address} ct zone {vrf_id} ct direction reply ct status dnat counter drop
        iifname {vrf:?} ip saddr {private_address} oifname != {allowed} counter drop
        ip saddr {private_address} ct state established,related ct direction reply counter accept
"
    )
}

fn vip_guard(pair: &Pair<'_>) -> String {
    let OneToOneNat {
        public_address,
        public_interface,
        vrf_id,
        ..
    } = pair.rule;
    format!(
        "        oifname {public_interface:?} ip saddr {public_address} ct zone {vrf_id} fib saddr . oif type != local counter drop\n"
    )
}

/// A quoted interface name, or a set of them. nft prints a one-element set as
/// the bare name, so the renderer does the same.
pub(super) fn names<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    let quoted: Vec<_> = names.into_iter().map(|name| format!("{name:?}")).collect();
    match quoted.as_slice() {
        [one] => one.clone(),
        _ => format!("{{ {} }}", quoted.join(", ")),
    }
}
