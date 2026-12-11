//! Compatibility tests for agent release metadata in host configurations.

use nephos_core::ResourceId;
use nephos_proto::{
    ArpProbeTarget, DesiredHostConfig, GatewayConfig, KeepalivedInstance, NatRule,
    PROTOCOL_VERSION, ProtocolVersion, VrfEgressRoute, config::AgentRelease, decode,
};
use serde::{Deserialize, Serialize};

// The complete config shape compiled into agents before agent_release existed.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PreviousConfig {
    protocol_version: ProtocolVersion,
    host_id: ResourceId,
    version: u64,
    nat_rules: Vec<NatRule>,
    vrf_routes: Vec<VrfEgressRoute>,
    keepalived_instances: Vec<KeepalivedInstance>,
    gateways: Vec<GatewayConfig>,
    arp_probes: Vec<ArpProbeTarget>,
}

const OLD_JSON: &str = r#"{
    "protocol_version": {"major": 1, "minor": 0},
    "host_id": "01936f8a-0000-7000-8000-000000000001",
    "version": 7, "nat_rules": [], "vrf_routes": [],
    "keepalived_instances": [], "gateways": [], "arp_probes": []
}"#;

#[test]
fn old_and_new_configs_round_trip_and_old_agents_ignore_release() {
    let previous: PreviousConfig = serde_json::from_str(OLD_JSON).unwrap();
    let mut config: DesiredHostConfig = decode(OLD_JSON.as_bytes(), PROTOCOL_VERSION).unwrap();
    assert_eq!(config.agent_release, None);
    let without = serde_json::to_vec(&config).unwrap();
    assert_eq!(
        decode::<DesiredHostConfig>(&without, PROTOCOL_VERSION).unwrap(),
        config
    );
    assert_eq!(
        serde_json::from_slice::<PreviousConfig>(&without).unwrap(),
        previous
    );

    config.agent_release = Some(AgentRelease {
        version: "1.2.3".into(),
        sha256: "a".repeat(64),
        minisig: "signature".into(),
    });
    let with = serde_json::to_vec(&config).unwrap();
    assert_eq!(
        decode::<DesiredHostConfig>(&with, PROTOCOL_VERSION).unwrap(),
        config
    );
    assert_eq!(
        decode::<PreviousConfig>(&with, PROTOCOL_VERSION).unwrap(),
        previous
    );
    config.check_supported_by(PROTOCOL_VERSION).unwrap();
}

#[test]
fn incomplete_release_metadata_is_rejected() {
    let mut json: serde_json::Value = serde_json::from_str(OLD_JSON).unwrap();
    json["agent_release"] = serde_json::json!({"version": "1.2.3", "sha256": "digest"});
    assert!(
        decode::<DesiredHostConfig>(&serde_json::to_vec(&json).unwrap(), PROTOCOL_VERSION).is_err()
    );
}
