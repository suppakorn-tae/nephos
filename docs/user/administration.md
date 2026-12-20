<!-- Guide to the Administration pages for platform administrators: overview, hosts, users, settings and sign-in providers. -->
# Administration

The **Administration** entry at the foot of the sidebar is shown only to
administrators. This guide covers **Overview**, **Hosts**, **Users**,
**Settings** and **Sign-in providers**. The other Administration pages are
listed in [The dashboard](dashboard.md#built-and-not-built-yet), and
[Public access](public-access.md) covers the Connections page. The
administration API requires an administrator account and answers `403` to any
other user.

!!! warning "Test release"
    Nephos is a first test release: use it in a disposable lab. The full
    installation checklist on real hardware has not been verified end to end.

## Overview

Open **Administration → Overview** (`/admin`). The summary line gives the host,
project and Virtual Machine counts. The cards show:

| Card | Shows |
| --- | --- |
| **Projects** | Projects not being deleted. |
| **Virtual Machines** | Live Virtual Machines, with running, stopped and other counts. |
| **VPCs** | Live VPCs. |
| **Subnets** | Subnets used of the /24 slots in the VPC range, and how many /24s are left. |
| **Gateways** | Live VPC gateways. |

The **Hosts** table has **Host**, **Status** (**Accepting** or **Maintenance**),
**vCPU** used of capacity and **Memory** used of capacity in GiB. A bar turns to
a warning at 85% of capacity or more. The Hosts page calls the **Maintenance**
state **Draining**.

The **Projects** table shows each project's **Virtual Machines** count and
**vCPU**, **Memory**, **Disk** and **VPCs** use; a capped metric shows
`used / cap`. **Edit quota** opens the quota editor described in
[Members, roles and quotas](members.md#the-quota-editor). Links to the other
Administration pages follow the table.

## Hosts

Open **Administration → Hosts** (`/admin/hosts`). The table shows each host's
**Host**, **Status** (**Accepting** or **Draining**), **Exit node** (**No** or
`Priority <n>`), **vCPU given out**, **CPU ratio**, **Memory** and **Edit**. The
vCPU and memory bars compare use with the capacity Nephos may place on the
host; the same 85% warning applies.

### Capacity and placement

1. Choose **Edit** on a host. The **Host <name>** panel opens.
2. Set **Nephos may use (threads)**. It defaults to all hardware threads and
   accepts 1 up to the host's hardware-thread count. It limits placement only;
   Nephos does not pin Virtual Machine vCPUs to cores.
3. Set **CPU overcommit ratio**, from 1.0 through 10.0. The default is 1.5. The
   host's vCPU capacity is `threads × ratio`; the panel shows that product and
   the lowest ratio that current use allows.
4. Set **Nephos may use (GiB memory)**, from 0 up to the host's memory. It
   defaults to the host's memory minus 4 GiB, or 0 when the host has 4 GiB or
   less.
5. Choose **Save**.

Expected result: The panel closes and the table shows the new capacity. The
panel saves capacity and maintenance changes with
`PATCH /api/admin/hosts/{id}`. The API refuses a ratio, thread limit or memory
limit that would leave less capacity than is already given out, and the panel
shows the error.

### Memory outside the limit

Memory is not overcommitted: the Virtual Machines and gateways Nephos places on
a host stay within its **Nephos may use** memory limit. The memory above that
limit is left to the rest of the node:

- Proxmox itself, about 1.5–2 GiB.
- The ZFS ARC. Proxmox defaults the ARC limit to 10% of memory, at most 16 GiB.
- Ceph, about 4–5 GiB per OSD on that node.
- Virtual Machines and containers Nephos does not manage on that node.

Nephos cannot see the last group: it manages only Virtual Machines carrying its
tag in its pool, within its Virtual Machine ID range (ISO-01), and its Proxmox
API token has permissions on that pool only (ISO-02). The default limit leaves
4 GiB of the host's memory outside Nephos; the
[deployment notes](https://github.com/suppakorn-tae/nephos/blob/main/deploy/README.md)
give the same breakdown.

A per-storage disk cap is **not available yet**: the Hosts page has no storage
or disk-limit control, and the administration API does not expose one.

### Pause placements

1. Choose **Edit** on the host and turn **Accept new Virtual Machines** off. The
   panel label changes from **Accepting** to **Draining**.
2. Choose **Save**.

Expected result: The host's **Status** becomes **Draining** and it takes no new
placements. Existing Virtual Machines keep running. Turn the switch back on to
accept placements again.

### Exit node

The panel's **Exit node** switch marks the host for VPC internet traffic. When
off, the host is **Not an exit node**. When on, set **Exit priority** to a whole
number from 0 through 254; the lowest priority is the primary exit node. When no
host is marked as an exit node, every healthy host acts as one. The switch and
priority are saved with the other host changes.

### Agent status and reset

The Hosts page shows capacity, placement and exit-node settings; it does not
show agent status, and it has no agent-reset control. A full agent status view
on this page is **not available yet**.

The administration API exposes both. `GET /api/admin/hosts` returns each host
with `enrolled` (whether it has an agent certificate), `config_version` and
`applied_version` (the configuration version the panel last wrote and the
version the host last reported applying), `vrrp_state`, `agent_seen_at`,
`agent_version` and `pve_node`. The certificate fingerprint itself is never
returned.

`POST /api/admin/hosts/{id}/agent-reset` clears the host's certificate
fingerprint and drops any enrolment token, so the host can enrol again. It is
idempotent: an already-reset host still answers `204`, and an unknown host
answers `404`.

Use the reset when a host needs a new agent identity: after a rebuild or
reinstall, when the agent certificate is lost or must be replaced, or when an
enrolment is stale. Agent certificates are valid for one year; renew a
certificate by resetting the host's agent identity and enrolling the agent
again. After the
reset, the old certificate no longer matches this host. The operations
hosts-and-agents guide, which will cover enrolment and agent recovery, is
**not available yet**.

The **Updates** page (**Administration → Updates**) shows each host's reported
**Agent version** and **Last seen**; a host that has not reported shows **Not
reported** and **Never**.

## Users

Open **Administration → Users** (`/admin/users`). The table lists every account
with **Username**, **Name**, **Email**, **Admin**, **Disabled**, **Last
sign-in** and actions. **Admin** and **Disabled** read **Yes** or **No**;
**Last sign-in** reads **Never** until the account signs in. **Edit** is on
every row, **Reset** resets the password, and **Reset TOTP** appears only for
an account with a local password.

### Create a user

1. Choose **Create user**. Enter a **Username** of 2–32 characters using
   lower-case letters, digits, `.`, `_` or `-`. Enter **First name** and
   **Last name**, optionally **Email**, and choose **Admin** (**Yes** or
   **No**). Choose **Create**.

   Expected result: The account is created and the server's generated password
   is shown once. Store it now; the account must change it at its next sign-in.

The create dialog also shows a **Disabled** choice, but creating an account does
not apply it and the account starts enabled; use **Edit** to disable it.
**Email** is an optional contact address and is never used to link a sign-in.

### Edit a user

1. Choose **Edit** on the row. Change **First name**, **Last name**, **Admin**
   or **Disabled**, then choose **Save**.

Expected result: The row shows the new values. Disabling an account ends its
sessions and API tokens, and the account cannot sign in until **Disabled** is
set back to **No**. Making an account an administrator gives it the
Administration pages and Owner access to every project. The API refuses to
disable or demote the last enabled administrator and answers `409`. Changing a
username or email after creation is **not available yet**; the edit dialog
shows **Email**, but a change to it is not saved.

### Reset a password

1. Choose **Reset** on the account's row. Confirm in **Reset password**.

Expected result: A new password is shown once. Every session and API token for
the account ends, and the account must change the password at its next sign-in.
Copy the password now. A password reset does not clear the authenticator.

### Reset TOTP

1. On an account with a local password, choose **Reset TOTP**. Confirm in
   **Reset TOTP**.

Expected result: The authenticator factor and any pending enrolment are cleared,
the account's active sessions and personal API tokens end, and the user can
enrol a new authenticator. Resetting an account with no factor still succeeds.

**Reset TOTP** needs a browser session: a bearer API token answers `403`, an
administrator cannot reset their own factor, and an OIDC-only account answers
`409`. Password reset and TOTP reset are separate actions. The
[Profile and tokens](profile.md#two-factor-totp) guide covers enrolment and
recovery codes.

## Settings

Open **Administration → Settings** (`/admin/settings`). The page groups the
editable settings under **Compute**, **Network gateway**, **Projects and
quotas** and **Images**. Each row shows the key, its description and the current
value, or **Default (<value>)** when no override is stored. Choose **Edit** to
change a value; **Reset to default** removes the override. The page reads
`GET /api/admin/settings` and saves each change with
`PUT /api/admin/settings/{key}`.

| Setting | What it controls | Default |
| --- | --- | --- |
| `compute.default_cpu_type` | CPU type for new Virtual Machines: `x86-64-v3` or `host`. | `x86-64-v3` |
| `network.gateway_memory_mib` | Memory for a new VPC gateway, in MiB (64–65536). | 128 MiB |
| `network.gateway_cpuunits` | CPU weight for a new VPC gateway (1–10000). | 50 |
| `network.gateway_swap_mib` | Swap for a new VPC gateway, in MiB (0–65536). | 128 MiB |
| `quota.default` | Default quota for new projects: vCPU, memory in MiB, disk in GiB, pseudo-public IPs, VPCs and subnets per VPC. Leave a field empty for Unlimited. | All Unlimited |
| `projects.max_per_user` | Maximum live projects a non-administrator may have created (at least 1). | Unlimited |
| `capacity.vm_memory_overhead_mib` | Memory overhead counted for each Virtual Machine in host capacity, in MiB (0–1024). | 64 MiB |
| `projects.creation` | Who may create projects: `open` (**All signed-in users**) or `admins_only` (**Administrators only**). | `open` |
| `image.security_evidence_url` | Trusted HTTPS feed for image security pulls; unset disables the pull. | Disabled |

`image.security_evidence_url` must be an HTTPS URL with a host, without
credentials, a query or a fragment, and at most 2048 bytes. Only the listed
keys are editable; any other key answers `404`.

## Sign-in providers

Open **Administration → Sign-in providers** (`/admin/sign-in`). The table lists
each OpenID Connect (OIDC) provider with **Name**, **Issuer URL**, **Client
ID**, **Enabled**, **Auto-create users**, **Created** and actions **Edit** and
**Delete**. **Enabled** is a button that shows the current state; choose it to
toggle the provider. **Auto-create users** reads **Yes** or **No**.

### Add a provider

1. Choose **Add provider**. Enter a unique **Name**, the **Issuer URL** (the
   OpenID Connect issuer URL, the discovery document's host), the **Client ID**
   and the **Client secret**. Change **Scopes** if needed (the default is
   `openid profile email`). Optionally enter a **Groups claim**, and choose
   **Enabled** and **Auto-create users**.
2. Choose **Create**.

Expected result: The provider appears in the table, ordered by name. The client
secret is encrypted and stored and is not returned again. A name or issuer URL
already in use is refused.

**Auto-create users** set to **Yes** lets a first successful sign-in through
the provider create an account. With **No**, only an identity already linked to
an account can sign in.

### Edit a provider

1. Choose **Edit** on the row, change the fields, and choose **Save**. Leave
   **Client secret** blank to keep the stored secret; enter a new one to
   replace it.

Expected result: The table shows the new values. A change to **Enabled** or
**Auto-create users** applies to later sign-ins.

### Toggle a provider

Choose the **Enabled** or **Disabled** button in the provider's row. The button
shows the new state, and the toast says the provider was enabled or disabled. A
disabled provider refuses sign-in.

### Delete a provider

1. Choose **Delete** on the row. In **Delete provider**, type the provider's
   name and choose **Delete**.

Expected result: The provider is removed. Deletion cannot be undone. A provider
still referenced by linked identities cannot be deleted; the API answers `409`.

### Group mappings

Choose **Manage group mappings**, then choose a **Provider**. The dialog says
changes take effect on the next successful login through that provider.

A mapping grants the chosen project role to a user whose OIDC token carries the
group, when the user next signs in through that provider. Groups are read from
the provider's **Groups claim**; set that field or no group names are read. When
several mapped groups point at the same project, the strongest role wins:
**Owner**, then **Member**, then **Viewer**. A sign-in whose groups match no
mapping removes that identity's group grants; manual project membership and
grants from another provider stay. A mapping never makes the user an
administrator.

1. Choose **Add mapping**. Enter the **Group name** exactly as it appears in the
   token (case-sensitive), then choose a **Project** and a **Role** (**Owner**,
   **Member** or **Viewer**). Repeat for each mapping.
2. Choose **Save**. **Clear** immediately removes every mapping for the selected
   provider.

Expected result: The dialog keeps the saved mappings and shows **Group mappings
saved**. The API rejects a blank group name, a name longer than 256 UTF-8 bytes
or containing control characters, and a duplicate group and project pair. A
mapping to a missing or deleting project is refused, and a mapping to **Owner**
is refused when the project would have no manual Owner left.

## Related guides

- [Profile and tokens](profile.md#two-factor-totp) — TOTP enrolment, recovery
  codes and the user side of an administrator reset.
- [Members, roles and quotas](members.md) — project roles, the effective role
  and the quota editor used from the Overview page.
- [Public access](public-access.md) — pseudo-public IP pools, public endpoints
  and the Tailscale connection.
- [The dashboard](dashboard.md#built-and-not-built-yet) — the sidebar and the
  full page list.
- [Operator runbook](../operations/runbook.md#proxmox-or-host-agent) — response
  to a stale host agent.
- The operations hosts-and-agents guide is **not available yet**; it will cover
  host enrolment, agent recovery and the deployment diagram.
