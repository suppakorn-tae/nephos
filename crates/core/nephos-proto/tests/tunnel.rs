//! Gateway tunnel wire compatibility and secret redaction.

use nephos_proto::{GatewayConfig, TunnelConfig, TunnelToken};
use serde::Deserialize;

#[derive(Deserialize)]
struct OldGateway {
    gateway_id: String,
    vpc_id: String,
    ct_vmid: u32,
    dns_domain: String,
    dhcp_mtu: u16,
    reservations: Vec<serde_json::Value>,
}

#[test]
fn optional_tunnel_round_trips_and_old_agents_ignore_it() {
    let original = serde_json::json!({
        "gateway_id": "01936f8a-0000-7000-8000-000000000005",
        "vpc_id": "01936f8a-0000-7000-8000-000000000003",
        "ct_vmid": 10500, "dns_domain": "app.internal", "dhcp_mtu": 1450,
        "reservations": []
    });
    let mut gateway: GatewayConfig = serde_json::from_value(original.clone()).unwrap();
    assert!(gateway.tunnel.is_none());
    assert_eq!(serde_json::to_value(&gateway).unwrap(), original);
    gateway.tunnel = Some(TunnelConfig {
        token: TunnelToken::new("example-secret".into()),
    });
    let value = serde_json::to_value(&gateway).unwrap();
    assert_eq!(value["tunnel"]["token"], "example-secret");
    assert_eq!(
        serde_json::from_value::<GatewayConfig>(value.clone()).unwrap(),
        gateway
    );
    let old: OldGateway = serde_json::from_value(value).unwrap();
    assert_eq!(old.gateway_id, "01936f8a-0000-7000-8000-000000000005");
    assert_eq!(old.vpc_id, "01936f8a-0000-7000-8000-000000000003");
    assert_eq!(
        (
            old.ct_vmid,
            old.dns_domain.as_str(),
            old.dhcp_mtu,
            old.reservations.len()
        ),
        (10500, "app.internal", 1450, 0)
    );
    let token = &gateway.tunnel.as_ref().unwrap().token;
    assert_eq!(format!("{token:?}"), "[redacted]");
    assert_eq!(format!("{token}"), "[redacted]");
    assert!(!format!("{gateway:?}").contains("example-secret"));
}

#[test]
fn optional_tailscale_round_trips_and_redacts_the_key() {
    use nephos_proto::{TailscaleAuthKey, TailscaleConfig};

    let original = serde_json::json!({
        "gateway_id": "01936f8a-0000-7000-8000-000000000005",
        "vpc_id": "01936f8a-0000-7000-8000-000000000003",
        "ct_vmid": 10500, "dns_domain": "app.internal", "dhcp_mtu": 1450,
        "reservations": []
    });
    let mut gateway: GatewayConfig = serde_json::from_value(original.clone()).unwrap();
    assert!(gateway.tailscale.is_none());
    assert_eq!(serde_json::to_value(&gateway).unwrap(), original);

    let key = TailscaleAuthKey::new("fixture-gateway-key".into());
    assert_eq!(format!("{key}"), "[redacted]");
    gateway.tailscale = Some(TailscaleConfig {
        hostname: "nephos-example".into(),
        tag: "tag:nephos".into(),
        routes: vec!["10.10.40.0/24".into()],
        device_id: None,
        auth_key: Some(key),
    });
    let value = serde_json::to_value(&gateway).unwrap();
    assert_eq!(value["tailscale"]["auth_key"], "fixture-gateway-key");
    assert_eq!(
        serde_json::from_value::<GatewayConfig>(value.clone()).unwrap(),
        gateway
    );
    assert_eq!(
        serde_json::from_value::<OldGateway>(value).unwrap().ct_vmid,
        10500
    );
    assert!(!format!("{gateway:?}").contains("fixture-gateway-key"));
}
