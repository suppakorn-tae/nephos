//! Pins the snippet wire shape, protocol gate and payload limits.

use nephos_proto::{
    ADDON_SNIPPET_MAX_BYTES, ADDON_SNIPPETS_VERSION, AddonSnippet, DesiredHostConfig,
    PAIR_ROUTING_VERSION,
};
use serde_json::json;

fn config() -> DesiredHostConfig {
    serde_json::from_value(json!({
        "protocol_version": PAIR_ROUTING_VERSION,
        "host_id": "01936f8a-0000-7000-8000-000000000001",
        "version": 1,
        "nat_rules": [],
        "vrf_routes": [],
        "keepalived_instances": [],
        "gateways": [],
        "arp_probes": [],
        "vpc_firewalls": []
    }))
    .unwrap()
}

fn snippet(name: &str, content: String) -> AddonSnippet {
    AddonSnippet {
        volid: format!("nephos-snippets:{name}"),
        content,
        checksum: "a".repeat(64),
    }
}

#[test]
fn legacy_config_omits_snippets_and_refuses_a_nonempty_section() {
    let mut config = config();
    assert!(config.validate().is_ok());
    assert!(
        serde_json::to_value(&config)
            .unwrap()
            .get("addon_snippets")
            .is_none()
    );
    config
        .addon_snippets
        .push(snippet("vendor.yaml", "data".into()));
    assert!(config.validate().is_err());

    config.protocol_version = ADDON_SNIPPETS_VERSION;
    config.validate().unwrap();
    let json = serde_json::to_value(&config).unwrap();
    assert_eq!(
        json["addon_snippets"],
        json!([{
            "volid": "nephos-snippets:vendor.yaml", "content": "data", "checksum": "a".repeat(64)
        }])
    );
    assert_eq!(
        serde_json::from_value::<DesiredHostConfig>(json).unwrap(),
        config
    );
}

#[test]
fn validates_entry_and_total_bytes_and_entry_count() {
    let mut config = config();
    config.protocol_version = ADDON_SNIPPETS_VERSION;
    let max = "é".repeat(ADDON_SNIPPET_MAX_BYTES / 2);
    config.addon_snippets = vec![snippet("one", max.clone()), snippet("two", max)];
    config.validate().unwrap();
    config.addon_snippets.push(snippet("three", "x".into()));
    assert!(
        config
            .validate()
            .unwrap_err()
            .to_string()
            .contains("256 KiB")
    );
    config.addon_snippets.truncate(1);
    config.addon_snippets[0].content.push('x');
    assert!(
        config
            .validate()
            .unwrap_err()
            .to_string()
            .contains("128 KiB")
    );
    config.addon_snippets = (0..8)
        .map(|i| snippet(&format!("file-{i}"), "x".into()))
        .collect();
    config.validate().unwrap();
    config.addon_snippets.push(snippet("nine", "x".into()));
    assert!(
        config
            .validate()
            .unwrap_err()
            .to_string()
            .contains("8 entries")
    );
}

#[test]
fn rejects_escaping_paths_and_ambiguous_volume_ids() {
    let mut config = config();
    config.protocol_version = ADDON_SNIPPETS_VERSION;
    for volid in [
        "nephos-snippets:../vendor.yaml",
        "nephos-snippets:..",
        "nephos-snippets:/vendor.yaml",
        "nephos-snippets:snippets/vendor.yaml",
        "nephos-snippets:sub\\vendor.yaml",
        "outside/path:vendor.yaml",
        "nephos-snippets:a:b",
        "nephos-snippets:",
    ] {
        let mut snippet = snippet("valid.yaml", String::new());
        snippet.volid = volid.into();
        config.addon_snippets = vec![snippet];
        assert!(config.validate().is_err(), "accepted {volid}");
    }
}
