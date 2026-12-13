//! Tests for desired host configuration validation.

use super::*;
use crate::version::{PROTOCOL_VERSION, VPC_FIREWALL_VERSION};

/// A deterministic UUID for fixtures; the version bits do not matter to the
/// wire format (it is only ever a string).
fn id(n: u128) -> ResourceId {
    format!("01936f8a-0000-7000-8000-{n:012}")
        .parse()
        .expect("fixture UUID")
}

fn one_to_one() -> OneToOneNat {
    OneToOneNat {
        ip_id: id(1),
        vm_id: id(2),
        vpc_id: id(3),
        public_address: Ipv4Addr::new(10, 10, 40, 101),
        private_address: Ipv4Addr::new(172, 16, 7, 5),
        vrf_id: 7,
        public_interface: "vmbr0.40".to_owned(),
        routing: None,
    }
}

fn keepalived(interface: &str, virtual_router_id: u8) -> KeepalivedInstance {
    KeepalivedInstance {
        name: "vrrp-pool".to_owned(),
        virtual_router_id,
        priority: 100,
        interface: interface.to_owned(),
        virtual_addresses: vec![Ipv4Addr::new(10, 10, 40, 101)],
    }
}

#[test]
fn nat_rule_validation() {
    assert!(NatRule::OneToOne(one_to_one()).validate().is_ok());

    let mut rule = one_to_one();
    rule.public_interface.clear();
    assert!(matches!(
        NatRule::OneToOne(rule).validate(),
        Err(ProtocolError::Empty {
            field: "public_interface"
        })
    ));

    let mut rule = one_to_one();
    rule.vrf_id = 0;
    assert!(matches!(
        NatRule::OneToOne(rule).validate(),
        Err(ProtocolError::OutOfRange {
            field: "vrf_id",
            ..
        })
    ));
}

#[test]
fn keepalived_ranges_and_unique_vrid_per_interface() {
    assert!(keepalived("vmbr0.40", 51).validate().is_ok());

    let mut instance = keepalived("vmbr0.40", 51);
    instance.priority = 0;
    assert!(matches!(
        instance.validate(),
        Err(ProtocolError::OutOfRange {
            field: "priority",
            ..
        })
    ));

    let mut instance = keepalived("vmbr0.40", 51);
    instance.virtual_router_id = 0;
    assert!(matches!(
        instance.validate(),
        Err(ProtocolError::OutOfRange {
            field: "virtual_router_id",
            ..
        })
    ));

    let mut instance = keepalived("vmbr0.40", 51);
    instance.virtual_addresses.clear();
    assert!(matches!(
        instance.validate(),
        Err(ProtocolError::Empty {
            field: "virtual_addresses"
        })
    ));
}

#[test]
fn duplicate_vrid_on_one_interface_is_refused() {
    let config =
        config_with_keepalived(vec![keepalived("vmbr0.40", 51), keepalived("vmbr0.40", 51)]);
    assert!(matches!(
        config.validate(),
        Err(ProtocolError::Duplicate { .. })
    ));

    // The same id on another interface is fine: VRIDs are per interface.
    let config =
        config_with_keepalived(vec![keepalived("vmbr0.40", 51), keepalived("vmbr0.50", 51)]);
    assert!(config.validate().is_ok());
}

#[test]
fn dhcp_reservations_must_not_repeat() {
    let gateway = GatewayConfig {
        gateway_id: id(5),
        vpc_id: id(3),
        ct_vmid: 10_500,
        dns_domain: "example.internal".to_owned(),
        dhcp_mtu: VPC_MTU,
        tunnel: None,
        tailscale: None,
        reservations: vec![reservation(
            "aa:bb:cc:dd:ee:ff",
            Ipv4Addr::new(172, 16, 7, 10),
        )],
    };
    assert!(gateway.validate().is_ok());

    let mut crowded = gateway.clone();
    crowded.reservations.push(reservation(
        "aa:bb:cc:dd:ee:01",
        Ipv4Addr::new(172, 16, 7, 10),
    ));
    assert!(matches!(
        crowded.validate(),
        Err(ProtocolError::Duplicate {
            what: "DHCP reservation address",
            ..
        })
    ));

    let mut crowded = gateway.clone();
    crowded.reservations.push(reservation(
        "AA:BB:CC:DD:EE:FF",
        Ipv4Addr::new(172, 16, 7, 11),
    ));
    assert!(matches!(
        crowded.validate(),
        Err(ProtocolError::Duplicate {
            what: "DHCP reservation MAC",
            ..
        })
    ));
}

#[test]
fn mac_and_mtu_and_interval_are_checked() {
    let mut gateway = GatewayConfig {
        gateway_id: id(5),
        vpc_id: id(3),
        ct_vmid: 10_500,
        dns_domain: "example.internal".to_owned(),
        dhcp_mtu: 0,
        tunnel: None,
        tailscale: None,
        reservations: Vec::new(),
    };
    assert!(matches!(
        gateway.validate(),
        Err(ProtocolError::OutOfRange { field: "mtu", .. })
    ));
    gateway.dhcp_mtu = VPC_MTU;

    gateway
        .reservations
        .push(reservation("not-a-mac", Ipv4Addr::new(172, 16, 7, 10)));
    assert!(matches!(
        gateway.validate(),
        Err(ProtocolError::Invalid {
            field: "mac_address",
            ..
        })
    ));

    let probe = ArpProbeTarget {
        ip_id: id(1),
        address: Ipv4Addr::new(10, 10, 40, 101),
        interface: String::new(),
        interval_seconds: 0,
    };
    assert!(matches!(probe.validate(), Err(ProtocolError::Empty { .. })));
}

