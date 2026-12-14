//! Wire-format tests: the exact JSON of every message, round trips, and the
//! compatibility rule in practice.
//!
//! There is no JSON-Schema crate in this workspace, so instead of generating a
//! schema these tests pin the exact JSON each message produces (field names,
//! order and value shapes are the contract), prove every message round-trips,
//! and prove the compatibility rule the crate documents — starting from raw
//! bytes, exactly as the panel and the agent receive them: unknown fields are
//! ignored, report-side enum values a newer peer added still decode, a newer
//! minor config decodes but is refused for apply, and a different major or a
//! missing version envelope is refused before anything else is read.

use std::net::{IpAddr, Ipv4Addr};

use nephos_core::ResourceId;
use nephos_proto::*;
use serde::Serialize;
use serde::de::DeserializeOwned;

/// A deterministic UUID for fixtures; only its textual form matters on the wire.
fn id(n: u128) -> ResourceId {
    format!("01936f8a-0000-7000-8000-{n:012}")
        .parse()
        .expect("fixture UUID")
}

fn json_of<T: Serialize>(value: &T) -> String {
    serde_json::to_string_pretty(value).expect("serialize")
}

/// The full config: every section non-empty, both NAT shapes, IPv4 and IPv6
/// source addresses, an optional field present.
fn config() -> DesiredHostConfig {
    DesiredHostConfig {
        protocol_version: PROTOCOL_VERSION,
        host_id: id(1),
        version: 7,
        nat_rules: vec![
            NatRule::OneToOne(OneToOneNat {
                ip_id: id(2),
                vm_id: id(3),
                vpc_id: id(4),
                public_address: Ipv4Addr::new(10, 10, 40, 101),
                private_address: Ipv4Addr::new(172, 16, 7, 5),
                vrf_id: 7,
                public_interface: "vmbr0.40".to_owned(),
                routing: None,
            }),
            NatRule::EgressSnat(EgressSnat {
                vpc_id: id(4),
                subnet_id: id(5),
                subnet: Ipv4Addr::new(172, 16, 7, 0),
                vrf_id: 7,
                vrf_device: "vrf_labz".to_owned(),
                source_address: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2)),
                egress_interface: "vmbr0.98".to_owned(),
            }),
        ],
        vrf_routes: vec![VrfEgressRoute {
            vpc_id: id(4),
            vrf_id: 7,
            default_via: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)),
            source_address: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2)),
            egress_interface: "vmbr0.98".to_owned(),
            mtu: VPC_MTU,
        }],
        keepalived_instances: vec![KeepalivedInstance {
            name: "vrrp-pool".to_owned(),
            virtual_router_id: 51,
            priority: 100,
            interface: "vmbr0.40".to_owned(),
            virtual_addresses: vec![
                Ipv4Addr::new(10, 10, 40, 101),
                Ipv4Addr::new(10, 10, 40, 102),
            ],
        }],
        gateways: vec![GatewayConfig {
            gateway_id: id(6),
            vpc_id: id(4),
            ct_vmid: 10_500,
            dns_domain: "vpc-7.internal".to_owned(),
            dhcp_mtu: VPC_MTU,
            tunnel: None,
            tailscale: None,
            reservations: vec![DhcpReservation {
                vm_id: id(3),
                mac_address: "aa:bb:cc:dd:ee:ff".to_owned(),
                address: Ipv4Addr::new(172, 16, 7, 5),
                hostname: "web-1".to_owned(),
            }],
        }],
        arp_probes: vec![ArpProbeTarget {
            ip_id: id(2),
            address: Ipv4Addr::new(10, 10, 40, 101),
            interface: "vmbr0.40".to_owned(),
            interval_seconds: 3,
        }],
        vpc_firewalls: Some(Vec::new()),
        addon_snippets: Vec::new(),
        agent_release: None,
    }
}

