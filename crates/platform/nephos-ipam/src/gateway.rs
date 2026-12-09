//! The VPC gateway's address (`.2`) of a subnet.

use std::net::Ipv4Addr;

use sqlx::types::ipnet::Ipv4Net;

/// The VPC gateway's address in a subnet: always `.2` (Tae, #35).
pub fn gateway_leg_address(cidr: Ipv4Net) -> Ipv4Addr {
    let octets = cidr.network().octets();
    Ipv4Addr::new(octets[0], octets[1], octets[2], octets[3] + 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_leg_address_is_dot_two() {
        let cidr = Ipv4Net::new_assert(Ipv4Addr::new(172, 16, 4, 0), 24);
        assert_eq!(gateway_leg_address(cidr), Ipv4Addr::new(172, 16, 4, 2));
    }
}
