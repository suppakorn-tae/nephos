//! Golden and fail-closed tests for the 1:1 NAT renderer.

use nephos_proto::OneToOneNat;

use super::{forwarding_call, forwarding_on, nat_plane, nft_call, ok, render_subnets, snat};
use crate::dataplane::{DataPlane, DataPlaneError, FileDataPlane, testutil::empty_config};
use crate::egress::nft::render_nft;
use crate::egress::pairs::{PoolRouting, resolve};
use crate::host::{FakeHost, HostCall, Output};
use nephos_core::ResourceId;
use nephos_proto::{ConfigSection, NatRule};

const NFT: &str = include_str!("fixtures/one_to_one.nft");
const LINKS: &str = r#"[
    {"ifname":"vmbr0.40","linkinfo":{"info_kind":"vlan","info_data":{"id":40}}},
    {"ifname":"vrfvx_labz","master":"vrfbr_labz","linkinfo":{"info_kind":"vxlan","info_data":{"id":4000}}},
    {"ifname":"vrfbr_labz","master":"vrf_labz","linkinfo":{"info_kind":"bridge"}},
    {"ifname":"vrf_labz","linkinfo":{"info_kind":"vrf","info_data":{"table":1001}}},
    {"ifname":"labv","master":"vrf_labz","linkinfo":{"info_kind":"bridge"}},
    {"ifname":"labw","linkinfo":{"info_kind":"bridge"}},
    {"ifname":"labp","master":"labv","linkinfo":{"info_slave_kind":"bridge"}}
]"#;

fn discovery() -> [Result<Output, crate::host::HostError>; 2] {
    [Ok(ok(LINKS)), Ok(ok("vrf_labz 1001\n"))]
}

fn pair() -> OneToOneNat {
    OneToOneNat {
        ip_id: ResourceId::new(),
        vm_id: ResourceId::new(),
        vpc_id: ResourceId::new(),
        public_address: "10.10.40.101".parse().unwrap(),
        private_address: "172.16.4.10".parse().unwrap(),
        vrf_id: 4000,
        public_interface: "vmbr0.40".to_owned(),
        routing: None,
    }
}

#[test]
fn mixed_batch_matches_golden_and_removal_restores_subnet_output() {
    let pair = pair();
    let mut subnet = snat(1001, "172.16.4.0", "vrf_labz", "vmbr0.40", "10.10.40.10");
    let NatRule::EgressSnat(snat) = &mut subnet else {
        unreachable!()
    };
    snat.vpc_id = pair.vpc_id;
    let after_removal = render_subnets(std::slice::from_ref(&subnet));
    let mut rules = vec![subnet, NatRule::OneToOne(pair)];
    let stored = serde_json::to_string(&rules).unwrap();
    let (plane, _dir) = nat_plane(
        None,
        discovery()
            .into_iter()
            .chain([forwarding_on(), Ok(ok("")), Ok(ok(""))])
            .chain([forwarding_on(), Ok(ok("")), Ok(ok(""))]),
    );
    let config = empty_config();
    plane
        .apply(ConfigSection::NatRules, &stored, &config)
        .unwrap();
    rules.pop();
    plane
        .apply(
            ConfigSection::NatRules,
            &serde_json::to_string(&rules).unwrap(),
            &config,
        )
        .unwrap();
    let ip = |args: &[&str]| HostCall {
        program: "ip".into(),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        stdin: None,
    };
    assert_eq!(
        plane.host().calls(),
        [
            ip(&["-j", "-d", "link", "show"]),
            ip(&["vrf", "show", "vrf_labz"]),
            forwarding_call(),
            nft_call(&["-c", "-f", "-"], Some(NFT)),
            nft_call(&["-f", "-"], Some(NFT)),
            forwarding_call(),
            nft_call(&["-c", "-f", "-"], Some(&after_removal)),
            nft_call(&["-f", "-"], Some(&after_removal)),
        ]
    );
}