fn report() -> AgentReport {
    AgentReport {
        protocol_version: PROTOCOL_VERSION,
        host_id: id(1),
        agent_version: "0.0.0".to_owned(),
        applied_version: 7,
        outcome: ApplyOutcome::PartiallyApplied,
        refused_version: None,
        messages: vec![ApplyMessage {
            section: ConfigSection::Gateways,
            severity: Severity::Error,
            resource_id: Some(id(6)),
            message: "dnsmasq did not start".to_owned(),
        }],
        keepalived: vec![KeepalivedState {
            instance: "vrrp-pool".to_owned(),
            state: VrrpState::Master,
            held_addresses: vec![Ipv4Addr::new(10, 10, 40, 101)],
        }],
        arp_probes: vec![ArpProbeResult {
            ip_id: id(2),
            address: Ipv4Addr::new(10, 10, 40, 101),
            interface: "vmbr0.40".to_owned(),
            conflict: false,
            answered_by: None,
        }],
        applied_addon_snippets: Vec::new(),
        gateways: vec![GatewayHealth {
            gateway_id: id(6),
            vpc_id: id(4),
            healthy: false,
            detail: Some("dnsmasq is not answering".to_owned()),
        }],
    }
}

fn enrolment_request() -> EnrolmentRequest {
    EnrolmentRequest {
        protocol_version: PROTOCOL_VERSION,
        token: "nephos-join-example".to_owned(),
        hostname: "node-1".to_owned(),
        pve_node: "node-1".to_owned(),
        agent_version: "0.0.0".to_owned(),
        certificate_signing_request_pem:
            "-----BEGIN CERTIFICATE REQUEST-----\n...\n-----END CERTIFICATE REQUEST-----\n"
                .to_owned(),
    }
}

fn enrolment_response() -> EnrolmentResponse {
    EnrolmentResponse {
        protocol_version: PROTOCOL_VERSION,
        panel_url: "https://cloud.example.com".to_owned(),
        host_id: Some(id(3)),
        client_certificate_pem: "-----BEGIN CERTIFICATE-----\n...\n-----END CERTIFICATE-----\n"
            .to_owned(),
        ca_certificate_pem: "-----BEGIN CERTIFICATE-----\n...\n-----END CERTIFICATE-----\n"
            .to_owned(),
    }
}

fn rejected_report() -> AgentReport {
    AgentReport {
        protocol_version: PROTOCOL_VERSION,
        host_id: id(1),
        agent_version: "0.0.0".to_owned(),
        applied_version: 6,
        outcome: ApplyOutcome::Rejected,
        refused_version: Some(8),
        messages: vec![ApplyMessage {
            section: ConfigSection::Protocol,
            severity: Severity::Error,
            resource_id: None,
            message: "config version 8 needs protocol 1.2, this agent supports 1.0".to_owned(),
        }],
        keepalived: vec![KeepalivedState {
            instance: "vrrp-pool".to_owned(),
            state: VrrpState::Master,
            held_addresses: vec![Ipv4Addr::new(10, 10, 40, 101)],
        }],
        arp_probes: vec![ArpProbeResult {
            ip_id: id(2),
            address: Ipv4Addr::new(10, 10, 40, 101),
            interface: "vmbr0.40".to_owned(),
            conflict: false,
            answered_by: None,
        }],
        applied_addon_snippets: Vec::new(),
        gateways: vec![GatewayHealth {
            gateway_id: id(6),
            vpc_id: id(4),
            healthy: false,
            detail: Some("dnsmasq is not answering".to_owned()),
        }],
    }
}

const ENROLMENT_REQUEST_JSON: &str = r#"{
  "protocol_version": {
    "major": 1,
    "minor": 3
  },
  "token": "nephos-join-example",
  "hostname": "node-1",
  "pve_node": "node-1",
  "agent_version": "0.0.0",
  "certificate_signing_request_pem": "-----BEGIN CERTIFICATE REQUEST-----\n...\n-----END CERTIFICATE REQUEST-----\n"
}"#;

const ENROLMENT_RESPONSE_JSON: &str = r#"{
  "protocol_version": {
    "major": 1,
    "minor": 3
  },
  "panel_url": "https://cloud.example.com",
  "host_id": "01936f8a-0000-7000-8000-000000000003",
  "client_certificate_pem": "-----BEGIN CERTIFICATE-----\n...\n-----END CERTIFICATE-----\n",
  "ca_certificate_pem": "-----BEGIN CERTIFICATE-----\n...\n-----END CERTIFICATE-----\n"
}"#;

