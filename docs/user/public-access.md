<!-- Document the shipped ways to reach a machine from outside its VPC: Public Endpoints, pseudo-public IP pools, and Tailscale enrolment. -->
# Public access

Nephos is private by default: the dashboard and each VPC are not on the internet, and no machine is reachable from outside its VPC unless you publish it. This page documents the shipped ways to reach a machine from outside its VPC — Public Endpoints, pseudo-public IP pools, and Tailscale enrolment — and what none of them provide.

## Public Endpoints

Publish a machine's HTTP service as a hostname through Cloudflare Tunnel.

**What a route is.** A route publishes one port on one Virtual Machine as a hostname. An internet client that requests the hostname reaches the service through the VPC's Cloudflare Tunnel, which runs `cloudflared` on the VPC gateway. Only configured routes are published; this is not general network access to the VPC. Each VPC has one tunnel, created with the VPC, and routes are stored in Nephos so the tunnel can be rebuilt at any time ([CF-01–CF-05](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#cloudflare-tunnel-make-public-uc-10)).

To publish, open the Virtual Machine detail page and choose **Make public**, then enter a port and an optional hostname. Leave the hostname blank to use `<machine>-<project>.<apps-domain>`. The route appears on **Networking → Public Endpoints** with its hostname, port and status (Pending, Publishing, Public, Updating, Failed, Making private), plus any error reason.

**Expected result:** the route status reaches Public, and the service is reachable at the published hostname and port.

**Refusal cases.** Publishing is refused and shown in the dialog when:

- the hostname is taken — `This hostname is already published.`
- the hostname is outside the project's allowed Cloudflare zones, which happens when the Cloudflare connection has no zones covering it — `This hostname is outside the project's allowed zones.`

Choose **Make private** on a route to remove it; the DNS record and the tunnel route are both removed.

## Pseudo-public IPs

A pseudo-public IP is an address from an admin-managed pool that is mapped to a Virtual Machine with 1:1 NAT on the exit node ([IP-01–IP-03](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#pseudo-public-ips-uc-07)).

**Admin IP pools.** An administrator creates, edits and deletes pools on **Administration → IP pools**. A pool is a subnet, an allocatable range, a gateway, a VLAN and a list of excluded addresses (comma-separated IPv4 addresses); Nephos never allocates outside the range (IP-01). The subnet must have no other DHCP server or static devices in its range (IP-02). Pools with allocated addresses cannot be deleted. Attaching an address to a machine sets up 1:1 NAT on the exit node; detaching removes it ([IP-03]).

On **Networking → Pseudo-public IPs** you allocate an address from an enabled pool, attach it to a machine, or detach and release it. The page lists each address with its status and any error reason.

**Caveat.** A pseudo-public address is LAN-reachable: reachable from the home LAN, VPNs, the tailnet and every VPC, including the machine's own. It is not automatically internet-public ([IP-07]). Traffic from a VPC is hairpinned on the exit node, so it never crosses the real LAN, and the target machine's security groups decide what gets in.

## Tailscale

Tailscale enrolment uses two buttons ([UC-08/09](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#tailscale-two-buttons-uc-08-uc-09)):

- **Add this machine** — on the Virtual Machine detail page, joins a new or running machine to your tailnet with a one-time key ([TS-02]). See [Your first Virtual Machine](quickstart.md) for the machine detail page.
- **Add this network** — on the VPC detail page, advertises all of the VPC's /24 subnets from the VPC gateway, so machines in every subnet are reachable by private IP ([TS-03]).

Tailscale is off by default when creating a machine ([TS-05]).

**Admin Tailscale connection.** An administrator connects a Tailscale account once (OAuth client; the secret is stored encrypted) on **Administration → Connections**, and may assign a project to the connection ([TS-01]). A project may use its own tailnet instead.

**Caveat.** Permit the client and traffic in both tailnet policy and the target machine's firewall. Tailscale gives you the route; tailnet policy and security groups decide what is allowed.

The Tailscale sidebar page is not built yet; the enrolment buttons live on the Virtual Machine detail page and the VPC detail page.

## What these paths are not

None of these paths is general inbound access to a VPC. Publishing a route, attaching a pseudo-public IP, or joining a tailnet does not by itself grant access: security groups and the VPC firewall still decide what reaches a machine. The firewall defaults to allowing internal and outbound traffic and denying inbound traffic. See the planned access paths in [Networking and access paths](../concepts/networking.md), including the `access-paths.drawio.svg` diagram.

## Related guides

- [Networking and access paths](../concepts/networking.md) — the planned access paths.
- [Operator incident runbook](../operations/runbook.md) — administration tasks, including IP pools and Cloudflare and Tailscale connections.
