//! Renders the `nat_rules` egress section into the `inet nephos` nftables table
//! that `docs/egress-reference.md` proved on the lab, as one `nft -f` file.

use nephos_proto::{EgressSnat, NatRule};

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
/// first deletes and re-creates the table (atomic replace). `OneToOne` rules
/// are ignored here (phase 2, #58).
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
/// - No conntrack zones: the reference documents them as not needed on the lab
///   (R-01; revisit on real hosts running several VRFs per node).
pub fn render_nft(rules: &[NatRule]) -> String {
    let mut snats: Vec<&EgressSnat> = rules
        .iter()
        .filter_map(|rule| match rule {
            NatRule::EgressSnat(snat) => Some(snat),
            NatRule::OneToOne(_) => None, // phase 2, #58
        })
        .collect();
    // Deterministic order: the same input always renders the same text.
    snats.sort_by_key(|snat| (snat.vrf_id, snat.subnet));
    let set = guarded_set();

    let mut out = String::new();
    out.push_str("destroy table inet nephos\n");
    out.push_str("table inet nephos {\n");
    out.push_str("    chain guard {\n");
    out.push_str("        type filter hook forward priority 0;\n");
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
    for snat in &snats {
        out.push_str(&format!(
            "        ip saddr {}/24 oifname {:?} counter snat to {}\n",
            snat.subnet, snat.egress_interface, snat.source_address
        ));
    }
    out.push_str("    }\n");
    out.push_str("}\n");
    out
}
