//! Host agent on each Proxmox node: nftables NAT + egress guard, VRF routes, keepalived, gateway containers.

fn main() {
    println!("nephos-node {}", env!("CARGO_PKG_VERSION"));
}
