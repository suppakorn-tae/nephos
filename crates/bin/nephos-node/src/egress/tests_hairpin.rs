//! Hairpin rules (IP-07): present for every pair and every VPC, closed otherwise.

use nephos_core::ResourceId;
use nephos_proto::{NatRule, OneToOneNat};

use super::{ok, snat};
use crate::egress::nft::{render_nft, zone_bridge_matches};
use crate::host::{FakeHost, HostError, Output};

const MARK: &str = "meta mark & 0x40000000 == 0x40000000";
const LINKS: &str = r#"[
    {"ifname":"vmbr0.40","linkinfo":{"info_kind":"vlan","info_data":{"id":40}}},
    {"ifname":"vrfvx_labz","master":"vrfbr_labz","linkinfo":{"info_kind":"vxlan","info_data":{"id":4000}}},
    {"ifname":"vrfbr_labz","master":"vrf_labz","linkinfo":{"info_kind":"bridge"}},
    {"ifname":"vrf_labz","linkinfo":{"info_kind":"vrf","info_data":{"table":1001}}},
    {"ifname":"labv","master":"vrf_labz","linkinfo":{"info_kind":"bridge"}},
    {"ifname":"vrfvx_laby","master":"vrfbr_laby","linkinfo":{"info_kind":"vxlan","info_data":{"id":4001}}},
    {"ifname":"vrfbr_laby","master":"vrf_laby","linkinfo":{"info_kind":"bridge"}},
    {"ifname":"vrf_laby","linkinfo":{"info_kind":"vrf","info_data":{"table":1002}}},
    {"ifname":"layv","master":"vrf_laby","linkinfo":{"info_kind":"bridge"}},
    {"ifname":"vrf_labs","linkinfo":{"info_kind":"vrf","info_data":{"table":1003}}},
    {"ifname":"labs","master":"vrf_labs","linkinfo":{"info_kind":"bridge"}},
    {"ifname":"labo","linkinfo":{"info_kind":"bridge"}}
]"#;

fn discovery(links: &str) -> [Result<Output, HostError>; 3] {
    [
        Ok(ok(links)),
        Ok(ok("vrf_labz 1001\n")),
        Ok(ok("vrf_laby 1002\n")),
    ]
}

fn pair(public: &str, private: &str, vrf_id: u32) -> NatRule {
    NatRule::OneToOne(OneToOneNat {
        ip_id: ResourceId::new(),
        vm_id: ResourceId::new(),
        vpc_id: ResourceId::new(),
        public_address: public.parse().unwrap(),
        private_address: private.parse().unwrap(),
        vrf_id,
        public_interface: "vmbr0.40".to_owned(),
        routing: None,
    })
}

/// Two pairs in two VPCs, plus a third VPC that only has subnet SNAT.
fn rules() -> Vec<NatRule> {
    vec![
        pair("10.10.40.101", "172.16.4.10", 4000),
        pair("10.10.40.102", "172.16.5.10", 4001),
        snat(1003, "172.16.6.0", "vrf_labs", "vmbr0.40", "10.10.40.10"),
    ]
}

fn render(rules: &[NatRule], links: &str) -> String {
    render_nft(rules, &FakeHost::new(discovery(links))).unwrap()
}

fn has(text: &str, line: &str) -> bool {
    text.lines().any(|candidate| candidate.trim() == line)
}

