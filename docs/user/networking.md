<!-- Guide to the VPC Networks pages: the project's VPCs, their subnets, firewall and address map, and security groups. -->
# Networking

The **Networking** group holds VPC Networks, Subnets, Security Groups,
Pseudo-public IPs, Public Endpoints and Tailscale. This page covers the VPC
Networks and Security Groups pages: what they show, how subnets and firewall
rules are edited, and how security groups attach to a Virtual Machine.

The [VPC topology](../concepts/vpc-topology.drawio.svg) and
[access paths](../concepts/access-paths.drawio.svg) diagrams carry the network
model; [Networking and access paths](../concepts/networking.md) explains it.

!!! warning "Test release"
    Nephos is a first test release: use it in a disposable lab. The full
    installation checklist on real hardware has not been verified end to end.
    The end-to-end access paths on the concept page are implemented and
    lab-tested, not a deployment configuration. The **Subnets** sidebar page is
    still a placeholder that says **This page is not built yet**; subnets are
    on the VPC detail page.

## VPC Networks list

Open **Networking** → **VPC Networks** (`/networking/vpc`). The page lists the
selected project's VPC networks. Each row shows **Name**, **Range**,
**Subnets** and **Created**; **Subnets** is the count of live subnets. Choose a
name to open the VPC. **Search VPC networks** filters by name or range, and the
table sorts by name by default.

A VPC is a private network: Virtual Machines in different VPCs cannot see each
other. The concept page covers the VRF separation and firewall layer behind
that rule (NET-01, NET-05).

A new project gets `default-vpc` with `default-subnet`; [step 2 of the
quickstart](quickstart.md) opens it. **Range** is the allocation range shared
by the project's VPCs, `172.16.0.0/16` by default. Every subnet is a /24 from
that range, and subnets never overlap (NET-02).

## VPC detail