const CONFIG_JSON: &str = r#"{
  "protocol_version": {
    "major": 1,
    "minor": 3
  },
  "host_id": "01936f8a-0000-7000-8000-000000000001",
  "version": 7,
  "nat_rules": [
    {
      "type": "one_to_one",
      "ip_id": "01936f8a-0000-7000-8000-000000000002",
      "vm_id": "01936f8a-0000-7000-8000-000000000003",
      "vpc_id": "01936f8a-0000-7000-8000-000000000004",
      "public_address": "10.10.40.101",
      "private_address": "172.16.7.5",
      "vrf_id": 7,
      "public_interface": "vmbr0.40"
    },
    {
      "type": "egress_snat",
      "vpc_id": "01936f8a-0000-7000-8000-000000000004",
      "subnet_id": "01936f8a-0000-7000-8000-000000000005",
      "subnet": "172.16.7.0",
      "vrf_id": 7,
      "vrf_device": "vrf_labz",
      "source_address": "192.0.2.2",
      "egress_interface": "vmbr0.98"
    }
  ],
  "vrf_routes": [
    {
      "vpc_id": "01936f8a-0000-7000-8000-000000000004",
      "vrf_id": 7,
      "default_via": "192.0.2.1",
      "source_address": "192.0.2.2",
      "egress_interface": "vmbr0.98",
      "mtu": 1450
    }
  ],
  "keepalived_instances": [
    {
      "name": "vrrp-pool",
      "virtual_router_id": 51,
      "priority": 100,
      "interface": "vmbr0.40",
      "virtual_addresses": [
        "10.10.40.101",
        "10.10.40.102"
      ]
    }
  ],
  "gateways": [
    {
      "gateway_id": "01936f8a-0000-7000-8000-000000000006",
      "vpc_id": "01936f8a-0000-7000-8000-000000000004",
      "ct_vmid": 10500,
      "dns_domain": "vpc-7.internal",
      "dhcp_mtu": 1450,
      "reservations": [
        {
          "vm_id": "01936f8a-0000-7000-8000-000000000003",
          "mac_address": "aa:bb:cc:dd:ee:ff",
          "address": "172.16.7.5",
          "hostname": "web-1"
        }
      ]
    }
  ],
  "arp_probes": [
    {
      "ip_id": "01936f8a-0000-7000-8000-000000000002",
      "address": "10.10.40.101",
      "interface": "vmbr0.40",
      "interval_seconds": 3
    }
  ],
  "vpc_firewalls": []
}"#;

const REPORT_JSON: &str = r#"{
  "protocol_version": {
    "major": 1,
    "minor": 3
  },
  "host_id": "01936f8a-0000-7000-8000-000000000001",
  "agent_version": "0.0.0",
  "applied_version": 7,
  "outcome": "partially_applied",
  "refused_version": null,
  "messages": [
    {
      "section": "gateways",
      "severity": "error",
      "resource_id": "01936f8a-0000-7000-8000-000000000006",
      "message": "dnsmasq did not start"
    }
  ],
  "keepalived": [
    {
      "instance": "vrrp-pool",
      "state": "MASTER",
      "held_addresses": [
        "10.10.40.101"
      ]
    }
  ],
  "arp_probes": [
    {
      "ip_id": "01936f8a-0000-7000-8000-000000000002",
      "address": "10.10.40.101",
      "interface": "vmbr0.40",
      "conflict": false,
      "answered_by": null
    }
  ],
  "gateways": [
    {
      "gateway_id": "01936f8a-0000-7000-8000-000000000006",
      "vpc_id": "01936f8a-0000-7000-8000-000000000004",
      "healthy": false,
      "detail": "dnsmasq is not answering"
    }
  ]
}"#;

const REJECTED_REPORT_JSON: &str = r#"{
  "protocol_version": {
    "major": 1,
    "minor": 3
  },
  "host_id": "01936f8a-0000-7000-8000-000000000001",
  "agent_version": "0.0.0",
  "applied_version": 6,
  "outcome": "rejected",
  "refused_version": 8,
  "messages": [
    {
      "section": "protocol",
      "severity": "error",
      "resource_id": null,
      "message": "config version 8 needs protocol 1.2, this agent supports 1.0"
    }
  ],
  "keepalived": [
    {
      "instance": "vrrp-pool",
      "state": "MASTER",
      "held_addresses": [
        "10.10.40.101"
      ]
    }
  ],
  "arp_probes": [
    {
      "ip_id": "01936f8a-0000-7000-8000-000000000002",
      "address": "10.10.40.101",
      "interface": "vmbr0.40",
      "conflict": false,
      "answered_by": null
    }
  ],
  "gateways": [
    {
      "gateway_id": "01936f8a-0000-7000-8000-000000000006",
      "vpc_id": "01936f8a-0000-7000-8000-000000000004",
      "healthy": false,
      "detail": "dnsmasq is not answering"
    }
  ]
}"#;