/// The trimmed rules of the `guard` chain, without its header and brace.
fn guard_chain(text: &str) -> Vec<&str> {
    let header = "    chain guard {";
    text.lines()
        .skip_while(|line| *line != header)
        .skip(1)
        .map(str::trim)
        .take_while(|line| *line != "}")
        .collect()
}

/// The 1:1 NAT reply exception (#941): the reply of a mapped guest must survive
/// on an exit node that never DNAT'd the flow, where the pair's own reply accept
/// cannot fire because it requires `ct status dnat`. It sits last in the pair's
/// block — every drop that must still win comes first — and ahead of the
/// per-SNAT private-range drop that ate the SYN-ACKs in lab run 49650057147.
#[test]
fn the_mapped_guests_reply_is_accepted_on_a_node_that_never_dnat_ed_it() {
    let subnet = snat(1001, "172.16.4.0", "vrf_labz", "vmbr0.40", "10.10.40.10");
    let rules = [subnet, NatRule::OneToOne(pair())];
    let rendered = render_nft(&rules, &FakeHost::new(discovery())).unwrap();
    let guard = guard_chain(&rendered);
    let exception =
        "ip saddr 172.16.4.10 ct state established,related ct direction reply counter accept";
    let index = guard
        .iter()
        .position(|line| *line == exception)
        .expect("no 1:1 NAT reply exception in the guard chain");
    // The per-SNAT private-range drop is what dropped the reply on node-2.
    let drop = guard
        .iter()
        .position(|line| {
            line.starts_with("ip saddr 172.16.4.0/24 ip daddr {") && line.ends_with("counter drop")
        })
        .expect("no per-SNAT private-range drop in the guard chain");
    assert!(
        index < drop,
        "the exception must precede the private-range drop: {index} >= {drop}"
    );
    // The VIP owner's own path is unchanged: its realm-checked reply accept and
    // every pair drop still come first, so they decide on that node.
    for earlier in [
        r#"iifname "vrf_labz" oifname "vmbr0.40" ip saddr 172.16.4.10 ct zone 4000 ct direction reply ct status dnat counter accept"#,
        r#"iifname "vrf_labz" ip saddr 172.16.4.10 ct zone 4000 ct direction reply ct status dnat counter drop"#,
        r#"iifname "vrf_labz" ip saddr 172.16.4.10 oifname != { "labv", "vmbr0.40", "vrf_labz", "vrfbr_labz" } counter drop"#,
    ] {
        let at = guard
            .iter()
            .position(|line| *line == earlier)
            .unwrap_or_else(|| panic!("missing pair rule {earlier}"));
        assert!(at < index, "{earlier} must stay ahead of the exception");
    }
}

/// Fail-closed: the exception admits the return leg of a flow conntrack already
/// knows, and nothing else. A new connection from the VPC into a guarded range —
/// whether from the guest itself or from another host of its subnet — is still
/// an original-direction packet that no rule accepts, so the private-range drop
/// decides it.
#[test]
fn the_reply_exception_admits_replies_only() {
    let subnet = snat(1001, "172.16.4.0", "vrf_labz", "vmbr0.40", "10.10.40.10");
    let rules = [subnet, NatRule::OneToOne(pair())];
    let text = render_nft(&rules, &FakeHost::new(discovery())).unwrap();
    let guard = guard_chain(&text);
    let exceptions: Vec<&&str> = guard
        .iter()
        .filter(|line| line.starts_with("ip saddr 172.16.4.10 "))
        .filter(|line| line.ends_with("counter accept"))
        .collect();
    assert_eq!(exceptions.len(), 1, "{guard:?}");
    let exception = exceptions[0];
    // Replies and their related errors only — never a new flow, and only in the
    // reply direction, so a guest cannot open anything from its own address.
    assert!(exception.contains("ct state established,related"));
    assert!(exception.contains("ct direction reply"));
    assert!(!exception.contains("ct state new"));
    assert!(!exception.contains("ct state any"));
    // Scoped to the guest's own /32: another host of the same subnet — the one
    // the per-SNAT drop guards — keeps no exception at all.
    assert!(!text.contains("ip saddr 172.16.4.0/24 ct state established,related"));
    assert!(!text.contains("ip saddr 172.16.4.11 ct state established,related"));
    // And the block itself is still there, after the exception.
    assert!(
        guard
            .iter()
            .any(|line| line.starts_with("ip saddr 172.16.4.0/24 ip daddr {")
                && line.ends_with("counter drop"))
    );
}