#[test]
fn every_pair_gets_hairpin_rules_for_every_vpc() {
    let text = render(&rules(), LINKS);
    // (public, private, zone) of each pair; (vrf, ingress bridges) of each VPC.
    let pairs = [
        ("10.10.40.101", "172.16.4.10", 4000),
        ("10.10.40.102", "172.16.5.10", 4001),
    ];
    let vpcs = [
        ("vrf_labz", r#"{ "labv", "vrfbr_labz" }"#),
        ("vrf_laby", r#"{ "layv", "vrfbr_laby" }"#),
        ("vrf_labs", r#""labs""#),
    ];
    for (public, private, zone) in pairs {
        for (vrf, bridges) in vpcs {
            let zone_line = format!(
                "iifname {bridges} ip daddr {public} meta mark set meta mark | 0x40000000 ct zone set {zone}"
            );
            let pre_line = format!(
                "iifname {bridges} ip daddr {public} ct zone {zone} counter dnat ip to {private}"
            );
            assert!(has(&text, &zone_line), "{zone_line}");
            assert!(has(&text, &pre_line), "{pre_line}");
            let forward =
                format!("iifname {vrf:?} ip daddr {private} ct zone {zone} ct status dnat");
            let line = text
                .lines()
                .find(|line| line.trim().starts_with(&forward))
                .unwrap_or_else(|| panic!("{forward}"));
            assert!(line.contains(&format!("rt classid & 0x0000ffff == {zone}")));
            assert!(line.contains(MARK) && line.ends_with("counter accept"));
        }
        assert!(text.contains(&format!("ip daddr {public} iifname != {{ ")));
    }
    // A flow that is not accepted above is dropped, for every VPC at once.
    assert!(has(
        &text,
        r#"iifname { "vrf_labs", "vrf_laby", "vrf_labz" } ip daddr 172.16.4.10 ct status dnat counter drop"#
    ));
    // Hairpin traffic never leaves through the pool, and replies are accepted
    // before the pair's own drops.
    let leave = format!(r#"oifname "vmbr0.40" {MARK} counter drop"#);
    assert!(has(&text, &leave));
    let reply = text
        .find("ct direction reply ct status dnat meta mark")
        .unwrap();
    assert!(
        reply
            < text
                .find("ct direction reply ct status dnat counter drop")
                .unwrap()
    );
    // The source translation applies to marked flows only.
    assert!(text.contains(&format!(
        "{MARK} ip daddr 172.16.5.10 ct zone 4001 ct status dnat oifname {{ \"layv\", \"vrfbr_laby\" }} counter snat ip to 10.10.40.102"
    )));
}

#[test]
fn hairpin_input_guard_drops_untranslated_traffic_from_every_vpc() {
    let text = render(&rules(), LINKS);
    for public in ["10.10.40.101", "10.10.40.102"] {
        let line = text
            .lines()
            .map(str::trim)
            .find(|line| {
                line.ends_with(&format!("ip daddr {public} counter drop"))
                    && line.starts_with("iifname {")
            })
            .unwrap();
        for device in ["labv", "layv", "labs", "vrf_labz", "vrf_laby", "vrf_labs"] {
            assert!(line.contains(&format!("{device:?}")), "{line}");
        }
    }
}

#[test]
fn a_vpc_without_known_bridges_gets_no_hairpin_rule() {
    let links = LINKS.replace(
        r#""ifname":"labs","master":"vrf_labs""#,
        r#""ifname":"labs""#,
    );
    let text = render(&rules(), &links);
    assert!(!text.contains("\"labs\""));
    assert!(
        text.contains(r#"iifname { "labv", "vrfbr_labz" } ip daddr 10.10.40.101 ct zone 4000"#)
    );
}

#[test]
fn no_pair_means_no_hairpin_rule() {
    let rules = [snat(
        1003,
        "172.16.6.0",
        "vrf_labs",
        "vmbr0.40",
        "10.10.40.10",
    )];
    let text = render_nft(&rules, &FakeHost::new([])).unwrap();
    assert!(!text.contains("0x40000000"));
    // No pair: no marked traffic can exist, so the guard body stays empty.
    let guard = chain(&text, "guard");
    assert!(guard.iter().all(|line| !line.contains(MARK)));
}

/// The trimmed rules of one chain, without its header and closing brace.
fn chain<'a>(text: &'a str, name: &str) -> Vec<&'a str> {
    let header = format!("    chain {name} {{");
    text.lines()
        .skip_while(|line| *line != header)
        .skip(1)
        .map(str::trim)
        .take_while(|line| *line != "}")
        .collect()
}

/// The input interfaces of a `zone` rule, when it matches one positively. The
/// `iifname != …` drop is a negative match, so it yields none.
fn inputs(line: &str) -> Vec<String> {
    let Some((_, rest)) = line.split_once("iifname ") else {
        return Vec::new();
    };
    if rest.starts_with("!=") {
        return Vec::new();
    }
    let set = rest.split_once(" ip ").map_or(rest, |(set, _)| set);
    set.trim_matches(|character: char| {
        character == '{' || character == '}' || character.is_whitespace()
    })
    .split(',')
    .map(|name| name.trim().trim_matches('"').to_owned())
    .filter(|name| !name.is_empty())
    .collect()
}

/// The address in a rule's `ip <field>` match, if it has one.
fn address<'a>(line: &'a str, field: &str) -> Option<&'a str> {
    let (_, rest) = line.split_once(&format!("ip {field} "))?;
    rest.split_ascii_whitespace().next()
}

/// The last `zone` rule that can match `guest` (arriving on `bridge`) to `public`.
fn last_zone_for<'a>(zones: &[&'a str], bridge: &str, guest: &str, public: &str) -> &'a str {
    zones
        .iter()
        .copied()
        .rfind(|line| {
            inputs(line).iter().any(|name| name == bridge)
                && (address(line, "daddr") == Some(public) || address(line, "saddr") == Some(guest))
        })
        .unwrap_or_else(|| panic!("no zone rule from {guest} on {bridge} to {public}"))
}

