//! Pure rendering of a gateway's dnsmasq config: reservations only, DNS for the VPC domain.

use nephos_proto::GatewayConfig;

use super::GatewayError;

/// DHCP lease length (AD-06).
pub const LEASE: &str = "7d";

/// Where the rendered file lives inside the gateway container.
pub const CONFIG_PATH: &str = "/etc/dnsmasq.d/nephos.conf";

fn valid_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// The dnsmasq drop-in for `gateway`. The same input always gives the same text:
/// reservations are sorted by address, so config order does not matter.
///
/// There is no dynamic range (AD-06). dnsmasq still wants a `dhcp-range` to turn
/// DHCP on for the interface's subnet, so the `static` range is anchored on a
/// reserved address (all of them are inside the VPC subnet).
pub fn render_dnsmasq(gateway: &GatewayConfig) -> Result<String, GatewayError> {
    let domain = &gateway.dns_domain;
    if !domain.split('.').all(valid_label) {
        return Err(GatewayError::Invalid(format!("dns domain {domain:?}")));
    }
    let mut reservations: Vec<_> = gateway.reservations.iter().collect();
    reservations.sort_by_key(|r| r.address);
    for r in &reservations {
        if !valid_label(&r.hostname) {
            return Err(GatewayError::Invalid(format!("hostname {:?}", r.hostname)));
        }
    }

    let mut out = String::new();
    out.push_str("# Managed by nephos-node. Do not edit: rebuilt from the stored config.\n");
    out.push_str("bind-interfaces\nno-hosts\nexpand-hosts\n");
    out.push_str(&format!("domain={domain}\nlocal=/{domain}/\n"));
    out.push_str(&format!("dhcp-option=26,{}\n", gateway.dhcp_mtu));
    if let Some(first) = reservations.first() {
        out.push_str("dhcp-ignore=tag:!known\n");
        out.push_str(&format!("dhcp-range={},static,{LEASE}\n", first.address));
    }
    for r in &reservations {
        out.push_str(&format!(
            "dhcp-host={},{},{},{LEASE}\n",
            r.mac_address.to_lowercase(),
            r.address,
            r.hostname
        ));
    }
    for r in &reservations {
        out.push_str(&format!(
            "host-record={}.{domain},{}\n",
            r.hostname, r.address
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use nephos_proto::GatewayConfig;

    use super::*;

    fn sample() -> GatewayConfig {
        let json = r#"{"gateway_id":"01936f8a-0000-7000-8000-000000000005",
          "vpc_id":"01936f8a-0000-7000-8000-000000000003","ct_vmid":10500,
          "dns_domain":"app.internal","dhcp_mtu":1450,
          "reservations":[
            {"vm_id":"01936f8a-0000-7000-8000-000000000008","mac_address":"AA:BB:CC:DD:EE:02","address":"10.10.40.12","hostname":"db"},
            {"vm_id":"01936f8a-0000-7000-8000-000000000009","mac_address":"aa:bb:cc:dd:ee:01","address":"10.10.40.11","hostname":"web"}]}"#;
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn snapshot() {
        let expected = "\
# Managed by nephos-node. Do not edit: rebuilt from the stored config.
bind-interfaces
no-hosts
expand-hosts
domain=app.internal
local=/app.internal/
dhcp-option=26,1450
dhcp-ignore=tag:!known
dhcp-range=10.10.40.11,static,7d
dhcp-host=aa:bb:cc:dd:ee:01,10.10.40.11,web,7d
dhcp-host=aa:bb:cc:dd:ee:02,10.10.40.12,db,7d
host-record=web.app.internal,10.10.40.11
host-record=db.app.internal,10.10.40.12
";
        assert_eq!(render_dnsmasq(&sample()).unwrap(), expected);
    }

    #[test]
    fn order_of_reservations_does_not_matter() {
        let a = sample();
        let mut b = a.clone();
        b.reservations.reverse();
        assert_eq!(render_dnsmasq(&a).unwrap(), render_dnsmasq(&b).unwrap());
    }

    #[test]
    fn no_reservations_means_no_dhcp_range() {
        let mut g = sample();
        g.reservations.clear();
        let text = render_dnsmasq(&g).unwrap();
        assert!(!text.contains("dhcp-range"));
        assert!(text.contains("dhcp-option=26,1450"));
    }

    #[test]
    fn hostile_names_are_refused() {
        let mut g = sample();
        g.reservations[0].hostname = "a\ndhcp-range=0.0.0.0,1.1.1.1".to_owned();
        assert!(render_dnsmasq(&g).is_err());
        let mut g = sample();
        g.dns_domain = "x.internal\nfoo".to_owned();
        assert!(render_dnsmasq(&g).is_err());
    }
}