/// No pair, no exception: a subnet-only config keeps `docs/egress-reference.md`'s
/// guard byte for byte, so the run that proved it still describes this text.
#[test]
fn a_config_without_a_pair_keeps_the_reference_guard_unchanged() {
    let subnet = snat(1001, "172.16.4.0", "vrf_labz", "vmbr1.98", "198.51.100.10");
    let rendered = render_subnets(&[subnet]);
    let (destroy, table) = rendered.split_once('\n').expect("rendered text");
    assert_eq!(destroy, "destroy table inet nephos");
    assert_eq!(
        table,
        include_str!("fixtures/one_subnet.nft"),
        "a config without a pair must stay byte-identical"
    );
    assert!(!table.contains("ct state established,related"));
    // The exception needs a pair, not a subnet: one pair and no subnet SNAT
    // still renders it, for that pair's guest only.
    let paired = render_nft(&[NatRule::OneToOne(pair())], &FakeHost::new(discovery())).unwrap();
    assert!(paired.contains(
        "ip saddr 172.16.4.10 ct state established,related ct direction reply counter accept"
    ));
}

#[test]
fn pair_only_rules_are_sorted_and_share_one_vrf_lookup() {
    let first = pair();
    let second = OneToOneNat {
        ip_id: ResourceId::new(),
        public_address: "10.10.40.102".parse().unwrap(),
        private_address: "172.16.4.11".parse().unwrap(),
        ..first.clone()
    };
    let mut rules = [NatRule::OneToOne(second), NatRule::OneToOne(first)];
    let host = FakeHost::new(discovery());
    let text = render_nft(&rules, &host).unwrap();
    assert_eq!(host.calls().len(), 2);
    assert!(text.find("10.10.40.101").unwrap() < text.find("10.10.40.102").unwrap());
    rules.reverse();
    assert_eq!(
        text,
        render_nft(&rules, &FakeHost::new(discovery())).unwrap()
    );
}

#[test]
fn routing_policy_uses_the_live_table_and_the_vni_realm() {
    let rules = [NatRule::OneToOne(pair())];
    let resolved = resolve(&rules, &FakeHost::new(discovery())).unwrap();
    let mut pool = PoolRouting {
        network: "10.10.40.0".parse().unwrap(),
        prefix: 24,
        gateway: "10.10.40.1".parse().unwrap(),
        return_table: 10400,
        vpc_subnets: &["172.16.4.0".parse().unwrap()],
    };
    assert_eq!(
        resolved[0].render_policy(&pool).unwrap(),
        "ip -4 route replace throw 172.16.4.0/24 table 10400
ip -4 route replace 10.10.40.0/24 dev vmbr0.40 scope link table 10400
ip -4 route replace default via 10.10.40.1 dev vmbr0.40 table 10400
ip -4 rule add pref 860 from 172.16.4.10/32 fwmark 0x80000000/0x80000000 lookup 10400 realms 4000
ip -4 rule add pref 801 iif vmbr0.40 to 172.16.4.10/32 prohibit
ip -4 rule add pref 800 iif vmbr0.40 to 172.16.4.10/32 lookup 1001 suppress_prefixlength 0 realms 4000
"
    );
    pool.return_table = 1001;
    assert!(resolved[0].render_policy(&pool).is_err());
    pool.return_table = 10400;
    pool.vpc_subnets = &[];
    assert!(resolved[0].render_policy(&pool).is_err());
}