const MESSAGE_REJECTED_JSON: &str = r#"{
  "protocol_version": {
    "major": 1,
    "minor": 3
  },
  "received_version": {
    "major": 2,
    "minor": 0
  },
  "reason": "unknown_major",
  "detail": "this panel speaks protocol 1.3"
}"#;

/// Wraps a pinned-JSON test: the fixture serializes to exactly `expected`, and
/// the fixture also validates.
fn assert_pinned<T>(fixture: &T, expected: &str, name: &str)
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    assert_eq!(json_of(fixture), expected, "{name}: wire format changed");

    let decoded: T = serde_json::from_str(expected).expect("pinned JSON decodes");
    assert_eq!(&decoded, fixture, "{name}: round trip changed the value");
}

#[test]
fn enrolment_request_wire_format_is_stable() {
    let request = enrolment_request();
    request.validate().expect("valid");
    assert_pinned(&request, ENROLMENT_REQUEST_JSON, "EnrolmentRequest");
}

#[test]
fn enrolment_response_wire_format_is_stable() {
    let response = enrolment_response();
    response.validate().expect("valid");
    assert_pinned(&response, ENROLMENT_RESPONSE_JSON, "EnrolmentResponse");
}

#[test]
fn desired_host_config_wire_format_is_stable() {
    let config = config();
    config.validate().expect("valid config");
    config
        .check_supported_by(PROTOCOL_VERSION)
        .expect("this build's own config");
    assert_pinned(&config, CONFIG_JSON, "DesiredHostConfig");
}

#[test]
fn egress_snat_requires_a_slash_24_subnet() {
    let rule = EgressSnat {
        vpc_id: id(3),
        subnet_id: id(4),
        subnet: Ipv4Addr::new(172, 16, 7, 5),
        vrf_id: 7,
        source_address: IpAddr::V4(Ipv4Addr::new(10, 10, 40, 1)),
        egress_interface: "vmbr0.98".to_owned(),
        vrf_device: String::new(),
    };
    assert!(matches!(
        NatRule::EgressSnat(rule).validate(),
        Err(ProtocolError::NotSubnet {
            field: "subnet",
            ..
        })
    ));
}

#[test]
fn egress_snat_vrf_device_round_trips() {
    // `vrf_device` is optional on the wire (rule 2): a set value survives
    // serialize → deserialize unchanged, and a payload from a panel that does
    // not send it decodes with the empty default.
    let rule = EgressSnat {
        vpc_id: id(4),
        subnet_id: id(5),
        subnet: Ipv4Addr::new(172, 16, 7, 0),
        vrf_id: 1001,
        source_address: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2)),
        egress_interface: "vmbr0.98".to_owned(),
        vrf_device: "vrf_labz".to_owned(),
    };
    NatRule::EgressSnat(rule.clone())
        .validate()
        .expect("valid rule");

    let decoded: EgressSnat = serde_json::from_str(&json_of(&rule)).expect("round trip");
    assert_eq!(decoded, rule);
    assert_eq!(decoded.vrf_device, "vrf_labz");

    let mut value = serde_json::to_value(&rule).expect("serialize");
    value.as_object_mut().expect("object").remove("vrf_device");
    let decoded: EgressSnat = serde_json::from_value(value).expect("older payload decodes");
    assert_eq!(decoded.vrf_device, "");
    assert_eq!(decoded.subnet, rule.subnet);
}

#[test]
fn agent_report_wire_format_is_stable() {
    let report = report();
    report.validate().expect("valid report");
    assert_pinned(&report, REPORT_JSON, "AgentReport");
}

#[test]
fn rejected_agent_report_wire_format_is_stable() {
    let report = rejected_report();
    report.validate().expect("valid rejected report");
    assert_pinned(&report, REJECTED_REPORT_JSON, "AgentReport (rejected)");
}