Choose a VPC name to open its detail. The header shows the VPC name, **Range**,
subnet count and creation time; **Add subnet** sits there too. The page has
**Subnets**, **Address map** and **Firewall** sections. The subnet table and
**Add subnet** dialog are described under [Subnets](#subnets).

### Address map

The **Address map** section draws the VPC range as a grid of /24 blocks. Each
block shows its CIDR and either the subnet that holds it or **Free**. A summary
above the grid reads how many /24 blocks are in use and how many are free.
In-use blocks carry a filled check and free blocks a hollow ring, so the state
does not depend on colour.

The map is built from the VPC's subnets. The public `GET /api/address-map`
endpoint reports every /24 of the configured range as reserved, free, or used
with the project and subnet names you can see (NET-10); the page does not mark
the reserved blocks and shows only in use and free.

### Firewall

The **Firewall** section holds the VPC's ordered inbound and outbound rule
lists. It shows the default policy: **allow inside and outbound, deny inbound**
(FW-01). Each rule appears as a sentence, such as **Allow TCP 443 from
10.10.40.0/24** or **Drop all traffic to anywhere**, followed by its comment
when one is set. A direction with no rules says that the default applies.

Use **Add inbound rule** or **Add outbound rule** to open the rule fields.
Choose an **Action** (Allow, Drop or Reject) and a **Protocol** (Any protocol,
TCP, UDP or ICMP). Enter an optional source or destination CIDR (the field is
**Source CIDR** for inbound rules and **Destination CIDR** for outbound rules);
leave it blank for anywhere. A value must be a valid IPv4 CIDR. **Ports** applies
only to TCP or UDP and takes one port or an inclusive range from 1 to 65535. A
**Comment** is optional. **Apply rule** adds or updates the rule; **Edit**,
**Delete** and the arrow buttons edit, remove or reorder existing rules.
**Save firewall rules** sends both directions together.

Saving replaces both directions in one request and queues reconciliation; the
rules are applied through the Proxmox firewall (FW-03). Any project member can
read the firewall, while saving needs write access.

## Subnets

The **Subnets** table on the VPC detail lists **Name**, **CIDR**, **Gateway**,
**SNAT** and **Created**, sorted by CIDR by default. **Gateway** shows the
subnet's reserved gateway address; when the API has not recorded one, the page
derives the first usable address and marks it **(auto)**. **SNAT** reads
**SNAT on** or **SNAT off**, with a word and a glyph.

Choose **Add subnet** in the header to open the dialog. It pre-fills
**CIDR block** with the next free /24 in the VPC range; **Use this block**
restores that suggestion after you change it. Enter a **Name**, then choose
**Source NAT (SNAT)**:

- **Enabled — machines reach the home LAN**
- **Disabled — keep traffic inside the VPC**

The field rejects a block outside the VPC range or one that overlaps an
existing subnet. Choose **Add subnet** in the dialog to create it.

Expected result: The dialog closes, the subnet appears in the table, and its
/24 block shows as in use on the address map. The API queues provisioning; the
table does not show a subnet's provisioning phase.

Each subnet is its own VNet with a VNI, and a VPC can hold subnets that are not
adjacent; subnets in the same VPC route to each other (NET-06). The table
neither shows nor edits the VNI, and the dialog does not expose it; the API
takes an optional VNI on create and defaults it to the /24's third octet. The
table has no edit or delete action.

**Networking** → **Subnets** is in the sidebar, but the page is a placeholder
that says **This page is not built yet**. Subnets live on the VPC detail page;
the project-wide list is available from `GET /api/projects/{id}/subnets`.

## Security groups

Open **Networking** → **Security Groups** (`/networking/security-groups`). The
page lists the selected project's security groups with **Name**, **Status** and
**Actions**. **Status** shows the resource phase, or **Deleting** when deletion
is requested, with any failure reason underneath. **Search security groups**
filters by name. **Create security group** opens the editor; **Edit rules**
opens it for an existing group; **Delete** asks for confirmation.

Security groups are named, reusable rule sets that attach to Virtual Machines;
a Virtual Machine can have several (FW-02). The editor holds an ordered inbound
and outbound list with at most 100 rules per direction. Each rule has an action
(Allow, Drop or Reject), a protocol (Any protocol, TCP, UDP or ICMP), and a
source or destination type: **Anywhere**, an **IPv4 CIDR**, or another
**Security group** in the same project. TCP and UDP rules can add a port or
inclusive range. A rule can carry a comment of up to 150 printable ASCII
characters. Use the arrow buttons to reorder rules; **Remove** deletes one.
Choose **Create security group** or **Save changes** to submit the group and
its rules together.

A name uses 1 to 63 lowercase letters, digits or dashes and starts and ends
with a letter or digit. Deleting a group returns `409` while Virtual Machines
still reference it or while the reference scan is unavailable; detach it from
every Virtual Machine first.

Attach groups on the Virtual Machine page. Its **Security groups** section
lists the attached groups in order, with **Attach** for the project's other
groups and **Detach** on each entry; the badge reads **Pending** or **Applied**.
With no group attached, the VPC firewall still applies.

The API exposes security groups through the generic project resource routes
with kind `secgroup`: `GET` and `POST /api/projects/{id}/secgroup`, and `GET`,
`PATCH` and `DELETE /api/projects/{id}/secgroup/{resource_id}`. The spec is
`{"rules": [...]}`; each rule carries `direction` (`in` or `out`), `action`,
`protocol`, `peer_cidr` or `peer_group_id`, `ports` and `comment`.

## Gateways

Gateways are owned resources: each VPC's gateway belongs to that VPC (ARC-08).
Owned kinds are hidden from the sidebar and normal lists, so a gateway has no
page of its own. The VPC detail API includes the gateway's stored phase and
assigned host, but the detail page does not show them. The
[Networking and access paths](../concepts/networking.md) page explains what a
gateway runs — DHCP, internal DNS and access agents — and how it fits inside
the VPC.

## Next steps

- [Networking and access paths](../concepts/networking.md)
- [Your first Virtual Machine](quickstart.md)
- [The dashboard](dashboard.md)
