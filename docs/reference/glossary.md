<!-- Defines terms used in Nephos and links to their guides. -->
# Glossary

| Term | Meaning in Nephos | Guide |
| --- | --- | --- |
| Adoption | Adoption is the explicit administrator action that brings an existing Proxmox guest under Nephos management through an exception to the isolation rules. | [Ownership, deletion, and isolation](../concepts/provisioning.md#ownership-deletion-and-isolation) |
| Backup | A backup stores Virtual Machine disks in Proxmox backup storage or preserves Nephos state in a PostgreSQL dump. | [Backups](../concepts/storage.md#backups) |
| Drift | Drift is a mismatch between Nephos's desired state and what Proxmox reports. | [Spec, status, operation](../concepts/projects.md#spec-status-operation) |
| EVPN | Proxmox uses EVPN to exchange routing information across hosts for each VPC's SDN zone. | [VPC isolation and placement](../concepts/networking.md#vpc-isolation-and-placement) |
| Exit node | An exit node is a Proxmox host that routes VPC egress and applies source NAT. | [Exit node](../user/administration.md#exit-node) |
| Family/release/build | An image family groups dated builds of the same distribution release. | [Families, releases, builds](../concepts/images.md#families-releases-builds) |
| Gateway | A gateway is an owned-only VPC container that runs DHCP, internal DNS and access agents. | [Gateways](../user/networking.md#gateways) |
| `nephos-node` | The `nephos-node` agent runs on Proxmox hosts, where it applies NAT rules, VRF routes and failover settings and configures VPC gateways. | [Hosts and agents](../operations/hosts-agents.md#what-the-agent-does) |
| Operation | An operation tracks a change from acceptance to completion and records its steps and any error hint. | [Progress](../user/virtual-machines.md#progress) |
| Pool | A pool is the Proxmox resource group that Nephos uses to scope guest permissions and target scheduled backups. | [Ownership, deletion, and isolation](../concepts/provisioning.md#ownership-deletion-and-isolation) |
| Project | A project groups resources and gives its members role-based access to them. | [Projects](../concepts/projects.md#projects) |
| Pseudo-public IP | An exit node uses 1:1 NAT to make a Virtual Machine reachable at this IP on the LAN without publishing it to the internet. | [Pseudo-public IPs](../user/public-access.md#pseudo-public-ips) |
| Public endpoint | A public endpoint publishes a Virtual Machine's HTTP service on a hostname through its VPC's Cloudflare Tunnel. | [Public Endpoints](../user/public-access.md#public-endpoints) |
| Quota | A quota caps what a project can allocate without stopping resources already running. | [Usage and quota](../user/members.md#usage-and-quota) |
| Security group | A security group is a reusable set of inbound and outbound firewall rules that you attach to Virtual Machines. | [Security groups](../user/networking.md#security-groups) |
| Shape | A shape is a named vCPU and memory preset or a custom sizing option for a new Virtual Machine. | [Shapes](../concepts/images.md#shapes) |
| Snapshot | A snapshot captures a Virtual Machine and its attached volumes at a point in time for rollback. | [Snapshots](../user/storage.md#snapshots) |
| Subnet | A subnet is a private /24 inside a VPC that Nephos assigns to a Proxmox VNet. | [Subnets](../user/networking.md#subnets) |
| Tag | A tag is the Proxmox label Nephos checks alongside pool membership and the numeric ID range before changing a managed guest. | [Ownership, deletion, and isolation](../concepts/provisioning.md#ownership-deletion-and-isolation) |
| Tailnet | A tailnet is the Tailscale network from which authorized clients reach enrolled Virtual Machines or VPC subnets advertised by a gateway. | [Tailscale](../user/public-access.md#tailscale) |
| VMID | A VMID is the numeric Proxmox guest ID that Nephos allocates from its reserved ID pool. | [Create a Virtual Machine](../concepts/provisioning.md#create-a-virtual-machine) |
| VNet | A VNet is the Proxmox network object that connects guests to a Nephos subnet. | [VPC isolation and placement](../concepts/networking.md#vpc-isolation-and-placement) |
| VPC | A VPC is a project-scoped private network that Nephos builds on a Proxmox SDN EVPN zone with its own VRF. | [VPC isolation and placement](../concepts/networking.md#vpc-isolation-and-placement) |
| VRF | A VRF gives each VPC its own routing table in Proxmox. | [VPC isolation and placement](../concepts/networking.md#vpc-isolation-and-placement) |
| VXLAN | Proxmox uses VXLAN to carry subnet traffic between hosts, with a separate network identifier for each VNet. | [VPC isolation and placement](../concepts/networking.md#vpc-isolation-and-placement) |