#[test]
fn message_rejected_wire_format_is_stable() {
    let rejected = MessageRejected {
        protocol_version: PROTOCOL_VERSION,
        received_version: ProtocolVersion::new(2, 0),
        reason: RejectReason::UnknownMajor,
        detail: "this panel speaks protocol 1.3".to_owned(),
    };
    rejected.validate().expect("valid rejection");
    assert_pinned(&rejected, MESSAGE_REJECTED_JSON, "MessageRejected");
}

#[test]
fn unknown_fields_from_a_newer_peer_are_ignored() {
    // Rule 2: a minor bump may add fields, so a newer panel's config must still
    // decode here — including fields nested inside a rule and a gateway.
    let mut value: serde_json::Value = serde_json::from_str(CONFIG_JSON).expect("JSON");
    value["protocol_version"]["minor"] = 4.into();
    value["firewall_rules"] = serde_json::json!([{ "action": "accept" }]);
    value["nat_rules"][0]["conntrack_zone"] = 17.into();
    value["gateways"][0]["future_gateway_field"] = serde_json::json!({ "value": "future" });

    let decoded: DesiredHostConfig = serde_json::from_value(value).expect("forward compatible");
    let mut expected = config();
    expected.protocol_version = ProtocolVersion::new(1, 4);
    assert_eq!(decoded, expected);
}

#[test]
fn unknown_fields_in_a_newer_report_are_ignored() {
    let mut value: serde_json::Value = serde_json::from_str(REPORT_JSON).expect("JSON");
    value["protocol_version"]["minor"] = 4.into();
    value["gateways"][0]["cloudflared"] = serde_json::json!({ "healthy": true });

    let decoded: AgentReport = serde_json::from_value(value).expect("forward compatible");
    let mut expected = report();
    expected.protocol_version = ProtocolVersion::new(1, 4);
    assert_eq!(decoded, expected);
}

#[test]
fn a_newer_minor_config_decodes_but_is_not_applied() {
    // Rule 3: decoding is not permission to act. An agent refuses config written
    // in a minor it does not implement, and reports both versions.
    let mut value: serde_json::Value = serde_json::from_str(CONFIG_JSON).expect("JSON");
    value["protocol_version"]["minor"] = 4.into();
    let body = serde_json::to_vec(&value).expect("bytes");

    let config: DesiredHostConfig = decode(&body, PROTOCOL_VERSION).expect("decodes");
    assert_eq!(config.protocol_version, ProtocolVersion::new(1, 4));

    let error = config
        .check_supported_by(PROTOCOL_VERSION)
        .expect_err("must be refused");
    assert_eq!(
        error,
        ProtocolError::UnsupportedVersion {
            needed: ProtocolVersion::new(1, 4),
            supported: PROTOCOL_VERSION,
        }
    );

    // An agent at the config's minor, or ahead of it, applies the config; one
    // behind it does not.
    assert_eq!(
        config.check_supported_by(ProtocolVersion::new(1, 4)),
        Ok(Compatibility::Exact)
    );
    assert_eq!(
        config.check_supported_by(ProtocolVersion::new(1, 5)),
        Ok(Compatibility::PeerOlder)
    );
    assert!(
        config
            .check_supported_by(ProtocolVersion::new(1, 3))
            .is_err()
    );
}

#[test]
fn a_newer_minor_report_with_unknown_values_still_decodes() {
    // Rule 2, report side: a newer agent may add enum values. The report must
    // decode and keep every fact this build knows, instead of being lost whole.
    let mut value: serde_json::Value = serde_json::from_str(REPORT_JSON).expect("JSON");
    value["protocol_version"]["minor"] = 4.into();
    value["outcome"] = "deferred".into();
    value["messages"][0]["section"] = "firewall".into();
    value["messages"][0]["severity"] = "critical".into();
    value["keepalived"][0]["state"] = "INIT".into();
    let body = serde_json::to_vec(&value).expect("bytes");

    let report: AgentReport = decode(&body, PROTOCOL_VERSION).expect("forward compatible");

    // The values this build does not know are marked Unknown, never guessed.
    assert_eq!(report.outcome, ApplyOutcome::Unknown);
    assert_eq!(report.messages[0].section, ConfigSection::Unknown);
    assert_eq!(report.messages[0].severity, Severity::Unknown);
    assert_eq!(report.keepalived[0].state, VrrpState::Unknown);
    // Everything this build does know is still there.
    assert_eq!(report.applied_version, 7);
    assert_eq!(report.keepalived[0].instance, "vrrp-pool");
    assert_eq!(report.keepalived[0].held_addresses.len(), 1);
    assert_eq!(report.arp_probes[0].address.to_string(), "10.10.40.101");
    assert_eq!(report.gateways[0].gateway_id, id(6));
    assert_eq!(report.messages[0].message, "dnsmasq did not start");

    report.validate().expect("a newer-minor report is valid");
    assert_eq!(
        report.check_supported_by(PROTOCOL_VERSION),
        Ok(Compatibility::PeerNewer)
    );
}