#[test]
fn pair_routing_requires_protocol_1_2() {
    let mut config = config_with_keepalived(Vec::new());
    config.protocol_version = VPC_FIREWALL_VERSION;
    let mut pair = one_to_one();
    config.nat_rules = vec![NatRule::OneToOne(pair.clone())];
    config
        .validate()
        .expect("legacy config can omit pair routing");

    pair.routing = Some(OneToOneRouting {
        pool_subnet: "10.10.40.0/24".parse().expect("pool subnet"),
        pool_gateway: Ipv4Addr::new(10, 10, 40, 1),
        vpc_subnets: vec![Ipv4Addr::new(172, 16, 7, 0)],
    });
    config.nat_rules = vec![NatRule::OneToOne(pair)];
    assert_eq!(
        config.validate(),
        Err(ProtocolError::Inconsistent(
            "1:1 NAT routing requires protocol 1.2 or later"
        ))
    );

    config.protocol_version = PAIR_ROUTING_VERSION;
    config.validate().expect("1.2 supports pair routing");
    let bytes = serde_json::to_vec(&config).expect("serialize config");
    let decoded: DesiredHostConfig =
        crate::decode(&bytes, PROTOCOL_VERSION).expect("decode config");
    assert_eq!(decoded, config);
    assert_eq!(
        decoded.check_supported_by(VPC_FIREWALL_VERSION),
        Err(ProtocolError::UnsupportedVersion {
            needed: PAIR_ROUTING_VERSION,
            supported: VPC_FIREWALL_VERSION,
        })
    );
}

#[test]
fn the_agent_refuses_a_config_that_asks_for_a_newer_minor() {
    let mut config = config_with_keepalived(Vec::new());
    config.protocol_version = ProtocolVersion::new(1, 3);

    assert!(matches!(
        config.check_supported_by(PROTOCOL_VERSION),
        Err(ProtocolError::UnsupportedVersion { .. })
    ));
    // Same version, or a newer agent, is fine, and says how compatible it is.
    assert_eq!(
        config.check_supported_by(ProtocolVersion::new(1, 3)),
        Ok(Compatibility::Exact)
    );
    assert_eq!(
        config.check_supported_by(ProtocolVersion::new(1, 4)),
        Ok(Compatibility::PeerOlder)
    );
    // An agent older than the config refuses it.
    assert!(matches!(
        config.check_supported_by(ProtocolVersion::new(1, 2)),
        Err(ProtocolError::UnsupportedVersion { .. })
    ));
    // A different major is never interpreted.
    assert!(matches!(
        config.check_supported_by(ProtocolVersion::new(2, 0)),
        Err(ProtocolError::MajorMismatch { .. })
    ));
}

fn reservation(mac: &str, address: Ipv4Addr) -> DhcpReservation {
    DhcpReservation {
        vm_id: id(6),
        mac_address: mac.to_owned(),
        address,
        hostname: "web-1".to_owned(),
    }
}

fn config_with_keepalived(instances: Vec<KeepalivedInstance>) -> DesiredHostConfig {
    DesiredHostConfig {
        protocol_version: PROTOCOL_VERSION,
        host_id: id(7),
        version: 3,
        nat_rules: Vec::new(),
        vrf_routes: Vec::new(),
        keepalived_instances: instances,
        gateways: Vec::new(),
        arp_probes: Vec::new(),
        vpc_firewalls: Some(Vec::new()),
        agent_release: None,
    }
}

#[test]
fn snat_vrf_device_is_validated_when_decoding_and_before_apply() {
    let valid = EgressSnat {
        vpc_id: id(3),
        subnet_id: id(4),
        subnet: Ipv4Addr::new(172, 16, 7, 0),
        vrf_id: 7,
        vrf_device: "vRf_12345678-.a".to_owned(),
        source_address: IpAddr::V4(Ipv4Addr::new(198, 51, 100, 10)),
        egress_interface: "vmbr1.98".to_owned(),
    };
    let mut wire = serde_json::to_value(&valid).unwrap();
    assert_eq!(
        serde_json::from_value::<EgressSnat>(wire.clone()).unwrap(),
        valid
    );
    for name in [
        "vRf_12345678-.ab",
        "-option",
        "vrf lab",
        "vrf/other",
        "vrf\tname",
        "vrf_é",
        ".",
        "..",
    ] {
        wire["vrf_device"] = serde_json::json!(name);
        let error = serde_json::from_value::<EgressSnat>(wire.clone()).unwrap_err();
        assert!(
            error.to_string().contains("vrf_device"),
            "{name:?}: {error}"
        );
        let rule = EgressSnat {
            vrf_device: name.to_owned(),
            ..valid.clone()
        };
        assert!(matches!(
            rule.validate(),
            Err(ProtocolError::Invalid {
                field: "vrf_device",
                ..
            })
        ));
    }
    wire.as_object_mut().unwrap().remove("vrf_device");
    assert!(
        serde_json::from_value::<EgressSnat>(wire)
            .unwrap()
            .vrf_device
            .is_empty()
    );
}
