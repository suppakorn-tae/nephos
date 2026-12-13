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
        [Ok(ok("table inet nephos {\n}\n")), Ok(ok(NFT))],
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