/// A pair's guest line carries the return mark, so it also matches hairpin
/// traffic from another VPC. If it came after that VPC's hairpin line it would
/// overwrite the target's conntrack zone and `pre` would not DNAT the flow.
/// Every hairpin line must therefore be the last writer in the `zone` chain.
#[test]
fn every_hairpin_zone_line_is_the_last_writer() {
    let text = render(&rules(), LINKS);
    let zones = chain(&text, "zone");
    let last_guest = zones
        .iter()
        .rposition(|line| address(line, "saddr").is_some() && line.contains("ct zone set"))
        .expect("no guest zone line");
    let hairpins: Vec<usize> = zones
        .iter()
        .enumerate()
        .filter(|(_, line)| line.contains("| 0x40000000") && line.contains("ct zone set"))
        .map(|(index, _)| index)
        .collect();
    // Two pairs, three VPCs.
    assert_eq!(hairpins.len(), 6);
    for index in hairpins {
        assert!(index > last_guest, "{}", zones[index]);
    }
    // Each direction must end in the *target's* zone: 172.16.5.10 (VPC laby)
    // to pair .101's public address, and 172.16.4.10 (VPC labz) to .102's.
    for (bridge, guest, public, zone) in [
        ("layv", "172.16.5.10", "10.10.40.101", 4000),
        ("vrfbr_laby", "172.16.5.10", "10.10.40.101", 4000),
        ("labv", "172.16.4.10", "10.10.40.102", 4001),
        ("vrfbr_labz", "172.16.4.10", "10.10.40.102", 4001),
    ] {
        let last = last_zone_for(&zones, bridge, guest, public);
        assert!(
            last.ends_with(&format!("ct zone set {zone}")),
            "{bridge} {guest} -> {public}: {last}"
        );
    }
}

/// Marked traffic is always DNAT'd. A marked packet that was not can leave
/// through any uplink, so the drop must come before the per-uplink drops.
#[test]
fn marked_traffic_that_is_not_dnated_is_dropped_on_any_uplink() {
    let text = render(&rules(), LINKS);
    let not_dnated_drop = format!("{MARK} ct status != dnat counter drop");
    let guard: Vec<&str> = chain(&text, "guard");
    let drop = guard
        .iter()
        .position(|line| *line == not_dnated_drop)
        .expect("no marked-traffic drop in guard");
    let uplink = guard
        .iter()
        .position(|line| *line == format!(r#"oifname "vmbr0.40" {MARK} counter drop"#))
        .expect("no per-uplink drop in guard");
    assert!(drop < uplink);
}

#[test]
fn rendering_is_stable_and_follows_bridge_membership_in_any_vpc() {
    let text = render(&rules(), LINKS);
    let mut reversed = rules();
    reversed.reverse();
    assert_eq!(text, render(&reversed, LINKS));
    // nft prints one-element sets bare and may reorder set elements.
    let listed = text
        .replace(r#"{ "labv", "vrfbr_labz" }"#, r#"{ "vrfbr_labz", "labv" }"#)
        .replace(r#"{ "labs" }"#, r#""labs""#);
    assert!(zone_bridge_matches(&text).eq(zone_bridge_matches(&listed)));
    // A bridge joining a VPC that has no pair changes the zone matches.
    let joined = LINKS.replace(
        r#""ifname":"labo""#,
        r#""ifname":"labo","master":"vrf_labs""#,
    );
    let changed = render(&rules(), &joined);
    assert!(!zone_bridge_matches(&text).eq(zone_bridge_matches(&changed)));
}