#[test]
fn a_different_major_is_refused_before_decoding() {
    // Rule 1: the body is not even decoded; the answer names the unknown major.
    let body = br#"{
      "protocol_version": { "major": 2, "minor": 0 },
      "host_id": "01936f8a-0000-7000-8000-000000000001",
      "agent_version": "0.0.0", "applied_version": 7, "outcome": "applied",
      "refused_version": null, "messages": [], "keepalived": [],
      "arp_probes": [], "gateways": []
    }"#;

    let rejected = decode::<AgentReport>(body, PROTOCOL_VERSION).expect_err("unknown major");
    assert_eq!(rejected.reason, RejectReason::UnknownMajor);
    assert_eq!(rejected.received_version, ProtocolVersion::new(2, 0));
    assert_eq!(rejected.protocol_version, PROTOCOL_VERSION);
    rejected.validate().expect("a valid rejection");

    // The same for the config direction.
    let rejected = decode::<DesiredHostConfig>(body, PROTOCOL_VERSION).expect_err("unknown major");
    assert_eq!(rejected.reason, RejectReason::UnknownMajor);
}

#[test]
fn a_body_without_a_version_envelope_is_malformed() {
    // Rule 4: nothing can be classified without an envelope, so say "malformed"
    // and report ProtocolVersion::UNKNOWN rather than inventing a version.
    let bodies: [&[u8]; 5] = [
        br#"{"host_id": "01936f8a-0000-7000-8000-000000000001"}"#,
        br#"{"protocol_version": {"major": 1}}"#,
        br#"{"protocol_version": "1.0"}"#,
        br#"not json at all"#,
        br#"[]"#,
    ];
    for body in bodies {
        let rejected = decode::<AgentReport>(body, PROTOCOL_VERSION).expect_err("cannot decode");
        assert_eq!(rejected.reason, RejectReason::Malformed);
        assert_eq!(rejected.received_version, ProtocolVersion::UNKNOWN);
        rejected.validate().expect("a valid rejection");
        assert!(peek_protocol_version(body).is_err());
    }
}

#[test]
fn a_rule_kind_this_build_does_not_know_is_refused_not_guessed() {
    // Rule 2/4, config side: a new NatRule kind is not degradable — an agent must
    // not skip a rule it cannot apply, so the whole config is refused.
    let mut value: serde_json::Value = serde_json::from_str(CONFIG_JSON).expect("JSON");
    let newer = ProtocolVersion::new(PROTOCOL_VERSION.major, PROTOCOL_VERSION.minor + 1);
    value["protocol_version"]["minor"] = newer.minor.into();
    value["nat_rules"][0]["type"] = "port_forward".into();
    let body = serde_json::to_vec(&value).expect("bytes");

    let rejected = decode::<DesiredHostConfig>(&body, PROTOCOL_VERSION).expect_err("refused");
    assert_eq!(rejected.reason, RejectReason::UnsupportedMinor);
    assert_eq!(rejected.received_version, newer);
    rejected.validate().expect("a valid rejection");

    // The same breakage in a minor this build implements is malformed, not "new".
    let mut value: serde_json::Value = serde_json::from_str(CONFIG_JSON).expect("JSON");
    value["nat_rules"][0]["type"] = "port_forward".into();
    let body = serde_json::to_vec(&value).expect("bytes");
    let rejected = decode::<DesiredHostConfig>(&body, PROTOCOL_VERSION).expect_err("refused");
    assert_eq!(rejected.reason, RejectReason::Malformed);
}

