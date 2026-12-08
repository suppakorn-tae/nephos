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

fn valid_mac(mac: &str) -> bool {
    let groups: Vec<&str> = mac.split(':').collect();
    groups.len() == 6
        && groups
            .iter()
            .all(|g| g.len() == 2 && g.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// dnsmasq reads a bare word in `dhcp-host` as a keyword (`ignore`, `infinite`) or a
/// lease time (`7d`, `24h`, `2w`, `3600`), not as a name.
fn dnsmasq_keyword(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower == "ignore" || lower == "infinite" {
        return true;
    }
    let digits = lower.trim_end_matches(['s', 'm', 'h', 'd', 'w']);
    !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && lower.len() - digits.len() <= 1
}

/// The dnsmasq drop-in for `gateway`. The same input always gives the same text:
/// reservations are sorted by address, so config order does not matter.
///
/// There is no dynamic range (AD-06). dnsmasq still wants a `dhcp-range` to turn
/// DHCP on for a subnet, so there is one `static` range per distinct /24 among the
/// reservations (subnets are whole /24s). No reservations means DNS only.
pub fn render_dnsmasq(gateway: &GatewayConfig) -> Result<String, GatewayError> {
    let domain = &gateway.dns_domain;
    if !domain.split('.').all(valid_label) {
        return Err(GatewayError::Invalid(format!("dns domain {domain:?}")));
    }
    let mut reservations: Vec<_> = gateway.reservations.iter().collect();
    reservations.sort_by_key(|r| r.address);
    for r in &reservations {
        if !valid_label(&r.hostname) || dnsmasq_keyword(&r.hostname) {
            return Err(GatewayError::Invalid(format!("hostname {:?}", r.hostname)));
        }
        if !valid_mac(&r.mac_address) {
            return Err(GatewayError::Invalid(format!("mac {:?}", r.mac_address)));
        }
    }

    let mut out = String::new();
    out.push_str("# Managed by nephos-node. Do not edit: rebuilt from the stored config.\n");
    out.push_str("bind-interfaces\nno-hosts\nexpand-hosts\n");
    out.push_str(&format!("domain={domain}\nlocal=/{domain}/\n"));
    out.push_str(&format!("dhcp-option=26,{}\n", gateway.dhcp_mtu));
    let mut subnets: Vec<[u8; 3]> = reservations
        .iter()
        .map(|r| {
            let [a, b, c, _] = r.address.octets();
            [a, b, c]
        })
        .collect();
    subnets.dedup(); // sorted by address, so equal subnets are adjacent
    if !subnets.is_empty() {
        out.push_str("dhcp-ignore=tag:!known\n");
    }
    for [a, b, c] in subnets {
        out.push_str(&format!(
            "dhcp-range={a}.{b}.{c}.0,static,255.255.255.0,{LEASE}\n"
        ));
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
dhcp-range=10.10.40.0,static,255.255.255.0,7d
dhcp-host=aa:bb:cc:dd:ee:01,10.10.40.11,web,7d
dhcp-host=aa:bb:cc:dd:ee:02,10.10.40.12,db,7d
host-record=web.app.internal,10.10.40.11
host-record=db.app.internal,10.10.40.12
";
        assert_eq!(render_dnsmasq(&sample()).unwrap(), expected);
    }

    #[test]
    fn one_range_per_24() {
        let mut g = sample();
        g.reservations[0].address = "10.10.41.5".parse().unwrap();
        let text = render_dnsmasq(&g).unwrap();
        let expected = "\
dhcp-range=10.10.40.0,static,255.255.255.0,7d
dhcp-range=10.10.41.0,static,255.255.255.0,7d
";
        assert!(text.contains(expected), "{text}");
        assert_eq!(text.matches("dhcp-range").count(), 2);
    }

    #[test]
    fn hostile_mac_is_refused() {
        for mac in [
            "aa:bb:cc:dd:ee",
            "aa:bb:cc:dd:ee:0g",
            "aa:bb:cc:dd:ee:01,ignore",
            "*",
        ] {
            let mut g = sample();
            g.reservations[0].mac_address = mac.to_owned();
            assert!(render_dnsmasq(&g).is_err(), "{mac}");
        }
    }

    #[test]
    fn keyword_and_lease_time_hostnames_are_refused() {
        for name in ["ignore", "Infinite", "7d", "24h", "2w", "3600", "90m", "5s"] {
            let mut g = sample();
            g.reservations[0].hostname = name.to_owned();
            assert!(render_dnsmasq(&g).is_err(), "{name}");
        }
        for name in ["web1", "d7", "dw", "my-host"] {
            let mut g = sample();
            g.reservations[0].hostname = name.to_owned();
            assert!(render_dnsmasq(&g).is_ok(), "{name}");
        }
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