#[test]
fn invalid_pairs_fail_before_discovery() {
    let first = pair();
    let changed = |second| [NatRule::OneToOne(first.clone()), NatRule::OneToOne(second)];
    let host = FakeHost::new([]);
    let out_of_range = OneToOneNat {
        vrf_id: 65536,
        ..first.clone()
    };
    let duplicate_public = OneToOneNat {
        private_address: "172.16.4.11".parse().unwrap(),
        ..first.clone()
    };
    let duplicate_private = OneToOneNat {
        public_address: "10.10.40.102".parse().unwrap(),
        ..first.clone()
    };
    assert!(render_nft(&[NatRule::OneToOne(out_of_range)], &host).is_err());
    assert!(render_nft(&changed(duplicate_public), &host).is_err());
    assert!(render_nft(&changed(duplicate_private), &host).is_err());
    assert!(host.calls().is_empty());
}

#[test]
fn one_vpc_cannot_use_two_vnis_in_a_batch() {
    let first = pair();
    let second = OneToOneNat {
        ip_id: ResourceId::new(),
        public_address: "10.10.40.102".parse().unwrap(),
        private_address: "172.16.4.11".parse().unwrap(),
        vrf_id: 4001,
        ..first.clone()
    };
    let rules =
        serde_json::to_string(&[NatRule::OneToOne(first), NatRule::OneToOne(second)]).unwrap();
    let links = format!(
        r#"{},
        {{"ifname":"vrfvx_laby","master":"vrfbr_laby","linkinfo":{{"info_kind":"vxlan","info_data":{{"id":4001}}}}}},
        {{"ifname":"vrfbr_laby","master":"vrf_laby","linkinfo":{{"info_kind":"bridge"}}}},
        {{"ifname":"vrf_laby","linkinfo":{{"info_kind":"vrf","info_data":{{"table":1002}}}}}}
        ]"#,
        LINKS.strip_suffix(']').unwrap()
    );
    let (plane, _dir) = nat_plane(
        Some("[]"),
        [
            Ok(ok(&links)),
            Ok(ok("vrf_labz 1001\n")),
            Ok(ok("vrf_laby 1002\n")),
            forwarding_on(),
            Ok(ok("")),
            Ok(ok("")),
        ],
    );
    let error = plane
        .apply(ConfigSection::NatRules, &rules, &empty_config())
        .unwrap_err();
    assert!(error.to_string().contains("VPC bound to different VNIs"));
    assert!(plane.host().calls().is_empty());
}

#[test]
fn pair_vip_cannot_be_the_subnet_snat_source_on_its_pool_interface() {
    let pair = NatRule::OneToOne(pair());
    let separate = snat(1001, "172.16.4.0", "vrf_labz", "vmbr1.98", "10.10.40.101");
    assert!(render_nft(&[separate, pair.clone()], &FakeHost::new(discovery())).is_ok());

    let colliding = snat(1001, "172.16.4.0", "vrf_labz", "vmbr0.40", "10.10.40.101");
    let rules = serde_json::to_string(&[colliding, pair]).unwrap();
    let (plane, _dir) = nat_plane(
        Some("[]"),
        discovery()
            .into_iter()
            .chain([forwarding_on(), Ok(ok("")), Ok(ok(""))]),
    );
    let error = plane
        .apply(ConfigSection::NatRules, &rules, &empty_config())
        .unwrap_err();
    assert!(error.to_string().contains("VIP shared with subnet SNAT"));
    assert!(plane.host().calls().iter().all(|call| call.program == "ip"));
}