#[test]
fn a_missing_required_field_is_a_decode_error() {
    // Never "empty": an absent section must not be read as "delete everything".
    let mut value: serde_json::Value = serde_json::from_str(CONFIG_JSON).expect("JSON");
    value
        .as_object_mut()
        .expect("object")
        .remove("keepalived_instances");
    let body = serde_json::to_vec(&value).expect("bytes");
    let rejected = decode::<DesiredHostConfig>(&body, PROTOCOL_VERSION).expect_err("refused");
    assert_eq!(rejected.reason, RejectReason::Malformed);

    let mut report: serde_json::Value = serde_json::from_str(REJECTED_REPORT_JSON).expect("JSON");
    report.as_object_mut().expect("object").remove("outcome");
    let body = serde_json::to_vec(&report).expect("bytes");
    assert!(decode::<AgentReport>(&body, PROTOCOL_VERSION).is_err());
}

/// The string wire value of a unit enum variant.
fn wire_value<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value).expect("serialize") {
        serde_json::Value::String(text) => text,
        other => panic!("expected a string wire value, got {other}"),
    }
}

#[test]
fn every_enum_variant_has_a_stable_wire_value() {
    // `Unknown` is receive-only: it is what a *newer* peer's value decodes to, so
    // its wire value documents what a buggy sender would emit. Everything else is
    // a real value either side may send.
    for (reason, wire) in [
        (RejectReason::UnknownMajor, "unknown_major"),
        (RejectReason::UnsupportedMinor, "unsupported_minor"),
        (RejectReason::Malformed, "malformed"),
        (RejectReason::Unknown, "unknown"),
    ] {
        assert_eq!(wire_value(&reason), wire, "RejectReason");
    }

    for (outcome, wire) in [
        (ApplyOutcome::Applied, "applied"),
        (ApplyOutcome::PartiallyApplied, "partially_applied"),
        (ApplyOutcome::Rejected, "rejected"),
        (ApplyOutcome::Unknown, "unknown"),
    ] {
        assert_eq!(wire_value(&outcome), wire, "ApplyOutcome");
    }

    for (severity, wire) in [
        (Severity::Error, "error"),
        (Severity::Warning, "warning"),
        (Severity::Unknown, "unknown"),
    ] {
        assert_eq!(wire_value(&severity), wire, "Severity");
    }

    for (state, wire) in [
        (VrrpState::Master, "MASTER"),
        (VrrpState::Backup, "BACKUP"),
        (VrrpState::Fault, "FAULT"),
        (VrrpState::Unknown, "UNKNOWN"),
    ] {
        assert_eq!(wire_value(&state), wire, "VrrpState");
    }

    for (section, wire) in [
        (ConfigSection::Protocol, "protocol"),
        (ConfigSection::NatRules, "nat_rules"),
        (ConfigSection::VrfRoutes, "vrf_routes"),
        (ConfigSection::Keepalived, "keepalived"),
        (ConfigSection::Gateways, "gateways"),
        (ConfigSection::ArpProbes, "arp_probes"),
        (ConfigSection::VpcFirewalls, "vpc_firewalls"),
        (ConfigSection::AddonSnippets, "addon_snippets"),
        (ConfigSection::Unknown, "unknown"),
    ] {
        assert_eq!(wire_value(&section), wire, "ConfigSection");
    }

    // The two NatRule shapes are tagged by `type`.
    let config = config();
    for (rule, wire) in [
        (&config.nat_rules[0], "one_to_one"),
        (&config.nat_rules[1], "egress_snat"),
    ] {
        let value = serde_json::to_value(rule).expect("serialize");
        assert_eq!(value["type"], wire, "NatRule tag");
    }
}

#[test]
fn decode_reports_the_versions_it_saw() {
    let body = serde_json::to_vec(&report()).expect("bytes");
    let config_body = serde_json::to_vec(&config()).expect("bytes");

    assert_eq!(
        peek_protocol_version(&body).expect("envelope"),
        PROTOCOL_VERSION
    );
    assert_eq!(
        peek_protocol_version(&config_body).expect("envelope"),
        PROTOCOL_VERSION
    );

    // The full receive path accepts both of this build's own messages.
    let report: AgentReport = decode(&body, PROTOCOL_VERSION).expect("report");
    assert_eq!(report, self::report());
    let config: DesiredHostConfig = decode(&config_body, PROTOCOL_VERSION).expect("config");
    assert_eq!(config, self::config());
}
