<!-- Explains the planned network isolation and access paths. -->
# Networking and access paths

Explore the planned VPC isolation and access paths.

!!! warning "Early development"
    Nephos is in **early development**. The end-to-end paths below are planned and are not available yet, even where parts have been implemented or tested in a nested lab. The diagrams show the intended design, not a deployment configuration.

## VPC isolation and placement

![Planned topology: two projects each contain a separate EVPN VPC and VRF, subnet, Virtual Machine and gateway; both reach outside networks through shared exit nodes.](vpc-topology.drawio.svg)

1. A project owns its VPCs. A project can have several VPCs, each with its own gateway, subnets and firewall. **Expected result:** project ownership groups resources; it does not combine their networks ([NET-14](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#vpc-gateways-and-exit-nodes)).
2. Each VPC is a Proxmox SDN EVPN zone with its own VRF. Each subnet is a VNet with its own VXLAN network identifier and a non-overlapping /24 from a configurable range. A VPC can contain multiple, non-adjacent subnets. **Expected result:** VXLAN carries the overlay across hosts; the VRF separates VPC routing, while subnets in the same VPC can route to each other ([NET-01, NET-02, NET-06](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#address-plan)).
3. Each VPC has an unprivileged gateway container inside its boundary. Its stored configuration lets Nephos rebuild it. The planned gateway provides DHCP reservations and internal DNS, as well as access agents. DHCP supplies MTU 1450 to leave room for VXLAN overhead. **Expected result:** machines use reserved addresses and can resolve internal names; a gateway outage stops new leases and gateway access paths, while existing leases continue until expiry ([NET-11](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#vpc-gateways-and-exit-nodes), [AD-06 and AD-12](https://github.com/suppakorn-tae/nephos/blob/main/docs/architecture.md#why-addresses-come-from-the-gateway)).
4. Two Proxmox exit nodes have a different role: egress routing and source NAT, plus 1:1 NAT for pseudo-public addresses. A standby takes over when the primary fails. **Expected result:** VPC traffic can leave through the egress network, and attached pseudo-public addresses can move to the standby; existing connections can drop during failover ([NET-12](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#vpc-gateways-and-exit-nodes)).
5. The VPC firewall defaults to allowing internal and outbound traffic and denying inbound traffic. Security groups govern traffic to Virtual Machines. **Expected result:** separate VRFs and firewall policy restrict cross-VPC traffic; the planned pseudo-public path is the specified exception, subject to the target's security groups ([NET-05](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#address-plan), [IP-07](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#pseudo-public-ips-uc-07), [FW-01–FW-03](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#firewall-uc-11)).

Proxmox applies SDN changes cluster-wide. The planned batched applier serializes those changes rather than racing parallel applies ([AD-05](https://github.com/suppakorn-tae/nephos/blob/main/docs/architecture.md#the-provider-contract)). The nested lab tested parts of egress and failover; that does not establish production availability ([development decisions](https://github.com/suppakorn-tae/nephos/blob/main/docs/dev-decisions.md)).

## Planned access paths

![Planned access paths: LAN through exit node NAT, tailnet directly to a machine or through a VPC gateway, internet HTTP through Cloudflare and a gateway, and LAN or tailnet through private DNS to the dashboard.](access-paths.drawio.svg)

!!! warning
    All four paths below are planned and not available yet as complete Nephos workflows. Network access and firewall permission are both required; adding a route does not by itself grant access.

### LAN pseudo-public address

1. Configure a non-conflicting pseudo-public pool on a reachable LAN and attach an address to a Virtual Machine. **Expected result:** the exit node holds the address and maps it to the machine with 1:1 NAT.
2. A LAN client sends traffic to that address. **Expected result:** NAT crosses into the target VPC's VRF; the target's security groups decide what is allowed. Other VPCs use the same address through a hairpin on the exit node. This address is LAN-reachable; it is not automatically internet-public ([IP-01–IP-03 and IP-07](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#pseudo-public-ips-uc-07)).

### Tailnet

1. Connect a Tailscale account and join a machine to the tailnet, or advertise the VPC's subnets from its gateway. **Expected result:** a tailnet client reaches the joined machine directly, or reaches VPC private addresses through the gateway's advertised routes.
2. Permit the client and traffic in tailnet policy and the target firewall. **Expected result:** access stays within the authorized tailnet and target VPC; the network route covers the VPC's subnets, while machine access covers the joined machine. Tailscale is off by default for a new machine ([TS-01–TS-05](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#tailscale-two-buttons-uc-08-uc-09)).

### Cloudflare Tunnel HTTP ingress

1. Connect Cloudflare with permission for tunnels and the chosen DNS zone, then publish a machine's HTTP service with a hostname and port. **Expected result:** a DNS record and a route point to the VPC's tunnel.
2. An internet client requests the published hostname. **Expected result:** Cloudflare forwards the HTTP request through the tunnel agent on that VPC's gateway to the selected service. Only configured routes are published; this is not general network access to the VPC. The gateway must be reachable and target policy must allow the traffic ([CF-01–CF-05](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#cloudflare-tunnel-make-public-uc-10)).

### Private dashboard

1. Provide private DNS and network access from the LAN or tailnet to the dashboard. For remote access, the design uses a tailnet subnet router or Tailscale on the Nephos host. **Expected result:** `cloud.example.com` resolves to the private dashboard address; a Nephos user account alone does not provide network access.
2. Obtain the trusted HTTPS certificate using ACME DNS-01. **Expected result:** HTTPS can use a trusted certificate without exposing the dashboard publicly.

    !!! warning
        An optional public dashboard mode is a separate, planned feature with its own tunnel, WAF, sign-in rate limits and required TOTP; it is not available yet ([EP-01–EP-05](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#reaching-the-panel-private-by-default)).

## Next steps

- [Provisioning and reconciliation](provisioning.md)