#[test]
fn invalid_topology_does_not_replace_the_previous_batch() {
    let rules = serde_json::to_string(&[NatRule::OneToOne(pair())]).unwrap();
    let ambiguous = format!(
        "{}, {{\"ifname\":\"vrfvx_other\",\"linkinfo\":{{\"info_kind\":\"vxlan\",\"info_data\":{{\"id\":4000}}}}}}]",
        LINKS.strip_suffix(']').unwrap()
    );
    let broken = LINKS.replace("\"master\":\"vrfbr_labz\"", "\"master\":\"labw\"");
    let missing = LINKS.replace("\"id\":4000", "\"id\":4001");
    for (links, table, calls) in [
        (ambiguous, "", 1),
        (broken, "", 1),
        (missing, "", 1),
        (LINKS.to_owned(), "vrf_labz 1002\n", 2),
    ] {
        let (plane, dir) = nat_plane(Some("[]"), [Ok(ok(&links)), Ok(ok(table))]);
        let config = empty_config();
        let error = plane
            .apply(ConfigSection::NatRules, &rules, &config)
            .unwrap_err();
        assert!(matches!(error, DataPlaneError::NatPair(_)));
        assert_eq!(plane.host().calls().len(), calls);
        assert!(plane.host().calls().iter().all(|call| call.program == "ip"));
        assert_eq!(
            FileDataPlane::new(dir.path().to_owned())
                .current(ConfigSection::NatRules, &config)
                .unwrap()
                .as_deref(),
            Some("[]")
        );
    }
}

#[test]
fn an_old_subnet_only_table_does_not_satisfy_a_stored_pair_snapshot() {
    let mut config = empty_config();
    config.nat_rules = vec![NatRule::OneToOne(pair())];
    let stored = serde_json::to_string(&config.nat_rules).unwrap();
    let (plane, _dir) = nat_plane(
        Some(&stored),
        [Ok(ok("table inet nephos {\n}\n")), Ok(ok(NFT))]
            .into_iter()
            .chain(discovery()),
    );
    assert_eq!(
        plane.current(ConfigSection::NatRules, &config).unwrap(),
        None
    );
    assert_eq!(
        plane.current(ConfigSection::NatRules, &config).unwrap(),
        Some(stored)
    );
}

#[test]
fn bridge_membership_changes_reconcile_an_unchanged_snapshot() {
    let mut config = empty_config();
    config.nat_rules = vec![
        snat(1001, "172.16.4.0", "vrf_labz", "vmbr0.40", "10.10.40.10"),
        NatRule::OneToOne(pair()),
    ];
    let section = ConfigSection::NatRules;
    let stored = serde_json::to_string(&config.nat_rules).unwrap();
    let links = LINKS
        .replace(
            r#""ifname":"labv","master":"vrf_labz""#,
            r#""ifname":"labv""#,
        )
        .replace(
            r#""ifname":"labw""#,
            r#""ifname":"labw","master":"vrf_labz""#,
        );
    let discovery = || [Ok(ok(&links)), Ok(ok("vrf_labz 1001\n"))];
    let reconciled = NFT.replace("\"labv\"", "\"labw\"");
    let listed = reconciled.replace("\"labw\", \"vrfbr_labz\"", "\"vrfbr_labz\", \"labw\"");
    let (plane, _dir) = nat_plane(
        Some(&stored),
        [Ok(ok(NFT))]
            .into_iter()
            .chain(discovery())
            .chain(discovery())
            .chain([forwarding_on(), Ok(ok("")), Ok(ok("")), Ok(ok(&listed))])
            .chain(discovery()),
    );
    assert_eq!(plane.current(section, &config).unwrap(), None);
    plane.apply(section, &stored, &config).unwrap();
    assert_eq!(plane.current(section, &config).unwrap(), Some(stored));
    assert_eq!(
        plane
            .host()
            .calls()
            .into_iter()
            .filter(|call| call.program == "nft" && call.stdin.is_some())
            .collect::<Vec<_>>(),
        [
            nft_call(&["-c", "-f", "-"], Some(&reconciled)),
            nft_call(&["-f", "-"], Some(&reconciled)),
        ]
    );
}
